//! Real mouse and keyboard input. Used only when an app cannot be driven in
//! the background.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread::{self, sleep};
use std::time::Duration;

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount;

use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, GetSystemMetrics, SetWindowsHookExW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_UP, MB_ICONHAND, MSG,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WH_KEYBOARD_LL,
};

use crate::turn;

/// Written on every key and mouse event sent from here, to tell our own Esc
/// from one the person presses.
const MARK: usize = 0x5043_4147;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// An error once the person has stopped the AI or the request was cancelled.
fn go_on() -> Result<(), String> {
    turn::halted().map_or(Ok(()), |why| Err(why.into()))
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: MARK } },
    }
}

fn key(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: MARK } },
    }
}

/// When this program last used the keyboard or mouse itself.
static OURS: AtomicU32 = AtomicU32::new(0);

/// Someone used the keyboard or mouse in the last seconds, not counting us.
pub fn person_busy() -> bool {
    let mut last = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    if !unsafe { GetLastInputInfo(&mut last) }.as_bool() {
        return false;
    }
    let ours = OURS.load(Ordering::SeqCst);
    // Windows notes the time a moment after or before we do.
    let by_us = ours != 0 && last.dwTime.wrapping_sub(ours) as i32 <= 60;
    !by_us && unsafe { GetTickCount() }.wrapping_sub(last.dwTime) < 2500
}

fn send(inputs: &[INPUT]) -> Result<(), String> {
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    OURS.store(unsafe { GetTickCount() }, Ordering::SeqCst);
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err("Windows blocked the input (locked screen, permission prompt, or an admin window)".into())
    }
}

/// A mouse event that moves nothing. It makes this process the last one that
/// sent input, which is what Windows checks before allowing a focus change.
pub fn nudge() {
    let _ = send(&[mouse(0, 0, 0, MOUSEEVENTF_MOVE)]);
}

fn move_event(x: i32, y: i32) -> INPUT {
    let (ox, oy, w, h) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
        )
    };
    // +half a pixel so rounding never lands on the neighbour.
    let ax = (((x - ox) as f64 + 0.5) * 65536.0 / w as f64) as i32;
    let ay = (((y - oy) as f64 + 0.5) * 65536.0 / h as f64) as i32;
    mouse(ax, ay, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)
}

/// Where this program last put the mouse pointer.
static PUT: Mutex<Option<(i32, i32)>> = Mutex::new(None);

fn move_to(x: i32, y: i32) -> Result<(), String> {
    *lock(&PUT) = Some((x, y));
    send(&[move_event(x, y)])
}

/// The pointer is where our own last click left it, so the person did not
/// point at anything.
pub fn left_by_us(at: (i32, i32)) -> bool {
    lock(&PUT).is_some_and(|p| (p.0 - at.0).abs() <= 2 && (p.1 - at.1).abs() <= 2)
}

pub fn click(x: i32, y: i32, button: &str, double: bool) -> Result<(), String> {
    go_on()?;
    let (down, up) = match button {
        "left" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        other => return Err(format!("unknown mouse button \"{other}\"; use left, right or middle")),
    };
    move_to(x, y)?;
    sleep(Duration::from_millis(15)); // hover effects must settle before the press
    let mut events = vec![mouse(0, 0, 0, down), mouse(0, 0, 0, up)];
    if double {
        events.extend_from_within(..);
    }
    send(&events)
}

/// Press at the first point, move through the others, let go at the last one.
pub fn drag(points: &[(i32, i32)], button: &str, mine: impl Fn() -> bool) -> Result<(), String> {
    let (down, up) = match button {
        "left" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        other => return Err(format!("unknown mouse button \"{other}\" for a drag; use left or right")),
    };
    let (x, y) = *points.first().ok_or("drag needs points")?;
    go_on()?;
    move_to(x, y)?;
    sleep(Duration::from_millis(30));
    send(&[mouse(0, 0, 0, down)])?;
    let run = || {
        sleep(Duration::from_millis(30));
        for pair in points.windows(2) {
            let ((ax, ay), (bx, by)) = (pair[0], pair[1]);
            // Apps ignore a jump; they want to see the pointer travel.
            let steps = ((bx - ax).abs().max((by - ay).abs()) / 12).clamp(2, 60);
            for i in 1..=steps {
                go_on()?;
                if !mine() {
                    return Err("another window took the focus, so the drag was stopped".to_string());
                }
                move_to(ax + (bx - ax) * i / steps, ay + (by - ay) * i / steps)?;
                sleep(Duration::from_millis(5));
            }
        }
        sleep(Duration::from_millis(30));
        Ok(())
    };
    let result = run();
    // Never leave the button held down, whatever happened.
    send(&[mouse(0, 0, 0, up)])?;
    result
}

