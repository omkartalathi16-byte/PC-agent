//! `see` and `do`: the two calls an AI needs for GUI work.
//!
//! `see` returns a short text list of what is in a window. `do` runs several
//! steps in one request, stops at the first failure, and returns the new view,
//! so one model turn can replace ten.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::UI::WindowsAndMessaging::{SW_MAXIMIZE, SW_MINIMIZE};

use crate::json::{self, Json};
use crate::shot::{self, Word};
use crate::uia::{self, El};
use crate::win::{self, Win, H};
use crate::{clipboard, exec, input, launch, turn};

const VERBS: &str = "open, focus, click, type, key, scroll, drag, wait, run, see, minimize, maximize, restore, close";

/// Text found by OCR in the last window that had no readable controls.
static WORDS: Mutex<(H, Vec<Word>)> = Mutex::new((0, Vec::new()));
/// Last request, the screen after it, and how often that pair repeated.
static REPEAT: Mutex<(u64, u64, u32)> = Mutex::new((0, 0, 0));

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The window for a step that changes something. If the name fits several
/// windows and none of them is in use, guessing could type into the wrong one.
fn target_to_change(spec: Option<&str>) -> Result<Win, String> {
    if let Some(spec) = spec {
        let all = win::find_all(spec)?;
        let cur = turn::window();
        if all.len() > 1 && !all.iter().any(|w| w.hwnd == cur) {
            let list: Vec<String> = all.iter().take(8).map(|w| format!("{} = {}", w.hwnd, w.label())).collect();
            return Err(format!("{} windows match \"{spec}\". Use the number of the right one as \"window\": {}", all.len(), list.join("; ")));
        }
    }
    target(spec)
}

/// The same, for steps that click or type.
fn target_to_touch(spec: Option<&str>) -> Result<Win, String> {
    let w = target_to_change(spec)?;
    win::out_of_reach(&w).map_or(Ok(w), Err)
}

/// Resolve which window a request is about.
pub fn target(spec: Option<&str>) -> Result<Win, String> {
    let w = match spec.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) => {
            // Several match: stay with the one in use.
            let mut all = win::find_all(spec)?;
            let cur = turn::window();
            let i = all.iter().position(|w| w.hwnd == cur).unwrap_or(0);
            all.swap_remove(i)
        }
        None => {
            let cur = turn::window();
            let h = if win::exists(cur) { cur } else { win::foreground() };
            if h == 0 {
                return Err(win::find("the active window").err().unwrap_or_default());
            }
            win::info(h)
        }
    };
    turn::set_window(w.hwnd);
    let dialog = win::blocking_dialog(w.hwnd);
    Ok(if dialog == w.hwnd { w } else { win::info(dialog) })
}

// ---------------------------------------------------------------------------
// see
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
pub struct Look {
    pub find: Option<String>,
    pub max: usize,
    pub positions: bool,
    pub ocr: bool,
}

impl Look {
    pub fn normal() -> Look {
        Look { max: 200, ..Default::default() }
    }
}

#[derive(Clone)]
pub struct View {
    pub window: Win,
    pub mode: &'static str,
    pub els: Vec<El>,
    pub words: Vec<Word>,
    pub note: String,
}

pub fn look(w: &Win, ocr: bool) -> Result<View, String> {
    let mut note = win::out_of_reach(w).unwrap_or_default();
    let result = uia::scan(w.hwnd).map(|e| uia::useful(e, win::info(w.hwnd).rect, false));
    let sparse = |r: &Result<Vec<El>, String>| r.as_ref().map(|e| e.len() < 3).unwrap_or(true);
    let mut words = Vec::new();
    if ocr || sparse(&result) {
        match shot::read_text(w.hwnd) {
            Ok(found) => {
                words = found;
                *lock(&WORDS) = (w.hwnd, words.clone());
            }
            Err(e) => note = e,
        }
    }
    let mode = if words.is_empty() { "uia" } else { "ocr" };
    let mut also = |text: &str| note = format!("{note}{}{text}", if note.is_empty() { "" } else { ". " });
    let els = match result {
        Ok(els) => {
            if let Some(what) = uia::missing(w.hwnd) {
                also(&what);
            }
            els
        }
        Err(e) if words.is_empty() => return Err(e),
        Err(e) => {
            also(&format!("This was read from the picture of the window, because {e}"));
            vec![]
        }
    };
    Ok(View { window: win::info(w.hwnd), mode, els, words, note })
}

impl View {
    pub fn hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        (self.window.hwnd, &self.window.title, self.window.state == "minimized").hash(&mut h);
        for e in &self.els {
            (e.role, &e.name, &e.value, &e.text, e.toggled, e.selected, e.enabled).hash(&mut h);
        }
        for w in &self.words {
            w.text.hash(&mut h);
        }
        h.finish()
    }

    /// The text of the window. A search that finds nothing on screen goes on
    /// in the parts that are scrolled out of view.
    fn answer(&self, look: &Look) -> String {
        let text = self.text(look);
        if look.find.is_none() || !text.contains("Nothing matches that search") {
            return text;
        }
        let all = uia::scan_all(self.window.hwnd).unwrap_or_default();
        let hidden = View { els: uia::useful(all, self.window.rect, true), words: vec![], ..self.clone() }.text(look);
        if hidden.contains("Nothing matches that search") {
            text + "A long list only holds what is on screen: {\"do\":\"scroll\",\"dir\":\"down\"} and look again.\n"
        } else {
            hidden + "These are further down or up, not on screen now. Clicking them works.\n"
        }
    }

    /// What the mouse points at: the smallest thing under it, or else the
    /// nearest one. This is what a person means by "this" or "here".
    fn pointed_at(&self, at: (i32, i32)) -> String {
        let (x, y, w, h) = self.window.rect;
        let area = |e: &El| e.w as i64 * e.h as i64;
        // A page or a big panel is under every point and tells nothing.
        let small = |e: &&El| e.role != "document" && e.w > 0 && e.h > 0 && area(e) * 3 < w as i64 * h as i64;
        let away = |e: &El| {
            let gap = |p: i32, from: i32, size: i32| (from - p).max(p - (from + size - 1)).max(0) as i64;
            gap(at.0, e.x, e.w).pow(2) + gap(at.1, e.y, e.h).pow(2)
        };
        let under = |e: &&El| away(e) == 0;
        if let Some(e) = self.els.iter().filter(small).filter(under).min_by_key(|e| area(e)) {
            let around = self.els.iter().filter(small).filter(under).filter(|o| o.id != e.id && o.interactive()).min_by_key(|o| area(o));
            let part = around.filter(|_| !e.interactive()).map(|o| format!(", part of {}", o.line(false))).unwrap_or_default();
            return format!("UNDER THE MOUSE: {}{part}", e.line(false));
        }
        let near = self.els.iter().filter(small).map(|e| (away(e), e)).min_by_key(|(d, _)| *d);
        if let Some((_, e)) = near.filter(|(d, _)| *d <= 60 * 60) {
            return format!("NEAREST TO THE MOUSE: {}", e.line(false));
        }
        let word = |w: &Word| ((x + w.dx - at.0) as i64).pow(2) / 9 + ((y + w.dy - at.1) as i64).pow(2);
        let near = self.words.iter().enumerate().map(|(i, w)| (word(w), i, w)).min_by_key(|(d, ..)| *d);
        if let Some((_, i, w)) = near.filter(|(d, ..)| *d <= 40 * 40) {
            return format!("NEAREST TO THE MOUSE: o{} screen-text {}", i + 1, win::clip(&w.text, 120));
        }
        if let Some(page) = self.els.iter().filter(|e| e.role == "document").find(under) {
            return format!("UNDER THE MOUSE: e{} document {}, at ({},{}). Take a screenshot to see what is there", page.id, win::clip(&page.name, 80), at.0, at.1);
        }
        format!("UNDER THE MOUSE: nothing that can be read, at ({},{}). Take a screenshot to see what is there", at.0, at.1)
    }

    fn lines(&self, positions: bool) -> Vec<String> {
        let mut lines: Vec<String> = self.els.iter().map(|e| e.line(positions)).collect();
        lines.extend(self.words.iter().enumerate().map(|(i, w)| format!("o{} screen-text {}", i + 1, win::clip(&w.text, 120))));
        lines
    }

    pub fn text(&self, look: &Look) -> String {
        self.text_since(look, None)
    }

    /// With `known`, the lines of an earlier look: what is new comes first, so
    /// that a long list is never cut off before the thing that just happened.
    fn text_since(&self, look: &Look, known: Option<&HashSet<String>>) -> String {
        let mut lines = self.lines(look.positions);
        let total = lines.len();
        let mut fresh = 0;
        if let Some(known) = known.filter(|_| total > 40) {
            let (old, new): (Vec<String>, Vec<String>) = lines.into_iter().partition(|l| known.contains(plain(l)));
            fresh = if old.is_empty() { 0 } else { new.len() };
            lines = new.into_iter().chain(old).collect();
        }
        if let Some(find) = &look.find {
            // "save|send" shows lines with either of them.
            let low = find.to_lowercase();
            let any: Vec<Vec<&str>> = low.split('|').map(|part| part.split_whitespace().collect()).collect();
            lines.retain(|l| {
                let l = l.to_lowercase();
                any.iter().any(|words| words.iter().all(|w| l.contains(w)))
            });
        }
        let matched = lines.len();
        lines.truncate(look.max.max(1));
        let mut out = format!("WINDOW {}\n", self.window.label());
        if !self.note.is_empty() {
            out += &format!("NOTE {}\n", self.note);
        }
        for (i, l) in lines.iter().enumerate() {
            if fresh > 0 && i == 0 {
                out += "NEW SINCE YOUR STEPS:\n";
            } else if fresh > 0 && i == fresh {
                out += "THE REST, AS BEFORE:\n";
            }
            out += l;
            out.push('\n');
        }
        if matched == 0 && look.find.is_some() {
            out += &format!("Nothing matches that search ({total} items in the window).\n");
        } else if matched > lines.len() {
            out += &format!("...{} more. Narrow it with find=<word>, or raise max.\n", matched - lines.len());
        } else if total == 0 {
            out += "No readable text in this window. Take a screenshot of it if you can see pictures.\n";
        }
        out
    }
}

