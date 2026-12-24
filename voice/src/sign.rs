//! The sun at the top of the screen: dark orange while the microphone is off,
//! bright with a red light in it and a red glow around it while it is on. When there is
//! something to say it unrolls into a strip with the text, and rolls up again
//! afterwards.
//!
//! It is drawn here pixel by pixel, because Windows' own shapes have hard
//! edges. It lives on a thread of its own, so that drawing never delays the
//! keyboard. Clicks go through it, but the person can drag it elsewhere.

use std::f32::consts::TAU;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::*;

// ---------------------------------------------------------------------------
// What the rest of the program says.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Look {
    Sun,
    Moon,
    /// Grows into a full moon when the microphone goes on.
    Crescent,
    Planet,
}

impl Look {
    /// With the name in voice.json and the one in the menu.
    pub const ALL: [(Look, &'static str, &'static str); 4] =
        [(Look::Sun, "sun", "Sun"), (Look::Moon, "moon", "Moon"), (Look::Crescent, "crescent", "Crescent"), (Look::Planet, "planet", "Planet")];

    pub fn named(name: &str) -> Option<Look> {
        Look::ALL.iter().find(|l| l.1.eq_ignore_ascii_case(name.trim())).map(|l| l.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    /// Microphone off: calm.
    Off,
    /// Starting: calm with a turning arc.
    Busy,
    /// Microphone on: orange with a red light and a glow.
    On,
}

#[derive(Clone)]
struct Wanted {
    look: Look,
    mode: Mode,
    /// Somebody is speaking right now.
    talking: bool,
    /// Show it while the microphone is off.
    idle: bool,
    text: String,
    /// Keep the text until something else is said.
    hold: bool,
    /// Goes up with every new text.
    serial: u64,
    /// Show it as if the microphone were on until then, to try out a look.
    preview: Option<Instant>,
    /// The mouse is on it.
    near: bool,
}

static WANTED: Mutex<Wanted> =
    Mutex::new(Wanted { look: Look::Sun, mode: Mode::Off, talking: false, idle: true, text: String::new(), hold: false, serial: 0, preview: None, near: false });
static WINDOW: AtomicIsize = AtomicIsize::new(0);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn change(edit: impl FnOnce(&mut Wanted)) {
    edit(&mut lock(&WANTED));
    let h = WINDOW.load(Ordering::SeqCst);
    if h != 0 {
        let _ = unsafe { PostMessageW(HWND(h as _), WM_NULL, WPARAM(0), LPARAM(0)) }; // wakes the thread
    }
}

/// Microphone on, or on its way there.
pub fn active() -> bool {
    lock(&WANTED).mode != Mode::Off
}

fn write(text: &str, hold: bool) {
    change(|w| {
        // Saying the same again does not open it again.
        if w.text != text || w.hold != hold {
            (w.text, w.hold) = (text.to_string(), hold);
            w.serial += 1;
        }
    });
}

/// Unrolls, shows the text long enough to read it, and rolls up again.
pub fn say(text: &str) {
    write(text, false);
}

/// Unrolls and stays open until something else is said.
pub fn hold(text: &str) {
    write(text, true);
}

/// Rolls up now.
pub fn close() {
    write("", false);
}

pub fn mode(mode: Mode) {
    change(|w| (w.mode, w.talking) = (mode, false));
}

pub fn talking(yes: bool) {
    if lock(&WANTED).talking != yes {
        change(|w| w.talking = yes);
    }
}

pub fn look() -> Look {
    lock(&WANTED).look
}

pub fn set_look(look: Look) {
    change(|w| w.look = look);
}

pub fn idle() -> bool {
    lock(&WANTED).idle
}

pub fn set_idle(show: bool) {
    change(|w| w.idle = show);
}

/// Shows for a moment how the chosen look will be when the microphone is on.
pub fn preview() {
    let already = lock(&WANTED).mode == Mode::On;
    if !already {
        change(|w| w.preview = Some(Instant::now() + Duration::from_millis(4200)));
    }
    let name = Look::ALL.iter().find(|l| l.0 == look()).map_or("", |l| l.2);
    close();
    say(&if already { name.to_string() } else { format!("{name}: only a preview, the microphone is off") });
}

// ---------------------------------------------------------------------------
// Drawing. Sizes are for a normal screen; `k` makes them larger on a fine one.
// ---------------------------------------------------------------------------

/// Height of the strip, which is also its width when it is rolled up.
const HEIGHT: f32 = 52.0;
/// Room around it for glow and shadow.
const MARGIN: f32 = 26.0;
/// From the top of the screen to its middle.
const DOWN: f32 = 60.0;
const LONGEST_TEXT: f32 = 400.0;
/// How fast a text that does not fit moves along.
const SCROLL: f32 = 75.0;

type Rgb = [f32; 3];
const WHITE: Rgb = [1.0, 1.0, 1.0];
const CREAM: Rgb = [1.0, 0.965, 0.87];
const NIGHT: Rgb = [0.17, 0.18, 0.26];
const RED: Rgb = [1.0, 0.07, 0.03];

/// Colours are already multiplied by their opacity, as Windows wants them.
struct Canvas {
    w: usize,
    h: usize,
    px: Vec<[f32; 4]>,
}

/// How much of a pixel lies inside a shape whose edge is `d` pixels away.
fn edge(d: f32) -> f32 {
    (0.5 - d).clamp(0.0, 1.0)
}

fn smooth(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

// This runs for thousands of pixels many times a second, so the exact functions
// would cost a lot. The eye does not see the difference.

/// About e^-x, for x from 0.
fn fade(x: f32) -> f32 {
    let mut v = (1.0 - x / 16.0).max(0.0);
    for _ in 0..4 {
        v *= v;
    }
    v
}

/// About sin(x).
fn wave(x: f32) -> f32 {
    let turn = x * (1.0 / TAU);
    let turn = turn - (turn + if turn < 0.0 { -0.5 } else { 0.5 }) as i32 as f32; // from -0.5 to 0.5
    let v = 8.0 * turn - 16.0 * turn * turn.abs();
    v * (0.775 + 0.225 * v.abs())
}

fn length(x: f32, y: f32) -> f32 {
    (x * x + y * y).sqrt()
}

/// Soft falloff outside an edge.
fn halo(d: f32, reach: f32) -> f32 {
    let d = d.max(0.0) / reach;
    fade(d * d)
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t)
}

/// Distance to a shape with round ends; a square one is a circle.
fn pill(x: f32, y: f32, (left, top, w, h): (f32, f32, f32, f32)) -> f32 {
    let r = w.min(h) / 2.0;
    let dx = ((x - left - w / 2.0).abs() - (w / 2.0 - r)).max(0.0);
    let dy = ((y - top - h / 2.0).abs() - (h / 2.0 - r)).max(0.0);
    length(dx, dy) - r
}

impl Canvas {
    fn new(w: usize, h: usize) -> Canvas {
        Canvas { w, h, px: vec![[0.0; 4]; w * h] }
    }

    /// Paints over the pixels of a box; `ink` gives colour and opacity.
    fn paint(&mut self, (left, top, w, h): (f32, f32, f32, f32), ink: impl Fn(f32, f32) -> (Rgb, f32)) {
        let range = |from: f32, size: f32, end: usize| (from.floor().max(0.0) as usize).min(end)..((from + size).ceil().max(0.0) as usize).min(end);
        for y in range(top, h, self.h) {
            for x in range(left, w, self.w) {
                let (color, a) = ink(x as f32 + 0.5, y as f32 + 0.5);
                if a > 0.002 {
                    let p = &mut self.px[y * self.w + x];
                    for i in 0..3 {
                        p[i] = color[i] * a + p[i] * (1.0 - a);
                    }
                    p[3] = a + p[3] * (1.0 - a);
                }
            }
        }
    }
}

/// A line of text as opacity values.
struct Strip {
    w: usize,
    h: usize,
    ink: Vec<u8>,
}

impl Strip {
    fn at(&self, x: f32, y: usize) -> f32 {
        let one = |x: i64| if x >= 0 && (x as usize) < self.w && y < self.h { self.ink[y * self.w + x as usize] as f32 / 255.0 } else { 0.0 };
        let left = x.floor();
        let part = x - left;
        one(left as i64) * (1.0 - part) + one(left as i64 + 1) * part
    }

    /// Windows knows how to write text; only its opacity is kept.
    fn write(text: &str, k: f32) -> Option<Strip> {
        let text: Vec<u16> = text.encode_utf16().collect();
        if text.is_empty() {
            return None; // Windows cannot measure nothing
        }
        unsafe {
            let dc = CreateCompatibleDC(None);
            let font = |name| CreateFontW(-(16.0 * k).round() as i32, 0, 0, 0, 500, 0, 0, 0, 1, 0, 0, 4, 0, name);
            let mut chosen = font(w!("Segoe UI Variable Text"));
            let old = SelectObject(dc, chosen);
            let mut face = [0u16; 64];
            let n = GetTextFaceW(dc, Some(&mut face)).max(0) as usize;
            if !String::from_utf16_lossy(&face[..n]).starts_with("Segoe UI Variable") {
                let plain = font(w!("Segoe UI")); // before Windows 11
                SelectObject(dc, plain);
                let _ = DeleteObject(chosen);
                chosen = plain;
            }
            let mut size = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, &text, &mut size);
            let (w, h) = ((size.cx + 2).max(1), size.cy.max(1));
            let mut out = None;
            if let Some((bitmap, bits)) = picture(dc, w, h) {
                let before = SelectObject(dc, bitmap);
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, COLORREF(0x00FF_FFFF));
                let _ = TextOutW(dc, 1, 0, &text);
                let _ = GdiFlush();
                let px = std::slice::from_raw_parts(bits, (w * h * 4) as usize);
                out = Some(Strip { w: w as usize, h: h as usize, ink: px.chunks_exact(4).map(|p| p[0].max(p[1]).max(p[2])).collect() });
                SelectObject(dc, before);
                let _ = DeleteObject(bitmap);
            }
            SelectObject(dc, old);
            let _ = DeleteObject(chosen);
            let _ = DeleteDC(dc);
            out
        }
    }
}