/// Positive notches scroll up, negative scroll down.
pub fn wheel(x: i32, y: i32, notches: i32) -> Result<(), String> {
    go_on()?;
    move_to(x, y)?;
    let step = if notches > 0 { 120 } else { -120 };
    for _ in 0..notches.abs().min(50) {
        go_on()?;
        send(&[mouse(0, 0, step, MOUSEEVENTF_WHEEL)])?;
        sleep(Duration::from_millis(8));
    }
    Ok(())
}

/// Types into whatever has the focus, as long as `mine` says it is still the
/// right window. Someone may click elsewhere at any moment.
pub fn text(value: &str, mine: impl Fn() -> bool) -> Result<(), String> {
    let mut events = Vec::new();
    for c in value.replace("\r\n", "\n").chars() {
        match c {
            '\n' | '\r' => events.extend(tap(VK_RETURN.0)),
            '\t' => events.extend(tap(VK_TAB.0)),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    events.push(key(0, *unit, KEYEVENTF_UNICODE));
                    events.push(key(0, *unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
            }
        }
    }
    // Small bursts: some apps drop keys when hundreds arrive at once.
    for (i, chunk) in events.chunks(40).enumerate() {
        go_on()?;
        if !mine() {
            return Err(format!("another window took the focus, so typing stopped after about {} of {} characters", i * 20, value.chars().count()));
        }
        send(chunk)?;
        sleep(Duration::from_millis(4));
    }
    Ok(())
}

fn extended(vk: u16) -> KEYBD_EVENT_FLAGS {
    // Arrows, Home/End, PageUp/Down, Insert, Delete, Win, Apps and media keys.
    if matches!(vk, 0x21..=0x28 | 0x2D | 0x2E | 0x5B..=0x5D | 0xAD..=0xB3) {
        KEYEVENTF_EXTENDEDKEY
    } else {
        KEYBD_EVENT_FLAGS(0)
    }
}

/// VS Code, other Electron apps and games look at the hardware scan code, not
/// just the key code, and ignore keys that arrive without one.
fn press(vk: u16, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    key(vk, scan, if up { extended(vk) | KEYEVENTF_KEYUP } else { extended(vk) })
}

fn tap(vk: u16) -> [INPUT; 2] {
    [press(vk, false), press(vk, true)]
}

/// Parse "ctrl+shift+t", "enter", "." or "f5" into modifiers and one key.
pub fn parse_keys(combo: &str) -> Result<(Vec<u16>, u16), String> {
    let lower = combo.trim().to_lowercase();
    // "ctrl++" means the plus key itself.
    let (head, last) = match lower.strip_suffix('+') {
        Some(rest) if rest.is_empty() || rest.ends_with('+') => (rest.trim_end_matches('+').to_string(), "+".to_string()),
        _ => match lower.rsplit_once('+') {
            Some((a, b)) => (a.to_string(), b.trim().to_string()),
            None => (String::new(), lower.clone()),
        },
    };
    let mut mods = Vec::new();
    for part in head.split('+').map(str::trim).filter(|p| !p.is_empty()) {
        mods.push(match part {
            "ctrl" | "control" => VK_CONTROL.0,
            "shift" => VK_SHIFT.0,
            "alt" => VK_MENU.0,
            "win" | "windows" | "cmd" | "meta" | "super" => VK_LWIN.0,
            other => return Err(format!("unknown modifier \"{other}\"; use ctrl, shift, alt or win")),
        });
    }
    let vk = match last.as_str() {
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "escape" | "esc" => 0x1B,
        "space" | " " => 0x20,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "win" | "windows" | "cmd" | "meta" | "super" => 0x5B,
        "alt" => 0x12,
        "menu" | "apps" => 0x5D,
        "printscreen" => 0x2C,
        "volumeup" => 0xAF,
        "volumedown" => 0xAE,
        "mute" => 0xAD,
        "playpause" => 0xB3,
        "nexttrack" => 0xB0,
        "prevtrack" => 0xB1,
        k if k.len() > 1 && k.starts_with('f') && matches!(k[1..].parse::<u16>(), Ok(1..=24)) => {
            0x6F + k[1..].parse::<u16>().unwrap_or(1)
        }
        k if k.chars().count() == 1 => {
            // Ask the keyboard layout. Treating the character code as a key code
            // is what used to turn "." into Delete.
            let unit = k.encode_utf16().next().unwrap_or(0);
            let r = unsafe { VkKeyScanW(unit) };
            if r == -1 {
                return Err(format!("\"{k}\" is not on this keyboard; use type instead of key"));
            }
            for (bit, vk) in [(1, VK_SHIFT.0), (2, VK_CONTROL.0), (4, VK_MENU.0)] {
                if (r >> 8) & bit != 0 && !mods.contains(&vk) {
                    mods.push(vk);
                }
            }
            (r & 0xFF) as u16
        }
        other => {
            return Err(format!(
                "unknown key \"{other}\". Examples: enter, tab, esc, delete, up, pagedown, f5, ctrl+s, ctrl+shift+t, alt+f4, win+r"
            ))
        }
    };
    Ok((mods, vk))
}

pub fn keys(combo: &str, mine: impl Fn() -> bool) -> Result<(), String> {
    let (mods, vk) = parse_keys(combo)?;
    go_on()?;
    if !mine() {
        return Err(format!("another window took the focus, so {combo} was not pressed"));
    }
    let mut events: Vec<INPUT> = mods.iter().map(|m| press(*m, false)).collect();
    events.extend(tap(vk));
    events.extend(mods.iter().rev().map(|m| press(*m, true)));
    let result = send(&events);
    if result.is_err() {
        // Never leave Ctrl or Alt stuck down.
        for m in mods {
            let _ = send(&[press(m, true)]);
        }
    }
    result
}

// ---------------------------------------------------------------------------
// The emergency stop: Esc twice.
// ---------------------------------------------------------------------------

/// Recognizes two presses of Esc shortly after one another.
#[derive(Default)]
struct Twice {
    held: bool,
    last: u32,
    first: Option<u32>,
}

impl Twice {
    /// One key event with its time in milliseconds. True on the second press.
    fn key(&mut self, vk: u32, up: bool, time: u32) -> bool {
        if vk != VK_ESCAPE.0 as u32 {
            if !up {
                self.first = None; // Esc, something else, Esc is not a stop
            }
            return false;
        }
        if up {
            self.held = false;
            return false;
        }
        // A key that is held down repeats. If letting go was never seen (that
        // happens in an admin window), a later press still counts.
        let repeat = self.held && time.wrapping_sub(self.last) < 1100;
        (self.held, self.last) = (true, time);
        if repeat {
            return false;
        }
        let twice = self.first.is_some_and(|t| time.wrapping_sub(t) <= 500);
        self.first = if twice { None } else { Some(time) };
        twice
    }
}

static ESC: Mutex<Twice> = Mutex::new(Twice { held: false, last: 0, first: None });
static ON_STOP: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

/// Sees every key on the PC before the app does, so it only looks and passes on.
unsafe extern "system" fn watch(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = &*(l.0 as *const KBDLLHOOKSTRUCT);
        if k.dwExtraInfo != MARK && lock(&ESC).key(k.vkCode, k.flags.0 & LLKHF_UP.0 != 0, k.time) {
            // Windows drops a hook that takes long, so the work is done elsewhere.
            thread::spawn(|| {
                if let Some(act) = ON_STOP.get() {
                    act();
                }
            });
        }
    }
    CallNextHookEx(None, code, w, l)
}

