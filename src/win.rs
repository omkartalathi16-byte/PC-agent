//! Windows on the desktop: what is open, what state it is in, and how to
//! bring one to the front reliably.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, BOOL, ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{NotifyWinEvent, SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, SHGetKnownFolderItem, KF_FLAG_DEFAULT, SIGDN_NORMALDISPLAY,
    SIGDN_PARENTRELATIVEPARSING,
};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Window handle as a plain number, so it can cross threads.
pub type H = isize;

pub fn hw(h: H) -> HWND {
    HWND(h as *mut c_void)
}

#[derive(Clone, Debug)]
pub struct Win {
    pub hwnd: H,
    pub title: String,
    pub class: String,
    pub pid: u32,
    pub process: String,
    /// x, y, width, height on the screen, without the invisible shadow border.
    pub rect: (i32, i32, i32, i32),
    /// "focused", "open", "minimized" or "hidden".
    pub state: &'static str,
}

impl Win {
    pub fn label(&self) -> String {
        format!("\"{}\" ({}) {}", clip(&self.title, 80), self.process, self.state)
    }
}

pub fn clip(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        flat.chars().take(max).collect::<String>() + "…"
    }
}

pub fn title(h: H) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hw(h), &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn class(h: H) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hw(h), &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn pid(h: H) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hw(h), Some(&mut pid)) };
    pid
}

pub fn exists(h: H) -> bool {
    h != 0 && unsafe { IsWindow(hw(h)) }.as_bool()
}

pub fn minimized(h: H) -> bool {
    unsafe { IsIconic(hw(h)) }.as_bool()
}

pub fn foreground() -> H {
    unsafe { GetForegroundWindow() }.0 as H
}

fn cloaked(h: H) -> bool {
    let mut v = 0u32;
    let ok = unsafe { DwmGetWindowAttribute(hw(h), DWMWA_CLOAKED, &mut v as *mut _ as *mut c_void, 4) };
    ok.is_ok() && v != 0
}

/// Raw window rectangle, including the invisible resize border.
pub fn outer_rect(h: H) -> RECT {
    let mut r = RECT::default();
    let _ = unsafe { GetWindowRect(hw(h), &mut r) };
    r
}

/// The part of the window a person can see.
pub fn frame_rect(h: H) -> RECT {
    let mut r = RECT::default();
    let size = std::mem::size_of::<RECT>() as u32;
    let ok = unsafe { DwmGetWindowAttribute(hw(h), DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut c_void, size) };
    if ok.is_ok() && r.right > r.left {
        r
    } else {
        outer_rect(h)
    }
}

fn process_name(pid: u32) -> String {
    unsafe {
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return "unknown".into();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(p);
        if ok.is_err() {
            return "unknown".into();
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let file = path.rsplit('\\').next().unwrap_or(&path).to_ascii_lowercase();
        file.strip_suffix(".exe").map(str::to_string).unwrap_or(file)
    }
}

pub fn info(h: H) -> Win {
    let pid = pid(h);
    let r = frame_rect(h);
    let state = if minimized(h) {
        "minimized"
    } else if cloaked(h) {
        "hidden"
    } else if foreground() == h {
        "focused"
    } else {
        "open"
    };
    Win {
        hwnd: h,
        title: title(h),
        class: class(h),
        pid,
        process: process_name(pid),
        rect: (r.left, r.top, (r.right - r.left).max(0), (r.bottom - r.top).max(0)),
        state,
    }
}

/// Every normal app window, topmost first. `all` also returns shell surfaces
/// and windows Windows itself hides (other virtual desktops, suspended apps).
pub fn list(all: bool) -> Vec<Win> {
    unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> BOOL {
        let v = &mut *(l.0 as *mut Vec<H>);
        if IsWindowVisible(h).as_bool() {
            v.push(h.0 as H);
        }
        true.into()
    }
    let mut handles: Vec<H> = Vec::new();
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut handles as *mut _ as isize)) };
    handles
        .into_iter()
        .filter(|h| !title(*h).is_empty())
        .filter(|h| {
            if all {
                return true;
            }
            let style = unsafe { GetWindowLongW(hw(*h), GWL_EXSTYLE) } as u32;
            let r = outer_rect(*h);
            !cloaked(*h)
                && style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) == 0
                && r.right > r.left
                && r.bottom > r.top
                && !matches!(class(*h).as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd")
        })
        .map(info)
        .collect()
}

