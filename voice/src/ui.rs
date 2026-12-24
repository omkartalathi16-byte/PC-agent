//! The shortcut key and the tray icon with its menu. The sun at the top of
//! the screen is in sign.rs.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::OnceLock;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::sign::{self, Look, Mode};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event {
    /// Shortcut key or tray icon: start or stop listening.
    Toggle,
    /// Esc twice: stop, whatever it is doing.
    Stop,
    Quit,
}

static EVENTS: OnceLock<Sender<Event>> = OnceLock::new();
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static LISTENING: AtomicBool = AtomicBool::new(false);
/// Keeps a choice from the menu: the name of the setting and its new value.
type Keep = Box<dyn Fn(&str, serde_json::Value) + Send + Sync>;
static KEEP: OnceLock<Keep> = OnceLock::new();

const TRAY: u32 = WM_APP + 1;
const REFRESH: u32 = WM_APP + 2;
const QUIT: u32 = WM_APP + 3;
/// From pc-agent, which watches the keyboard: the person pressed Esc twice.
/// With 1 if that has stopped an AI.
const STOP: u32 = WM_APP + 4;
const PLACED: u32 = WM_APP + 5;
const MENU_TOGGLE: usize = 1;
const MENU_QUIT: usize = 2;
const MENU_IDLE: usize = 3;
const MENU_BACK: usize = 4;
/// The looks, in the order of Look::ALL.
const MENU_LOOKS: usize = 10;

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn post(message: u32) {
    let h = WINDOW.load(Ordering::SeqCst);
    if h != 0 {
        let _ = unsafe { PostMessageW(HWND(h as _), message, WPARAM(0), LPARAM(0)) };
    }
}

/// The microphone is on or off: colours the sun and the tray icon.
pub fn listening(on: bool) {
    LISTENING.store(on, Ordering::SeqCst);
    sign::mode(if on { Mode::On } else { Mode::Off });
    post(REFRESH);
}

pub fn quit() {
    post(QUIT);
}

pub fn alert(text: &str) {
    unsafe { MessageBoxW(None, PCWSTR(wide(text).as_ptr()), w!("PC voice"), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND) };
}

/// "ctrl+alt+m" as RegisterHotKey wants it.
pub fn parse_hotkey(text: &str) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    let mut mods = MOD_NOREPEAT;
    let mut key = None;
    for part in text.to_lowercase().split('+').map(str::trim) {
        match part {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "windows" => mods |= MOD_WIN,
            _ if key.is_some() => return None,
            "space" => key = Some(0x20),
            "home" => key = Some(0x24),
            _ => {
                let mut c = part.chars();
                key = match (c.next()?, c.as_str()) {
                    (c, "") if c.is_ascii_alphanumeric() => Some(c.to_ascii_uppercase() as u32),
                    ('f', n) => n.parse::<u32>().ok().filter(|n| (1..=24).contains(n)).map(|n| 0x6F + n),
                    _ => return None,
                };
            }
        }
    }
    // A bare letter as a shortcut would swallow that letter everywhere.
    let bare = mods == MOD_NOREPEAT;
    key.filter(|k| !bare || (0x70..=0x87).contains(k) || *k == 0x24).map(|k| (mods, k))
}

/// The Copilot key arrives as Win+Shift+F23.
fn is_copilot(text: &str) -> bool {
    let plain: String = text.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    matches!(plain.as_str(), "copilot" | "win+shift+f23" | "shift+win+f23")
}

const F23: u32 = 0x86;
static KEY_IS_DOWN: AtomicBool = AtomicBool::new(false);

/// Windows keeps the Copilot key for itself, so it cannot be registered like
/// other shortcuts. This sees the key first and does not pass it on.
unsafe extern "system" fn watch_keys(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let key = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        if key.vkCode == F23 {
            if key.flags.0 & LLKHF_UP.0 != 0 {
                KEY_IS_DOWN.store(false, Ordering::SeqCst);
            } else if !KEY_IS_DOWN.swap(true, Ordering::SeqCst) {
                // Without another key in between, letting go of Win opens the
                // Start menu. 0xE8 is a key that does nothing.
                let nothing = |flags| INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0xE8), dwFlags: flags, ..Default::default() } },
                };
                SendInput(&[nothing(KEYBD_EVENT_FLAGS(0)), nothing(KEYEVENTF_KEYUP)], std::mem::size_of::<INPUT>() as i32);
                send(Event::Toggle);
            }
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// The window the user is in, as pc-agent names it.
pub fn front() -> String {
    (unsafe { GetForegroundWindow() }.0 as isize).to_string()
}