/// Runs `act` whenever the person presses Esc twice. Call once, at the start.
pub fn on_double_escape(act: impl Fn() + Send + Sync + 'static) {
    if ON_STOP.set(Box::new(act)).is_err() {
        return;
    }
    thread::spawn(|| unsafe {
        let Ok(program) = GetModuleHandleW(None) else { return };
        if let Err(e) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(watch), program, 0) {
            crate::log::note("STOP", &format!("Esc twice does not work: {}", e.message()));
            return;
        }
        // Windows calls `watch` from inside this wait.
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {}
    });
}

pub fn beep() {
    let _ = unsafe { MessageBeep(MB_ICONHAND) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_quick_second_esc_is_a_stop() {
        let esc = VK_ESCAPE.0 as u32;
        // Every entry: key, let go, time. The answer is when it said stop.
        let stops = |events: &[(u32, bool, u32)]| {
            let mut t = Twice::default();
            events.iter().filter(|(vk, up, time)| t.key(*vk, *up, *time)).map(|e| e.2).collect::<Vec<_>>()
        };
        assert_eq!(stops(&[(esc, false, 1000), (esc, true, 1050), (esc, false, 1300), (esc, true, 1350)]), [1300]);
        assert!(stops(&[(esc, false, 1000), (esc, true, 1050), (esc, false, 1900)]).is_empty(), "too slow");
        assert!(stops(&[(esc, false, 1000), (esc, false, 1300), (esc, false, 1330)]).is_empty(), "held down");
        assert!(stops(&[(esc, false, 1000), (esc, true, 1050), (65, false, 1100), (esc, false, 1300)]).is_empty(), "another key between");
        let three = [(esc, false, 1000), (esc, true, 1050), (esc, false, 1200), (esc, true, 1250), (esc, false, 1400)];
        assert_eq!(stops(&three), [1200], "the third press starts over");
        assert_eq!(stops(&[(esc, false, 1000), (esc, false, 9000), (esc, true, 9050), (esc, false, 9200)]), [9200], "one release was missed");
    }
}
