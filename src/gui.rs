//! HTTP endpoints for the eyes and hands. /see and /do are the main ones; the
//! older single-purpose routes are kept so existing clients still work.

use crate::http::{body_json, error, Request, Response};
use crate::json::{n, obj, s, Json};
use crate::{act, input, shot, uia, win};
use std::time::Instant;

type Reply = (u16, Json);

fn num(v: i32) -> Json {
    Json::Num(v as f64)
}

fn stamp(mut body: Json, t0: Instant) -> Json {
    if let Json::Obj(m) = &mut body {
        m.insert("elapsed_ms".into(), Json::Num((t0.elapsed().as_secs_f64() * 10_000.0).round() / 10.0));
    }
    body
}

fn window(req: &Request) -> Option<String> {
    ["window", "hwnd"].iter().find_map(|k| req.query.get(*k)).cloned()
}

fn yes(req: &Request, key: &str) -> bool {
    matches!(req.query.get(key).map(String::as_str), Some("1" | "true" | "yes"))
}

pub fn see_text(window: Option<&str>, find: Option<String>) -> Result<String, String> {
    act::see(window, &act::Look { find, ..act::Look::normal() })
}

pub fn do_text(body: &Json) -> (bool, String) {
    let r = act::run_steps(body);
    (r.ok, r.text)
}

/// A picture for an AI and what to say with it. No picture if nothing changed
/// since the last one.
pub fn picture(window: Option<&str>) -> Result<(Option<Vec<u8>>, String), String> {
    let h = window.map(|w| act::target(Some(w))).transpose()?.map(|w| w.hwnd);
    Ok(match shot::look(h, 1280)? {
        shot::Picture::Same(id, ago) => (
            None,
            format!(
                "Nothing changed since screenshot {id}, which you got {} seconds ago, so it is not sent again. You can still click in it with \"shot\":{id}. If you no longer have that picture, ask once more and you get a new one.",
                ago.as_secs()
            ),
        ),
        shot::Picture::New(p, before) => {
            let id = p.id;
            let mut said = format!("This is screenshot {id}. To click in it use do with {{\"do\":\"click\",\"shot\":{id},\"x\":..,\"y\":..}}");
            if let Some((old, (x, y, w, h))) = before {
                said += &format!(". Since screenshot {old} only the part from ({x},{y}) to ({},{}) changed", x + w, y + h);
            }
            (Some(p.jpeg), said)
        }
    })
}

pub fn see(req: &Request) -> Response {
    let opts = act::Look {
        find: req.query.get("find").cloned(),
        max: req.query.get("max").and_then(|v| v.parse().ok()).unwrap_or(100),
        positions: yes(req, "pos"),
        ocr: yes(req, "ocr"),
    };
    match act::see(window(req).as_deref(), &opts) {
        Ok(t) => Response::Text(200, t),
        Err(e) => Response::Text(409, format!("FAILED {e}\n")),
    }
}

pub fn perform(req: &Request) -> Response {
    let body = match body_json(req) {
        Ok(b) => b,
        Err(e) => return e.into(),
    };
    let r = act::run_steps(&body);
    // Always 200: some clients hide the text of an error status from the AI.
    Response::Text(200, r.text)
}

pub fn windows(req: &Request) -> Reply {
    let t0 = Instant::now();
    let fg = win::foreground();
    let list = win::list(yes(req, "all")).into_iter().map(|w| {
        let (x, y, ww, h) = w.rect;
        let mut o = vec![
            ("hwnd", n(w.hwnd as u64)),
            ("title", s(w.title)),
            ("process", s(w.process)),
            ("class", s(w.class)),
            ("pid", n(w.pid as u64)),
            ("state", s(w.state)),
            ("minimized", Json::Bool(w.state == "minimized")),
            ("foreground", Json::Bool(w.hwnd == fg)),
        ];
        // A minimized window has no real position, so do not report a fake one.
        if w.state != "minimized" {
            o.extend([("x", num(x)), ("y", num(y)), ("w", num(ww)), ("h", num(h))]);
        }
        obj(o)
    });
    (200, stamp(obj(vec![("windows", Json::Arr(list.collect()))]), t0))
}

fn elements(els: &[uia::El], clickable: bool) -> Json {
    Json::Arr(
        els.iter()
            .map(|e| {
                let (cx, cy) = e.center();
                let mut o = vec![
                    ("ref", s(format!("e{}", e.id))),
                    ("role", s(e.role)),
                    ("name", s(if e.password { "[password]".to_string() } else { e.name.clone() })),
                    ("enabled", Json::Bool(e.enabled)),
                ];
                if !e.value.is_empty() {
                    o.push(("value", s(win::clip(&e.value, 500))));
                }
                if !e.text.is_empty() {
                    o.push(("text", s(e.text.clone())));
                }
                if clickable {
                    o.extend([("x", num(e.x)), ("y", num(e.y)), ("w", num(e.w)), ("h", num(e.h)), ("center_x", num(cx)), ("center_y", num(cy))]);
                }
                obj(o)
            })
            .collect(),
    )
}

