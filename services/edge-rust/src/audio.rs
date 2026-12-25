use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use tokio::sync::mpsc;

use crate::vad::VAD_FRAME_SAMPLES;

pub const TARGET_SAMPLE_RATE: u32 = 16_000;

/// Downmixes multi-channel f32 audio and resamples linearly to 16 kHz mono f32.
pub fn resample_to_16k_mono_f32(samples: &[f32], channels: usize, in_rate: u32) -> Vec<f32> {
    let ch = channels.max(1);
    let frames = samples.len() / ch;
    if frames == 0 || in_rate == 0 {
        return Vec::new();
    }

    let mut mono = Vec::with_capacity(frames);
    for frame in samples.chunks_exact(ch) {
        let sum: f32 = frame.iter().copied().sum();
        mono.push((sum / ch as f32).clamp(-1.0, 1.0));
    }

    if in_rate == TARGET_SAMPLE_RATE || mono.len() == 1 {
        return mono;
    }

    resample_mono_f32(&mono, in_rate, TARGET_SAMPLE_RATE)
}

/// Downmixes multi-channel f32 audio and resamples linearly to 16 kHz mono signed 16-bit PCM.
pub fn resample_to_16k_mono_i16(samples: &[f32], channels: usize, in_rate: u32) -> Vec<i16> {
    resample_to_16k_mono_f32(samples, channels, in_rate)
        .into_iter()
        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16)
        .collect()
}

/// Generates an in-memory ~120ms dual-tone chime (880Hz -> 1175Hz) at 16kHz LE PCM i16
/// with continuous phase and smooth ~10ms fade-in/fade-out for immediate local wake acknowledgment.
pub fn synthesize_wake_beep_pcm() -> Vec<u8> {
    let total_samples = (TARGET_SAMPLE_RATE as usize * 120) / 1000; // 1920 samples (120ms)
    let split = total_samples / 2;
    let fade_samples = (TARGET_SAMPLE_RATE as usize * 10) / 1000; // 10ms fade
    let mut pcm = Vec::with_capacity(total_samples);
    let mut phase = 0.0f32;

    for i in 0..total_samples {
        let freq = if i < split { 880.0 } else { 1175.0 };
        let raw = phase.sin() * 0.28;
        phase = (phase + 2.0 * PI * freq / TARGET_SAMPLE_RATE as f32) % (2.0 * PI);

        let env = if i < fade_samples {
            i as f32 / fade_samples as f32
        } else if i >= total_samples - fade_samples {
            (total_samples - 1 - i) as f32 / fade_samples as f32
        } else {
            1.0
        };
        pcm.push((raw * env * i16::MAX as f32).round() as i16);
    }

    pcm_i16_to_le_bytes(&pcm)
}

/// Stateful mono linear resampler carrying fractional phase across chunk boundaries
/// so non-integer rate ratios (e.g. 44.1 kHz -> 16 kHz) never drop samples or click.
pub struct StatefulResampler {
    in_rate: u32,
    out_rate: u32,
    step: f64,
    phase: f64,
    prev_sample: Option<f32>,
}

impl StatefulResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        let in_r = in_rate.max(1);
        let out_r = out_rate.max(1);
        Self {
            in_rate: in_r,
            out_rate: out_r,
            step: in_r as f64 / out_r as f64,
            phase: 0.0,
            prev_sample: None,
        }
    }

    pub fn process_interleaved(&mut self, samples: &[f32], channels: usize, out: &mut Vec<f32>) {
        let ch = channels.max(1);
        let frames = samples.len() / ch;
        if frames == 0 {
            return;
        }

        let mut mono = Vec::with_capacity(frames);
        for frame in samples.chunks_exact(ch) {
            let sum: f32 = frame.iter().copied().sum();
            mono.push((sum / ch as f32).clamp(-1.0, 1.0));
        }

        if self.in_rate == self.out_rate {
            out.extend_from_slice(&mono);
            return;
        }

        // Virtual stream indices:
        //   -1 => prev_sample (if present)
        //   0..frames => mono[idx]
        let n = mono.len() as f64;
        while self.phase < n - 1.0 {
            let idx = self.phase.floor() as isize;
            let frac = (self.phase - idx as f64) as f32;
            let s0 = if idx < 0 {
                self.prev_sample.unwrap_or(mono[0])
            } else {
                mono[idx as usize]
            };
            let s1 = mono[(idx + 1) as usize];
            out.push(s0 + (s1 - s0) * frac);
            self.phase += self.step;
        }

        self.prev_sample = mono.last().copied();
        self.phase -= n;
    }
}

