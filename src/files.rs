//! File and process endpoints.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::http::{body_json, error, Request, Response};
use crate::{exec, turn};
use crate::json::{n, obj, s, Json};

const MAX_READ: usize = 1024 * 1024;

type Reply = (u16, Json);

fn query_path(req: &Request) -> Result<String, Reply> {
    req.query
        .get("path")
        .cloned()
        .ok_or_else(|| (400, error("missing query parameter: path")))
}

pub fn fs_list(req: &Request) -> Reply {
    let path = match query_path(req) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match fs::read_dir(&path) {
        Ok(entries) => {
            let mut items = Vec::new();
            for entry in entries.flatten() {
                let meta = entry.metadata().ok();
                items.push(obj(vec![
                    ("name", s(entry.file_name().to_string_lossy().into_owned())),
                    ("path", s(entry.path().display().to_string())),
                    ("is_dir", Json::Bool(meta.as_ref().map(|m| m.is_dir()).unwrap_or(false))),
                    ("size", n(meta.as_ref().map(|m| m.len()).unwrap_or(0))),
                ]));
            }
            items.sort_by(|a, b| {
                let ka = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let kb = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
                ka.cmp(kb)
            });
            (200, obj(vec![("path", s(path)), ("entries", Json::Arr(items))]))
        }
        Err(e) => (400, error(format!("cannot list {path}: {e}"))),
    }
}

/// Folders that programs keep for themselves: huge, and never what is meant.
const PRIVATE: [&str; 8] = ["node_modules", ".git", "__pycache__", ".venv", "appdata", "$recycle.bin", "system volume information", "winsxs"];

struct Hit {
    path: PathBuf,
    folder: bool,
    size: u64,
    changed: SystemTime,
}

#[derive(Default)]
struct Search {
    /// Folders still to read, and how many are being read now.
    todo: Mutex<(VecDeque<PathBuf>, usize)>,
    more: Condvar,
    stop: AtomicBool,
    seen: AtomicU64,
    hits: Mutex<Vec<Hit>>,
}

impl Search {
    fn work(&self, wanted: &(dyn Fn(&str) -> bool + Sync)) {
        let mut todo = self.todo.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.stop.load(Relaxed) {
                return;
            }
            let Some(folder) = todo.0.pop_front() else {
                if todo.1 == 0 {
                    return;
                }
                todo = self.more.wait_timeout(todo, Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner()).0;
                continue;
            };
            todo.1 += 1;
            drop(todo);
            let inside = self.read(&folder, wanted);
            todo = self.todo.lock().unwrap_or_else(|e| e.into_inner());
            todo.0.extend(inside);
            todo.1 -= 1;
            self.more.notify_all();
        }
    }

    /// Notes what fits in one folder; the answer is the folders in it.
    fn read(&self, folder: &Path, wanted: &(dyn Fn(&str) -> bool + Sync)) -> Vec<PathBuf> {
        let mut inside = Vec::new();
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            self.seen.fetch_add(1, Relaxed);
            let name = entry.file_name().to_string_lossy().to_lowercase();
            // Links lead to places that are searched anyway, or in circles.
            let Some(kind) = entry.file_type().ok().filter(|k| !k.is_symlink()) else { continue };
            if kind.is_dir() && PRIVATE.contains(&name.as_str()) {
                continue;
            }
            if wanted(&name) {
                let meta = entry.metadata().ok();
                let hit = Hit {
                    path: entry.path(),
                    folder: kind.is_dir(),
                    size: meta.as_ref().map_or(0, |m| m.len()),
                    changed: meta.and_then(|m| m.modified().ok()).unwrap_or(SystemTime::UNIX_EPOCH),
                };
                self.hits.lock().unwrap_or_else(|e| e.into_inner()).push(hit);
            }
            if kind.is_dir() {
                inside.push(entry.path());
            }
        }
        inside
    }
}

fn ago(t: SystemTime) -> String {
    let mins = SystemTime::now().duration_since(t).map_or(0, |d| d.as_secs() / 60);
    match mins {
        0..=1 => "just now".into(),
        2..=119 => format!("{mins} minutes ago"),
        120..=2879 => format!("{} hours ago", mins / 60),
        _ => format!("{} days ago", mins / 1440),
    }
}

