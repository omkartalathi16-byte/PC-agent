//! Pixels: screenshots of one window or the screen, and local text
//! recognition for apps that draw their own interface.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::core::{w, PCWSTR};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsWindowVisible, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::json::{n, obj, s, Json};
use crate::turn;
use crate::win::{self, hw, H};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// BGRA pixels, top row first, and where they sit on the screen.
struct Image {
    px: Vec<u8>,
    w: i32,
    h: i32,
    x: i32,
    y: i32,
}

/// Run `draw` against an off-screen bitmap and hand back its pixels.
fn render(w: i32, h: i32, draw: impl FnOnce(HDC, HDC) -> bool) -> Result<Vec<u8>, String> {
    if w <= 0 || h <= 0 || w > 20_000 || h > 20_000 {
        return Err("nothing to capture: the window has no size".into());
    }
    unsafe {
        let screen = GetDC(HWND::default());
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp);
        let ok = draw(mem, screen);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; w as usize * h as usize * 4];
        let rows = GetDIBits(mem, bmp, 0, h as u32, Some(px.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
        ReleaseDC(HWND::default(), screen);
        if ok && rows > 0 {
            Ok(px)
        } else {
            Err("Windows could not capture the picture (is the screen locked?)".into())
        }
    }
}

fn grab_screen(x: i32, y: i32, w: i32, h: i32) -> Result<Image, String> {
    let px = render(w, h, |to, screen| unsafe { BitBlt(to, 0, 0, w, h, screen, x, y, SRCCOPY).is_ok() })?;
    Ok(Image { px, w, h, x, y })
}

/// Black or one flat colour means the app did not draw into our bitmap.
fn blank(px: &[u8]) -> bool {
    let mut it = px.chunks_exact(4).step_by(53);
    let first = it.next().map(|p| [p[0], p[1], p[2]]);
    it.all(|p| Some([p[0], p[1], p[2]]) == first)
}

fn grab_window(h: H) -> Result<Image, String> {
    win::show_quietly(h); // a minimized window has no pixels at all
    if !win::answers(h) {
        // The app cannot draw itself now, but what is on the screen can be copied.
        if !win::uncovered(h) {
            return Err("the app is busy and other windows cover it, so it cannot be read now. Try again in a few seconds".into());
        }
        let (x, y, w, hh) = rect(h);
        return grab_screen(x, y, w, hh);
    }
    let (outer, frame) = (win::outer_rect(h), win::frame_rect(h));
    let (w, hh) = (outer.right - outer.left, outer.bottom - outer.top);
    let px = render(w, hh, |to, _| unsafe { PrintWindow(hw(h), to, PRINT_WINDOW_FLAGS(2)).as_bool() });
    match px {
        Ok(px) if !blank(&px) => {
            // Cut off the invisible resize border.
            let (dx, dy) = ((frame.left - outer.left).max(0), (frame.top - outer.top).max(0));
            let (cw, ch) = ((frame.right - frame.left).min(w - dx), (frame.bottom - frame.top).min(hh - dy));
            let mut out = Vec::with_capacity((cw * ch * 4).max(0) as usize);
            for row in 0..ch {
                let at = (((row + dy) * w + dx) * 4) as usize;
                out.extend_from_slice(&px[at..at + (cw * 4) as usize]);
            }
            Ok(Image { px: out, w: cw, h: ch, x: frame.left, y: frame.top })
        }
        _ => {
            // Some apps only appear on the real screen, so they must be in front.
            win::bring_to_front(h)?;
            std::thread::sleep(std::time::Duration::from_millis(200));
            let r = win::frame_rect(h);
            grab_screen(r.left, r.top, r.right - r.left, r.bottom - r.top)
        }
    }
}

