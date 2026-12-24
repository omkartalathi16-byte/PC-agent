//! pc-voice: one shortcut key opens the chat app in the background and starts
//! listening. Sentences that start with its name are typed into its chat box.
//!
//! If the app has a voice of its own (voice_start in voice.json), the key turns
//! that on and off instead, and nothing below applies.
//!
//! Speech is turned into text on this PC. Only sentences meant for the
//! assistant are written to voice.log; everything else is forgotten.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("pc-voice only runs on Windows");
}

#[cfg(windows)]
mod agent;
#[cfg(windows)]
mod brain;
#[cfg(windows)]
mod ears;
#[cfg(windows)]
mod mic;
#[cfg(windows)]
mod sign;
#[cfg(windows)]
mod stt;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
fn main() {
    app::main()
}

#[cfg(windows)]
mod app {
    use std::io::Write;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, TryRecvError};
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::{json, Value};

    use crate::agent::Agent;
    use crate::brain::{Act, Brain};
    use crate::ears::{read_wav, Mic, Splitter, RATE};
    use crate::mic::Usage;
    use crate::sign::{self, Look, Mode};
    use crate::stt::Stt;
    use crate::ui::{self, Event};

    const HELP: &str = "pc-voice [--dir FOLDER] [--test-mic] [--check-mic] [--mic-file FILE.wav]

  --dir FOLDER    folder with token.txt, voice.json and voice-model (default: where pc-voice.exe is)
  --test-mic      listen for 30 seconds and show what is understood; nothing is sent or kept
  --check-mic     test the microphone for 3 seconds and show how loud it is; nothing is kept
  --mic-file F    use a 16 kHz mono WAV file instead of the microphone, for testing";

    #[derive(Clone)]
    struct Settings {
        hotkey: String,
        app: String,
        app_args: String,
        window: String,
        text_box: String,
        mode: String,
        voice_start: String,
        voice_stop: Vec<String>,
        chat_ready: String,
        chat_new: String,
        chat_first: String,
        wake: Vec<String>,
        ask_first: Vec<String>,
        agent: String,
        look: Look,
        circle_when_off: bool,
        /// Close the app's window again when its voice is turned off.
        close_window: bool,
        /// Where the person has put it on the screen.
        place: Option<(i32, i32)>,
        /// The app's button that ends an answer.
        answer_stop: String,
    }

    fn defaults() -> Value {
        json!({
            "hotkey": "ctrl+alt+m",
            "app": "Muse",
            "app_args": "",
            "window": "Muse",
            "text_box": "text box",
            "mode": "",
            "voice_start": "",
            "voice_stop": [],
            "chat_ready": "",
            "chat_new": "",
            "chat_first": "",
            "wake": ["muse", "mews", "muze"],
            "ask_first": ["delete", "remove", "erase", "wipe", "format", "uninstall", "send", "pay", "buy", "order", "transfer", "shutdown", "restart", "reboot"],
            "agent": "127.0.0.1:8765",
            "look": "sun",
            "circle_when_off": false,
            "close_window": true,
            "place": [],
            "answer_stop": ""
        })
    }

    impl Settings {
        /// voice.json over the defaults. Written out the first time, to be edited.
        fn load(dir: &Path) -> Result<Settings, String> {
            let path = dir.join("voice.json");
            let mut all = defaults();
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    let mine: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("{} has a mistake: {e}", path.display()))?;
                    let mine = mine.as_object().ok_or(format!("{} must be a JSON object", path.display()))?;
                    for (key, value) in mine {
                        match all.get_mut(key) {
                            Some(slot) if slot.is_array() == value.is_array() && slot.is_string() == value.is_string() && slot.is_boolean() == value.is_boolean() => {
                                *slot = value.clone()
                            }
                            Some(_) => return Err(format!("{}: \"{key}\" has the wrong kind of value", path.display())),
                            None => return Err(format!("{}: there is no setting called \"{key}\"", path.display())),
                        }
                    }
                }
                Err(_) => {
                    let text = serde_json::to_string_pretty(&all).unwrap_or_default();
                    std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
                }
            }
            let text = |k: &str| all[k].as_str().unwrap_or_default().to_string();
            // Only a matter of taste, so an unknown one is no reason not to start.
            let look = Look::named(&text("look")).unwrap_or(Look::Sun);
            let list = |k: &str| all[k].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
            Ok(Settings {
                hotkey: text("hotkey"),
                app: text("app"),
                app_args: text("app_args"),
                window: text("window"),
                text_box: text("text_box"),
                mode: text("mode"),
                voice_start: text("voice_start"),
                voice_stop: list("voice_stop"),
                chat_ready: text("chat_ready"),
                chat_new: text("chat_new"),
                chat_first: text("chat_first"),
                wake: list("wake"),
                ask_first: list("ask_first"),
                agent: text("agent"),
                look,
                circle_when_off: all["circle_when_off"].as_bool().unwrap_or(false),
                close_window: all["close_window"].as_bool().unwrap_or(true),
                place: (|| Some((all["place"][0].as_i64()? as i32, all["place"][1].as_i64()? as i32)))(),
                answer_stop: text("answer_stop"),
            })
        }

        /// Changes one setting in voice.json and leaves the others as they are.
        fn keep(dir: &Path, setting: &str, value: Value) -> Result<(), String> {
            let path = dir.join("voice.json");
            let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            let mut all: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
            all.as_object_mut().ok_or("not a JSON object")?.insert(setting.to_string(), value);
            std::fs::write(&path, serde_json::to_string_pretty(&all).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
        }
    }

    struct Log(PathBuf);

    impl Log {
        /// Everything it hears and does, but only while a file called DEBUG is
        /// in the folder.
        fn detail(&self, text: impl FnOnce() -> String) {
            if self.0.with_file_name("DEBUG").exists() {
                self.line(&format!("  debug: {}", text()));
            }
        }

        fn line(&self, text: &str) {
            // Keep one old file, so the log can never fill the disk.
            if std::fs::metadata(&self.0).map(|m| m.len() > 1_000_000).unwrap_or(false) {
                let _ = std::fs::rename(&self.0, self.0.with_extension("old.log"));
            }
            let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.0) {
                let _ = writeln!(f, "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {text}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
            }
        }
    }

    enum Sound {
        Mic(Mic),
        /// Plays at normal speed, then stays silent.
        File { samples: Vec<f32>, start: Instant, given: usize },
    }

    impl Sound {
        fn open(file: Option<&Path>) -> Result<Sound, String> {
            match file {
                Some(f) => Ok(Sound::File { samples: read_wav(f)?, start: Instant::now(), given: 0 }),
                None => Mic::open().map(Sound::Mic),
            }
        }

        fn read(&mut self) -> Vec<f32> {
            match self {
                Sound::Mic(m) => m.read(),
                Sound::File { samples, start, given } => {
                    let until = (start.elapsed().as_secs_f32() * RATE as f32) as usize;
                    // Not pure zeros: that is how a muted microphone looks.
                    let part = (*given..until).map(|i| samples.get(i).copied().unwrap_or(0.0001)).collect();
                    *given = until;
                    part
                }
            }
        }
    }

    /// What can be seen of the app's own voice.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Voice {
        On,
        Connecting,
        Off,
        /// Its microphone is on, but none of its buttons can be seen: the app is
        /// asking something, or shows another page.
        Hidden,
        Unknown,
    }

    struct Listener {
        settings: Settings,
        agent: Agent,
        dir: PathBuf,
        mic_file: Option<PathBuf>,
        log: Log,
    }

    impl Listener {
        /// Waits for the shortcut key, listens until it is pressed again.
        fn run(&self, events: Receiver<Event>) {
            loop {
                match events.recv() {
                    Ok(Event::Toggle) => {}
                    Ok(Event::Stop) => continue, // it has ended by itself in the meantime
                    Ok(Event::Quit) | Err(_) => break,
                }
                let result = catch_unwind(AssertUnwindSafe(|| if self.settings.voice_start.is_empty() { self.listen(&events) } else { self.talk(&events) }));
                ui::listening(false);
                match result.unwrap_or_else(|_| Err("something went wrong while listening; press the shortcut to start again".into())) {
                    Ok(Event::Quit) => break,
                    Ok(Event::Stop) => {
                        self.log.line("microphone off: Esc twice");
                        sign::say("Stopped, microphone off");
                    }
                    Ok(Event::Toggle) => {
                        self.log.line("microphone off");
                        sign::say("Microphone off");
                    }
                    Err(e) => {
                        let state = if e.contains("STILL") { "Careful" } else { "Microphone off" };
                        self.log.line(&format!("{state}: {e}"));
                        sign::say(&format!("{state}: {e}"));
                    }
                }
            }
            ui::quit();
        }

        /// For apps that can listen by themselves: turns their own voice on, and
        /// off again at the next press of the shortcut. Our microphone stays off.
        fn talk(&self, events: &Receiver<Event>) -> Result<Event, String> {
            let s = &self.settings;
            let name = s.app.as_str();
            if s.voice_stop.is_empty() {
                return Err("the setting \"voice_stop\" in voice.json is empty".into());
            }
            let begun = Instant::now();
            sign::mode(Mode::Busy);
            sign::say(&format!("Opening {name}"));
            let first = ui::front();
            let window = self.agent.open(&s.app, &s.app_args, &s.window).map_err(|e| format!("could not open {name}. {e}"))?;
            let mic = Usage::of(&window);
            // Working in a covered window is slow and flickers. Show it once, and
            // go back once when it listens.
            let mut before = self.show(&window);
            let back = |before: &str| {
                if before != window && ui::front() == window {
                    let _ = self.agent.focus(before);
                }
            };

            let (voice, _) = self.voice(&window, &mic)?;
            let on = matches!(voice, Voice::On | Voice::Hidden) || (voice == Voice::Connecting && in_use(&mic) != Some(false));
            // Turned on by hand; then this press means off.
            let mut press = on.then_some(Event::Toggle);
            let mut trouble = false;
            if press.is_none() {
                match self.begin(&window, &mic, events, &mut trouble) {
                    Ok(event) => press = event,
                    Err(e) => {
                        back(&before);
                        return Err(e);
                    }
                }
            }
            let listening = format!("{name} is listening");
            if press.is_none() {
                ui::listening(true);
                self.log.line(&format!("{name}'s voice on after {:.1} s", begun.elapsed().as_secs_f32()));
                if trouble {
                    self.log.line(&format!("{name} asks something in its window"));
                    sign::hold(&format!("{name} is listening, but asks something in its window"));
                } else {
                    sign::say(&listening);
                    back(&before);
                }
            }

            let (mut missing, mut muted, mut looked) = (0, false, Instant::now());
            loop {
                if let Some(event) = press.take().or_else(|| pressed(events, 1000)) {
                    if ui::front() != window {
                        before = self.show(&window);
                    }
                    match self.hang_up(&window, &mic) {
                        Ok(()) => {
                            if event == Event::Stop {
                                self.hush(&window);
                            }
                            back(&before);
                            // Everything goes away with the voice, except a window
                            // the person was already working in.
                            if s.close_window && first != window && event != Event::Quit {
                                let closed = self.agent.close(&window);
                                self.log.detail(|| format!("closing {name}: {closed:?}"));
                            }
                            return Ok(event);
                        }
                        // Never say it is off while it may be on.
                        Err(why) => {
                            self.log.line(&format!("Careful: {why}"));
                            ui::listening(true);
                            sign::hold(&why);
                            if event == Event::Quit {
                                thread::sleep(Duration::from_secs(5));
                                return Ok(event);
                            }
                            (trouble, missing, looked) = (true, 0, Instant::now());
                            continue;
                        }
                    }
                }
                // It can also end in the app. Windows knows whether the app uses
                // the microphone, so its window is only looked at when needed.
                let used = in_use(&mic);
                let pause = match used {
                    Some(true) if !trouble => {
                        (missing, muted) = (0, false);
                        continue;
                    }
                    Some(true) => 3,
                    _ if missing > 0 => 1,
                    Some(false) if !muted => 0,
                    _ => 10,
                };
                if looked.elapsed() < Duration::from_secs(pause) {
                    continue;
                }
                looked = Instant::now();
                match self.voice(&window, &mic) {
                    Ok((Voice::On, _)) => {
                        // Still there without a microphone: muted in the app.
                        (missing, muted) = (0, used == Some(false));
                        if std::mem::take(&mut trouble) {
                            sign::say(&listening);
                        }
                    }
                    _ if used == Some(true) => {}
                    _ => missing += 1,
                }
                if missing == 2 {
                    // As after the shortcut, unless the person is in the window:
                    // then they ended it there and want to go on in it.
                    if s.close_window && used.is_some() && first != window && ui::front() != window {
                        let closed = self.agent.close(&window);
                        self.log.detail(|| format!("closing {name}: {closed:?}"));
                    }
                    return Err(match used {
                        Some(_) => format!("{name} ended the voice."),
                        None => format!("{name}'s voice button is gone. If it is STILL listening, stop it in its window."),
                    });
                }
            }
        }

        /// Puts the window in front; the answer is the one that was there.
        fn show(&self, window: &str) -> String {
            let before = ui::front();
            if before != window {
                let shown = self.agent.focus(window);
                self.log.detail(|| format!("showing {}: {shown:?}", self.settings.app));
            }
            before
        }

        /// The state of the voice, and the button that changes it.
        fn voice(&self, window: &str, mic: &Option<Usage>) -> Result<(Voice, Option<String>), String> {
            let s = &self.settings;
            let mut controls: Vec<&str> = s.voice_stop.iter().map(String::as_str).collect();
            controls.push(&s.voice_start);
            let found = self.agent.find(window, &controls)?;
            let at = found.iter().position(Option::is_some);
            let state = match at {
                Some(0) => Voice::On,
                Some(i) if i < s.voice_stop.len() => Voice::Connecting,
                Some(_) => Voice::Off,
                None if in_use(mic) == Some(true) => Voice::Hidden,
                None => Voice::Unknown,
            };
            Ok((state, at.and_then(|i| found.into_iter().nth(i).flatten())))
        }

        /// From an open window to a listening one. Returns early if the shortcut
        /// is pressed. `trouble`: it listens, but its window needs the user.
        fn begin(&self, window: &str, mic: &Option<Usage>, events: &Receiver<Event>, trouble: &mut bool) -> Result<Option<Event>, String> {
            let s = &self.settings;
            if !s.mode.is_empty() {
                self.agent.pick(window, &s.mode).map_err(|e| format!("cannot switch {} to \"{}\": {e}", s.app, s.mode))?;
            }
            match self.link(window, events)? {
                None => self.connect(window, mic, events, trouble),
                event => Ok(event),
            }
        }

        /// A chat can only use this PC when it is linked to it, and that happens
        /// when its first message is typed. Old chats lose the link.
        fn link(&self, window: &str, events: &Receiver<Event>) -> Result<Option<Event>, String> {
            let s = &self.settings;
            if s.chat_ready.is_empty() || s.chat_new.is_empty() {
                return Ok(None);
            }
            let begun = Instant::now();
            let mut idle: Option<Instant> = None;
            loop {
                let found = self.agent.find(window, &[&s.chat_ready, &s.voice_start])?;
                if found[0].is_some() {
                    return Ok(None);
                }
                // The page is there; give the link a moment to show.
                if found[1].is_some() && idle.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(1200) {
                    break;
                }
                if begun.elapsed() > Duration::from_secs(15) {
                    return Ok(None); // busy with something; leave it alone
                }
                if let Some(event) = pressed(events, 150) {
                    return Ok(Some(event));
                }
            }
            sign::say("Connecting a new chat to this PC");
            let sent = self.new_chat(window);
            self.log.line(&match &sent {
                Ok(_) => "the open chat was not linked to this PC, so a new one was started".to_string(),
                Err(e) => format!("the open chat is not linked to this PC, and starting a new one failed: {e}"),
            });
            // Nothing is lost if the box held a message that was not sent yet.
            if let Some((_, note)) = sent.as_ref().ok().and_then(|r| r.split_once("NOTE ")) {
                self.log.line(note.lines().next().unwrap_or_default());
            }
            let asked = Instant::now();
            while sent.is_ok() && asked.elapsed() < Duration::from_secs(20) {
                if self.agent.find(window, &[&s.chat_ready])?[0].is_some() {
                    self.log.detail(|| format!("linked after {:.1} s", begun.elapsed().as_secs_f32()));
                    break;
                }
                if let Some(event) = pressed(events, 200) {
                    return Ok(Some(event));
                }
            }
            Ok(None)
        }

        fn new_chat(&self, window: &str) -> Result<String, String> {
            let s = &self.settings;
            let button = self.agent.find(window, &[&s.chat_new])?.remove(0).ok_or(format!("there is no \"{}\"", s.chat_new))?;
            self.agent.click(window, &button)?;
            thread::sleep(Duration::from_millis(1000)); // the old chat's box is still there for a moment
            if s.chat_first.is_empty() {
                return Ok(String::new());
            }
            self.agent.say(window, &s.text_box, &s.chat_first)
        }

        /// Presses the voice button and waits until the app listens.
        fn connect(&self, window: &str, mic: &Option<Usage>, events: &Receiver<Event>, trouble: &mut bool) -> Result<Option<Event>, String> {
            let (s, name) = (&self.settings, self.settings.app.as_str());
            let begun = Instant::now();
            let mut asked: Option<Instant> = None;
            loop {
                let (voice, button) = self.voice(window, mic)?;
                let waited = asked.map(|t| t.elapsed().as_secs());
                match (voice, waited, button) {
                    (Voice::On, ..) => return Ok(None),
                    (Voice::Off, None, Some(button)) => {
                        self.agent.click(window, &button)?;
                        ui::listening(true);
                        sign::say(&format!("Connecting to {name}'s voice"));
                        asked = Some(Instant::now());
                    }
                    (_, None, _) => {
                        if begun.elapsed() > Duration::from_secs(40) {
                            return Err(format!("{name} shows no \"{}\" to press", s.voice_start));
                        } else if begun.elapsed() > Duration::from_secs(5) {
                            sign::say(&format!("{name} is still busy. Its voice starts when it is done"));
                        }
                    }
                    (Voice::Hidden, Some(4..), _) => {
                        *trouble = true;
                        return Ok(None);
                    }
                    (_, Some(45..), _) => {
                        self.hang_up(window, mic)?;
                        return Err(format!("{name}'s voice did not connect. Is the internet working?"));
                    }
                    // The press got lost.
                    (Voice::Off, Some(8..), _) if in_use(mic) != Some(true) && begun.elapsed() < Duration::from_secs(30) => asked = None,
                    (Voice::Unknown, Some(6..), _) => sign::say(&format!("{name} is not listening yet. If its window asks something, answer that")),
                    _ => {}
                }
                if let Some(event) = pressed(events, 150) {
                    return Ok(Some(event));
                }
            }
        }

        /// Only says it is off after the button is really gone and Windows says
        /// that the app let go of the microphone.
        fn hang_up(&self, window: &str, mic: &Option<Usage>) -> Result<(), String> {
            let end = Instant::now() + Duration::from_secs(6);
            let mut clicked = None;
            loop {
                match self.voice(window, mic)? {
                    (Voice::On | Voice::Connecting, Some(button)) => {
                        if clicked.as_ref() != Some(&button) {
                            self.agent.click(window, &button)?;
                            clicked = Some(button);
                        }
                    }
                    (Voice::Hidden, _) => {}
                    _ if in_use(mic) == Some(true) => {}
                    _ => return Ok(()),
                }
                if Instant::now() > end {
                    return Err(format!("{} may STILL BE LISTENING. Stop it in its window.", self.settings.app));
                }
                thread::sleep(Duration::from_millis(100));
            }
        }

        /// Ends the answer the app is still working on, if there is one.
        fn hush(&self, window: &str) {
            let button = &self.settings.answer_stop;
            if button.is_empty() {
                return;
            }
            let done = self.agent.find(window, &[button]).and_then(|found| match found.into_iter().next().flatten() {
                Some(at) => self.agent.click(window, &at).map(|_| "ended"),
                None => Ok("there was none"),
            });
            self.log.detail(|| format!("ending the answer: {done:?}"));
        }

        fn listen(&self, events: &Receiver<Event>) -> Result<Event, String> {
            sign::mode(Mode::Busy);
            sign::say("Starting");
            let mut ears = Sound::open(self.mic_file.as_deref())?;
            ui::listening(true);
            // The app may take seconds to start. Listen meanwhile; the first
            // command waits for it.
            let (agent, s) = (self.agent.clone(), self.settings.clone());
            let mut opening = Some(thread::spawn(move || {
                let window = agent.open(&s.app, &s.app_args, &s.window)?;
                if !s.mode.is_empty() {
                    agent.pick(&window, &s.mode).map_err(|e| format!("cannot switch it to \"{}\": {e}", s.mode))?;
                }
                Ok(window)
            }));
            let mut stt = Stt::load(&self.dir.join("voice-model")).map_err(|e| format!("cannot load the speech model: {e}"))?;
            let mut brain = Brain::new(self.settings.wake.clone(), self.settings.ask_first.clone());
            let mut splitter = Splitter::new();
            self.log.line("microphone on");

            let name = self.settings.app.as_str();
            let normal = match self.settings.wake.first() {
                Some(w) => format!("Listening. Say \"{}{}, …\"", w[..1].to_uppercase(), &w[1..]),
                None => "Listening. Everything you say is sent.".to_string(),
            };
            sign::say(&normal);
            // When the answer on the sign has been there long enough.
            let mut note: Option<Instant> = None;
            let mut silent = false;
            let mut last_sound = Instant::now();
            let mut last_signal = Instant::now();
            loop {
                match events.try_recv() {
                    Ok(event) => return Ok(event),
                    Err(TryRecvError::Disconnected) => return Ok(Event::Quit),
                    Err(TryRecvError::Empty) => {}
                }
                if opening.as_ref().is_some_and(|o| o.is_finished()) {
                    self.opened(opening.take())?;
                }
                let sound = ears.read();
                if sound.is_empty() {
                    if last_sound.elapsed() > Duration::from_secs(5) {
                        return Err("the microphone stopped working or was unplugged".into());
                    }
                    thread::sleep(Duration::from_millis(30));
                    continue;
                }
                last_sound = Instant::now();
                if sound.iter().any(|s| *s != 0.0) {
                    last_signal = last_sound;
                }
                for utterance in splitter.feed(&sound) {
                    let started = Instant::now();
                    let text = stt.transcribe(&utterance).map_err(|e| format!("speech recognition failed: {e}"))?;
                    let act = brain.hear(&text, Instant::now());
                    self.log.detail(|| {
                        let level = (utterance.iter().map(|s| s * s).sum::<f32>() / utterance.len().max(1) as f32).sqrt();
                        format!("heard {:.1} s, level {level:.4}, recognized in {} ms: \"{text}\" -> {act:?}", utterance.len() as f32 / RATE as f32, started.elapsed().as_millis())
                    });
                    let (say, secs) = match act {
                        Act::Ignore if text.is_empty() => continue,
                        Act::Ignore => ("Heard you, but that was not for me.".to_string(), 2),
                        Act::Ready => {
                            beep();
                            ("Yes? Say your command.".to_string(), 8)
                        }
                        Act::Stop => return Ok(Event::Toggle),
                        Act::Cancelled => {
                            self.log.line("cancelled");
                            ("Cancelled.".to_string(), 3)
                        }
                        Act::Confirm(command) => {
                            self.log.line(&format!("asking first: {command}"));
                            beep();
                            (format!("Say \"yes\" to send, \"no\" to cancel: {command}"), 15)
                        }
                        Act::Send(command) => {
                            sign::hold(&format!("Sending to {name}: {command}"));
                            self.opened(opening.take())?;
                            wait_for_quiet_keyboard();
                            let started = Instant::now();
                            let result = self.send(&command);
                            self.log.detail(|| format!("agent answered in {} ms: {result:?}", started.elapsed().as_millis()));
                            match result {
                                Ok(_) => {
                                    self.log.line(&format!("sent: {command}"));
                                    (format!("Sent: {command}"), 4)
                                }
                                Err(e) => {
                                    self.log.line(&format!("NOT sent: {command} ({e})"));
                                    beep();
                                    (format!("Not sent. {e}"), 10)
                                }
                            }
                        }
                    };
                    sign::hold(&say);
                    note = Some(Instant::now() + Duration::from_secs(secs));
                }
                // Reading and sending take time; that is not the microphone's fault.
                last_sound = Instant::now();
                if note.is_some_and(|until| last_sound >= until) {
                    note = None;
                    sign::close();
                }
                let nothing = last_signal.elapsed() > Duration::from_secs(5);
                if note.is_none() && nothing != silent {
                    silent = nothing;
                    if nothing {
                        sign::hold("I hear nothing at all. If you are talking, the microphone is muted or blocked in Settings > Privacy > Microphone.");
                    } else {
                        sign::close();
                    }
                }
                sign::talking(splitter.talking());
            }
        }

        /// Opens the app again if it was closed in the meantime.
        fn send(&self, command: &str) -> Result<String, String> {
            let s = &self.settings;
            let window = self.agent.open(&s.app, &s.app_args, &s.window)?;
            self.agent.say(&window, &s.text_box, command)
        }

        fn opened(&self, opening: Option<thread::JoinHandle<Result<String, String>>>) -> Result<(), String> {
            match opening.map(|o| o.join()) {
                Some(Ok(Err(e))) => Err(format!("could not open the chat app. {e}. The setting \"app\" in voice.json says what to open")),
                Some(Err(_)) => Err("could not open the chat app".into()),
                _ => Ok(()),
            }
        }
    }

    fn in_use(mic: &Option<Usage>) -> Option<bool> {
        mic.as_ref().and_then(Usage::now)
    }

    /// The next press of the shortcut, if one comes within this time.
    fn pressed(events: &Receiver<Event>, ms: u64) -> Option<Event> {
        match events.recv_timeout(Duration::from_millis(ms)) {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Event::Quit),
        }
    }

    fn beep() {
        use windows::Win32::UI::WindowsAndMessaging::MB_OK;
        let _ = unsafe { windows::Win32::System::Diagnostics::Debug::MessageBeep(MB_OK) };
    }

    /// Chat boxes need real typing, which borrows the keyboard for a moment. Do
    /// not do that in the middle of a word the user is typing somewhere else.
    fn wait_for_quiet_keyboard() {
        let end = Instant::now() + Duration::from_secs(4);
        while ui::idle_ms() < 700 && Instant::now() < end {
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Only the loudness is looked at. No words are recognized and nothing is saved.
    fn check_mic() -> Result<String, String> {
        let mut mic = Mic::open()?;
        let end = Instant::now() + Duration::from_secs(3);
        let (mut count, mut sum, mut top) = (0usize, 0f32, 0f32);
        while Instant::now() < end {
            for s in mic.read() {
                count += 1;
                sum += s * s;
                top = top.max(s.abs());
            }
            thread::sleep(Duration::from_millis(50));
        }
        let level = (sum / count.max(1) as f32).sqrt();
        let words = match (count, top) {
            (0, _) => "the microphone opened but sent nothing",
            (_, 0.0) => "the microphone sends pure silence; it is muted or blocked in Settings > Privacy > Microphone",
            (_, t) if t > 0.03 => "the microphone works and heard something",
            _ => "the microphone works, but almost nothing was heard. Run this again while you talk; if it still says this, it is turned down",
        };
        Ok(format!("{words} ({:.1} s of sound, average level {level:.4}, loudest {top:.3})", count as f32 / RATE as f32))
    }

    /// The whole hearing chain on the screen, without the chat app.
    fn test_mic(dir: &Path, file: Option<&Path>) -> Result<(), String> {
        let (wake, ask_first) = if dir.join("voice.json").exists() {
            let s = Settings::load(dir)?;
            (s.wake, s.ask_first)
        } else {
            let words = |k: &str| defaults()[k].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect::<Vec<_>>();
            (words("wake"), words("ask_first"))
        };
        println!("Starting...");
        let mut stt = Stt::load(&dir.join("voice-model")).map_err(|e| format!("cannot load the speech model: {e}"))?;
        let name = wake.first().cloned().unwrap_or_default();
        let mut brain = Brain::new(wake, ask_first);
        let (mut splitter, mut ears) = (Splitter::new(), Sound::open(file)?);
        println!("Speak now, for 30 seconds. Try: \"{name}, open the calculator\". Nothing is sent or kept.\n");
        let start = Instant::now();
        let (mut heard, mut top, mut told) = (0, 0f32, false);
        while start.elapsed() < Duration::from_secs(30) {
            let sound = ears.read();
            top = sound.iter().fold(top, |t, s| t.max(s.abs()));
            for part in splitter.feed(&sound) {
                let began = Instant::now();
                let text = stt.transcribe(&part).map_err(|e| format!("speech recognition failed: {e}"))?;
                if text.is_empty() {
                    continue;
                }
                heard += 1;
                let then = match brain.hear(&text, Instant::now()) {
                    Act::Ignore => format!("ignored: it does not start with \"{name}\""),
                    Act::Ready => "it waits for your command".into(),
                    Act::Stop => "it would turn the microphone off".into(),
                    Act::Cancelled => "cancelled".into(),
                    Act::Confirm(c) => format!("it asks first, say yes or no: {c}"),
                    Act::Send(c) => format!("it would send: {c}"),
                };
                println!("heard \"{text}\" ({:.1} s)\n   -> {then}", began.elapsed().as_secs_f32());
            }
            if !told && heard == 0 && start.elapsed() > Duration::from_secs(10) {
                told = true;
                println!("{}", match top {
                    0.0 => "Pure silence so far: the microphone is muted, or blocked in Settings > Privacy > Microphone.".to_string(),
                    t if t < 0.03 => format!("Almost nothing so far (loudest {t:.3}). Speak louder, or turn the microphone up in Settings > Sound."),
                    t => format!("There is sound (loudest {t:.3}), but no words yet."),
                });
            }
            thread::sleep(Duration::from_millis(30));
        }
        println!("\nDone: {heard} sentence(s) understood, loudest sound {top:.3}.");
        Ok(())
    }

    pub fn main() {
        use windows::core::w;
        use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        use windows::Win32::System::Threading::CreateMutexW;

        let mut dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default();
        let mut mic_file = None;
        let mut args = std::env::args().skip(1);
        while let Some(a) = args.next() {
            match (a.as_str(), args.next()) {
                ("--dir", Some(d)) => dir = d.into(),
                ("--mic-file", Some(f)) => mic_file = Some(PathBuf::from(f)),
                ("--test-mic", None) => {
                    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
                    let result = test_mic(&dir, mic_file.as_deref());
                    if let Err(e) = &result {
                        println!("{e}");
                    }
                    std::process::exit(result.is_err() as i32);
                }
                ("--check-mic", None) => {
                    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
                    let result = check_mic();
                    println!("{}", result.as_ref().unwrap_or_else(|e| e));
                    std::process::exit(result.is_err() as i32);
                }
                _ => {
                    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
                    println!("{HELP}");
                    std::process::exit(2);
                }
            }
        }
        let once = unsafe { CreateMutexW(None, false, w!("Local\\pc-voice")) };
        if once.is_err() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return; // already running
        }
        let log = Log(dir.join("voice.log"));
        if let Err(e) = start(&dir, mic_file) {
            log.line(&format!("stopped: {e}"));
            ui::alert(&e);
            std::process::exit(1);
        }
    }

    fn start(dir: &Path, mic_file: Option<PathBuf>) -> Result<(), String> {
        let settings = Settings::load(dir)?;
        let agent = Agent::new(&settings.agent, dir)?;
        let hotkey = settings.hotkey.clone();
        let listener = Listener { settings, agent, dir: dir.to_path_buf(), mic_file, log: Log(dir.join("voice.log")) };
        let (send, events) = channel();
        let (look, idle, place, folder) = (listener.settings.look, listener.settings.circle_when_off, listener.settings.place, dir.to_path_buf());
        let keep = move |setting: &str, value: Value| {
            if let Err(e) = Settings::keep(&folder, setting, value) {
                Log(folder.join("voice.log")).line(&format!("could not keep the setting \"{setting}\": {e}"));
            }
        };
        thread::spawn(move || listener.run(events));
        ui::run(&hotkey, look, idle, place, Box::new(keep), send)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn settings_file() {
            let dir = std::env::temp_dir().join(format!("pc-voice-test-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("voice.json");
            let load = |text: &str| {
                std::fs::write(&file, text).unwrap();
                Settings::load(&dir)
            };
            let _ = std::fs::remove_file(&file);
            assert_eq!(Settings::load(&dir).unwrap().hotkey, "ctrl+alt+m");
            assert!(file.exists(), "written out for editing");
            assert_eq!(Settings::load(&dir).unwrap().wake[0], "muse", "what we write can be read back");
            // Notepad and PowerShell may add a byte order mark.
            let s = load("\u{feff}{\"app\":\"Notes\",\"ask_first\":[]}").unwrap();
            assert_eq!((s.app.as_str(), s.ask_first.len(), s.window.as_str()), ("Notes", 0, "Muse"));
            assert!(load("{\"wake\":\"muse\"}").err().unwrap().contains("wrong kind"));
            assert!(load("{\"hotkeys\":\"f9\"}").err().unwrap().contains("no setting called"));
            assert!(load("{oops").err().unwrap().contains("mistake"));
            assert_eq!(load("{\"look\":\"square\"}").unwrap().look, Look::Sun);
            // A choice from the menu.
            load("{\"app\":\"Notes\"}").unwrap();
            Settings::keep(&dir, "look", "planet".into()).unwrap();
            Settings::keep(&dir, "circle_when_off", true.into()).unwrap();
            let s = Settings::load(&dir).unwrap();
            assert_eq!((s.app.as_str(), s.look, s.circle_when_off, s.place), ("Notes", Look::Planet, true, None));
            Settings::keep(&dir, "place", json!([-300, 70])).unwrap();
            assert_eq!(Settings::load(&dir).unwrap().place, Some((-300, 70)));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
