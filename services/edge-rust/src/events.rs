use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::context::HostContext;

pub const SUBJECT_INPUT_TEXT: &str = "jarvis.input.text";
pub const SUBJECT_AGENT_RESPONSE: &str = "jarvis.agent.response";
pub const SUBJECT_AGENT_CONFIRM: &str = "jarvis.agent.confirm";
pub const SUBJECT_AGENT_CONFIRM_REPLY: &str = "jarvis.agent.confirm.reply";
pub const SUBJECT_AGENT_CANCEL: &str = "jarvis.agent.cancel";
pub const SUBJECT_AUDIO_WAKE: &str = "jarvis.audio.wake";
pub const SUBJECT_AUDIO_PLAY: &str = "jarvis.audio.play";
pub const SUBJECT_SYS_FOCUS: &str = "jarvis.sys.focus";
pub const SUBJECT_AGENT_DIGEST: &str = "jarvis.agent.digest";
pub const SUBJECT_SYS_STATE_EDGE: &str = "jarvis.sys.state.edge-rust";
pub const SUBJECT_SYS_STATE_ALL: &str = "jarvis.sys.state.>";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low,
    Normal,
    High,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub trace_id: String,
    pub timestamp: String,
    pub source: String,
    pub priority: Priority,
    pub payload: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputTextPayload {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<HostContext>,
}

impl Envelope {
    pub fn new_input_text(text: &str) -> Self {
        Self::new_input_text_with_context(text, None)
    }

    pub fn new_input_text_with_context(text: &str, context: Option<HostContext>) -> Self {
        let mut payload = Map::new();
        payload.insert("text".to_string(), Value::String(text.to_string()));
        if let Some(ctx) = context {
            if let Ok(value) = serde_json::to_value(ctx) {
                payload.insert("context".to_string(), value);
            }
        }
        Self {
            trace_id: Uuid::now_v7().to_string(),
            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            source: "edge-rust/cli".to_string(),
            priority: Priority::Normal,
            payload,
        }
    }

    pub fn new_state_heartbeat(status: &str, uptime_sec: u64, mode: &str) -> Self {
        let mut payload = Map::new();
        payload.insert("status".to_string(), Value::String(status.to_string()));
        payload.insert(
            "service".to_string(),
            Value::String("edge-rust".to_string()),
        );
        payload.insert("uptime_sec".to_string(), Value::from(uptime_sec));
        payload.insert("mode".to_string(), Value::String(mode.to_string()));
        Self {
            trace_id: Uuid::now_v7().to_string(),
            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            source: "edge-rust/cli".to_string(),
            priority: Priority::Low,
            payload,
        }
    }

    #[allow(dead_code)]
    pub fn new_state(status: &str) -> Self {
        Self::new_state_heartbeat(status, 0, "cli")
    }

    pub fn new_confirm_reply(
        trace_id: &str,
        confirm_id: &str,
        decision: ConfirmDecision,
        reason: Option<&str>,
    ) -> Self {
        let mut payload = Map::new();
        payload.insert(
            "confirm_id".to_string(),
            Value::String(confirm_id.to_string()),
        );
        payload.insert(
            "decision".to_string(),
            Value::String(decision.as_str().to_string()),
        );
        if let Some(r) = reason {
            let trimmed = r.trim();
            if !trimmed.is_empty() {
                payload.insert("reason".to_string(), Value::String(trimmed.to_string()));
            }
        }
        Self {
            trace_id: trace_id.to_string(),
            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            source: "edge-rust/tui".to_string(),
            priority: Priority::High,
            payload,
        }
    }

    pub fn new_audio_wake(
        trace_id: &str,
        keyword: &str,
        confidence: f32,
        engine: WakeEngineKind,
    ) -> Self {
        let mut payload = Map::new();
        payload.insert("keyword".to_string(), Value::String(keyword.to_string()));
        let safe_conf = if confidence.is_finite() {
            confidence.clamp(0.0, 1.0)
        } else {
            0.0
        };
        payload.insert("confidence".to_string(), Value::from(safe_conf as f64));
        payload.insert(
            "engine".to_string(),
            Value::String(engine.as_str().to_string()),
        );
        Self {
            trace_id: trace_id.to_string(),
            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            source: "edge-rust/voice".to_string(),
            priority: Priority::High,
            payload,
        }
    }

    pub fn new_agent_cancel(target_trace_id: &str, reason: CancelReason) -> Self {
        let mut payload = Map::new();
        payload.insert(
            "target_trace_id".to_string(),
            Value::String(target_trace_id.to_string()),
        );
        payload.insert(
            "reason".to_string(),
            Value::String(reason.as_str().to_string()),
        );
        Self {
            trace_id: Uuid::now_v7().to_string(),
            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            source: "edge-rust/voice".to_string(),
            priority: Priority::High,
            payload,
        }
    }

