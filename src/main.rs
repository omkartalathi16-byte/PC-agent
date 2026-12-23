//! pc-agent: a small, token-authenticated remote agent for a personal test PC.
//!
//! Design rules:
//! - Zero external crates. One binary, std only.
//! - Binds to 127.0.0.1 by default. Reach it through Tailscale
//!   (`tailscale serve`), never by exposing the port to the internet.
//! - Every endpoint requires `Authorization: Bearer <token>`. The token comes
//!   from AGENT_TOKEN or AGENT_TOKEN_FILE and is never logged.
//! - Every call is appended to an audit log. A STOP file next to the binary
//!   (or AGENT_STOP_FILE) makes the agent refuse all work: the kill switch.
//! - `/exec` is intentionally full shell access for the token holder. Treat
//!   the token like a house key: whoever holds it owns the machine at the
//!   privilege level the agent runs with.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_BODY: usize = 10 * 1024 * 1024;
const MAX_OUTPUT: usize = 200_000;
const MAX_READ: usize = 1024 * 1024;

static START: OnceLock<Instant> = OnceLock::new();

// ---------------------------------------------------------------------------
// Minimal JSON value, parser and serializer (enough for this API).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(map) => map.get(key),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_u64(&self) -> Option<u64> {
        match self {
            Json::Num(n) if *n >= 0.0 => Some(*n as u64),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn dump(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }
    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Num(n) => {
                if n.fract() == 0.0 && n.abs() < 9e15 {
                    out.push_str(&format!("{}", *n as i64));
                } else {
                    out.push_str(&format!("{n}"));
                }
            }
            Json::Str(s) => write_json_string(s, out),
            Json::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Json::Obj(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(k, out);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn parse(text: &'a str) -> Result<Json, String> {
        let mut p = Parser { bytes: text.as_bytes(), pos: 0 };
        let value = p.value()?;
        p.ws();
        if p.pos != p.bytes.len() {
            return Err("trailing characters after JSON value".into());
        }
        Ok(value)
    }
    fn ws(&mut self) {
        while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r') {
            self.pos += 1;
        }
    }
    fn peek(&mut self) -> Result<u8, String> {
        self.ws();
        self.bytes.get(self.pos).copied().ok_or_else(|| "unexpected end of JSON".to_string())
    }
    fn value(&mut self) -> Result<Json, String> {
        match self.peek()? {
            b'{' => {
                self.pos += 1;
                let mut map = BTreeMap::new();
                if self.peek()? == b'}' {
                    self.pos += 1;
                    return Ok(Json::Obj(map));
                }
                loop {
                    let key = match self.value()? {
                        Json::Str(s) => s,
                        _ => return Err("object key must be a string".into()),
                    };
                    if self.peek()? != b':' {
                        return Err("expected ':' in object".into());
                    }
                    self.pos += 1;
                    let val = self.value()?;
                    map.insert(key, val);
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b'}' => {
                            self.pos += 1;
                            return Ok(Json::Obj(map));
                        }
                        _ => return Err("expected ',' or '}' in object".into()),
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                let mut items = Vec::new();
                if self.peek()? == b']' {
                    self.pos += 1;
                    return Ok(Json::Arr(items));
                }
                loop {
                    items.push(self.value()?);
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b']' => {
                            self.pos += 1;
                            return Ok(Json::Arr(items));
                        }
                        _ => return Err("expected ',' or ']' in array".into()),
                    }
                }
            }
            b'"' => Ok(Json::Str(self.string()?)),
            b't' => self.literal("true", Json::Bool(true)),
            b'f' => self.literal("false", Json::Bool(false)),
            b'n' => self.literal("null", Json::Null),
            _ => self.number(),
        }
    }
    fn literal(&mut self, word: &str, value: Json) -> Result<Json, String> {
        if self.bytes[self.pos..].starts_with(word.as_bytes()) {
            self.pos += word.len();
            Ok(value)
        } else {
            Err(format!("invalid literal, expected {word}"))
        }
    }
    fn number(&mut self) -> Result<Json, String> {
        let start = self.pos;
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
        {
            self.pos += 1;
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "bad number")?;
        text.parse::<f64>().map(Json::Num).map_err(|_| format!("bad number: {text}"))
    }
    fn string(&mut self) -> Result<String, String> {
        // Assumes current byte is the opening quote.
        self.pos += 1;
        let mut out = String::new();
        loop {
            let byte = *self.bytes.get(self.pos).ok_or("unterminated string")?;
            self.pos += 1;
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos).ok_or("unterminated escape")?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'u' => {
                            let hex = self.bytes.get(self.pos..self.pos + 4).ok_or("bad \\u escape")?;
                            let hex = std::str::from_utf8(hex).map_err(|_| "bad \\u escape")?;
                            let mut code = u32::from_str_radix(hex, 16).map_err(|_| "bad \\u escape")?;
                            self.pos += 4;
                            // Surrogate pair.
                            if (0xD800..0xDC00).contains(&code)
                                && self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u".as_slice())
                            {
                                let hex2 = self.bytes.get(self.pos + 2..self.pos + 6).ok_or("bad surrogate")?;
                                let hex2 = std::str::from_utf8(hex2).map_err(|_| "bad surrogate")?;
                                let low = u32::from_str_radix(hex2, 16).map_err(|_| "bad surrogate")?;
                                code = 0x10000 + ((code - 0xD800) << 10) + (low.wrapping_sub(0xDC00) & 0x3FF);
                                self.pos += 6;
                            }
                            out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        }
                        _ => return Err("unknown escape".into()),
                    }
                }
                _ => {
                    // Copy the full UTF-8 sequence for this byte.
                    let mut end = self.pos;
                    while end < self.bytes.len() && (self.bytes[end] & 0xC0) == 0x80 {
                        end += 1;
                    }
                    let chunk = std::str::from_utf8(&self.bytes[self.pos - 1..end])
                        .map_err(|_| "invalid UTF-8 in string")?;
                    out.push_str(chunk);
                    self.pos = end;
                }
            }
        }
    }
}