fn weight(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{bytes} bytes"),
        1024..=1048575 => format!("{} KB", bytes / 1024),
        _ => format!("{} MB", bytes / 1048576),
    }
}

/// Finds files and folders by name. PowerShell needs minutes for that in a big
/// folder; this reads many folders at once and leaves out the private ones.
/// `name`: all the words must be in the file name, `|` means or.
pub fn find(name: &str, folder: Option<&str>, max: usize, limit: Duration) -> Result<String, String> {
    let name = name.to_lowercase().replace(['*', '"'], " ");
    let wanted: Vec<Vec<&str>> = name.split('|').map(|one| one.split_whitespace().collect::<Vec<_>>()).filter(|words| !words.is_empty()).collect();
    if wanted.is_empty() {
        return Err("say a part of the file name in \"name\", such as \"invoice .pdf\"".into());
    }
    let home = || std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_else(|_| ".".into());
    let folder = folder.map(str::trim).filter(|f| !f.is_empty()).map_or_else(home, str::to_string);
    if !Path::new(&folder).is_dir() {
        return Err(format!("there is no folder {folder}"));
    }
    let fits = |file: &str| wanted.iter().any(|words| words.iter().all(|w| file.contains(w)));
    let search = Search::default();
    search.todo.lock().unwrap_or_else(|e| e.into_inner()).0.push_back(PathBuf::from(&folder));
    let start = Instant::now();
    let mut late = false;
    thread::scope(|scope| {
        let workers: Vec<_> = (0..8).map(|_| scope.spawn(|| search.work(&fits))).collect();
        while !workers.iter().all(|w| w.is_finished()) {
            late = start.elapsed() > limit;
            if late || turn::cancelled() {
                search.stop.store(true, Relaxed);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    });
    if let Some(why) = turn::halted() {
        return Err(why.into());
    }
    let mut hits = search.hits.into_inner().unwrap_or_else(|e| e.into_inner());
    hits.sort_by(|a, b| b.changed.cmp(&a.changed));
    let mut out = format!("{} found in {folder}, newest first ({} names read in {:.1}s)\n", hits.len(), search.seen.load(Relaxed), start.elapsed().as_secs_f32());
    for h in hits.iter().take(max) {
        let what = if h.folder { "folder".to_string() } else { weight(h.size) };
        out += &format!("{} | {what} | {}\n", h.path.display(), ago(h.changed));
    }
    if hits.len() > max {
        out += &format!("NOTE {} more are not shown. Use more words, or a smaller \"folder\".\n", hits.len() - max);
    }
    if late {
        out += &format!("NOTE stopped after {} seconds, so some folders were not searched. Use a smaller \"folder\".\n", limit.as_secs());
    }
    if hits.is_empty() {
        out += "NOTE nothing has all these words in its name. Try fewer words, or another \"folder\", such as C:\\. Folders of programs (AppData, node_modules, .git) are left out unless you name one as \"folder\".\n";
    }
    Ok(out)
}

pub fn fs_find(req: &Request) -> Response {
    let get = |names: &[&str]| names.iter().find_map(|n| req.query.get(*n)).cloned();
    let max = get(&["max"]).and_then(|m| m.parse().ok()).unwrap_or(30).clamp(1, 500);
    match find(&get(&["name", "find", "q"]).unwrap_or_default(), get(&["folder", "path", "in"]).as_deref(), max, Duration::from_secs(20)) {
        Ok(text) => Response::Text(200, text),
        Err(why) => Response::Json(400, error(why)),
    }
}

pub fn fs_read(req: &Request) -> Reply {
    let path = match query_path(req) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match fs::read(&path) {
        Ok(bytes) => {
            let truncated = bytes.len() > MAX_READ;
            let slice = &bytes[..bytes.len().min(MAX_READ)];
            (200, obj(vec![
                ("path", s(path)),
                ("size", n(bytes.len() as u64)),
                ("truncated", Json::Bool(truncated)),
                ("content", s(String::from_utf8_lossy(slice).into_owned())),
            ]))
        }
        Err(e) => (400, error(format!("cannot read {path}: {e}"))),
    }
}

pub fn fs_write(req: &Request) -> Reply {
    let body = match body_json(req) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let path = match body.get("path").and_then(|v| v.as_str()) {
        Some(p) => p.to_string(),
        None => return (400, error("missing string field: path")),
    };
    let content = body.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let append = body.get("append").and_then(|v| v.as_bool()).unwrap_or(false);
    if let Some(parent) = Path::new(&path).parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                return (400, error(format!("cannot create parent dirs: {e}")));
            }
        }
    }
    let result = if append {
        OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| f.write_all(content.as_bytes()))
    } else {
        fs::write(&path, &content)
    };
    match result {
        Ok(()) => (200, obj(vec![("path", s(path)), ("bytes", n(content.len() as u64))])),
        Err(e) => (400, error(format!("cannot write {path}: {e}"))),
    }
}

