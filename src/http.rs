//! A small HTTP/1.1 server: keep-alive, size limits, JSON or plain text.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;

use crate::json::{obj, s, Json, Parser};

pub const MAX_BODY: usize = 10 * 1024 * 1024;

#[derive(Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

pub enum Response {
    Json(u16, Json),
    Text(u16, String),
    Bytes(&'static str, Vec<u8>),
    Empty(u16),
}

impl From<(u16, Json)> for Response {
    fn from(r: (u16, Json)) -> Response {
        Response::Json(r.0, r.1)
    }
}

pub fn error(message: impl Into<String>) -> Json {
    obj(vec![("ok", Json::Bool(false)), ("error", s(message))])
}

pub fn body_json(req: &Request) -> Result<Json, (u16, Json)> {
    if req.body.trim().is_empty() {
        return Ok(obj(vec![]));
    }
    Parser::parse(&req.body).map_err(|e| (400, error(format!("the body is not valid JSON: {e}"))))
}

pub fn url_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 2;
            }
            (b'+', _) => out.push(b' '),
            (byte, _) => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Read one request. `buf` carries bytes that arrived early for the next one.
/// Ok(None) means the client closed the connection.
pub fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<Option<Request>, String> {
    let mut chunk = [0u8; 16 * 1024];
    let header_end = loop {
        if let Some(pos) = find(buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return Err("headers too large".into());
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) if buf.is_empty() => return Ok(None),
            Ok(0) => return Err("connection closed before headers".into()),
            Ok(got) => buf.extend_from_slice(&chunk[..got]),
            Err(e) => return Err(e.to_string()),
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    buf.drain(..header_end);
    let mut lines = head.lines();
    let mut parts = lines.next().unwrap_or("").split_whitespace();
    let method = parts.next().ok_or("bad request line")?.to_string();
    let target = parts.next().ok_or("bad request line")?.to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    if headers.contains_key("transfer-encoding") {
        return Err("chunked bodies are not supported; send Content-Length".into());
    }
    let length: usize = match headers.get("content-length") {
        Some(v) => v.parse().map_err(|_| "bad Content-Length")?,
        None => 0,
    };
    if length > MAX_BODY {
        return Err(format!("body too large (max {MAX_BODY} bytes)"));
    }
    // PowerShell and curl wait up to a second for this before sending the body.
    if buf.len() < length && headers.get("expect").map(|e| e.eq_ignore_ascii_case("100-continue")).unwrap_or(false) {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    while buf.len() < length {
        match stream.read(&mut chunk) {
            Ok(0) => return Err("connection closed before the whole body arrived".into()),
            Ok(got) => buf.extend_from_slice(&chunk[..got]),
            Err(e) => return Err(e.to_string()),
        }
    }
    let body: Vec<u8> = buf.drain(..length).collect();
    let (path, qs) = target.split_once('?').unwrap_or((&target, ""));
    let query = qs
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (url_decode(k), url_decode(v))
        })
        .collect();
    Ok(Some(Request { method, path: path.to_string(), query, headers, body: String::from_utf8_lossy(&body).into_owned() }))
}

pub fn respond(stream: &mut TcpStream, response: Response, keep: bool) -> bool {
    let (code, kind, body) = match response {
        Response::Json(code, body) => (code, "application/json", body.dump().into_bytes()),
        Response::Text(code, body) => (code, "text/plain; charset=utf-8", body.into_bytes()),
        Response::Bytes(kind, body) => (200, kind, body),
        Response::Empty(code) => (code, "text/plain", vec![]),
    };
    let reason = match code {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let mut out = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
        body.len(),
        if keep { "keep-alive" } else { "close" }
    )
    .into_bytes();
    out.extend_from_slice(&body);
    stream.write_all(&out).is_ok()
}
