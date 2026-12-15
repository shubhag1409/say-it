//! Native WASAPI/cpal capture, 48 kHz RNNoise neural denoising, anti-aliased resampling,
//! sample-accurate 14x hangover-protected AGC, and visualizer DSP.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use nnnoiseless::DenoiseState;
use std::f32::consts::PI;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

const NUM_VIS_BARS: usize = 10;
const RNNOISE_RATE: u32 = 48_000;
const I16_SCALE: f32 = 32_768.0;

pub fn list_input_device_names() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devs) = host.input_devices() else {
        return Vec::new();
    };
    devs.filter_map(|d| d.name().ok()).collect()
}

/// First-order low-pass or high-pass IIR filter.
pub struct BiquadSimple {
    alpha: f32,
    prev_x: f32,
    prev_y: f32,
    high_pass: bool,
}

impl BiquadSimple {
    pub fn high_pass(sample_rate: u32, cutoff_hz: f32) -> Self {
        let dt = 1.0 / (sample_rate.max(8000) as f32);
        let rc = 1.0 / (2.0 * PI * cutoff_hz.max(20.0));
        let alpha = rc / (rc + dt);
        Self {
            alpha,
            prev_x: 0.0,
            prev_y: 0.0,
            high_pass: true,
        }
    }

    pub fn low_pass(sample_rate: u32, cutoff_hz: f32) -> Self {
        let dt = 1.0 / (sample_rate.max(8000) as f32);
        let rc = 1.0 / (2.0 * PI * cutoff_hz.max(100.0));
        let alpha = dt / (rc + dt);
        Self {
            alpha,
            prev_x: 0.0,
            prev_y: 0.0,
            high_pass: false,
        }
    }

    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        if self.high_pass {
            for x in samples.iter_mut() {
                let y = self.alpha * (self.prev_y + *x - self.prev_x);
                self.prev_x = *x;
                self.prev_y = y;
                *x = y;
            }
        } else {
            for x in samples.iter_mut() {
                let y = self.prev_y + self.alpha * (*x - self.prev_y);
                self.prev_y = y;
                *x = y;
            }
        }
    }

    pub fn process_sample(&mut self, x: f32) -> f32 {
        if self.high_pass {
            let y = self.alpha * (self.prev_y + x - self.prev_x);
            self.prev_x = x;
            self.prev_y = y;
            y
        } else {
            let y = self.prev_y + self.alpha * (x - self.prev_y);
            self.prev_y = y;
            y
        }
    }
}

pub type HighPassFilter = BiquadSimple;

/// Resamples audio cleanly, applying two-stage anti-aliasing low-pass before decimation (for one-shot buffers).
pub fn resample_linear(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if src_rate == dst_rate || input.is_empty() {
        return input.to_vec();
    }

    let mut filtered;
    let src: &[f32] = if dst_rate < src_rate {
        filtered = input.to_vec();
        let cutoff = (dst_rate as f32 * 0.44).max(1000.0);
        let mut lpf1 = BiquadSimple::low_pass(src_rate, cutoff);
        let mut lpf2 = BiquadSimple::low_pass(src_rate, cutoff);
        lpf1.process_in_place(&mut filtered);
        lpf2.process_in_place(&mut filtered);
        &filtered
    } else {
        input
    };

    resample_linear_raw(src, src_rate, dst_rate)
}