fn obj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}
fn s(value: impl Into<String>) -> Json {
    Json::Str(value.into())
}
fn n(value: u64) -> Json {
    Json::Num(value as f64)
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
    fn load() -> Result<Config, String> {
        let token = match env::var("AGENT_TOKEN") {
            Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => {
                let file = env::var("AGENT_TOKEN_FILE")
                    .map_err(|_| "set AGENT_TOKEN or AGENT_TOKEN_FILE; refusing to run open")?;
                fs::read_to_string(&file)
                    .map_err(|e| format!("cannot read AGENT_TOKEN_FILE {file}: {e}"))?
                    .trim()
                    .to_string()
            }
        };
        if token.len() < 16 {
            return Err("token is too short; use at least 16 characters (32+ random bytes recommended)".into());
        }
        let exe_dir = env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        Ok(Config {
            token,
            bind: env::var("AGENT_BIND").unwrap_or_else(|_| "127.0.0.1:8765".to_string()),
            audit_log: env::var("AGENT_AUDIT_LOG")
                .map(PathBuf::from)
                .unwrap_or_else(|_| exe_dir.join("agent-audit.log")),
            stop_file: env::var("AGENT_STOP_FILE")
                .map(PathBuf::from)
                .unwrap_or_else(|_| exe_dir.join("STOP")),
        })
    }

    fn audit(&self, event: &str, detail: &str) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let detail: String = detail.chars().take(2000).collect();
        let line = obj(vec![
            ("ts_unix", n(ts)),
            ("event", s(event)),
            ("detail", s(detail)),
        ])
        .dump();
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&self.audit_log) {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// Constant-time comparison so token checks do not leak length-prefix timing.
fn token_matches(given: &str, expected: &str) -> bool {
    let given = given.as_bytes();
    let expected = expected.as_bytes();
    let mut diff = (given.len() ^ expected.len()) as u32;
    for i in 0..given.len().max(expected.len()) {
        let a = given.get(i).copied().unwrap_or(0) as u32;
        let b = expected.get(i).copied().unwrap_or(0) as u32;
        diff |= a ^ b;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Command execution with timeout and capped capture.
// ---------------------------------------------------------------------------

struct ExecResult {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
    duration_ms: u64,
}

fn shell_command(shell: &str, command: &str) -> Command {
    match shell {
        "cmd" => {
            let mut c = Command::new("cmd");
            c.args(["/C", command]);
            c
        }
        "bash" => {
            let mut c = Command::new("bash");
            c.args(["-lc", command]);
            c
        }
        "sh" => {
            let mut c = Command::new("sh");
            c.args(["-c", command]);
            c
        }
        // Default: PowerShell on Windows, bash elsewhere.
        _ if cfg!(windows) => {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", command]);
            c
        }
        _ => {
            let mut c = Command::new("bash");
            c.args(["-lc", command]);
            c
        }
    }
}

fn run_command(shell: &str, command: &str, cwd: Option<&str>, timeout_secs: u64) -> Result<ExecResult, String> {
    let started = Instant::now();
    let mut cmd = shell_command(shell, command);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child: Child = cmd.spawn().map_err(|e| format!("failed to start {shell}: {e}"))?;

    let mut out_pipe = child.stdout.take().expect("stdout piped");
    let mut err_pipe = child.stderr.take().expect("stderr piped");
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out_pipe.read_to_end(&mut buf);
        buf
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err_pipe.read_to_end(&mut buf);
        buf
    });

    let deadline = started + Duration::from_secs(timeout_secs.max(1));
    let (exit_code, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status.code(), false),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break (None, true);
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("waiting for command failed: {e}")),
        }
    };

    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    Ok(ExecResult {
        exit_code,
        stdout: truncate(&String::from_utf8_lossy(&stdout)),
        stderr: truncate(&String::from_utf8_lossy(&stderr)),
        timed_out,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

fn truncate(text: &str) -> String {
    if text.len() <= MAX_OUTPUT {
        text.to_string()
    } else {
        let mut cut = MAX_OUTPUT;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}\n...[truncated at {MAX_OUTPUT} bytes]", &text[..cut])
    }
}

// ---------------------------------------------------------------------------
// HTTP plumbing.
// ---------------------------------------------------------------------------

struct Request {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    body: String,
}

fn url_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_request(stream: &mut TcpStream) -> Result<Request, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = stream.read(&mut chunk).map_err(|e| e.to_string())?;
        if read == 0 {
            return Err("connection closed before headers".into());
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return Err("headers too large".into());
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().ok_or("empty request")?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or("bad request line")?.to_string();
    let target = parts.next().ok_or("bad request line")?.to_string();

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY {
        return Err(format!("body too large (max {MAX_BODY} bytes)"));
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);

    let (path, query) = match target.split_once('?') {
        Some((path, qs)) => {
            let mut map = BTreeMap::new();
            for pair in qs.split('&').filter(|p| !p.is_empty()) {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                map.insert(url_decode(k), url_decode(v));
            }
            (path.to_string(), map)
        }
        None => (target, BTreeMap::new()),
    };

    Ok(Request {
        method,
        path,
        query,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn respond(stream: &mut TcpStream, code: u16, body: &Json) {
    let text = body.dump();
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

fn error(message: impl Into<String>) -> Json {
    obj(vec![("error", s(message))])
}

// ---------------------------------------------------------------------------
// Endpoint handlers.
// ---------------------------------------------------------------------------

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn command_output_trim(program: &str) -> Option<String> {
    let output = Command::new(program).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn hostname() -> String {
    env_nonempty("COMPUTERNAME")
        .or_else(|| env_nonempty("HOSTNAME"))
        .or_else(|| {
            fs::read_to_string("/etc/hostname")
                .ok()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
        })
        .or_else(|| command_output_trim("hostname"))
        .unwrap_or_else(|| "unknown".to_string())
}

fn username() -> String {
    env_nonempty("USERNAME")
        .or_else(|| env_nonempty("USER"))
        .or_else(|| env_nonempty("LOGNAME"))
        .or_else(|| command_output_trim("whoami"))
        .unwrap_or_default()
}

fn handle(config: &Config, req: &Request) -> (u16, Json) {
    if config.stop_file.exists() {
        return (503, error("agent stopped via STOP file"));
    }
    let authorized = req
        .headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|given| token_matches(given.trim(), &config.token))
        .unwrap_or(false);
    if !authorized {
        config.audit("auth_rejected", &format!("{} {}", req.method, req.path));
        return (401, error("unauthorized"));
    }

    let route = (req.method.as_str(), req.path.as_str());
    config.audit("request", &format!("{} {}", req.method, req.path));

    match route {
        ("GET", "/health") => (200, obj(vec![
            ("ok", Json::Bool(true)),
            ("version", s(VERSION)),
            ("hostname", s(hostname())),
        ])),
        ("GET", "/system") => (200, obj(vec![
            ("hostname", s(hostname())),
            ("user", s(username())),
            ("os", s(env::consts::OS)),
            ("arch", s(env::consts::ARCH)),
            ("pid", n(std::process::id() as u64)),
            ("uptime_secs", n(START.get().map(|t| t.elapsed().as_secs()).unwrap_or(0))),
            ("cwd", s(env::current_dir().map(|p| p.display().to_string()).unwrap_or_default())),
            ("exe", s(env::current_exe().map(|p| p.display().to_string()).unwrap_or_default())),
            ("home", s(env::var("USERPROFILE").or_else(|_| env::var("HOME")).unwrap_or_default())),
            ("version", s(VERSION)),
        ])),
        ("POST", "/exec") => exec_endpoint(config, req),
        ("GET", "/fs/list") => fs_list(req),
        ("GET", "/fs/read") => fs_read(req),
        ("POST", "/fs/write") => fs_write(req),
        ("POST", "/fs/mkdir") => fs_mkdir(req),
        ("POST", "/fs/delete") => fs_delete(req),
        ("POST", "/fs/move") => fs_move(req),
        ("GET", "/processes") => processes(),
        ("POST", "/process/kill") => process_kill(req),
        ("GET", "/windows") => eyes_windows(),
        ("GET", "/ui-tree") => eyes_tree(req),
        ("GET", "/uia-tree") => eyes_uia_tree(req),
        ("GET", "/observe") => eyes_observe(req),
        ("GET", "/screenshot") => eyes_screenshot(req),
        ("POST", "/click") => eyes_click(req),
        ("POST", "/type") => eyes_type(req),
        ("POST", "/key") => eyes_key(req),
        _ => (404, error(format!("no such route: {} {}", req.method, req.path))),
    }
}

fn body_json(req: &Request) -> Result<Json, (u16, Json)> {
    if req.body.trim().is_empty() {
        return Ok(obj(vec![]));
    }
    Parser::parse(&req.body).map_err(|e| (400, error(format!("bad JSON body: {e}"))))
}

fn exec_endpoint(config: &Config, req: &Request) -> (u16, Json) {
    let body = match body_json(req) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let command = match body.get("command").and_then(|v| v.as_str()) {
        Some(c) if !c.trim().is_empty() => c.to_string(),
        _ => return (400, error("missing string field: command")),
    };
    let shell = body.get("shell").and_then(|v| v.as_str()).unwrap_or("default").to_string();
    let cwd = body.get("cwd").and_then(|v| v.as_str()).map(|v| v.to_string());
    let timeout = body.get("timeout_secs").and_then(|v| v.as_u64()).unwrap_or(120).min(3600);
    config.audit("exec", &format!("[{shell}] {command}"));
    match run_command(&shell, &command, cwd.as_deref(), timeout) {
        Ok(result) => (200, obj(vec![
            ("exit_code", result.exit_code.map(|c| Json::Num(c as f64)).unwrap_or(Json::Null)),
            ("stdout", s(result.stdout)),
            ("stderr", s(result.stderr)),
            ("timed_out", Json::Bool(result.timed_out)),
            ("duration_ms", n(result.duration_ms)),
        ])),
        Err(e) => (400, error(e)),
    }
}

fn query_path(req: &Request) -> Result<String, (u16, Json)> {
    req.query
        .get("path")
        .cloned()
        .ok_or_else(|| (400, error("missing query parameter: path")))
}

fn fs_list(req: &Request) -> (u16, Json) {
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

fn fs_read(req: &Request) -> (u16, Json) {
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

fn fs_write(req: &Request) -> (u16, Json) {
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

fn fs_mkdir(req: &Request) -> (u16, Json) {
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

fn fs_delete(req: &Request) -> (u16, Json) {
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

fn fs_move(req: &Request) -> (u16, Json) {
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

fn processes() -> (u16, Json) {
    let (shell, command) = if cfg!(windows) {
        ("cmd", "tasklist /FO CSV /NH")
    } else {
        ("sh", "ps -eo pid,comm,%cpu,%mem --no-headers")
    };
    match run_command(shell, command, None, 30) {
        Ok(result) => (200, obj(vec![("output", s(result.stdout))])),
        Err(e) => (400, error(e)),
    }
}

fn process_kill(req: &Request) -> (u16, Json) {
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
    match run_command(shell, &command, None, 30) {
        Ok(result) => (200, obj(vec![
            ("pid", n(pid)),
            ("exit_code", result.exit_code.map(|c| Json::Num(c as f64)).unwrap_or(Json::Null)),
            ("stdout", s(result.stdout)),
            ("stderr", s(result.stderr)),
        ])),
        Err(e) => (400, error(e)),
    }
}

// ---------------------------------------------------------------------------
// Entry point.
// ---------------------------------------------------------------------------

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(|a| a.as_str()) {
        Some("--version") | Some("-V") => {
            println!("pc-agent {VERSION}");
            return;
        }
        Some("--help") | Some("-h") => {
            println!(
                "pc-agent {VERSION}\n\n\
                 Usage: pc-agent [serve]\n\n\
                 Environment:\n  \
                 AGENT_TOKEN        bearer token (or AGENT_TOKEN_FILE)\n  \
                 AGENT_TOKEN_FILE   file containing the bearer token\n  \
                 AGENT_BIND         listen address (default 127.0.0.1:8765)\n  \
                 AGENT_AUDIT_LOG    audit log path (default next to the binary)\n  \
                 AGENT_STOP_FILE    kill-switch file path (default STOP next to the binary)\n\n\
                 Keep the bind on loopback and publish through Tailscale serve."
            );
            return;
        }
        Some("serve") | None => {}
        Some(other) => {
            eprintln!("unknown argument: {other} (try --help)");
            std::process::exit(2);
        }
    }

    let _ = START.set(Instant::now());
    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("pc-agent: {e}");
            std::process::exit(1);
        }
    };
    if !config.bind.starts_with("127.0.0.1") && !config.bind.starts_with("[::1]") {
        eprintln!(
            "pc-agent: WARNING binding to {} exposes the agent beyond loopback. \
             Prefer 127.0.0.1 + tailscale serve, or a Tailscale address with a firewall rule.",
            config.bind
        );
    }
    let listener = match TcpListener::bind(&config.bind) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("pc-agent: cannot bind {}: {e}", config.bind);
            std::process::exit(1);
        }
    };
    println!("pc-agent {VERSION} listening on {} (hostname {})", config.bind, hostname());
    config.audit("start", &format!("bind={} version={VERSION}", config.bind));

    for stream in listener.incoming() {
        match stream {
            Ok(mut stream) => {
                let config = config.clone();
                thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
                    match read_request(&mut stream) {
                        Ok(req) => {
                            let (code, body) = handle(&config, &req);
                            respond(&mut stream, code, &body);
                        }
                        Err(e) => respond(&mut stream, 400, &error(e)),
                    }
                });
            }
            Err(e) => eprintln!("pc-agent: accept failed: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip() {
        let text = r#"{"command":"echo \"hi\"\nbye","timeout_secs":30,"append":true,"items":[1,null,"x"]}"#;
        let value = Parser::parse(text).expect("parse");
        assert_eq!(value.get("command").and_then(|v| v.as_str()), Some("echo \"hi\"\nbye"));
        assert_eq!(value.get("timeout_secs").and_then(|v| v.as_u64()), Some(30));
        assert_eq!(value.get("append").and_then(|v| v.as_bool()), Some(true));
        let dumped = value.dump();
        let reparsed = Parser::parse(&dumped).expect("reparse");
        assert_eq!(value, reparsed);
    }

    #[test]
    fn json_unicode_escape() {
        let value = Parser::parse(r#"{"a":"é😀"}"#).expect("parse");
        assert_eq!(value.get("a").and_then(|v| v.as_str()), Some("é😀"));
    }

    #[test]
    fn json_rejects_garbage() {
        assert!(Parser::parse("{not json").is_err());
        assert!(Parser::parse("{} extra").is_err());
    }

    #[test]
    fn token_compare() {
        assert!(token_matches("secret-token-123", "secret-token-123"));
        assert!(!token_matches("secret-token-124", "secret-token-123"));
        assert!(!token_matches("short", "secret-token-123"));
        assert!(!token_matches("", "secret-token-123"));
    }

    #[test]
    fn url_decoding() {
        assert_eq!(url_decode("C%3A%5CUsers%5COmkar+Test"), "C:\\Users\\Omkar Test");
    }

    #[test]
    fn exec_echo() {
        let command = if cfg!(windows) { "echo agent-ok" } else { "echo agent-ok" };
        let result = run_command("default", command, None, 10).expect("exec");
        assert_eq!(result.exit_code, Some(0));
        assert!(result.stdout.contains("agent-ok"));
        assert!(!result.timed_out);
    }

    #[test]
    fn exec_timeout_kills() {
        let command = if cfg!(windows) { "Start-Sleep -Seconds 30" } else { "sleep 30" };
        let result = run_command("default", command, None, 1).expect("exec");
        assert!(result.timed_out);
    }
    #[test]
    fn eyes_scaling_and_fallback() {
        assert_eq!(scaled_dims(1920, 1080, 1024), (1024, 576));
        assert_eq!(scaled_dims(800, 600, 1024), (800, 600));
        assert_eq!(observe_mode(50, 20), "text");
        assert_eq!(observe_mode(1, 0), "screenshot");
        assert_eq!(observe_mode(10, 1), "screenshot");
    }

    #[test]
    fn eyes_bmp_and_base64() {
        let px = vec![0u8; 4 * 4 * 4];
        let bmp = bmp_encode(&px, 4, 4);
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(bmp.len(), 54 + 12 * 4);
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert!(est_tokens(4000) > est_tokens(400));
    }

    #[cfg(windows)]
    #[test]
    fn eyes_windows_live() {
        // Runs on GitHub's windows-latest VM via cargo test in CI.
        // cargo test captures println! for passing tests, so timings are
        // also written to the Actions step summary (visible on the run
        // page) and to eyes-timing.txt; println! alone would be hidden.
        let t0 = std::time::Instant::now();
        let (status, body) = eyes_windows();
        let windows_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(status, 200);
        assert!(body.get("windows").is_some());
        let req = Request { method: "GET".into(), path: "/observe".into(), query: BTreeMap::new(), headers: BTreeMap::new(), body: String::new() };
        let t0 = std::time::Instant::now();
        let (status, body) = eyes_observe(&req);
        let observe_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(status, 200);
        let mode = body.get("mode").and_then(|v| v.as_str()).unwrap_or("").to_string();
        assert!(mode == "text" || mode == "screenshot", "mode={mode}");
        let t0 = std::time::Instant::now();
        let (status, shot) = eyes_screenshot(&req);
        let screenshot_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let shot_bytes = shot.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
        assert_eq!(status, 200);
        let report = format!(
            "windows_ms={windows_ms:.2}\nobserve_ms={observe_ms:.2} mode={mode}\nscreenshot_ms={screenshot_ms:.2} bytes={shot_bytes}\n"
        );
        println!("{report}");
        let _ = std::fs::write("eyes-timing.txt", &report);
        if let Ok(summary) = std::env::var("GITHUB_STEP_SUMMARY") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(summary) {
                let _ = writeln!(f, "### pc-agent eyes timing (Windows VM)\n\n```\n{report}```");
            }
        }
    }

}

// ---------------------------------------------------------------------------
// Eyes: text-first GUI observation, screenshot only as fallback.
// Text tree uses Win32 child-window enumeration (zero crates, tiny RAM);
// full UI Automation is the planned phase 2 for custom-rendered apps.
// ---------------------------------------------------------------------------

fn scaled_dims(w: u32, h: u32, max_w: u32) -> (u32, u32) {
    if w == 0 || h == 0 || max_w == 0 || w <= max_w { return (w.max(1), h.max(1)); }
    (max_w, ((h as u64 * max_w as u64) / w as u64).max(1) as u32)
}

fn base64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for c in data.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if c.len() > 1 { T[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(b[2] & 63) as usize] as char } else { '=' });
    }
    out
}

/// 24-bit BMP from top-down BGRA pixels. BMP is larger than JPEG but needs
/// zero encoder dependencies; downscaling keeps payloads bounded.
fn bmp_encode(bgra: &[u8], w: u32, h: u32) -> Vec<u8> {
    let row = ((w * 3 + 3) / 4 * 4) as usize;
    let img = row * h as usize;
    let mut out = Vec::with_capacity(54 + img);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + img) as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(-(h as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    out.extend_from_slice(&(img as u32).to_le_bytes());
    out.extend_from_slice(&[0; 16]);
    // header is 54 bytes: fix size fields written above by truncation check
    out.truncate(54);
    for y in 0..h as usize {
        let start = out.len();
        for x in 0..w as usize {
            let i = (y * w as usize + x) * 4;
            if i + 2 < bgra.len() { out.extend_from_slice(&[bgra[i], bgra[i + 1], bgra[i + 2]]); }
            else { out.extend_from_slice(&[0, 0, 0]); }
        }
        while out.len() - start < row { out.push(0); }
    }
    out
}

/// Fallback decision: text is enough when the tree has named controls.
fn observe_mode(total: usize, named: usize) -> &'static str {
    if total >= 3 && named >= 2 { "text" } else { "screenshot" }
}

fn est_tokens(bytes: usize) -> u64 { (bytes as u64 + 3) / 4 }

#[cfg(not(windows))]
fn eyes_unsupported() -> (u16, Json) { (501, error("eyes endpoints require Windows")) }

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    pub type Hwnd = *mut c_void;
    #[repr(C)] #[derive(Clone, Copy, Default)]
    pub struct Rect { pub left: i32, pub top: i32, pub right: i32, pub bottom: i32 }
    #[repr(C)] #[derive(Clone, Copy, Default)]
    pub struct BitmapInfoHeader { pub size: u32, pub width: i32, pub height: i32, pub planes: u16, pub bit_count: u16, pub compression: u32, pub size_image: u32, pub x_ppm: i32, pub y_ppm: i32, pub clr_used: u32, pub clr_important: u32 }
    #[repr(C)] #[derive(Clone, Copy, Default)]
    pub struct BitmapInfo { pub header: BitmapInfoHeader, pub colors: [u32; 3] }
    #[repr(C)] #[derive(Clone, Copy, Default)]
    pub struct MouseInput { pub dx: i32, pub dy: i32, pub mouse_data: u32, pub flags: u32, pub time: u32, pub extra: usize }
    #[repr(C)] #[derive(Clone, Copy, Default)]
    pub struct KeyInput { pub vk: u16, pub scan: u16, pub flags: u32, pub time: u32, pub extra: usize }
    #[repr(C)] #[derive(Clone, Copy)]
    pub union InputUnion { pub mouse: MouseInput, pub key: KeyInput }
    #[repr(C)] #[derive(Clone, Copy)]
    pub struct Input { pub kind: u32, pub u: InputUnion }
    pub type EnumProc = unsafe extern "system" fn(Hwnd, isize) -> i32;
    #[link(name = "user32")]
    extern "system" {
        pub fn EnumWindows(p: EnumProc, l: isize) -> i32;
        pub fn EnumChildWindows(h: Hwnd, p: EnumProc, l: isize) -> i32;
        pub fn GetWindowTextW(h: Hwnd, buf: *mut u16, max: i32) -> i32;
        pub fn GetClassNameW(h: Hwnd, buf: *mut u16, max: i32) -> i32;
        pub fn GetWindowRect(h: Hwnd, r: *mut Rect) -> i32;
        pub fn IsWindowVisible(h: Hwnd) -> i32;
        pub fn GetForegroundWindow() -> Hwnd;
        pub fn GetWindowThreadProcessId(h: Hwnd, pid: *mut u32) -> u32;
        pub fn GetDC(h: Hwnd) -> *mut c_void;
        pub fn ReleaseDC(h: Hwnd, dc: *mut c_void) -> i32;
        pub fn GetSystemMetrics(i: i32) -> i32;
        pub fn SendInput(n: u32, inputs: *const Input, size: i32) -> u32;
        pub fn SetProcessDpiAwarenessContext(ctx: isize) -> i32;
    }
    #[link(name = "gdi32")]
    extern "system" {
        pub fn CreateCompatibleDC(dc: *mut c_void) -> *mut c_void;
        pub fn CreateCompatibleBitmap(dc: *mut c_void, w: i32, h: i32) -> *mut c_void;
        pub fn SelectObject(dc: *mut c_void, obj: *mut c_void) -> *mut c_void;
        pub fn StretchBlt(dst: *mut c_void, x: i32, y: i32, w: i32, h: i32, src: *mut c_void, sx: i32, sy: i32, sw: i32, sh: i32, rop: u32) -> i32;
        pub fn GetDIBits(dc: *mut c_void, bmp: *mut c_void, start: u32, lines: u32, bits: *mut c_void, info: *mut BitmapInfo, usage: u32) -> i32;
        pub fn DeleteObject(obj: *mut c_void) -> i32;
        pub fn DeleteDC(dc: *mut c_void) -> i32;
    }
    pub fn text(h: Hwnd, class: bool) -> String {
        let mut buf = [0u16; 512];
        let n = unsafe { if class { GetClassNameW(h, buf.as_mut_ptr(), 512) } else { GetWindowTextW(h, buf.as_mut_ptr(), 512) } };
        if n <= 0 { String::new() } else { String::from_utf16_lossy(&buf[..n as usize]) }
    }
    pub fn rect(h: Hwnd) -> Rect { let mut r = Rect::default(); unsafe { GetWindowRect(h, &mut r) }; r }
}

#[cfg(windows)]
fn collect_windows() -> Vec<Json> {
    use win::*;
    unsafe extern "system" fn cb(h: Hwnd, l: isize) -> i32 {
        let v = &mut *(l as *mut Vec<Json>);
        if IsWindowVisible(h) != 0 {
            let title = text(h, false);
            if !title.is_empty() {
                let r = rect(h);
                let mut pid = 0u32;
                GetWindowThreadProcessId(h, &mut pid);
                v.push(obj(vec![
                    ("hwnd", n(h as usize as u64)), ("title", s(title)),
                    ("class", s(text(h, true))), ("pid", n(pid as u64)),
                    ("x", Json::Num(r.left as f64)), ("y", Json::Num(r.top as f64)),
                    ("w", n((r.right - r.left).max(0) as u64)), ("h", n((r.bottom - r.top).max(0) as u64)),
                    ("foreground", Json::Bool(h == GetForegroundWindow())),
                ]));
            }
        }
        1
    }
    let mut v: Vec<Json> = Vec::new();
    unsafe { SetProcessDpiAwarenessContext(-4); EnumWindows(cb, &mut v as *mut _ as isize); }
    v
}

#[cfg(windows)]
fn collect_tree(root: win::Hwnd, cap: usize) -> Vec<Json> {
    use win::*;
    struct Ctx { items: Vec<Json>, cap: usize }
    unsafe extern "system" fn cb(h: Hwnd, l: isize) -> i32 {
        let ctx = &mut *(l as *mut Ctx);
        if ctx.items.len() >= ctx.cap { return 0; }
        if IsWindowVisible(h) != 0 {
            let r = rect(h);
            let name = text(h, false);
            let idx = ctx.items.len();
            ctx.items.push(obj(vec![
                ("ref", s(format!("@e{idx}"))), ("hwnd", n(h as usize as u64)),
                ("role", s(text(h, true))), ("name", s(name)),
                ("x", Json::Num(r.left as f64)), ("y", Json::Num(r.top as f64)),
                ("w", n((r.right - r.left).max(0) as u64)), ("h", n((r.bottom - r.top).max(0) as u64)),
            ]));
        }
        1
    }
    let mut ctx = Ctx { items: Vec::new(), cap };
    unsafe { EnumChildWindows(root, cb, &mut ctx as *mut _ as isize); }
    ctx.items
}

#[cfg(windows)]
fn screenshot(max_w: u32) -> Result<Json, String> {
    use win::*;
    unsafe {
        SetProcessDpiAwarenessContext(-4);
        let (x, y) = (GetSystemMetrics(76), GetSystemMetrics(77));
        let (sw, sh) = (GetSystemMetrics(78), GetSystemMetrics(79));
        if sw <= 0 || sh <= 0 { return Err("no screen metrics".into()); }
        let (dw, dh) = scaled_dims(sw as u32, sh as u32, max_w);
        let screen = GetDC(std::ptr::null_mut());
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, dw as i32, dh as i32);
        let old = SelectObject(mem, bmp);
        let ok = StretchBlt(mem, 0, 0, dw as i32, dh as i32, screen, x, y, sw, sh, 0x00CC0020);
        let mut pixels = vec![0u8; (dw * dh * 4) as usize];
        let mut info = BitmapInfo::default();
        info.header.size = 40; info.header.width = dw as i32; info.header.height = -(dh as i32);
        info.header.planes = 1; info.header.bit_count = 32;
        let got = if ok != 0 { GetDIBits(mem, bmp, 0, dh, pixels.as_mut_ptr() as *mut _, &mut info, 0) } else { 0 };
        SelectObject(mem, old); DeleteObject(bmp); DeleteDC(mem); ReleaseDC(std::ptr::null_mut(), screen);
        if got == 0 { return Err("capture failed".into()); }
        let mut rgb = Vec::with_capacity((dw * dh * 3) as usize);
        for px in pixels.chunks_exact(4) { rgb.extend_from_slice(&[px[2], px[1], px[0]]); }
        let mut jpg: Vec<u8> = Vec::new();
        let enc = jpeg_encoder::Encoder::new(&mut jpg, 72);
        if enc.encode(&rgb, dw as u16, dh as u16, jpeg_encoder::ColorType::Rgb).is_err() { return Err("jpeg encode failed".into()); }
        let bmp_bytes = jpg;
        let b64 = base64(&bmp_bytes);
        Ok(obj(vec![
            ("mode", s("screenshot")), ("format", s("jpeg-base64")),
            ("width", n(dw as u64)), ("height", n(dh as u64)),
            ("origin_x", Json::Num(x as f64)), ("origin_y", Json::Num(y as f64)),
            ("scale", Json::Num(dw as f64 / sw as f64)),
            ("bytes", n(bmp_bytes.len() as u64)), ("est_tokens", n(est_tokens(b64.len()))),
            ("image", s(b64)),
        ]))
    }
}

#[cfg(windows)]
fn send_mouse(x: i32, y: i32, button: &str, double: bool) {
    use win::*;
    let (sw, sh) = unsafe { (GetSystemMetrics(78).max(1), GetSystemMetrics(79).max(1)) };
    let (ox, oy) = unsafe { (GetSystemMetrics(76), GetSystemMetrics(77)) };
    let ax = ((x - ox) as f64 * 65535.0 / sw as f64) as i32;
    let ay = ((y - oy) as f64 * 65535.0 / sh as f64) as i32;
    let (down, up) = if button == "right" { (0x0008, 0x0010) } else { (0x0002, 0x0004) };
    let mk = |flags: u32| Input { kind: 0, u: InputUnion { mouse: MouseInput { dx: ax, dy: ay, flags: flags | 0x8000, ..Default::default() } } };
    let mut inputs = vec![mk(0x0001), mk(down), mk(up)];
    if double { inputs.push(mk(down)); inputs.push(mk(up)); }
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<Input>() as i32); }
}

