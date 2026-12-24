//! Text eyes and background hands, built on Windows UI Automation.
//!
//! Every app has a worker thread of its own that owns the UI Automation objects
//! for it, so one slow app never makes the others wait. Each read asks for the
//! whole tree and every property in one cross-process call, and every control
//! keeps the same ref (e12) for as long as it exists.
//!
//! Nobody waits long for an app that does not answer: after a few seconds the
//! caller gets an error and reads the window from its picture instead. Windows
//! known to be slow are read piece by piece within a time limit.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{Interface, BSTR, HRESULT, VARIANT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Ole::SafeArrayDestroy;
use windows::Win32::UI::Accessibility::*;

use crate::turn;
use crate::win::{self, hw, H};

const E_GONE: HRESULT = HRESULT(0x80040201u32 as i32);
const E_DISABLED: HRESULT = HRESULT(0x80040200u32 as i32);
const E_TIMEOUT: HRESULT = HRESULT(0x80131505u32 as i32);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct El {
    pub id: u32,
    pub role: &'static str,
    pub name: String,
    pub value: String,
    /// The visible part of a document that is too long to describe in full.
    pub text: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub offscreen: bool,
    pub enabled: bool,
    pub focusable: bool,
    pub focused: bool,
    pub password: bool,
    pub toggled: Option<bool>,
    pub selected: bool,
}

impl El {
    pub fn center(&self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
    pub fn interactive(&self) -> bool {
        matches!(
            self.role,
            "button" | "checkbox" | "combobox" | "edit" | "link" | "listitem" | "menuitem" | "radio" | "slider"
                | "spinner" | "tab" | "treeitem" | "row" | "splitbutton" | "document"
        )
    }
    pub fn takes_text(&self) -> bool {
        matches!(self.role, "edit" | "document" | "combobox" | "spinner")
    }
    pub fn line(&self, position: bool) -> String {
        let mut out = format!("e{} {}", self.id, self.role);
        if !self.name.is_empty() {
            out += &format!(" {}", win::clip(&self.name, 100));
        }
        if self.password {
            out += " = [password]";
        } else if !self.text.is_empty() {
            out += &format!(" = {}", win::clip(&self.text, 4000));
        } else if !self.value.is_empty() && self.value != self.name && !self.value.starts_with("vscode-file:") {
            out += &format!(" = {}", win::clip(&self.value, 160));
        }
        match self.toggled {
            Some(true) => out += " [on]",
            Some(false) if self.role == "checkbox" => out += " [off]",
            _ => {}
        }
        if self.selected {
            out += " [selected]";
        }
        if self.focused {
            out += " [focused]";
        }
        if !self.enabled {
            out += " [disabled]";
        }
        if position {
            let (x, y) = self.center();
            out += &format!(" ({x},{y})");
        }
        out
    }
}

fn role(id: i32) -> &'static str {
    match id {
        50000 => "button",
        50001 => "calendar",
        50002 => "checkbox",
        50003 => "combobox",
        50004 => "edit",
        50005 => "link",
        50006 => "image",
        50007 => "listitem",
        50008 => "list",
        50009 => "menu",
        50010 => "menubar",
        50011 => "menuitem",
        50012 => "progress",
        50013 => "radio",
        50014 => "scrollbar",
        50015 => "slider",
        50016 => "spinner",
        50017 => "status",
        50018 => "tabs",
        50019 => "tab",
        50020 => "text",
        50021 => "toolbar",
        50022 => "tooltip",
        50023 => "tree",
        50024 => "treeitem",
        50025 => "custom",
        50026 => "group",
        50027 => "thumb",
        50028 => "grid",
        50029 => "row",
        50030 => "document",
        50031 => "splitbutton",
        50032 => "window",
        50033 => "pane",
        50034 => "header",
        50035 => "headeritem",
        50036 => "table",
        50037 => "titlebar",
        50038 => "separator",
        _ => "unknown",
    }
}

// ---------------------------------------------------------------------------
// Worker threads, one per app.
// ---------------------------------------------------------------------------

type Job = Box<dyn FnOnce(&mut Ctx) + Send>;

struct Ctx {
    /// The process this worker reads.
    app: u32,
    uia: IUIAutomation,
    request: IUIAutomationCacheRequest,
    /// The same without values: asking for those can take seconds in a long document.
    light: IUIAutomationCacheRequest,
    /// Every control, and only those on screen. Apps take about a millisecond
    /// per control they describe, and long pages have thousands out of view.
    every: IUIAutomationCondition,
    shown: IUIAutomationCondition,
    /// On screen, also the helper parts that are not controls themselves.
    visible: IUIAutomationCondition,
    live: HashMap<u32, (H, IUIAutomationElement)>,
    ids: HashMap<(H, Vec<i32>), u32>,
    awake: HashSet<H>,
    touched: HashMap<H, Instant>,
}

struct Lane {
    jobs: Sender<Job>,
    /// When the job it is working on began.
    since: Arc<Mutex<Option<Instant>>>,
    used: Instant,
}