/// Find a window by handle, title or process name. The error lists what is
/// open, so the caller can correct itself without another request.
pub fn find(spec: &str) -> Result<Win, String> {
    Ok(find_all(spec)?.swap_remove(0))
}

/// "mouse" as a window name: the one the person points at.
pub fn means_mouse(spec: &str) -> bool {
    matches!(spec.trim().to_lowercase().as_str(), "mouse" | "under mouse" | "under the mouse")
}

pub fn mouse_position() -> Option<(i32, i32)> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p) }.is_ok().then_some((p.x, p.y))
}

/// Every window that fits the name equally well, topmost first. Never empty.
pub fn find_all(spec: &str) -> Result<Vec<Win>, String> {
    let want = spec.trim().to_lowercase();
    if means_mouse(&want) {
        let h = mouse_position().map_or(0, |(x, y)| at_point(x, y));
        return if h == 0 { Err("there is no window under the mouse".into()) } else { Ok(vec![info(h)]) };
    }
    if let Ok(h) = want.parse::<isize>() {
        if exists(h) {
            return Ok(vec![info(h)]);
        }
    }
    let wins = list(false);
    let short = want.strip_suffix(".exe").unwrap_or(&want);
    type Test = fn(&Win, &str) -> bool;
    let tests: [Test; 5] = [
        |w, s| w.title.to_lowercase() == s,
        |w, s| w.process == s,
        |w, s| crate::act::has_word(&w.title, s),
        |w, s| w.title.to_lowercase().contains(s),
        |w, s| w.process.contains(s),
    ];
    if !short.is_empty() {
        for test in tests {
            let hits: Vec<Win> = wins.iter().filter(|w| test(w, short)).cloned().collect();
            if !hits.is_empty() {
                return Ok(hits);
            }
        }
    }
    let open: Vec<String> = wins.iter().map(|w| w.label()).collect();
    Err(format!(
        "No window matches \"{spec}\". Open windows: {}. To start an app use {{\"do\":\"open\",\"app\":\"name\"}}.",
        if open.is_empty() { "none".into() } else { open.join("; ") }
    ))
}

/// If a dialog is blocking this window, the dialog is what matters.
pub fn blocking_dialog(h: H) -> H {
    unsafe {
        if !IsWindowEnabled(hw(h)).as_bool() {
            let p = GetLastActivePopup(hw(h));
            if p.0 as H != h && IsWindowVisible(p).as_bool() {
                return p.0 as H;
            }
        }
    }
    h
}

pub fn is_front(h: H) -> bool {
    let fg = unsafe { GetForegroundWindow() };
    fg.0 as H == h || unsafe { GetAncestor(fg, GA_ROOTOWNER) }.0 as H == h
}

fn wait_until(ms: u64, test: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        if test() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        sleep(Duration::from_millis(10));
    }
}

// Browsers and Electron apps stop updating their readable text when nobody can
// see the window: clicks still work, but what you read is out of date. They
// work out whether they are covered only when Windows announces a change of
// focus, position or minimizing, not when windows are quietly restacked. So a
// window that was on top at the last announcement stays up to date behind
// other windows, until the next announcement.

/// Counts those announcements.
static CHANGES: AtomicU64 = AtomicU64::new(1);
/// Per window: the count and time when it was last made to update.
static AWAKE: Mutex<BTreeMap<H, (u64, Instant)>> = Mutex::new(BTreeMap::new());

unsafe extern "system" fn changed(_: HWINEVENTHOOK, event: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    if matches!(event, EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_MOVESIZEEND | EVENT_SYSTEM_MINIMIZESTART | EVENT_SYSTEM_MINIMIZEEND) {
        CHANGES.fetch_add(1, Ordering::SeqCst);
    }
}