#[cfg(windows)]
fn send_text(txt: &str) {
    use win::*;
    for unit in txt.encode_utf16() {
        let inputs = [
            Input { kind: 1, u: InputUnion { key: KeyInput { scan: unit, flags: 0x0004, ..Default::default() } } },
            Input { kind: 1, u: InputUnion { key: KeyInput { scan: unit, flags: 0x0004 | 0x0002, ..Default::default() } } },
        ];
        unsafe { SendInput(2, inputs.as_ptr(), std::mem::size_of::<Input>() as i32); }
    }
}

#[cfg(windows)]
fn send_key(key: &str) -> bool {
    use win::*;
    let vk: u16 = match key.to_ascii_lowercase().as_str() {
        "enter" | "return" => 0x0D, "tab" => 0x09, "escape" | "esc" => 0x1B,
        "space" => 0x20, "backspace" => 0x08, "delete" => 0x2E,
        "up" => 0x26, "down" => 0x28, "left" => 0x25, "right" => 0x27,
        "home" => 0x24, "end" => 0x23, "pageup" => 0x21, "pagedown" => 0x22,
        k if k.len() == 1 => k.as_bytes()[0].to_ascii_uppercase() as u16,
        _ => return false,
    };
    let inputs = [
        Input { kind: 1, u: InputUnion { key: KeyInput { vk, ..Default::default() } } },
        Input { kind: 1, u: InputUnion { key: KeyInput { vk, flags: 0x0002, ..Default::default() } } },
    ];
    unsafe { SendInput(2, inputs.as_ptr(), std::mem::size_of::<Input>() as i32); }
    true
}

