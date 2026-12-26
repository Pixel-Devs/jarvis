use std::path::{Path, PathBuf};

use ort::session::Session;
use ort::value::{TensorElementType, TensorRef};

use crate::events::WakeEngineKind;
use crate::vad::{compute_rms, resolve_model_path, shared_ort_env, VAD_FRAME_SAMPLES};

pub trait WakeWordEngine: Send {
    fn detect(&mut self, frame_16k: &[f32]) -> Option<f32>;
    fn reset(&mut self);
    fn keyword(&self) -> &str;
    fn engine_kind(&self) -> WakeEngineKind;
}

pub struct VadFallbackWake {
    keyword: String,
    rms_threshold: f32,
    trigger_frames: usize,
    consecutive_frames: usize,
}

impl VadFallbackWake {
    pub fn new(keyword: String, rms_threshold: f32, trigger_frames: usize) -> Self {
        Self {
            keyword,
            rms_threshold: rms_threshold.max(0.0001),
            trigger_frames: trigger_frames.max(1),
            consecutive_frames: 0,
        }
    }

    pub fn from_env() -> Self {
        let keyword = std::env::var("WAKE_KEYWORD")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "jarvis".to_string());
        let rms_threshold = std::env::var("VAD_RMS_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|&v| v > 0.0 && v < 1.0)
            .unwrap_or(0.018);
        Self::new(keyword, rms_threshold, 3)
    }
}

impl WakeWordEngine for VadFallbackWake {
    fn detect(&mut self, frame_16k: &[f32]) -> Option<f32> {
        let rms = compute_rms(frame_16k);
        if rms >= self.rms_threshold {
            self.consecutive_frames += 1;
            if self.consecutive_frames >= self.trigger_frames {
                self.consecutive_frames = 0;
                let confidence = (rms / (self.rms_threshold * 4.0)).clamp(0.5, 0.99);
                return Some(confidence);
            }
        } else {
            self.consecutive_frames = 0;
        }
        None
    }

    fn reset(&mut self) {
        self.consecutive_frames = 0;
    }

    fn keyword(&self) -> &str {
        &self.keyword
    }

    fn engine_kind(&self) -> WakeEngineKind {
        WakeEngineKind::Energy
    }
}

pub struct OrtWakeWord {
    session: Session,
    keyword: String,
    threshold: f32,
    input_name: String,
    window_samples: usize,
    ring: Vec<f32>,
}

impl OrtWakeWord {
    pub fn try_load(model_path: &Path) -> Result<Self, String> {
        if !model_path.exists() {
            return Err(format!("wake model not found at {}", model_path.display()));
        }

        let env = shared_ort_env()?;

        let session = Session::builder(env)
            .map_err(|e| format!("ort session builder failed: {e}"))?
            .commit_from_file(model_path)
            .map_err(|e| format!("failed to load {}: {e}", model_path.display()))?;

        let first_input = session
            .inputs()
            .first()
            .ok_or_else(|| "wake model exposes no inputs".to_string())?;
        let input_name = first_input.name().to_string();

        if let Some(elem_type) = first_input.dtype().tensor_type() {
            if elem_type != TensorElementType::Float32 {
                return Err(format!(
                    "wake model input '{input_name}' has unsupported dtype {elem_type:?} (expected Float32)"
                ));
            }
        }

        let window_samples = match first_input.dtype().tensor_shape() {
            Some(shape) if shape.len() == 2 => {
                if shape[1] > 0 {
                    shape[1] as usize
                } else {
                    VAD_FRAME_SAMPLES * 25
                }
            }
            Some(shape) => {
                return Err(format!(
                    "wake model input '{input_name}' has unsupported rank {} (expected [1, N] raw 16kHz PCM)",
                    shape.len()
                ));
            }
            None => VAD_FRAME_SAMPLES * 25,
        };

        let keyword = std::env::var("WAKE_KEYWORD")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "jarvis".to_string());

