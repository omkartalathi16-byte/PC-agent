//! Speech to text on this PC, using OpenAI's Whisper model through candle
//! (pure Rust). No audio leaves the machine.

use std::path::Path;

use candle_core::{Device, IndexOp, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::whisper::{self as w, audio, model::Whisper, Config};

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub struct Stt {
    model: Whisper,
    config: Config,
    filters: Vec<f32>,
    words: Vec<Vec<u8>>,
    start: Vec<u32>,
    end: u32,
    device: Device,
}

impl Stt {
    /// `dir` holds config.json, tokenizer.json and model.safetensors.
    pub fn load(dir: &Path) -> Res<Stt> {
        let read = |name: &str| std::fs::read(dir.join(name)).map_err(|e| format!("{}: {e}", dir.join(name).display()));
        let device = Device::Cpu;
        let config: Config = serde_json::from_slice(&read("config.json")?)?;
        let vb = VarBuilder::from_buffered_safetensors(read("model.safetensors")?, w::DTYPE, &device)?;
        let model = Whisper::load(&vb, config.clone())?;
        let (words, special) = vocabulary(&read("tokenizer.json")?)?;
        let id = |name: &str| special.iter().find(|(n, _)| n == name).map(|(_, i)| *i);
        let need = |name: &str| id(name).ok_or(format!("tokenizer.json has no {name}"));
        let mut start = vec![need(w::SOT_TOKEN)?];
        if config.vocab_size > 51864 {
            // Multilingual models must be told the language and the task.
            let lang = std::env::var("VOICE_LANG").unwrap_or_else(|_| "en".into());
            start.push(need(&format!("<|{lang}|>"))?);
            start.push(need(w::TRANSCRIBE_TOKEN)?);
        }
        start.push(need(w::NO_TIMESTAMPS_TOKEN)?);
        Ok(Stt { filters: mel_filters(config.num_mel_bins), end: need(w::EOT_TOKEN)?, model, config, words, start, device })
    }

    /// Text of one utterance, 16 kHz mono samples between -1 and 1.
    pub fn transcribe(&mut self, samples: &[f32]) -> Res<String> {
        let samples = &samples[..samples.len().min(w::N_SAMPLES)];
        let mel = audio::pcm_to_mel(&self.config, samples, &self.filters);
        let bins = self.config.num_mel_bins;
        let mel = Tensor::from_vec(mel.clone(), (1, bins, mel.len() / bins), &self.device)?;
        // Whisper expects 30 seconds. Giving it the speech plus a little
        // silence instead is several times faster for short commands.
        let frames = (samples.len() / w::HOP_LENGTH + 150).next_multiple_of(50).clamp(400, w::N_FRAMES);
        let mel = mel.narrow(2, 0, frames)?;
        self.model.reset_kv_cache();
        let sound = self.model.encoder.forward(&mel, true)?;

        let mut tokens = self.start.clone();
        let limit = (samples.len() / w::SAMPLE_RATE + 1) * 8 + 12; // nobody speaks faster than this
        for i in 0..limit.min(self.config.max_target_positions / 2) {
            let input = Tensor::new(tokens.as_slice(), &self.device)?.unsqueeze(0)?;
            let out = self.model.decoder.forward(&input, &sound, i == 0)?;
            let last = out.dim(1)? - 1;
            let mut scores = self.model.decoder.final_linear(&out.i((.., last.., ..))?)?.i((0, 0))?.to_vec1::<f32>()?;
            for t in &self.config.suppress_tokens {
                if let Some(s) = scores.get_mut(*t as usize) {
                    *s = f32::NEG_INFINITY;
                }
            }
            for (t, s) in scores.iter_mut().enumerate() {
                if t as u32 > self.end || (i == 0 && t as u32 == self.end) && samples.len() > w::SAMPLE_RATE * 2 {
                    *s = f32::NEG_INFINITY; // no timestamps or control tokens in the text
                }
            }
            let next = scores.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).map(|(t, _)| t as u32).unwrap_or(self.end);
            if next == self.end {
                break;
            }
            tokens.push(next);
            if let Some(extra) = repeated(&tokens[self.start.len()..]) {
                tokens.truncate(tokens.len() - extra);
                break;
            }
        }
        let bytes: Vec<u8> = tokens[self.start.len()..].iter().filter_map(|t| self.words.get(*t as usize)).flatten().copied().collect();
        Ok(String::from_utf8_lossy(&bytes).trim().to_string())
    }
}

/// Whisper sometimes says a sentence twice, or loops on noise. Returns how many
/// tokens at the end are such an echo. Short words may repeat ("no, no").
fn repeated(t: &[u32]) -> Option<usize> {
    let n = t.len();
    (4..=n / 2).find(|k| t[n - k..] == t[n - 2 * k..n - k]).or_else(|| {
        (1..4).find(|k| n >= k * 5 && t[n - k * 5..].chunks(*k).all(|c| c == &t[n - k..])).map(|k| k * 4)
    })
}

type Vocabulary = (Vec<Vec<u8>>, Vec<(String, u32)>);

/// Token number to bytes. Whisper only needs decoding, which is a table lookup.
fn vocabulary(json: &[u8]) -> Res<Vocabulary> {
    let doc: serde_json::Value = serde_json::from_slice(json)?;
    // GPT-2 stores each byte as a printable character; undo that mapping.
    let mut byte_of = std::collections::HashMap::new();
    let mut extra = 256u32;
    for b in 0..=255u32 {
        let printable = matches!(b, 33..=126 | 161..=172 | 174..=255);
        let c = if printable { b } else { extra += 1; extra - 1 };
        byte_of.insert(char::from_u32(c).unwrap_or(' '), b as u8);
    }
    let mut words = Vec::new();
    for (token, id) in doc["model"]["vocab"].as_object().ok_or("tokenizer.json has no vocabulary")? {
        let id = id.as_u64().unwrap_or(0) as usize;
        if words.len() <= id {
            words.resize(id + 1, Vec::new());
        }
        words[id] = token.chars().filter_map(|c| byte_of.get(&c).copied()).collect();
    }
    let special = doc["added_tokens"]
        .as_array()
        .map(|a| a.iter().filter_map(|t| Some((t["content"].as_str()?.to_string(), t["id"].as_u64()? as u32))).collect())
        .unwrap_or_default();
    Ok((words, special))
}

/// The mel filter bank Whisper was trained with (Slaney scale and norm).
fn mel_filters(bins: usize) -> Vec<f32> {
    let to_hz = |m: f64| if m < 15.0 { m * 200.0 / 3.0 } else { 1000.0 * ((m - 15.0) * (6.4f64.ln() / 27.0)).exp() };
    let top = 15.0 + (8.0f64).ln() / (6.4f64.ln() / 27.0); // 8000 Hz
    let points: Vec<f64> = (0..bins + 2).map(|i| to_hz(top * i as f64 / (bins + 1) as f64)).collect();
    let width = w::N_FFT / 2 + 1;
    let mut out = vec![0f32; bins * width];
    for m in 0..bins {
        let (lo, mid, hi) = (points[m], points[m + 1], points[m + 2]);
        for f in 0..width {
            let hz = f as f64 * w::SAMPLE_RATE as f64 / w::N_FFT as f64;
            let v = ((hz - lo) / (mid - lo)).min((hi - hz) / (hi - mid)).max(0.0);
            out[m * width + f] = (v * 2.0 / (hi - lo)) as f32;
        }
    }
    out
}