/// A line without the mark that moves around with every click.
fn plain(line: &str) -> &str {
    line.strip_suffix(" [focused]").unwrap_or(line)
}

pub fn others(current: H) -> String {
    let list: Vec<String> = win::list(false).iter().filter(|w| w.hwnd != current).map(|w| w.label()).collect();
    format!("OTHER WINDOWS {}\n", if list.is_empty() { "none".into() } else { list.join("; ") })
}

pub fn see(window: Option<&str>, opts: &Look) -> Result<String, String> {
    if let Some(why) = win::desktop_blocked() {
        return Err(why.into());
    }
    let w = target(window)?;
    Ok(seen(&w, window, opts)? + &others(w.hwnd))
}

/// The text of a window. If it was asked for as "mouse", what is under the
/// mouse comes first.
fn seen(w: &Win, asked: Option<&str>, opts: &Look) -> Result<String, String> {
    let at = asked.filter(|a| win::means_mouse(a)).and_then(|_| win::mouse_position());
    let view = look(w, opts.ocr)?;
    let mut first = String::new();
    if let Some(at) = at {
        first = view.pointed_at(at);
        if input::left_by_us(at) {
            first += " (the last click of this agent left the mouse here, so the person may mean something else)";
        }
        first += "\n";
    }
    Ok(first + &view.answer(opts))
}

// ---------------------------------------------------------------------------
// do
// ---------------------------------------------------------------------------

pub struct Report {
    pub ok: bool,
    pub text: String,
}

fn verb(step: &Json) -> Option<String> {
    let v = step.text(&["do", "action", "op", "verb"]).or_else(|| step.text(&["type"]))?;
    Some(
        match v.trim().to_lowercase().as_str() {
            "launch" | "start" => "open",
            "press" | "hotkey" | "keys" => "key",
            "tap" | "invoke" | "select" => "click",
            "write" | "set" | "set_text" | "fill" | "input" => "type",
            "sleep" | "wait_for" => "wait",
            "exec" | "shell" | "powershell" => "run",
            "observe" | "look" => "see",
            "activate" | "switch" => "focus",
            "draw" | "swipe" => "drag",
            other => other,
        }
        .to_string(),
    )
}

enum Where {
    Control(El),
    Point(i32, i32),
}

/// Find a control, giving a slow app a few seconds to show it.
fn find_control(w: &Win, on: &str, for_text: bool, secs: u64) -> Result<Where, String> {
    let on_low = on.trim().to_lowercase();
    if let Some(i) = on_low.strip_prefix('o').and_then(|d| d.parse::<usize>().ok()) {
        let words = lock(&WORDS);
        let word = words.1.get(i.wrapping_sub(1)).filter(|_| words.0 == w.hwnd);
        let word = word.ok_or(format!("{on} is out of date; look again"))?;
        return Ok(on_word(w, word));
    }
    // A ref that is still there needs no look at the whole window.
    if let Some(id) = on_low.trim_start_matches('@').strip_prefix('e').and_then(|d| d.parse::<u32>().ok()) {
        if let Some(e) = uia::by_ref(w.hwnd, id) {
            return Ok(Where::Control(e));
        }
    }
    let end = Instant::now() + Duration::from_secs(secs);
    let mut doubted = false;
    loop {
        let rect = win::info(w.hwnd).rect;
        let els = match uia::scan(w.hwnd) {
            Ok(els) => uia::useful(els, rect, false),
            // Too slow to list its controls, but its picture may show the text.
            Err(why) => {
                let words = if for_text || turn::cancelled() { vec![] } else { shot::read_text(w.hwnd).unwrap_or_default() };
                let hit = words.iter().find(|x| x.text.to_lowercase().contains(&on_low));
                return hit.map(|x| on_word(w, x)).ok_or(why);
            }
        };
        let problem = match uia::choose(&els, on, for_text) {
            Ok(e) => return Ok(Where::Control(e)),
            Err(e) => e,
        };
        // Not on screen, but maybe further down the page.
        if problem.starts_with("Nothing called") || problem.contains("not on screen any more") {
            if let Ok(e) = uia::choose(&uia::useful(uia::scan_all(w.hwnd).unwrap_or_default(), rect, true), on, for_text) {
                return Ok(Where::Control(e));
            }
        }
        // Waiting will not fix an ambiguous name or a dead ref.
        if !problem.starts_with("Nothing called") || Instant::now() >= end || turn::cancelled() {
            if els.len() < 3 && !for_text {
                if let Ok(words) = shot::read_text(w.hwnd) {
                    if let Some(hit) = words.iter().find(|x| x.text.to_lowercase().contains(&on_low)) {
                        return Ok(on_word(w, hit));
                    }
                }
            }
            return Err(problem);
        }
        if !doubted {
            win::distrust(w.hwnd);
            doubted = true;
        }
        sleep(Duration::from_millis(70));
    }
}