/// The workers, by process id.
static LANES: Mutex<BTreeMap<u32, Lane>> = Mutex::new(BTreeMap::new());
const MOST_LANES: usize = 16;
/// Which app a ref belongs to. Refs are numbered across all apps.
static OWNERS: Mutex<BTreeMap<u32, u32>> = Mutex::new(BTreeMap::new());
static LAST_ID: AtomicU32 = AtomicU32::new(0);
/// Windows that took long to read, and when that was.
static SLOW: Mutex<BTreeMap<H, Instant>> = Mutex::new(BTreeMap::new());
/// What is missing from the last list of a window, in words for the AI.
static MISSING: Mutex<BTreeMap<H, String>> = Mutex::new(BTreeMap::new());

/// How long a caller waits: for a list, for the first list of a web page (it
/// has to build its text first), and for something that acts.
const READ: Duration = Duration::from_secs(4);
const WAKE: Duration = Duration::from_secs(7);
const ACT: Duration = Duration::from_secs(10);
/// A worker stuck in one job for this long is given up and replaced.
const FROZEN: Duration = Duration::from_secs(20);
/// A window that takes longer than this is read piece by piece the next time.
const TOO_SLOW: Duration = Duration::from_secs(2);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn start_lane(app: u32) -> Lane {
    let (jobs, rx) = channel::<Job>();
    let since = Arc::new(Mutex::new(None));
    let clock = since.clone();
    thread::spawn(move || {
        let Ok(mut ctx) = Ctx::new(app) else { return };
        while let Ok(job) = rx.recv() {
            *lock(&clock) = Some(Instant::now());
            job(&mut ctx);
            *lock(&clock) = None;
        }
    });
    Lane { jobs, since, used: Instant::now() }
}

fn send(app: u32, job: Job) -> Result<(), String> {
    let mut lanes = lock(&LANES);
    // An app can hang so badly that Windows' own time limits do not help.
    if lanes.get(&app).is_some_and(|l| lock(&l.since).is_some_and(|t| t.elapsed() > FROZEN)) {
        lanes.remove(&app);
    }
    let mut job = Some(job);
    for _ in 0..2 {
        if !lanes.contains_key(&app) && lanes.len() >= MOST_LANES {
            if let Some(oldest) = lanes.iter().min_by_key(|(_, l)| l.used).map(|(app, _)| *app) {
                lanes.remove(&oldest);
            }
        }
        let lane = lanes.entry(app).or_insert_with(|| start_lane(app));
        lane.used = Instant::now();
        match lane.jobs.send(job.take().expect("job is present")) {
            Ok(()) => return Ok(()),
            Err(back) => {
                job = Some(back.0);
                lanes.remove(&app);
            }
        }
    }
    Err("Windows UI Automation is not available".into())
}

/// Run a job on the worker of an app and wait for it, but not longer than
/// `patience`. A job that has not begun by then never runs.
fn with<R: Send + 'static>(app: u32, patience: Duration, job: impl FnOnce(&mut Ctx) -> R + Send + 'static) -> Result<R, String> {
    const BEGUN: u8 = 1;
    const GIVEN_UP: u8 = 2;
    let (tx, rx) = channel();
    let state = Arc::new(AtomicU8::new(0));
    let first = state.clone();
    send(app, Box::new(move |ctx| {
        if first.swap(BEGUN, Ordering::SeqCst) != GIVEN_UP {
            let _ = tx.send(job(ctx));
        }
    }))?;
    let end = Instant::now() + patience;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left.min(Duration::from_millis(100))) {
            Ok(r) => return Ok(r),
            Err(RecvTimeoutError::Disconnected) => {
                lock(&LANES).remove(&app);
                return Err("Windows UI Automation is not available".into());
            }
            Err(RecvTimeoutError::Timeout) if left.is_zero() || turn::cancelled() => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    let begun = state.swap(GIVEN_UP, Ordering::SeqCst) == BEGUN;
    if let Ok(r) = rx.try_recv() {
        return Ok(r); // finished at the last moment
    }
    if let Some(why) = turn::halted() {
        return Err(why.into());
    }
    Err(match (begun, patience >= ACT) {
        (false, _) => "this app is still busy with an earlier request. Try again in a few seconds",
        (true, true) => "the app did not react within 10 seconds. It may still do it later, so look again before you repeat this",
        (true, false) => "the app takes too long to describe its window",
    }
    .into())
}

/// The app a ref belongs to.
fn owner(id: u32) -> Result<u32, String> {
    lock(&OWNERS).get(&id).copied().ok_or_else(|| gone(id))
}

fn mark_slow(h: H) {
    let mut slow = lock(&SLOW);
    slow.retain(|w, _| win::exists(*w));
    slow.insert(h, Instant::now());
}

/// Forgotten after a while: maybe only the PC was busy.
fn was_slow(h: H) -> bool {
    lock(&SLOW).get(&h).is_some_and(|at| at.elapsed() < Duration::from_secs(600))
}

/// Read this window piece by piece? Word describes every page of a document,
/// which took 11 seconds for a long report. In browsers everything worth
/// reading is inside the document, so leaving that out would not help.
fn by_pieces(h: H) -> bool {
    is_word(h) || (was_slow(h) && !win::chromium(h))
}

fn is_word(h: H) -> bool {
    win::class(h) == "OpusApp"
}

/// What the last list of this window left out, if anything.
pub fn missing(h: H) -> Option<String> {
    lock(&MISSING).get(&h).cloned()
}