fn resample_linear_raw(src: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if src_rate == dst_rate || src.is_empty() {
        return src.to_vec();
    }
    let ratio = dst_rate as f64 / src_rate as f64;
    let out_len = ((src.len() as f64) * ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    let last = src.len() - 1;
    let upsampling = dst_rate > src_rate && src.len() >= 4;
    for i in 0..out_len {
        let pos = (i as f64) / ratio;
        let idx = (pos.floor() as usize).min(last);
        let t = (pos - idx as f64) as f32;
        if upsampling {
            // 4-point Catmull-Rom cubic reduces upsampling imaging into 48 kHz RNNoise vs linear.
            let p0 = src[idx.saturating_sub(1)];
            let p1 = src[idx];
            let p2 = src[(idx + 1).min(last)];
            let p3 = src[(idx + 2).min(last)];
            let t2 = t * t;
            let t3 = t2 * t;
            let val = 0.5
                * ((2.0 * p1)
                    + (-p0 + p2) * t
                    + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
                    + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3);
            out.push(val.clamp(-1.0, 1.0));
        } else {
            let next = (idx + 1).min(last);
            out.push(src[idx] * (1.0 - t) + src[next] * t);
        }
    }
    out
}

/// Persisted acoustic adaptation state so AGC starts primed on low voices across dictations.
#[derive(Debug, Clone, Copy)]
pub struct PersistentMicCalibration {
    pub noise_rms: f32,
    pub initial_gain: f32,
    pub gain_bias: f32,
}

impl Default for PersistentMicCalibration {
    fn default() -> Self {
        Self {
            noise_rms: 0.0005,
            initial_gain: 2.2,
            gain_bias: 0.0,
        }
    }
}

/// Real-time 48 kHz RNNoise neural denoiser (embedded weights, ~200 KB) with stateful
/// pre-conditioning and continuous anti-aliased 3:1 (480 -> 160) decimation.
pub struct RnNoiseFrontend {
    state: Box<DenoiseState<'static>>,
    pending_48k: Vec<f32>,
    fade_samples_done: usize,
    pre_scale: f32,
    lpf1: BiquadSimple,
    lpf2: BiquadSimple,
    decim_phase: usize,
}

impl RnNoiseFrontend {
    pub fn new() -> Self {
        Self {
            state: DenoiseState::new(),
            pending_48k: Vec::with_capacity(DenoiseState::FRAME_SIZE * 2),
            fade_samples_done: 0,
            pre_scale: 3.5,
            lpf1: BiquadSimple::low_pass(RNNOISE_RATE, 7040.0),
            lpf2: BiquadSimple::low_pass(RNNOISE_RATE, 7040.0),
            decim_phase: 0,
        }
    }

    /// Continuously low-pass filters and decimates 48 kHz samples to 16 kHz (3:1) without chunk boundary resets.
    fn filter_and_decimate_48k_to_16k(&mut self, samples_48k: &[f32]) -> Vec<f32> {
        let mut out = Vec::with_capacity(samples_48k.len() / 3 + 1);
        for &s in samples_48k {
            let f1 = self.lpf1.process_sample(s);
            let f2 = self.lpf2.process_sample(f1);
            if self.decim_phase == 0 {
                out.push(f2);
            }
            self.decim_phase = (self.decim_phase + 1) % 3;
        }
        out
    }

    /// Feeds arbitrary-rate mono PCM (`-1.0..1.0`), returns denoised 16 kHz audio and peak neural speech prob.
    pub fn process_to_16k(&mut self, mono: &[f32], src_rate: u32) -> (Vec<f32>, Option<f32>) {
        if mono.is_empty() {
            return (Vec::new(), None);
        }
        let pcm48 = if src_rate == RNNOISE_RATE {
            mono.to_vec()
        } else {
            resample_linear_raw(mono, src_rate, RNNOISE_RATE)
        };

        // Store unscaled 48 kHz samples so cross-chunk pending samples never see mismatched pre/inv scales.
        self.pending_48k.extend_from_slice(&pcm48);

        let mut denoised_48k = Vec::with_capacity(self.pending_48k.len());
        let mut in_frame = [0.0f32; DenoiseState::FRAME_SIZE];
        let mut out_frame = [0.0f32; DenoiseState::FRAME_SIZE];
        let mut peak_vad: Option<f32> = None;

        let full_frames = self.pending_48k.len() / DenoiseState::FRAME_SIZE;
        let consumed = full_frames * DenoiseState::FRAME_SIZE;
        for frame in self.pending_48k[..consumed].chunks_exact(DenoiseState::FRAME_SIZE) {
            let frame_rms = (frame.iter().map(|v| v * v).sum::<f32>() / frame.len() as f32).sqrt();
            if frame_rms > 0.0005 {
                let desired_pre = (0.04 / frame_rms).clamp(1.0, 6.0);
                self.pre_scale = self.pre_scale * 0.85 + desired_pre * 0.15;
            }
            let pre = self.pre_scale;
            let inv_scale = 1.0 / (I16_SCALE * pre);
            for (dst, &src) in in_frame.iter_mut().zip(frame.iter()) {
                *dst = (src * pre * I16_SCALE).clamp(-32767.0, 32767.0);
            }
            let vad = self.state.process_frame(&mut out_frame, &in_frame);
            peak_vad = Some(peak_vad.map_or(vad, |p| p.max(vad)));

            for sample in out_frame {
                let ramp = if self.fade_samples_done < DenoiseState::FRAME_SIZE {
                    let r = self.fade_samples_done as f32 / DenoiseState::FRAME_SIZE as f32;
                    self.fade_samples_done += 1;
                    r
                } else {
                    1.0
                };
                denoised_48k.push((sample * inv_scale) * ramp);
            }
        }
        if consumed > 0 {
            self.pending_48k.drain(..consumed);
        }

        let out_16k = self.filter_and_decimate_48k_to_16k(&denoised_48k);
        (out_16k, peak_vad)
    }

    /// Flushes remaining partial (< 10 ms) samples cleanly at end of dictation.
    pub fn flush_to_16k(&mut self) -> (Vec<f32>, Option<f32>) {
        if self.pending_48k.is_empty() {
            return (Vec::new(), None);
        }
        let valid = self.pending_48k.len();
        let pre = self.pre_scale;
        let inv_scale = 1.0 / (I16_SCALE * pre);
        let mut in_frame = [0.0f32; DenoiseState::FRAME_SIZE];
        for (dst, &src) in in_frame.iter_mut().zip(self.pending_48k.iter()) {
            *dst = (src * pre * I16_SCALE).clamp(-32767.0, 32767.0);
        }
        let mut out_frame = [0.0f32; DenoiseState::FRAME_SIZE];
        let vad = self.state.process_frame(&mut out_frame, &in_frame);
        self.pending_48k.clear();
        let trimmed: Vec<f32> = out_frame[..valid].iter().map(|s| s * inv_scale).collect();
        (self.filter_and_decimate_48k_to_16k(&trimmed), Some(vad))
    }
}

/// Sample-accurate, hangover-protected AGC with voice-band filtering & soft-knee boost up to 14x.
pub struct HangoverAgc {
    sample_rate: u32,
    hpf: BiquadSimple,
    band_hp: BiquadSimple,
    band_lp: BiquadSimple,
    noise_rms: f32,
    gain: f32,
    hangover_samples: usize,
    max_hangover_samples: usize,
    target_rms: f32,
    max_gain: f32,
    pub voiced_samples: usize,
    pub voiced_vad_frames: u32,
    pub max_speech_rms: f32,
    pub max_gain_applied: f32,
}

impl HangoverAgc {
    pub fn new(sample_rate: u32) -> Self {
        Self::with_calibration(sample_rate, PersistentMicCalibration::default())
    }

    pub fn with_calibration(sample_rate: u32, cal: PersistentMicCalibration) -> Self {
        let sr = sample_rate.max(8000);
        Self {
            sample_rate: sr,
            hpf: BiquadSimple::high_pass(sr, 85.0),
            band_hp: BiquadSimple::high_pass(sr, 260.0),
            band_lp: BiquadSimple::low_pass(sr, 3600.0),
            noise_rms: cal.noise_rms.clamp(0.00015, 0.004),
            gain: (cal.initial_gain + cal.gain_bias * 2.0).clamp(1.0, 6.0),
            hangover_samples: 0,
            max_hangover_samples: (sr as usize * 600) / 1000, // Exact 600 ms regardless of chunk size
            target_rms: (0.14 + cal.gain_bias * 0.05).clamp(0.11, 0.18),
            max_gain: 14.0,
            voiced_samples: 0,
            voiced_vad_frames: 0,
            max_speech_rms: 0.0,
            max_gain_applied: 1.0,
        }
    }

    pub fn calibration_snapshot(&self) -> PersistentMicCalibration {
        PersistentMicCalibration {
            noise_rms: self.noise_rms.clamp(0.00015, 0.003),
            initial_gain: if self.voiced_samples > 0 {
                self.gain.clamp(1.2, 5.0)
            } else {
                2.0
            },
            gain_bias: 0.0,
        }
    }

    pub fn process_chunk(&mut self, raw: &[f32]) -> Vec<f32> {
        self.process_chunk_with_vad(raw, None)
    }

    pub fn process_chunk_with_vad(&mut self, raw: &[f32], rnnoise_vad: Option<f32>) -> Vec<f32> {
        if raw.is_empty() {
            return Vec::new();
        }
        let mut buf = raw.to_vec();
        self.hpf.process_in_place(&mut buf);

        let sum_sq: f32 = buf.iter().map(|v| v * v).sum();
        let rms = (sum_sq / buf.len() as f32).sqrt();

        // Compute voice-formant band RMS (260 Hz - 3.6 kHz) so stationary low/high hiss doesn't trigger gain
        let mut voice_sq = 0.0f32;
        for &s in &buf {
            let bp = self.band_lp.process_sample(self.band_hp.process_sample(s));
            voice_sq += bp * bp;
        }
        let voice_rms = (voice_sq / buf.len() as f32).sqrt();

        let snr_gate = (self.noise_rms * 1.65).max(0.0012);
        let voice_gate = (self.noise_rms * 1.25).max(0.0008);
        let vad_ok = rnnoise_vad.unwrap_or(1.0) >= 0.20;
        let strong_neural_vad = rnnoise_vad.is_some_and(|v| v >= 0.55) && voice_rms > 0.00045;

        let is_speech = ((rms > snr_gate && voice_rms > voice_gate) && vad_ok) || strong_neural_vad;

        if is_speech {
            self.hangover_samples = self.max_hangover_samples;
            self.voiced_samples = self.voiced_samples.saturating_add(buf.len());
            if rnnoise_vad.is_some_and(|v| v >= 0.35) {
                self.voiced_vad_frames = self.voiced_vad_frames.saturating_add(1);
            }
            if rms > self.max_speech_rms {
                self.max_speech_rms = rms;
            }
            let effective_rms = rms.max(voice_rms).max(1e-5);
            let desired = (self.target_rms / effective_rms).clamp(1.0, self.max_gain);
            // Fast attack for quiet words (~0.62 weight), smooth release
            let alpha = if desired > self.gain { 0.62 } else { 0.30 };
            self.gain = self.gain * (1.0 - alpha) + desired * alpha;
            if self.gain > self.max_gain_applied {
                self.max_gain_applied = self.gain;
            }
        } else if self.hangover_samples > 0 {
            self.hangover_samples = self.hangover_samples.saturating_sub(buf.len());
        } else {
            // Silent interval: adapt noise floor downward more readily than upward
            let rate = if rms < self.noise_rms { 0.14 } else { 0.05 };
            self.noise_rms = self.noise_rms * (1.0 - rate) + rms * rate;
            self.gain = self.gain * 0.84 + 1.0 * 0.16;
        }

        // Soft limiter prevents harsh clipping while pushing soft syllables firmly into Moonshine's range
        let g = self.gain;
        for v in &mut buf {
            let scaled = *v * g;
            *v = (scaled * 1.05).tanh() * 0.95;
        }
        let _ = self.sample_rate;
        buf
    }

    pub fn has_sustained_speech(&self) -> bool {
        let min_samples = (self.sample_rate as usize * 90) / 1000; // >= 90 ms total voiced speech
        let acoustic_ok =
            self.voiced_samples >= min_samples && self.max_speech_rms > (self.noise_rms * 1.45).max(0.0011);
        acoustic_ok || (self.voiced_vad_frames >= 3 && self.voiced_samples >= min_samples)
    }
}

/// Complete low-voice conditioning pipeline: 48 kHz RNNoise -> anti-aliased 16 kHz -> 14x Hangover AGC.
pub struct VoiceFrontendPipeline {
    denoiser: RnNoiseFrontend,
    pub agc: HangoverAgc,
}

impl VoiceFrontendPipeline {
    pub fn new(cal: PersistentMicCalibration) -> Self {
        Self {
            denoiser: RnNoiseFrontend::new(),
            agc: HangoverAgc::with_calibration(16_000, cal),
        }
    }

    /// Returns `(agc_conditioned_16k, clean_pre_agc_16k)` so non-streaming fallback avoids double clipping.
    pub fn process_chunk_with_clean(&mut self, mono: &[f32], src_rate: u32) -> (Vec<f32>, Vec<f32>) {
        let (clean_16k, vad_prob) = self.denoiser.process_to_16k(mono, src_rate);
        if clean_16k.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let conditioned = self.agc.process_chunk_with_vad(&clean_16k, vad_prob);
        (conditioned, clean_16k)
    }

    pub fn process_chunk(&mut self, mono: &[f32], src_rate: u32) -> Vec<f32> {
        self.process_chunk_with_clean(mono, src_rate).0
    }

    pub fn flush_with_clean(&mut self) -> (Vec<f32>, Vec<f32>) {
        let (clean_16k, vad_prob) = self.denoiser.flush_to_16k();
        if clean_16k.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let conditioned = self.agc.process_chunk_with_vad(&clean_16k, vad_prob);
        (conditioned, clean_16k)
    }

    pub fn flush(&mut self) -> Vec<f32> {
        self.flush_with_clean().0
    }
}

/// Normalizes quiet 16 kHz fallback audio smoothly for non-streaming second pass when quiet words dropped.
pub fn normalize_quiet_utterance(samples_16k: &[f32], target_rms: f32) -> Vec<f32> {
    if samples_16k.is_empty() {
        return Vec::new();
    }
    let mean_sq = samples_16k.iter().map(|v| v * v).sum::<f32>() / samples_16k.len() as f32;
    let rms = mean_sq.sqrt();
    if rms < 0.0008 {
        return samples_16k.to_vec();
    }
    let scale = (target_rms / rms).clamp(1.0, 6.0);
    samples_16k
        .iter()
        .map(|v| (*v * scale * 1.05).tanh() * 0.95)
        .collect()
}

/// Compute 10 responsive normalized energy bars (0.0..1.0) for the bottom pill waveform.
pub fn compute_visualizer_bars(chunk: &[f32]) -> [f32; NUM_VIS_BARS] {
    if chunk.len() < 32 {
        return [0.0; NUM_VIS_BARS];
    }
    let sum_sq: f32 = chunk.iter().map(|v| v * v).sum();
    let rms = (sum_sq / chunk.len() as f32).sqrt();
    let energy = (((1.0 + rms * 135.0).ln() / (1.0f32 + 135.0).ln()).powf(0.62) * 1.42).clamp(0.0, 1.0);
    if energy < 0.12 {
        return [0.0; NUM_VIS_BARS];
    }

    let mut bars = [0.0f32; NUM_VIS_BARS];
    let step = (chunk.len() / NUM_VIS_BARS).max(1);
    for (i, bar) in bars.iter_mut().enumerate() {
        let start = (i * step).min(chunk.len() - 1);
        let end = ((i + 1) * step).min(chunk.len());
        let sub = &chunk[start..end];
        let sub_rms = (sub.iter().map(|v| v * v).sum::<f32>() / sub.len().max(1) as f32).sqrt();
        let local = (((1.0 + sub_rms * 145.0).ln() / (1.0f32 + 145.0).ln()).powf(0.60) * 1.32).clamp(0.0, 1.0);
        *bar = (local * 0.45 + energy * 0.65).clamp(0.16, 1.0);
    }
    bars
}

fn downmix_to_mono_f32(data: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return data.to_vec();
    }
    data.chunks_exact(channels)
        .map(|frame| frame.iter().sum::<f32>() / channels as f32)
        .collect()
}

