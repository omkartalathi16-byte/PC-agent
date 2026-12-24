//! Pasting. Much faster than typing for long text, and a line break does not
//! press Enter in a chat box. What the person had copied is put back after.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::thread::{sleep, spawn};
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::WindowsAndMessaging::*;

const TEXT: u32 = 13; // CF_UNICODETEXT
const MOST: usize = 64 << 20;

#[derive(Default)]
struct Signals {
    taken: AtomicBool,
    finish: AtomicBool,
}

thread_local! {
    static OFFER: RefCell<Option<(Vec<u8>, Arc<Signals>)>> = const { RefCell::new(None) };
}

/// Puts `text` on the clipboard, calls `press` (which sends ctrl+v), then
/// `landed`, which waits for the text and says whether it arrived.
/// None: the app never took the text, so it is safe to type it instead.
pub fn paste(text: &str, press: impl FnOnce() -> Result<(), String>, landed: impl FnOnce() -> bool) -> Result<Option<bool>, String> {
    let lines = text.replace("\r\n", "\n").replace('\n', "\r\n");
    let bytes: Vec<u8> = lines.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    let signals = Arc::new(Signals::default());
    let (ready, is_ready) = channel();
    let theirs = signals.clone();
    let holder = spawn(move || hold(bytes, theirs, ready));
    if !is_ready.recv_timeout(Duration::from_secs(5)).unwrap_or(false) {
        signals.finish.store(true, SeqCst);
        return Ok(None);
    }
    // A clipboard tool may read it at once; then this tells nothing about the app.
    let read_early = signals.taken.load(SeqCst);
    let result = press().map(|_| {
        let end = Instant::now() + Duration::from_millis(1500);
        while !signals.taken.load(SeqCst) && Instant::now() < end {
            sleep(Duration::from_millis(5));
        }
        let taken = signals.taken.load(SeqCst);
        (read_early || taken).then(landed)
    });
    signals.finish.store(true, SeqCst);
    let _ = holder.join();
    result
}

/// Owns the clipboard for a moment. The text is only handed over when someone
/// asks for it, which is how we know that the paste really happened.
fn hold(text: Vec<u8>, signals: Arc<Signals>, ready: Sender<bool>) {
    unsafe {
        let class = w!("PcAgentClipboard");
        let me = GetModuleHandleW(None).unwrap_or_default();
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(answer), hInstance: me.into(), lpszClassName: class, ..Default::default() });
        let Ok(window) = CreateWindowExW(WINDOW_EX_STYLE(0), class, None, WINDOW_STYLE(0), 0, 0, 0, 0, HWND_MESSAGE, None, me, None) else {
            let _ = ready.send(false);
            return;
        };
        OFFER.with(|o| *o.borrow_mut() = Some((text, signals.clone())));
        let mut before = None;
        if open(window) {
            before = save();
            if before.is_some() && EmptyClipboard().is_ok() {
                let _ = SetClipboardData(TEXT, HANDLE::default());
                keep_private();
            }
            let _ = CloseClipboard();
        }
        let _ = ready.send(before.is_some());
        if let Some(before) = before {
            while !signals.finish.load(SeqCst) {
                pump();
                sleep(Duration::from_millis(3));
            }
            // If the person copied something meanwhile, that stays.
            if GetClipboardOwner().ok() == Some(window) && open(window) {
                let _ = EmptyClipboard();
                for (format, bytes) in &before {
                    put(*format, bytes);
                }
                if !before.is_empty() {
                    keep_private();
                }
                let _ = CloseClipboard();
            }
        }
        OFFER.with(|o| *o.borrow_mut() = None);
        let _ = DestroyWindow(window);
        pump();
    }
}

unsafe extern "system" fn answer(window: HWND, message: u32, wide: WPARAM, long: LPARAM) -> LRESULT {
    if message == WM_RENDERFORMAT && wide.0 as u32 == TEXT {
        OFFER.with(|o| {
            if let Some((text, signals)) = &*o.borrow() {
                put(TEXT, text);
                signals.taken.store(true, SeqCst);
            }
        });
        return LRESULT(0);
    }
    DefWindowProcW(window, message, wide, long)
}

unsafe fn pump() {
    let mut m = MSG::default();
    while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
        DispatchMessageW(&m);
    }
}

/// Another program may be using the clipboard at this very moment.
unsafe fn open(window: HWND) -> bool {
    (0..25).any(|_| OpenClipboard(window).is_ok() || {
        sleep(Duration::from_millis(20));
        false
    })
}

/// Everything on the clipboard, or None if it could not be put back later.
unsafe fn save() -> Option<Vec<(u32, Vec<u8>)>> {
    let mut all = Vec::new();
    let (mut format, mut size, mut skipped) = (0, 0, false);
    loop {
        format = EnumClipboardFormats(format);
        if format == 0 {
            break;
        }
        // Pictures and private handles are not plain memory. A picture is also
        // offered as one that is (CF_DIB), so nothing is lost.
        if matches!(format, 2 | 3 | 9 | 14 | 0x80..=0x8E | 0x200..=0x3FF) {
            skipped = true;
            continue;
        }
        let Ok(data) = GetClipboardData(format) else { continue };
        let memory = HGLOBAL(data.0);
        let length = GlobalSize(memory);
        size += length;
        if size > MOST {
            return None;
        }
        let from = GlobalLock(memory) as *const u8;
        if !from.is_null() {
            all.push((format, std::slice::from_raw_parts(from, length).to_vec()));
            let _ = GlobalUnlock(memory);
        }
    }
    (!all.is_empty() || !skipped).then_some(all)
}

unsafe fn put(format: u32, bytes: &[u8]) {
    let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)) else { return };
    let to = GlobalLock(memory) as *mut u8;
    if to.is_null() {
        let _ = GlobalFree(memory);
        return;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len());
    let _ = GlobalUnlock(memory);
    if SetClipboardData(format, HANDLE(memory.0)).is_err() {
        let _ = GlobalFree(memory); // on success it belongs to Windows
    }
}

/// Keeps this out of the clipboard history (Win+V) and off other devices.
unsafe fn keep_private() {
    let names: [PCWSTR; 3] = [w!("ExcludeClipboardContentFromMonitorProcessing"), w!("CanIncludeInClipboardHistory"), w!("CanUploadToCloudClipboard")];
    for name in names {
        let format = RegisterClipboardFormatW(name);
        if format != 0 {
            put(format, &0u32.to_le_bytes());
        }
    }
}

#[cfg(test)]
pub fn copied_text() -> Option<String> {
    unsafe {
        if !open(HWND::default()) {
            return None;
        }
        let all = save();
        let _ = CloseClipboard();
        let bytes = all?.into_iter().find(|(f, _)| *f == TEXT)?.1;
        let wide: Vec<u16> = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).take_while(|c| *c != 0).collect();
        Some(String::from_utf16_lossy(&wide))
    }
}