/// Document text on one line: Word ends paragraphs and table cells with
/// control characters.
fn one_line(text: &str) -> String {
    let parts = text.split(|c| matches!(c, '\r' | '\n' | '\u{7}' | '\u{b}' | '\u{c}'));
    parts.map(str::trim).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" | ")
}

/// A list built level by level, back in reading order: every part followed by
/// the parts inside it. The first entry is the window and is left out.
fn reading_order(kids: &[Vec<usize>]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut todo: Vec<usize> = kids.first().map(|k| k.iter().rev().copied().collect()).unwrap_or_default();
    while let Some(i) = todo.pop() {
        out.push(i);
        todo.extend(kids[i].iter().rev());
    }
    out
}

impl Ctx {
    fn new(app: u32) -> windows::core::Result<Ctx> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let uia: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            if let Ok(u) = uia.cast::<IUIAutomation2>() {
                let _ = u.SetAutoSetFocus(false); // acting on a control must not steal focus
                let _ = u.SetConnectionTimeout(2000);
                let _ = u.SetTransactionTimeout(6000);
            }
            let (request, light) = (uia.CreateCacheRequest()?, uia.CreateCacheRequest()?);
            for p in [
                UIA_NamePropertyId,
                UIA_ControlTypePropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_IsEnabledPropertyId,
                UIA_IsKeyboardFocusablePropertyId,
                UIA_HasKeyboardFocusPropertyId,
                UIA_IsPasswordPropertyId,
                UIA_IsTogglePatternAvailablePropertyId,
                UIA_ToggleToggleStatePropertyId,
                UIA_SelectionItemIsSelectedPropertyId,
                UIA_RuntimeIdPropertyId,
            ] {
                request.AddProperty(p)?;
                light.AddProperty(p)?;
            }
            request.AddProperty(UIA_ValueValuePropertyId)?;
            light.AddProperty(UIA_IsControlElementPropertyId)?;
            let every = uia.ControlViewCondition()?;
            let visible = uia.CreatePropertyCondition(UIA_IsOffscreenPropertyId, &VARIANT::from(false))?;
            let shown = uia.CreateAndCondition(&every, &visible)?;
            Ok(Ctx {
                app,
                uia,
                request,
                light,
                every,
                shown,
                visible,
                live: HashMap::new(),
                ids: HashMap::new(),
                awake: HashSet::new(),
                touched: HashMap::new(),
            })
        }
    }

    unsafe fn runtime_id(&self, el: &IUIAutomationElement) -> Vec<i32> {
        let Ok(array) = el.GetRuntimeId() else { return vec![] };
        let mut ptr: *mut i32 = std::ptr::null_mut();
        let mut out = vec![];
        if let Ok(n) = self.uia.IntSafeArrayToNativeArray(array, &mut ptr) {
            if !ptr.is_null() {
                out = std::slice::from_raw_parts(ptr, n.max(0) as usize).to_vec();
                CoTaskMemFree(Some(ptr as *const _));
            }
        }
        let _ = SafeArrayDestroy(array);
        out
    }

    unsafe fn read(&self, el: &IUIAutomationElement) -> El {
        let role = role(el.CachedControlType().map(|v| v.0).unwrap_or(0));
        let r = el.CachedBoundingRectangle().unwrap_or_default();
        let password = el.CachedIsPassword().map(|v| v.as_bool()).unwrap_or(false);
        let flag = |p| el.GetCachedPropertyValue(p).ok().and_then(|v| bool::try_from(&v).ok()).unwrap_or(false);
        let value = if !password && matches!(role, "edit" | "combobox" | "document" | "spinner" | "slider" | "progress") {
            el.GetCachedPropertyValue(UIA_ValueValuePropertyId)
                .ok()
                .and_then(|v| BSTR::try_from(&v).ok())
                .map(|v| v.to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let toggled = if matches!(role, "button" | "checkbox" | "listitem" | "menuitem") && flag(UIA_IsTogglePatternAvailablePropertyId) {
            el.GetCachedPropertyValue(UIA_ToggleToggleStatePropertyId).ok().and_then(|v| i32::try_from(&v).ok()).map(|v| v == 1)
        } else {
            None
        };
        El {
            id: 0,
            role,
            name: el.CachedName().map(|v| v.to_string()).unwrap_or_default(),
            value,
            text: String::new(),
            x: r.left,
            y: r.top,
            w: (r.right - r.left).max(0),
            h: (r.bottom - r.top).max(0),
            offscreen: el.CachedIsOffscreen().map(|v| v.as_bool()).unwrap_or(false),
            enabled: el.CachedIsEnabled().map(|v| v.as_bool()).unwrap_or(true),
            focusable: el.CachedIsKeyboardFocusable().map(|v| v.as_bool()).unwrap_or(false),
            focused: el.CachedHasKeyboardFocus().map(|v| v.as_bool()).unwrap_or(false),
            password,
            toggled,
            selected: matches!(role, "tab" | "listitem" | "treeitem" | "radio" | "row") && flag(UIA_SelectionItemIsSelectedPropertyId),
        }
    }

    /// What a person sees of a document right now.
    unsafe fn visible_text(&self, el: &IUIAutomationElement) -> String {
        let read = || -> windows::core::Result<String> {
            let ranges = el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)?.GetVisibleRanges()?;
            let mut out = String::new();
            for i in 0..ranges.Length()? {
                let left = 4000 - out.chars().count() as i32;
                if left <= 0 {
                    break;
                }
                out += &ranges.GetElement(i)?.GetText(left)?.to_string();
                out.push('\n');
            }
            Ok(out)
        };
        one_line(&read().unwrap_or_default())
    }

    /// Adds what the light request leaves out, for the few controls that have it.
    unsafe fn complete(&self, e: &mut El, el: &IUIAutomationElement) {
        match e.role {
            "document" => e.text = self.visible_text(el),
            "edit" | "combobox" | "spinner" if !e.password => {
                let value = el.GetCurrentPropertyValue(UIA_ValueValuePropertyId).ok();
                e.value = value.and_then(|v| BSTR::try_from(&v).ok()).map(|v| v.to_string()).unwrap_or_default();
            }
            _ => {}
        }
    }

    /// Reads a window level by level, so that it can stop in time; the second
    /// value says that it did. Documents are not opened up: describing a long
    /// one is what takes so many seconds.
    unsafe fn pieces(&self, root: &IUIAutomationElement) -> windows::core::Result<(Vec<IUIAutomationElement>, bool)> {
        let end = Instant::now() + Duration::from_millis(2200);
        let mut parts = vec![root.clone()];
        let mut kids: Vec<Vec<usize>> = vec![vec![]];
        let mut cut = false;
        let mut at = 0;
        while at < parts.len() {
            if Instant::now() > end || parts.len() > 3000 {
                cut = true;
                break;
            }
            // The window itself was not read with its properties.
            let kind = if at == 0 { "window" } else { role(parts[at].CachedControlType().map(|v| v.0).unwrap_or(0)) };
            if !matches!(kind, "document" | "text" | "image" | "separator" | "scrollbar" | "thumb" | "progress") {
                match parts[at].FindAllBuildCache(TreeScope_Children, &self.visible, &self.light) {
                    Ok(found) => {
                        for i in 0..found.Length().unwrap_or(0) {
                            let Ok(el) = found.GetElement(i) else { continue };
                            kids[at].push(parts.len());
                            parts.push(el);
                            kids.push(vec![]);
                        }
                    }
                    Err(e) if at == 0 => return Err(e),
                    Err(_) => {} // it vanished meanwhile
                }
            }
            at += 1;
        }
        let mut out = Vec::with_capacity(parts.len());
        for i in reading_order(&kids) {
            let control = parts[i].GetCachedPropertyValue(UIA_IsControlElementPropertyId).ok().and_then(|v| bool::try_from(&v).ok());
            if control.unwrap_or(true) {
                out.push(parts[i].clone());
            }
        }
        Ok((out, cut))
    }

    unsafe fn scan(&mut self, h: H, all: bool) -> Result<Vec<El>, String> {
        let fail = |e: windows::core::Error| {
            if e.code() == E_TIMEOUT {
                "the app took too long to describe itself".to_string()
            } else {
                format!("could not read the window: {}", e.message())
            }
        };
        let started = Instant::now();
        let root = self.uia.ElementFromHandle(hw(h)).map_err(fail)?;
        // Things scrolled out of view are only in the full list. Whoever asks for
        // those waits longer, except in Word, where it would not help.
        let pieces = by_pieces(h) && (!all || is_word(h));
        let (found, cut) = if pieces {
            self.pieces(&root).map_err(fail)?
        } else {
            let which = if all { &self.every } else { &self.shown };
            let found = root.FindAllBuildCache(TreeScope_Descendants, which, &self.request).map_err(fail)?;
            // A control that vanished mid-read is skipped, never fatal.
            ((0..found.Length().unwrap_or(0)).filter_map(|i| found.GetElement(i).ok()).collect(), false)
        };
        let mut out = Vec::new();
        let mut live = HashMap::new();
        let mut ids = HashMap::new();
        for (i, el) in found.into_iter().enumerate() {
            let mut e = self.read(&el);
            if pieces {
                self.complete(&mut e, &el);
            }
            let mut key = (h, self.runtime_id(&el));
            if key.1.is_empty() {
                key.1 = vec![i32::MIN, i as i32, all as i32];
            }
            let known = self.ids.get(&key).copied();
            e.id = known.unwrap_or_else(|| LAST_ID.fetch_add(1, Ordering::SeqCst) + 1);
            ids.insert(key, e.id);
            live.insert(e.id, (h, el));
            out.push(e);
        }
        if !pieces && !all && started.elapsed() > TOO_SLOW && !win::chromium(h) {
            mark_slow(h);
        }
        // Forget closed windows, and controls that are gone. Only a full scan
        // can tell gone from scrolled away, so refs survive scrolling.
        let forget = (all && !pieces) || self.live.len() > 20_000;
        self.live.retain(|_, (w, _)| win::exists(*w) && !(forget && *w == h));
        self.ids.retain(|(w, _), _| win::exists(*w) && !(forget && *w == h));
        self.live.extend(live);
        self.ids.extend(ids);
        {
            let mut owners = lock(&OWNERS);
            if owners.len() > 100_000 {
                *owners = owners.split_off(&LAST_ID.load(Ordering::SeqCst).saturating_sub(50_000));
            }
            // All of them, because an old ref may have been dropped just now.
            owners.extend(out.iter().map(|e| (e.id, self.app)));
        }
        let mut missing = String::new();
        if out.iter().any(|e| pieces && e.role == "document") {
            missing += if out.iter().any(|e| !e.text.is_empty()) {
                "Only the part of the document that is on the screen is listed. Scroll for more."
            } else {
                "The text of the document is not listed. Take a screenshot to see it."
            };
        }
        if cut {
            missing += if missing.is_empty() { "" } else { " " };
            missing += "This app answers slowly, so the list is not complete.";
        }
        let mut notes = lock(&MISSING);
        notes.retain(|w, _| *w != h && win::exists(*w));
        if !missing.is_empty() {
            notes.insert(h, missing);
        }
        Ok(out)
    }

    unsafe fn touch(&mut self, h: H) {
        if self.awake.contains(&h) || self.touched.contains_key(&h) {
            return;
        }
        if let Ok(root) = self.uia.ElementFromHandle(hw(h)) {
            let _ = root.FindAllBuildCache(TreeScope_Descendants, &self.shown, &self.request);
        }
        self.touched.retain(|w, _| win::exists(*w));
        self.touched.insert(h, Instant::now());
    }

    /// Chrome, Edge and Electron only build their text tree after someone asks
    /// for it, so the first answer is nearly empty. Teams and others have such a
    /// page inside a window of their own. Keep asking until it settles.
    unsafe fn scan_awake(&mut self, h: H) -> Result<Vec<El>, String> {
        let mut els = self.scan(h, false)?;
        if self.awake.contains(&h) || !win::chromium(h) {
            return Ok(els);
        }
        // Asked long enough ago in the background: the text is already there.
        let ready = self.touched.get(&h).is_some_and(|at| at.elapsed() > Duration::from_secs(2));
        if ready && els.len() >= 20 {
            self.awake.insert(h);
            return Ok(els);
        }
        let start = Instant::now();
        let mut stable = 0;
        while start.elapsed() < Duration::from_secs(4) {
            thread::sleep(Duration::from_millis(70));
            let next = self.scan(h, false)?;
            stable = if next.len() == els.len() { stable + 1 } else { 0 };
            els = next;
            let settled = if els.len() < 20 { Duration::from_millis(1500) } else { Duration::from_millis(200) };
            if stable >= 2 && start.elapsed() > settled {
                break;
            }
        }
        self.awake.retain(|w| win::exists(*w));
        self.awake.insert(h);
        Ok(els)
    }

    fn element(&self, id: u32) -> Result<IUIAutomationElement, String> {
        self.live.get(&id).map(|(_, e)| e.clone()).ok_or_else(|| gone(id))
    }
}