        let threshold = std::env::var("WAKE_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|&v| v > 0.0 && v <= 1.0)
            .unwrap_or(0.5);

        let mut wake = Self {
            session,
            keyword,
            threshold,
            input_name,
            window_samples,
            ring: Vec::with_capacity(window_samples),
        };

        // Run a 1-shot zero-input probe so incompatible models fail fast and trigger fallback.
        let probe = vec![0.0f32; wake.window_samples];
        wake.run_score(&probe)
            .map_err(|e| format!("wake model startup probe failed: {e}"))?;
        wake.reset();

        Ok(wake)
    }

    fn run_score(&mut self, samples: &[f32]) -> Result<f32, String> {
        let tensor = TensorRef::from_array_view((vec![1usize, self.window_samples], samples))
            .map_err(|e| format!("ort wake input tensor: {e}"))?;
        let outputs = self
            .session
            .run(ort::inputs![self.input_name.as_str() => tensor])
            .map_err(|e| format!("ort wake run failed: {e}"))?;
        if outputs.len() == 0 {
            return Err("ort wake model produced no outputs".to_string());
        }
        let (_, scores) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("ort wake extract score failed: {e}"))?;
        let score = scores.first().copied().unwrap_or(0.0);
        if score.is_finite() {
            Ok(score)
        } else {
            Ok(0.0)
        }
    }
}

impl WakeWordEngine for OrtWakeWord {
    fn detect(&mut self, frame_16k: &[f32]) -> Option<f32> {
        self.ring.extend_from_slice(frame_16k);
        if self.ring.len() > self.window_samples {
            let excess = self.ring.len() - self.window_samples;
            self.ring.drain(..excess);
        }
        if self.ring.len() < self.window_samples {
            return None;
        }

        let buf = std::mem::take(&mut self.ring);
        let score_res = self.run_score(&buf);
        self.ring = buf;

        let score = score_res.ok()?;
        if score >= self.threshold {
            self.ring.clear();
            Some(score.clamp(0.0, 1.0))
        } else {
            None
        }
    }

    fn reset(&mut self) {
        self.ring.clear();
    }

    fn keyword(&self) -> &str {
        &self.keyword
    }

    fn engine_kind(&self) -> WakeEngineKind {
        WakeEngineKind::Ort
    }
}

pub fn create_wake_engine_from_path(
    model_path: Option<&Path>,
) -> (Box<dyn WakeWordEngine>, Option<String>) {
    let Some(path) = model_path else {
        return (
            Box::new(VadFallbackWake::from_env()),
            Some("Wake word using VadFallbackWake (WAKE_MODEL_PATH not set)".to_string()),
        );
    };

    let resolved = resolve_model_path(path);
    match OrtWakeWord::try_load(&resolved) {
        Ok(engine) => (Box::new(engine), None),
        Err(reason) => (
            Box::new(VadFallbackWake::from_env()),
            Some(format!(
                "Wake word falling back to VadFallbackWake ({reason})"
            )),
        ),
    }
}

pub fn create_wake_engine() -> (Box<dyn WakeWordEngine>, Option<String>) {
    let path = std::env::var("WAKE_MODEL_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    create_wake_engine_from_path(path.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vad_fallback_wake_triggers_after_consecutive_speech_frames() {
        let mut wake = VadFallbackWake::new("jarvis".to_string(), 0.02, 3);
        let silence = vec![0.0f32; VAD_FRAME_SAMPLES];
        let speech = vec![0.05f32; VAD_FRAME_SAMPLES];

        assert_eq!(wake.engine_kind(), WakeEngineKind::Energy);
        assert_eq!(wake.keyword(), "jarvis");

        assert!(wake.detect(&silence).is_none());
        assert!(wake.detect(&speech).is_none());
        assert!(wake.detect(&speech).is_none());
        let conf = wake
            .detect(&speech)
            .expect("expected wake trigger on 3rd frame");
        assert!((0.5..=1.0).contains(&conf));

        // Counter resets after trigger.
        assert!(wake.detect(&speech).is_none());
    }

    #[test]
    fn missing_wake_model_falls_back_cleanly() {
        let missing = Path::new("/tmp/jarvis-nonexistent-wake.onnx");
        let (engine, warning) = create_wake_engine_from_path(Some(missing));
        assert_eq!(engine.engine_kind(), WakeEngineKind::Energy);
        assert!(warning.is_some());
    }
}