pub fn fs_mkdir(req: &Request) -> Reply {
    let body = match body_json(req) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let path = match body.get("path").and_then(|v| v.as_str()) {
        Some(p) => p.to_string(),
        None => return (400, error("missing string field: path")),
    };
    match fs::create_dir_all(&path) {
        Ok(()) => (200, obj(vec![("path", s(path)), ("created", Json::Bool(true))])),
        Err(e) => (400, error(format!("cannot create {path}: {e}"))),
    }
}

pub fn fs_delete(req: &Request) -> Reply {
    let body = match body_json(req) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let path = match body.get("path").and_then(|v| v.as_str()) {
        Some(p) => p.to_string(),
        None => return (400, error("missing string field: path")),
    };
    let recursive = body.get("recursive").and_then(|v| v.as_bool()).unwrap_or(false);
    let target = Path::new(&path);
    let result = if target.is_dir() {
        if recursive {
            fs::remove_dir_all(target)
        } else {
            fs::remove_dir(target)
        }
    } else {
        fs::remove_file(target)
    };
    match result {
        Ok(()) => (200, obj(vec![("path", s(path)), ("deleted", Json::Bool(true))])),
        Err(e) => (400, error(format!("cannot delete {path}: {e}"))),
    }
}

pub fn fs_move(req: &Request) -> Reply {
    let body = match body_json(req) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let from = body.get("from").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let to = body.get("to").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if from.is_empty() || to.is_empty() {
        return (400, error("missing string fields: from, to"));
    }
    match fs::rename(&from, &to) {
        Ok(()) => (200, obj(vec![("from", s(from)), ("to", s(to))])),
        Err(e) => (400, error(format!("cannot move {from} -> {to}: {e}"))),
    }
}

pub fn processes() -> Reply {
    let (shell, command) = if cfg!(windows) {
        ("cmd", "tasklist /FO CSV /NH")
    } else {
        ("sh", "ps -eo pid,comm,%cpu,%mem --no-headers")
    };
    match exec::quick(shell, command) {
        Ok(result) => (200, obj(vec![("output", s(result.stdout))])),
        Err(e) => (400, error(e)),
    }
}

pub fn process_kill(req: &Request) -> Reply {
    let body = match body_json(req) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let pid = match body.get("pid").and_then(|v| v.as_u64()) {
        Some(p) if p > 0 => p,
        _ => return (400, error("missing numeric field: pid")),
    };
    let (shell, command) = if cfg!(windows) {
        ("cmd", format!("taskkill /PID {pid} /F"))
    } else {
        ("sh", format!("kill -9 {pid}"))
    };
    match exec::quick(shell, &command) {
        Ok(result) => (200, obj(vec![
            ("pid", n(pid)),
            ("exit_code", result.exit_code.map(|c| Json::Num(c as f64)).unwrap_or(Json::Null)),
            ("stdout", s(result.stdout)),
            ("stderr", s(result.stderr)),
        ])),
        Err(e) => (400, error(e)),
    }
}