/// Ask browser and Electron windows for their text as soon as they show up, so
/// that they have it ready when somebody wants to read it.
pub fn keep_warm() {
    thread::spawn(|| {
        let mut seen = 0;
        loop {
            thread::sleep(Duration::from_secs(1));
            let now = win::changes();
            if now == seen {
                continue;
            }
            seen = now;
            for w in win::list(false) {
                if w.state != "minimized" && win::chromium(w.hwnd) {
                    let _ = with(w.pid, READ, move |c| unsafe { c.touch(w.hwnd) });
                }
            }
        }
    });
}

/// What a known ref looks like now, without reading the rest of the window.
pub fn by_ref(h: H, id: u32) -> Option<El> {
    win::show_quietly(h);
    with(win::pid(h), READ, move |c| unsafe {
        let el = c.live.get(&id).filter(|(w, _)| *w == h).map(|(_, el)| el.clone())?;
        let pieces = by_pieces(h);
        let fresh = el.BuildUpdatedCache(if pieces { &c.light } else { &c.request }).ok()?;
        let mut e = El { id, ..c.read(&fresh) };
        if pieces {
            c.complete(&mut e, &fresh);
        }
        Some(e)
    })
    .ok()
    .flatten()
}

fn gone(id: u32) -> String {
    format!("e{id} is not on screen any more. Look again and use a ref from the new list")
}

