//! Running commands.
//!
//! PowerShell takes about half a second to start, so a few are started ahead of
//! time and wait for work. Each one runs a single command and is replaced, so
//! nothing leaks between commands. A named `session` keeps one alive instead,
//! for callers that want variables and the current folder to persist.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_OUTPUT: usize = 30_000;
const HARD_CAP: usize = 4 * 1024 * 1024;

pub struct ExecResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub duration_ms: u64,
}

pub struct Task<'a> {
    pub shell: &'a str,
    pub command: &'a str,
    pub cwd: Option<&'a str>,
    pub timeout_secs: u64,
    pub max_output: usize,
    pub session: Option<&'a str>,
}

// ---------------------------------------------------------------------------
// Output capture that never blocks on programs left running in the background.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Pipe {
    data: Mutex<(Vec<u8>, bool)>, // bytes, closed
    changed: Condvar,
}

impl Pipe {
    fn read_from(mut source: impl Read + Send + 'static) -> Arc<Pipe> {
        let pipe = Arc::new(Pipe::default());
        let sink = pipe.clone();
        // Keeps draining after we stop caring, so a background program that
        // still prints is not killed by a broken pipe.
        thread::spawn(move || {
            let mut chunk = [0u8; 16 * 1024];
            loop {
                let got = source.read(&mut chunk).unwrap_or(0);
                let mut d = sink.data.lock().unwrap_or_else(|e| e.into_inner());
                if got == 0 {
                    d.1 = true;
                } else if d.0.len() < HARD_CAP {
                    d.0.extend_from_slice(&chunk[..got]);
                }
                sink.changed.notify_all();
                if got == 0 {
                    return;
                }
            }
        });
        pipe
    }

    /// Wait until `done(bytes, closed)` gives an answer or time runs out.
    fn wait<T>(&self, until: Instant, done: impl Fn(&[u8], bool) -> Option<T>) -> Option<T> {
        let mut d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(v) = done(&d.0, d.1) {
                return Some(v);
            }
            let left = until.checked_duration_since(Instant::now()).filter(|_| !crate::turn::cancelled())?;
            d = self.changed.wait_timeout(d, left.min(Duration::from_millis(200))).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.data.lock().unwrap_or_else(|e| e.into_inner()).0)
    }
}

/// Keep the start and the end of long output: errors are usually at the end.
fn shorten(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let floor = |mut i: usize| {
        while !text.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    let (head, tail) = (floor(max * 2 / 3), floor(text.len() - max / 3));
    format!(
        "{}\n...[{} characters cut from the middle; filter the command, or raise max_output]...\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

#[cfg(windows)]
fn decode(bytes: &[u8]) -> String {
    use windows::Win32::Globalization::{MultiByteToWideChar, CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};
    match std::str::from_utf8(bytes) {
        Ok(t) => t.to_string(),
        // Older console tools ignore UTF-8 mode and use the system code page.
        Err(_) => unsafe {
            let len = MultiByteToWideChar(CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, None);
            let mut wide = vec![0u16; len.max(0) as usize];
            MultiByteToWideChar(CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, Some(&mut wide));
            String::from_utf16_lossy(&wide)
        },
    }
}
#[cfg(not(windows))]
fn decode(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn tidy(bytes: &[u8], max: usize) -> String {
    let text = decode(bytes).replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    shorten(lines.join("\n").trim_matches('\n').to_string(), max)
}

// ---------------------------------------------------------------------------
// A running process and everything it starts.
// ---------------------------------------------------------------------------

#[cfg(windows)]
struct JobHandle(isize);
#[cfg(windows)]
impl JobHandle {
    fn wrap(child: &Child) -> JobHandle {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
        unsafe {
            let job = CreateJobObjectW(None, windows::core::PCWSTR::null()).unwrap_or_default();
            let _ = AssignProcessToJobObject(job, HANDLE(child.as_raw_handle()));
            JobHandle(job.0 as isize)
        }
    }
    fn kill_all(&self) {
        use windows::Win32::{Foundation::HANDLE, System::JobObjects::TerminateJobObject};
        let _ = unsafe { TerminateJobObject(HANDLE(self.0 as *mut _), 1) };
    }
}
#[cfg(windows)]
impl Drop for JobHandle {
    // Closing the handle does not kill anything: apps the command opened stay open.
    fn drop(&mut self) {
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(self.0 as *mut _)) };
    }
}

struct Proc {
    child: Child,
    stdin: Option<ChildStdin>,
    out: Arc<Pipe>,
    err: Arc<Pipe>,
    #[cfg(windows)]
    job: JobHandle,
}

impl Proc {
    fn start(mut cmd: Command, stdin: bool) -> Result<Proc, String> {
        cmd.stdin(if stdin { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            // Inherited from PowerShell 7 this breaks Windows PowerShell's own modules.
            cmd.env_remove("PSModulePath");
        }
        let program = cmd.get_program().to_string_lossy().into_owned();
        let mut child = cmd.spawn().map_err(|e| format!("cannot start {program}: {e}"))?;
        Ok(Proc {
            #[cfg(windows)]
            job: JobHandle::wrap(&child),
            stdin: child.stdin.take(),
            out: Pipe::read_from(child.stdout.take().expect("stdout piped")),
            err: Pipe::read_from(child.stderr.take().expect("stderr piped")),
            child,
        })
    }

    fn kill_tree(&mut self) {
        #[cfg(windows)]
        self.job.kill_all();
        let _ = self.child.kill();
    }

    /// Exit code, or None if it is still running at the deadline.
    fn wait_exit(&mut self, until: Instant) -> Option<Option<i32>> {
        let mut pause = 1;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status.code());
            }
            if Instant::now() >= until || crate::turn::cancelled() {
                return None;
            }
            thread::sleep(Duration::from_millis(pause));
            pause = (pause * 2).min(15);
        }
    }
}