/// Stamp a response with how long producing it took, so eye speed is
/// measurable on any machine (laptop included) from the API itself.
fn with_elapsed(mut body: Json, t0: std::time::Instant) -> Json {
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    if let Json::Obj(ref mut m) = body {
        m.insert("elapsed_ms".into(), Json::Num((ms * 100.0).round() / 100.0));
    }
    body
}

fn eyes_windows() -> (u16, Json) {
    #[cfg(windows)] { let t0 = std::time::Instant::now(); let w = collect_windows(); (200, with_elapsed(obj(vec![("windows", Json::Arr(w))]), t0)) }
    #[cfg(not(windows))] { eyes_unsupported() }
}

fn eyes_tree(req: &Request) -> (u16, Json) {
    #[cfg(windows)] {
        let t0 = std::time::Instant::now();
        let hwnd = req.query.get("hwnd").and_then(|v| v.parse::<usize>().ok())
            .map(|v| v as win::Hwnd)
            .unwrap_or_else(|| unsafe { win::GetForegroundWindow() });
        let items = collect_tree(hwnd, 400);
        let named = items.iter().filter(|i| !i.get("name").and_then(|v| v.as_str()).unwrap_or("").is_empty()).count();
        let payload = items.len();
        (200, with_elapsed(obj(vec![("mode", s("text")), ("count", n(payload as u64)), ("named", n(named as u64)), ("elements", Json::Arr(items))]), t0))
    }
    #[cfg(not(windows))] { let _ = req; eyes_unsupported() }
}