fn downmix_to_mono_i16(data: &[i16], channels: usize) -> Vec<f32> {
    let ch = channels.max(1);
    let denom = (ch as f32) * 32768.0;
    data.chunks_exact(ch)
        .map(|frame| frame.iter().map(|&v| v as f32).sum::<f32>() / denom)
        .collect()
}

fn downmix_to_mono_u16(data: &[u16], channels: usize) -> Vec<f32> {
    let ch = channels.max(1);
    let denom = (ch as f32) * 32768.0;
    data.chunks_exact(ch)
        .map(|frame| frame.iter().map(|&v| v as f32 - 32768.0).sum::<f32>() / denom)
        .collect()
}

pub const SYSTEM_DEFAULT_MIC_TOKEN: &str = "__system_default__";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicKind {
    Bluetooth,
    WiredHeadset,
    ExternalMic,
    LaptopBuiltIn,
    VirtualLoopback,
}

pub fn classify_mic_device(name: &str) -> MicKind {
    let low = name.to_lowercase();
    if [
        "stereo mix",
        "loopback",
        "what u hear",
        "cable output",
        "voicemeeter",
        "wave out",
        "virtual audio",
    ]
    .iter()
    .any(|kw| low.contains(kw))
    {
        return MicKind::VirtualLoopback;
    }

    let looks_built_in = [
        "microphone array",
        "internal microphone",
        "digital microphones",
        "built-in",
    ]
    .iter()
    .any(|kw| low.contains(kw));

    if !looks_built_in
        && [
            "hands-free",
            "bthhf",
            "bluetooth",
            "airpods",
            "galaxy buds",
            "oneplus buds",
            "pixel buds",
            "nothing ear",
            "earbuds",
            "tws",
            "bose",
            "jabra",
            "sony wh",
            "sony wf",
            "wh-1000",
            "wf-1000",
            "realme buds",
            "soundcore",
            "boat ",
            "jbl ",
        ]
        .iter()
        .any(|kw| low.contains(kw))
    {
        return MicKind::Bluetooth;
    }

    if !looks_built_in
        && [
            "headset",
            "headphone",
            "earphone",
            "usb",
            "external",
            "boom",
            "logitech",
            "hyperx",
            "razer",
            "yeti",
            "shure",
            "rode",
            "fifine",
        ]
        .iter()
        .any(|kw| low.contains(kw))
    {
        return MicKind::WiredHeadset;
    }

    if looks_built_in {
        return MicKind::LaptopBuiltIn;
    }
    MicKind::ExternalMic
}