// ---------------------------------------------------------------------------
// Public API.
// ---------------------------------------------------------------------------

/// The controls on screen in this window, unfiltered.
pub fn scan(h: H) -> Result<Vec<El>, String> {
    win::show_quietly(h);
    // A page that kept us waiting for nothing before gets less time.
    let patience = if win::chromium(h) && !was_slow(h) { WAKE } else { READ };
    let found = with(win::pid(h), patience, move |c| unsafe { c.scan_awake(h) });
    if found.is_err() && !turn::cancelled() {
        mark_slow(h);
    }
    found?
}

/// Every control, including those scrolled out of view. Slow on long pages.
pub fn scan_all(h: H) -> Result<Vec<El>, String> {
    win::show_quietly(h);
    with(win::pid(h), Duration::from_secs(12), move |c| unsafe {
        if !c.awake.contains(&h) {
            c.scan_awake(h)?;
        }
        c.scan(h, true)
    })?
}

/// The controls worth showing: meaningful, no duplicates, and visible unless
/// `hidden_too` asks for the ones scrolled out of view as well.
pub fn useful(els: Vec<El>, window: (i32, i32, i32, i32), hidden_too: bool) -> Vec<El> {
    let right = window.0 + window.2;
    let mut out: Vec<El> = Vec::new();
    let mut table = u32::MAX;
    for e in els {
        if !hidden_too && (e.offscreen || e.w <= 1 || e.h <= 1) {
            continue;
        }
        // File lists report every column as a text box of its own. One line per
        // file says the same: "listitem notes.txt = 24-12-2026 00:27, 1 KB".
        // The first cell repeats the name of the file; the others follow it.
        if e.role == "edit" && !e.focused && (!e.focusable || out.last().is_some_and(|p| p.id == table)) {
            let row = out.last_mut().filter(|p| p.role == "listitem" && e.y >= p.y && e.y + e.h <= p.y + p.h + 2);
            if let Some(row) = row {
                let cell: String = e.value.chars().filter(|c| !matches!(c, '\u{200e}' | '\u{200f}')).collect();
                if !cell.is_empty() && cell != row.name {
                    row.value += if row.value.is_empty() { "" } else { ", " };
                    row.value += &cell;
                } else if cell == row.name {
                    table = row.id;
                }
                continue;
            }
        }
        let label = e.name.trim();
        let keep = if e.interactive() {
            !label.is_empty() || !e.value.is_empty() || e.takes_text() || e.toggled.is_some()
        } else if matches!(e.role, "text" | "status" | "headeritem" | "progress" | "tooltip") {
            label.chars().any(|c| c.is_alphanumeric()) || !e.value.is_empty()
        } else {
            matches!(e.role, "custom" | "group" | "image") && e.focusable && !label.is_empty()
        };
        if !keep {
            continue;
        }
        // The title bar's own buttons are noise; there are verbs for those.
        if e.role == "button"
            && matches!(label, "Minimize" | "Minimise" | "Maximize" | "Maximise" | "Restore" | "Close")
            && e.y < window.1 + 50
            && e.x + e.w > right - 170
        {
            continue;
        }
        // "Send" the button usually contains "Send" the text.
        if e.role == "text" {
            let (cx, cy) = e.center();
            let echo = out.iter().rev().take(4).any(|p| {
                p.name.contains(label) && cx >= p.x && cx <= p.x + p.w && cy >= p.y && cy <= p.y + p.h
            });
            if echo {
                continue;
            }
        }
        out.push(e);
    }
    out
}

