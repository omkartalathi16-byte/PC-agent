//! What belongs to one request: who asks, which window they work on, whether
//! that window may come to the front, and whether they still want the answer.
//!
//! Several programs use the agent at once. The voice program looking at the
//! chat app must not change which window the AI is working in.
//!
//! This is also where the emergency stop lives: when the person presses Esc
//! twice, everything that is running ends and nothing new starts for a moment.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Why a request has to end early.
const CANCELLED: u8 = 1;
const STOPPED: u8 = 2;
const STOP_TEXT: &str = "STOPPED: the person pressed Esc twice to stop you. Do not continue and do not try again. Tell them that you stopped, and wait for their next message.";

#[derive(Default, Clone)]
struct Turn {
    client: String,
    window: isize,
    front: bool,
    job: Option<String>,
    /// Its number while it does something the emergency stop has to end.
    work: Option<u64>,
    stop: Arc<AtomicU8>,
}

/// The emergency stop.
struct Guard {
    active: BTreeMap<u64, Arc<AtomicU8>>,
    next: u64,
    /// When the last piece of work ended.
    ended: Option<Instant>,
    /// When the person stopped everything, and whether an AI has been told.
    stop: Option<(Instant, bool)>,
}

impl Guard {
    /// Nothing starts in this time after a stop.
    const PAUSE: Duration = Duration::from_secs(10);
    /// An AI that was thinking at the time is told when it comes back, and Esc
    /// counts as a stop this long after its last request.
    const RECENT: Duration = Duration::from_secs(60);

    const fn new() -> Guard {
        Guard { active: BTreeMap::new(), next: 0, ended: None, stop: None }
    }

    fn enter(&mut self, flag: &Arc<AtomicU8>, now: Instant) -> Result<u64, String> {
        if let Some((at, told)) = &mut self.stop {
            let ago = now.saturating_duration_since(*at);
            if ago < Guard::PAUSE || (!*told && ago < Guard::RECENT) {
                *told = true;
                return Err(STOP_TEXT.into());
            }
        }
        self.next += 1;
        self.active.insert(self.next, flag.clone());
        Ok(self.next)
    }

    fn leave(&mut self, id: u64, now: Instant) {
        self.active.remove(&id);
        self.ended = Some(now);
    }

    /// False if no AI is at work, so that Esc keeps its normal meaning.
    fn stop(&mut self, now: Instant) -> bool {
        let recent = self.ended.is_some_and(|at| now.saturating_duration_since(at) < Guard::RECENT);
        if self.active.is_empty() && !recent {
            return false;
        }
        for flag in self.active.values() {
            flag.store(STOPPED, Ordering::SeqCst);
        }
        self.stop = Some((now, !self.active.is_empty()));
        true
    }
}

static GUARD: Mutex<Guard> = Mutex::new(Guard::new());

thread_local! {
    static NOW: RefCell<Turn> = RefCell::default();
}
/// The window each client worked on last.
static LAST: Mutex<BTreeMap<String, isize>> = Mutex::new(BTreeMap::new());
/// Requests that can still be cancelled.
static RUNNING: Mutex<BTreeMap<String, Arc<AtomicU8>>> = Mutex::new(BTreeMap::new());

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Call at the start of every request, with a name for the program that asks.
/// `front`: its windows may come to the front and stay there.
pub fn begin(client: &str, front: bool) {
    let window = lock(&LAST).get(client).copied().unwrap_or(0);
    NOW.with(|t| *t.borrow_mut() = Turn { client: client.to_string(), window, front, ..Turn::default() });
}

/// Call before a request does anything on the PC. An error means the person has
/// just stopped the AI. The voice program is the person's own and always works.
pub fn work() -> Result<(), String> {
    NOW.with(|t| {
        let mut t = t.borrow_mut();
        if t.work.is_none() && t.client != "voice" {
            t.work = Some(lock(&GUARD).enter(&t.stop, Instant::now())?);
        }
        Ok(())
    })
}

/// The person pressed Esc twice. True if there was something to stop.
pub fn stop_all() -> bool {
    lock(&GUARD).stop(Instant::now())
}