// ---------------------------------------------------------------------------
// Warm PowerShell.
// ---------------------------------------------------------------------------

/// Runs inside each waiting PowerShell. One request per line:
/// marker, mode, base64 folder, base64 command. Output between the lines
/// "<marker>" and "<marker>! <exit code>" belongs to that request.
#[cfg(windows)]
const HOST: &str = r#"
$ProgressPreference='SilentlyContinue'
$__u=New-Object Text.UTF8Encoding $false
[Console]::OutputEncoding=$__u; $OutputEncoding=$__u
try{$__b=$Host.UI.RawUI.BufferSize;$__b.Width=220;$Host.UI.RawUI.BufferSize=$__b}catch{}
function global:__done($m,$c){
  [Console]::Out.Write([string][char]30+$m+'! '+$c+[char]10);[Console]::Out.Flush()
  [Console]::Error.Write([string][char]30+$m+'!'+[char]10);[Console]::Error.Flush()
}
$__s=[scriptblock]::Create($__u.GetString([Convert]::FromBase64String('JycK'))+';$global:__ok=$?')
. $__s|Out-Default; Get-Item C:\|Out-String|Out-Null; __done ('ready '.Split(' ')[0]) 0
while($null -ne ($__l=[Console]::In.ReadLine())){
  $__p=$__l.Split(' ')
  [Console]::Out.Write([string][char]30+$__p[0]+[char]10);[Console]::Error.Write([string][char]30+$__p[0]+[char]10)
  $__d=$__u.GetString([Convert]::FromBase64String($__p[2]))
  if($__d){Set-Location -LiteralPath $__d;[Environment]::CurrentDirectory=$__d}
  try{$__s=[scriptblock]::Create($__u.GetString([Convert]::FromBase64String($__p[3]))+[char]10+';$global:__ok=$?')}
  catch{$__e=$_.Exception;while($__e.InnerException){$__e=$__e.InnerException};[Console]::Error.WriteLine($__e.Message);__done $__p[0] 1;continue}
  $global:LASTEXITCODE=0;$global:__ok=$true
  if($__p[1] -eq 's'){try{. $__s|Out-Default}catch{$global:__ok=$false;[Console]::Error.WriteLine(($_|Out-String))}}
  else{. $__s|Out-Default}
  if($global:__ok){$__c=0}elseif($global:LASTEXITCODE){$__c=$global:LASTEXITCODE}else{$__c=1}
  __done $__p[0] $__c
}
"#;