/// Whether one control lies within another, larger one.
fn inside(inner: &El, outer: &El) -> bool {
    inner.w > 0
        && inner.h > 0
        && inner.x >= outer.x - 1
        && inner.y >= outer.y - 1
        && inner.x + inner.w <= outer.x + outer.w + 1
        && inner.y + inner.h <= outer.y + outer.h + 1
        && inner.w * inner.h < outer.w * outer.h
}

/// Pick the control the caller means, by ref (e12) or by its text.
pub fn choose(els: &[El], on: &str, for_text: bool) -> Result<El, String> {
    let want = on.trim().trim_start_matches('@').to_lowercase();
    if let Some(id) = want.strip_prefix('e').and_then(|d| d.parse::<u32>().ok()) {
        return els.iter().find(|e| e.id == id).cloned().ok_or_else(|| gone(id));
    }
    // "text box" means the obvious place to type: the lowest one, which is
    // where every chat app keeps it.
    if for_text && matches!(want.as_str(), "text box" | "textbox" | "message box" | "input" | "input box") {
        let boxes = els.iter().filter(|e| e.enabled && (matches!(e.role, "edit" | "combobox")));
        return boxes.max_by_key(|e| (e.y + e.h, e.w)).cloned().ok_or_else(|| "Nothing called \"text box\" here. This window has no text box".to_string());
    }
    if want.is_empty() {
        return Err("\"on\" is empty; give a ref like e12 or the text of the control".into());
    }
    let suits = |e: &El| if for_text { e.takes_text() } else { e.interactive() || e.focusable };
    let name = |e: &El| e.name.trim().to_lowercase();
    // "menuitem File", copied from the list with the kind in front.
    if let Some((kind, rest)) = want.split_once(' ') {
        let same: Vec<El> = els.iter().filter(|e| e.role == kind).cloned().collect();
        if !same.is_empty() && !els.iter().any(|e| name(e) == want) {
            match choose(&same, rest, for_text) {
                Err(e) if e.starts_with("Nothing called") => {}
                found => return found,
            }
        }
    }
    type Test = fn(&str, &str) -> bool;
    let tests: [Test; 3] = [|n, w| n == w, |n, w| n.starts_with(w), |n, w| n.contains(w)];
    for strict in [true, false] {
        for (rank, test) in tests.iter().enumerate() {
            let mut hits: Vec<&El> = els.iter().filter(|e| (!strict || suits(e)) && test(&name(e), &want)).collect();
            // A drop-down around a text box, or a list entry around a button,
            // has the same name twice. The inner one is the one to use.
            let all = hits.clone();
            hits.retain(|e| !all.iter().any(|i| i.id != e.id && name(i) == name(e) && (!strict || suits(i)) && i.interactive() && inside(i, e)));
            match hits.as_slice() {
                [] => continue,
                [one] => return Ok((*one).clone()),
                many => {
                    // Same name twice: an enabled one beats disabled ones.
                    let enabled: Vec<&&El> = many.iter().filter(|e| e.enabled).collect();
                    if let [one] = enabled.as_slice() {
                        return Ok((**one).clone());
                    }
                    // A long text that merely mentions the word is a weaker match.
                    if rank == 2 {
                        let shortest = many.iter().map(|e| e.name.len()).min().unwrap_or(0);
                        let best: Vec<&&El> = many.iter().filter(|e| e.name.len() == shortest).collect();
                        if let ([one], true) = (best.as_slice(), shortest <= want.len() + 3) {
                            return Ok((**one).clone());
                        }
                    }
                    let list: Vec<String> = many.iter().take(8).map(|e| e.line(true)).collect();
                    return Err(format!("\"{on}\" matches {} controls. Use one of these refs: {}", many.len(), list.join("; ")));
                }
            }
        }
    }
    // One box on screen and the label did not match: still tell, never guess.
    let mut near: Vec<&El> = els.iter().filter(|e| suits(e) && !e.name.is_empty()).collect();
    let words: Vec<&str> = want.split_whitespace().collect();
    near.sort_by_key(|e| std::cmp::Reverse(words.iter().filter(|w| name(e).contains(**w)).count()));
    let list: Vec<String> = near.iter().take(8).map(|e| e.line(false)).collect();
    Err(format!(
        "Nothing called \"{on}\" here.{}",
        if list.is_empty() { String::new() } else { format!(" Closest: {}", list.join("; ")) }
    ))
}