/// An empty picture whose pixels can be written directly, top row first.
unsafe fn picture(dc: HDC, w: i32, h: i32) -> Option<(HBITMAP, *mut u8)> {
    let info = BITMAPINFO {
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
    let mut bits = std::ptr::null_mut();
    let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
    (!bits.is_null()).then_some((bitmap, bits as *mut u8))
}

/// Everything that decides what one frame looks like.
#[derive(Clone)]
struct Scene {
    look: Look,
    /// Width of the strip now, and when it is fully open.
    width: f32,
    full: f32,
    /// From 0 to 1: microphone on, starting, someone is speaking, visible at all.
    on: f32,
    busy: f32,
    loud: f32,
    alpha: f32,
    /// Seconds, for everything that moves.
    time: f32,
    /// The clock of the fire in the sun, which runs faster while it is on.
    fire: f32,
    /// From 0 to 1: the mouse is on it.
    near: f32,
    /// How far a long text has moved to the left.
    slide: f32,
}

fn draw(s: &Scene, text: Option<&Strip>, k: f32) -> Canvas {
    let (h, w) = (HEIGHT * k, s.width * k);
    // An even width keeps the middle in place while it opens.
    let mut c = Canvas::new((w / 2.0 + MARGIN * k).ceil() as usize * 2, ((HEIGHT + 2.0 * MARGIN) * k).ceil() as usize);
    let all = (0.0, 0.0, c.w as f32, c.h as f32);
    let (left, top) = ((all.2 - w) / 2.0, (all.3 - h) / 2.0);
    let strip = (left, top, w, h);
    let open = ((s.width - HEIGHT) / (s.full - HEIGHT).max(1.0)).clamp(0.0, 1.0);
    let back = smooth(open / 0.2);
    if back > 0.0 {
        c.paint(all, |x, y| ([0.0; 3], 0.24 * back * halo(pill(x, y - 3.0 * k, strip), 8.0 * k)));
        c.paint(strip, |x, y| (mix([0.17, 0.17, 0.19], [0.10, 0.10, 0.115], (y - top) / h), 0.96 * back * edge(pill(x, y, strip))));
        c.paint(strip, |x, y| (WHITE, 0.13 * back * edge((pill(x, y, strip) + 0.7 * k).abs() - 0.5 * k)));
    }
    icon(&mut c, s, (left + h / 2.0, all.3 / 2.0), (21.0 - 4.0 * back) * (1.0 + 0.08 * s.near) * k, 1.0 - back, k);
    if let Some(text) = text {
        // The strip uncovers the text as it unrolls.
        let from = (left + h + 1.0 * k).round();
        let to = left + w - 17.0 * k;
        let row = ((all.3 - text.h as f32) / 2.0).round();
        let show = 0.97 * smooth((open - 0.12) / 0.5);
        let soft = 14.0 * k;
        let slide = s.slide * k;
        let more = text.w as f32 - slide;
        c.paint((from, row, to - from, text.h as f32), |x, y| {
            let mut a = show * text.at(x - 0.5 - from + slide, (y - row) as usize);
            if slide > 0.0 {
                a *= smooth((x - from) / soft);
            }
            if more > to - from + 1.0 {
                a *= smooth((to - x) / soft);
            }
            (WHITE, a)
        });
    }
    for p in &mut c.px {
        *p = p.map(|v| v * s.alpha);
    }
    c
}

/// Where the craters are on a ball of size 1, and how large.
const CRATERS: [(f32, f32, f32); 7] =
    [(-0.34, -0.34, 0.29), (0.34, 0.06, 0.22), (-0.12, 0.44, 0.19), (0.36, -0.50, 0.14), (0.62, 0.42, 0.13), (-0.66, 0.16, 0.14), (0.72, -0.18, 0.10)];

/// Brightness of the ground there; craters lie deeper and have a bright rim.
fn ground(x: f32, y: f32) -> f32 {
    CRATERS.iter().fold(1.0, |bright, (cx, cy, size)| {
        let d = (x - cx).hypot(y - cy) / size;
        // The side toward the light (right) lies in the shadow of its rim.
        let side = ((x - cx) / size).clamp(-1.0, 1.0);
        bright - (0.20 + 0.10 * side) * smooth((1.0 - d) / 0.45) + 0.05 * halo((d - 1.05).abs(), 0.18)
    })
}

/// The red light that wanders about inside while the microphone is on.
fn red_light(s: &Scene) -> impl Fn(Rgb, f32, f32) -> Rgb {
    let t = s.time;
    let breath = 0.5 + 0.5 * (t * (2.4 + 3.0 * s.loud)).sin();
    let power = smooth(s.on) * (0.70 + 0.22 * breath + 0.08 * s.loud);
    let (cx, cy) = (0.40 * (t * 1.1).cos(), 0.34 * (t * 1.6).sin());
    move |color, x, y| {
        if power <= 0.0 {
            return color;
        }
        let d = (x - cx) * (x - cx) + (y - cy) * (y - cy);
        let color = mix(color, RED, power * fade(d / (0.52 * 0.52)));
        // A small hot heart, so that it reads as a light and not as a stain.
        mix(color, [1.0, 0.62, 0.45], 0.75 * power * fade(d / (0.17 * 0.17)))
    }
}

fn ramp([low, middle, high]: [Rgb; 3], heat: f32) -> Rgb {
    if heat < 0.5 { mix(low, middle, heat.max(0.0) * 2.0) } else { mix(middle, high, heat.min(1.0) * 2.0 - 1.0) }
}

/// One nucleus that lights up and splits into two, which fly apart.
struct Split {
    /// Where the two halves are, how large and how bright.
    halves: [(f32, f32); 2],
    size: f32,
    power: f32,
    /// The flash when it breaks, and the ring that runs away from there.
    at: (f32, f32),
    flash: f32,
    ring: (f32, f32),
}

impl Split {
    /// `turn` counts the splits; its fraction is how far this one has come.
    fn new(turn: f32, other: f32) -> Split {
        const BREAK: f32 = 0.38;
        let (seed, p) = (turn.floor() * 3.0 + other, turn.fract());
        let (angle, far) = (seed * 2.399, 0.10 + 0.40 * (seed * 0.618).fract());
        let at = (far * angle.cos(), far * angle.sin());
        let (way_y, way_x) = (seed * 1.7).sin_cos();
        let after = ((p - BREAK) / (1.0 - BREAK)).max(0.0);
        let (apart, size, power) = if after > 0.0 {
            (0.09 + 0.50 * (1.0 - (1.0 - after).powi(2)), 0.105 - 0.045 * after, (1.0 - after).powf(1.1))
        } else {
            let grow = smooth(p / BREAK);
            // It gets longer just before it breaks.
            (0.09 * smooth((p / BREAK - 0.6) / 0.4), 0.05 + 0.08 * grow, grow)
        };
        Split {
            halves: [1.0, -1.0].map(|side| (at.0 + side * apart * way_x, at.1 + side * apart * way_y)),
            size,
            power,
            at,
            flash: (1.0 - (p - BREAK - 0.03).abs() / 0.09).max(0.0),
            ring: (0.75 * after.powf(0.7), if after > 0.0 { 0.55 * (1.0 - after).powi(2) } else { 0.0 }),
        }
    }

    fn light(&self, x: f32, y: f32) -> f32 {
        let spot = |(cx, cy): (f32, f32), size: f32| fade(((x - cx) * (x - cx) + (y - cy) * (y - cy)) / (size * size));
        let ring = (length(x - self.at.0, y - self.at.1) - self.ring.0) / 0.05;
        self.power * (spot(self.halves[0], self.size) + spot(self.halves[1], self.size)) + 0.8 * self.flash * spot(self.at, 0.30) + self.ring.1 * fade(ring * ring)
    }
}

/// A ball of dark orange fire. Hot veins drift over it, and in it one nucleus
/// after the other splits.
fn sun(c: &mut Canvas, s: &Scene, (cx, cy): (f32, f32), r: f32) {
    let (t, on) = (s.fire, smooth(s.on));
    let red = red_light(s);
    let splits = [0.0, 1.0, 2.0].map(|i| Split::new(t / 2.6 + i / 3.0, i));
    c.paint((cx - r - 1.0, cy - r - 1.0, 2.0 * r + 2.0, 2.0 * r + 2.0), |x, y| {
        let (nx, ny) = ((x - cx) / r, (y - cy) / r);
        let far = length(nx, ny);
        let cover = edge((far - 1.0) * r);
        if cover <= 0.0 {
            return (WHITE, 0.0);
        }
        // Closer together toward the rim, as on a ball.
        let nz = (1.0 - far * far).max(0.0).sqrt();
        let (u, v) = (nx * (1.6 - 0.6 * nz) + 0.10 * t, ny * (1.6 - 0.6 * nz));
        let a = wave(u * 3.3 + 0.9 * t + 1.7 * wave(v * 2.6 - 0.6 * t));
        let b = wave(v * 3.9 - 0.7 * t + 1.6 * wave(u * 2.9 + 0.5 * t));
        let fine = wave(u * 7.1 - v * 6.3 + 1.1 * t + 1.4 * a);
        let veins = 1.0 - (0.55 * a + 0.45 * b).abs();
        let veins = veins * veins * veins * veins;
        let heat = (0.20 + 0.62 * veins + 0.12 * fine + 0.10 * (a * b)) * (0.72 + 0.28 * nz);
        let calm = ramp([[0.40, 0.11, 0.01], [0.80, 0.31, 0.02], [1.0, 0.62, 0.16]], heat);
        let wild = ramp([[0.68, 0.13, 0.01], [1.0, 0.38, 0.03], [1.0, 0.80, 0.34]], heat);
        let color = red(mix(calm, wild, on), nx, ny);
        let light: f32 = splits.iter().map(|s| s.light(nx, ny)).sum();
        (mix(mix(color, [1.0, 0.74, 0.28], light.min(1.0)), [1.0, 0.98, 0.86], (light * 1.3 - 0.45).clamp(0.0, 1.0)), cover)
    });
}

/// A sun, moon or planet of size `r`, without any light around it.
fn ball(c: &mut Canvas, s: &Scene, (cx, cy): (f32, f32), r: f32) {
    if s.look == Look::Sun {
        return sun(c, s, (cx, cy), r);
    }
    let on = smooth(s.on);
    let planet = s.look == Look::Planet;
    // Where the sun stands: 0 is behind us, so that all of it is lit.
    let light = (1.0 - on) * if s.look == Look::Crescent { 1.75 } else { 0.55 };
    let (away, front) = light.sin_cos();
    let (tilt_y, tilt_x) = (if planet { -0.38f32 } else { -0.42 }).sin_cos();
    let turned = move |x: f32, y: f32| {
        let (x, y) = ((x - cx) / r, (y - cy) / r);
        (x * tilt_x + y * tilt_y, y * tilt_x - x * tilt_y)
    };
    let size = if planet { 0.66 } else { 1.0 };
    let red = red_light(s);
    let paint = |down: f32| mix(mix(WHITE, CREAM, 0.35 + down), mix([1.0, 0.72, 0.24], [1.0, 0.42, 0.06], down), on);

    // The ring of the planet goes behind the ball and comes back in front of it.
    let ring = |c: &mut Canvas, before: bool| {
        c.paint((cx - r * 1.3, cy - r * 1.3, r * 2.6, r * 2.6), |x, y| {
            let (u, v) = turned(x, y);
            let d = u.hypot(v / 0.30);
            // Its thickness on the screen is smaller where it is seen from the side.
            let slope = (u / d.max(0.01)).hypot(v / (0.09 * d.max(0.01)));
            let far = ((d - 1.02).abs() - 0.17) * r / slope.max(1.0);
            let shown = if (v >= 0.0) == before { edge(far) } else { 0.0 };
            (mix(paint(0.6), [0.72, 0.62, 0.50], 0.35 * (1.0 - on)).map(|p| p * 0.96), shown)
        });
    };
    if planet {
        ring(c, false);
    }
    c.paint((cx - r - 1.0, cy - r - 1.0, 2.0 * r + 2.0, 2.0 * r + 2.0), |x, y| {
        let (u, v) = turned(x, y);
        let (nx, ny) = (u / size, v / size);
        let nz = (1.0 - nx * nx - ny * ny).max(0.0).sqrt();
        let down = 0.5 + 0.5 * ny;
        let stripes = 1.0 - 0.10 * (0.5 + 0.5 * (ny * 11.0).sin());
        let bright = if planet { stripes } else { ground(nx, ny) } * (0.90 + 0.10 * nz);
        let lit = smooth((nx * away + nz * front) / 0.30 + 0.25);
        let color = mix(NIGHT.map(|n| n * (0.75 + 0.35 * bright)), paint(down).map(|p| p * bright), lit);
        (red(color, nx, ny), edge((u.hypot(v) - size) * r))
    });
    if planet {
        ring(c, true);
    }
}

/// The symbol with its light. `alone` is 1 when no strip is behind it.
fn icon(c: &mut Canvas, s: &Scene, (cx, cy): (f32, f32), r: f32, alone: f32, k: f32) {
    let far = |x: f32, y: f32| length(x - cx, y - cy);
    let around = |size: f32| (cx - size - 1.0, cy - size - 1.0, 2.0 * size + 2.0, 2.0 * size + 2.0);
    let t = s.time;
    let breath = 0.5 + 0.5 * (t * (2.4 + 3.0 * s.loud)).sin();
    let r_light = if s.look == Look::Planet { r * 0.7 } else { r };
    // Without a shadow it would vanish on a page of its own colour.
    c.paint(around(r + 14.0 * k), |x, y| ([0.0, 0.0, 0.05], 0.34 * (1.0 - 0.7 * s.on) * alone * halo(far(x, y - 1.5 * k) - r_light, 5.0 * k)));
    let own = if s.look == Look::Sun { 0.16 } else { 0.0 };
    let glow = own * (1.0 - s.on) + s.on * (0.48 + 0.20 * breath + 0.2 * s.loud) + 0.10 * s.near;
    c.paint(around(r + 18.0 * k), |x, y| ([1.0, 0.30, 0.06], glow * halo(far(x, y) - r_light, (6.0 + 2.0 * breath) * k)));
    ball(c, s, (cx, cy), r);
    if s.busy > 0.0 {
        let size = r + 3.6 * k;
        c.paint(around(size + 2.0 * k), |x, y| {
            let behind = ((t * 5.5 - (y - cy).atan2(x - cx)) / TAU).rem_euclid(1.0);
            ([1.0, 0.72, 0.28], s.busy * (1.0 - behind).powf(1.6) * edge((far(x, y) - size).abs() - 1.1 * k))
        });
    }
}

/// The same symbol as an icon of `n` by `n` pixels: blue, green, red, opacity.
pub fn small(on: bool, n: usize) -> Vec<u8> {
    let mut c = Canvas::new(n, n);
    let s = Scene { look: look(), width: 0.0, full: 0.0, on: on as u8 as f32, busy: 0.0, loud: 0.0, alpha: 1.0, time: 0.0, fire: 0.0, near: 0.0, slide: 0.0 };
    let middle = n as f32 / 2.0;
    ball(&mut c, &s, (middle, middle), if s.look == Look::Planet { middle / 1.2 } else { middle - 1.0 });
    // Icons want their colours without the opacity in them.
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    c.px.iter().flat_map(|p| [p[2], p[1], p[0]].map(|v| byte(v / p[3].max(0.01))).into_iter().chain([byte(p[3])])).collect()
}

// ---------------------------------------------------------------------------
// Movement.
// ---------------------------------------------------------------------------

#[derive(PartialEq)]
enum Pace {
    /// Every picture the screen shows.
    Fast,
    /// Only the light moves.
    Calm,
    /// The fire in the sun is slow, so fewer pictures are enough.
    Slow,
    Still,
}

struct Motion {
    scene: Scene,
    speed: f32,
    text: Option<Strip>,
    serial: u64,
    /// When the text began to show, and when to roll up again.
    begun: Instant,
    until: Option<Instant>,
    rolling_up: bool,
    last: Instant,
    /// A film or game fills the screen.
    full_screen: bool,
    looked: Option<Instant>,
}

/// Long enough to read it, and to let all of a long one pass by.
fn reading_time(letters: usize, extra: f32) -> Duration {
    let read = (1.8 + 0.045 * letters as f32).clamp(2.4, 8.0);
    let pass = if extra > 0.0 { 1.2 + extra / SCROLL + 1.3 } else { 0.0 };
    Duration::from_secs_f32(read.max(pass) + 0.35)
}

/// How far a text that is `extra` too long has moved after `t` seconds. One
/// that stays goes back and forth.
fn slide(extra: f32, t: f32, stays: bool) -> f32 {
    if extra <= 0.0 {
        return 0.0;
    }
    let way = extra / SCROLL;
    let t = if stays { t % (2.0 * (way + 1.2)) } else { t };
    if t < 2.4 + way {
        ((t - 1.2) * SCROLL).clamp(0.0, extra)
    } else if stays {
        (extra - (t - 2.4 - way) * SCROLL).max(0.0)
    } else {
        extra
    }
}

fn toward(now: &mut f32, goal: f32, step: f32) {
    *now += (goal - *now).clamp(-step, step);
}

impl Motion {
    fn new(now: Instant) -> Motion {
        let scene = Scene { look: Look::Sun, width: HEIGHT, full: HEIGHT, on: 0.0, busy: 0.0, loud: 0.0, alpha: 0.0, time: 0.0, fire: 0.0, near: 0.0, slide: 0.0 };
        Motion { scene, speed: 0.0, text: None, serial: 0, begun: now, until: None, rolling_up: true, last: now, full_screen: false, looked: None }
    }

    fn step(&mut self, want: &Wanted, now: Instant, k: f32) -> Pace {
        let passed = now.saturating_duration_since(self.last).as_secs_f32().min(0.1);
        let dt = passed.min(0.05);
        self.last = now;
        if want.serial != self.serial {
            self.serial = want.serial;
            (self.until, self.rolling_up) = (None, true);
            if let Some(text) = Strip::write(&want.text, k) {
                let long = text.w as f32 / k;
                self.scene.full = HEIGHT + 18.0 + long.min(LONGEST_TEXT);
                self.until = (!want.hold).then(|| now + reading_time(want.text.chars().count(), long - LONGEST_TEXT));
                (self.text, self.begun, self.rolling_up) = (Some(text), now, false);
            }
        }
        if self.until.is_some_and(|t| now >= t) {
            (self.until, self.rolling_up) = (None, true);
        }
        let s = &mut self.scene;
        s.look = want.look;
        s.time += passed;
        s.fire += passed * (0.75 + 0.75 * s.on + 0.9 * s.loud);
        // Large numbers get coarse, and then it would move in jerks.
        for clock in [&mut s.time, &mut s.fire] {
            if *clock > 3600.0 {
                *clock = 0.0;
            }
        }
        if let Some(text) = &self.text {
            s.slide = slide(text.w as f32 / k - LONGEST_TEXT, now.saturating_duration_since(self.begun).as_secs_f32(), want.hold);
        }

        // A spring without bounce, in small steps so that it is always steady.
        let goal = if self.rolling_up { HEIGHT } else { s.full };
        for _ in 0..8 {
            let part = dt / 8.0;
            self.speed += ((goal - s.width) * 15.0 * 15.0 - 2.0 * 15.0 * self.speed) * part;
            s.width += self.speed * part;
        }
        let moving = (goal - s.width).abs() > 0.3 || self.speed.abs() > 3.0;
        if !moving {
            (s.width, self.speed) = (goal, 0.0);
            if self.rolling_up {
                self.text = None;
            }
        }

        let mode = if want.preview.is_some_and(|t| now < t) { Mode::On } else { want.mode };
        let visible = mode != Mode::Off || self.text.is_some() || (want.idle && !self.full_screen);
        let goals = [(mode == Mode::On) as u8, (mode == Mode::Busy) as u8, (want.talking && mode == Mode::On) as u8, visible as u8].map(f32::from);
        let near = want.near as u8 as f32;
        let steady = [s.on, s.busy, s.loud, s.alpha] == goals && s.near == near;
        toward(&mut s.near, near, dt * 8.0);
        toward(&mut s.on, goals[0], dt * 5.0);
        toward(&mut s.busy, goals[1], dt * 5.0);
        toward(&mut s.loud, goals[2], dt * 6.0);
        toward(&mut s.alpha, goals[3], dt * 5.0);

        let passing = self.text.as_ref().is_some_and(|t| t.w as f32 / k > LONGEST_TEXT);
        if moving || !steady || passing {
            Pace::Fast
        } else if mode != Mode::Off {
            Pace::Calm
        } else if s.look == Look::Sun && visible {
            Pace::Slow
        } else {
            Pace::Still
        }
    }
}

// ---------------------------------------------------------------------------
// Dragging it. The window itself lets every click through, so that it is never
// in the way of an AI. Only the person's own hand on the mouse can take it.
// ---------------------------------------------------------------------------

struct Grip {
    /// Where the person has put it; at the top of the screen if nowhere.
    place: Option<(i32, i32)>,
    /// The same as it was drawn last, always within the screen.
    middle: (i32, i32),
    /// Middle and size of the symbol, which moves aside for a text. The size is
    /// 0 while it cannot be seen.
    symbol: ((i32, i32), i32),
    /// From its middle to the mouse, while the person holds it.
    held: Option<(i32, i32)>,
    near: bool,
}

/// What follows from something the mouse did.
#[derive(Debug, Default, PartialEq)]
struct Mouse {
    /// Nobody else gets to see it.
    take: bool,
    /// There is something new to draw.
    draw: bool,
    /// It was put down somewhere.
    placed: bool,
}

impl Grip {
    fn mouse(&mut self, event: u32, at: (i32, i32)) -> Mouse {
        let ((x, y), size) = self.symbol;
        let on_it = size > 0 && ((at.0 - x) as f32).hypot((at.1 - y) as f32) <= size as f32;
        match event {
            WM_LBUTTONDOWN if on_it => {
                self.held = Some((at.0 - self.middle.0, at.1 - self.middle.1));
                Mouse { take: true, draw: true, placed: false }
            }
            WM_LBUTTONUP if self.held.is_some() => {
                self.held = None;
                Mouse { take: true, draw: true, placed: true }
            }
            WM_MOUSEMOVE => {
                if let Some((dx, dy)) = self.held {
                    self.place = Some((at.0 - dx, at.1 - dy));
                    return Mouse { draw: true, ..Mouse::default() };
                }
                let before = std::mem::replace(&mut self.near, on_it);
                Mouse { draw: before != on_it, ..Mouse::default() }
            }
            _ => Mouse::default(),
        }
    }
}

static GRIP: Mutex<Grip> = Mutex::new(Grip { place: None, middle: (0, 0), symbol: ((0, 0), 0), held: None, near: false });
static PLACED: OnceLock<fn()> = OnceLock::new();

/// Where the person has put it, if anywhere.
pub fn place() -> Option<(i32, i32)> {
    lock(&GRIP).place
}

pub fn set_place(place: Option<(i32, i32)>) {
    lock(&GRIP).place = place;
    change(|_| ());
}

/// A mouse event with this number counts as the person's own, for checks.
const HAND: usize = 0x5048_4E44;

/// Sees the mouse before everyone else, so it must be quick.
unsafe extern "system" fn watch_mouse(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let m = &*(lp.0 as *const MSLLHOOKSTRUCT);
        // What programs do with the mouse passes through.
        if m.flags & LLMHF_INJECTED == 0 || m.dwExtraInfo == HAND {
            let result = lock(&GRIP).mouse(wp.0 as u32, (m.pt.x, m.pt.y));
            if result.draw {
                change(|_| ());
            }
            if let (true, Some(placed)) = (result.placed, PLACED.get()) {
                placed();
            }
            if result.take {
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// On a thread that does nothing else, so that the mouse never waits.
fn watch() {
    thread::spawn(|| unsafe {
        let Ok(program) = GetModuleHandleW(None) else { return };
        if SetWindowsHookExW(WH_MOUSE_LL, Some(watch_mouse), program, 0).is_err() {
            return; // it only cannot be dragged then
        }
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {}
    });
}

/// The part of the screen without the taskbar that is nearest to a point.
unsafe fn area_near(x: i32, y: i32) -> RECT {
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = GetMonitorInfoW(MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST), &mut info);
    info.rcWork
}

/// Like clamp, but the middle if there is no room at all.
fn within(v: i32, low: i32, high: i32) -> i32 {
    if low > high { (low + high) / 2 } else { v.clamp(low, high) }
}

/// Decides where the middle of the strip goes, which is `wide` now, and
/// remembers where that puts the symbol.
unsafe fn settle(wide: f32, k: f32) -> (i32, i32) {
    let place = lock(&GRIP).place;
    let (x, y) = place.unwrap_or_else(|| {
        let mut main = RECT::default();
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut main as *mut _ as _), Default::default());
        ((main.left + main.right) / 2, main.top + (DOWN * k) as i32)
    });
    let area = area_near(x, y);
    let (small, half) = ((HEIGHT / 2.0 * k) as i32, (wide / 2.0 * k) as i32);
    let middle = (within(x, area.left + small, area.right - small), within(y, area.top + small, area.bottom - small));
    let strip = within(middle.0, area.left + half, area.right - half);
    let mut grip = lock(&GRIP);
    grip.middle = middle;
    grip.symbol = ((strip - half + small, middle.1), (21.0 * k) as i32);
    (strip, middle.1)
}

// ---------------------------------------------------------------------------
// The window.
// ---------------------------------------------------------------------------

/// Hands a frame to Windows.
unsafe fn put(h: HWND, c: &Canvas, wide: f32, k: f32) {
    let (w, tall) = (c.w as i32, c.h as i32);
    let dc = CreateCompatibleDC(None);
    if let Some((bitmap, bits)) = picture(dc, w, tall) {
        let px = std::slice::from_raw_parts_mut(bits, (w * tall * 4) as usize);
        let byte = |v: f32| (v * 255.0 + 0.5) as u8;
        for (to, p) in px.chunks_exact_mut(4).zip(&c.px) {
            to.copy_from_slice(&[byte(p[2]), byte(p[1]), byte(p[0]), byte(p[3])]);
        }
        let old = SelectObject(dc, bitmap);
        let (x, y) = settle(wide, k);
        let at = POINT { x: x - w / 2, y: y - tall / 2 };
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
        let _ = UpdateLayeredWindow(h, None, Some(&at), Some(&SIZE { cx: w, cy: tall }), dc, Some(&POINT::default()), COLORREF(0), Some(&blend), ULW_ALPHA);
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap);
    }
    let _ = DeleteDC(dc);
}