pub fn end() {
    let turn = NOW.with(|t| std::mem::take(&mut *t.borrow_mut()));
    if let Some(id) = turn.work {
        lock(&GUARD).leave(id, Instant::now());
    }
    if let Some(job) = &turn.job {
        lock(&RUNNING).remove(job);
    }
    if turn.window != 0 {
        let mut last = lock(&LAST);
        if last.len() > 50 {
            last.clear(); // one per program that ever asked
        }
        last.insert(turn.client, turn.window);
    }
}

/// The name of the program that asks.
pub fn client() -> String {
    NOW.with(|t| t.borrow().client.clone())
}

/// The window being worked on, 0 if none yet.
pub fn window() -> isize {
    NOW.with(|t| t.borrow().window)
}

pub fn set_window(h: isize) {
    NOW.with(|t| t.borrow_mut().window = h);
}

pub fn front() -> bool {
    NOW.with(|t| t.borrow().front)
}

pub fn set_front(front: bool) {
    NOW.with(|t| t.borrow_mut().front = front);
}

/// Give this request the number the client may cancel it by.
pub fn job(id: &str) {
    NOW.with(|t| {
        let mut t = t.borrow_mut();
        let key = format!("{} {id}", t.client);
        lock(&RUNNING).insert(key.clone(), t.stop.clone());
        t.job = Some(key);
    });
}

/// Stop another request of the same client.
pub fn cancel(id: &str) {
    let key = NOW.with(|t| format!("{} {id}", t.borrow().client));
    if let Some(flag) = lock(&RUNNING).get(&key) {
        flag.store(CANCELLED, Ordering::SeqCst);
    }
}

/// Why this request must not go on, in words for the AI: the person stopped it,
/// or nobody waits for the answer any more.
pub fn halted() -> Option<&'static str> {
    match NOW.with(|t| t.borrow().stop.load(Ordering::SeqCst)) {
        0 => None,
        STOPPED => Some(STOP_TEXT),
        _ => Some("cancelled"),
    }
}

pub fn cancelled() -> bool {
    halted().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_do_not_disturb_each_other() {
        begin("ai", true);
        set_window(11);
        end();
        begin("voice", false);
        assert_eq!((window(), front()), (0, false));
        set_window(22);
        end();
        begin("ai", true);
        assert_eq!((window(), front()), (11, true));
        // Its other connection says to stop request 5.
        job("5");
        let stop = |client: &'static str, id: &'static str| {
            std::thread::spawn(move || {
                begin(client, true);
                cancel(id);
                end();
            })
            .join()
            .expect("no crash")
        };
        stop("voice", "5");
        stop("ai", "6");
        assert!(!cancelled());
        stop("ai", "5");
        assert!(cancelled());
        end();
        begin("ai", true);
        assert!(!cancelled(), "only that one request");
        end();
    }

    #[test]
    fn esc_twice_stops_what_runs_and_tells_the_ai() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let flag = || Arc::new(AtomicU8::new(0));
        let mut g = Guard::new();
        assert!(!g.stop(at(0)), "no AI is at work, so Esc means nothing special");

        let running = flag();
        let id = g.enter(&running, at(1)).expect("may start");
        assert!(g.stop(at(2)));
        assert_eq!(running.load(Ordering::SeqCst), STOPPED);
        g.leave(id, at(2));
        assert!(g.enter(&flag(), at(5)).is_err(), "nothing new for a moment");
        let id = g.enter(&flag(), at(13)).expect("works again by itself");
        g.leave(id, at(14));

        // Stopped while the AI was thinking: told once, even if it comes late.
        assert!(g.stop(at(30)));
        assert!(g.enter(&flag(), at(50)).is_err());
        assert!(g.enter(&flag(), at(51)).is_ok());

        let mut g = Guard::new();
        let id = g.enter(&flag(), at(0)).expect("may start");
        g.leave(id, at(1));
        assert!(!g.stop(at(120)), "the AI finished long ago");
    }
}