/// Press a control without moving the mouse or raising its window. Returns
/// how it was done, or None when only a real click will work.
pub fn press(id: u32) -> Result<Option<&'static str>, String> {
    with(owner(id)?, ACT, move |c| unsafe {
        let el = c.element(id)?;
        if !el.CurrentIsEnabled().map(|v| v.as_bool()).unwrap_or(true) {
            return Err(format!("e{id} is disabled right now; something else has to be filled in or clicked first"));
        }
        let mut last = None;
        let mut attempt = |r: windows::core::Result<()>| match r {
            Ok(()) => true,
            // The click landed but the app is busy, typically opening a dialog.
            Err(e) if e.code() == E_TIMEOUT => true,
            Err(e) => {
                last = Some(e.code());
                false
            }
        };
        let kind = role(el.CurrentControlType().map(|v| v.0).unwrap_or(0));
        if matches!(kind, "edit" | "document") {
            return Ok(None);
        }
        if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
            if attempt(p.Invoke()) {
                return Ok(Some("invoke"));
            }
        }
        if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
            if attempt(p.Toggle()) {
                return Ok(Some("toggle"));
            }
        }
        if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) {
            if attempt(p.Select()) {
                return Ok(Some("select"));
            }
        }
        if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId) {
            let open = p.CurrentExpandCollapseState().map(|s| s == ExpandCollapseState_Expanded).unwrap_or(false);
            if attempt(if open { p.Collapse() } else { p.Expand() }) {
                return Ok(Some(if open { "collapse" } else { "expand" }));
            }
        }
        if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId) {
            let action = p.CurrentDefaultAction().map(|a| a.to_string()).unwrap_or_default();
            if !action.is_empty() && attempt(p.DoDefaultAction()) {
                return Ok(Some("default action"));
            }
        }
        match last {
            Some(E_GONE) => Err(gone(id)),
            Some(E_DISABLED) => Err(format!("e{id} is disabled right now")),
            _ => Ok(None),
        }
    })?
}

/// Rich text boxes in web apps (chat and mail editors) accept a value but never
/// tell the page, so the app would act as if the box were empty. Those need
/// real typing. Plain one-line inputs are fine.
unsafe fn is_rich_text(el: &IUIAutomationElement) -> bool {
    el.CurrentFrameworkId().map(|f| f == "Chrome").unwrap_or(false)
        && el.CurrentAriaProperties().map(|a| a.to_string().contains("multiline=true")).unwrap_or(false)
}

pub fn rich_text(id: u32) -> bool {
    let ask = |app| with(app, READ, move |c| unsafe { c.element(id).map(|el| is_rich_text(&el)) });
    owner(id).and_then(ask).and_then(|r| r).unwrap_or(false)
}

/// What came of putting text in a field without the keyboard.
pub enum Set {
    /// Read back and correct.
    Done,
    /// Accepted, but this full text has not shown up in the field yet.
    Unseen(String),
    /// The field needs real typing.
    No,
}

/// The same text, whatever kind of line endings the field uses.
pub fn same_text(a: &str, b: &str) -> bool {
    let flat = |t: &str| t.replace("\r\n", "\n").replace('\r', "\n").trim_end().to_string();
    flat(a) == flat(b)
}

