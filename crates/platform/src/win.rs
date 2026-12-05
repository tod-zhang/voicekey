use crate::volume::{OutputVolumeSnapshot, OutputVolumeValue};
use crate::{HookFn, KeyEvent, KeyKind, MicStatus, Rect, ALT, CTRL, META, MOUSE_BASE, SHIFT};
use arboard::SetExtWindows;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use windows::core::{Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eMultimedia, eRender, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{AccessibleObjectFromWindow, IAccessible};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_CHAR, MAPVK_VK_TO_VSC, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetMessageW, GetParent,
    GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, PostThreadMessageW, SetForegroundWindow, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, GUITHREADINFO, GWL_STYLE, WS_CAPTION, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_APP, WM_KEYDOWN, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_SYSKEYDOWN, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

/// 自己注入的事件打标记（dwExtraInfo），钩子里跳过
const MAGIC: usize = 0x564B_4559;

struct State {
    hook: Option<HookFn>,
    down: [bool; 256],
}

static STATE: Mutex<State> = Mutex::new(State { hook: None, down: [false; 256] });

fn mods(down: &[bool; 256]) -> u8 {
    let mut m = 0;
    for (vks, b) in [([0xA2, 0xA3], CTRL), ([0xA4, 0xA5], ALT), ([0xA0, 0xA1], SHIFT), ([0x5B, 0x5C], META)] {
        if vks.iter().any(|&v| down[v]) {
            m |= b;
        }
    }
    m
}

unsafe extern "system" fn ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        if k.dwExtraInfo != MAGIC && k.vkCode < 256 {
            let msg = wparam.0 as u32;
            let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let vk = k.vkCode as usize;
            let mut st = STATE.lock().unwrap();
            let repeat = pressed && st.down[vk];
            st.down[vk] = pressed;
            let is_mod = keys::modifier(k.vkCode).is_some();
            let kind = if is_mod { KeyKind::Modifier(pressed) } else if pressed { KeyKind::Down } else { KeyKind::Up };
            let chars = (kind == KeyKind::Down).then(|| {
                let c = MapVirtualKeyW(k.vkCode, MAPVK_VK_TO_CHAR) & 0x7FFF;
                char::from_u32(c).map(String::from).unwrap_or_default()
            });
            let ev = KeyEvent { kind, code: k.vkCode, mods: mods(&st.down), repeat, chars };
            if let Some(f) = st.hook.as_mut() {
                if f(&ev) {
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// 鼠标中键与侧键（XBUTTON1/2）按下、松开，按键盘事件的形式交给同一个回调；左右键与移动直接放行
unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let m = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let msg = wparam.0 as u32;
        let button = match msg {
            WM_MBUTTONDOWN | WM_MBUTTONUP => Some(2),
            WM_XBUTTONDOWN | WM_XBUTTONUP => match (m.mouseData >> 16) & 0xFFFF {
                1 => Some(3),
                2 => Some(4),
                _ => None,
            },
            _ => None,
        };
        if let Some(b) = button.filter(|_| m.dwExtraInfo != MAGIC) {
            let pressed = msg == WM_MBUTTONDOWN || msg == WM_XBUTTONDOWN;
            let mut st = STATE.lock().unwrap();
            let kind = if pressed { KeyKind::Down } else { KeyKind::Up };
            let ev = KeyEvent { kind, code: MOUSE_BASE + b, mods: mods(&st.down), repeat: false, chars: None };
            if let Some(f) = st.hook.as_mut() {
                if f(&ev) {
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// 只有快捷键用到鼠标键（或正在录制快捷键）时才装鼠标钩子。鼠标钩子会让全系统每一次鼠标移动/点击
/// 都先经过本进程：一旦本进程卡住，桌面上的点击就会全部卡住，而用 Raw Input 的游戏（如 Dota 2）不受影响，
/// 看起来像「鼠标还被游戏占着」。
static MOUSE_WANTED: AtomicBool = AtomicBool::new(false);
static HOOK_TID: AtomicU32 = AtomicU32::new(0);
const WM_SYNC_MOUSE: u32 = WM_APP + 1;

pub fn set_mouse_hook(on: bool) {
    if MOUSE_WANTED.swap(on, Ordering::SeqCst) == on {
        return;
    }
    let tid = HOOK_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_SYNC_MOUSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// 在钩子线程上按 MOUSE_WANTED 装上或卸下鼠标钩子；失败不影响键盘快捷键
unsafe fn sync_mouse_hook(cur: &mut Option<HHOOK>) {
    let want = MOUSE_WANTED.load(Ordering::SeqCst);
    if want && cur.is_none() {
        let module = GetModuleHandleW(None).ok();
        *cur = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module.map(Into::into), 0).ok();
    } else if !want {
        if let Some(h) = cur.take() {
            let _ = UnhookWindowsHookEx(h);
        }
    }
}

pub fn start_hook(f: HookFn) {
    STATE.lock().unwrap().hook = Some(f);
    std::thread::spawn(|| unsafe {
        let module = GetModuleHandleW(None).ok();
        if SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_proc), module.map(Into::into), 0).is_err() {
            return;
        }
        let mut mouse = None;
        sync_mouse_hook(&mut mouse);
        HOOK_TID.store(GetCurrentThreadId(), Ordering::SeqCst);
        // 发布线程 ID 之前 MOUSE_WANTED 可能刚变过，再对齐一次
        sync_mouse_hook(&mut mouse);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd.is_invalid() && msg.message == WM_SYNC_MOUSE {
                sync_mouse_hook(&mut mouse);
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

fn key_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: MAGIC },
        },
    }
}

fn send(inputs: &[INPUT]) {
    if !inputs.is_empty() {
        unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    }
}

/// 重放被吞掉的修饰键。会在钩子回调里被调用：回调里直接 SendInput 的话，注入的事件要再经过这个正在忙的
/// 钩子线程，会拖到 LowLevelHooksTimeout，所以交给专门线程按顺序发送
pub fn inject_key(code: u32, down: bool) {
    static TX: OnceLock<Mutex<Sender<(u32, bool)>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = channel::<(u32, bool)>();
        std::thread::spawn(move || {
            for (code, down) in rx {
                inject_key_now(code, down);
            }
        });
        Mutex::new(tx)
    });
    if let Ok(tx) = tx.lock() {
        let _ = tx.send((code, down));
    }
}

fn inject_key_now(code: u32, down: bool) {
    let flags = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
    send(&[key_input(code as u16, 0, flags)]);
}

pub(crate) fn backspace(n: usize) {
    let inputs: Vec<INPUT> = (0..n)
        .flat_map(|_| [key_input(0x08, 0, KEYBD_EVENT_FLAGS(0)), key_input(0x08, 0, KEYEVENTF_KEYUP)])
        .collect();
    send(&inputs);
}

pub(crate) fn type_text(text: &str) {
    let inputs: Vec<INPUT> = text
        .encode_utf16()
        .flat_map(|u| [key_input(0, u, KEYEVENTF_UNICODE), key_input(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)])
        .collect();
    send(&inputs);
}

/// 借剪贴板 + Ctrl+V 上屏。`Restore` 随后恢复原剪贴板（文本/图片）；`KeepText` 把这次写入留下。
/// 写入带 ExcludeClipboardContentFromMonitorProcessing 标记，不进系统剪贴板历史与云同步。
pub fn paste(text: &str, after: crate::AfterPaste) {
    let Ok(mut cb) = arboard::Clipboard::new() else {
        type_text(text);
        return;
    };
    let saved_text = if after == crate::AfterPaste::Restore { cb.get_text().ok() } else { None };
    let saved_image = if after == crate::AfterPaste::Restore && saved_text.is_none() { cb.get_image().ok() } else { None };
    if cb.set().exclude_from_monitoring().text(text).is_err() {
        type_text(text);
        return;
    }
    let seq = unsafe { GetClipboardSequenceNumber() };
    send(&[
        key_input(0x11, 0, KEYBD_EVENT_FLAGS(0)),
        key_input(0x56, 0, KEYBD_EVENT_FLAGS(0)),
        key_input(0x56, 0, KEYEVENTF_KEYUP),
        key_input(0x11, 0, KEYEVENTF_KEYUP),
    ]);
    if saved_text.is_none() && saved_image.is_none() {
        return;
    }
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        if unsafe { GetClipboardSequenceNumber() } != seq {
            return;
        }
        if let Ok(mut cb) = arboard::Clipboard::new() {
            if let Some(t) = saved_text {
                let _ = cb.set().exclude_from_monitoring().text(t);
            } else if let Some(i) = saved_image {
                let _ = cb.set().exclude_from_monitoring().image(i);
            }
        }
    });
}

/// 远程桌面的输出串行执行，避免两次粘贴的剪贴板互相覆盖
static REMOTE_IO: Mutex<()> = Mutex::new(());

/// 带扫描码、逐个间隔地按键：远控软件按扫描码转发，过快的连续按键可能被合并
fn remote_keys(keys: &[(u16, KEYBD_EVENT_FLAGS)], gap_ms: u64) {
    for &(vk, flags) in keys {
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
        send(&[key_input(vk, scan, flags)]);
        std::thread::sleep(Duration::from_millis(gap_ms));
    }
}

/// 等远控软件把剪贴板同步过去再按 Ctrl+V，按完再留出对端执行粘贴的时间，之后才能改剪贴板
fn remote_paste_now(delay_ms: u64) {
    std::thread::sleep(Duration::from_millis(delay_ms));
    let up = KEYEVENTF_KEYUP;
    remote_keys(&[(0x11, KEYBD_EVENT_FLAGS(0)), (0x56, KEYBD_EVENT_FLAGS(0)), (0x56, up), (0x11, up)], 30);
    std::thread::sleep(Duration::from_millis((delay_ms / 2).max(100)));
}

fn set_clipboard(text: &str) -> bool {
    arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)).is_ok()
}

