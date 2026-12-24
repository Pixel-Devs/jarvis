use std::path::{Path, PathBuf};

use ort::session::Session;
use ort::value::Tensor;

use crate::events::WakeEngineKind;
use crate::vad::{compute_rms, resolve_model_path, VAD_FRAME_SAMPLES};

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

        let dylib_path = std::env::var("ORT_DYLIB_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "libonnxruntime.so".to_string());

        let env = ort::init_from(&dylib_path)
            .map_err(|e| format!("failed to load onnxruntime dynamic library ({dylib_path}): {e}"))?
            .with_name("jarvis-wake")
            .build()
            .map_err(|e| format!("failed to initialize ort environment: {e}"))?;

        let session = Session::builder(&env)
            .map_err(|e| format!("ort session builder failed: {e}"))?
            .commit_from_file(model_path)
            .map_err(|e| format!("failed to load {}: {e}", model_path.display()))?;

        let input_name = session
            .inputs()
            .first()
            .map(|o| o.name().to_string())
            .unwrap_or_else(|| "input".to_string());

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

        let window_samples = VAD_FRAME_SAMPLES * 25; // ~800ms sliding window

        Ok(Self {
            session,
            keyword,
            threshold,
            input_name,
            window_samples,
            ring: Vec::with_capacity(window_samples),
        })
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

        let tensor =
            Tensor::from_array((vec![1usize, self.window_samples], self.ring.clone())).ok()?;
        let outputs = self
            .session
            .run(ort::inputs![self.input_name.as_str() => tensor])
            .ok()?;
        if outputs.len() == 0 {
            return None;
        }
        let (_, scores) = outputs[0].try_extract_tensor::<f32>().ok()?;
        let score = scores.first().copied().unwrap_or(0.0);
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
            Some(format!("Wake word falling back to VadFallbackWake ({reason})")),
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
        let conf = wake.detect(&speech).expect("expected wake trigger on 3rd frame");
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