/// Average blocks of pixels. Unlike skipping pixels, small text stays readable.
fn shrink(img: Image, max_w: i32) -> (Image, f64) {
    if img.w <= max_w || max_w < 16 {
        return (img, 1.0);
    }
    let scale = max_w as f64 / img.w as f64;
    let (w, h) = (max_w, ((img.h as f64 * scale) as i32).max(1));
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let (y0, y1) = ((y as f64 / scale) as i32, (((y + 1) as f64 / scale) as i32).min(img.h));
        for x in 0..w {
            let (x0, x1) = ((x as f64 / scale) as i32, (((x + 1) as f64 / scale) as i32).min(img.w));
            let (mut sum, mut count) = ([0u32; 3], 0u32);
            for yy in y0..y1.max(y0 + 1) {
                for xx in x0..x1.max(x0 + 1) {
                    let i = ((yy * img.w + xx) * 4) as usize;
                    for (c, total) in sum.iter_mut().enumerate() {
                        *total += img.px[i + c] as u32;
                    }
                    count += 1;
                }
            }
            px.extend(sum.map(|v| (v / count) as u8));
            px.push(255);
        }
    }
    (Image { px, w, h, x: img.x, y: img.y }, scale)
}

/// x, y, width, height on the screen.
type Rect = (i32, i32, i32, i32);
type Point = (i32, i32);

fn rect(h: H) -> Rect {
    let r = win::frame_rect(h);
    (r.left, r.top, r.right - r.left, r.bottom - r.top)
}

/// A recent picture: enough to find a place in it again on the screen, also
/// when the window has moved since.
struct Taken {
    id: u64,
    x: i32,
    y: i32,
    scale: f64,
    /// The window in the picture; for the whole screen all windows, topmost first.
    windows: Vec<(H, Rect)>,
    whole: bool,
}

static SHOTS: Mutex<Vec<Taken>> = Mutex::new(Vec::new());

impl Taken {
    /// Where a point of the picture was on the screen.
    fn point(&self, at: (i64, i64)) -> Point {
        (self.x + (at.0 as f64 / self.scale).round() as i32, self.y + (at.1 as f64 / self.scale).round() as i32)
    }

    /// The window that was at that place, and where it was.
    fn window(&self, p: Point) -> Option<(H, Rect)> {
        let inside = |r: &Rect| p.0 >= r.0 && p.0 < r.0 + r.2 && p.1 >= r.1 && p.1 < r.1 + r.3;
        self.windows.iter().find(|(_, r)| !self.whole || inside(r)).copied()
    }
}

/// How far a window has moved. None if its size changed: then its contents
/// have moved too and the picture is of no use.
fn moved(then: Rect, now: Rect) -> Option<Point> {
    let same = (then.2 - now.2).abs() <= 2 && (then.3 - now.3).abs() <= 2;
    same.then_some((now.0 - then.0, now.1 - then.1))
}

fn recall<R>(shot: u64, read: impl FnOnce(&Taken) -> R) -> Result<R, String> {
    lock(&SHOTS).iter().find(|s| s.id == shot).map(read).ok_or_else(|| "that screenshot is too old; take a new one".into())
}

/// The window a point of a picture belongs to, 0 for the desktop and the
/// taskbar. Bring it to the front before asking `to_screen`.
pub fn owner(shot: u64, at: (i64, i64)) -> Result<H, String> {
    let (p, whole, found) = recall(shot, |s| (s.point(at), s.whole, s.window(s.point(at))))?;
    // The taskbar lies on top of windows and is not in the list of them.
    let taskbar = whole && matches!(win::class(win::at_point(p.0, p.1)).as_str(), "Shell_TrayWnd" | "Shell_SecondaryTrayWnd");
    match found {
        Some((h, _)) if !taskbar && !win::exists(h) => Err("the window in that screenshot is closed; take a new one".into()),
        Some((h, _)) if !taskbar => Ok(h),
        _ => Ok(0),
    }
}

