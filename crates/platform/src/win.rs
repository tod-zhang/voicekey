use crate::{HookFn, KeyEvent, KeyKind, MicStatus, Rect, ALT, CTRL, META, SHIFT};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use windows::core::{Interface, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{AccessibleObjectFromWindow, IAccessible};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_CHAR, MAPVK_VK_TO_VSC, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEINPUT,
    VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetGUIThreadInfo, GetMessageW, GetWindowThreadProcessId,
    PostThreadMessageW, SetForegroundWindow, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    GUITHREADINFO, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP,
    WM_KEYDOWN, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_SYSKEYDOWN,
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

/// 鼠标中键按下/松开当作修饰键事件交给同一个钩子（键码 VK_MBUTTON）
unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let msg = wparam.0 as u32;
    if code == HC_ACTION as i32 && (msg == WM_MBUTTONDOWN || msg == WM_MBUTTONUP) {
        let m = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        if m.dwExtraInfo != MAGIC {
            let mut st = STATE.lock().unwrap();
            let pressed = msg == WM_MBUTTONDOWN;
            let ev = KeyEvent {
                kind: KeyKind::Modifier(pressed),
                code: keys::MOUSE_MIDDLE,
                mods: mods(&st.down),
                repeat: false,
                chars: None,
            };
            if let Some(f) = st.hook.as_mut() {
                if f(&ev) {
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// 只有长按键设成鼠标中键时才装鼠标钩子。鼠标钩子会让全系统每一次鼠标移动/点击都先经过本进程：
/// 一旦本进程卡住，桌面上的点击就会全部卡住，而用 Raw Input 的游戏（如 Dota 2）不受影响，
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

/// 重放按键。会在钩子回调里被调用：回调里直接 SendInput 的话，注入的事件要再经过这个正在忙的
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
    if code == keys::MOUSE_MIDDLE {
        let flags = if down { MOUSEEVENTF_MIDDLEDOWN } else { MOUSEEVENTF_MIDDLEUP };
        let mi = MOUSEINPUT { dwFlags: flags, dwExtraInfo: MAGIC, ..Default::default() };
        send(&[INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } }]);
        return;
    }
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

/// 借剪贴板 + Ctrl+V 上屏，随后恢复原剪贴板（文本/图片）
pub fn paste(text: &str) {
    let Ok(mut cb) = arboard::Clipboard::new() else {
        type_text(text);
        return;
    };
    let saved_text = cb.get_text().ok();
    let saved_image = if saved_text.is_none() { cb.get_image().ok() } else { None };
    if cb.set_text(text).is_err() {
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
                let _ = cb.set_text(t);
            } else if let Some(i) = saved_image {
                let _ = cb.set_image(i);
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
            paste(&text);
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
    use crate::{HoldKey, Special, ALT, CTRL, META, SHIFT};

    /// VK_MBUTTON
    pub const MOUSE_MIDDLE: u32 = 0x04;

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
            MOUSE_MIDDLE => (0, "鼠标中键"),
            _ => return None,
        })
    }

    pub fn special(code: u32) -> Option<Special> {
        Some(match code {
            0x1B => Special::Escape,
            0x0D => Special::Enter,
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
            HoldKey { id: "middleMouse", code: MOUSE_MIDDLE, name: "鼠标中键" },
        ]
    }
}