enum RawAudioChunk {
    F32(Vec<f32>),
    I16(Vec<i16>),
    U16(Vec<u16>),
    I32(Vec<i32>),
}

pub fn play_wake_beep_async(playback_enabled: bool) {
    if !playback_enabled {
        return;
    }
    let beep = synthesize_wake_beep_pcm();
    let cancel = Arc::new(AtomicBool::new(false));
    std::thread::spawn(move || {
        let _ = play_pcm_i16(&beep, TARGET_SAMPLE_RATE, cancel);
    });
}

pub struct ContinuousInputStream {
    _stream: Stream,
}

impl ContinuousInputStream {
    pub fn start(frame_tx: mpsc::Sender<Vec<f32>>) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| "no default audio input device found".to_string())?;
        let supported = device
            .default_input_config()
            .map_err(|e| format!("failed to query default input config: {e}"))?;

        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();
        let channels = config.channels.max(1) as usize;
        let sample_rate = config.sample_rate.0.max(1);

        // Decouple real-time CPAL audio callback from resampling & framing via a bounded channel.
        let (raw_tx, raw_rx) = std::sync::mpsc::sync_channel::<RawAudioChunk>(64);
        std::thread::spawn(move || {
            let mut resampler = StatefulResampler::new(sample_rate, TARGET_SAMPLE_RATE);
            let mut pending: Vec<f32> = Vec::with_capacity(VAD_FRAME_SAMPLES * 4);
            let mut scratch: Vec<f32> = Vec::new();

            while let Ok(chunk) = raw_rx.recv() {
                if frame_tx.is_closed() {
                    break;
                }
                match chunk {
                    RawAudioChunk::F32(v) => {
                        resampler.process_interleaved(&v, channels, &mut pending);
                    }
                    RawAudioChunk::I16(v) => {
                        scratch.clear();
                        scratch.extend(v.iter().map(|&s| s as f32 / i16::MAX as f32));
                        resampler.process_interleaved(&scratch, channels, &mut pending);
                    }
                    RawAudioChunk::U16(v) => {
                        scratch.clear();
                        scratch.extend(v.iter().map(|&s| (s as f32 - 32768.0) / 32768.0));
                        resampler.process_interleaved(&scratch, channels, &mut pending);
                    }
                    RawAudioChunk::I32(v) => {
                        scratch.clear();
                        scratch.extend(v.iter().map(|&s| s as f32 / i32::MAX as f32));
                        resampler.process_interleaved(&scratch, channels, &mut pending);
                    }
                }

                while pending.len() >= VAD_FRAME_SAMPLES {
                    let frame: Vec<f32> = pending.drain(..VAD_FRAME_SAMPLES).collect();
                    match frame_tx.try_send(frame) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {}
                        Err(mpsc::error::TrySendError::Closed(_)) => return,
                    }
                }
            }
        });

        let err_fn = |_err| {
            // Avoid writing raw stderr into ratatui's alternate screen.
        };
        let stream = match sample_format {
            SampleFormat::F32 => {
                let tx = raw_tx;
                device.build_input_stream(
                    &config,
                    move |data: &[f32], _| {
                        let _ = tx.try_send(RawAudioChunk::F32(data.to_vec()));
                    },
                    err_fn,
                    None,
                )
            }
            SampleFormat::I16 => {
                let tx = raw_tx;
                device.build_input_stream(
                    &config,
                    move |data: &[i16], _| {
                        let _ = tx.try_send(RawAudioChunk::I16(data.to_vec()));
                    },
                    err_fn,
                    None,
                )
            }
            SampleFormat::U16 => {
                let tx = raw_tx;
                device.build_input_stream(
                    &config,
                    move |data: &[u16], _| {
                        let _ = tx.try_send(RawAudioChunk::U16(data.to_vec()));
                    },
                    err_fn,
                    None,
                )
            }
            SampleFormat::I32 => {
                let tx = raw_tx;
                device.build_input_stream(
                    &config,
                    move |data: &[i32], _| {
                        let _ = tx.try_send(RawAudioChunk::I32(data.to_vec()));
                    },
                    err_fn,
                    None,
                )
            }
            other => return Err(format!("unsupported input sample format: {other:?}")),
        }
        .map_err(|e| format!("failed to build continuous input stream: {e}"))?;

        stream
            .play()
            .map_err(|e| format!("failed to start continuous input stream: {e}"))?;

        Ok(Self { _stream: stream })
    }
}