fn on_word(w: &Win, word: &Word) -> Where {
    let r = win::frame_rect(w.hwnd);
    Where::Point(r.left + word.dx, r.top + word.dy)
}

/// Real mouse click, after proving the right window is under the pointer.
fn mouse_click(h: H, x: i32, y: i32, button: &str, double: bool) -> Result<(), String> {
    win::bring_to_front(h)?;
    let hit = win::at_point(x, y);
    if !win::belongs_to(hit, h) {
        return Err(format!("({x},{y}) is covered by {}", win::info(hit).label()));
    }
    input::click(x, y, button, double)
}

/// Click a control with the real mouse, wherever it is after restoring.
fn mouse_click_control(h: H, id: u32, button: &str, double: bool) -> Result<(), String> {
    win::bring_to_front(h)?;
    let mut last = uia::locate(id)?;
    // A just-restored window reports old positions for a moment.
    for _ in 0..10 {
        sleep(Duration::from_millis(30));
        let now = uia::locate(id)?;
        if now == last {
            break;
        }
        last = now;
    }
    mouse_click(h, last.0 + last.2 / 2, last.1 + last.3 / 2, button, double)
}

/// Places in a screenshot, as they are on the screen now, and the window they
/// are in, brought to the front (0: the desktop or the taskbar).
fn from_picture(w: &Win, shot: u64, points: &[(i64, i64)]) -> Result<(H, Vec<(i32, i32)>), String> {
    let h = shot::owner(shot, *points.first().ok_or("no point given")?)?;
    if h != 0 {
        if let Some(why) = win::out_of_reach(&win::info(h)) {
            return Err(why);
        }
        win::bring_to_front(h)?;
        if !win::belongs_to(h, w.hwnd) {
            turn::set_window(h); // a picture of the whole screen: this is the one meant
        }
    }
    Ok((h, shot::to_screen(shot, points)?))
}

fn do_click(w: &Win, step: &Json) -> Result<String, String> {
    let button = step.text(&["button"]).unwrap_or_else(|| "left".into()).to_lowercase();
    let double = step.flag("double");
    let on = step.text(&["on", "target", "element", "ref", "name"]);
    let (x, y) = (step.get("x").and_then(|v| v.as_i64()), step.get("y").and_then(|v| v.as_i64()));
    let Some(on) = on else {
        let (Some(x), Some(y)) = (x, y) else {
            return Err("click needs \"on\" (a ref like e12 or the control's text), or both x and y".into());
        };
        let (h, x, y) = match step.get("shot").and_then(|v| v.as_u64()) {
            Some(id) => {
                let (h, at) = from_picture(w, id, &[(x, y)])?;
                (h, at[0].0, at[0].1)
            }
            None => (w.hwnd, x as i32, y as i32),
        };
        if h == 0 {
            input::click(x, y, &button, double)?;
        } else {
            mouse_click(h, x, y, &button, double)?;
        }
        return Ok(format!("clicked at ({x},{y}) with the mouse"));
    };
    match find_control(w, &on, false, 3)? {
        Where::Point(x, y) => {
            mouse_click(w.hwnd, x, y, &button, double)?;
            Ok(format!("clicked the text {on} with the mouse"))
        }
        Where::Control(e) => {
            if button == "left" && !double && !step.flag("mouse") {
                if let Some(how) = win::keep_focus(w.hwnd, || uia::press(e.id))? {
                    return Ok(format!("clicked {} (in background, {how})", e.line(false)));
                }
            }
            mouse_click_control(w.hwnd, e.id, &button, double)?;
            Ok(format!("clicked {} with the mouse", e.line(false)))
        }
    }
}

/// Text without spaces and line breaks: every app reports those differently.
fn flat(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace() && !matches!(c, '\u{200b}' | '\u{feff}' | '\u{fffc}')).collect()
}

/// Enters text at the cursor: long text by pasting, the rest by typing. Says
/// how, and whether it was seen in the box (None: there is no box to check).
fn enter_text(w: &Win, text: &str, field: Option<u32>, may_paste: bool) -> Result<(&'static str, Option<bool>), String> {
    let front = || win::is_front(w.hwnd);
    // In a chat box a typed line break would send the first line.
    let lines = || text.trim().contains('\n') && field.is_some_and(uia::rich_text);
    if may_paste && (text.chars().count() >= 200 || lines()) {
        let landed = || match field {
            Some(id) => arrived(id, text),
            None => {
                sleep(Duration::from_millis(250));
                true
            }
        };
        let press = || if front() { input::keys("ctrl+v", front) } else { Err("another window took the focus, so nothing was pasted".into()) };
        if let Some(seen) = clipboard::paste(text, press, landed)? {
            return Ok(("by pasting", field.map(|_| seen)));
        }
    }
    input::text(text, front)?;
    Ok(("with the keyboard", field.map(|id| arrived(id, text))))
}

/// Waits until all of the typed text is in the box. Apps can be seconds behind
/// with a long text, so this only gives up when the box stops filling.
fn arrived(id: u32, text: &str) -> bool {
    let want = flat(text);
    let patience = Duration::from_millis(600 + (text.len() as u64 / 4).min(3000));
    let mut last = None;
    let mut moved = Instant::now();
    loop {
        let now = uia::value(id);
        if now.as_deref().is_some_and(|v| flat(v).contains(&want)) {
            return true;
        }
        if now != last {
            last = now;
            moved = Instant::now();
        }
        if moved.elapsed() > patience || turn::cancelled() {
            return false;
        }
        sleep(Duration::from_millis(30));
    }
}