/// 远程桌面窗口：远程软件只转发按键码，Unicode 字符事件和瞬间按下的 Ctrl+V 都到不了对端。
/// 先写剪贴板，等远程软件把剪贴板同步过去，再逐键按下带扫描码的 Ctrl+V；不恢复原剪贴板，以免同步回去覆盖
pub fn paste_remote(text: &str, delay_ms: u64) {
    let text = text.to_owned();
    std::thread::spawn(move || {
        let _io = REMOTE_IO.lock().unwrap();
        if set_clipboard(&text) {
            remote_paste_now(delay_ms);
        } else {
            paste(&text, crate::AfterPaste::Restore);
        }
    });
}

/// 远程边说边上屏的一步：退格 back 个字，再粘贴 tail（同步执行）
pub(crate) fn remote_edit(back: usize, tail: &str, delay_ms: u64) {
    let _io = REMOTE_IO.lock().unwrap();
    for _ in 0..back {
        remote_keys(&[(0x08, KEYBD_EVENT_FLAGS(0)), (0x08, KEYEVENTF_KEYUP)], 8);
    }
    if !tail.is_empty() && set_clipboard(tail) {
        remote_paste_now(delay_ms);
    }
}

/// 当前输入焦点的插入符屏幕坐标（物理像素）：先取 Win32 caret，再取 MSAA caret（Chromium 等）
pub fn caret() -> Option<Rect> {
    unsafe {
        let fg = GetForegroundWindow();
        let tid = GetWindowThreadProcessId(fg, None);
        let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        if GetGUIThreadInfo(tid, &mut gti).is_ok() && !gti.hwndCaret.is_invalid() {
            let r = gti.rcCaret;
            let mut p = POINT { x: r.left, y: r.top };
            if (r.right - r.left) + (r.bottom - r.top) > 0 && ClientToScreen(gti.hwndCaret, &mut p).as_bool() {
                return Some(Rect {
                    x: p.x as f64, y: p.y as f64,
                    w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64, physical: true,
                });
            }
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let hwnd = if gti.hwndFocus.is_invalid() { fg } else { gti.hwndFocus };
        let mut ptr = std::ptr::null_mut();
        AccessibleObjectFromWindow(hwnd, 0xFFFF_FFF8, &IAccessible::IID, &mut ptr).ok()?;
        let acc = IAccessible::from_raw(ptr);
        let (mut x, mut y, mut w, mut h) = (0, 0, 0, 0);
        acc.accLocation(&mut x, &mut y, &mut w, &mut h, &VARIANT::from(0i32)).ok()?;
        (w + h > 0).then_some(Rect { x: x as f64, y: y as f64, w: w as f64, h: h as f64, physical: true })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FrontApp(isize);

pub fn front_app() -> Option<FrontApp> {
    let h = unsafe { GetForegroundWindow() };
    (!h.is_invalid()).then_some(FrontApp(h.0 as isize))
}

pub fn secure_input() -> bool {
    false
}

/// 焦点处是否接受文本。取到插入符必定可输入；取不到时拿不准（微信、Windows Terminal 等自绘
/// 输入框不提供系统插入符），与 macOS 一致按可输入处理。只有能确认焦点在桌面、任务栏或
/// 资源管理器文件列表这类不收文字的地方时才返回 false，避免退格键送进去误删文件。
pub fn has_text_target() -> bool {
    if caret().is_some() {
        return true;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return false;
        }
        if matches!(class_name(fg).as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return false;
        }
        let tid = GetWindowThreadProcessId(fg, None);
        let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let focus = if GetGUIThreadInfo(tid, &mut gti).is_ok() && !gti.hwndFocus.is_invalid() { gti.hwndFocus } else { fg };
        // 焦点或其祖先是外壳文件视图（桌面图标、资源管理器文件列表）或列表/树控件：确定不收文字
        let mut h = focus;
        for _ in 0..8 {
            if h.is_invalid() {
                break;
            }
            if matches!(class_name(h).as_str(), "SHELLDLL_DefView" | "SysListView32" | "SysTreeView32") {
                return false;
            }
            match GetParent(h) {
                Ok(p) => h = p,
                Err(_) => break,
            }
        }
        true
    }
}

/// 全屏时不当作游戏的程序：浏览器全屏看视频不该换长按键
const FULLSCREEN_IGNORE: &[&str] = &[
    "chrome.exe", "msedge.exe", "firefox.exe", "brave.exe", "opera.exe", "vivaldi.exe", "arc.exe", "iexplore.exe",
    "360se.exe", "360chrome.exe", "360chromex.exe", "qqbrowser.exe", "sogouexplorer.exe", "2345explorer.exe",
    "liebao.exe", "maxthon.exe", "quark.exe", "explorer.exe",
];

/// 前台是不是全屏程序（独占全屏或无边框全屏），浏览器除外。
/// 判断方法：没有标题栏，且窗口盖住了所在显示器（最大化的普通窗口有标题栏，不算）。
pub fn fullscreen_app() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return false;
        }
        if matches!(class_name(fg).as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return false;
        }
        if GetWindowLongW(fg, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0 {
            return false;
        }
        let mut r = Default::default();
        if GetWindowRect(fg, &mut r).is_err() {
            return false;
        }
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        if r.left > m.left || r.top > m.top || r.right < m.right || r.bottom < m.bottom {
            return false;
        }
        let exe = FrontApp(fg.0 as isize).exe_name().unwrap_or_default();
        !FULLSCREEN_IGNORE.contains(&exe.as_str())
    }
}

fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// 只写剪贴板，不发 Ctrl+V，也不恢复原内容：焦点没有输入框时把文字留在这里
pub fn copy(text: &str) {
    if let Ok(mut cb) = arboard::Clipboard::new() {
        let _ = cb.set_text(text);
    }
}

/// 定稿留在剪贴板：排除系统剪贴板历史与云同步，只写一次。
pub fn copy_output(text: &str) {
    if let Ok(mut cb) = arboard::Clipboard::new() {
        let _ = cb.set().exclude_from_monitoring().text(text);
    }
}

impl FrontApp {
    pub fn activate(&self) {
        unsafe {
            let _ = SetForegroundWindow(HWND(self.0 as *mut _));
        }
    }

    /// 窗口所属进程的 exe 文件名（小写），如 notepad.exe
    pub fn exe_name(&self) -> Option<String> {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(HWND(self.0 as *mut _), Some(&mut pid));
            if pid == 0 {
                return None;
            }
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
            let _ = CloseHandle(h);
            r.ok()?;
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            path.rsplit('\\').next().map(str::to_lowercase)
        }
    }
}

struct AudioCom(bool);

impl Drop for AudioCom {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

thread_local! {
    // 音量后端固定在独立 worker 线程；COM 只初始化一次，避免每个 20ms fade 帧重复增加 COM 引用计数。
    static AUDIO_COM: AudioCom = AudioCom(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() });
}