pub fn pcm_i16_to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    bytes
}

pub fn le_bytes_to_pcm_i16(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c))
        .collect()
}

pub struct RecordingSession {
    stream: Stream,
    buffer: Arc<Mutex<Vec<f32>>>,
    channels: usize,
    sample_rate: u32,
}

impl RecordingSession {
    pub fn start() -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| "no default audio input device found".to_string())?;
        let supported = device
            .default_input_config()
            .map_err(|e| format!("failed to query default input config: {e}"))?;

        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();
        let channels = config.channels as usize;
        let sample_rate = config.sample_rate.0;
        let buffer: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let buf_clone = Arc::clone(&buffer);

        let err_fn = |_err| {};
        let stream = match sample_format {
            SampleFormat::F32 => device.build_input_stream(
                &config,
                move |data: &[f32], _| {
                    if let Ok(mut guard) = buf_clone.lock() {
                        guard.extend_from_slice(data);
                    }
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => device.build_input_stream(
                &config,
                move |data: &[i16], _| {
                    if let Ok(mut guard) = buf_clone.lock() {
                        guard.extend(data.iter().map(|&s| s as f32 / i16::MAX as f32));
                    }
                },
                err_fn,
                None,
            ),
            SampleFormat::U16 => device.build_input_stream(
                &config,
                move |data: &[u16], _| {
                    if let Ok(mut guard) = buf_clone.lock() {
                        guard.extend(
                            data.iter()
                                .map(|&s| (s as f32 - 32768.0) / 32768.0),
                        );
                    }
                },
                err_fn,
                None,
            ),
            other => return Err(format!("unsupported input sample format: {other:?}")),
        }
        .map_err(|e| format!("failed to build input stream: {e}"))?;

        stream
            .play()
            .map_err(|e| format!("failed to start input stream: {e}"))?;

        Ok(Self {
            stream,
            buffer,
            channels,
            sample_rate,
        })
    }

    pub fn stop(self) -> Result<Vec<u8>, String> {
        drop(self.stream);
        let raw = self
            .buffer
            .lock()
            .map_err(|_| "recording buffer lock poisoned".to_string())?
            .clone();
        let i16_16k = resample_to_16k_mono_i16(&raw, self.channels, self.sample_rate);
        Ok(pcm_i16_to_le_bytes(&i16_16k))
    }
}