fn do_type(w: &Win, step: &Json) -> Result<String, String> {
    let text = step.text(&["text", "value", "content"]).ok_or("type needs \"text\"")?;
    let enter = step.flag("enter") || step.flag("submit");
    let append = step.flag("append");
    let may_paste = !step.flag("keyboard");
    let mut said;
    let mut chat_box = None;
    let mut draft = None;
    let mut unseen = false;
    let mut back = false;
    match step.text(&["on", "target", "element", "ref", "name", "into"]) {
        None => {
            win::bring_to_front(w.hwnd)?;
            let (how, _) = enter_text(w, &text, None, may_paste)?;
            said = format!("typed into whatever had focus {how}; look to check it landed");
        }
        Some(on) => {
            let e = match find_control(w, &on, true, 3)? {
                Where::Control(e) => e,
                Where::Point(x, y) => {
                    mouse_click(w.hwnd, x, y, "left", false)?;
                    enter_text(w, &text, None, may_paste)?;
                    return Ok("clicked there and typed; look to check it landed".into());
                }
            };
            if !e.enabled {
                return Err(format!("{} is disabled", e.line(false)));
            }
            // A document is a whole page of text; replacing it must be asked for.
            let replace = step.flag("clear") || (!append && e.role != "document");
            // A half-written message is easily lost without anyone noticing.
            if replace && !e.password && uia::rich_text(e.id) {
                draft = uia::value(e.id).filter(|v| !flat(v).is_empty() && flat(v) != flat(&text) && flat(v) != flat(&e.name));
            }
            // Windows' own dialogs (Save as, Open) show text set from outside but
            // do not use it: the file would be saved under the old name.
            let dialog = win::class(w.hwnd) == "#32770";
            let quiet = !dialog && !step.flag("keyboard") && (replace || append) && {
                match win::keep_focus(w.hwnd, || uia::set_text(e.id, text.clone(), append))? {
                    uia::Set::Done => true,
                    uia::Set::No => false,
                    // A covered page that has only just loaded can lag behind.
                    uia::Set::Unseen(full) => win::refresh(w.hwnd, || uia::value(e.id).is_some_and(|v| uia::same_text(&v, &full))),
                }
            };
            if quiet {
                said = format!("typed into e{} {} (in background, checked)", e.id, win::clip(&e.name, 60));
            } else {
                win::bring_to_front(w.hwnd)?;
                if !uia::focus(e.id)? {
                    mouse_click_control(w.hwnd, e.id, "left", false)?;
                }
                if replace {
                    input::keys("ctrl+a", || win::is_front(w.hwnd))?;
                    if text.is_empty() {
                        input::keys("delete", || win::is_front(w.hwnd))?;
                    }
                } else if append {
                    input::keys("ctrl+end", || win::is_front(w.hwnd))?;
                }
                let (how, seen) = enter_text(w, &text, Some(e.id), may_paste && !e.password)?;
                let seen = seen == Some(true);
                if enter && !seen && how == "by pasting" {
                    return Err("pasted the text, but it is not in the box; the app may have made it an attachment. Enter was not pressed. Look at the window first, or type it with \"keyboard\":true".into());
                }
                // Some boxes hide what is in them, but the window may show it.
                unseen = !seen && !e.password;
                let checked = if seen || (unseen && !enter && shows(w, &text)) { "checked" } else { "the box cannot be read back" };
                said = format!("typed into e{} {} {how} ({checked})", e.id, win::clip(&e.name, 60));
                if seen && uia::rich_text(e.id) {
                    chat_box = Some(e.id);
                }
            }
            if enter {
                win::bring_to_front(w.hwnd)?;
                if !uia::focus(e.id)? {
                    mouse_click_control(w.hwnd, e.id, "left", false)?;
                }
            }
        }
    }
    if enter {
        input::keys("enter", || win::is_front(w.hwnd))?;
        said += ", then pressed Enter";
        // Give the app time to take the key before the focus moves elsewhere.
        sleep(Duration::from_millis(80));
        // Chat boxes empty themselves when a message goes out.
        if let Some(id) = chat_box {
            let end = Instant::now() + Duration::from_millis(1500);
            let sent = loop {
                match uia::value(id) {
                    Some(v) if !text.trim().is_empty() && flat(&v).contains(&flat(&text)) => {}
                    _ => break true,
                }
                if Instant::now() > end {
                    break false;
                }
                sleep(Duration::from_millis(40));
            };
            said += if sent { "; the box is empty again, so it was sent" } else { "; but the text is STILL IN THE BOX, so it was probably not sent. Look for a send button" };
            // The person was writing something here: give it back.
            if let (true, Some(old)) = (sent, &draft) {
                back = uia::value(id).is_some() && uia::focus(id).unwrap_or(false) && matches!(enter_text(w, old, Some(id), true), Ok((_, Some(true))));
            }
        } else if unseen {
            let end = Instant::now() + Duration::from_millis(1500);
            while !shows(w, &text) && Instant::now() < end {
                sleep(Duration::from_millis(60));
            }
            if shows(w, &text) {
                said += "; the window shows the text now";
            }
        }
    }
    if back {
        said += ". The person had unsent text in this box; it is back in it now. Do not press Enter there, that would send it";
    } else if let Some(old) = draft {
        said += &format!(". NOTE this replaced unsent text that was in the box: \"{}\"", win::clip(&old, 500));
    }
    Ok(said)
}

/// Whether the text can be read anywhere in the window.
fn shows(w: &Win, text: &str) -> bool {
    let want: String = flat(text).chars().take(60).collect();
    let has = |t: &str| flat(t).contains(&want);
    want.chars().count() >= 3 && uia::scan(w.hwnd).unwrap_or_default().iter().any(|e| has(&e.name) || has(&e.value) || has(&e.text))
}

fn do_scroll(w: &Win, step: &Json) -> Result<String, String> {
    let dir = step.text(&["dir", "direction"]).unwrap_or_else(|| "down".into()).to_lowercase();
    if dir != "up" && dir != "down" {
        return Err("scroll direction must be up or down".into());
    }
    let pages = step.get("amount").and_then(|v| v.as_u64()).unwrap_or(1).clamp(1, 20) as u32;
    let on = match step.text(&["on", "target", "ref"]) {
        Some(on) => match find_control(w, &on, false, 1)? {
            Where::Control(e) => Some(e),
            Where::Point(..) => None,
        },
        None => None,
    };
    if uia::scroll(w.hwnd, on.as_ref().map(|e| e.id), dir == "down", pages)? {
        return Ok(format!("scrolled {dir} {pages} page(s) (in background)"));
    }
    win::bring_to_front(w.hwnd)?;
    let r = win::frame_rect(w.hwnd);
    let (x, y) = on.map(|e| e.center()).unwrap_or(((r.left + r.right) / 2, (r.top + r.bottom) / 2));
    let notches = pages as i32 * 5;
    input::wheel(x, y, if dir == "down" { -notches } else { notches })?;
    Ok(format!("scrolled {dir} with the mouse wheel"))
}

/// {"from":[x,y],"to":[x,y]} or {"path":[[x,y],...]}, in the coordinates of a
/// picture when "shot" is given.
fn do_drag(w: &Win, step: &Json) -> Result<String, String> {
    let help = "drag needs \"from\":[x,y] and \"to\":[x,y], or \"path\":[[x,y],[x,y],...]. Add \"shot\" to use picture coordinates";
    let point = |v: &Json| {
        let p = v.as_arr()?;
        Some((p.first()?.as_i64()?, p.get(1)?.as_i64()?))
    };
    let path: Option<Vec<(i64, i64)>> = match step.get("path").or_else(|| step.get("points")).and_then(|v| v.as_arr()) {
        Some(list) => list.iter().map(point).collect(),
        None => [step.get("from"), step.get("to")].into_iter().map(|p| p.and_then(point)).collect(),
    };
    let path = path.filter(|p| (2..=500).contains(&p.len())).ok_or(help)?;
    let (h, points): (H, Vec<(i32, i32)>) = match step.get("shot").and_then(|v| v.as_u64()) {
        Some(id) => from_picture(w, id, &path)?,
        None => {
            win::bring_to_front(w.hwnd)?;
            (w.hwnd, path.iter().map(|(x, y)| (*x as i32, *y as i32)).collect())
        }
    };
    let start = win::at_point(points[0].0, points[0].1);
    if h != 0 && !win::belongs_to(start, h) {
        return Err(format!("the start of the drag is covered by {}", win::info(start).label()));
    }
    let button = step.text(&["button"]).unwrap_or_else(|| "left".into()).to_lowercase();
    input::drag(&points, &button, || h == 0 || win::is_front(h))?;
    let (a, b) = (points[0], points[points.len() - 1]);
    Ok(format!("dragged from ({},{}) to ({},{}) through {} points", a.0, a.1, b.0, b.1, points.len()))
}

/// Knows when a window has finished changing.
struct Calm {
    /// How it looked before. None: it has already changed.
    before: Option<u64>,
    changed: bool,
    last: Option<u64>,
    since: Instant,
    quiet: Duration,
}

impl Calm {
    fn new(before: Option<u64>, changed: bool, quiet: Duration, now: Instant) -> Calm {
        Calm { before, changed, last: None, since: now, quiet }
    }

    /// `ready`: there is something to see. A page that is still empty is not done.
    fn saw(&mut self, scene: u64, ready: bool, now: Instant) -> bool {
        self.changed |= *self.before.get_or_insert(scene) != scene;
        if self.last != Some(scene) || !ready {
            (self.last, self.since) = (Some(scene), now);
        }
        self.changed && now.saturating_duration_since(self.since) >= self.quiet
    }
}