#[cfg(windows)]
fn new_powershell() -> Result<Proc, String> {
    let mut c = Command::new("powershell");
    c.args(["-NoProfile", "-NoLogo", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", HOST]);
    Proc::start(c, true)
}

#[cfg(windows)]
static POOL: Mutex<Vec<Proc>> = Mutex::new(Vec::new());
#[cfg(windows)]
type Session = Arc<Mutex<Option<Proc>>>;
#[cfg(windows)]
static SESSIONS: Mutex<Option<HashMap<String, Session>>> = Mutex::new(None);

#[cfg(windows)]
fn pool_size() -> usize {
    std::env::var("AGENT_PS_POOL").ok().and_then(|v| v.parse().ok()).unwrap_or(2).clamp(1, 8)
}

/// Top the pool up in the background.
#[cfg(windows)]
pub fn warm_up(after_ms: u64) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(after_ms));
        if POOL.lock().unwrap_or_else(|e| e.into_inner()).len() >= pool_size() {
            return;
        }
        let Ok(p) = new_powershell() else { return };
        POOL.lock().unwrap_or_else(|e| e.into_inner()).push(p);
    });
}
#[cfg(not(windows))]
pub fn warm_up(_: u64) {}

#[cfg(windows)]
fn take_powershell() -> Result<Proc, String> {
    loop {
        let next = {
            let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
            if pool.is_empty() { None } else { Some(pool.remove(0)) } // oldest is warmest
        };
        match next {
            Some(mut p) => {
                if matches!(p.child.try_wait(), Ok(None)) {
                    return Ok(p);
                }
            }
            None => return new_powershell(),
        }
    }
}

#[cfg(windows)]
fn powershell(task: &Task, started: Instant, until: Instant) -> Result<ExecResult, String> {
    let Some(name) = task.session else {
        let mut p = take_powershell()?;
        warm_up(120);
        let result = powershell_on(&mut p, task, started, until, false);
        // Reap it without making the caller wait for PowerShell to shut down.
        thread::spawn(move || {
            p.stdin = None;
            if p.wait_exit(Instant::now() + Duration::from_secs(10)).is_none() {
                let _ = p.child.kill();
                let _ = p.child.wait();
            }
        });
        return result.map(|(r, _)| r);
    };
    let session = {
        let mut all = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        let all = all.get_or_insert_with(HashMap::new);
        if all.len() >= 8 && !all.contains_key(name) {
            all.clear(); // idle ones close themselves once dropped
        }
        all.entry(name.to_string()).or_default().clone()
    };
    let Ok(mut slot) = session.try_lock() else {
        return Err(format!("session \"{name}\" is still running its last command; wait, or use another session name"));
    };
    if slot.as_mut().map(|p| !matches!(p.child.try_wait(), Ok(None))).unwrap_or(true) {
        *slot = Some(take_powershell()?);
        warm_up(120);
    }
    let p = slot.as_mut().expect("session was just filled");
    let (mut result, alive) = powershell_on(p, task, started, until, true)?;
    if !alive {
        *slot = None;
        result.stderr += &format!("\n[session \"{name}\" ended; its variables and folder are reset]");
    }
    Ok(result)
}

#[cfg(windows)]
fn powershell_on(p: &mut Proc, task: &Task, started: Instant, until: Instant, keep: bool) -> Result<(ExecResult, bool), String> {
    static SERIAL: AtomicU64 = AtomicU64::new(1);
    let seed = started.elapsed().as_nanos() as u64 ^ (p.child.id() as u64) << 32;
    let marker = format!("{:x}-{seed:x}", SERIAL.fetch_add(1, Ordering::Relaxed));
    let line = format!(
        "{marker} {} {} {}\n",
        if keep { "s" } else { "o" },
        crate::base64(task.cwd.unwrap_or("").as_bytes()),
        crate::base64(task.command.as_bytes())
    );
    p.out.take();
    p.err.take();
    let stdin = p.stdin.as_mut().ok_or("PowerShell is not accepting commands")?;
    stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()).map_err(|e| format!("PowerShell stopped: {e}"))?;
    if !keep {
        p.stdin = None; // a program that waits for keyboard input gets "end of input", not a hang
    }

    let start = format!("\u{1e}{marker}\n").into_bytes();
    let tag = format!("\u{1e}{marker}!").into_bytes();
    let found = p.out.wait(until, |bytes, closed| match rfind(bytes, &tag) {
        Some(at) if bytes[at..].contains(&b'\n') => {
            let code = String::from_utf8_lossy(&bytes[at + tag.len()..]).split_whitespace().next().and_then(|c| c.parse::<i32>().ok());
            Some(Some((at, code)))
        }
        _ if closed => Some(None),
        _ => None,
    });
    let (exit_code, timed_out, cut, alive) = match found {
        Some(Some((at, code))) => (code, false, Some(at), true),
        // The command called `exit`, or a fatal error ended PowerShell.
        Some(None) => (p.wait_exit(Instant::now() + Duration::from_secs(2)).flatten(), false, None, false),
        None => {
            p.kill_tree();
            (None, true, None, false)
        }
    };
    let grace = Instant::now() + Duration::from_millis(if timed_out { 100 } else { 300 });
    let err_cut = p.err.wait(grace, |b, closed| rfind(b, &tag).map(Some).or(if closed { Some(None) } else { None })).flatten();
    let mut out = p.out.take();
    let mut err = p.err.take();
    for (bytes, end) in [(&mut out, cut), (&mut err, err_cut)] {
        bytes.truncate(end.unwrap_or(bytes.len()));
        if let Some(at) = rfind(bytes, &start) {
            bytes.drain(..at + start.len());
        }
    }
    Ok((
        ExecResult {
            exit_code,
            stdout: tidy(&out, task.max_output),
            stderr: tidy(&err, task.max_output),
            timed_out,
            duration_ms: started.elapsed().as_millis() as u64,
        },
        alive,
    ))
}

