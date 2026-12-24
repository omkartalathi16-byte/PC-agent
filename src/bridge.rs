//! `pc-agent mcp`: lets a desktop AI app use the agent as a local tool. The app
//! starts this program and talks to it over stdin and stdout, one JSON message
//! per line. Tool calls are passed on to the running agent, which may have admin
//! rights that the app does not have.

use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::http::Response;
use crate::json::{n, obj, s, Json, Parser};
use crate::mcp;

/// Sends one message to the agent. The error says what the person can do.
fn forward(bind: &str, token: &str, body: &str) -> Result<String, String> {
    let off = |_| "The agent on this PC is not running. Ask the person to start it (scripts\\start.ps1, or the PcAgent task).".to_string();
    let mut stream = TcpStream::connect(bind).map_err(off)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3700)));
    let head = format!(
        "POST /mcp HTTP/1.1\r\nHost: {bind}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nX-Client: mcp-{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        std::process::id(),
        body.len()
    );
    let broken = |e: std::io::Error| format!("The agent stopped answering: {e}");
    stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(body.as_bytes())).map_err(broken)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(broken)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, reply) = text.split_once("\r\n\r\n").ok_or("The agent sent a broken answer")?;
    if head.starts_with("HTTP/1.1 20") {
        Ok(reply.trim().to_string())
    } else {
        Err(format!("The agent refused: {}", reply.trim()))
    }
}

/// The answer to one line, or None if it needs none.
pub fn answer(line: &str, send: &dyn Fn(&str) -> Result<String, String>) -> Option<String> {
    let msg = match Parser::parse(line) {
        Ok(m) => m,
        Err(e) => {
            let error = obj(vec![("code", Json::Num(-32700.0)), ("message", s(e))]);
            return Some(obj(vec![("jsonrpc", s("2.0")), ("id", Json::Null), ("error", error)]).dump());
        }
    };
    if msg.text(&["method"]).as_deref() == Some("notifications/cancelled") {
        let _ = send(&msg.dump()); // stops the command it is about
        return None;
    }
    let id = msg.get("id")?.clone();
    if msg.text(&["method"]).as_deref() == Some("tools/call") {
        return Some(send(&msg.dump()).unwrap_or_else(|why| {
            let content = Json::Arr(vec![obj(vec![("type", s("text")), ("text", s(why))])]);
            let result = obj(vec![("content", content), ("isError", Json::Bool(true))]);
            obj(vec![("jsonrpc", s("2.0")), ("id", id), ("result", result)]).dump()
        }));
    }
    // The rest is answered here, so the tools show up even if the agent starts later.
    match mcp::handle(&msg, &|_| (500, obj(vec![("ok", n(0))]))) {
        Response::Json(_, reply) => Some(reply.dump()),
        _ => None,
    }
}

pub fn run(bind: String, token: String) {
    let to = Arc::new((bind, token));
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let mut busy = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let (to, out) = (to.clone(), out.clone());
        // Side by side: a long command must not hold up the next question.
        busy.push(thread::spawn(move || {
            if let Some(reply) = answer(&line, &|body| forward(&to.0, &to.1, body)) {
                let mut out = out.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writeln!(out, "{reply}").and_then(|_| out.flush());
            }
        }));
        busy.retain(|t| !t.is_finished());
    }
    for t in busy {
        let _ = t.join();
    }
}