/// A wait that does not say for what. AIs guess the time, and guess high, so
/// this ends as soon as the window has changed and is calm again. `was` is how
/// it looked before the steps, `front` the window that was in front then.
fn do_pause(step: &Json, spec: Option<&str>, last: Option<&Json>, was: Option<u64>, front: H) -> Result<String, String> {
    let secs = step.get("secs").or_else(|| step.get("seconds")).and_then(|v| v.as_u64()).unwrap_or(1).min(60);
    let own = step.text(&["window", "win", "hwnd"]);
    if secs < 2 || step.flag("full") || win::desktop_blocked().is_some() {
        return do_wait(None, step);
    }
    let Ok(w) = target_to_change(own.as_deref().or(spec)) else {
        return do_wait(None, step);
    };
    let kind = last.and_then(verb).unwrap_or_default();
    let typed = kind == "type";
    let sent = typed && last.is_some_and(|s| s.flag("enter") || s.flag("submit"));
    // After typing, what counts is what the app does with it: an answer, a list
    // of suggestions. After a click, the change may have come before this wait.
    let acted = !typed && matches!(kind.as_str(), "open" | "click" | "key" | "scroll" | "drag" | "focus" | "maximize" | "restore" | "close");
    let start = Instant::now();
    let limit = Duration::from_secs(secs);
    let quiet = Duration::from_millis(if sent { 2000 } else { 1200 });
    let mut calm = Calm::new(was.filter(|_| acted), acted && was.is_none(), quiet, start);
    let mut doubted = start;
    loop {
        if let Some(why) = turn::halted() {
            return Err(why.into());
        }
        let round = Instant::now();
        // A link can open in another window; that one is what matters then.
        let now = win::foreground();
        let h = if now != front && now != w.hwnd && win::list(false).iter().any(|x| x.hwnd == now) { now } else { w.hwnd };
        if let Ok(view) = look(&win::info(h), false) {
            let title = view.window.title.as_str();
            let blank = is_browser(&view.window.process) && ["Untitled", "about:blank", "New Tab", "New tab"].iter().any(|t| title.starts_with(t));
            if calm.saw(view.hash(), !blank && (view.els.len() > 2 || !view.words.is_empty()), Instant::now()) {
                return Ok(format!("the window was calm again after {:.1}s", start.elapsed().as_secs_f32()));
            }
        } else if !win::exists(w.hwnd) {
            return Ok(format!("the window was gone after {:.1}s", start.elapsed().as_secs_f32()));
        }
        let left = limit.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Ok(format!("waited {secs}s; {}", if calm.changed { "the window is still changing" } else { "nothing changed in the window" }));
        }
        // Not often: waking a covered window can make it flash.
        if doubted.elapsed() > Duration::from_secs(3) {
            win::distrust(h);
            doubted = Instant::now();
        }
        sleep(round.elapsed().clamp(Duration::from_millis(60), Duration::from_millis(300)).min(left));
    }
}

fn do_wait(w: Option<Win>, step: &Json) -> Result<String, String> {
    let secs = step.get("secs").or_else(|| step.get("seconds")).and_then(|v| v.as_u64());
    let Some(want) = step.text(&["for", "text", "contains"]) else {
        let secs = secs.unwrap_or(1).min(60);
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if let Some(why) = turn::halted() {
                return Err(why.into());
            }
            sleep(end.saturating_duration_since(Instant::now()).min(Duration::from_millis(100)));
        }
        return Ok(format!("waited {secs}s"));
    };
    let w = w.ok_or("wait needs a window")?;
    let gone = step.flag("gone");
    let low = want.to_lowercase();
    let start = Instant::now();
    let limit = Duration::from_secs(secs.unwrap_or(10).min(120));
    win::distrust(w.hwnd);
    let mut doubted = start;
    loop {
        let has = |t: &str| t.to_lowercase().contains(&low);
        let round = Instant::now();
        let els = uia::scan(w.hwnd);
        // An app that could not be read says nothing about what went away.
        let known = els.is_ok() || !win::exists(w.hwnd);
        let seen = has(&win::title(w.hwnd))
            || els.unwrap_or_default().iter().any(|e| !e.offscreen && (has(&e.name) || has(&e.value) || has(&e.text)));
        if seen != gone && (seen || known) {
            return Ok(format!("\"{want}\" {} after {:.1}s", if gone { "went away" } else { "appeared" }, start.elapsed().as_secs_f32()));
        }
        if let Some(why) = turn::halted() {
            return Err(why.into());
        }
        if start.elapsed() > limit {
            return Err(format!("\"{want}\" {} within {}s", if gone { "did not go away" } else { "did not appear" }, limit.as_secs()));
        }
        if doubted.elapsed() > Duration::from_millis(1200) {
            win::distrust(w.hwnd);
            doubted = Instant::now();
        }
        // Quick, but leave a busy app at least half of the time for its work.
        sleep(round.elapsed().clamp(Duration::from_millis(40), Duration::from_millis(300)));
    }
}

/// Name and app id of everything in the Start menu.
static START_MENU: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
/// Names already looked up, to their app id.
static START_APPS: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// Id of the Start menu entry that fits a name best: the same name, or else
/// the shortest one containing it.
fn start_menu_id(name: &str) -> Option<String> {
    let best = |all: &[(String, String)]| {
        let fits = all.iter().filter(|(n, _)| n.to_lowercase().contains(name));
        fits.min_by_key(|(n, _)| (n.to_lowercase() != name, n.len())).map(|(_, id)| id.clone())
    };
    let known = best(&lock(&START_MENU));
    // Not there: it may have been installed since we last looked.
    known.or_else(|| {
        learn_start_menu();
        best(&lock(&START_MENU))
    })
}

/// Reading the Start menu takes a second or two, so it is done ahead of time.
pub fn learn_start_menu() {
    let all = win::start_menu();
    if !all.is_empty() {
        *lock(&START_MENU) = all;
    }
}

/// Whether a window belongs to a Start menu entry. The program may have quite
/// another name: "Terminal" is WindowsTerminal.exe.
fn runs(w: &Win, id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let low = id.to_lowercase();
    let exe = low.rsplit('\\').next().and_then(|f| f.strip_suffix(".exe"));
    exe == Some(w.process.as_str()) || win::app_id(w.pid).is_some_and(|a| a.eq_ignore_ascii_case(id))
}

/// "Muse" is a word in "Muse - Chrome" but not in "The Museum".
pub fn has_word(text: &str, word: &str) -> bool {
    let (text, word) = (text.to_lowercase(), word.to_lowercase());
    text.match_indices(&word).any(|(i, _)| {
        let edge = |c: Option<char>| !c.is_some_and(char::is_alphanumeric);
        edge(text[..i].chars().next_back()) && edge(text[i + word.len()..].chars().next())
    })
}

pub fn is_link(text: &str) -> bool {
    text.starts_with("http://") || text.starts_with("https://")
}

fn is_browser(process: &str) -> bool {
    matches!(process, "chrome" | "msedge" | "firefox" | "brave" | "opera" | "vivaldi" | "chromium")
}