pub fn auto_priority_score(name: &str) -> i32 {
    match classify_mic_device(name) {
        MicKind::Bluetooth => 300,
        MicKind::WiredHeadset => 200,
        MicKind::ExternalMic => 150,
        MicKind::LaptopBuiltIn => 100,
        MicKind::VirtualLoopback => -100,
    }
}

pub fn pick_best_auto_device_name<'a>(
    names: &'a [String],
    default_name: Option<&'a str>,
) -> Option<&'a str> {
    names
        .iter()
        .filter(|n| auto_priority_score(n) >= 0)
        .max_by_key(|n| {
            let score = auto_priority_score(n);
            let is_def = if default_name == Some(n.as_str()) { 1 } else { 0 };
            (score, is_def)
        })
        .map(|s| s.as_str())
}

pub enum AudioStreamEvent {
    Samples(Vec<f32>),
    StreamError(String),
    Ended,
}

#[derive(Debug, Clone)]
pub struct CaptureSessionInfo {
    pub sample_rate: u32,
    pub device_name: String,
    pub kind: MicKind,
}

pub struct AudioCapture {
    stream: Option<Stream>,
    active_rate: u32,
    chunk_tx: Option<Sender<AudioStreamEvent>>,
    voiced_flag: Arc<Mutex<bool>>,
}