/// How long since the keyboard or mouse was last used.
pub fn idle_ms() -> u32 {
    let mut last = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        if !GetLastInputInfo(&mut last).as_bool() {
            return u32::MAX;
        }
        windows::Win32::System::SystemInformation::GetTickCount().wrapping_sub(last.dwTime)
    }
}

/// Runs the window until Quit. Call on the main thread.
pub fn run(hotkey: &str, look: Look, idle: bool, place: Option<(i32, i32)>, keep: Keep, events: Sender<Event>) -> Result<(), String> {
    // One shortcut, or several with commas: "copilot, ctrl+alt+m".
    let copilot = hotkey.split(',').any(is_copilot);
    let keys = hotkey.split(',').filter(|k| !is_copilot(k)).map(|k| {
        parse_hotkey(k).ok_or(format!("\"{}\" is not a shortcut key I understand; use copilot, home or something like ctrl+alt+m", k.trim()))
    });
    let keys = keys.collect::<Result<Vec<_>, _>>()?;
    let _ = EVENTS.set(events);
    let _ = KEEP.set(keep);
    let fail = |e: windows::core::Error| format!("cannot create the window: {e}");
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance: HINSTANCE = GetModuleHandleW(None).map_err(fail)?.into();
        let class = WNDCLASSW { lpfnWndProc: Some(window_proc), hInstance: instance, lpszClassName: w!("PcVoiceKeys"), ..Default::default() };
        RegisterClassW(&class);
        // Never shown. It gets the shortcut key and the clicks on the tray icon.
        let h = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, class.lpszClassName, w!("PC voice"), WS_POPUP, 0, 0, 0, 0, None, None, instance, None)
            .map_err(fail)?;
        WINDOW.store(h.0 as isize, Ordering::SeqCst);
        let mut ready = 0;
        if copilot && SetWindowsHookExW(WH_KEYBOARD_LL, Some(watch_keys), instance, 0).is_ok() {
            ready += 1;
        }
        for (i, (mods, key)) in keys.iter().enumerate() {
            ready += RegisterHotKey(h, 1 + i as i32, *mods, *key).is_ok() as i32;
        }
        if ready == 0 {
            return Err(format!("the shortcut {hotkey} is already used by another program; choose another one in voice.json"));
        }
        tray(h, NIM_ADD);
        sign::start(look, idle, place, || post(PLACED));
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            DispatchMessageW(&m);
        }
        tray(h, NIM_DELETE);
    }
    Ok(())
}

/// The symbol as it is on the screen: pale while the microphone is off, orange
/// while it is on.
unsafe fn symbol(on: bool) -> HICON {
    const N: i32 = 32;
    let mask = [0u8; (N * N / 8) as usize];
    CreateIcon(None, N, N, 1, 32, mask.as_ptr(), sign::small(on, N as usize).as_ptr()).unwrap_or_default()
}

unsafe fn tray(h: HWND, action: NOTIFY_ICON_MESSAGE) {
    let on = LISTENING.load(Ordering::SeqCst);
    let icon = symbol(on);
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: h,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: TRAY,
        hIcon: icon,
        ..Default::default()
    };
    let tip = if on { "PC voice: listening" } else { "PC voice: microphone off" };
    for (to, from) in data.szTip.iter_mut().zip(wide(tip)) {
        *to = from;
    }
    let _ = Shell_NotifyIconW(action, &data);
    let _ = DestroyIcon(icon); // the tray keeps its own copy
}