unsafe extern "system" fn window_proc(h: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    DefWindowProcW(h, message, wp, lp)
}

unsafe fn run() -> windows::core::Result<()> {
    let instance: HINSTANCE = GetModuleHandleW(None)?.into();
    // pc-agent knows this name and leaves it out when it compares pictures.
    let class = WNDCLASSW { lpfnWndProc: Some(window_proc), hInstance: instance, lpszClassName: w!("PcVoiceSign"), ..Default::default() };
    RegisterClassW(&class);
    // Click-through and never focused, so it cannot get in the way.
    let style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    let h = CreateWindowExW(style, class.lpszClassName, PCWSTR::null(), WS_POPUP, 0, 0, 1, 1, None, None, instance, None)?;
    WINDOW.store(h.0 as isize, Ordering::SeqCst);
    let k = GetDpiForSystem() as f32 / 96.0;
    let mut motion = Motion::new(Instant::now());
    let (mut shown, mut was) = (false, Pace::Fast);
    let mut m = MSG::default();
    loop {
        while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&m);
        }
        let now = Instant::now();
        if motion.looked.map_or(true, |t| now.saturating_duration_since(t) > Duration::from_secs(1)) {
            motion.looked = Some(now);
            motion.full_screen = matches!(SHQueryUserNotificationState(), Ok(QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE));
            // The taskbar or the size of the screen may have changed as well.
            was = Pace::Fast;
        }
        let mut want = lock(&WANTED).clone();
        let held = {
            let grip = lock(&GRIP);
            want.near = grip.near || grip.held.is_some();
            grip.held.is_some()
        };
        let mut pace = motion.step(&want, now, k);
        if held {
            pace = Pace::Fast;
        }
        if motion.scene.alpha > 0.0 {
            if pace != Pace::Still || was != Pace::Still {
                put(h, &draw(&motion.scene, motion.text.as_ref(), k), motion.scene.width, k);
            }
            if !shown {
                let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            }
            if !shown || motion.begun == now {
                let _ = SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
            shown = true;
        } else if shown {
            let _ = ShowWindow(h, SW_HIDE);
            shown = false;
            let mut grip = lock(&GRIP);
            (grip.symbol.1, grip.near) = (0, false);
        }
        match pace {
            Pace::Fast => {
                if DwmFlush().is_err() {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            Pace::Calm => {
                MsgWaitForMultipleObjects(None, false, 30, QS_ALLINPUT);
            }
            Pace::Slow => {
                MsgWaitForMultipleObjects(None, false, 60, QS_ALLINPUT);
            }
            Pace::Still => {
                let left = motion.until.map_or(1000, |t| t.saturating_duration_since(now).as_millis().min(1000) as u32);
                MsgWaitForMultipleObjects(None, false, left, QS_ALLINPUT);
            }
        }
        was = pace;
    }
}

/// `placed` is called when the person has put it somewhere. It must be quick.
pub fn start(look: Look, idle: bool, place: Option<(i32, i32)>, placed: fn()) {
    change(|w| (w.look, w.idle) = (look, idle));
    lock(&GRIP).place = place;
    let _ = PLACED.set(placed);
    watch();
    thread::spawn(|| unsafe {
        let _ = run();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(look: Look, on: f32) -> Scene {
        Scene { look, width: HEIGHT, full: HEIGHT, on, busy: 0.0, loud: 0.0, alpha: 1.0, time: 0.4, fire: 3.0, near: 0.0, slide: 0.0 }
    }

    /// How much red-orange light there is outside of the symbol itself.
    fn glow(look: Look, on: f32) -> f32 {
        let c = draw(&scene(look, on), None, 1.0);
        let middle = (c.w as f32 / 2.0, c.h as f32 / 2.0);
        let outside = |i: usize| ((i % c.w) as f32 + 0.5 - middle.0).hypot((i / c.w) as f32 + 0.5 - middle.1) > 23.0;
        c.px.iter().enumerate().filter(|(i, _)| outside(*i)).map(|(_, p)| (p[0] - p[2]).max(0.0)).sum()
    }

    #[test]
    fn on_and_off_cannot_be_mixed_up() {
        for (look, name, _) in Look::ALL {
            assert_eq!(Look::named(name), Some(look));
            let (off, on) = (glow(look, 0.0), glow(look, 1.0));
            assert!(on > 60.0 && on > 2.5 * off, "{name} must glow while it is on: {on}, and not while it is off: {off}");
        }
    }

    #[test]
    fn the_icon_next_to_the_clock_shows_it_too() {
        let bright = |on| small(on, 32).chunks_exact(4).map(|p| p[2] as u32).sum::<u32>();
        assert_eq!(small(true, 32).len(), 32 * 32 * 4);
        assert!(bright(true) > bright(false) * 115 / 100, "{} {}", bright(true), bright(false));
    }

    #[test]
    fn only_a_hand_on_it_moves_it() {
        let mut g = Grip { place: None, middle: (500, 60), symbol: ((400, 60), 20), held: None, near: false };
        let nothing = Mouse::default();
        assert_eq!(g.mouse(WM_LBUTTONDOWN, (300, 60)), nothing, "a click elsewhere is none of its business");
        assert_eq!(g.mouse(WM_LBUTTONUP, (300, 60)), nothing);
        assert!(g.mouse(WM_MOUSEMOVE, (405, 65)).draw && g.near, "it shows that it can be taken");
        assert_eq!(g.mouse(WM_RBUTTONDOWN, (405, 65)), nothing);
        assert!(g.mouse(WM_LBUTTONDOWN, (405, 65)).take);
        assert_eq!(g.mouse(WM_MOUSEMOVE, (605, 365)), Mouse { draw: true, ..Mouse::default() });
        assert_eq!(g.place, Some((700, 360)), "it moves as far as the mouse did");
        assert_eq!(g.mouse(WM_LBUTTONUP, (605, 365)), Mouse { take: true, draw: true, placed: true });
        g.mouse(WM_MOUSEMOVE, (10, 10));
        assert_eq!(g.place, Some((700, 360)), "and stays there");
        g.symbol.1 = 0;
        assert_eq!(g.mouse(WM_LBUTTONDOWN, (400, 60)), nothing, "hidden");
    }

    #[test]
    fn unrolls_for_a_text_and_rolls_up_again() {
        let start = Instant::now();
        let mut m = Motion::new(start);
        let mut want = lock(&WANTED).clone();
        (want.mode, want.text, want.serial) = (Mode::On, "Claude is listening".into(), 9);
        let mut run = |want: &Wanted, from: u64, to: u64| {
            for ms in (from..to).step_by(16) {
                m.step(want, start + Duration::from_millis(ms), 1.0);
            }
            (m.scene.width, m.text.is_some())
        };
        let (open, text) = run(&want, 0, 900);
        assert!(open > 120.0 && text, "open after a moment, but it is {open} wide");
        assert_eq!(run(&want, 900, 5000), (HEIGHT, false), "closed again by itself");
        (want.serial, want.hold) = (10, true);
        assert!(run(&want, 5000, 30_000).1, "a warning stays");
        (want.serial, want.text) = (11, String::new());
        assert_eq!(run(&want, 30_000, 31_500), (HEIGHT, false));
    }

    #[test]
    fn the_quick_functions_are_close_enough() {
        for i in -4000..4000 {
            let x = i as f32 * 0.01;
            assert!((wave(x) - x.sin()).abs() < 0.01, "sin {x}: {}", wave(x));
            assert!(x < 0.0 || (fade(x) - (-x).exp()).abs() < 0.02, "e^-{x}: {}", fade(x));
        }
    }

    #[test]
    fn a_long_text_passes_by_completely() {
        assert_eq!(slide(-20.0, 5.0, false), 0.0, "it fits");
        assert_eq!(slide(150.0, 1.0, false), 0.0, "time to read the beginning");
        assert_eq!(slide(150.0, 60.0, false), 150.0);
        assert!(slide(150.0, reading_time(90, 150.0).as_secs_f32() - 1.0, false) == 150.0, "all of it is seen before it closes");
        assert!((0..400).all(|t| (0.0..=150.0).contains(&slide(150.0, t as f32 / 10.0, true))));
    }

    /// Writes a sheet with every look, to judge them by eye:
    /// PC_VOICE_LOOKS=sheet.ppm cargo test
    #[test]
    fn sheet() {
        let Ok(file) = std::env::var("PC_VOICE_LOOKS") else { return };
        let k = 2.0;
        let long = "Claude is listening, but asks something in its window. Answer that first.";
        const ROWS: usize = Look::ALL.len() * 2;
        let (w, h) = (2160usize, 216usize);
        let mut px = vec![0u8; w * h * ROWS * 3];
        for (row, (look, ..)) in Look::ALL.iter().enumerate() {
            for (half, back) in [[0.96f32, 0.96, 0.97], [0.16, 0.20, 0.30]].into_iter().enumerate() {
                let y0 = (row * 2 + half) * h;
                for i in 0..w * h {
                    for c in 0..3 {
                        px[(y0 * w + i) * 3 + c] = (back[c] * 255.0) as u8;
                    }
                }
                let text = Strip::write(if half == 0 { "Claude is listening" } else { long }, k);
                let full = HEIGHT + 18.0 + (text.as_ref().map_or(0, |t| t.w) as f32 / k).min(LONGEST_TEXT);
                let closed = |on, busy, time| Scene { on, busy, time, ..scene(*look, 0.0) };
                let opened = |width: f32| Scene { width: HEIGHT + (full - HEIGHT) * width, full, ..scene(*look, 1.0) };
                let scenes = [(closed(0.0, 0.0, 0.4), 90), (closed(0.0, 1.0, 0.4), 230), (closed(1.0, 0.0, 0.4), 370), (closed(1.0, 0.0, 1.3), 510), (opened(0.4), 840), (opened(1.0), 1610)];
                for (s, middle) in scenes {
                    let c = draw(&s, text.as_ref().filter(|_| s.width > HEIGHT), k);
                    for y in 0..c.h.min(h) {
                        for x in 0..c.w {
                            let (p, sx) = (c.px[y * c.w + x], middle + x - c.w / 2);
                            let at = ((y0 + (h - c.h) / 2 + y) * w + sx) * 3;
                            for i in 0..3 {
                                px[at + i] = (p[i] * 255.0 + px[at + i] as f32 * (1.0 - p[3])).min(255.0) as u8;
                            }
                        }
                    }
                }
            }
        }
        for on in [0.0, 1.0] {
            let begun = Instant::now();
            let sum: f32 = (0..300).map(|i| draw(&Scene { fire: i as f32 * 0.03, ..scene(Look::Sun, on) }, None, 1.25).px[5000][0]).sum();
            println!("on {on}: {:.3} ms for one picture ({sum:.0})", begun.elapsed().as_secs_f32() * 1000.0 / 300.0);
        }
        std::fs::write(file, [format!("P6 {w} {} 255\n", h * ROWS).into_bytes(), px].concat()).unwrap();
    }
}