impl AudioCapture {
    pub fn new() -> Self {
        Self {
            stream: None,
            active_rate: 16000,
            chunk_tx: None,
            voiced_flag: Arc::new(Mutex::new(false)),
        }
    }

    pub fn active_sample_rate(&self) -> u32 {
        self.active_rate
    }

    pub fn start(
        &mut self,
        preferred_device: Option<&str>,
    ) -> Result<(CaptureSessionInfo, Receiver<AudioStreamEvent>), String> {
        self.stop(0);

        let host = cpal::default_host();
        let default_name = host.default_input_device().and_then(|d| d.name().ok());

        let mut candidates: Vec<(cpal::Device, String)> = Vec::new();
        if let Ok(devs) = host.input_devices() {
            for dev in devs {
                let name = dev.name().unwrap_or_else(|_| "Microphone".to_string());
                candidates.push((dev, name));
            }
        }

        if preferred_device == Some(SYSTEM_DEFAULT_MIC_TOKEN) {
            if let Some(def) = host.default_input_device() {
                let name = def.name().unwrap_or_else(|_| "System Default Microphone".to_string());
                if let Ok(ok) = self.open_device_stream(&def, &name) {
                    return Ok(ok);
                }
            }
        } else if let Some(wanted) = preferred_device {
            if let Some((dev, name)) = candidates.iter().find(|(_, n)| n == wanted) {
                if let Ok(ok) = self.open_device_stream(dev, name) {
                    return Ok(ok);
                }
            }
        }

        // Auto mode (None) or unplugged fallback: Bluetooth -> Wired Headset -> External -> Laptop Built-In
        candidates.sort_by(|( _, a), (_, b)| {
            let sa = auto_priority_score(a);
            let sb = auto_priority_score(b);
            let da = i32::from(default_name.as_deref() == Some(a.as_str()));
            let db = i32::from(default_name.as_deref() == Some(b.as_str()));
            sb.cmp(&sa).then_with(|| db.cmp(&da))
        });

        for (dev, name) in &candidates {
            if auto_priority_score(name) < 0 {
                continue;
            }
            if let Ok(ok) = self.open_device_stream(dev, name) {
                return Ok(ok);
            }
        }

        if let Some(def) = host.default_input_device() {
            let name = def.name().unwrap_or_else(|_| "Default Microphone".to_string());
            return self.open_device_stream(&def, &name);
        }
        Err("No microphone input device found".to_string())
    }