fn do_open(step: &Json) -> Result<String, String> {
    let app = step
        .text(&["app", "name", "path", "url", "file", "target", "text"])
        .filter(|a| !a.trim().is_empty())
        .ok_or("open needs \"app\": a program name, file path or web address")?;
    let app = app.trim();
    let args = step.text(&["args"]).unwrap_or_default();
    let quiet = step.flag("background");
    let as_admin = step.flag("admin");
    if as_admin && !win::am_admin() {
        return Err("this agent runs without admin rights, so it cannot open anything as admin. The person can change that by running scripts\\start.ps1 and clicking Yes".into());
    }
    let shell_open = |what: &str| launch::open(what, &args, quiet, as_admin);
    let is_path = app.contains('\\') || app.contains('/') || app.contains("://");
    let low = app.to_lowercase();
    let low = low.strip_suffix(".exe").unwrap_or(&low).to_string();
    // "window" says what the app's window is called, when that differs from "app".
    // Other programs may have that word in their title too, so it has to be the
    // same program.
    let title = step.text(&["window"]).map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty());
    let program = low.rsplit(['\\', '/']).next().unwrap_or(&low);
    let named = |w: &Win| title.as_ref().is_some_and(|t| w.process == program && has_word(&w.title, t));
    // What the title will say: the folder or file name, "Settings" for ms-settings:display.
    let called = match app.split_once(':') {
        Some((kind, _)) if kind.len() > 1 && !is_path => kind.to_lowercase().trim_start_matches("ms-").to_string(),
        _ if is_path => program.to_string(),
        _ => low.clone(),
    };
    let ours = |w: &Win| named(w) || w.process == program || (!called.is_empty() && w.title.to_lowercase().contains(&called));
    let done = |w: &Win| {
        turn::set_window(w.hwnd);
        format!("{} [window {}]", w.label(), w.hwnd)
    };
    if !step.flag("new") && !as_admin {
        let exact = |w: &Win| !is_path && args.is_empty() && (w.process == low || w.title.to_lowercase() == low);
        if let Some(w) = win::list(false).into_iter().find(|w| named(w) || exact(w)) {
            if !quiet {
                win::bring_to_front(w.hwnd)?;
            }
            return Ok(format!("{} was already open (use \"new\":true for another window)", done(&w)));
        }
    }
    // Only what was on screen: Windows keeps apps like Settings loaded but
    // hidden, and showing that window again counts as opening it.
    let before: Vec<(H, String)> = win::list(false).into_iter().map(|w| (w.hwnd, w.title)).collect();
    let front = |h: H| (h, win::title(h));
    let front_before = front(win::foreground());
    // Web addresses, documents and things like ms-settings:display often go to
    // a window that is already there.
    let link = is_link(&low) || is_browser(program) && args.split_whitespace().any(|a| is_link(&a.to_lowercase()));
    let tab = |w: &Win| link && is_browser(&w.process) && (is_link(&low) || w.process == program);
    let shown = |w: Win| -> Result<String, String> {
        if !quiet {
            win::bring_to_front(w.hwnd)?;
        }
        Ok(format!("opened {} in {}", if is_link(&low) { app } else { &args }, done(&win::info(w.hwnd))))
    };
    let reuses = link || is_path || app.split_once(':').is_some_and(|(kind, _)| kind.len() > 1);
    let known = lock(&START_APPS).get(&low).cloned();
    let mut id = String::new();
    if known.is_some() || !shell_open(app) {
        // Not a command or file: look for it in the Start menu.
        let Some(found) = known.or_else(|| start_menu_id(&low)) else {
            // Perhaps one of the person's own folders, such as Downloads.
            let folder = std::env::var_os("USERPROFILE").map(|home| std::path::Path::new(&home).join(app)).filter(|f| !is_path && f.exists());
            let Some(folder) = folder else { return Err(format!("No app, file or Start menu entry called \"{app}\" on this PC")) };
            return do_open(&json::obj(vec![("app", json::s(folder.display().to_string())), ("background", Json::Bool(quiet))]));
        };
        id = found;
        lock(&START_APPS).insert(low.clone(), id.clone());
        if args.is_empty() && !step.flag("new") && !as_admin {
            if let Some(w) = win::list(false).into_iter().find(|w| runs(w, &id)) {
                if !quiet {
                    win::bring_to_front(w.hwnd)?;
                }
                return Ok(format!("{} was already open (use \"new\":true for another window)", done(&w)));
            }
        }
        if !shell_open(&format!("shell:AppsFolder\\{id}")) {
            lock(&START_APPS).remove(&low);
            return Err(format!("Windows could not start \"{app}\""));
        }
    }
    let secs = step.get("secs").and_then(|v| v.as_u64()).unwrap_or(12).min(60);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        if let Some(why) = turn::halted() {
            return Err(why.into());
        }
        sleep(Duration::from_millis(50));
        let (old, new): (Vec<Win>, Vec<Win>) = win::list(false).into_iter().partition(|w| before.iter().any(|(h, _)| *h == w.hwnd));
        // Prefer a window that is clearly this app; settle for any new one after a moment.
        let pick = new.iter().find(|w| ours(w) || runs(w, &id)).or(if start.elapsed() > Duration::from_millis(1500) { new.first() } else { None });
        if let Some(w) = pick {
            return Ok(format!("opened {}", done(w)));
        }
        // A new tab changes the title of its browser window, which may well be
        // behind the one in front.
        if let Some(w) = old.into_iter().find(|w| tab(w) && !before.contains(&(w.hwnd, w.title.clone()))) {
            return shown(w);
        }
        let now = win::foreground();
        let moved = now != 0 && front(now) != front_before;
        if reuses && start.elapsed() > Duration::from_millis(if moved { 700 } else { 4000 }) {
            break;
        }
    }
    if let Some(w) = win::list(false).into_iter().find(tab) {
        return shown(w); // the page was open already, so the title stayed the same
    }
    let fg = win::foreground();
    if reuses && fg != 0 {
        turn::set_window(fg);
        return Ok(format!("opened {app}; no new window, so it probably went to {}", win::info(fg).label()));
    }
    Err(format!("started \"{app}\" but no window appeared within {secs}s"))
}