fn eyes_observe(req: &Request) -> (u16, Json) {
    #[cfg(windows)] {
        let t0 = std::time::Instant::now();
        let (status, tree) = eyes_tree(req);
        if status != 200 { return (status, tree); }
        let total = tree.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let named = tree.get("named").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        if observe_mode(total, named) == "text" { return (200, with_elapsed(tree, t0)); }
        let max_w = req.query.get("max_width").and_then(|v| v.parse().ok()).unwrap_or(1024);
        match screenshot(max_w) {
            Ok(mut shot) => {
                if let Json::Obj(ref mut m) = shot { m.insert("fallback_reason".into(), s(format!("text tree too sparse: {total} elements, {named} named"))); }
                (200, with_elapsed(shot, t0))
            }
            Err(e) => (500, error(e)),
        }
    }
    #[cfg(not(windows))] { let _ = req; eyes_unsupported() }
}

fn eyes_screenshot(req: &Request) -> (u16, Json) {
    #[cfg(windows)] {
        let t0 = std::time::Instant::now();
        let max_w = req.query.get("max_width").and_then(|v| v.parse().ok()).unwrap_or(1024);
        match screenshot(max_w) { Ok(v) => (200, with_elapsed(v, t0)), Err(e) => (500, error(e)) }
    }
    #[cfg(not(windows))] { let _ = req; eyes_unsupported() }
}

