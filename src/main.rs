//! pc-agent: a small, token-authenticated remote agent for a personal test PC.
//!
//! Design rules:
//! - One binary, two crates: a JPEG encoder and Microsoft's Windows bindings.
//! - Binds to 127.0.0.1 by default. Reach it through Tailscale
//!   (`tailscale serve`), never by exposing the port to the internet.
//! - Every endpoint requires `Authorization: Bearer <token>`. The token comes
//!   from AGENT_TOKEN, AGENT_TOKEN_FILE or --dir and is never logged.
//! - Every call is appended to an audit log. A STOP file next to the binary
//!   (or AGENT_STOP_FILE) makes the agent refuse all work: the kill switch.
//! - `/exec` is intentionally full shell access for the token holder. Treat
//!   the token like a house key: whoever holds it owns the machine at the
//!   privilege level the agent runs with.

// Without Windows only the shell, file and HTTP parts are used.
#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

mod bridge;
mod exec;
mod files;
mod http;
mod json;
mod log;
mod mcp;
mod turn;

#[cfg(windows)]
mod act;
#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod gui;
#[cfg(windows)]
mod input;
#[cfg(windows)]
mod launch;
#[cfg(windows)]
mod shot;
#[cfg(windows)]
mod uia;
#[cfg(windows)]
mod win;

/// Everywhere but Windows the agent still does shell and files.
#[cfg(not(windows))]
mod gui {
    use crate::json::Json;
    const NO: &str = "this only works on Windows";
    pub fn see_text(_: Option<&str>, _: Option<String>) -> Result<String, String> {
        Err(NO.into())
    }
    pub fn do_text(_: &Json) -> (bool, String) {
        (false, NO.into())
    }
    pub fn picture(_: Option<&str>) -> Result<(Option<Vec<u8>>, String), String> {
        Err(NO.into())
    }
}

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::{body_json, error, Request, Response};
use json::{n, obj, s, Json};

const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GUIDE: &str = include_str!("../docs/AI_GUIDE.md");

static START: OnceLock<Instant> = OnceLock::new();

pub fn base64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if c.len() > 1 { T[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(b[2] & 63) as usize] as char } else { '=' });
    }
    out
}

// ---------------------------------------------------------------------------
// Config, auth, audit.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Config {
    token: String,
    bind: String,
    audit_log: PathBuf,
    stop_file: PathBuf,
}