pub fn changes() -> u64 {
    CHANGES.load(Ordering::SeqCst)
}

/// Start counting. Call once, at program start.
pub fn watch_changes() {
    std::thread::spawn(|| unsafe {
        SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, None, Some(changed), 0, 0, WINEVENT_OUTOFCONTEXT);
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            DispatchMessageW(&m);
        }
    });
}

/// Move a window in the stack without giving it the keyboard.
fn place(h: H, after: HWND) {
    let _ = unsafe { SetWindowPos(hw(h), after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
}

fn lift(h: H) {
    place(h, HWND_TOPMOST);
    place(h, HWND_NOTOPMOST);
}

pub fn chromium(h: H) -> bool {
    unsafe extern "system" fn child(c: HWND, found: LPARAM) -> BOOL {
        let hit = class(c.0 as H).starts_with("Chrome_");
        if hit {
            *(found.0 as *mut bool) = true;
        }
        BOOL(!hit as i32)
    }
    let mut found = class(h).starts_with("Chrome_");
    if !found {
        let _ = unsafe { EnumChildWindows(hw(h), Some(child), LPARAM(&mut found as *mut bool as isize)) };
    }
    found
}

/// Some places all over a window, and for each whether it can be seen there.
fn spots(h: H) -> [bool; 8] {
    let r = frame_rect(h);
    let (x, y, w, height) = (r.left, r.top, r.right - r.left, r.bottom - r.top);
    let spots = [(2, 2), (6, 6), (94, 6), (6, 94), (94, 94), (50, 50), (50, 98), (98, 50)];
    spots.map(|(px, py)| at_point(x + w * px / 100, y + height * py / 100) == h)
}

fn covered(h: H) -> bool {
    !spots(h).contains(&true)
}

/// Nothing else is in front of any part of it.
pub fn uncovered(h: H) -> bool {
    !minimized(h) && !spots(h).contains(&false)
}

/// Whether the app reacts to messages right now. Asking a busy app to draw
/// itself would wait until it has finished what it is doing.
pub fn answers(h: H) -> bool {
    unsafe {
        let r = SendMessageTimeoutW(hw(h), WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 1000, None);
        // An admin window may refuse the question, which is an answer too.
        r.0 != 0 || GetLastError() == ERROR_ACCESS_DENIED
    }
}

/// Make the app check again whether it can be seen.
fn announce(h: H) {
    unsafe { NotifyWinEvent(EVENT_OBJECT_LOCATIONCHANGE, hw(h), OBJID_WINDOW.0, CHILDID_SELF as i32) };
}

/// Show a covered window for an instant, tell its app about it, and put it back
/// behind the window the user is in. It never gets the keyboard.
fn wake(h: H) {
    lift(h);
    announce(h);
    sleep(Duration::from_millis(90)); // the app needs a moment to notice, more on a slow PC
    let front = foreground();
    if front != h && front != 0 {
        place(h, hw(front));
    }
}

fn awake_now(h: H) {
    let mut awake = AWAKE.lock().unwrap_or_else(|e| e.into_inner());
    awake.retain(|w, _| exists(*w));
    awake.insert(h, (CHANGES.load(Ordering::SeqCst), Instant::now()));
}

/// Something happened in this window (a click may open a menu, which makes the
/// app check again whether it is covered), so wake it before the next read.
pub fn distrust(h: H) {
    AWAKE.lock().unwrap_or_else(|e| e.into_inner()).remove(&h);
}

/// Whether the window being worked in may simply come to the front: the client
/// allows it, and nobody is typing or using the mouse right now.
pub fn may_raise() -> bool {
    crate::turn::front() && !crate::input::person_busy()
}

pub fn visible(h: H) -> bool {
    exists(h) && unsafe { IsWindowVisible(hw(h)) }.as_bool()
}

/// Make sure what is read from this window is current. A minimized window is
/// opened behind everything else, without taking the keyboard.
pub fn show_quietly(h: H) {
    if minimized(h) {
        let _ = unsafe { ShowWindow(hw(h), SW_SHOWNOACTIVATE) };
        lift(h);
        wait_until(1000, || !minimized(h));
        sleep(Duration::from_millis(150));
        if !may_raise() {
            place(h, HWND_BOTTOM);
            sleep(Duration::from_millis(50));
        }
        distrust(h); // its opening is still being announced
    } else if foreground() != h && covered(h) && chromium(h) {
        let last = AWAKE.lock().unwrap_or_else(|e| e.into_inner()).get(&h).copied();
        let fresh = last.is_some_and(|(n, at)| n == CHANGES.load(Ordering::SeqCst) && at.elapsed() < Duration::from_secs(20));
        if !fresh {
            if may_raise() {
                // On top and staying there: one change instead of a flash.
                lift(h);
                announce(h);
                sleep(Duration::from_millis(90));
            } else {
                wake(h);
            }
            sleep(Duration::from_millis(120)); // time to catch up
            awake_now(h);
        }
    }
}

/// Wake a window whose text looks out of date and wait until it is `ready`.
pub fn refresh(h: H, ready: impl Fn() -> bool) -> bool {
    wake(h);
    let ok = wait_until(1000, ready);
    awake_now(h);
    ok
}

/// Run a background action and undo it if the app grabbed the focus anyway.
pub fn keep_focus<R>(h: H, action: impl FnOnce() -> R) -> R {
    let before = foreground();
    let result = action();
    if before != h && before != 0 && foreground() == h && exists(before) {
        let _ = bring_to_front(before);
    }
    result
}

pub fn show(h: H, cmd: SHOW_WINDOW_CMD) {
    let small = minimized(h);
    let _ = unsafe { ShowWindow(hw(h), cmd) };
    wait_until(120, || minimized(h) != small);
    sleep(Duration::from_millis(30));
}

pub fn close(h: H) -> Result<(), String> {
    unsafe { PostMessageW(hw(h), WM_CLOSE, WPARAM(0), LPARAM(0)) }.map_err(|e| format!("could not close the window: {e}"))?;
    if wait_until(1500, || !exists(h) || !unsafe { IsWindowVisible(hw(h)) }.as_bool()) {
        Ok(())
    } else {
        Err("the window is still open; it is probably asking whether to save".into())
    }
}

/// Restore and focus a window, and prove it worked before anyone types.
pub fn bring_to_front(h: H) -> Result<(), String> {
    if !exists(h) {
        return Err("that window no longer exists".into());
    }
    if minimized(h) {
        let _ = unsafe { ShowWindow(hw(h), SW_RESTORE) };
        if !wait_until(1000, || !minimized(h)) {
            return Err(format!("could not restore {} from minimized", info(h).label()));
        }
        sleep(Duration::from_millis(100)); // let it draw before keys arrive
    }
    if is_front(h) {
        return Ok(());
    }
    for attempt in 0..3 {
        unsafe {
            let mut attached = None;
            if attempt == 1 {
                // An open Start menu keeps every other window behind it.
                let fg = info(foreground());
                if matches!(fg.process.to_lowercase().as_str(), "searchhost" | "startmenuexperiencehost") {
                    let _ = crate::input::keys("esc", || is_front(fg.hwnd));
                    wait_until(500, || foreground() != fg.hwnd);
                }
                // Windows only lets the process that sent the last input take focus.
                crate::input::nudge();
            } else if attempt == 2 {
                let fg = GetForegroundWindow();
                if !fg.is_invalid() && !IsHungAppWindow(fg).as_bool() {
                    let other = GetWindowThreadProcessId(fg, None);
                    let me = GetCurrentThreadId();
                    if other != me && AttachThreadInput(me, other, true).as_bool() {
                        attached = Some((me, other));
                    }
                }
            }
            let _ = SetForegroundWindow(hw(h));
            let _ = BringWindowToTop(hw(h));
            if let Some((me, other)) = attached {
                let _ = AttachThreadInput(me, other, false);
            }
        }
        if wait_until(250, || is_front(h)) {
            return Ok(());
        }
    }
    let w = info(h);
    if let Some(why) = out_of_reach(&w) {
        return Err(why);
    }
    Err(format!("Windows refused to bring {} to the front", w.label()))
}

/// Tells pc-voice that the person pressed Esc twice, so that it turns the
/// microphone off too. `worked`: an AI was stopped.
pub fn stop_voice(worked: bool) {
    const STOP: u32 = WM_APP + 4; // the same number as in voice/src/ui.rs
    if let Ok(h) = unsafe { FindWindowW(windows::core::w!("PcVoiceKeys"), windows::core::PCWSTR::null()) } {
        let _ = unsafe { PostMessageW(h, STOP, WPARAM(worked as usize), LPARAM(0)) };
    }
}

/// Top-level window under a screen point.
pub fn at_point(x: i32, y: i32) -> H {
    unsafe {
        let hit = WindowFromPoint(POINT { x, y });
        GetAncestor(hit, GA_ROOT).0 as H
    }
}

pub fn belongs_to(child: H, parent: H) -> bool {
    child == parent || unsafe { GetAncestor(hw(child), GA_ROOTOWNER) }.0 as H == parent
}

/// Name and id of everything in the Start menu.
pub fn start_menu() -> Vec<(String, String)> {
    unsafe fn read() -> windows::core::Result<Vec<(String, String)>> {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        let text = |item: &IShellItem, kind| {
            let raw = item.GetDisplayName(kind).ok()?;
            let text = raw.to_string().ok();
            CoTaskMemFree(Some(raw.0 as *const c_void));
            text
        };
        let mut out = Vec::new();
        loop {
            let mut next = [None];
            let mut count = 0;
            if items.Next(&mut next, Some(&mut count)).is_err() || count == 0 {
                return Ok(out);
            }
            if let [Some(item)] = &next {
                out.extend(text(item, SIGDN_NORMALDISPLAY).zip(text(item, SIGDN_PARENTRELATIVEPARSING)));
            }
        }
    }
    // The shell wants its own kind of thread.
    let job = std::thread::spawn(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let found = read().unwrap_or_default();
        CoUninitialize();
        found
    });
    job.join().unwrap_or_default()
}

/// The Start menu id of a Store app's process.
pub fn app_id(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        let found = GetApplicationUserModelId(process, &mut len, PWSTR(buf.as_mut_ptr())).is_ok();
        let _ = CloseHandle(process);
        found.then(|| String::from_utf16_lossy(&buf[..len.saturating_sub(1) as usize]))
    }
}

