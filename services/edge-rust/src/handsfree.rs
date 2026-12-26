use std::collections::VecDeque;

use uuid::Uuid;

use crate::audio::{pcm_i16_to_le_bytes, TARGET_SAMPLE_RATE};
use crate::events::{CancelReason, WakeEngineKind};
use crate::vad::{compute_rms, VadEngine, VAD_FRAME_MS, VAD_FRAME_SAMPLES};
use crate::wake::WakeWordEngine;

#[derive(Debug, Clone)]
pub struct HandsFreeConfig {
    pub silence_ms: u64,
    pub max_utterance_secs: u64,
    pub barge_in_enabled: bool,
    pub barge_in_frames: usize,
    pub barge_in_rms_threshold: f32,
    pub post_tts_cooldown_frames: usize,
    pub post_wake_suppress_frames: usize,
}

impl Default for HandsFreeConfig {
    fn default() -> Self {
        Self {
            silence_ms: 900,
            max_utterance_secs: 15,
            barge_in_enabled: true,
            barge_in_frames: 4,
            barge_in_rms_threshold: 0.045,
            post_tts_cooldown_frames: 9, // ~288ms anti-echo tail guard after TTS finishes
            post_wake_suppress_frames: 7, // ~224ms anti-chime guard in Ort/Manual wake mode
        }
    }
}

