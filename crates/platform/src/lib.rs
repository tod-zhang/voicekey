//! 平台相关能力：全局键盘/鼠标按键钩子、模拟输入、光标位置、权限

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac as imp;
#[cfg(windows)]
mod win;
#[cfg(windows)]
use win as imp;

use std::sync::{Arc, Condvar, Mutex};

mod volume;

pub use imp::{
    caret, copy, copy_output, front_app, fullscreen_app, has_text_target, inject_key, paste, paste_remote, secure_input, set_mouse_hook, start_hook,
    FrontApp,
};
pub use volume::OutputVolumeDucker;

/// 借剪贴板粘贴之后，剪贴板里留下什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterPaste {
    /// 恢复粘贴前的内容。
    Restore,
    /// 留下刚上屏的文字，不再恢复。
    KeepText,
}

pub const CTRL: u8 = 1;
pub const ALT: u8 = 2;
pub const SHIFT: u8 = 4;
pub const META: u8 = 8;
pub const FN: u8 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    Down,
    Up,
    /// 修饰键状态变化，true 为按下
    Modifier(bool),
}

#[derive(Clone, Debug)]
pub struct KeyEvent {
    pub kind: KeyKind,
    /// 平台原生键码（macOS virtual keycode / Windows VK）；鼠标按键为 MOUSE_BASE + 序号
    pub code: u32,
    /// 事件发生时按住的修饰键（CTRL|ALT|SHIFT|META|FN）
    pub mods: u8,
    pub repeat: bool,
    /// 按键产生的字符（仅 Down 事件，用于显示快捷键名）
    pub chars: Option<String>,
}

/// 返回 true 表示吞掉该事件
pub type HookFn = Box<dyn FnMut(&KeyEvent) -> bool + Send>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Special {
    Escape,
    Enter,
    Tab,
    Up,
    Down,
    Digit(u8),
}

pub use imp::keys::{hold_keys, is_function_key, modifier, special};

/// 鼠标按键的伪键码基数：不与 macOS keycode / Windows VK（均 < 256）冲突。
/// 键码 = MOUSE_BASE + 按键序号（2 中键，3 侧键后退，4 侧键前进，更大的为多键鼠标的其他按键）。
/// 左右键不会上报，避免误伤正常点击。
pub const MOUSE_BASE: u32 = 0x1_0000;

/// 鼠标按键的序号；不是鼠标键时为 None
pub fn mouse_button(code: u32) -> Option<u32> {
    code.checked_sub(MOUSE_BASE).filter(|b| (2..32).contains(b))
}

pub fn is_mouse_button(code: u32) -> bool {
    mouse_button(code).is_some()
}

fn mouse_name(button: u32) -> String {
    match button {
        2 => "鼠标中键".into(),
        3 => "鼠标侧键（后退）".into(),
        4 => "鼠标侧键（前进）".into(),
        n => format!("鼠标按键 {}", n + 1),
    }
}

/// 长按说话可选的修饰键
pub struct HoldKey {
    pub id: &'static str,
    pub code: u32,
    pub name: &'static str,
}

pub fn key_name(e: &KeyEvent) -> String {
    if let Some(b) = mouse_button(e.code) {
        return mouse_name(b);
    }
    if let Some((_, n)) = modifier(e.code) {
        return n.into();
    }
    imp::keys::special_name(e.code)
        .map(String::from)
        .or_else(|| e.chars.as_ref().map(|c| c.trim().to_uppercase()).filter(|c| !c.is_empty()))
        .unwrap_or_else(|| format!("#{}", e.code))
}

/// 修饰键前缀，如 ⌃⌥⇧⌘ / Ctrl+Alt+Shift+Win+
pub fn mods_prefix(m: u8) -> String {
    let mut s = String::new();
    let table: &[(u8, &str)] = if cfg!(target_os = "macos") {
        &[(CTRL, "⌃"), (ALT, "⌥"), (SHIFT, "⇧"), (META, "⌘")]
    } else {
        &[(CTRL, "Ctrl+"), (ALT, "Alt+"), (SHIFT, "Shift+"), (META, "Win+")]
    };
    for (f, n) in table {
        if m & f != 0 {
            s.push_str(n);
        }
    }
    s
}

#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// true：物理像素（Windows）；false：逻辑点（macOS）
    pub physical: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicStatus {
    Granted,
    Denied,
    Undetermined,
}

/// 系统权限（Windows 无需授权，恒为已授权）
pub mod perm {
    pub use crate::imp::perm::*;
}

/// 边说边上屏：与已打出的文本比对，退格删掉分歧部分再补打新内容（不经剪贴板）
#[derive(Default)]
pub struct Typer {
    typed: Vec<char>,
    done: bool,
}

impl Typer {
    pub fn update(&mut self, text: &str) {
        if self.done {
            return;
        }
        let next: Vec<char> = text.chars().collect();
        let common = self.typed.iter().zip(&next).take_while(|(a, b)| a == b).count();
        imp::backspace(self.typed.len() - common);
        let tail: String = next[common..].iter().collect();
        if !tail.is_empty() {
            imp::type_text(&tail);
        }
        self.typed = next;
    }

    pub fn finish(&mut self) {
        self.done = true;
    }
}

/// 远程桌面里的边说边上屏：远控软件不转发字符事件，改为退格删掉分歧部分、新增部分经剪贴板粘贴。
/// 每次粘贴都要等剪贴板同步，放到后台线程串行执行；期间到达的中间结果只保留最新一条
pub struct RemoteTyper {
    shared: Arc<(Mutex<RemoteState>, Condvar)>,
}

#[derive(Default)]
struct RemoteState {
    target: Vec<char>,
    /// 不再接收新内容，追平最新结果后退出
    finished: bool,
    /// 未 finish 就被丢弃：立即停止
    abandoned: bool,
}

impl RemoteTyper {
    pub fn new(delay_ms: u64) -> Self {
        let shared = Arc::new((Mutex::new(RemoteState::default()), Condvar::new()));
        let sh = shared.clone();
        std::thread::spawn(move || {
            let mut typed: Vec<char> = Vec::new();
            loop {
                let target = {
                    let (m, cv) = &*sh;
                    let mut s = m.lock().unwrap();
                    while s.target == typed && !s.finished && !s.abandoned {
                        s = cv.wait(s).unwrap();
                    }
                    if s.abandoned || s.target == typed {
                        return;
                    }
                    s.target.clone()
                };
                let common = typed.iter().zip(&target).take_while(|(a, b)| a == b).count();
                let tail: String = target[common..].iter().collect();
                imp::remote_edit(typed.len() - common, &tail, delay_ms);
                typed = target;
            }
        });
        Self { shared }
    }

    pub fn update(&mut self, text: &str) {
        let (m, cv) = &*self.shared;
        let mut s = m.lock().unwrap();
        if !s.finished {
            s.target = text.chars().collect();
            cv.notify_one();
        }
    }

    pub fn finish(&mut self) {
        let (m, cv) = &*self.shared;
        m.lock().unwrap().finished = true;
        cv.notify_one();
    }
}

impl Drop for RemoteTyper {
    fn drop(&mut self) {
        let (m, cv) = &*self.shared;
        let mut s = m.lock().unwrap();
        if !s.finished {
            s.abandoned = true;
        }
        cv.notify_one();
    }
}
