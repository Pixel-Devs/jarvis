use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ort::environment::Environment;
use ort::session::Session;
use ort::value::Tensor;

pub const VAD_FRAME_SAMPLES: usize = 512;
pub const VAD_FRAME_MS: u64 = 32;
pub const SILERO_V5_CONTEXT_SAMPLES: usize = 64;
pub const DEFAULT_SILERO_MODEL_PATH: &str = ".cache/jarvis/models/silero_vad.onnx";

static SHARED_ORT_ENV: OnceLock<Result<Environment, String>> = OnceLock::new();

/// Initializes and caches the process-wide `ort::Environment` once.
/// `ort` 2.0 enforces a single environment per process, so VAD, Wake Word, and
/// repeated hands-free toggles must share this instance.
pub fn shared_ort_env() -> Result<&'static Environment, String> {
    SHARED_ORT_ENV
        .get_or_init(|| {
            let dylib_path = std::env::var("ORT_DYLIB_PATH")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "libonnxruntime.so".to_string());

            ort::init_from(&dylib_path)
                .map_err(|e| {
                    format!("failed to load onnxruntime dynamic library ({dylib_path}): {e}")
                })?
                .with_name("jarvis-edge")
                .build()
                .map_err(|e| format!("failed to initialize ort environment: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

pub trait VadEngine: Send {
    fn is_speech(&mut self, frame_16k: &[f32]) -> bool;
    fn reset(&mut self);
    fn engine_name(&self) -> &'static str;
}

pub fn compute_rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = frame.iter().map(|&s| s * s).sum();
    (sum_sq / frame.len() as f32).sqrt()
}

pub struct EnergyVad {
    rms_threshold: f32,
    speech_frames_to_activate: usize,
    silence_hangover_frames: usize,
    consecutive_speech: usize,
    hangover_remaining: usize,
    active: bool,
}

impl EnergyVad {
    pub fn new(
        rms_threshold: f32,
        speech_frames_to_activate: usize,
        silence_hangover_frames: usize,
    ) -> Self {
        Self {
            rms_threshold: rms_threshold.max(0.0001),
            speech_frames_to_activate: speech_frames_to_activate.max(1),
            silence_hangover_frames,
            consecutive_speech: 0,
            hangover_remaining: 0,
            active: false,
        }
    }

    pub fn from_env() -> Self {
        let rms_threshold = std::env::var("VAD_RMS_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|&v| v > 0.0 && v < 1.0)
            .unwrap_or(0.015);
        Self::new(rms_threshold, 2, 10)
    }
}

impl VadEngine for EnergyVad {
    fn is_speech(&mut self, frame_16k: &[f32]) -> bool {
        let rms = compute_rms(frame_16k);
        if rms >= self.rms_threshold {
            self.consecutive_speech += 1;
            if self.consecutive_speech >= self.speech_frames_to_activate {
                self.active = true;
                self.hangover_remaining = self.silence_hangover_frames;
            }
        } else {
            self.consecutive_speech = 0;
            if self.hangover_remaining > 0 {
                self.hangover_remaining -= 1;
            } else {
                self.active = false;
            }
        }
        self.active
    }

    fn reset(&mut self) {
        self.consecutive_speech = 0;
        self.hangover_remaining = 0;
        self.active = false;
    }

    fn engine_name(&self) -> &'static str {
        "energy"
    }
}

enum SileroSchema {
    V5 {
        state: Vec<f32>,
        context: Vec<f32>,
    },
    V4 {
        h: Vec<f32>,
        c: Vec<f32>,
    },
}

pub struct OrtSileroVad {
    session: Session,
    threshold: f32,
    sr_is_scalar: bool,
    schema: SileroSchema,
    fallback: EnergyVad,
    logged_runtime_err: bool,
}

impl OrtSileroVad {
    pub fn try_load(model_path: &Path) -> Result<Self, String> {
        if !model_path.exists() {
            return Err(format!(
                "silero vad model not found at {}",
                model_path.display()
            ));
        }

        let env = shared_ort_env()?;

        let session = Session::builder(env)
            .map_err(|e| format!("ort session builder failed: {e}"))?
            .commit_from_file(model_path)
            .map_err(|e| format!("failed to load {}: {e}", model_path.display()))?;

        let has_input = |name: &str| session.inputs().iter().any(|o| o.name() == name);
        if !has_input("input") || !has_input("sr") {
            return Err("silero vad model missing required 'input' or 'sr' tensor".to_string());
        }

        let sr_is_scalar = session
            .inputs()
            .iter()
            .find(|o| o.name() == "sr")
            .and_then(|o| o.dtype().tensor_shape())
            .map(|shape| shape.is_empty())
            .unwrap_or(true);

        let schema = if has_input("state") {
            SileroSchema::V5 {
                state: vec![0.0; 2 * 128],
                context: vec![0.0; SILERO_V5_CONTEXT_SAMPLES],
            }
        } else if has_input("h") && has_input("c") {
            SileroSchema::V4 {
                h: vec![0.0; 2 * 64],
                c: vec![0.0; 2 * 64],
            }
        } else {
            return Err(
                "silero vad model matches neither v5 ('state') nor v4 ('h','c') schema".to_string(),
            );
        };

        let threshold = std::env::var("SILERO_VAD_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|&v| v > 0.0 && v < 1.0)
            .unwrap_or(0.5);

        let mut vad = Self {
            session,
            threshold,
            sr_is_scalar,
            schema,
            fallback: EnergyVad::from_env(),
            logged_runtime_err: false,
        };

        // Fail fast on incompatible tensor shapes/ranks instead of silently degrading later.
        vad.run_silero(&[0.0f32; VAD_FRAME_SAMPLES])
            .map_err(|e| format!("silero vad startup probe failed: {e}"))?;
        vad.reset();

        Ok(vad)
    }

    fn run_silero(&mut self, frame_16k: &[f32]) -> Result<bool, String> {
        let mut padded = Vec::with_capacity(VAD_FRAME_SAMPLES);
        if frame_16k.len() >= VAD_FRAME_SAMPLES {
            padded.extend_from_slice(&frame_16k[..VAD_FRAME_SAMPLES]);
        } else {
            padded.extend_from_slice(frame_16k);
            padded.resize(VAD_FRAME_SAMPLES, 0.0);
        }

        let sr_tensor = if self.sr_is_scalar {
            Tensor::from_array((Vec::<usize>::new(), vec![16_000i64]))
        } else {
            Tensor::from_array((vec![1usize], vec![16_000i64]))
        }
        .map_err(|e| format!("ort sr tensor: {e}"))?;

        match &mut self.schema {
            SileroSchema::V5 { state, context } => {
                let mut with_ctx =
                    Vec::with_capacity(SILERO_V5_CONTEXT_SAMPLES + VAD_FRAME_SAMPLES);
                with_ctx.extend_from_slice(context);
                with_ctx.extend_from_slice(&padded);
                context.copy_from_slice(&padded[VAD_FRAME_SAMPLES - SILERO_V5_CONTEXT_SAMPLES..]);

                let input_tensor = Tensor::from_array((
                    vec![1usize, SILERO_V5_CONTEXT_SAMPLES + VAD_FRAME_SAMPLES],
                    with_ctx,
                ))
                .map_err(|e| format!("ort input tensor: {e}"))?;
                let state_tensor = Tensor::from_array((vec![2usize, 1, 128], state.clone()))
                    .map_err(|e| format!("ort state tensor: {e}"))?;
                let outputs = self
                    .session
                    .run(ort::inputs![
                        "input" => input_tensor,
                        "state" => state_tensor,
                        "sr" => sr_tensor
                    ])
                    .map_err(|e| format!("ort run v5: {e}"))?;
                if outputs.len() == 0 {
                    return Err("ort run v5 produced no outputs".to_string());
                }

                let (_, prob_slice) = outputs[0]
                    .try_extract_tensor::<f32>()
                    .map_err(|e| format!("ort extract prob: {e}"))?;
                let prob = prob_slice.first().copied().unwrap_or(0.0);

                if outputs.len() > 1 {
                    if let Ok((_, next_state)) = outputs[1].try_extract_tensor::<f32>() {
                        if next_state.len() == state.len() {
                            state.copy_from_slice(next_state);
                        }
                    }
                }
                Ok(prob >= self.threshold)
            }
            SileroSchema::V4 { h, c } => {
                let input_tensor = Tensor::from_array((vec![1usize, VAD_FRAME_SAMPLES], padded))
                    .map_err(|e| format!("ort input tensor: {e}"))?;
                let h_tensor = Tensor::from_array((vec![2usize, 1, 64], h.clone()))
                    .map_err(|e| format!("ort h tensor: {e}"))?;
                let c_tensor = Tensor::from_array((vec![2usize, 1, 64], c.clone()))
                    .map_err(|e| format!("ort c tensor: {e}"))?;
                let outputs = self
                    .session
                    .run(ort::inputs![
                        "input" => input_tensor,
                        "h" => h_tensor,
                        "c" => c_tensor,
                        "sr" => sr_tensor
                    ])
                    .map_err(|e| format!("ort run v4: {e}"))?;
                if outputs.len() == 0 {
                    return Err("ort run v4 produced no outputs".to_string());
                }

                let (_, prob_slice) = outputs[0]
                    .try_extract_tensor::<f32>()
                    .map_err(|e| format!("ort extract prob: {e}"))?;
                let prob = prob_slice.first().copied().unwrap_or(0.0);

                if outputs.len() > 2 {
                    if let Ok((_, next_h)) = outputs[1].try_extract_tensor::<f32>() {
                        if next_h.len() == h.len() {
                            h.copy_from_slice(next_h);
                        }
                    }
                    if let Ok((_, next_c)) = outputs[2].try_extract_tensor::<f32>() {
                        if next_c.len() == c.len() {
                            c.copy_from_slice(next_c);
                        }
                    }
                }
                Ok(prob >= self.threshold)
            }
        }
    }
}

impl VadEngine for OrtSileroVad {
    fn is_speech(&mut self, frame_16k: &[f32]) -> bool {
        match self.run_silero(frame_16k) {
            Ok(speech) => speech,
            Err(err) => {
                if !self.logged_runtime_err {
                    self.logged_runtime_err = true;
                    eprintln!("[vad] silero runtime error, using EnergyVad fallback: {err}");
                }
                self.fallback.is_speech(frame_16k)
            }
        }
    }

    fn reset(&mut self) {
        match &mut self.schema {
            SileroSchema::V5 { state, context } => {
                state.fill(0.0);
                context.fill(0.0);
            }
            SileroSchema::V4 { h, c } => {
                h.fill(0.0);
                c.fill(0.0);
            }
        }
        self.fallback.reset();
    }

    fn engine_name(&self) -> &'static str {
        "ort"
    }
}

pub fn resolve_model_path(path: &Path) -> PathBuf {
    if path.is_absolute() || path.exists() {
        return path.to_path_buf();
    }
    if let Ok(mut dir) = std::env::current_dir() {
        while let Some(parent) = dir.parent() {
            let candidate = parent.join(path);
            if candidate.exists() {
                return candidate;
            }
            dir = parent.to_path_buf();
        }
    }
    path.to_path_buf()
}

pub fn create_vad_engine_from_path(model_path: &Path) -> (Box<dyn VadEngine>, Option<String>) {
    let resolved = resolve_model_path(model_path);
    match OrtSileroVad::try_load(&resolved) {
        Ok(engine) => (Box::new(engine), None),
        Err(reason) => (
            Box::new(EnergyVad::from_env()),
            Some(format!("VAD falling back to EnergyVad ({reason})")),
        ),
    }
}

pub fn create_vad_engine() -> (Box<dyn VadEngine>, Option<String>) {
    let path = std::env::var("SILERO_VAD_MODEL_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SILERO_MODEL_PATH));
    create_vad_engine_from_path(&path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn energy_vad_requires_consecutive_frames_and_honors_hangover() {
        let mut vad = EnergyVad::new(0.02, 2, 2);
        let silence = vec![0.0f32; VAD_FRAME_SAMPLES];
        let speech = vec![0.05f32; VAD_FRAME_SAMPLES];

        assert!(!vad.is_speech(&silence));
        assert!(!vad.is_speech(&speech)); // 1st frame only
        assert!(vad.is_speech(&speech)); // 2nd consecutive frame activates

        // Hangover keeps speech active for 2 silent frames, then deactivates.
        assert!(vad.is_speech(&silence));
        assert!(vad.is_speech(&silence));
        assert!(!vad.is_speech(&silence));

        vad.reset();
        assert!(!vad.is_speech(&speech));
    }

    #[test]
    fn missing_silero_model_falls_back_to_energy_vad() {
        let missing = Path::new("/tmp/jarvis-nonexistent-silero-vad.onnx");
        let (engine, warning) = create_vad_engine_from_path(missing);
        assert_eq!(engine.engine_name(), "energy");
        assert!(warning.is_some());
    }

    #[test]
    fn resolve_model_path_finds_repo_root_relative_files_from_service_dir() {
        // Running cargo test inside services/edge-rust should still resolve files at repo root.
        let resolved = resolve_model_path(Path::new("justfile"));
        assert!(
            resolved.exists(),
            "expected resolve_model_path to locate repo-root justfile, got {}",
            resolved.display()
        );
    }
}