impl HandsFreeConfig {
    pub fn from_env_with_playback(playback_enabled: bool) -> Self {
        let defaults = Self::default();
        let silence_ms = std::env::var("VAD_SILENCE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v >= 100)
            .unwrap_or(defaults.silence_ms);
        let max_utterance_secs = std::env::var("MAX_UTTERANCE_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v >= 2)
            .unwrap_or(defaults.max_utterance_secs);
        let barge_in_enabled = !matches!(
            std::env::var("BARGE_IN_ENABLED").ok().as_deref(),
            Some("false") | Some("0")
        );
        let barge_in_frames = std::env::var("BARGE_IN_FRAMES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&v| v >= 1)
            .unwrap_or(defaults.barge_in_frames);
        let barge_in_rms_threshold = std::env::var("BARGE_IN_RMS_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|&v| v > 0.0 && v < 1.0)
            .unwrap_or(defaults.barge_in_rms_threshold);

        Self {
            silence_ms,
            max_utterance_secs,
            barge_in_enabled,
            barge_in_frames,
            barge_in_rms_threshold,
            post_tts_cooldown_frames: if playback_enabled {
                defaults.post_tts_cooldown_frames
            } else {
                0
            },
            post_wake_suppress_frames: if playback_enabled {
                defaults.post_wake_suppress_frames
            } else {
                0
            },
        }
    }

    fn silence_frames(&self) -> usize {
        self.silence_ms.div_ceil(VAD_FRAME_MS).max(1) as usize
    }

    fn max_recording_frames(&self) -> usize {
        ((self.max_utterance_secs * 1000) / VAD_FRAME_MS).max(1) as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandsFreeState {
    Listening,
    Recording,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HandsFreeAction {
    WakeDetected {
        trace_id: String,
        keyword: String,
        confidence: f32,
        engine: WakeEngineKind,
    },
    BargeInDetected {
        new_trace_id: String,
        reason: CancelReason,
    },
    UtteranceReady {
        trace_id: String,
        pcm_bytes: Vec<u8>,
    },
    UtteranceDiscarded {
        trace_id: String,
    },
}

const PRE_ROLL_FRAMES: usize = 6;
const NO_SPEECH_TIMEOUT_FRAMES: usize = 90; // ~2.9s after wake if user says nothing

pub struct HandsFreeProcessor {
    vad: Box<dyn VadEngine>,
    wake: Box<dyn WakeWordEngine>,
    config: HandsFreeConfig,
    state: HandsFreeState,
    pre_roll: VecDeque<Vec<f32>>,
    active_trace_id: Option<String>,
    recorded_samples: Vec<f32>,
    recorded_frames: usize,
    saw_speech: bool,
    silence_streak: usize,
    barge_in_streak: usize,
    was_speaking: bool,
    post_tts_cooldown: usize,
    post_wake_suppress: usize,
}

impl HandsFreeProcessor {
    pub fn new(
        vad: Box<dyn VadEngine>,
        wake: Box<dyn WakeWordEngine>,
        config: HandsFreeConfig,
    ) -> Self {
        Self {
            vad,
            wake,
            config,
            state: HandsFreeState::Listening,
            pre_roll: VecDeque::with_capacity(PRE_ROLL_FRAMES),
            active_trace_id: None,
            recorded_samples: Vec::new(),
            recorded_frames: 0,
            saw_speech: false,
            silence_streak: 0,
            barge_in_streak: 0,
            was_speaking: false,
            post_tts_cooldown: 0,
            post_wake_suppress: 0,
        }
    }

    pub fn vad_engine_name(&self) -> &'static str {
        self.vad.engine_name()
    }

    #[allow(dead_code)]
    pub fn state(&self) -> HandsFreeState {
        self.state
    }

    pub fn reset(&mut self) {
        self.state = HandsFreeState::Listening;
        self.pre_roll.clear();
        self.active_trace_id = None;
        self.recorded_samples.clear();
        self.recorded_frames = 0;
        self.saw_speech = false;
        self.silence_streak = 0;
        self.barge_in_streak = 0;
        self.was_speaking = false;
        self.post_tts_cooldown = 0;
        self.post_wake_suppress = 0;
        self.vad.reset();
        self.wake.reset();
    }

    pub fn process_frame(&mut self, frame_16k: &[f32], is_speaking: bool) -> Vec<HandsFreeAction> {
        let mut actions = Vec::new();
        if frame_16k.is_empty() {
            return actions;
        }

        if self.state == HandsFreeState::Listening {
            // Handle speaking state transitions to prevent stale TTS echo / LSTM state
            // from triggering false wakes right after Jarvis stops speaking.
            if is_speaking && !self.was_speaking {
                self.wake.reset();
                self.pre_roll.clear();
                self.post_tts_cooldown = 0;
            } else if !is_speaking && self.was_speaking {
                self.vad.reset();
                self.wake.reset();
                self.pre_roll.clear();
                self.barge_in_streak = 0;
                self.post_tts_cooldown = self.config.post_tts_cooldown_frames;
            }
            self.was_speaking = is_speaking;

            if is_speaking {
                if self.pre_roll.len() >= PRE_ROLL_FRAMES {
                    self.pre_roll.pop_front();
                }
                self.pre_roll.push_back(frame_16k.to_vec());

                if self.config.barge_in_enabled {
                    let rms = compute_rms(frame_16k);
                    let speech = self.vad.is_speech(frame_16k);
                    if rms >= self.config.barge_in_rms_threshold && speech {
                        self.barge_in_streak += 1;
                        if self.barge_in_streak >= self.config.barge_in_frames {
                            self.barge_in_streak = 0;
                            self.was_speaking = false;
                            let new_trace_id = Uuid::now_v7().to_string();
                            self.begin_recording(new_trace_id.clone(), true, 0);
                            actions.push(HandsFreeAction::BargeInDetected {
                                new_trace_id,
                                reason: CancelReason::BargeIn,
                            });
                        }
                    } else {
                        self.barge_in_streak = 0;
                    }
                } else {
                    self.barge_in_streak = 0;
                }
                return actions;
            }

            if self.post_tts_cooldown > 0 {
                self.post_tts_cooldown -= 1;
                return actions;
            }

            if self.pre_roll.len() >= PRE_ROLL_FRAMES {
                self.pre_roll.pop_front();
            }
            self.pre_roll.push_back(frame_16k.to_vec());

            self.barge_in_streak = 0;
            if let Some(confidence) = self.wake.detect(frame_16k) {
                let trace_id = Uuid::now_v7().to_string();
                let keyword = self.wake.keyword().to_string();
                let engine = self.wake.engine_kind();
                // In energy-fallback mode there is no separate wake keyword: the triggering
                // frames already belong to the user's utterance (copied via pre_roll).
                let saw_speech_already = engine == WakeEngineKind::Energy;
                let suppress = if saw_speech_already {
                    0
                } else {
                    self.config.post_wake_suppress_frames
                };
                self.begin_recording(trace_id.clone(), saw_speech_already, suppress);
                actions.push(HandsFreeAction::WakeDetected {
                    trace_id,
                    keyword,
                    confidence,
                    engine,
                });
            }
            return actions;
        }

        // Ignore wake-chime echo frames immediately after Ort/Manual wake acknowledgment.
        if self.post_wake_suppress > 0 {
            self.post_wake_suppress -= 1;
            return actions;
        }

        // Recording state: accumulate audio and endpoint on VAD silence or max duration.
        self.recorded_samples.extend_from_slice(frame_16k);
        self.recorded_frames += 1;

        if self.vad.is_speech(frame_16k) {
            self.saw_speech = true;
            self.silence_streak = 0;
        } else {
            self.silence_streak += 1;
        }

        let max_frames = self.config.max_recording_frames();
        let silence_limit = self.config.silence_frames();
        let should_finish = self.recorded_frames >= max_frames
            || (self.saw_speech && self.silence_streak >= silence_limit)
            || (!self.saw_speech && self.recorded_frames >= NO_SPEECH_TIMEOUT_FRAMES);

        if should_finish {
            let trace_id = self
                .active_trace_id
                .take()
                .unwrap_or_else(|| Uuid::now_v7().to_string());
            let had_speech = self.saw_speech;
            let pcm_i16: Vec<i16> = self
                .recorded_samples
                .drain(..)
                .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16)
                .collect();
            let pcm_bytes = pcm_i16_to_le_bytes(&pcm_i16);

            self.state = HandsFreeState::Listening;
            self.recorded_frames = 0;
            self.saw_speech = false;
            self.silence_streak = 0;
            self.barge_in_streak = 0;
            self.post_wake_suppress = 0;
            self.vad.reset();
            self.wake.reset();

            // Require at least 100ms of 16kHz 16-bit PCM (3200 bytes).
            if had_speech && pcm_bytes.len() >= (TARGET_SAMPLE_RATE as usize * 2) / 10 {
                actions.push(HandsFreeAction::UtteranceReady {
                    trace_id,
                    pcm_bytes,
                });
            } else {
                actions.push(HandsFreeAction::UtteranceDiscarded { trace_id });
            }
        }

        actions
    }

    fn begin_recording(
        &mut self,
        trace_id: String,
        saw_speech_already: bool,
        post_wake_suppress: usize,
    ) {
        self.state = HandsFreeState::Recording;
        self.active_trace_id = Some(trace_id);
        self.recorded_samples.clear();
        if saw_speech_already {
            for frame in self.pre_roll.drain(..) {
                self.recorded_samples.extend_from_slice(&frame);
            }
        } else {
            self.pre_roll.clear();
            self.vad.reset();
        }
        self.recorded_frames = self.recorded_samples.len() / VAD_FRAME_SAMPLES;
        self.saw_speech = saw_speech_already;
        self.silence_streak = 0;
        self.barge_in_streak = 0;
        self.post_wake_suppress = post_wake_suppress;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vad::EnergyVad;
    use crate::wake::VadFallbackWake;

    #[test]
    fn handsfree_wake_speech_and_silence_endpointing() {
        let vad = Box::new(EnergyVad::new(0.02, 2, 2));
        let wake = Box::new(VadFallbackWake::new("jarvis".to_string(), 0.02, 2));
        let cfg = HandsFreeConfig {
            silence_ms: 160, // ~5 frames of 32ms
            max_utterance_secs: 10,
            barge_in_enabled: true,
            barge_in_frames: 4,
            barge_in_rms_threshold: 0.045,
            post_tts_cooldown_frames: 0,
            post_wake_suppress_frames: 0,
        };
        let mut proc = HandsFreeProcessor::new(vad, wake, cfg);

        let silence = vec![0.0f32; VAD_FRAME_SAMPLES];
        let speech = vec![0.06f32; VAD_FRAME_SAMPLES];

        assert!(proc.process_frame(&silence, false).is_empty());
        assert!(proc.process_frame(&speech, false).is_empty());

        // 2nd speech frame triggers wake.
        let wake_actions = proc.process_frame(&speech, false);
        assert_eq!(wake_actions.len(), 1);
        let wake_trace = match &wake_actions[0] {
            HandsFreeAction::WakeDetected { trace_id, .. } => trace_id.clone(),
            other => panic!("expected WakeDetected, got {other:?}"),
        };
        assert_eq!(proc.state(), HandsFreeState::Recording);

        // Continue speaking for 4 frames.
        for _ in 0..4 {
            assert!(proc.process_frame(&speech, false).is_empty());
        }

        // Feed silence until endpointing completes (hangover 2 + silence 5).
        let mut utterance = None;
        for _ in 0..12 {
            let acts = proc.process_frame(&silence, false);
            if !acts.is_empty() {
                utterance = Some(acts);
                break;
            }
        }

        let acts = utterance.expect("expected UtteranceReady after silence");
        assert_eq!(proc.state(), HandsFreeState::Listening);
        match &acts[0] {
            HandsFreeAction::UtteranceReady {
                trace_id,
                pcm_bytes,
            } => {
                assert_eq!(trace_id, &wake_trace);
                assert!(!pcm_bytes.is_empty());
            }
            other => panic!("expected UtteranceReady, got {other:?}"),
        }
    }

    #[test]
    fn handsfree_barge_in_ignores_echo_and_triggers_on_sustained_loud_speech() {
        let vad = Box::new(EnergyVad::new(0.015, 2, 2));
        let wake = Box::new(VadFallbackWake::new("jarvis".to_string(), 0.02, 2));
        let cfg = HandsFreeConfig {
            silence_ms: 160,
            max_utterance_secs: 10,
            barge_in_enabled: true,
            barge_in_frames: 4,
            barge_in_rms_threshold: 0.05,
            post_tts_cooldown_frames: 0,
            post_wake_suppress_frames: 0,
        };
        let mut proc = HandsFreeProcessor::new(vad, wake, cfg);

        let echo = vec![0.02f32; VAD_FRAME_SAMPLES];
        let loud = vec![0.08f32; VAD_FRAME_SAMPLES];

        // Echo below barge_in_rms_threshold never triggers barge-in.
        for _ in 0..10 {
            assert!(proc.process_frame(&echo, true).is_empty());
        }

        // 3 loud frames (< 4) do not trigger barge-in.
        for _ in 0..3 {
            assert!(proc.process_frame(&loud, true).is_empty());
        }

        // 4th consecutive loud speech frame triggers barge-in and switches to Recording.
        let acts = proc.process_frame(&loud, true);
        assert_eq!(acts.len(), 1);
        assert!(matches!(
            acts[0],
            HandsFreeAction::BargeInDetected {
                reason: CancelReason::BargeIn,
                ..
            }
        ));
        assert_eq!(proc.state(), HandsFreeState::Recording);
    }

    #[test]
    fn energy_wake_preserves_short_utterance_without_extra_post_wake_speech() {
        let vad = Box::new(EnergyVad::new(0.02, 2, 1));
        let wake = Box::new(VadFallbackWake::new("jarvis".to_string(), 0.02, 4));
        let cfg = HandsFreeConfig {
            silence_ms: 128, // 4 frames
            max_utterance_secs: 10,
            barge_in_enabled: true,
            barge_in_frames: 4,
            barge_in_rms_threshold: 0.045,
            post_tts_cooldown_frames: 0,
            post_wake_suppress_frames: 0,
        };
        let mut proc = HandsFreeProcessor::new(vad, wake, cfg);

        let speech = vec![0.06f32; VAD_FRAME_SAMPLES];
        let silence = vec![0.0f32; VAD_FRAME_SAMPLES];

        // 4 speech frames (~128ms) trigger Energy wake; user then stops speaking immediately.
        for _ in 0..3 {
            assert!(proc.process_frame(&speech, false).is_empty());
        }
        let wake_acts = proc.process_frame(&speech, false);
        assert!(matches!(
            wake_acts.as_slice(),
            [HandsFreeAction::WakeDetected { .. }]
        ));

        // Silence should endpoint promptly and emit UtteranceReady instead of discarding.
        let mut ready = false;
        for _ in 0..10 {
            let acts = proc.process_frame(&silence, false);
            if matches!(acts.as_slice(), [HandsFreeAction::UtteranceReady { .. }]) {
                ready = true;
                break;
            }
        }
        assert!(ready, "expected short utterance to emit UtteranceReady");
    }

    struct StubOrtWake {
        armed: bool,
    }

    impl WakeWordEngine for StubOrtWake {
        fn detect(&mut self, _frame_16k: &[f32]) -> Option<f32> {
            if self.armed {
                self.armed = false;
                Some(0.95)
            } else {
                None
            }
        }

        fn reset(&mut self) {}

        fn keyword(&self) -> &str {
            "jarvis"
        }

        fn engine_kind(&self) -> WakeEngineKind {
            WakeEngineKind::Ort
        }
    }

    #[test]
    fn ort_wake_discards_when_user_says_nothing_after_keyword() {
        let vad = Box::new(EnergyVad::new(0.02, 2, 1));
        let wake = Box::new(StubOrtWake { armed: true });
        let cfg = HandsFreeConfig::default();
        let suppress = cfg.post_wake_suppress_frames;
        let mut proc = HandsFreeProcessor::new(vad, wake, cfg);
        let silence = vec![0.0f32; VAD_FRAME_SAMPLES];

        let wake_acts = proc.process_frame(&silence, false);
        assert!(matches!(
            wake_acts.as_slice(),
            [HandsFreeAction::WakeDetected {
                engine: WakeEngineKind::Ort,
                ..
            }]
        ));

        let mut discarded = false;
        for _ in 0..(NO_SPEECH_TIMEOUT_FRAMES + suppress + 2) {
            let acts = proc.process_frame(&silence, false);
            if matches!(
                acts.as_slice(),
                [HandsFreeAction::UtteranceDiscarded { .. }]
            ) {
                discarded = true;
                break;
            }
        }
        assert!(
            discarded,
            "expected UtteranceDiscarded when silent after Ort wake"
        );
    }

    #[test]
    fn post_tts_cooldown_and_post_wake_suppress_block_echo() {
        // 1. Post-TTS cooldown ignores speaker tail echo right after is_speaking becomes false.
        let vad = Box::new(EnergyVad::new(0.02, 2, 1));
        let wake = Box::new(VadFallbackWake::new("jarvis".to_string(), 0.02, 2));
        let cfg = HandsFreeConfig {
            post_tts_cooldown_frames: 4,
            ..HandsFreeConfig::default()
        };
        let mut proc = HandsFreeProcessor::new(vad, wake, cfg);
        let echo = vec![0.03f32; VAD_FRAME_SAMPLES];

        assert!(proc.process_frame(&echo, true).is_empty());
        // First 4 frames after TTS stops must be suppressed.
        for _ in 0..4 {
            assert!(proc.process_frame(&echo, false).is_empty());
        }
        // Subsequent speech triggers normally.
        assert!(proc.process_frame(&echo, false).is_empty());
        let acts = proc.process_frame(&echo, false);
        assert!(matches!(
            acts.as_slice(),
            [HandsFreeAction::WakeDetected { .. }]
        ));

        // 2. Post-wake chime suppression ignores loud chime echo in Ort mode.
        let vad2 = Box::new(EnergyVad::new(0.015, 2, 1));
        let wake2 = Box::new(StubOrtWake { armed: true });
        let cfg2 = HandsFreeConfig {
            post_wake_suppress_frames: 5,
            ..HandsFreeConfig::default()
        };
        let mut proc2 = HandsFreeProcessor::new(vad2, wake2, cfg2);
        let silence = vec![0.0f32; VAD_FRAME_SAMPLES];
        let chime_echo = vec![0.1f32; VAD_FRAME_SAMPLES];

        let w = proc2.process_frame(&silence, false);
        assert!(matches!(
            w.as_slice(),
            [HandsFreeAction::WakeDetected { .. }]
        ));
        // 5 frames of chime echo must be blanked without flipping saw_speech.
        for _ in 0..5 {
            assert!(proc2.process_frame(&chime_echo, false).is_empty());
        }
        let mut discarded = false;
        for _ in 0..(NO_SPEECH_TIMEOUT_FRAMES + 2) {
            if matches!(
                proc2.process_frame(&silence, false).as_slice(),
                [HandsFreeAction::UtteranceDiscarded { .. }]
            ) {
                discarded = true;
                break;
            }
        }
        assert!(discarded, "chime echo should not falsely trigger speech");
    }
}