unsafe fn menu(h: HWND) {
    let Ok(m) = CreatePopupMenu() else { return };
    let on = LISTENING.load(Ordering::SeqCst);
    let _ = AppendMenuW(m, MF_STRING, MENU_TOGGLE, if on { w!("Stop listening") } else { w!("Start listening") });
    let checked = |yes| if yes { MF_CHECKED } else { MF_UNCHECKED };
    if let Ok(looks) = CreatePopupMenu() {
        for (i, (look, _, name)) in Look::ALL.iter().enumerate() {
            let _ = AppendMenuW(looks, MF_STRING | checked(*look == sign::look()), MENU_LOOKS + i, PCWSTR(wide(name).as_ptr()));
        }
        // The big menu takes the small one with it when it is destroyed.
        let _ = AppendMenuW(m, MF_POPUP, looks.0 as usize, w!("Symbol"));
    }
    let _ = AppendMenuW(m, MF_STRING | checked(sign::idle()), MENU_IDLE, w!("Show it when off"));
    let _ = AppendMenuW(m, if sign::place().is_some() { MF_STRING } else { MF_STRING | MF_GRAYED }, MENU_BACK, w!("Put it back at the top"));
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(m, MF_STRING, MENU_QUIT, w!("Quit"));
    let mut at = POINT::default();
    let _ = GetCursorPos(&mut at);
    let _ = SetForegroundWindow(h); // or the menu would not close when clicking elsewhere
    let _ = TrackPopupMenu(m, TPM_RIGHTBUTTON, at.x, at.y, 0, h, None);
    let _ = DestroyMenu(m);
}

/// Where it is, as it stands in voice.json.
fn place() -> serde_json::Value {
    sign::place().map_or(serde_json::json!([]), |(x, y)| serde_json::json!([x, y]))
}

fn keep(setting: &str, value: serde_json::Value) {
    if let Some(keep) = KEEP.get() {
        keep(setting, value);
    }
}

fn chosen(item: usize) {
    let (setting, value) = match item {
        MENU_TOGGLE => return send(Event::Toggle),
        MENU_QUIT => return send(Event::Quit),
        MENU_IDLE => {
            sign::set_idle(!sign::idle());
            ("circle_when_off", sign::idle().into())
        }
        MENU_BACK => {
            sign::set_place(None);
            ("place", place())
        }
        _ => {
            let Some((look, name, _)) = item.checked_sub(MENU_LOOKS).and_then(|i| Look::ALL.get(i)) else { return };
            sign::set_look(*look);
            sign::preview();
            post(REFRESH); // the icon next to the clock shows it too
            ("look", (*name).into())
        }
    };
    keep(setting, value);
}

fn send(event: Event) {
    if let Some(events) = EVENTS.get() {
        let _ = events.send(event);
    }
}

unsafe extern "system" fn window_proc(h: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match message {
        WM_HOTKEY => send(Event::Toggle),
        TRAY if lp.0 as u32 == WM_LBUTTONUP => send(Event::Toggle),
        TRAY if lp.0 as u32 == WM_RBUTTONUP => menu(h),
        WM_COMMAND => chosen(wp.0 & 0xFFFF),
        REFRESH => tray(h, NIM_MODIFY),
        PLACED => keep("place", place()),
        STOP if sign::active() => send(Event::Stop),
        STOP if wp.0 != 0 => sign::say("Stopped"),
        QUIT => PostQuitMessage(0),
        _ => return DefWindowProcW(h, message, wp, lp),
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_names() {
        assert_eq!(parse_hotkey("Ctrl+Alt+M"), Some((MOD_NOREPEAT | MOD_CONTROL | MOD_ALT, 'M' as u32)));
        assert_eq!(parse_hotkey("win + shift + space"), Some((MOD_NOREPEAT | MOD_WIN | MOD_SHIFT, 0x20)));
        assert_eq!(parse_hotkey("f9"), Some((MOD_NOREPEAT, 0x78)));
        assert_eq!(parse_hotkey("home"), Some((MOD_NOREPEAT, 0x24)));
        assert_eq!(parse_hotkey("Home"), Some((MOD_NOREPEAT, 0x24)));
        assert_eq!(parse_hotkey("ctrl+home"), Some((MOD_NOREPEAT | MOD_CONTROL, 0x24)));
        assert!(is_copilot("Copilot") && is_copilot(" win + shift + f23") && !is_copilot("ctrl+alt+m"));
        for bad in ["m", "", "ctrl+", "ctrl+alt", "ctrl+a+b", "ctrl+f99", "ctrl+banana"] {
            assert_eq!(parse_hotkey(bad), None, "{bad}");
        }
    }
}