#[cfg(windows)]
fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

// ---------------------------------------------------------------------------
// Entry point.
// ---------------------------------------------------------------------------

pub fn run(task: &Task) -> Result<ExecResult, String> {
    let started = Instant::now();
    let until = started + Duration::from_secs(task.timeout_secs.max(1));
    if let Some(dir) = task.cwd {
        if !Path::new(dir).is_dir() {
            return Err(format!("cwd does not exist or is not a folder: {dir}"));
        }
    }
    let shell = task.shell.trim().to_ascii_lowercase();
    let mut cmd = match shell.as_str() {
        #[cfg(windows)]
        "" | "default" | "powershell" | "ps" => return powershell(task, started, until),
        #[cfg(windows)]
        "cmd" => {
            use std::os::windows::process::CommandExt;
            if task.command.trim().contains('\n') {
                return Err("cmd takes one line. Join commands with && or use shell powershell".into());
            }
            let mut c = Command::new("cmd");
            // Passed exactly as written: normal escaping breaks quoted paths in cmd.
            c.raw_arg(format!("/D /S /C \"chcp 65001>nul & {}\"", task.command.trim()));
            c
        }
        "pwsh" => {
            let mut c = Command::new("pwsh");
            c.args(["-NoProfile", "-NonInteractive", "-Command", task.command]);
            c
        }
        "bash" => {
            let mut c = Command::new("bash");
            c.args(["-lc", task.command]);
            c
        }
        "sh" => {
            let mut c = Command::new("sh");
            c.args(["-c", task.command]);
            c
        }
        #[cfg(not(windows))]
        "" | "default" => {
            let mut c = Command::new("bash");
            c.args(["-lc", task.command]);
            c
        }
        other => return Err(format!("unknown shell \"{other}\"; use powershell (default), cmd, pwsh, bash or sh")),
    };
    if task.session.is_some() {
        return Err("session only works with the default powershell shell".into());
    }
    if let Some(dir) = task.cwd {
        cmd.current_dir(dir);
    }
    let mut p = Proc::start(cmd, false)?;
    let exit = p.wait_exit(until);
    if exit.is_none() {
        p.kill_tree();
        let _ = p.child.wait();
    }
    // The program is done. Collect what it printed, but do not wait for
    // something it left running in the background.
    let grace = Instant::now() + Duration::from_millis(150);
    for pipe in [&p.out, &p.err] {
        pipe.wait(grace, |_, closed| closed.then_some(()));
    }
    Ok(ExecResult {
        exit_code: exit.flatten(),
        stdout: tidy(&p.out.take(), task.max_output),
        stderr: tidy(&p.err.take(), task.max_output),
        timed_out: exit.is_none(),
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// Short form for the agent's own use.
pub fn quick(shell: &str, command: &str) -> Result<ExecResult, String> {
    run(&Task { shell, command, cwd: None, timeout_secs: 30, max_output: 200_000, session: None })
}