fn token_elevated(process: HANDLE) -> Option<bool> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(token, TokenElevation, Some(&mut e as *mut _ as *mut c_void), 4, &mut len);
        let _ = CloseHandle(token);
        ok.ok().map(|_| e.TokenIsElevated != 0)
    }
}

fn elevated(pid: u32) -> Option<bool> {
    unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let r = token_elevated(p);
        let _ = CloseHandle(p);
        r
    }
}

/// Windows silently throws away clicks and keys that a normal program sends to
/// an admin one, so say it before trying.
pub fn out_of_reach(w: &Win) -> Option<String> {
    (elevated(w.pid) != Some(false) && !am_admin()).then(|| {
        format!(
            "ADMIN WINDOW: {} runs as admin but this agent does not, so Windows blocks every click and key. Do not try again. Use a PowerShell command, or ask the person to start the agent as admin",
            w.label()
        )
    })
}

pub fn am_admin() -> bool {
    token_elevated(unsafe { GetCurrentProcess() }).unwrap_or(false)
}

/// The lock screen and UAC prompts live on a separate desktop where no
/// program can see or click. Say so instead of failing in a confusing way.
pub fn desktop_blocked() -> Option<&'static str> {
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(d) => {
            let _ = unsafe { CloseDesktop(d) };
            None
        }
        Err(_) => Some("The PC is locked or showing a Windows permission prompt. A person has to unlock it or answer the prompt. Do not retry until they have. PowerShell commands still work."),
    }
}