    pub fn start_fallback_non_bluetooth(
        &mut self,
    ) -> Result<(CaptureSessionInfo, Receiver<AudioStreamEvent>), String> {
        self.stop(0);
        let host = cpal::default_host();
        let mut candidates: Vec<(cpal::Device, String)> = Vec::new();
        if let Ok(devs) = host.input_devices() {
            for dev in devs {
                let name = dev.name().unwrap_or_else(|_| "Microphone".to_string());
                let kind = classify_mic_device(&name);
                if kind != MicKind::Bluetooth && kind != MicKind::VirtualLoopback {
                    candidates.push((dev, name));
                }
            }
        }
        candidates.sort_by_key(|(_, n)| match classify_mic_device(n) {
            MicKind::WiredHeadset => 0,
            MicKind::LaptopBuiltIn => 1,
            _ => 2,
        });
        for (dev, name) in &candidates {
            if let Ok(ok) = self.open_device_stream(dev, name) {
                return Ok(ok);
            }
        }
        if let Some(def) = host.default_input_device() {
            let name = def.name().unwrap_or_else(|_| "Default Microphone".to_string());
            return self.open_device_stream(&def, &name);
        }
        Err("No fallback microphone available".to_string())
    }

    fn open_device_stream(
        &mut self,
        device: &cpal::Device,
        device_name: &str,
    ) -> Result<(CaptureSessionInfo, Receiver<AudioStreamEvent>), String> {
        let supported = device
            .default_input_config()
            .map_err(|e| format!("Mic config error: {e}"))?;
        let sample_rate = supported.sample_rate().0;
        let channels = supported.channels() as usize;
        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();

        let (tx, rx) = mpsc::channel::<AudioStreamEvent>();
        self.chunk_tx = Some(tx.clone());
        self.active_rate = sample_rate;
        if let Ok(mut g) = self.voiced_flag.lock() {
            *g = true;
        }
        let voiced_flag = Arc::clone(&self.voiced_flag);

        let tx_err = tx.clone();
        let err_fn = move |err: cpal::StreamError| {
            let _ = tx_err.send(AudioStreamEvent::StreamError(err.to_string()));
        };

        let tx_c = tx.clone();
        let stream = match sample_format {
            SampleFormat::F32 => device.build_input_stream(
                &config,
                move |data: &[f32], _| {
                    if !*voiced_flag.lock().unwrap() {
                        return;
                    }
                    let _ = tx_c.send(AudioStreamEvent::Samples(downmix_to_mono_f32(data, channels)));
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => device.build_input_stream(
                &config,
                move |data: &[i16], _| {
                    if !*voiced_flag.lock().unwrap() {
                        return;
                    }
                    let _ = tx_c.send(AudioStreamEvent::Samples(downmix_to_mono_i16(data, channels)));
                },
                err_fn,
                None,
            ),
            SampleFormat::U16 => device.build_input_stream(
                &config,
                move |data: &[u16], _| {
                    if !*voiced_flag.lock().unwrap() {
                        return;
                    }
                    let _ = tx_c.send(AudioStreamEvent::Samples(downmix_to_mono_u16(data, channels)));
                },
                err_fn,
                None,
            ),
            _ => return Err("Unsupported microphone sample format".to_string()),
        }
        .map_err(|e| format!("Failed opening microphone stream: {e}"))?;

        stream
            .play()
            .map_err(|e| format!("Failed starting microphone stream: {e}"))?;
        self.stream = Some(stream);
        let info = CaptureSessionInfo {
            sample_rate,
            device_name: device_name.to_string(),
            kind: classify_mic_device(device_name),
        };
        Ok((info, rx))
    }

    pub fn stop(&mut self, tail_ms: u64) {
        if tail_ms > 0 && self.stream.is_some() {
            thread::sleep(Duration::from_millis(tail_ms));
        }
        if let Ok(mut g) = self.voiced_flag.lock() {
            *g = false;
        }
        if let Some(s) = self.stream.take() {
            drop(s);
        }
        if let Some(tx) = self.chunk_tx.take() {
            let _ = tx.send(AudioStreamEvent::Ended);
        }
    }
}

/// Synthesizes a short, soft marimba-like PCM WAV cue (~115 ms, 24 kHz mono, ~5.5 KB)
/// played on both dictation start and end without external asset files or extra steady RAM.
pub fn build_chime_wav_bytes() -> Vec<u8> {
    const SAMPLE_RATE: u32 = 24_000;
    const DURATION_MS: u32 = 115;
    const NUM_SAMPLES: usize = (SAMPLE_RATE as usize * DURATION_MS as usize) / 1000;
    let data_bytes = (NUM_SAMPLES * 2) as u32;
    let riff_size = 36 + data_bytes;

    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // Mono
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // Byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // Block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // Bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());

    let attack_samples = (SAMPLE_RATE as usize * 4) / 1000;
    for i in 0..NUM_SAMPLES {
        let t = i as f32 / SAMPLE_RATE as f32;
        let attack = if i < attack_samples {
            0.5 * (1.0 - (PI * i as f32 / attack_samples as f32).cos())
        } else {
            1.0
        };
        let decay = (-t * 28.0).exp();
        // Gentle D5 fundamental + soft D6 harmonic tap
        let tone = (2.0 * PI * 587.33 * t).sin() + 0.25 * (2.0 * PI * 1174.66 * t).sin();
        let sample = (tone * attack * decay * 0.16 * 32767.0).clamp(-32767.0, 32767.0) as i16;
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

static CUE_WAV: OnceLock<Vec<u8>> = OnceLock::new();

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn PlaySoundW(psz_sound: *const u16, hmod: *mut std::ffi::c_void, fdw_sound: u32) -> i32;
}

/// Non-blocking playback of the dictation start/stop cue sound.
pub fn play_dictation_cue() {
    #[cfg(windows)]
    {
        const SND_ASYNC: u32 = 0x0001;
        const SND_NODEFAULT: u32 = 0x0002;
        const SND_MEMORY: u32 = 0x0004;
        let wav = CUE_WAV.get_or_init(build_chime_wav_bytes);
        unsafe {
            let _ = PlaySoundW(
                wav.as_ptr() as *const u16,
                std::ptr::null_mut(),
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
        }
    }
}