/// Where points of a picture are on the screen now. The window under the first
/// one decides.
pub fn to_screen(shot: u64, at: &[(i64, i64)]) -> Result<Vec<Point>, String> {
    let first = *at.first().ok_or("no point given")?;
    let h = owner(shot, first)?;
    let (points, then) = recall(shot, |s| (at.iter().map(|p| s.point(*p)).collect::<Vec<_>>(), s.window(s.point(first)).map(|w| w.1)))?;
    let (dx, dy) = match then {
        Some(then) if h != 0 => moved(then, rect(h)).ok_or("the window has another size than in that screenshot; take a new one")?,
        _ => {
            let now = win::at_point(points[0].0, points[0].1);
            if win::list(false).iter().any(|w| w.hwnd == now) {
                return Err(format!("another window is at that place now: {}. Take a new screenshot", win::info(now).label()));
            }
            (0, 0)
        }
    };
    Ok(points.into_iter().map(|(x, y)| (x + dx, y + dy)).collect())
}

pub struct Shot {
    pub jpeg: Vec<u8>,
    pub id: u64,
    pub w: i32,
    pub h: i32,
    x: i32,
    y: i32,
    scale: f64,
}

/// The pixels of a window or the screen, made smaller, and where they are.
fn snap(window: Option<H>, max_w: i32) -> Result<(Image, Taken), String> {
    let (img, windows) = match window {
        Some(h) => {
            let img = grab_window(h)?;
            (img, vec![(h, rect(h))])
        }
        None => unsafe {
            let windows = win::list(false).iter().filter(|w| w.state != "minimized").map(|w| (w.hwnd, w.rect)).collect();
            let img = grab_screen(
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )?;
            (img, windows)
        },
    };
    let (img, scale) = shrink(img, max_w);
    let taken = Taken { id: 0, x: img.x, y: img.y, scale, windows, whole: window.is_none() };
    Ok((img, taken))
}

/// Number the picture and encode it.
fn finish(img: &Image, mut taken: Taken) -> Result<Shot, String> {
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 75)
        .encode(&img.px, img.w as u16, img.h as u16, jpeg_encoder::ColorType::Bgra)
        .map_err(|e| format!("could not encode the picture: {e}"))?;
    let mut shots = lock(&SHOTS);
    let id = shots.last().map(|s| s.id).unwrap_or(0) + 1;
    let shot = Shot { jpeg, id, w: img.w, h: img.h, x: img.x, y: img.y, scale: taken.scale };
    taken.id = id;
    shots.push(taken);
    if shots.len() > 8 {
        shots.remove(0);
    }
    Ok(shot)
}

pub fn take(window: Option<H>, max_w: i32) -> Result<Shot, String> {
    let (img, taken) = snap(window, max_w)?;
    finish(&img, taken)
}

// ---------------------------------------------------------------------------
// Pictures are slow and expensive for an AI, so the same one is not sent twice.
// ---------------------------------------------------------------------------

/// The last picture a program got of a window (0: the whole screen).
struct Seen {
    client: String,
    window: H,
    id: u64,
    img: Image,
    at: Instant,
    /// The last answer was "still the same", without the picture.
    told: bool,
}

static SEEN: Mutex<Vec<Seen>> = Mutex::new(Vec::new());

pub enum Picture {
    /// Nothing changed since that picture, this long ago.
    Same(u64, Duration),
    /// With the part that changed since an earlier picture, if there is one.
    New(Shot, Option<(u64, Rect)>),
}

/// Where the sun of pc-voice is on the screen. It moves all the time,
/// which is no news.
fn voice_sign() -> Option<Rect> {
    let h = unsafe { FindWindowW(w!("PcVoiceSign"), PCWSTR::null()) }.ok()?;
    unsafe { IsWindowVisible(h) }.as_bool().then(|| {
        let r = win::outer_rect(h.0 as H);
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    })
}