fn init_audio_com() -> bool {
    AUDIO_COM.with(|com| com.0)
}

fn audio_device(id: Option<&str>) -> Option<IMMDevice> {
    if !init_audio_com() {
        return None;
    }
    let enumerator: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()? };
    match id {
        None => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia).ok() },
        Some(id) => {
            let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())).ok() }
        }
    }
}

fn device_id(device: &IMMDevice) -> Option<String> {
    let raw = unsafe { device.GetId().ok()? };
    let id = unsafe { raw.to_string().ok() };
    unsafe { CoTaskMemFree(Some(raw.0 as *const std::ffi::c_void)) };
    id
}

fn endpoint(device: &IMMDevice) -> Option<IAudioEndpointVolume> {
    unsafe { device.Activate(CLSCTX_ALL, None).ok() }
}

fn output_snapshot(device: IMMDevice) -> Option<OutputVolumeSnapshot> {
    let device_id = device_id(&device)?;
    let endpoint = endpoint(&device)?;
    let value = unsafe { endpoint.GetMasterVolumeLevelScalar().ok()? };
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return None;
    }
    let muted = unsafe { endpoint.GetMute().ok() }.map(|v| v.as_bool());
    Some(OutputVolumeSnapshot {
        device_id,
        native_id: 0,
        muted,
        values: vec![OutputVolumeValue { element: 0, value }],
    })
}

