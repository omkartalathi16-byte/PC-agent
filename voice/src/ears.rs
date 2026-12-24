//! Microphone capture, and cutting the sound into utterances.

use std::collections::VecDeque;

pub const RATE: usize = 16_000;
const FRAME: usize = RATE * 30 / 1000; // 30 ms

/// Finds where someone starts and stops talking. It learns the background
/// noise level, so a fan or traffic does not count as speech.
pub struct Splitter {
    pending: Vec<f32>,
    before: VecDeque<Vec<f32>>,
    speech: Vec<f32>,
    noise: f32,
    loud: usize,
    quiet: usize,
    talking: bool,
}

const START_FRAMES: usize = 3; // 90 ms of sound starts an utterance
const END_FRAMES: usize = 25; // 750 ms of quiet ends it
const BEFORE_FRAMES: usize = 12; // keep 360 ms from before, so first words are whole
const MAX_SAMPLES: usize = RATE * 25;

impl Splitter {
    pub fn new() -> Splitter {
        Splitter { pending: vec![], before: VecDeque::new(), speech: vec![], noise: 0.004, loud: 0, quiet: 0, talking: false }
    }

    pub fn talking(&self) -> bool {
        self.talking
    }

    /// Feed any amount of sound; returns the utterances that just ended.
    pub fn feed(&mut self, samples: &[f32]) -> Vec<Vec<f32>> {
        self.pending.extend_from_slice(samples);
        let mut done = Vec::new();
        let frames = self.pending.len() / FRAME;
        let rest = self.pending.split_off(frames * FRAME);
        for frame in std::mem::replace(&mut self.pending, rest).chunks(FRAME) {
            done.extend(self.frame(frame));
        }
        done
    }

    fn frame(&mut self, f: &[f32]) -> Option<Vec<f32>> {
        let level = (f.iter().map(|s| s * s).sum::<f32>() / f.len() as f32).sqrt();
        let loud = level > (self.noise * 3.0).max(0.004);
        if !self.talking {
            // Follow the room down quickly and up slowly.
            let speed = if level < self.noise { 0.2 } else { 0.01 };
            self.noise += (level - self.noise) * speed;
            self.before.push_back(f.to_vec());
            if self.before.len() > BEFORE_FRAMES + START_FRAMES {
                self.before.pop_front();
            }
            self.loud = if loud { self.loud + 1 } else { 0 };
            if self.loud >= START_FRAMES {
                self.talking = true;
                self.quiet = 0;
                self.speech = self.before.drain(..).flatten().collect();
            }
            return None;
        }
        self.speech.extend_from_slice(f);
        self.quiet = if loud { 0 } else { self.quiet + 1 };
        if self.quiet < END_FRAMES && self.speech.len() < MAX_SAMPLES {
            return None;
        }
        if self.speech.len() >= MAX_SAMPLES {
            // Nobody speaks a command this long: it is noise, so get used to it.
            self.noise = self.noise.max(level / 2.0);
        }
        self.talking = false;
        self.loud = 0;
        let utterance = std::mem::take(&mut self.speech);
        let spoken = utterance.len().saturating_sub((self.quiet + BEFORE_FRAMES) * FRAME);
        (spoken >= RATE / 5).then_some(utterance)
    }
}

pub fn read_wav(path: &std::path::Path) -> Result<Vec<f32>, String> {
    let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let at = b.windows(4).position(|w| w == b"data").ok_or("not a WAV file")? + 8;
    let rate = b.get(24..28).map(|r| u32::from_le_bytes([r[0], r[1], r[2], r[3]])).unwrap_or(0);
    if rate as usize != RATE {
        return Err(format!("{}: need 16 kHz mono 16-bit, got {rate} Hz", path.display()));
    }
    Ok(b.get(at..).unwrap_or(&[]).chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0).collect())
}

/// The default microphone at 16 kHz. Closed again when dropped.
pub struct Mic {
    handle: windows::Win32::Media::Audio::HWAVEIN,
    buffers: Vec<Box<(windows::Win32::Media::Audio::WAVEHDR, Vec<i16>)>>,
    next: usize,
}

impl Mic {
    pub fn open() -> Result<Mic, String> {
        use windows::Win32::Media::Audio::*;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: RATE as u32,
            nAvgBytesPerSec: RATE as u32 * 2,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let mut handle = HWAVEIN::default();
        let size = std::mem::size_of::<WAVEHDR>() as u32;
        unsafe {
            let code = waveInOpen(Some(&mut handle), WAVE_MAPPER, &format, 0, 0, CALLBACK_NULL);
            if code != 0 {
                return Err(match code {
                    2 | 6 => "no microphone found".to_string(),
                    4 => "the microphone is in use by another app".to_string(),
                    _ => format!("cannot open the microphone (code {code}); check Settings > Privacy > Microphone"),
                });
            }
            let mut mic = Mic { handle, buffers: vec![], next: 0 };
            for _ in 0..8 {
                let mut b = Box::new((WAVEHDR::default(), vec![0i16; RATE / 10]));
                b.0.lpData = windows::core::PSTR(b.1.as_mut_ptr() as *mut u8);
                b.0.dwBufferLength = (b.1.len() * 2) as u32;
                if waveInPrepareHeader(handle, &mut b.0, size) != 0 || waveInAddBuffer(handle, &mut b.0, size) != 0 {
                    return Err("the microphone refused its buffers".into());
                }
                mic.buffers.push(b);
            }
            if waveInStart(handle) != 0 {
                return Err("the microphone did not start".into());
            }
            Ok(mic)
        }
    }

    /// Whatever was recorded since the last call; empty if nothing is ready.
    pub fn read(&mut self) -> Vec<f32> {
        use windows::Win32::Media::Audio::*;
        let mut out = Vec::new();
        for _ in 0..self.buffers.len() {
            let b = &mut self.buffers[self.next];
            // The driver sets this flag from its own thread.
            let flags = unsafe { std::ptr::read_volatile(&raw const b.0.dwFlags) };
            if flags & WHDR_DONE == 0 {
                break;
            }
            let count = (b.0.dwBytesRecorded as usize / 2).min(b.1.len());
            out.extend(b.1[..count].iter().map(|s| *s as f32 / 32768.0));
            unsafe { waveInAddBuffer(self.handle, &mut b.0, std::mem::size_of::<WAVEHDR>() as u32) };
            self.next = (self.next + 1) % self.buffers.len();
        }
        out
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        use windows::Win32::Media::Audio::*;
        unsafe {
            waveInReset(self.handle);
            for b in &mut self.buffers {
                waveInUnprepareHeader(self.handle, &mut b.0, std::mem::size_of::<WAVEHDR>() as u32);
            }
            waveInClose(self.handle);
        }
    }
}