/// The box around everything that is different between two pictures of the same
/// size, not counting one part. Small differences in colour do not count.
fn difference(a: &[u8], b: &[u8], w: i32, except: Option<Rect>) -> Option<Rect> {
    let skipped = |x: i32, y: i32| except.is_some_and(|e| x >= e.0 && x < e.0 + e.2 && y >= e.1 && y < e.1 + e.3);
    let differs = |p: &[u8], q: &[u8]| (0..3).any(|c| p[c].abs_diff(q[c]) > 24);
    let (mut l, mut t, mut r, mut bottom) = (i32::MAX, i32::MAX, -1, -1);
    let row = (w.max(1) * 4) as usize;
    for (y, (p, q)) in a.chunks_exact(row).zip(b.chunks_exact(row)).enumerate() {
        if p == q {
            continue;
        }
        for (x, (p, q)) in p.chunks_exact(4).zip(q.chunks_exact(4)).enumerate() {
            if differs(p, q) && !skipped(x as i32, y as i32) {
                (l, t, r, bottom) = (l.min(x as i32), t.min(y as i32), r.max(x as i32), bottom.max(y as i32));
            }
        }
    }
    (r >= 0).then_some((l, t, r - l + 1, bottom - t + 1))
}

/// A thin upright line is the blinking text cursor.
fn is_caret(changed: Rect, scale: f64) -> bool {
    let tall = changed.3 as f64 / scale;
    changed.2 <= 3 && (8.0..=48.0).contains(&tall)
}

/// A picture for a program that keeps the ones it got. If nothing changed it is
/// not sent again, but asking twice in a row always gives a picture: the AI may
/// have lost the first one.
pub fn look(window: Option<H>, max_w: i32) -> Result<Picture, String> {
    let (img, taken) = snap(window, max_w)?;
    let (client, h) = (turn::client(), window.unwrap_or(0));
    let small = |v: i32| (v as f64 * taken.scale) as i32;
    let except = voice_sign().filter(|_| taken.whole).map(|r| (small(r.0 - taken.x) - 1, small(r.1 - taken.y) - 1, small(r.2) + 3, small(r.3) + 3));
    let mut before = None;
    {
        let mut seen = lock(&SEEN);
        seen.retain(|s| s.at.elapsed() < Duration::from_secs(120));
        if let Some(s) = seen.iter_mut().find(|s| s.client == client && s.window == h) {
            if (s.img.w, s.img.h) == (img.w, img.h) && recall(s.id, |_| ()).is_ok() {
                let changed = difference(&s.img.px, &img.px, img.w, except).filter(|c| !is_caret(*c, taken.scale));
                match changed {
                    None if !s.told => {
                        s.told = true;
                        return Ok(Picture::Same(s.id, s.at.elapsed()));
                    }
                    None => {}
                    // Most of the picture: that is no help in finding it.
                    Some(c) => before = Some((s.id, c)).filter(|_| c.2 as i64 * c.3 as i64 * 2 < img.w as i64 * img.h as i64),
                }
            }
        }
        seen.retain(|s| s.client != client || s.window != h);
        if seen.len() > 3 {
            seen.remove(0); // a picture takes about 4 MB
        }
    }
    let shot = finish(&img, taken)?;
    lock(&SEEN).push(Seen { client, window: h, id: shot.id, img, at: Instant::now(), told: false });
    Ok(Picture::New(shot, before))
}

impl Shot {
    pub fn json(&self) -> Json {
        let b64 = crate::base64(&self.jpeg);
        obj(vec![
            ("mode", s("screenshot")),
            ("format", s("jpeg-base64")),
            ("shot", n(self.id)),
            ("width", n(self.w as u64)),
            ("height", n(self.h as u64)),
            ("origin_x", Json::Num(self.x as f64)),
            ("origin_y", Json::Num(self.y as f64)),
            ("scale", Json::Num(self.scale)),
            ("bytes", n(self.jpeg.len() as u64)),
            ("est_tokens", n(b64.len() as u64 / 4)),
            ("click_help", s(format!("To click something in this picture: {{\"do\":\"click\",\"shot\":{},\"x\":..,\"y\":..}} with picture coordinates.", self.id))),
            ("image", s(b64)),
        ])
    }
}