    pub fn new_sys_focus(focus: &SysFocusPayload, source: &str) -> Self {
        let mut payload = Map::new();
        payload.insert(
            "action".to_string(),
            Value::String(focus.action.as_str().to_string()),
        );
        if let Some(enabled) = focus.enabled {
            payload.insert("enabled".to_string(), Value::Bool(enabled));
        }
        payload.insert(
            "mode".to_string(),
            Value::String(focus.mode.as_str().to_string()),
        );
        if let Some(reason) = &focus.reason {
            let trimmed = reason.trim();
            if !trimmed.is_empty() {
                payload.insert("reason".to_string(), Value::String(trimmed.to_string()));
            }
        }
        if let Some(dur) = focus.duration_min {
            payload.insert("duration_min".to_string(), Value::from(dur));
        }
        Self {
            trace_id: Uuid::now_v7().to_string(),
            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            source: source.to_string(),
            priority: Priority::Normal,
            payload,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FocusAction {
    Set,
    Toggle,
    Digest,
}

impl FocusAction {
    pub fn as_str(self) -> &'static str {
        match self {
            FocusAction::Set => "set",
            FocusAction::Toggle => "toggle",
            FocusAction::Digest => "digest",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FocusModeSource {
    Manual,
    Auto,
}

impl FocusModeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            FocusModeSource::Manual => "manual",
            FocusModeSource::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SysFocusPayload {
    pub action: FocusAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    pub mode: FocusModeSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_min: Option<u64>,
}

#[allow(dead_code)]
pub fn parse_sys_focus(bytes: &[u8]) -> Result<(Envelope, SysFocusPayload), String> {
    let env: Envelope =
        serde_json::from_slice(bytes).map_err(|err| format!("invalid sys.focus JSON: {err}"))?;
    let action_str = env
        .payload
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "sys.focus missing payload.action".to_string())?;
    let action = match action_str {
        "set" => FocusAction::Set,
        "toggle" => FocusAction::Toggle,
        "digest" => FocusAction::Digest,
        other => return Err(format!("sys.focus invalid payload.action: {other}")),
    };
    let mode_str = env
        .payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| "sys.focus missing payload.mode".to_string())?;
    let mode = match mode_str {
        "manual" => FocusModeSource::Manual,
        "auto" => FocusModeSource::Auto,
        other => return Err(format!("sys.focus invalid payload.mode: {other}")),
    };
    let enabled = match env.payload.get("enabled") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err("sys.focus payload.enabled must be a boolean".to_string()),
    };
    if action == FocusAction::Set && enabled.is_none() {
        return Err("sys.focus requires payload.enabled when action=set".to_string());
    }
    let reason = match env.payload.get("reason") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("sys.focus payload.reason must be a string".to_string()),
    };
    let duration_min = match env.payload.get("duration_min") {
        None => None,
        Some(Value::Number(n)) => {
            let val = n.as_u64().ok_or_else(|| {
                "sys.focus payload.duration_min must be an integer >= 0".to_string()
            })?;
            if val > crate::focus::MAX_FOCUS_DURATION_MIN {
                return Err(format!(
                    "sys.focus payload.duration_min must be <= {}",
                    crate::focus::MAX_FOCUS_DURATION_MIN
                ));
            }
            Some(val)
        }
        Some(_) => return Err("sys.focus payload.duration_min must be an integer".to_string()),
    };

    Ok((
        env,
        SysFocusPayload {
            action,
            enabled,
            mode,
            reason,
            duration_min,
        },
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestKind {
    UrgentAlert,
    Digest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProactivePriority {
    Low,
    Normal,
    High,
    Urgent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DigestItem {
    pub app: String,
    pub title: String,
    pub priority: ProactivePriority,
    pub timestamp: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDigestEvent {
    pub trace_id: String,
    pub kind: DigestKind,
    pub count: u64,
    pub summary: String,
    pub items: Vec<DigestItem>,
    pub model: String,
}

pub fn parse_agent_digest(bytes: &[u8]) -> Result<AgentDigestEvent, String> {
    let env: Envelope =
        serde_json::from_slice(bytes).map_err(|err| format!("invalid agent.digest JSON: {err}"))?;

    let kind_str = env
        .payload
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "agent.digest missing payload.kind".to_string())?;
    let kind = match kind_str {
        "urgent_alert" => DigestKind::UrgentAlert,
        "digest" => DigestKind::Digest,
        other => return Err(format!("agent.digest invalid payload.kind: {other}")),
    };

    let count = env
        .payload
        .get("count")
        .and_then(Value::as_u64)
        .ok_or_else(|| "agent.digest missing integer payload.count".to_string())?;

    let summary = env
        .payload
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "agent.digest missing non-empty payload.summary".to_string())?
        .to_string();

    let items_val = env
        .payload
        .get("items")
        .ok_or_else(|| "agent.digest missing payload.items".to_string())?;
    let items: Vec<DigestItem> = serde_json::from_value(items_val.clone())
        .map_err(|err| format!("agent.digest invalid payload.items: {err}"))?;
    if count != items.len() as u64 {
        return Err(format!(
            "agent.digest count ({count}) does not match items length ({})",
            items.len()
        ));
    }
    for item in &items {
        if item.app.trim().is_empty() || item.title.trim().is_empty() {
            return Err("agent.digest item app and title must not be empty".to_string());
        }
        chrono::DateTime::parse_from_rfc3339(&item.timestamp)
            .map_err(|err| format!("agent.digest item invalid RFC3339 timestamp: {err}"))?;
    }

    let model = env
        .payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "agent.digest missing non-empty payload.model".to_string())?
        .to_string();

    Ok(AgentDigestEvent {
        trace_id: env.trace_id,
        kind,
        count,
        summary,
        items,
        model,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeEngineKind {
    Ort,
    Energy,
    Manual,
}

impl WakeEngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            WakeEngineKind::Ort => "ort",
            WakeEngineKind::Energy => "energy",
            WakeEngineKind::Manual => "manual",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "ort" => Some(WakeEngineKind::Ort),
            "energy" => Some(WakeEngineKind::Energy),
            "manual" => Some(WakeEngineKind::Manual),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    BargeIn,
    UserStop,
    NewInput,
}

impl CancelReason {
    pub fn as_str(self) -> &'static str {
        match self {
            CancelReason::BargeIn => "barge_in",
            CancelReason::UserStop => "user_stop",
            CancelReason::NewInput => "new_input",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "barge_in" => Some(CancelReason::BargeIn),
            "user_stop" => Some(CancelReason::UserStop),
            "new_input" => Some(CancelReason::NewInput),
            _ => None,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub struct AudioWakeEvent {
    pub trace_id: String,
    pub keyword: String,
    pub confidence: f32,
    pub engine: WakeEngineKind,
}

#[allow(dead_code)]
pub fn parse_audio_wake(bytes: &[u8]) -> Result<AudioWakeEvent, String> {
    let env: Envelope =
        serde_json::from_slice(bytes).map_err(|err| format!("invalid audio.wake JSON: {err}"))?;

    let keyword = env
        .payload
        .get("keyword")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "audio.wake missing payload.keyword".to_string())?
        .to_string();

    let confidence_raw = env
        .payload
        .get("confidence")
        .and_then(Value::as_f64)
        .ok_or_else(|| "audio.wake missing payload.confidence".to_string())?;
    if !(0.0..=1.0).contains(&confidence_raw) {
        return Err("audio.wake payload.confidence must be between 0 and 1".to_string());
    }

    let engine_str = env
        .payload
        .get("engine")
        .and_then(Value::as_str)
        .ok_or_else(|| "audio.wake missing payload.engine".to_string())?;
    let engine = WakeEngineKind::parse(engine_str)
        .ok_or_else(|| format!("audio.wake invalid payload.engine: {engine_str}"))?;

    Ok(AudioWakeEvent {
        trace_id: env.trace_id,
        keyword,
        confidence: confidence_raw as f32,
        engine,
    })
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCancelEvent {
    pub trace_id: String,
    pub target_trace_id: String,
    pub reason: CancelReason,
}

#[allow(dead_code)]
pub fn parse_agent_cancel(bytes: &[u8]) -> Result<AgentCancelEvent, String> {
    let env: Envelope =
        serde_json::from_slice(bytes).map_err(|err| format!("invalid agent.cancel JSON: {err}"))?;

    let target_trace_id = env
        .payload
        .get("target_trace_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "agent.cancel missing payload.target_trace_id".to_string())?
        .to_string();

    let reason_str = env
        .payload
        .get("reason")
        .and_then(Value::as_str)
        .ok_or_else(|| "agent.cancel missing payload.reason".to_string())?;
    let reason = CancelReason::parse(reason_str)
        .ok_or_else(|| format!("agent.cancel invalid payload.reason: {reason_str}"))?;

    Ok(AgentCancelEvent {
        trace_id: env.trace_id,
        target_trace_id,
        reason,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmDecision {
    Approve,
    Deny,
}

impl ConfirmDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            ConfirmDecision::Approve => "approve",
            ConfirmDecision::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmRequest {
    pub trace_id: String,
    pub confirm_id: String,
    pub tool: String,
    pub access: String,
    pub arguments_pretty: String,
    pub timeout_sec: u64,
    pub summary: String,
}

pub fn parse_agent_confirm(bytes: &[u8]) -> Result<ConfirmRequest, String> {
    let env: Envelope = serde_json::from_slice(bytes)
        .map_err(|err| format!("invalid agent.confirm JSON: {err}"))?;

    let confirm_id = env
        .payload
        .get("confirm_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "agent.confirm missing payload.confirm_id".to_string())?
        .to_string();

    let tool = env
        .payload
        .get("tool")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "agent.confirm missing payload.tool".to_string())?
        .to_string();

    let access = env
        .payload
        .get("access")
        .and_then(Value::as_str)
        .unwrap_or("destructive")
        .to_string();

    let arguments_pretty = match env.payload.get("arguments") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()),
        None => "{}".to_string(),
    };

    let timeout_sec = env
        .payload
        .get("timeout_sec")
        .and_then(Value::as_u64)
        .filter(|&t| t > 0)
        .unwrap_or(30);

    let summary = env
        .payload
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    Ok(ConfirmRequest {
        trace_id: env.trace_id,
        confirm_id,
        tool,
        access,
        arguments_pretty,
        timeout_sec,
        summary,
    })
}

#[allow(dead_code)]
pub fn parse_input_text(bytes: &[u8]) -> Result<(Envelope, InputTextPayload), String> {
    let env: Envelope =
        serde_json::from_slice(bytes).map_err(|err| format!("invalid input.text JSON: {err}"))?;

    let text = env
        .payload
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "input.text missing non-empty payload.text".to_string())?
        .to_string();

    let context = match env.payload.get("context") {
        None => None,
        Some(Value::Null) => {
            return Err("input.text payload.context must be an object, not null".to_string());
        }
        Some(value) => {
            let ctx_obj = value
                .as_object()
                .ok_or_else(|| "input.text payload.context must be an object".to_string())?;
            for (k, v) in ctx_obj {
                if v.is_null() {
                    return Err(format!("input.text payload.context.{k} must not be null"));
                }
            }
            if let Some(win_val) = ctx_obj.get("active_window") {
                let win_obj = win_val.as_object().ok_or_else(|| {
                    "input.text payload.context.active_window must be an object".to_string()
                })?;
                for (k, v) in win_obj {
                    if v.is_null() {
                        return Err(format!(
                            "input.text payload.context.active_window.{k} must not be null"
                        ));
                    }
                }
            }
            let ctx: HostContext = serde_json::from_value(value.clone())
                .map_err(|err| format!("input.text invalid payload.context: {err}"))?;
            if ctx.sources.is_empty() {
                return Err("input.text payload.context.sources must not be empty".to_string());
            }
            let mut seen = std::collections::HashSet::with_capacity(ctx.sources.len());
            for src in &ctx.sources {
                if !seen.insert(*src) {
                    return Err(format!(
                        "input.text payload.context.sources contains duplicate entry: {:?}",
                        src
                    ));
                }
            }
            let has_clip = seen.contains(&crate::context::ContextSource::Clipboard);
            let has_win = seen.contains(&crate::context::ContextSource::ActiveWindow);
            let has_ocr = seen.contains(&crate::context::ContextSource::Ocr);
            if has_clip != ctx.clipboard.is_some()
                || has_win != ctx.active_window.is_some()
                || has_ocr != ctx.ocr_text.is_some()
            {
                return Err(
                    "input.text payload.context fields must match payload.context.sources"
                        .to_string(),
                );
            }
            Some(ctx)
        }
    };

    Ok((env, InputTextPayload { text, context }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentReply {
    pub text: String,
    pub seq: u64,
    pub is_final: bool,
    pub model: Option<String>,
    pub iterations: Option<u64>,
    pub error: Option<String>,
}

pub fn parse_agent_response(bytes: &[u8]) -> Result<(Envelope, AgentReply), String> {
    let env: Envelope =
        serde_json::from_slice(bytes).map_err(|err| format!("invalid envelope JSON: {err}"))?;

    let text = env
        .payload
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let seq = env.payload.get("seq").and_then(Value::as_u64).unwrap_or(0);

    let is_final = env
        .payload
        .get("is_final")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let model = env
        .payload
        .get("model")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let iterations = env.payload.get("iterations").and_then(Value::as_u64);

    let error = env
        .payload
        .get("error")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let reply = AgentReply {
        text,
        seq,
        is_final,
        model,
        iterations,
        error,
    };

    Ok((env, reply))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPlayMeta {
    pub audio_id: String,
    pub seq: u64,
    pub is_final: bool,
    pub sample_rate: u32,
}

pub fn parse_audio_play(bytes: &[u8]) -> Result<(Envelope, AudioPlayMeta), String> {
    let env: Envelope =
        serde_json::from_slice(bytes).map_err(|err| format!("invalid audio.play JSON: {err}"))?;

    let audio_id = env
        .payload
        .get("audio_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "audio.play missing payload.audio_id".to_string())?
        .to_string();

    let seq = env.payload.get("seq").and_then(Value::as_u64).unwrap_or(0);

    let is_final = env
        .payload
        .get("is_final")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let sample_rate = env
        .payload
        .get("sample_rate")
        .and_then(Value::as_u64)
        .filter(|&r| r > 0)
        .unwrap_or(22_050) as u32;

    Ok((
        env,
        AudioPlayMeta {
            audio_id,
            seq,
            is_final,
            sample_rate,
        },
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysStateEvent {
    pub service: String,
    pub status: String,
    pub uptime_sec: u64,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub focus_mode: Option<bool>,
    pub focus_reason: Option<String>,
    pub pending_digest_count: Option<u64>,
}

pub fn parse_sys_state(subject: &str, bytes: &[u8]) -> Result<SysStateEvent, String> {
    let env: Envelope =
        serde_json::from_slice(bytes).map_err(|err| format!("invalid sys.state JSON: {err}"))?;

    let subject_svc = subject
        .strip_prefix("jarvis.sys.state.")
        .unwrap_or("")
        .trim();
    let service = env
        .payload
        .get("service")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            if !subject_svc.is_empty() {
                subject_svc.to_string()
            } else {
                env.source
                    .split('/')
                    .next()
                    .unwrap_or("unknown")
                    .to_string()
            }
        });

    let status = env
        .payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("ready")
        .to_string();

    let uptime_sec = env
        .payload
        .get("uptime_sec")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let model = env
        .payload
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| env.payload.get("stt_model").and_then(Value::as_str))
        .map(ToOwned::to_owned);

    let mode = env
        .payload
        .get("mode")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let focus_mode = env.payload.get("focus_mode").and_then(Value::as_bool);

    let focus_reason = env
        .payload
        .get("focus_reason")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let pending_digest_count = env
        .payload
        .get("pending_digest_count")
        .and_then(Value::as_u64);

    Ok(SysStateEvent {
        service,
        status,
        uptime_sec,
        model,
        mode,
        focus_mode,
        focus_reason,
        pending_digest_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_input_text_generates_uuidv7_and_valid_envelope() {
        let env = Envelope::new_input_text("hello jarvis");
        let parsed_uuid = Uuid::parse_str(&env.trace_id).expect("trace_id must be valid UUID");
        assert_eq!(parsed_uuid.get_version_num(), 7);

        chrono::DateTime::parse_from_rfc3339(&env.timestamp)
            .expect("timestamp must be valid RFC3339");
        assert_eq!(env.source, "edge-rust/cli");
        assert_eq!(env.priority, Priority::Normal);
        assert_eq!(
            env.payload.get("text").and_then(Value::as_str),
            Some("hello jarvis")
        );

        let serialized = serde_json::to_vec(&env).expect("serialize envelope");
        let round_trip: Envelope =
            serde_json::from_slice(&serialized).expect("deserialize envelope");
        assert_eq!(round_trip.trace_id, env.trace_id);
    }

    #[test]
    fn envelope_rejects_unknown_top_level_field() {
        let raw = r#"{
            "trace_id": "019af000-0000-7000-8000-000000000001",
            "timestamp": "2026-12-06T17:30:00Z",
            "source": "edge-rust/cli",
            "priority": "normal",
            "payload": {"text": "hi"},
            "unexpected": true
        }"#;

        let res = serde_json::from_str::<Envelope>(raw);
        assert!(res.is_err(), "expected unknown top-level field to fail");
    }

    #[test]
    fn parse_agent_response_extracts_success_and_error() {
        let ok_raw = br#"{
            "trace_id": "019af000-0000-7000-8000-000000000001",
            "timestamp": "2026-12-06T17:30:05Z",
            "source": "core-go/agent",
            "priority": "normal",
            "payload": {"text": "Hello!", "model": "jarvis-fast", "iterations": 0}
        }"#;
        let (env, reply) = parse_agent_response(ok_raw).expect("parse ok reply");
        assert_eq!(env.trace_id, "019af000-0000-7000-8000-000000000001");
        assert_eq!(reply.text, "Hello!");
        assert_eq!(reply.model.as_deref(), Some("jarvis-fast"));
        assert_eq!(reply.iterations, Some(0));
        assert_eq!(reply.error, None);

        let err_raw = br#"{
            "trace_id": "019af000-0000-7000-8000-000000000002",
            "timestamp": "2026-12-06T17:30:06Z",
            "source": "core-go/agent",
            "priority": "normal",
            "payload": {"text": "", "model": "jarvis-fast", "iterations": 6, "error": "circuit breaker tripped"}
        }"#;
        let (_, err_reply) = parse_agent_response(err_raw).expect("parse err reply");
        assert_eq!(err_reply.error.as_deref(), Some("circuit breaker tripped"));
        assert_eq!(err_reply.iterations, Some(6));
    }

    #[test]
    fn parse_audio_play_extracts_metadata() {
        let raw = br#"{
            "trace_id": "019af000-0000-7000-8000-000000000003",
            "timestamp": "2026-12-06T21:00:00Z",
            "source": "ml-python/tts",
            "priority": "normal",
            "payload": {"audio_id": "019af000-0000-7000-8000-000000000003", "sample_rate": 22050, "channels": 1}
        }"#;
        let (env, meta) = parse_audio_play(raw).expect("parse audio.play");
        assert_eq!(env.trace_id, "019af000-0000-7000-8000-000000000003");
        assert_eq!(meta.audio_id, "019af000-0000-7000-8000-000000000003");
        assert_eq!(meta.seq, 0);
        assert!(meta.is_final);
        assert_eq!(meta.sample_rate, 22050);
    }

    #[test]
    fn parse_streaming_seq_and_is_final() {
        let agent_chunk = br#"{
            "trace_id": "019af000-0000-7000-8000-000000000010",
            "timestamp": "2026-12-15T22:00:00Z",
            "source": "core-go/agent",
            "priority": "normal",
            "payload": {"text": "First sentence.", "seq": 1, "is_final": false, "model": "jarvis-fast"}
        }"#;
        let (_, reply) = parse_agent_response(agent_chunk).expect("parse streaming agent chunk");
        assert_eq!(reply.seq, 1);
        assert!(!reply.is_final);
        assert_eq!(reply.text, "First sentence.");

        let audio_chunk = br#"{
            "trace_id": "019af000-0000-7000-8000-000000000010",
            "timestamp": "2026-12-15T22:00:01Z",
            "source": "ml-python/tts",
            "priority": "normal",
            "payload": {"audio_id": "019af000-0000-7000-8000-000000000010:1", "seq": 1, "is_final": false, "sample_rate": 22050, "channels": 1}
        }"#;
        let (_, meta) = parse_audio_play(audio_chunk).expect("parse streaming audio.play");
        assert_eq!(meta.audio_id, "019af000-0000-7000-8000-000000000010:1");
        assert_eq!(meta.seq, 1);
        assert!(!meta.is_final);

        let hb_raw = br#"{
            "trace_id": "core-go-heartbeat",
            "timestamp": "2026-12-15T22:00:02Z",
            "source": "core-go/daemon",
            "priority": "low",
            "payload": {"service": "core-go", "status": "ready", "uptime_sec": 30, "model": "jarvis-fast", "mode": "read_only"}
        }"#;
        let hb = parse_sys_state("jarvis.sys.state.core-go", hb_raw).expect("parse sys state");
        assert_eq!(hb.service, "core-go");
        assert_eq!(hb.status, "ready");
        assert_eq!(hb.uptime_sec, 30);
        assert_eq!(hb.model.as_deref(), Some("jarvis-fast"));
        assert_eq!(hb.mode.as_deref(), Some("read_only"));
    }

    #[test]
    fn parse_confirm_and_build_reply_preserves_trace_id() {
        let confirm_raw = br#"{
            "trace_id": "019af000-0000-7000-8000-000000000099",
            "timestamp": "2026-12-15T23:55:00Z",
            "source": "core-go/guard",
            "priority": "high",
            "payload": {
                "confirm_id": "019af000-0000-7000-8000-000000000100",
                "tool": "create_note",
                "access": "write",
                "arguments": {"path": "todo.md", "content": "buy milk"},
                "timeout_sec": 30,
                "summary": "Create todo.md"
            }
        }"#;

        let req = parse_agent_confirm(confirm_raw).expect("parse confirm request");
        assert_eq!(req.trace_id, "019af000-0000-7000-8000-000000000099");
        assert_eq!(req.confirm_id, "019af000-0000-7000-8000-000000000100");
        assert_eq!(req.tool, "create_note");
        assert_eq!(req.access, "write");
        assert_eq!(req.timeout_sec, 30);
        assert!(req.arguments_pretty.contains("todo.md"));

        let reply = Envelope::new_confirm_reply(
            &req.trace_id,
            &req.confirm_id,
            ConfirmDecision::Approve,
            Some("approved via TUI"),
        );
        let serialized = serde_json::to_vec(&reply).expect("serialize reply");
        let round_trip: Envelope = serde_json::from_slice(&serialized).expect("deserialize reply");
        assert_eq!(round_trip.trace_id, req.trace_id);
        assert_eq!(round_trip.priority, Priority::High);
        assert_eq!(
            round_trip.payload.get("confirm_id").and_then(Value::as_str),
            Some("019af000-0000-7000-8000-000000000100")
        );
        assert_eq!(
            round_trip.payload.get("decision").and_then(Value::as_str),
            Some("approve")
        );
    }

    #[test]
    fn audio_wake_and_agent_cancel_round_trip() {
        let wake_env = Envelope::new_audio_wake(
            "019af000-0000-7000-8000-000000000201",
            "jarvis",
            0.92,
            WakeEngineKind::Energy,
        );
        let wake_bytes = serde_json::to_vec(&wake_env).expect("serialize wake");
        let parsed_wake = parse_audio_wake(&wake_bytes).expect("parse wake");
        assert_eq!(parsed_wake.trace_id, "019af000-0000-7000-8000-000000000201");
        assert_eq!(parsed_wake.keyword, "jarvis");
        assert_eq!(parsed_wake.engine, WakeEngineKind::Energy);
        assert!((parsed_wake.confidence - 0.92).abs() < 1e-5);

        let nan_wake = Envelope::new_audio_wake(
            "019af000-0000-7000-8000-000000000202",
            "jarvis",
            f32::NAN,
            WakeEngineKind::Ort,
        );
        let nan_bytes = serde_json::to_vec(&nan_wake).expect("serialize nan wake");
        let parsed_nan =
            parse_audio_wake(&nan_bytes).expect("NaN confidence must normalize to 0.0");
        assert_eq!(parsed_nan.confidence, 0.0);

        let bad_wake = br#"{
            "trace_id": "t1",
            "timestamp": "2026-12-24T19:00:00Z",
            "source": "edge-rust/voice",
            "priority": "high",
            "payload": {"keyword": "jarvis", "confidence": 1.5, "engine": "ort"}
        }"#;
        assert!(parse_audio_wake(bad_wake).is_err());

        let cancel_env = Envelope::new_agent_cancel(
            "019af000-0000-7000-8000-000000000201",
            CancelReason::BargeIn,
        );
        let cancel_bytes = serde_json::to_vec(&cancel_env).expect("serialize cancel");
        let parsed_cancel = parse_agent_cancel(&cancel_bytes).expect("parse cancel");
        assert_eq!(
            parsed_cancel.target_trace_id,
            "019af000-0000-7000-8000-000000000201"
        );
        assert_eq!(parsed_cancel.reason, CancelReason::BargeIn);

        let bad_cancel = br#"{
            "trace_id": "t2",
            "timestamp": "2026-12-24T19:00:00Z",
            "source": "edge-rust/voice",
            "priority": "high",
            "payload": {"target_trace_id": "", "reason": "barge_in"}
        }"#;
        assert!(parse_agent_cancel(bad_cancel).is_err());
    }

    #[test]
    fn input_text_round_trip_with_and_without_context() {
        use crate::context::{ActiveWindowContext, ContextSource};

        let plain = Envelope::new_input_text("oi jarvis");
        assert!(!plain.payload.contains_key("context"));
        let plain_bytes = serde_json::to_vec(&plain).expect("serialize plain input.text");
        let (decoded_env, decoded_payload) =
            parse_input_text(&plain_bytes).expect("parse plain input.text");
        assert_eq!(decoded_env.trace_id, plain.trace_id);
        assert_eq!(decoded_payload.text, "oi jarvis");
        assert!(decoded_payload.context.is_none());

        let ctx = HostContext {
            sources: vec![
                ContextSource::Clipboard,
                ContextSource::ActiveWindow,
                ContextSource::Ocr,
            ],
            clipboard: Some("panic: nil pointer".to_string()),
            active_window: Some(ActiveWindowContext {
                class: "kitty".to_string(),
                title: "jarvis".to_string(),
                workspace: Some("1".to_string()),
            }),
            ocr_text: Some("ERROR 500".to_string()),
            truncated: Some(true),
        };
        let with_ctx = Envelope::new_input_text_with_context("Explique", Some(ctx.clone()));
        let ctx_bytes = serde_json::to_vec(&with_ctx).expect("serialize input.text with context");
        let (_, parsed_ctx_payload) =
            parse_input_text(&ctx_bytes).expect("parse input.text with context");
        assert_eq!(parsed_ctx_payload.text, "Explique");
        assert_eq!(parsed_ctx_payload.context, Some(ctx));

        let invalid_ctx = br#"{
            "trace_id": "t3",
            "timestamp": "2026-12-26T01:00:00Z",
            "source": "edge-rust/cli",
            "priority": "normal",
            "payload": {"text": "oi", "context": {"sources": []}}
        }"#;
        assert!(parse_input_text(invalid_ctx).is_err());

        let unknown_ctx_field = br#"{
            "trace_id": "t4",
            "timestamp": "2026-12-26T01:00:00Z",
            "source": "edge-rust/cli",
            "priority": "normal",
            "payload": {"text": "oi", "context": {"sources": ["clipboard"], "clipboard": "x", "extra": 1}}
        }"#;
        assert!(parse_input_text(unknown_ctx_field).is_err());

        let none_ctx = Envelope::new_input_text_with_context("x", None);
        assert!(!none_ctx.payload.contains_key("context"));

        let invalid_cases: &[&[u8]] = &[
            br#"{"trace_id":"t","timestamp":"2026-12-26T01:00:00Z","source":"cli","priority":"normal","payload":{"text":"   "}}"#,
            br#"{"trace_id":"t","timestamp":"2026-12-26T01:00:00Z","source":"cli","priority":"normal","payload":{"text":"oi","context":null}}"#,
            br#"{"trace_id":"t","timestamp":"2026-12-26T01:00:00Z","source":"cli","priority":"normal","payload":{"text":"oi","context":"bad"}}"#,
            br#"{"trace_id":"t","timestamp":"2026-12-26T01:00:00Z","source":"cli","priority":"normal","payload":{"text":"oi","context":{"sources":["clipboard","clipboard"],"clipboard":"x"}}}"#,
            br#"{"trace_id":"t","timestamp":"2026-12-26T01:00:00Z","source":"cli","priority":"normal","payload":{"text":"oi","context":{"sources":["webcam"]}}}"#,
            br#"{"trace_id":"t","timestamp":"2026-12-26T01:00:00Z","source":"cli","priority":"normal","payload":{"text":"oi","context":{"sources":["clipboard"],"clipboard":null}}}"#,
            br#"{"trace_id":"t","timestamp":"2026-12-26T01:00:00Z","source":"cli","priority":"normal","payload":{"text":"oi","context":{"sources":["active_window"],"active_window":{"class":"kitty"}}}}"#,
            br#"{"trace_id":"t","timestamp":"2026-12-26T01:00:00Z","source":"cli","priority":"normal","payload":{"text":"oi","context":{"sources":["active_window"],"active_window":{"class":"kitty","title":"v","workspace":null}}}}"#,
            br#"{"trace_id":"t","timestamp":"2026-12-26T01:00:00Z","source":"cli","priority":"normal","payload":{"text":"oi","context":{"sources":["active_window"],"active_window":{"class":"kitty","title":"v","extra":1}}}}"#,
            br#"{"trace_id":"t","timestamp":"2026-12-26T01:00:00Z","source":"cli","priority":"normal","payload":{"text":"oi","context":{"sources":["clipboard"],"ocr_text":"wrong"}}}"#,
        ];
        for raw in invalid_cases {
            assert!(
                parse_input_text(raw).is_err(),
                "expected parse_input_text error for {}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[test]
    fn sys_focus_agent_digest_and_focus_heartbeat_round_trip() {
        let focus_payload = SysFocusPayload {
            action: FocusAction::Set,
            enabled: Some(true),
            mode: FocusModeSource::Manual,
            reason: Some("deep work".to_string()),
            duration_min: Some(30),
        };
        let env = Envelope::new_sys_focus(&focus_payload, "edge-rust/tui");
        let bytes = serde_json::to_vec(&env).expect("serialize sys.focus");
        let (decoded_env, parsed) = parse_sys_focus(&bytes).expect("parse sys.focus");
        assert_eq!(decoded_env.source, "edge-rust/tui");
        assert_eq!(parsed, focus_payload);

        let bad_focus = br#"{"trace_id":"t","timestamp":"2026-12-26T17:00:00Z","source":"cli","priority":"normal","payload":{"action":"set","mode":"manual"}}"#;
        assert!(parse_sys_focus(bad_focus).is_err());

        let digest_raw = br#"{
            "trace_id": "019af000-0000-7000-8000-000000000777",
            "timestamp": "2026-12-26T17:05:00Z",
            "source": "core-go/focus",
            "priority": "high",
            "payload": {
                "kind": "urgent_alert",
                "count": 1,
                "summary": "[URGENTE] n8n: Alerta de deploy",
                "items": [{
                    "app": "n8n",
                    "title": "Alerta de deploy",
                    "priority": "urgent",
                    "timestamp": "2026-12-26T17:04:59Z"
                }],
                "model": "deterministic-fallback"
            }
        }"#;
        let digest = parse_agent_digest(digest_raw).expect("parse agent.digest");
        assert_eq!(digest.kind, DigestKind::UrgentAlert);
        assert_eq!(digest.count, 1);
        assert_eq!(digest.items.len(), 1);
        assert_eq!(digest.items[0].priority, ProactivePriority::Urgent);
        assert_eq!(digest.model, "deterministic-fallback");

        let bad_digest = br#"{"trace_id":"t","timestamp":"2026-12-26T17:00:00Z","source":"core-go/focus","priority":"normal","payload":{"kind":"digest","count":1,"summary":"","items":[],"model":"jarvis-local"}}"#;
        assert!(parse_agent_digest(bad_digest).is_err());
        let bad_count = br#"{"trace_id":"t","timestamp":"2026-12-26T17:00:00Z","source":"core-go/focus","priority":"normal","payload":{"kind":"digest","count":2,"summary":"ok","items":[],"model":"jarvis-local"}}"#;
        assert!(parse_agent_digest(bad_count).is_err());
        let bad_item_ts = br#"{"trace_id":"t","timestamp":"2026-12-26T17:00:00Z","source":"core-go/focus","priority":"normal","payload":{"kind":"digest","count":1,"summary":"ok","items":[{"app":"gmail","title":"Hi","priority":"low","timestamp":"not-a-date"}],"model":"jarvis-local"}}"#;
        assert!(parse_agent_digest(bad_item_ts).is_err());
        let bad_item_empty = br#"{"trace_id":"t","timestamp":"2026-12-26T17:00:00Z","source":"core-go/focus","priority":"normal","payload":{"kind":"digest","count":1,"summary":"ok","items":[{"app":"","title":"Hi","priority":"low","timestamp":"2026-12-26T17:00:00Z"}],"model":"jarvis-local"}}"#;
        assert!(parse_agent_digest(bad_item_empty).is_err());
        let bad_dur = br#"{"trace_id":"t","timestamp":"2026-12-26T17:00:00Z","source":"cli","priority":"normal","payload":{"action":"set","enabled":true,"mode":"manual","duration_min":10081}}"#;
        assert!(parse_sys_focus(bad_dur).is_err());

        let hb_raw = br#"{
            "trace_id": "core-go-heartbeat",
            "timestamp": "2026-12-26T17:06:00Z",
            "source": "core-go/daemon",
            "priority": "low",
            "payload": {
                "service": "core-go",
                "status": "ready",
                "uptime_sec": 60,
                "model": "jarvis-fast",
                "mode": "read_only",
                "focus_mode": true,
                "focus_reason": "manual",
                "pending_digest_count": 3
            }
        }"#;
        let hb = parse_sys_state("jarvis.sys.state.core-go", hb_raw).expect("parse focus hb");
        assert_eq!(hb.focus_mode, Some(true));
        assert_eq!(hb.focus_reason.as_deref(), Some("manual"));
        assert_eq!(hb.pending_digest_count, Some(3));
    }
}