fn eyes_click(req: &Request) -> (u16, Json) {
    #[cfg(windows)] {
        let body = match body_json(req) { Ok(b) => b, Err(e) => return e };
        let x = body.get("x").and_then(|v| v.as_u64()).unwrap_or(0) as i32;
        let y = body.get("y").and_then(|v| v.as_u64()).unwrap_or(0) as i32;
        let button = body.get("button").and_then(|v| v.as_str()).unwrap_or("left");
        let double = matches!(body.get("double"), Some(Json::Bool(true)));
        send_mouse(x, y, button, double);
        (200, obj(vec![("ok", Json::Bool(true))]))
    }
    #[cfg(not(windows))] { let _ = req; eyes_unsupported() }
}

fn eyes_type(req: &Request) -> (u16, Json) {
    #[cfg(windows)] {
        let body = match body_json(req) { Ok(b) => b, Err(e) => return e };
        let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
        send_text(text);
        (200, obj(vec![("ok", Json::Bool(true)), ("chars", n(text.chars().count() as u64))]))
    }
    #[cfg(not(windows))] { let _ = req; eyes_unsupported() }
}

fn eyes_key(req: &Request) -> (u16, Json) {
    #[cfg(windows)] {
        let body = match body_json(req) { Ok(b) => b, Err(e) => return e };
        let key = body.get("key").and_then(|v| v.as_str()).unwrap_or("");
        if send_key(key) { (200, obj(vec![("ok", Json::Bool(true))])) } else { (400, error(format!("unknown key: {key}"))) }
    }
    #[cfg(not(windows))] { let _ = req; eyes_unsupported() }
}