// ---------------------------------------------------------------------------
// OCR.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Word {
    pub text: String,
    /// Centre, relative to the window, so it survives the window moving.
    pub dx: i32,
    pub dy: i32,
}

/// Read the text in a window from its pixels, using Windows' built-in engine.
pub fn read_text(h: H) -> Result<Vec<Word>, String> {
    let img = grab_window(h)?;
    let limit = OcrEngine::MaxImageDimension().unwrap_or(2600) as i32;
    let (img, scale) = shrink(img, limit.min(2600));
    let run = || -> windows::core::Result<Vec<Word>> {
        let writer = DataWriter::new()?;
        writer.WriteBytes(&img.px)?;
        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&writer.DetachBuffer()?, BitmapPixelFormat::Bgra8, img.w, img.h)?;
        let engine = OcrEngine::TryCreateFromUserProfileLanguages()?;
        let mut out = Vec::new();
        for line in engine.RecognizeAsync(&bitmap)?.get()?.Lines()? {
            let (mut l, mut t, mut r, mut b) = (f32::MAX, f32::MAX, 0f32, 0f32);
            for w in line.Words()? {
                let q = w.BoundingRect()?;
                (l, t, r, b) = (l.min(q.X), t.min(q.Y), r.max(q.X + q.Width), b.max(q.Y + q.Height));
            }
            out.push(Word {
                text: line.Text()?.to_string(),
                dx: ((l + r) as f64 / 2.0 / scale) as i32,
                dy: ((t + b) as f64 / 2.0 / scale) as i32,
            });
        }
        Ok(out)
    };
    run().map_err(|e| format!("text recognition is not available: {}", e.message()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_follows_the_window_it_was_meant_for() {
        let front = (11, (100, 100, 400, 300));
        let back = (22, (0, 0, 1000, 800));
        let whole = Taken { id: 1, x: 0, y: 0, scale: 0.5, windows: vec![front, back], whole: true };
        assert_eq!(whole.point((100, 75)), (200, 150));
        assert_eq!(whole.window((200, 150)), Some(front));
        assert_eq!(whole.window((50, 50)), Some(back));
        assert_eq!(whole.window((1500, 50)), None, "the desktop");
        assert_eq!(moved(front.1, (130, 90, 400, 300)), Some((30, -10)));
        assert_eq!(moved(front.1, (100, 100, 500, 300)), None, "another size");
    }

    #[test]
    fn only_real_changes_make_a_new_picture() {
        let (w, h) = (100, 60);
        let blank = vec![200u8; w * h * 4];
        let with = |x: usize, y: usize, wide: usize, tall: usize, colour: u8| {
            let mut px = blank.clone();
            for row in y..y + tall {
                for col in x..x + wide {
                    px[(row * w + col) * 4 + 1] = colour;
                }
            }
            px
        };
        let diff = |px: &[u8]| difference(&blank, px, w as i32, None);
        assert_eq!(diff(&blank), None);
        assert_eq!(diff(&with(10, 10, 20, 5, 210)), None, "hardly visible");
        assert_eq!(diff(&with(10, 10, 20, 5, 90)), Some((10, 10, 20, 5)));
        assert_eq!(difference(&blank, &with(10, 10, 20, 5, 90), w as i32, Some((5, 5, 40, 20))), None, "the voice circle");
        let caret = diff(&with(40, 20, 2, 18, 0)).expect("a difference");
        assert!(is_caret(caret, 1.0));
        assert!(!is_caret((40, 20, 2, 2), 1.0), "a full stop was typed");
        assert!(!is_caret((40, 20, 9, 18), 1.0), "a letter was typed");
    }
}