pub(crate) fn output_volume_default() -> Option<OutputVolumeSnapshot> {
    output_snapshot(audio_device(None)?)
}

pub(crate) fn output_volume_for(original: &OutputVolumeSnapshot) -> Option<OutputVolumeSnapshot> {
    let current = output_snapshot(audio_device(Some(&original.device_id))?)?;
    current.same_device(original).then_some(current)
}

pub(crate) fn output_volume_write(
    desired: &OutputVolumeSnapshot,
    expected: &OutputVolumeSnapshot,
) -> Option<OutputVolumeSnapshot> {
    if !desired.same_device(expected) || desired.values.len() != 1 || expected.values.len() != 1 {
        return None;
    }
    let device = audio_device(Some(&expected.device_id))?;
    let current = output_snapshot(device.clone())?;
    if !current.matches(expected) {
        return None;
    }
    let endpoint = endpoint(&device)?;
    unsafe { endpoint.SetMasterVolumeLevelScalar(desired.values[0].value.clamp(0.0, 1.0), std::ptr::null()).ok()? };
    let actual = output_snapshot(device)?;
    // Endpoint 可能量化 master scalar；平台写成功后保留实际回读值，后续用它区分 VoiceKey 自己的状态与用户手调。
    let same_mute = actual.muted.is_none() || expected.muted.is_none() || actual.muted == expected.muted;
    (actual.same_device(desired) && same_mute).then_some(actual)
}

pub mod perm {
    use super::MicStatus;

    pub fn accessibility(_prompt: bool) -> bool {
        true
    }
    pub fn mic() -> MicStatus {
        MicStatus::Granted
    }
    pub fn request_mic() {}
    pub fn open_accessibility() {}
    pub fn open_mic() {
        let _ = std::process::Command::new("cmd").args(["/C", "start", "ms-settings:privacy-microphone"]).spawn();
    }
}

pub mod keys {
    use crate::{HoldKey, Special, ALT, CTRL, META, MOUSE_BASE, SHIFT};

    pub fn modifier(code: u32) -> Option<(u8, &'static str)> {
        Some(match code {
            0xA0 => (SHIFT, "左 Shift"),
            0xA1 => (SHIFT, "右 Shift"),
            0xA2 => (CTRL, "左 Ctrl"),
            0xA3 => (CTRL, "右 Ctrl"),
            0xA4 => (ALT, "左 Alt"),
            0xA5 => (ALT, "右 Alt"),
            0x5B => (META, "左 Win"),
            0x5C => (META, "右 Win"),
            _ => return None,
        })
    }

    pub fn special(code: u32) -> Option<Special> {
        Some(match code {
            0x1B => Special::Escape,
            0x0D => Special::Enter,
            0x09 => Special::Tab,
            0x26 => Special::Up,
            0x28 => Special::Down,
            0x31..=0x39 => Special::Digit((code - 0x30) as u8),
            _ => return None,
        })
    }

    pub fn is_function_key(code: u32) -> bool {
        (0x70..=0x87).contains(&code)
    }

    pub fn special_name(code: u32) -> Option<&'static str> {
        const F: [&str; 24] = [
            "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
            "F13", "F14", "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
        ];
        if is_function_key(code) {
            return Some(F[(code - 0x70) as usize]);
        }
        Some(match code {
            0x20 => "Space",
            0x0D => "Enter",
            0x09 => "Tab",
            0x08 => "Backspace",
            0x2E => "Delete",
            0x1B => "Esc",
            0x25 => "←",
            0x27 => "→",
            0x28 => "↓",
            0x26 => "↑",
            0x24 => "Home",
            0x23 => "End",
            0x21 => "PgUp",
            0x22 => "PgDn",
            _ => return None,
        })
    }

    pub fn hold_keys() -> &'static [HoldKey] {
        &[
            HoldKey { id: "rightAlt", code: 0xA5, name: "右 Alt" },
            HoldKey { id: "rightCtrl", code: 0xA3, name: "右 Ctrl" },
            HoldKey { id: "rightShift", code: 0xA1, name: "右 Shift" },
            HoldKey { id: "leftAlt", code: 0xA4, name: "左 Alt" },
            HoldKey { id: "leftCtrl", code: 0xA2, name: "左 Ctrl" },
            HoldKey { id: "leftShift", code: 0xA0, name: "左 Shift" },
            HoldKey { id: "middleMouse", code: MOUSE_BASE + 2, name: "鼠标中键" },
        ]
    }
}