pub fn play_pcm_i16(
    pcm_bytes: &[u8],
    src_sample_rate: u32,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    let mono_i16 = le_bytes_to_pcm_i16(pcm_bytes);
    if mono_i16.is_empty() {
        return Ok(());
    }

    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "no default audio output device found".to_string())?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("failed to query default output config: {e}"))?;

    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let out_channels = config.channels.max(1) as usize;
    let out_rate = config.sample_rate.0.max(1);

    let mono_f32: Vec<f32> = mono_i16
        .iter()
        .map(|&s| (s as f32 / i16::MAX as f32).clamp(-1.0, 1.0))
        .collect();
    let resampled = resample_mono_f32(&mono_f32, src_sample_rate.max(1), out_rate);
    let duration_ms = ((resampled.len() as u64 * 1000) / out_rate as u64).max(50);

    let mut interleaved = VecDeque::with_capacity(resampled.len() * out_channels);
    for s in resampled {
        for _ in 0..out_channels {
            interleaved.push_back(s);
        }
    }

    let queue = Arc::new(Mutex::new(interleaved));
    let queue_clone = Arc::clone(&queue);
    let err_fn = |_err| {};

    let stream = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                if let Ok(mut q) = queue_clone.lock() {
                    for slot in data.iter_mut() {
                        *slot = q.pop_front().unwrap_or(0.0);
                    }
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            &config,
            move |data: &mut [i16], _| {
                if let Ok(mut q) = queue_clone.lock() {
                    for slot in data.iter_mut() {
                        let sample = q.pop_front().unwrap_or(0.0);
                        *slot = (sample * i16::MAX as f32).round() as i16;
                    }
                }
            },
            err_fn,
            None,
        ),
        other => return Err(format!("unsupported output sample format: {other:?}")),
    }
    .map_err(|e| format!("failed to build output stream: {e}"))?;

    stream
        .play()
        .map_err(|e| format!("failed to start output stream: {e}"))?;

    let deadline = Instant::now() + Duration::from_millis(duration_ms + 120);
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Ok(q) = queue.lock() {
            if q.is_empty() && Instant::now() + Duration::from_millis(60) >= deadline {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(stream);
    Ok(())
}

fn resample_mono_f32(samples: &[f32], in_rate: u32, out_rate: u32) -> Vec<f32> {
    if in_rate == out_rate || samples.len() <= 1 {
        return samples.to_vec();
    }
    let out_len = ((samples.len() as u64 * out_rate as u64) / in_rate as u64).max(1) as usize;
    let last_idx = samples.len() - 1;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = (i as f64) * (in_rate as f64) / (out_rate as f64);
        let idx = (pos.floor() as usize).min(last_idx);
        let frac = (pos - idx as f64) as f32;
        let s0 = samples[idx];
        let s1 = samples[(idx + 1).min(last_idx)];
        out.push(s0 + (s1 - s0) * frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_downmixes_stereo_48k_to_mono_16k() {
        // 480 stereo frames at 48kHz (10 ms) -> 160 mono frames at 16kHz
        let mut stereo = Vec::with_capacity(480 * 2);
        for _ in 0..480 {
            stereo.push(0.5);
            stereo.push(0.5);
        }
        let out = resample_to_16k_mono_i16(&stereo, 2, 48_000);
        assert_eq!(out.len(), 160);
        assert!(out[0] > 16000 && out[0] < 16500);
    }

    #[test]
    fn pcm_le_bytes_round_trip() {
        let src = vec![-1234i16, 0, 32767, -32768];
        let bytes = pcm_i16_to_le_bytes(&src);
        let decoded = le_bytes_to_pcm_i16(&bytes);
        assert_eq!(decoded, src);
    }

    #[test]
    fn synthesize_wake_beep_produces_clean_120ms_faded_tone() {
        let bytes = synthesize_wake_beep_pcm();
        let samples = le_bytes_to_pcm_i16(&bytes);
        assert_eq!(samples.len(), 1920);
        assert_eq!(samples[0], 0);
        assert_eq!(samples[samples.len() - 1], 0);

        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak > 2000 && peak < 15000, "unexpected beep peak: {peak}");

        // Verify no abrupt click/discontinuity at the mid-chime frequency switch (i = 960).
        let step_at_switch = (samples[960] as i32 - samples[959] as i32).abs();
        assert!(
            step_at_switch < 5000,
            "unexpected phase click at chime switch: {step_at_switch}"
        );
    }

    #[test]
    fn stateful_resampler_preserves_sample_count_across_44100_chunks() {
        let mut r = StatefulResampler::new(44_100, 16_000);
        let mut out = Vec::new();
        // Feed 1 second of 44.1kHz mono audio in 512-sample chunks (86 chunks + remainder).
        let chunk = vec![0.25f32; 512];
        let mut total_in = 0usize;
        while total_in + 512 <= 44_100 {
            r.process_interleaved(&chunk, 1, &mut out);
            total_in += 512;
        }
        let rem = vec![0.25f32; 44_100 - total_in];
        r.process_interleaved(&rem, 1, &mut out);

        // Expect ~16000 samples (within ±2 samples for fractional tail).
        assert!(
            (15_998..=16_002).contains(&out.len()),
            "expected ~16000 resampled frames, got {}",
            out.len()
        );
    }
}