fn do_step(step: &Json, window: Option<&str>) -> Result<String, String> {
    let Some(verb) = verb(step) else {
        return Err(format!("the step has no \"do\". Use one of: {VERBS}"));
    };
    let own = step.text(&["window", "win", "hwnd"]);
    let spec = own.as_deref().or(window);
    match verb.as_str() {
        "run" => {
            let command = step.text(&["command", "cmd", "text"]).ok_or("run needs \"command\"")?;
            let r = exec::run(&exec::Task {
                shell: &step.text(&["shell"]).unwrap_or_default(),
                command: &command,
                cwd: step.text(&["cwd"]).as_deref(),
                timeout_secs: step.get("secs").and_then(|v| v.as_u64()).unwrap_or(60).min(3600),
                max_output: 6000,
                session: step.text(&["session"]).as_deref(),
            })?;
            if let Some(why) = turn::halted() {
                return Err(why.into());
            }
            let out = [r.stdout.as_str(), r.stderr.as_str()].iter().filter(|t| !t.is_empty()).copied().collect::<Vec<_>>().join("\n");
            if r.timed_out {
                Err(format!("command timed out and was stopped\n{out}"))
            } else if r.exit_code != Some(0) {
                Err(format!("exit code {}\n{out}", r.exit_code.unwrap_or(-1)))
            } else {
                Ok(format!("exit code 0\n{out}").trim_end().to_string())
            }
        }
        "wait" if step.text(&["for", "text", "contains"]).is_none() => do_wait(None, step),
        _ if win::desktop_blocked().is_some() => Err(win::desktop_blocked().unwrap_or_default().into()),
        "open" => do_open(step),
        "click" => do_click(&target_to_touch(spec)?, step),
        "type" => do_type(&target_to_touch(spec)?, step),
        "scroll" => do_scroll(&target_to_touch(spec)?, step),
        "drag" => do_drag(&target_to_touch(spec)?, step),
        "wait" => {
            // The window itself may still be on its way.
            let secs = step.get("secs").or_else(|| step.get("seconds")).and_then(|v| v.as_u64()).unwrap_or(10).min(120);
            let end = Instant::now() + Duration::from_secs(secs);
            let w = loop {
                match target_to_change(spec) {
                    Err(why) if why.starts_with("No window matches") && !step.flag("gone") && Instant::now() < end && !turn::cancelled() => sleep(Duration::from_millis(100)),
                    found => break found?,
                }
            };
            do_wait(Some(w), step)
        }
        "see" => {
            let mut opts = Look::normal();
            opts.find = step.text(&["find"]);
            opts.ocr = step.flag("ocr");
            Ok(seen(&target(spec)?, spec, &opts)?.trim_end().to_string())
        }
        "key" => {
            let keys = step.text(&["keys", "key", "combo", "text"]).ok_or("key needs \"keys\", like \"ctrl+s\"")?;
            input::parse_keys(&keys)?;
            let w = target_to_touch(spec)?;
            win::bring_to_front(w.hwnd)?;
            input::keys(&keys, || win::is_front(w.hwnd))?;
            // The Start menu, search, Alt+Tab: what opens is what matters next.
            let low = keys.to_lowercase();
            if low.contains("win") || low.contains("alt+tab") {
                // For a moment in between, no window is in front at all.
                let end = Instant::now() + Duration::from_millis(1200);
                let mut now = win::foreground();
                while (now == 0 || now == w.hwnd) && Instant::now() < end {
                    sleep(Duration::from_millis(40));
                    now = win::foreground();
                }
                if now != 0 && now != w.hwnd {
                    sleep(Duration::from_millis(250)); // it slides in
                    turn::set_window(now);
                }
            }
            Ok(format!("pressed {keys} in {}", win::clip(&w.title, 60)))
        }
        "focus" | "minimize" | "maximize" | "restore" | "close" => {
            let spec = spec.map(str::to_string).or_else(|| step.text(&["on", "app", "name", "target"]));
            let w = target_to_change(spec.as_deref())?;
            match verb.as_str() {
                "minimize" => win::show(w.hwnd, SW_MINIMIZE),
                "maximize" => {
                    win::bring_to_front(w.hwnd)?;
                    win::show(w.hwnd, SW_MAXIMIZE);
                }
                "close" => {
                    if let Some(why) = win::out_of_reach(&w) {
                        return Err(why);
                    }
                    win::close(w.hwnd)?;
                    return Ok(format!("closed {}", win::clip(&w.title, 80)));
                }
                _ => win::bring_to_front(w.hwnd)?,
            }
            Ok(win::info(w.hwnd).label())
        }
        other => Err(format!("unknown step \"{other}\". Use one of: {VERBS}")),
    }
}

/// Accepts {"steps":[...]}, a bare list, or a single step.
pub fn run_steps(body: &Json) -> Report {
    let single;
    let steps: &[Json] = match body.get("steps").and_then(|v| v.as_arr()).or_else(|| body.as_arr()) {
        Some(list) => list,
        None => {
            single = [body.clone()];
            &single
        }
    };
    let mut window = body.get("steps").and_then(|_| body.text(&["window", "win", "hwnd"]));
    // The mouse may move while the steps run, so "mouse" is looked up only once.
    let by_mouse = window.as_deref().is_some_and(win::means_mouse);
    if by_mouse {
        match win::find("mouse") {
            Ok(w) => window = Some(w.hwnd.to_string()),
            Err(why) => return Report { ok: false, text: format!("FAILED {why}\n") },
        }
    }
    if steps.is_empty() || steps.len() > 50 {
        return Report { ok: false, text: format!("send 1 to 50 steps, for example {{\"steps\":[{{\"do\":\"open\",\"app\":\"notepad\"}}]}}. Steps: {VERBS}\n") };
    }
    // For background helpers: put the person back in the window they were using.
    let give_back = if body.flag("give_back_focus") { win::foreground() } else { 0 };
    let opened_app = steps.iter().any(|s| verb(s).as_deref() == Some("open"));
    let gui = steps.iter().any(|s| !matches!(verb(s).as_deref(), Some("run" | "wait" | "see")));
    let blocked = win::desktop_blocked().is_some();
    let before_windows: Vec<H> = if gui { win::list(false).iter().map(|w| w.hwnd).collect() } else { vec![] };
    let start_view = |h: H| look(&win::info(h), false).map(|v| (h, v.hash(), v.lines(false).iter().map(|l| plain(l).to_string()).collect::<HashSet<_>>())).ok();
    let quiet = matches!(body.get("see"), Some(Json::Bool(false)));
    // Reading a big window can take seconds, so only when the comparison is
    // used: not if nobody asked to see, or if another app is about to open.
    let first_opens = steps.first().and_then(verb).as_deref() == Some("open");
    // Working in a covered window means showing it for an instant again and
    // again, which flickers. If the person is not busy in another window, bring
    // it to the front once and leave it there.
    turn::set_front(give_back == 0 && !body.flag("background") && (turn::front() || body.flag("front")));
    let touches = |s: &Json| matches!(verb(s).as_deref(), Some("click" | "type" | "scroll" | "drag" | "key"));
    if !blocked && !first_opens && steps.iter().any(touches) && win::may_raise() {
        let first = steps.iter().find(|s| touches(s));
        let named = first.and_then(|s| s.text(&["window", "win", "hwnd"]));
        // A place in a screenshot says itself which window it belongs to.
        if first.is_some_and(|s| s.get("shot").is_none()) {
            if let Ok(w) = target_to_touch(named.as_deref().or(window.as_deref())) {
                let _ = win::bring_to_front(w.hwnd);
            }
        }
    }
    let before = if gui && !blocked && !quiet && !first_opens {
        target_to_change(window.as_deref()).ok().and_then(|w| start_view(w.hwnd))
    } else {
        None
    };

    let front_before = win::foreground();
    let mut out = String::new();
    let mut ok = true;
    for (i, step) in steps.iter().enumerate() {
        let started = Instant::now();
        let result = match turn::halted() {
            Some(why) => Err(why.into()),
            // Only looking at it says what is under the mouse.
            None if by_mouse && i == 0 && verb(step).as_deref() == Some("see") => do_step(step, Some("mouse")),
            None if verb(step).as_deref() == Some("wait") && step.text(&["for", "text", "contains"]).is_none() => {
                do_pause(step, window.as_deref(), i.checked_sub(1).map(|p| &steps[p]), before.as_ref().map(|b| b.1), front_before)
            }
            None => do_step(step, window.as_deref()),
        };
        let name = verb(step).unwrap_or_else(|| "?".into());
        if crate::log::on() {
            let (Ok(said) | Err(said)) = &result;
            let front = win::info(win::foreground()).label();
            crate::log::note("STEP", &format!("{} {name} {} in {} ms: {said} | in front: {front}", i + 1, if result.is_ok() { "ok" } else { "FAILED" }, started.elapsed().as_millis()));
        }
        match result {
            Ok(said) => out += &format!("{} ok {name}: {said}\n", i + 1),
            Err(why) => {
                ok = false;
                out += &format!("{} FAILED {name}: {why}\n", i + 1);
                let left = steps.len() - i - 1;
                if left > 0 {
                    out += &format!("Stopped. {left} later step(s) were not run.\n");
                }
                break;
            }
        }
    }

    // Stopped by the person: leave the screen as it is and answer at once.
    if let Some(why) = turn::halted() {
        if !out.contains(why) {
            out += &format!("{why}\n");
        }
        return Report { ok: false, text: out };
    }
    if give_back != 0 && win::foreground() != give_back && win::exists(give_back) {
        let _ = win::bring_to_front(give_back);
    }
    if gui && !quiet && !blocked {
        sleep(Duration::from_millis(60));
        // Closed programs often stay loaded out of sight.
        let last = steps.last();
        let keys = last.and_then(|s| s.text(&["keys", "key", "combo"])).unwrap_or_default().to_lowercase();
        let closes = last.and_then(verb).as_deref() == Some("close") || matches!(keys.as_str(), "ctrl+w" | "alt+f4");
        if turn::window() != 0 && !win::visible(turn::window()) {
            turn::set_window(0);
            if ok && closes {
                out += &format!("That window is closed.\n{}", others(0));
                return Report { ok, text: out };
            }
        }
        // A new dialog of the same app is what needs attention next.
        let current = win::info(turn::window());
        win::distrust(current.hwnd);
        let put_away = current.state == "minimized" && steps.last().and_then(verb).as_deref() == Some("minimize");
        let opened: Vec<Win> = win::list(false).into_iter().filter(|w| !before_windows.contains(&w.hwnd) && w.hwnd != current.hwnd).collect();
        for w in &opened {
            out += &format!("NEW WINDOW {}\n", w.label());
        }
        if let Some(w) = opened.iter().find(|w| w.pid == current.pid && current.pid != 0) {
            turn::set_window(w.hwnd);
        }
        if put_away {
            // Asked to minimize it: looking inside would open it again.
            out += &format!("WINDOW {}\n{}", current.label(), others(current.hwnd));
            return Report { ok, text: out };
        }
        match target(None).and_then(|w| look(&w, false)) {
            Ok(mut view) => {
                // A program that has only just opened may still be empty.
                let started = Instant::now();
                while opened_app && view.els.len() < 3 && view.words.is_empty() && started.elapsed() < Duration::from_secs(5) {
                    sleep(Duration::from_millis(80));
                    match look(&win::info(view.window.hwnd), false) {
                        Ok(again) => view = again,
                        Err(_) => break,
                    }
                }
                let same = |v: &View| before.as_ref().is_some_and(|(h, hash, _)| *h == v.window.hwnd && *hash == v.hash());
                if same(&view) {
                    // Give a slow app one more moment before saying nothing changed.
                    sleep(Duration::from_millis(300));
                    if let Ok(again) = look(&view.window.clone(), false) {
                        view = again;
                    }
                }
                let hash = view.hash();
                let unchanged = same(&view);
                if unchanged {
                    out += "SCREEN did not visibly change.\n";
                }
                // The same failure again counts even if the screen is lively.
                let failure = out.lines().find(|l| l.contains(" FAILED ")).map(|l| {
                    let mut h = DefaultHasher::new();
                    l.hash(&mut h);
                    h.finish()
                });
                out += &repeat_warning(body, failure.unwrap_or(hash), unchanged || !ok);
                let known = before.as_ref().filter(|(h, ..)| *h == view.window.hwnd && !unchanged).map(|(.., lines)| lines);
                out += &view.text_since(&Look::normal(), known);
                out += &others(view.window.hwnd);
            }
            Err(e) => out += &format!("Could not look at the window afterwards: {e}\n"),
        }
    }
    Report { ok, text: out }
}