#[cfg(windows)]
fn collect_uia_tree(root: win::Hwnd, cap: usize) -> Result<Vec<Json>, String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, TreeScope_Descendants};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let automation: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("UIAutomation create failed: {e}"))?;
        let element = automation.ElementFromHandle(HWND(root as _))
            .map_err(|e| format!("ElementFromHandle failed: {e}"))?;
        let condition = automation.CreateTrueCondition()
            .map_err(|e| format!("CreateTrueCondition failed: {e}"))?;
        let all = element.FindAll(TreeScope_Descendants, &condition)
            .map_err(|e| format!("FindAll failed: {e}"))?;
        let len = all.Length().unwrap_or(0);
        let mut items = Vec::new();
        for i in 0..len {
            if items.len() >= cap { break; }
            let Ok(el) = all.GetElement(i) else { continue };
            let name = el.CurrentName().map(|v| v.to_string()).unwrap_or_default();
            let control = el.CurrentControlType().map(|v| v.0).unwrap_or(0);
            if name.is_empty() && control == 50033 { continue; } // unnamed Pane noise
            let rect = el.CurrentBoundingRectangle().unwrap_or_default();
            let is_password = el.CurrentIsPassword().map(|v| v.as_bool()).unwrap_or(false);
            let idx = items.len();
            items.push(obj(vec![
                ("ref", s(format!("@e{idx}"))),
                ("role", s(control_type_name(control))),
                ("name", s(if is_password { "[password]".to_string() } else { name })),
                ("x", Json::Num(rect.left as f64)), ("y", Json::Num(rect.top as f64)),
                ("w", n((rect.right - rect.left).max(0) as u64)),
                ("h", n((rect.bottom - rect.top).max(0) as u64)),
            ]));
        }
        Ok(items)
    }
}

