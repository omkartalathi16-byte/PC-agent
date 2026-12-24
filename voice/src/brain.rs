//! Deciding what a sentence means: was it meant for us, is it a command for
//! this app, and is it risky enough to ask first.

use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Clone)]
pub enum Act {
    /// Not addressed to us. Forget it.
    Ignore,
    /// Only the wake word was said; the next sentence is the command.
    Ready,
    Send(String),
    /// Ask for a spoken yes before sending this.
    Confirm(String),
    Cancelled,
    Stop,
}

pub struct Brain {
    pub wake: Vec<String>,
    pub risky: Vec<String>,
    awake_until: Option<Instant>,
    waiting: Option<(String, Instant)>,
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

impl Brain {
    pub fn new(wake: Vec<String>, risky: Vec<String>) -> Brain {
        let low = |v: Vec<String>| v.into_iter().map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect();
        Brain { wake: low(wake), risky: low(risky), awake_until: None, waiting: None }
    }

    /// The text after "Muse," or "Hey Muse,". None if it does not start with it.
    fn after_wake(&self, text: &str) -> Option<String> {
        let mut rest = text.trim();
        for _ in 0..3 {
            rest = rest.trim_start_matches(|c: char| !c.is_alphanumeric());
            let end = rest.find(|c: char| !c.is_alphanumeric()).unwrap_or(rest.len());
            let (word, tail) = rest.split_at(end);
            let word = word.to_lowercase();
            if self.wake.contains(&word) {
                return Some(tail.trim_start_matches(|c: char| !c.is_alphanumeric()).trim().to_string());
            }
            // "Hey" is short and often heard as one of its neighbours.
            if !matches!(word.as_str(), "hey" | "hay" | "pay" | "hi" | "ok" | "okay" | "hello") {
                return None;
            }
            rest = tail;
        }
        None
    }

    pub fn hear(&mut self, text: &str, now: Instant) -> Act {
        let called = self.after_wake(text);
        if let Some((command, until)) = self.waiting.take() {
            let said = words(called.as_deref().unwrap_or(text));
            let first = said.first().map(String::as_str).unwrap_or("");
            if now < until {
                if said.len() <= 4 && matches!(first, "yes" | "yeah" | "yep" | "confirm" | "confirmed") {
                    return Act::Send(command);
                }
                if said.len() <= 4 && matches!(first, "no" | "nope" | "cancel" | "stop") {
                    return Act::Cancelled;
                }
                if called.is_none() {
                    // Someone else talking must neither approve nor cancel it.
                    self.waiting = Some((command, until));
                    return Act::Ignore;
                }
            }
        }
        let awake = self.awake_until.take().map(|t| now < t).unwrap_or(false);
        let command = match called {
            Some(c) => c,
            None if awake => text.trim().to_string(),
            None => return Act::Ignore,
        };
        let said = words(&command);
        if said.is_empty() {
            self.awake_until = Some(now + Duration::from_secs(8));
            return Act::Ready;
        }
        if matches!(said.join(" ").as_str(), "stop listening" | "go to sleep" | "stop listening now" | "turn off the mic" | "turn off the microphone") {
            return Act::Stop;
        }
        if said.iter().any(|w| self.risky.contains(w)) {
            self.waiting = Some((command.clone(), now + Duration::from_secs(15)));
            return Act::Confirm(command);
        }
        Act::Send(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brain() -> Brain {
        Brain::new(vec!["Muse".into()], vec!["delete".into(), "send".into()])
    }

    #[test]
    fn only_sentences_that_start_with_the_name_count() {
        let mut b = brain();
        let t = Instant::now();
        assert_eq!(b.hear("MUSE, open the calculator and add 5 and 3.", t), Act::Send("open the calculator and add 5 and 3.".into()));
        assert_eq!(b.hear("Hey Muse, what time is it?", t), Act::Send("what time is it?".into()));
        assert_eq!(b.hear("The museum opens at 9.", t), Act::Ignore);
        assert_eq!(b.hear("I asked Muse to open it.", t), Act::Ignore);
        assert_eq!(b.hear("", t), Act::Ignore);
        assert_eq!(b.hear("Muse. Stop listening.", t), Act::Stop);
    }

    #[test]
    fn name_alone_waits_for_the_next_sentence_only() {
        let mut b = brain();
        let t = Instant::now();
        assert_eq!(b.hear("Hey Muse", t), Act::Ready);
        assert_eq!(b.hear("What time is it?", t), Act::Send("What time is it?".into()));
        assert_eq!(b.hear("And lunch?", t), Act::Ignore);
        assert_eq!(b.hear("Muse?", t), Act::Ready);
        assert_eq!(b.hear("Too late", t + Duration::from_secs(9)), Act::Ignore);
    }

    #[test]
    fn risky_commands_need_a_spoken_yes() {
        let mut b = brain();
        let t = Instant::now();
        let ask = |b: &mut Brain| assert_eq!(b.hear("Muse, delete the temp folder", t), Act::Confirm("delete the temp folder".into()));
        ask(&mut b);
        assert_eq!(b.hear("we had a nice lunch today", t), Act::Ignore);
        assert_eq!(b.hear("Yes.", t), Act::Send("delete the temp folder".into()));
        assert_eq!(b.hear("Yes.", t), Act::Ignore, "one yes approves one command");
        ask(&mut b);
        assert_eq!(b.hear("No, cancel.", t), Act::Cancelled);
        ask(&mut b);
        assert_eq!(b.hear("Yes", t + Duration::from_secs(16)), Act::Ignore, "a late yes approves nothing");
    }
}