/// Weak models repeat a failing action forever. Point it out.
fn repeat_warning(body: &Json, view: u64, stuck: bool) -> String {
    let mut h = DefaultHasher::new();
    body.dump().hash(&mut h);
    let ask = h.finish();
    let mut last = lock(&REPEAT);
    let same = stuck && last.0 == ask && last.1 == view;
    *last = (ask, view, if same { last.2 + 1 } else { 1 });
    if last.2 < 2 {
        return String::new();
    }
    format!(
        "WARNING You sent exactly this {} times and nothing changed. Do not send it again. Try something else: a different ref, \"mouse\":true on the click, a keyboard shortcut, or a PowerShell command.\n",
        last.2
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_things_come_first_in_a_long_list() {
        let el = |id: u32, name: &str| El { id, role: "button", name: name.into(), w: 50, h: 20, enabled: true, ..Default::default() };
        let view = |els| View { window: win::info(0), mode: "text", els, words: vec![], note: String::new() };
        let old: Vec<El> = (1..=300).map(|i| el(i, &format!("Item {i}"))).collect();
        let known: HashSet<String> = view(old.clone()).lines(false).iter().map(|l| plain(l).to_string()).collect();
        let mut now = old;
        now[4].focused = true; // not news
        now.push(el(301, "Message sent"));
        let text = view(now).text_since(&Look::normal(), Some(&known));
        let at = |t: &str| text.find(t).unwrap_or_else(|| panic!("{t} is missing in {text}"));
        assert!(at("NEW SINCE YOUR STEPS:\ne301 button Message sent\nTHE REST, AS BEFORE:\ne1 button Item 1\n") > 0);
        assert!(!text.contains("Item 250\n"), "still a limited list");
        let two = view((1..=30).map(|i| el(i, &format!("Item {i}"))).collect()).text(&Look { find: Some("button item 21|item 29".into()), ..Look::normal() });
        assert_eq!(two.lines().filter(|l| l.starts_with('e')).collect::<Vec<_>>(), ["e21 button Item 21", "e29 button Item 29"]);
    }

    #[test]
    fn a_wait_ends_when_the_window_is_calm() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let quiet = Duration::from_millis(1000);
        // Nothing has happened yet: the change must come first.
        let mut c = Calm::new(None, false, quiet, t);
        assert!(![0, 900, 5000].iter().any(|ms| c.saw(1, true, at(*ms))));
        assert!(!c.saw(2, true, at(5100)) && !c.saw(3, true, at(5900)) && !c.saw(3, true, at(6800)) && c.saw(3, true, at(6900)));
        // The click has already changed it.
        let mut c = Calm::new(Some(1), false, quiet, t);
        assert!(!c.saw(2, true, at(0)) && c.saw(2, true, at(1000)));
        // A new page that is still empty is not done.
        let mut c = Calm::new(None, true, quiet, t);
        assert!(!c.saw(1, false, at(0)) && !c.saw(1, false, at(3000)) && !c.saw(2, true, at(3100)) && c.saw(2, true, at(4100)));
    }

    #[test]
    fn this_means_what_is_under_the_mouse() {
        let el = |id, role, name: &str, (x, y, w, h)| El { id, role, name: name.into(), x, y, w, h, enabled: true, ..Default::default() };
        let mut window = win::info(0);
        window.rect = (0, 0, 1000, 800);
        let els = vec![
            el(1, "document", "Shop", (0, 100, 1000, 700)),
            el(2, "listitem", "Blue shoes", (100, 200, 300, 80)),
            el(3, "text", "49 euro", (110, 240, 60, 20)),
            el(4, "button", "Buy", (300, 220, 80, 30)),
        ];
        let words = vec![Word { text: "Free delivery".into(), dx: 700, dy: 600 }];
        let view = View { window, mode: "uia", els, words, note: String::new() };
        assert_eq!(view.pointed_at((320, 230)), "UNDER THE MOUSE: e4 button Buy");
        assert_eq!(view.pointed_at((120, 250)), "UNDER THE MOUSE: e3 text 49 euro, part of e2 listitem Blue shoes");
        assert_eq!(view.pointed_at((410, 230)), "NEAREST TO THE MOUSE: e2 listitem Blue shoes");
        assert_eq!(view.pointed_at((690, 605)), "NEAREST TO THE MOUSE: o1 screen-text Free delivery");
        assert!(view.pointed_at((900, 300)).starts_with("UNDER THE MOUSE: e1 document Shop, at (900,300)"));
        assert!(view.pointed_at((900, 50)).contains("nothing that can be read"));
    }
}