fn control_type_name(id: i32) -> &'static str {
    match id {
        50000 => "Button", 50001 => "Calendar", 50002 => "CheckBox", 50003 => "ComboBox",
        50004 => "Edit", 50005 => "Hyperlink", 50006 => "Image", 50007 => "ListItem",
        50008 => "List", 50009 => "Menu", 50010 => "MenuBar", 50011 => "MenuItem",
        50012 => "ProgressBar", 50013 => "RadioButton", 50014 => "ScrollBar",
        50015 => "Slider", 50016 => "Spinner", 50017 => "StatusBar", 50018 => "Tab",
        50019 => "TabItem", 50020 => "Text", 50021 => "ToolBar", 50022 => "ToolTip",
        50023 => "Tree", 50024 => "TreeItem", 50025 => "Custom", 50026 => "Group",
        50027 => "Thumb", 50028 => "DataGrid", 50029 => "DataItem", 50030 => "Document",
        50031 => "SplitButton", 50032 => "Window", 50033 => "Pane", 50034 => "Header",
        50035 => "HeaderItem", 50036 => "Table", 50037 => "TitleBar", 50038 => "Separator",
        _ => "Unknown",
    }
}

fn eyes_uia_tree(req: &Request) -> (u16, Json) {
    #[cfg(windows)] {
        let hwnd = req.query.get("hwnd").and_then(|v| v.parse::<usize>().ok())
            .map(|v| v as win::Hwnd)
            .unwrap_or_else(|| unsafe { win::GetForegroundWindow() });
        match collect_uia_tree(hwnd, 400) {
            Ok(items) => {
                let named = items.iter().filter(|i| !i.get("name").and_then(|v| v.as_str()).unwrap_or("").is_empty()).count();
                let count = items.len();
                (200, obj(vec![("mode", s("uia")), ("count", n(count as u64)), ("named", n(named as u64)), ("elements", Json::Arr(items))]))
            }
            Err(e) => (500, error(e)),
        }
    }
    #[cfg(not(windows))] { let _ = req; eyes_unsupported() }
}
