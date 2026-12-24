//! Talking to pc-agent on this same PC.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

#[derive(Clone)]
pub struct Agent {
    address: String,
    token: String,
}

impl Agent {
    pub fn new(address: &str, dir: &Path) -> Result<Agent, String> {
        let token = match std::env::var("AGENT_TOKEN") {
            Ok(t) if !t.trim().is_empty() => t,
            _ => {
                let file = dir.join("token.txt");
                std::fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?
            }
        };
        Ok(Agent { address: address.to_string(), token: token.trim().to_string() })
    }

    /// Run GUI steps. The answer is what the agent said, or why it failed.
    pub fn steps(&self, body: Value) -> Result<String, String> {
        let body = body.to_string();
        let offline = |e: std::io::Error| format!("pc-agent is not answering on {}: {e}", self.address);
        let mut stream = TcpStream::connect(&self.address).map_err(offline)?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
        let head = format!(
            "POST /do HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nX-Client: voice\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.address,
            self.token,
            body.len()
        );
        stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(body.as_bytes())).map_err(offline)?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).map_err(offline)?;
        let text = String::from_utf8_lossy(&raw);
        let (head, reply) = text.split_once("\r\n\r\n").ok_or("pc-agent sent a broken answer")?;
        if !head.starts_with("HTTP/1.1 200") {
            return Err(format!("pc-agent refused: {}", reply.trim()));
        }
        // "2 FAILED type: the reason"
        if let Some(why) = reply.lines().find_map(|l| l.split_once(" FAILED ")) {
            return Err(why.1.split_once(": ").map_or(why.1, |(_, reason)| reason).to_string());
        }
        if reply.contains("STILL IN THE BOX") {
            return Err("The text is in the chat box but was not sent.".into());
        }
        Ok(reply.to_string())
    }

    /// Make sure the chat app is running, without bringing it to the front.
    /// Returns its window, so that nothing is ever typed into another program
    /// that happens to have the same word in its title.
    pub fn open(&self, app: &str, args: &str, window: &str) -> Result<String, String> {
        let reply = self.steps(json!({
            "see": false, "give_back_focus": true,
            "steps": [{"do": "open", "app": app, "args": args, "window": window, "background": true}]
        }))?;
        let id = reply.split("[window ").nth(1).and_then(|r| r.split(']').next());
        id.map(str::to_string).ok_or(format!("cannot tell which window belongs to {app}"))
    }

    /// Some apps have several modes, such as chat and code. Picks the right one
    /// unless it is already on, because picking it again may start a new chat.
    pub fn pick(&self, window: &str, mode: &str) -> Result<(), String> {
        let steps = |step: Value| self.steps(json!({"window": window, "see": false, "give_back_focus": true, "steps": [step]}));
        steps(json!({"do": "wait", "for": mode.split_once(' ').map_or(mode, |(_, name)| name), "secs": 15}))?;
        let now = steps(json!({"do": "see", "find": mode}))?;
        if !now.lines().any(|l| l.trim_end().ends_with(&format!("{mode} [selected]"))) {
            steps(json!({"do": "click", "on": mode}))?;
        }
        Ok(())
    }

    /// The refs of the controls with exactly these kinds and names, such as
    /// "button Stop". A chat is full of similar names, like "Stop response".
    pub fn find(&self, window: &str, controls: &[&str]) -> Result<Vec<Option<String>>, String> {
        // One look for all of them.
        let steps = json!([{"do": "see", "find": controls.join("|")}]);
        let reply = self.steps(json!({"window": window, "see": false, "give_back_focus": true, "steps": steps}))?;
        Ok(controls.iter().map(|c| exact(&reply, c)).collect())
    }

    pub fn click(&self, window: &str, on: &str) -> Result<(), String> {
        self.steps(json!({"window": window, "see": false, "give_back_focus": true, "steps": [{"do": "click", "on": on}]})).map(|_| ())
    }

    /// Bring a window to the front, and leave it there.
    pub fn focus(&self, window: &str) -> Result<(), String> {
        self.steps(json!({"window": window, "see": false, "steps": [{"do": "focus"}]})).map(|_| ())
    }

    /// Like the X of the window. Chat apps go on running next to the clock.
    pub fn close(&self, window: &str) -> Result<(), String> {
        self.steps(json!({"window": window, "see": false, "steps": [{"do": "close"}]})).map(|_| ())
    }

    /// Put one message in the chat app and send it. `window` comes from `open`.
    pub fn say(&self, window: &str, text_box: &str, text: &str) -> Result<String, String> {
        self.steps(json!({
            "window": window, "see": false, "give_back_focus": true,
            "steps": [{"do": "type", "on": text_box, "text": text, "enter": true}]
        }))
    }
}

/// Lines look like `e12 button Stop [focused]`.
fn exact(reply: &str, control: &str) -> Option<String> {
    reply.lines().find_map(|line| {
        let (id, mut name) = line.trim().split_once(' ')?;
        if !id.strip_prefix('e').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            return None;
        }
        while let Some((before, _)) = name.strip_suffix(']').and_then(|n| n.rsplit_once(" [")) {
            name = before;
        }
        name.eq_ignore_ascii_case(control).then(|| id.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_button_counts() {
        let screen = "1 ok see: WINDOW \"Stop - Claude\" (claude) open\ne456 button Stopped opening youtube.com [focused]\ne474 button Stop response\ne558 button Stop [focused] [selected]\n";
        assert_eq!(exact(screen, "button Stop"), Some("e558".into()));
        assert_eq!(exact(screen, "button stop response"), Some("e474".into()));
        assert_eq!(exact(screen, "button Cancel"), None);
        assert_eq!(exact("1 ok see: WINDOW\nextra button Stop", "button Stop"), None);
    }
}
