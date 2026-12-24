//! The detailed log for finding problems: agent-debug.log. It is off unless a
//! file called DEBUG exists in the agent's folder, because it shows what was on
//! the screen and what commands printed. Typed text is replaced by its length.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static DIR: OnceLock<PathBuf> = OnceLock::new();
static WRITING: Mutex<()> = Mutex::new(());
const MAX_BYTES: u64 = 10_000_000;

/// Also records every crash with its place in the code, even without DEBUG.
pub fn start(dir: PathBuf) {
    let _ = DIR.set(dir);
    std::panic::set_hook(Box::new(|info| write("CRASH", &info.to_string())));
}

pub fn on() -> bool {
    DIR.get().is_some_and(|d| d.join("DEBUG").exists())
}

pub fn note(what: &str, text: &str) {
    if on() {
        write(what, text);
    }
}

fn write(what: &str, text: &str) {
    let Some(dir) = DIR.get() else { return };
    let path = dir.join("agent-debug.log");
    let _one_at_a_time = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    if fs::metadata(&path).map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
        let _ = fs::rename(&path, dir.join("agent-debug.old.log"));
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{} {what} {}", now(), clip(text, 6000));
    }
}

/// The start of a long text, and how much is missing.
pub fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{} …({} more bytes)", &text[..i], text.len() - i),
        None => text.to_string(),
    }
}

#[cfg(windows)]
fn now() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:02}-{:02} {:02}:{:02}:{:02}.{:03}", t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds)
}

#[cfg(not(windows))]
fn now() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    format!("{:.3}", t.as_secs_f64())
}
