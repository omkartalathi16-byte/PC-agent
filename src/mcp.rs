//! The same tools over MCP (streamable HTTP, POST /mcp), for AI clients that
//! connect to MCP servers instead of calling the HTTP API directly.

use crate::http::Response;
use crate::json::{obj, s, Json, Parser};
use crate::{files, gui, turn, GUIDE};
use std::time::Duration;

fn tool(name: &str, about: &str, schema: &str) -> Json {
    // Lets the app tell looking from doing when it asks the person.
    let looks = matches!(name, "see" | "screenshot" | "guide" | "find_files");
    obj(vec![
        ("annotations", obj(vec![("readOnlyHint", Json::Bool(looks)), ("destructiveHint", Json::Bool(!looks))])),
        ("name", s(name)),
        ("description", s(about)),
        ("inputSchema", Parser::parse(schema).unwrap_or(Json::Null)),
    ])
}

fn tools() -> Json {
    Json::Arr(vec![
        tool(
            "powershell",
            "Run a PowerShell command on the PC. Prefer this for files, settings, installs and processes. Set session to keep variables between commands. To find files by name use find_files, not Get-ChildItem -Recurse.",
            r#"{"type":"object","properties":{"command":{"type":"string"},"cwd":{"type":"string"},"timeout_secs":{"type":"number"},"session":{"type":"string"}},"required":["command"]}"#,
        ),
        tool(
            "see",
            "List what is in an app window as text, with a ref (e12) for each control. Works on minimized windows. Use find to show only matching lines. When the person says 'this', 'that' or 'here', they mean what they point at with the mouse: use window 'mouse', the first line then says what is under it.",
            r#"{"type":"object","properties":{"window":{"type":"string","description":"window title or program name; omit for the current one; mouse for the one under the person's mouse pointer"},"find":{"type":"string"}}}"#,
        ),
        tool(
            "do",
            "Run several GUI steps in order and return the new screen. Steps: {do:open,app} (a program, file or web address; admin:true opens it as admin) {do:click,on} {do:type,on,text,enter} {do:key,keys} {do:wait,for,secs} (without 'for' it ends as soon as the window has finished changing) {do:scroll,dir} {do:drag,shot,from,to} {do:run,command} {do:focus|minimize|maximize|close}. 'on' is a ref like e12 or the control's text. The answer already shows the window after the steps, new things first, so do not take a screenshot to check. The window comes to the front once and stays; background:true works behind the person's window instead.",
            r#"{"type":"object","properties":{"window":{"type":"string"},"steps":{"type":"array","items":{"type":"object","properties":{"do":{"type":"string"},"on":{"type":"string"},"text":{"type":"string"},"app":{"type":"string"},"keys":{"type":"string"},"for":{"type":"string"},"command":{"type":"string"},"enter":{"type":"boolean"},"append":{"type":"boolean"},"keyboard":{"type":"boolean"},"args":{"type":"string"},"new":{"type":"boolean"},"admin":{"type":"boolean"},"find":{"type":"string"},"dir":{"type":"string"},"button":{"type":"string"},"double":{"type":"boolean"},"gone":{"type":"boolean"},"secs":{"type":"number"},"shot":{"type":"number"},"x":{"type":"number"},"y":{"type":"number"},"from":{"type":"array","items":{"type":"number"}},"to":{"type":"array","items":{"type":"number"}},"path":{"type":"array","items":{"type":"array","items":{"type":"number"}}}},"required":["do"]}},"background":{"type":"boolean"},"give_back_focus":{"type":"boolean"}},"required":["steps"]}"#,
        ),
        tool(
            "find_files",
            "Find files and folders by name, newest first. Takes seconds where PowerShell needs minutes. All words must be in the name, in any order: 'timesheet .xlsx'. Use | for either.",
            r#"{"type":"object","properties":{"name":{"type":"string"},"folder":{"type":"string","description":"where to search, with everything below it; omit for the person's own files"}},"required":["name"]}"#,
        ),
        tool(
            "screenshot",
            "Picture of one window, or the whole screen if window is omitted. Slow. Only for pictures, drawings and videos, or when see and do gave no useful text. Never to check a step: do already returns the new screen. If nothing changed since your last one, it says so instead of sending it again.",
            r#"{"type":"object","properties":{"window":{"type":"string"}}}"#,
        ),
        tool("guide", "Short instructions for controlling this PC well. Read once before starting.", r#"{"type":"object","properties":{}}"#),
    ])
}

fn text(ok: bool, body: String) -> Json {
    obj(vec![
        ("content", Json::Arr(vec![obj(vec![("type", s("text")), ("text", s(body))])])),
        ("isError", Json::Bool(!ok)),
    ])
}

/// Runs a tool, unless the person has just pressed Esc twice. If they do so
/// while it runs, that is the answer; `do` also says how far it got.
fn call(name: &str, args: &Json, exec: &dyn Fn(&Json) -> (u16, Json)) -> Json {
    if name != "guide" {
        if let Err(why) = turn::work() {
            return text(false, why);
        }
    }
    let answer = run(name, args, exec);
    match turn::halted() {
        Some(why) if name != "do" => text(false, why.into()),
        _ => answer,
    }
}

fn run(name: &str, args: &Json, exec: &dyn Fn(&Json) -> (u16, Json)) -> Json {
    match name {
        "powershell" => {
            let (_, r) = exec(args);
            let ok = r.flag("ok");
            text(ok, r.dump())
        }
        "see" => match gui::see_text(args.text(&["window"]).as_deref(), args.text(&["find"])) {
            Ok(t) => text(true, t),
            Err(e) => text(false, e),
        },
        "do" => {
            let (ok, t) = gui::do_text(args);
            text(ok, t)
        }
        "screenshot" => match gui::picture(args.text(&["window"]).as_deref()) {
            Ok((None, said)) => text(true, said),
            Ok((Some(jpeg), said)) => obj(vec![(
                "content",
                Json::Arr(vec![
                    obj(vec![("type", s("image")), ("mimeType", s("image/jpeg")), ("data", s(crate::base64(&jpeg)))]),
                    obj(vec![("type", s("text")), ("text", s(said))]),
                ]),
            )]),
            Err(e) => text(false, e),
        },
        "find_files" => match files::find(&args.text(&["name", "find"]).unwrap_or_default(), args.text(&["folder", "path"]).as_deref(), 30, Duration::from_secs(20)) {
            Ok(t) => text(true, t),
            Err(e) => text(false, e),
        },
        "guide" => text(true, format!("You have these as tools: powershell is /exec, see is /see, do is /do, find_files is /fs/find, screenshot is /screenshot. No address or token is needed.\n\n{GUIDE}")),
        other => text(false, format!("no tool called {other}; use powershell, see, do, find_files, screenshot or guide")),
    }
}

pub fn handle(msg: &Json, exec: &dyn Fn(&Json) -> (u16, Json)) -> Response {
    let method = msg.text(&["method"]).unwrap_or_default();
    let Some(id) = msg.get("id").cloned() else {
        if method == "notifications/cancelled" {
            if let Some(id) = msg.get("params").and_then(|p| p.get("requestId")) {
                turn::cancel(&id.dump());
            }
        }
        return Response::Empty(202); // notifications get no reply
    };
    if method == "tools/call" {
        turn::job(&id.dump());
    }
    let empty = obj(vec![]);
    let params = msg.get("params").unwrap_or(&empty);
    let result = match method.as_str() {
        "initialize" => Ok(obj(vec![
            ("protocolVersion", s(params.text(&["protocolVersion"]).unwrap_or_else(|| "2025-06-18".into()))),
            ("capabilities", obj(vec![("tools", obj(vec![]))])),
            ("serverInfo", obj(vec![("name", s("pc-agent")), ("version", s(env!("CARGO_PKG_VERSION")))])),
            ("instructions", s("Controls the user's Windows PC: installed apps (Teams, Spotify, Settings, Office), files, settings, and web pages in their own browser. \"Open X\" means the installed app if there is one: use do with {\"do\":\"open\",\"app\":\"X\"}. Use powershell for files and settings; see and do for apps. Call guide once first.")),
        ])),
        "ping" => Ok(obj(vec![])),
        "tools/list" => Ok(obj(vec![("tools", tools())])),
        "tools/call" => Ok(call(&params.text(&["name"]).unwrap_or_default(), params.get("arguments").unwrap_or(&empty), exec)),
        other => Err(format!("method not found: {other}")),
    };
    let mut reply = vec![("jsonrpc", s("2.0")), ("id", id)];
    match result {
        Ok(r) => reply.push(("result", r)),
        Err(e) => reply.push(("error", obj(vec![("code", Json::Num(-32601.0)), ("message", s(e))]))),
    }
    Response::Json(200, obj(reply))
}