/// JSON version of /see: controls first, recognised text second, a picture
/// only when neither works.
pub fn observe(req: &Request) -> Reply {
    let t0 = Instant::now();
    if let Some(why) = win::desktop_blocked() {
        return (409, error(why));
    }
    let w = match act::target(window(req).as_deref()) {
        Ok(w) => w,
        Err(e) => return (409, error(e)),
    };
    let view = act::look(&w, yes(req, "ocr"));
    if let Ok(v) = &view {
        if v.els.len() >= 3 || !v.words.is_empty() {
            let words = v.words.iter().enumerate().map(|(i, w)| obj(vec![("ref", s(format!("o{}", i + 1))), ("text", s(w.text.clone()))]));
            let body = obj(vec![
                ("mode", s(v.mode)),
                ("window", s(v.window.title.clone())),
                ("process", s(v.window.process.clone())),
                ("state", s(v.window.state)),
                ("count", n((v.els.len() + v.words.len()) as u64)),
                ("named", n(v.els.iter().filter(|e| !e.name.is_empty()).count() as u64)),
                ("elements", elements(&v.els, v.window.state != "minimized")),
                ("screen_text", Json::Arr(words.collect())),
            ]);
            return (200, stamp(body, t0));
        }
    }
    let max_w = req.query.get("max_width").and_then(|v| v.parse().ok()).unwrap_or(1024);
    match shot::take(Some(w.hwnd), max_w) {
        Ok(p) => {
            let mut body = p.json();
            if let Json::Obj(m) = &mut body {
                m.insert("fallback_reason".into(), s(view.err().unwrap_or_else(|| "this window has no readable text".into())));
            }
            (200, stamp(body, t0))
        }
        Err(e) => (500, error(e)),
    }
}

/// Everything UI Automation reports, unfiltered.
pub fn uia_tree(req: &Request) -> Reply {
    let t0 = Instant::now();
    match act::target(window(req).as_deref()).and_then(|w| uia::scan_all(w.hwnd)) {
        Ok(els) => {
            let total = els.len();
            let max = req.query.get("max").and_then(|v| v.parse().ok()).unwrap_or(400);
            let named = els.iter().filter(|e| !e.name.is_empty()).count();
            let els = &els[..total.min(max)];
            (200, stamp(obj(vec![("mode", s("uia")), ("count", n(total as u64)), ("named", n(named as u64)), ("elements", elements(els, true))]), t0))
        }
        Err(e) => (409, error(e)),
    }
}

pub fn screenshot(req: &Request) -> Response {
    let t0 = Instant::now();
    let h = match window(req).map(|w| act::target(Some(&w))).transpose() {
        Ok(w) => w.map(|w| w.hwnd),
        Err(e) => return (409, error(e)).into(),
    };
    let max_w = req.query.get("max_width").and_then(|v| v.parse().ok()).unwrap_or(1024);
    match shot::take(h, max_w) {
        Ok(p) if req.query.get("format").map(String::as_str) == Some("jpeg") => Response::Bytes("image/jpeg", p.jpeg),
        Ok(p) => (200, stamp(p.json(), t0)).into(),
        Err(e) => (500, error(win::desktop_blocked().map(str::to_string).unwrap_or(e))).into(),
    }
}

/// Old single-action routes. With a control name or a window they go through
/// the same checked path as /do; bare calls act on whatever is in front.
pub fn single(req: &Request, verb: &str) -> Reply {
    let mut body = match body_json(req) {
        Ok(b) => b,
        Err(e) => return e,
    };
    if let Some(why) = win::desktop_blocked() {
        return (409, error(why));
    }
    let aimed = body.text(&["on", "target", "element", "ref", "name", "window", "hwnd"]).is_some() || body.get("shot").is_some();
    let done = if aimed {
        if let Json::Obj(m) = &mut body {
            m.insert("do".into(), s(verb));
            m.insert("see".into(), Json::Bool(false));
        }
        let r = act::run_steps(&body);
        let said = r.text.trim().to_string();
        if r.ok { Ok(said) } else { Err(said) }
    } else {
        match verb {
            "click" => match (body.get("x").and_then(|v| v.as_i64()), body.get("y").and_then(|v| v.as_i64())) {
                (Some(x), Some(y)) => {
                    let button = body.text(&["button"]).unwrap_or_else(|| "left".into());
                    input::click(x as i32, y as i32, &button, body.flag("double")).map(|_| format!("clicked at ({x},{y})"))
                }
                _ => Err("click needs \"on\" (a ref like e12 or the control's text), or both x and y".into()),
            },
            "type" => match body.text(&["text"]) {
                Some(t) => input::text(&t, || true).map(|_| format!("typed {} characters", t.chars().count())),
                None => Err("missing string field: text".into()),
            },
            _ => match body.text(&["key", "keys"]) {
                Some(k) => input::keys(&k, || true).map(|_| format!("pressed {k}")),
                None => Err("missing string field: key".into()),
            },
        }
    };
    match done {
        Ok(said) => (200, obj(vec![("ok", Json::Bool(true)), ("result", s(said))])),
        Err(e) => (409, error(e)),
    }
}