/// Put text in a field without focusing it, then read it back.
pub fn set_text(id: u32, text: String, append: bool) -> Result<Set, String> {
    with(owner(id)?, ACT, move |c| unsafe {
        let el = c.element(id)?;
        let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) else {
            return Ok(Set::No);
        };
        if p.CurrentIsReadOnly().map(|v| v.as_bool()).unwrap_or(true) {
            return Ok(Set::No);
        }
        if is_rich_text(&el) {
            return Ok(Set::No);
        }
        let current = p.CurrentValue().map(|v| v.to_string()).unwrap_or_default();
        let full = if append { current + &text } else { text };
        match p.SetValue(&BSTR::from(full.as_str())) {
            Ok(()) => {}
            Err(e) if e.code() == E_GONE => return Err(gone(id)),
            Err(_) => return Ok(Set::No),
        }
        if el.CurrentIsPassword().map(|v| v.as_bool()).unwrap_or(false) {
            return Ok(Set::Done); // a password field never reads back
        }
        // Normally confirmed within 100 ms.
        let end = Instant::now() + Duration::from_millis(600);
        while Instant::now() < end {
            if p.CurrentValue().map(|v| same_text(&v.to_string(), &full)).unwrap_or(false) {
                return Ok(Set::Done);
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(Set::Unseen(full))
    })?
}

/// Fresh position of a control, scrolled into view if it was outside it.
pub fn locate(id: u32) -> Result<(i32, i32, i32, i32), String> {
    with(owner(id)?, READ, move |c| unsafe {
        let el = c.element(id)?;
        if el.CurrentIsOffscreen().map(|v| v.as_bool()).unwrap_or(false) {
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId) {
                let _ = p.ScrollIntoView();
                thread::sleep(Duration::from_millis(150));
            }
        }
        let r = el.CurrentBoundingRectangle().map_err(|_| gone(id))?;
        if r.right <= r.left || r.bottom <= r.top {
            return Err(format!("e{id} has no visible area to click"));
        }
        Ok((r.left, r.top, r.right - r.left, r.bottom - r.top))
    })?
}

/// Give a control the keyboard. True only if it really has it afterwards.
pub fn focus(id: u32) -> Result<bool, String> {
    with(owner(id)?, ACT, move |c| unsafe {
        let el = c.element(id)?;
        let _ = el.SetFocus();
        for _ in 0..15 {
            if el.CurrentHasKeyboardFocus().map(|v| v.as_bool()).unwrap_or(false) {
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(false)
    })?
}

/// Current text of a field, if the app lets us read it.
pub fn value(id: u32) -> Option<String> {
    with(owner(id).ok()?, READ, move |c| unsafe {
        let el = c.element(id).ok()?;
        let p = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId).ok()?;
        p.CurrentValue().ok().map(|v| v.to_string())
    })
    .ok()
    .flatten()
}

/// Scroll without the mouse. False means no control here supports it.
pub fn scroll(h: H, id: Option<u32>, down: bool, pages: u32) -> Result<bool, String> {
    with(win::pid(h), ACT, move |c| unsafe {
        let mut candidates: Vec<IUIAutomationElement> = Vec::new();
        if let Some(id) = id {
            candidates.push(c.element(id)?);
        } else if by_pieces(h) {
            // Searching all of a slow window would take as long as reading it.
            let page = |el: &IUIAutomationElement| role(el.CachedControlType().map(|v| v.0).unwrap_or(0)) == "document";
            candidates.extend(c.live.values().filter(|(w, el)| *w == h && page(el)).map(|(_, el)| el.clone()));
        } else {
            let root = c.uia.ElementFromHandle(hw(h)).map_err(|e| e.message())?;
            let yes = windows::core::VARIANT::from(true);
            if let Ok(cond) = c.uia.CreatePropertyCondition(UIA_ScrollVerticallyScrollablePropertyId, &yes) {
                if let Ok(found) = root.FindAll(TreeScope_Descendants, &cond) {
                    candidates.extend((0..found.Length().unwrap_or(0)).filter_map(|i| found.GetElement(i).ok()));
                }
            }
            // The biggest scrollable area is the one a person would scroll.
            candidates.sort_by_key(|e| {
                let r = e.CurrentBoundingRectangle().unwrap_or_default();
                -((r.right - r.left) as i64 * (r.bottom - r.top) as i64)
            });
        }
        let step = if down { ScrollAmount_LargeIncrement } else { ScrollAmount_LargeDecrement };
        for el in candidates {
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId) {
                let mut done = false;
                for _ in 0..pages.clamp(1, 20) {
                    done |= p.Scroll(ScrollAmount_NoAmount, step).is_ok();
                }
                if done {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_slow_app_does_not_hold_up_the_others() {
        // No such processes: the workers do not touch any app here.
        let (slow, quick) = (4_000_000_001, 4_000_000_002);
        let begin = Instant::now();
        let first = thread::spawn(move || with(slow, Duration::from_millis(400), |_| thread::sleep(Duration::from_millis(1500))));
        thread::sleep(Duration::from_millis(200));
        assert_eq!(with(quick, READ, |_| 7), Ok(7));
        assert!(begin.elapsed() < Duration::from_millis(1400), "it waited for the slow app");
        // A request the slow app never got to must not run later on.
        let ran = Arc::new(AtomicU8::new(0));
        let late = ran.clone();
        let why = with(slow, Duration::from_millis(300), move |_| late.store(1, Ordering::SeqCst));
        assert!(why.is_err_and(|e| e.contains("still busy")));
        assert!(first.join().expect("no crash").is_err_and(|e| e.contains("too long")));
        assert_eq!(with(slow, READ, |_| 8), Ok(8), "it works again afterwards");
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pieces_come_back_in_reading_order() {
        // 0 window, 1 toolbar (3, 4), 2 page (5), 4 has 6 inside.
        let kids = vec![vec![1, 2], vec![3, 4], vec![5], vec![], vec![6], vec![], vec![]];
        assert_eq!(reading_order(&kids), [1, 3, 4, 6, 2, 5]);
        assert!(reading_order(&[]).is_empty());
        assert_eq!(one_line("First\r\rA\u{7}B\u{7}\r Last \r"), "First | A | B | Last");
    }
}