impl Config {
    /// `dir` is the install folder: token.txt, agent-audit.log and STOP live there.
    fn load(dir: Option<&Path>, port: u16) -> Result<Config, String> {
        let file = env::var("AGENT_TOKEN_FILE").map(PathBuf::from).ok().or_else(|| dir.map(|d| d.join("token.txt")));
        let token = match env::var("AGENT_TOKEN") {
            Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => {
                let file = file.ok_or("set AGENT_TOKEN or AGENT_TOKEN_FILE, or pass --dir; refusing to run open")?;
                fs::read_to_string(&file)
                    .map_err(|e| format!("cannot read token file {}: {e}", file.display()))?
                    .trim()
                    .to_string()
            }
        };
        if token.len() < 16 {
            return Err("token is too short; use at least 16 characters (32+ random bytes recommended)".into());
        }
        let home = dir.map(Path::to_path_buf).unwrap_or_else(|| {
            env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| PathBuf::from("."))
        });
        Ok(Config {
            token,
            bind: env::var("AGENT_BIND").unwrap_or_else(|_| format!("127.0.0.1:{port}")),
            audit_log: env::var("AGENT_AUDIT_LOG").map(PathBuf::from).unwrap_or_else(|_| home.join("agent-audit.log")),
            stop_file: env::var("AGENT_STOP_FILE").map(PathBuf::from).unwrap_or_else(|_| home.join("STOP")),
        })
    }

    fn audit(&self, event: &str, detail: &str) {
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let detail: String = detail.chars().take(2000).collect();
        let line = obj(vec![("ts_unix", n(ts)), ("event", s(event)), ("detail", s(detail))]).dump();
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&self.audit_log) {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// Constant-time comparison so token checks do not leak length-prefix timing.
fn token_matches(given: &str, expected: &str) -> bool {
    let (given, expected) = (given.as_bytes(), expected.as_bytes());
    let mut diff = (given.len() ^ expected.len()) as u32;
    for i in 0..given.len().max(expected.len()) {
        diff |= (given.get(i).copied().unwrap_or(0) ^ expected.get(i).copied().unwrap_or(0)) as u32;
    }
    diff == 0
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn hostname() -> String {
    env_nonempty("COMPUTERNAME")
        .or_else(|| env_nonempty("HOSTNAME"))
        .or_else(|| fs::read_to_string("/etc/hostname").ok().map(|h| h.trim().to_string()).filter(|h| !h.is_empty()))
        .unwrap_or_else(|| "unknown".to_string())
}

fn is_admin() -> bool {
    #[cfg(windows)]
    return win::am_admin();
    #[cfg(not(windows))]
    return env::var("USER").map(|u| u == "root").unwrap_or(false);
}

// ---------------------------------------------------------------------------
// Routes.
// ---------------------------------------------------------------------------

const ROUTES: &str = "POST /exec, GET /see, POST /do, GET /guide, GET /windows, GET /screenshot, GET /system, GET /health, \
GET /fs/find, GET /fs/list, GET /fs/read, POST /fs/write, POST /fs/mkdir, POST /fs/move, POST /fs/delete, GET /processes, POST /process/kill, \
GET /observe, GET /uia-tree, POST /click, POST /type, POST /key, POST /mcp";

fn handle(config: &Config, req: &Request) -> Response {
    if config.stop_file.exists() {
        return (503, error("agent stopped via STOP file")).into();
    }
    let authorized = req
        .headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|given| token_matches(given.trim(), &config.token))
        .unwrap_or(false);
    if !authorized {
        config.audit("auth_rejected", &format!("{} {}", req.method, req.path));
        return (401, error("unauthorized: send the header Authorization: Bearer <token>")).into();
    }
    config.audit("request", &format!("{} {}", req.method, req.path));

    let path = if req.path.len() > 1 { req.path.trim_end_matches('/') } else { &req.path };
    if works(path) {
        if let Err(why) = turn::work() {
            // Some clients hide the text of an error status from the AI.
            return if path == "/do" { Response::Text(200, format!("{why}\n")) } else { (409, error(why)).into() };
        }
    }
    match (req.method.as_str(), path) {
        ("GET", "/health") => {
            (200, obj(vec![("ok", Json::Bool(true)), ("version", s(VERSION)), ("hostname", s(hostname()))])).into()
        }
        ("GET", "/" | "/guide") => Response::Text(200, GUIDE.to_string()),
        ("GET", "/system") => system().into(),
        ("POST", "/exec") => match body_json(req) {
            Ok(body) => run_exec(config, &body).into(),
            Err(e) => e.into(),
        },
        ("POST", "/mcp") => match body_json(req) {
            Ok(body) => {
                config.audit("mcp", &tool_summary(&body));
                mcp::handle(&body, &|args| run_exec(config, args))
            }
            Err(e) => e.into(),
        },
        // What the MCP rules ask of a server that sends no messages by itself.
        ("GET" | "DELETE", "/mcp") => (405, error("this server has no event stream and no sessions; use POST")).into(),
        ("GET", "/fs/find") => files::fs_find(req),
        ("GET", "/fs/list") => files::fs_list(req).into(),
        ("GET", "/fs/read") => files::fs_read(req).into(),
        ("POST", "/fs/write") => files::fs_write(req).into(),
        ("POST", "/fs/mkdir") => files::fs_mkdir(req).into(),
        ("POST", "/fs/delete") => files::fs_delete(req).into(),
        ("POST", "/fs/move") => files::fs_move(req).into(),
        ("GET", "/processes") => files::processes().into(),
        ("POST", "/process/kill") => files::process_kill(req).into(),
        #[cfg(windows)]
        (method, path) if gui_route(method, path) => {
            if path == "/do" {
                config.audit("do", &json::Parser::parse(&req.body).map(|b| steps_summary(&b)).unwrap_or_default());
            }
            match path {
                "/see" => gui::see(req),
                "/do" => gui::perform(req),
                "/windows" => gui::windows(req).into(),
                "/observe" => gui::observe(req).into(),
                "/ui-tree" | "/uia-tree" => gui::uia_tree(req).into(),
                "/screenshot" => gui::screenshot(req),
                "/click" => gui::single(req, "click").into(),
                "/type" => gui::single(req, "type").into(),
                _ => gui::single(req, "key").into(),
            }
        }
        (method, path) => (404, error(format!("no such route: {method} {path}. Available: {ROUTES}"))).into(),
    }
}

/// Requests that the emergency stop ends and holds back. The tools behind /mcp
/// see to it themselves.
fn works(path: &str) -> bool {
    !matches!(path, "/" | "/guide" | "/health" | "/system" | "/windows" | "/processes" | "/mcp")
}

#[cfg(windows)]
fn gui_route(method: &str, path: &str) -> bool {
    match method {
        "GET" => matches!(path, "/see" | "/windows" | "/observe" | "/ui-tree" | "/uia-tree" | "/screenshot"),
        "POST" => matches!(path, "/do" | "/click" | "/type" | "/key"),
        _ => false,
    }
}

fn system() -> (u16, Json) {
    let show = |p: std::io::Result<PathBuf>| s(p.map(|p| p.display().to_string()).unwrap_or_default());
    let user = ["USERNAME", "USER", "LOGNAME"].iter().find_map(|k| env_nonempty(k)).unwrap_or_default();
    (200, obj(vec![
        ("hostname", s(hostname())),
        ("user", s(user)),
        ("admin", Json::Bool(is_admin())),
        ("os", s(env::consts::OS)),
        ("arch", s(env::consts::ARCH)),
        ("pid", n(std::process::id() as u64)),
        ("uptime_secs", n(START.get().map(|t| t.elapsed().as_secs()).unwrap_or(0))),
        ("cwd", show(env::current_dir())),
        ("exe", show(env::current_exe())),
        ("home", s(env_nonempty("USERPROFILE").or_else(|| env_nonempty("HOME")).unwrap_or_default())),
        ("version", s(VERSION)),
    ]))
}

/// What a /do request did, without the text it typed: that can be a password.
fn steps_summary(body: &Json) -> String {
    let steps = body.get("steps").and_then(|v| v.as_arr()).or_else(|| body.as_arr());
    let one = |st: &Json| {
        let part = |keys: &[&str]| st.text(keys).unwrap_or_default();
        format!("{} {}", part(&["do", "action", "op"]), part(&["app", "on", "keys", "command", "for"])).trim().to_string()
    };
    match steps {
        Some(list) => list.iter().map(one).collect::<Vec<_>>().join(" | "),
        None => one(body),
    }
}

fn tool_summary(msg: &Json) -> String {
    let args = msg.get("params").and_then(|p| p.get("arguments"));
    let name = msg.get("params").and_then(|p| p.text(&["name"])).unwrap_or_default();
    format!("{} {name} {}", msg.text(&["method"]).unwrap_or_default(), args.map(steps_summary).unwrap_or_default()).trim().to_string()
}

fn run_exec(config: &Config, body: &Json) -> (u16, Json) {
    let command = match body.text(&["command", "cmd"]) {
        Some(c) if !c.trim().is_empty() => c,
        _ => return (400, error("missing string field: command")),
    };
    let shell = body.text(&["shell"]).unwrap_or_default();
    config.audit("exec", &format!("[{}] {command}", if shell.is_empty() { "default" } else { &shell }));
    let result = exec::run(&exec::Task {
        shell: &shell,
        command: &command,
        cwd: body.text(&["cwd"]).filter(|d| !d.trim().is_empty()).as_deref(),
        timeout_secs: body.get("timeout_secs").and_then(|v| v.as_u64()).unwrap_or(120).min(3600),
        max_output: body.get("max_output").and_then(|v| v.as_u64()).map(|v| v.clamp(200, 2_000_000) as usize).unwrap_or(exec::DEFAULT_OUTPUT),
        session: body.text(&["session"]).as_deref(),
    });
    if let Some(why) = turn::halted() {
        return (409, error(why));
    }
    let r = match result {
        Ok(r) => r,
        Err(e) => return (400, error(e)),
    };
    let ok = r.exit_code == Some(0) && !r.timed_out;
    let denied = [&r.stdout, &r.stderr].iter().any(|t| {
        let t = t.to_lowercase();
        t.contains("access is denied") || t.contains("access denied") || t.contains("unauthorized operation") || t.contains("requires elevation")
    });
    let note = if r.timed_out && command.to_lowercase().contains("-recurse") {
        "The command ran out of time and was stopped. To find files by name use GET /fs/find?name=... (the tool find_files): it takes seconds. If you need something else, search a smaller folder."
    } else if r.timed_out {
        "The command ran out of time and was stopped, with everything it started. Raise timeout_secs, or start long jobs with Start-Process."
    } else if !ok && denied && !is_admin() {
        "This needs admin rights and the agent is running without them. Retrying will not help. The person can give them by running scripts\\start.ps1 and clicking Yes."
    } else if ok && !r.stderr.is_empty() {
        "The command finished but also printed errors. Read stderr before assuming it worked."
    } else {
        ""
    };
    let mut fields = vec![
        ("ok", Json::Bool(ok)),
        ("exit_code", r.exit_code.map(|c| Json::Num(c as f64)).unwrap_or(Json::Null)),
        ("stdout", s(r.stdout)),
        ("stderr", s(r.stderr)),
        ("timed_out", Json::Bool(r.timed_out)),
        ("duration_ms", n(r.duration_ms)),
    ];
    if !note.is_empty() {
        fields.push(("note", s(note)));
    }
    (200, obj(fields))
}

// ---------------------------------------------------------------------------
// Entry point.
// ---------------------------------------------------------------------------

const HELP: &str = "Usage: pc-agent [serve] [--dir FOLDER] [--port N] [--background]

  --dir FOLDER       read token.txt from FOLDER and keep the log and STOP file there
  --port N           listen on 127.0.0.1:N instead of 8765
  --background       run without a console window

pc-agent mcp --dir FOLDER [--port N]
  For AI apps that start local MCP tools themselves, such as the Claude app:
  passes their requests on to the agent that is already running.

A file called DEBUG in the agent's folder turns on agent-debug.log.

Environment (overrides --dir):
  AGENT_TOKEN        bearer token (or AGENT_TOKEN_FILE)
  AGENT_TOKEN_FILE   file containing the bearer token
  AGENT_BIND         listen address (default 127.0.0.1:8765)
  AGENT_AUDIT_LOG    audit log path
  AGENT_STOP_FILE    kill-switch file path
  AGENT_PS_POOL      PowerShells kept ready, 1-8 (default 2; each uses about 30 MB)

Keep the bind on loopback and publish through Tailscale serve.";

fn main() {
    let mut dir: Option<PathBuf> = None;
    let mut background = false;
    let mut bridged = false;
    let mut port = 8765u16;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => return println!("pc-agent {VERSION}"),
            "--help" | "-h" => return println!("pc-agent {VERSION}\n\n{HELP}"),
            "--dir" => dir = args.next().map(PathBuf::from),
            "--background" => background = true,
            "--port" => match args.next().and_then(|p| p.parse::<u16>().ok()) {
                Some(p) => port = p,
                None => {
                    eprintln!("--port needs a number");
                    std::process::exit(2);
                }
            },
            "serve" => {}
            "mcp" => bridged = true,
            #[cfg(windows)]
            "launch" => std::process::exit(launch::helper(args.next())),
            other => {
                eprintln!("unknown argument: {other} (try --help)");
                std::process::exit(2);
            }
        }
    }
    #[cfg(windows)]
    unsafe {
        // Must happen before any window or screen call, or coordinates are
        // wrong on displays scaled to 125% or 150%.
        use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if background {
            let _ = windows::Win32::System::Console::FreeConsole();
        }
    }
    let _ = START.set(Instant::now());
    let fail = |config: Option<&Config>, why: String| -> ! {
        eprintln!("pc-agent: {why}");
        match (config, &dir) {
            (Some(c), _) => c.audit("fatal", &why),
            (None, Some(d)) if background => {
                let _ = fs::write(d.join("agent-error.txt"), &why);
            }
            _ => {}
        }
        std::process::exit(1);
    };
    let config = Config::load(dir.as_deref(), port).unwrap_or_else(|e| fail(None, e));
    if bridged {
        return bridge::run(config.bind, config.token);
    }
    if !config.bind.starts_with("127.0.0.1") && !config.bind.starts_with("[::1]") {
        eprintln!(
            "pc-agent: WARNING binding to {} exposes the agent beyond loopback. \
             Prefer 127.0.0.1 + tailscale serve, or a Tailscale address with a firewall rule.",
            config.bind
        );
    }
    let listener = TcpListener::bind(&config.bind).unwrap_or_else(|e| fail(Some(&config), format!("cannot bind {}: {e}", config.bind)));
    println!("pc-agent {VERSION} listening on {} (hostname {}, admin {})", config.bind, hostname(), is_admin());
    log::start(config.audit_log.parent().map(Path::to_path_buf).unwrap_or_default());
    config.audit("start", &format!("bind={} version={VERSION} admin={}", config.bind, is_admin()));
    #[cfg(windows)]
    {
        win::watch_changes();
        uia::keep_warm();
        thread::spawn(act::learn_start_menu);
        let config = config.clone();
        input::on_double_escape(move || {
            let worked = turn::stop_all();
            win::stop_voice(worked);
            if worked {
                input::beep();
                config.audit("stopped", "the person pressed Esc twice");
                log::note("STOP", "the person pressed Esc twice");
            }
        });
    }
    exec::warm_up(0);

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let config = config.clone();
                thread::spawn(move || serve(&config, stream));
            }
            Err(e) => {
                eprintln!("pc-agent: accept failed: {e}");
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Replaces private or huge values by their length, for the log.
fn hide(json: Json, keys: &[&str]) -> Json {
    match json {
        Json::Obj(map) => Json::Obj(
            map.into_iter()
                .map(|(k, v)| match &v {
                    Json::Str(t) if keys.contains(&k.as_str()) => {
                        let length = format!("({} characters)", t.chars().count());
                        (k, Json::Str(length))
                    }
                    _ => (k, hide(v, keys)),
                })
                .collect(),
        ),
        Json::Arr(list) => Json::Arr(list.into_iter().map(|v| hide(v, keys)).collect()),
        other => other,
    }
}

/// One connection, any number of requests.
fn serve(config: &Config, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_nodelay(true);
    let mut buf = Vec::new();
    loop {
        match http::read_request(&mut stream, &mut buf) {
            Ok(Some(req)) => {
                let keep = !req.headers.get("connection").map(|c| c.eq_ignore_ascii_case("close")).unwrap_or(false);
                // A bug in one request must produce an answer, not a dead connection.
                let started = Instant::now();
                let detailed = log::on();
                if detailed {
                    let body = json::Parser::parse(&req.body).map(|b| hide(b, &["text", "value", "content"]).dump()).unwrap_or_else(|_| if req.body.trim().is_empty() { String::new() } else { format!("NOT JSON: {}", req.body) });
                    log::note("REQUEST", &format!("{} {} {:?} {body}", req.method, req.path, req.query));
                }
                // AI apps connected as a tool get their window in front; others
                // work behind the person's windows unless they ask.
                let tool = req.path.trim_end_matches('/') == "/mcp";
                turn::begin(req.headers.get("x-client").map_or(if tool { "mcp" } else { "" }, String::as_str), tool);
                let work = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(config, &req)));
                turn::end();
                let reply = work.unwrap_or_else(|_| {
                    config.audit("panic", &format!("{} {}", req.method, req.path));
                    (500, error("internal error in the agent; this request failed but the agent is still running")).into()
                });
                if detailed {
                    let (status, text) = match &reply {
                        Response::Json(code, j) => (*code, hide(j.clone(), &["image", "data"]).dump()),
                        Response::Text(code, t) => (*code, t.clone()),
                        Response::Bytes(kind, b) => (200, format!("{kind}, {} bytes", b.len())),
                        Response::Empty(code) => (*code, String::new()),
                    };
                    log::note("ANSWER", &format!("{status} in {} ms: {text}", started.elapsed().as_millis()));
                }
                if !http::respond(&mut stream, reply, keep) || !keep {
                    return;
                }
            }
            Ok(None) => return,
            Err(e) => {
                http::respond(&mut stream, (400, error(e)).into(), false);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
