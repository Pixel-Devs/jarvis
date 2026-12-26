use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::cursor::Show as ShowCursor;
use crossterm::event::{Event as TermEvent, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use futures::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Terminal;
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

use crate::audio::{
    play_wake_beep_async, ContinuousInputStream, RecordingSession, TARGET_SAMPLE_RATE,
};
use crate::audio_queue::AudioPlayerHandle;
use crate::context::{
    collect_host_context, max_context_field_bytes_from_env, parse_context_command,
    sanitize_error_detail, ActiveWindowContext, ContextCommand, ContextProvider, HostContext,
    HostContextProvider,
};
use crate::events::{
    parse_agent_confirm, parse_agent_digest, parse_agent_response, parse_sys_state,
    AgentDigestEvent, CancelReason, ConfirmDecision, ConfirmRequest, DigestKind, Envelope,
    FocusAction, FocusModeSource, SysFocusPayload, SUBJECT_AGENT_CONFIRM,
    SUBJECT_AGENT_CONFIRM_REPLY, SUBJECT_AGENT_DIGEST, SUBJECT_AGENT_RESPONSE, SUBJECT_INPUT_TEXT,
    SUBJECT_SYS_STATE_ALL,
};
use crate::focus::{
    format_digest_header, parse_focus_command, sanitize_digest_text, sanitize_model_label,
    AutoFocusConfig, AutoFocusTracker,
};
use crate::grpc_client;
use crate::handsfree::{HandsFreeAction, HandsFreeConfig, HandsFreeProcessor};
use crate::vad::create_vad_engine;
use crate::wake::create_wake_engine;
use crate::{publish_agent_cancel, publish_audio_wake, publish_sys_focus, AudioPlayEvent};

const HEARTBEAT_STALE_SECS: u64 = 25;
const MAX_CANCELLED_TRACES: usize = 32;
const AUTO_FOCUS_POLL_INTERVAL_SECS: u64 = 5;
const HELP_BAR_TITLE: &str =
    " Enter | /clip /win /ocr /ctx | /focus /digest ^F | ^H hf | ^R ptt | /quit ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivityState {
    Idle,
    Listening,
    Recording,
    Thinking,
    Streaming,
    Speaking,
    AwaitingApproval,
}

impl ActivityState {
    fn label(self) -> &'static str {
        match self {
            ActivityState::Idle => "[idle]",
            ActivityState::Listening => "[listening]",
            ActivityState::Recording => "[recording]",
            ActivityState::Thinking => "[thinking]",
            ActivityState::Streaming => "[streaming]",
            ActivityState::Speaking => "[speaking]",
            ActivityState::AwaitingApproval => "[approval]",
        }
    }

    fn color(self) -> Color {
        match self {
            ActivityState::Idle => Color::DarkGray,
            ActivityState::Listening => Color::Blue,
            ActivityState::Recording => Color::Red,
            ActivityState::Thinking => Color::Yellow,
            ActivityState::Streaming => Color::Cyan,
            ActivityState::Speaking => Color::Green,
            ActivityState::AwaitingApproval => Color::Magenta,
        }
    }
}

struct ServiceStatus {
    status: String,
    last_seen: Instant,
}

struct ChatEntry {
    trace_id: String,
    role: &'static str,
    model: Option<String>,
    context_badge: Option<String>,
    chunks: BTreeMap<u64, String>,
    error: Option<String>,
    is_final: bool,
}

impl ChatEntry {
    fn display_text(&self) -> String {
        if let Some(err) = &self.error {
            return format!("error: {err}");
        }
        let mut out = String::new();
        for part in self.chunks.values() {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(trimmed);
        }
        out
    }
}

enum InternalMsg {
    SttDone {
        trace_id: String,
        result: Result<String, String>,
    },
    ContextCaptured {
        capture_seq: u64,
        prompt: String,
        result: Result<(HostContext, Vec<String>), String>,
    },
    ActiveWindowPolled {
        result: Result<ActiveWindowContext, String>,
    },
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self, String> {
        enable_raw_mode().map_err(|e| format!("failed to enable raw mode: {e}"))?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(format!("failed to enter alternate screen: {err}"));
        }
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                let _ = disable_raw_mode();
                let _ = execute!(io::stdout(), LeaveAlternateScreen);
                return Err(format!("failed to create terminal: {err}"));
            }
        };
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

struct TuiApp {
    services: HashMap<String, ServiceStatus>,
    active_model: String,
    active_mode: String,
    focus_mode: bool,
    focus_reason: Option<String>,
    pending_digest_count: u64,
    entries: Vec<ChatEntry>,
    trace_to_idx: HashMap<String, usize>,
    input: String,
    scroll_offset: u16,
    auto_scroll: bool,
    activity: ActivityState,
    recording: Option<RecordingSession>,
    status_note: Option<String>,
    pending_confirms: VecDeque<(ConfirmRequest, Instant)>,
    handsfree_enabled: bool,
    vad_engine_name: String,
    handsfree_stream: Option<ContinuousInputStream>,
    active_trace_id: Option<String>,
    cancelled_traces: VecDeque<String>,
    capturing_context: bool,
    capture_seq: u64,
    capture_cancel: Option<Arc<AtomicBool>>,
}

impl TuiApp {
    fn new() -> Self {
        Self {
            services: HashMap::new(),
            active_model: "jarvis-fast".to_string(),
            active_mode: "read_only".to_string(),
            focus_mode: false,
            focus_reason: None,
            pending_digest_count: 0,
            entries: Vec::new(),
            trace_to_idx: HashMap::new(),
            input: String::new(),
            scroll_offset: 0,
            auto_scroll: true,
            activity: ActivityState::Idle,
            recording: None,
            status_note: None,
            pending_confirms: VecDeque::new(),
            handsfree_enabled: false,
            vad_engine_name: "off".to_string(),
            handsfree_stream: None,
            active_trace_id: None,
            cancelled_traces: VecDeque::with_capacity(MAX_CANCELLED_TRACES),
            capturing_context: false,
            capture_seq: 0,
            capture_cancel: None,
        }
    }

    fn begin_context_capture(&mut self) -> (u64, Arc<AtomicBool>) {
        self.cancel_context_capture();
        self.capture_seq = self.capture_seq.wrapping_add(1);
        let flag = Arc::new(AtomicBool::new(false));
        self.capturing_context = true;
        self.capture_cancel = Some(Arc::clone(&flag));
        self.status_note = Some("Capturing host context...".to_string());
        (self.capture_seq, flag)
    }

    fn cancel_context_capture(&mut self) {
        if let Some(flag) = self.capture_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        if self.capturing_context {
            self.capture_seq = self.capture_seq.wrapping_add(1);
            self.capturing_context = false;
        }
    }

    fn accept_context_capture(&mut self, capture_seq: u64) -> bool {
        if !self.capturing_context || capture_seq != self.capture_seq {
            return false;
        }
        self.capturing_context = false;
        self.capture_cancel = None;
        true
    }

    fn mark_cancelled(&mut self, trace_id: String) {
        if trace_id.is_empty() {
            return;
        }
        self.pending_confirms
            .retain(|(req, _)| req.trace_id != trace_id);
        if self.is_cancelled(&trace_id) {
            return;
        }
        if self.cancelled_traces.len() >= MAX_CANCELLED_TRACES {
            self.cancelled_traces.pop_front();
        }
        self.cancelled_traces.push_back(trace_id);
    }

    fn is_cancelled(&self, trace_id: &str) -> bool {
        self.cancelled_traces.iter().any(|t| t == trace_id)
    }

    fn push_system_note(&mut self, trace_id: String, text: String) {
        let mut chunks = BTreeMap::new();
        chunks.insert(0, text);
        self.entries.push(ChatEntry {
            trace_id,
            role: "approval",
            model: None,
            context_badge: None,
            chunks,
            error: None,
            is_final: true,
        });
        self.auto_scroll = true;
    }

    fn push_digest_event(&mut self, ev: AgentDigestEvent) {
        let header = format_digest_header(&ev);
        let summary = sanitize_digest_text(&ev.summary);
        let model = sanitize_model_label(&ev.model);
        let role = match ev.kind {
            DigestKind::UrgentAlert => "urgent",
            DigestKind::Digest => "digest",
        };
        let mut chunks = BTreeMap::new();
        chunks.insert(0, summary);
        self.entries.push(ChatEntry {
            trace_id: ev.trace_id,
            role,
            model: Some(model),
            context_badge: Some(header),
            chunks,
            error: None,
            is_final: true,
        });
        self.auto_scroll = true;
    }

    fn apply_focus_heartbeat(
        &mut self,
        focus_mode: Option<bool>,
        focus_reason: Option<&str>,
        pending_digest_count: Option<u64>,
    ) {
        if let Some(fm) = focus_mode {
            self.focus_mode = fm;
            if !fm {
                self.focus_reason = None;
            }
        }
        if let Some(raw_reason) = focus_reason {
            let trimmed = raw_reason.trim();
            self.focus_reason = (!trimmed.is_empty()).then(|| sanitize_model_label(trimmed));
        }
        if let Some(cnt) = pending_digest_count {
            self.pending_digest_count = cnt;
        }
    }

    fn maybe_set_digest_status_note(&mut self, ev: &AgentDigestEvent) {
        if !self.pending_confirms.is_empty() {
            return;
        }
        let header = format_digest_header(ev);
        if ev.kind == DigestKind::Digest
            && self
                .status_note
                .as_deref()
                .is_some_and(|n| n.starts_with("[URGENT"))
        {
            return;
        }
        self.status_note = Some(header);
    }

    fn expire_stale_confirms(&mut self) {
        while let Some((req, received_at)) = self.pending_confirms.front() {
            if received_at.elapsed() >= Duration::from_secs(req.timeout_sec) {
                let expired = self.pending_confirms.pop_front().map(|(r, _)| r);
                if let Some(r) = expired {
                    self.push_system_note(
                        r.trace_id,
                        format!("timed out awaiting approval for {}", r.tool),
                    );
                }
            } else {
                break;
            }
        }
    }

    fn push_user_message(&mut self, trace_id: String, text: String) {
        self.push_user_message_with_badge(trace_id, text, None);
    }

    fn push_user_message_with_badge(
        &mut self,
        trace_id: String,
        text: String,
        context_badge: Option<String>,
    ) {
        let mut chunks = BTreeMap::new();
        chunks.insert(0, text);
        let user_entry = ChatEntry {
            trace_id: trace_id.clone(),
            role: "you",
            model: None,
            context_badge,
            chunks,
            error: None,
            is_final: true,
        };
        let agent_key = format!("agent:{trace_id}");
        if let Some(&agent_idx) = self.trace_to_idx.get(&agent_key) {
            // Fast response arrived before STT returned: insert user prompt right before it
            // and shift tracked indices so chat order stays chronological.
            self.entries.insert(agent_idx, user_entry);
            for idx in self.trace_to_idx.values_mut() {
                if *idx >= agent_idx {
                    *idx += 1;
                }
            }
        } else {
            self.entries.push(user_entry);
        }
        self.auto_scroll = true;
    }

    fn has_agent_reply(&self, trace_id: &str) -> bool {
        self.trace_to_idx.contains_key(&format!("agent:{trace_id}"))
    }

    fn apply_agent_chunk(
        &mut self,
        trace_id: String,
        seq: u64,
        text: String,
        model: Option<String>,
        error: Option<String>,
        is_final: bool,
    ) {
        if self.is_cancelled(&trace_id) {
            return;
        }

        let is_active_trace = self.active_trace_id.is_none()
            || self.active_trace_id.as_deref() == Some(trace_id.as_str());

        if let Some(m) = &model {
            if !m.is_empty() {
                self.active_model = m.clone();
            }
        }

        let key = format!("agent:{trace_id}");
        if let Some(&idx) = self.trace_to_idx.get(&key) {
            let entry = &mut self.entries[idx];
            if !text.trim().is_empty() {
                entry.chunks.insert(seq, text);
            }
            if model.is_some() {
                entry.model = model;
            }
            if error.is_some() {
                entry.error = error;
            }
            if is_final {
                entry.is_final = true;
            }
        } else {
            let mut chunks = BTreeMap::new();
            if !text.trim().is_empty() {
                chunks.insert(seq, text);
            }
            let idx = self.entries.len();
            self.entries.push(ChatEntry {
                trace_id,
                role: "jarvis",
                model,
                context_badge: None,
                chunks,
                error,
                is_final,
            });
            self.trace_to_idx.insert(key, idx);
        }

        self.auto_scroll = true;
        if is_active_trace && self.recording.is_none() && self.activity != ActivityState::Recording
        {
            self.activity = if is_final {
                if self.handsfree_enabled {
                    ActivityState::Listening
                } else {
                    ActivityState::Idle
                }
            } else {
                ActivityState::Streaming
            };
        }
    }

    fn effective_activity(&self, is_speaking: bool) -> ActivityState {
        if !self.pending_confirms.is_empty() {
            ActivityState::AwaitingApproval
        } else if self.recording.is_some() {
            ActivityState::Recording
        } else if is_speaking {
            ActivityState::Speaking
        } else if self.handsfree_enabled && self.activity == ActivityState::Idle {
            ActivityState::Listening
        } else {
            self.activity
        }
    }

    fn service_badge(&self, name: &str) -> (&'static str, Color) {
        match self.services.get(name) {
            Some(svc) if svc.last_seen.elapsed() <= Duration::from_secs(HEARTBEAT_STALE_SECS) => {
                if svc.status == "ready" || svc.status == "online" {
                    ("online", Color::Green)
                } else {
                    ("degraded", Color::Yellow)
                }
            }
            Some(_) => ("stale", Color::Yellow),
            None => ("offline", Color::DarkGray),
        }
    }
}

pub async fn run_tui(
    client: async_nats::Client,
    grpc_url: String,
    playback_enabled: bool,
    mut audio_rx: broadcast::Receiver<AudioPlayEvent>,
    audio_player: AudioPlayerHandle,
) -> Result<(), String> {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, ShowCursor);
        default_hook(info);
    }));

    let mut resp_sub = client
        .subscribe(SUBJECT_AGENT_RESPONSE)
        .await
        .map_err(|e| format!("failed to subscribe to {SUBJECT_AGENT_RESPONSE}: {e}"))?;
    let mut confirm_sub = client
        .subscribe(SUBJECT_AGENT_CONFIRM)
        .await
        .map_err(|e| format!("failed to subscribe to {SUBJECT_AGENT_CONFIRM}: {e}"))?;
    let mut state_sub = client
        .subscribe(SUBJECT_SYS_STATE_ALL)
        .await
        .map_err(|e| format!("failed to subscribe to {SUBJECT_SYS_STATE_ALL}: {e}"))?;
    let mut digest_sub = client
        .subscribe(SUBJECT_AGENT_DIGEST)
        .await
        .map_err(|e| format!("failed to subscribe to {SUBJECT_AGENT_DIGEST}: {e}"))?;

    let mut term_guard = TerminalGuard::enter()?;
    let mut app = TuiApp::new();
    let mut term_events = EventStream::new();
    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<InternalMsg>();
    let (frame_tx, mut frame_rx) = mpsc::channel::<Vec<f32>>(128);
    let mut handsfree_proc: Option<HandsFreeProcessor> = None;
    let mut render_tick = tokio::time::interval(Duration::from_millis(100));
    let auto_focus_cfg = AutoFocusConfig::from_env();
    let mut auto_focus_enabled = auto_focus_cfg.enabled;
    let mut auto_focus_tracker = AutoFocusTracker::new(auto_focus_cfg);
    let mut auto_focus_tick =
        tokio::time::interval(Duration::from_secs(AUTO_FOCUS_POLL_INTERVAL_SECS));
    auto_focus_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let auto_focus_in_flight = Arc::new(AtomicBool::new(false));
    let auto_focus_shutdown = Arc::new(AtomicBool::new(false));
    let mut resp_open = true;
    let mut confirm_open = true;
    let mut state_open = true;
    let mut digest_open = true;

    loop {
        let speaking = audio_player.is_speaking();
        term_guard
            .terminal
            .draw(|f| draw_ui(f, &mut app, speaking))
            .map_err(|e| format!("terminal draw failed: {e}"))?;

        tokio::select! {
            _ = render_tick.tick() => {
                app.expire_stale_confirms();
            }
            _ = auto_focus_tick.tick(), if auto_focus_enabled && !auto_focus_in_flight.load(Ordering::Acquire) => {
                auto_focus_in_flight.store(true, Ordering::Release);
                let in_flight_flag = Arc::clone(&auto_focus_in_flight);
                let cancel_flag = Arc::clone(&auto_focus_shutdown);
                let tx = internal_tx.clone();
                tokio::task::spawn_blocking(move || {
                    struct ResetFlag(Arc<AtomicBool>);
                    impl Drop for ResetFlag {
                        fn drop(&mut self) {
                            self.0.store(false, Ordering::Release);
                        }
                    }
                    let _reset = ResetFlag(in_flight_flag);
                    let result = HostContextProvider::with_cancel(cancel_flag, 8192).capture_active_window();
                    let _ = tx.send(InternalMsg::ActiveWindowPolled { result });
                });
            }
            maybe_term = term_events.next() => {
                match maybe_term {
                    Some(Ok(TermEvent::Key(key))) if key.kind == KeyEventKind::Press => {
                        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                            stop_active_audio_and_cancel(&client, &mut app, &mut handsfree_proc, &audio_player).await;
                            break;
                        }
                        if key.code == KeyCode::Char('r') && key.modifiers.contains(KeyModifiers::CONTROL) {
                            toggle_ptt(&client, &mut app, &mut handsfree_proc, &mut frame_rx, &grpc_url, &audio_player, &internal_tx).await;
                            continue;
                        }
                        if key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::CONTROL) {
                            stop_active_audio_and_cancel(&client, &mut app, &mut handsfree_proc, &audio_player).await;
                            continue;
                        }
                        if key.code == KeyCode::Char('h') && key.modifiers.contains(KeyModifiers::CONTROL) {
                            toggle_handsfree(&mut app, &mut handsfree_proc, &frame_tx, &mut frame_rx, playback_enabled);
                            continue;
                        }
                        if key.code == KeyCode::Char('f') && key.modifiers.contains(KeyModifiers::CONTROL) {
                            let toggle = SysFocusPayload {
                                action: FocusAction::Toggle,
                                enabled: None,
                                mode: FocusModeSource::Manual,
                                reason: None,
                                duration_min: None,
                            };
                            match publish_sys_focus(&client, &toggle, "edge-rust/tui").await {
                                Ok(()) => app.status_note = Some("Toggling focus mode...".to_string()),
                                Err(err) => app.status_note = Some(sanitize_error_detail(&err)),
                            }
                            continue;
                        }
                        if !app.pending_confirms.is_empty() && app.input.is_empty() && key.modifiers == KeyModifiers::NONE {
                            if key.code == KeyCode::Char('y') || key.code == KeyCode::Char('Y') {
                                if let Err(err) = resolve_pending_confirm(&client, &mut app, ConfirmDecision::Approve, "approved via TUI hotkey").await {
                                    app.status_note = Some(err);
                                }
                                continue;
                            }
                            if key.code == KeyCode::Char('n') || key.code == KeyCode::Char('N') {
                                if let Err(err) = resolve_pending_confirm(&client, &mut app, ConfirmDecision::Deny, "denied via TUI hotkey").await {
                                    app.status_note = Some(err);
                                }
                                continue;
                            }
                        }
                        match key.code {
                            KeyCode::Up => {
                                app.auto_scroll = false;
                                app.scroll_offset = app.scroll_offset.saturating_sub(1);
                            }
                            KeyCode::Down => {
                                app.auto_scroll = false;
                                app.scroll_offset = app.scroll_offset.saturating_add(1);
                            }
                            KeyCode::PageUp => {
                                app.auto_scroll = false;
                                app.scroll_offset = app.scroll_offset.saturating_sub(8);
                            }
                            KeyCode::PageDown => {
                                app.auto_scroll = false;
                                app.scroll_offset = app.scroll_offset.saturating_add(8);
                            }
                            KeyCode::Backspace => {
                                app.input.pop();
                            }
                            KeyCode::Enter => {
                                let text = app.input.trim().to_string();
                                app.input.clear();
                                if text.is_empty() {
                                    continue;
                                }
                                if matches!(text.as_str(), "/quit" | "/exit") {
                                    stop_active_audio_and_cancel(&client, &mut app, &mut handsfree_proc, &audio_player).await;
                                    break;
                                }
                                if matches!(text.as_str(), "/stop" | "/s") {
                                    stop_active_audio_and_cancel(&client, &mut app, &mut handsfree_proc, &audio_player).await;
                                    continue;
                                }
                                if matches!(text.as_str(), "/handsfree" | "/hf") {
                                    toggle_handsfree(&mut app, &mut handsfree_proc, &frame_tx, &mut frame_rx, playback_enabled);
                                    continue;
                                }
                                if matches!(text.as_str(), "/ptt" | "/v") {
                                    toggle_ptt(&client, &mut app, &mut handsfree_proc, &mut frame_rx, &grpc_url, &audio_player, &internal_tx).await;
                                    continue;
                                }
                                if text == "/approve" {
                                    if let Err(err) = resolve_pending_confirm(&client, &mut app, ConfirmDecision::Approve, "approved via /approve").await {
                                        app.status_note = Some(err);
                                    }
                                    continue;
                                }
                                if text == "/deny" {
                                    if let Err(err) = resolve_pending_confirm(&client, &mut app, ConfirmDecision::Deny, "denied via /deny").await {
                                        app.status_note = Some(err);
                                    }
                                    continue;
                                }
                                if let Some(cmd) = parse_context_command(&text) {
                                    spawn_context_capture(&mut app, cmd, &internal_tx, |cancel, max_bytes| {
                                        Arc::new(HostContextProvider::with_cancel(cancel, max_bytes))
                                    });
                                    continue;
                                }
                                if let Some(focus_res) = parse_focus_command(&text) {
                                    match focus_res {
                                        Ok(payload) => {
                                            match publish_sys_focus(&client, &payload, "edge-rust/tui").await {
                                                Ok(()) => {
                                                    app.status_note = Some(format!(
                                                        "Sent focus command: {}",
                                                        payload.action.as_str()
                                                    ));
                                                }
                                                Err(err) => {
                                                    app.status_note = Some(sanitize_error_detail(&err));
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            app.status_note = Some(err);
                                        }
                                    }
                                    continue;
                                }
                                if text.starts_with('/') {
                                    app.status_note = Some(format!("Unknown command: {text}"));
                                    continue;
                                }

                                if let Err(err) = submit_prompt(&client, &mut app, &mut handsfree_proc, &audio_player, &text).await {
                                    app.status_note = Some(err);
                                }
                            }
                            KeyCode::Char(c) => {
                                app.input.push(c);
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        app.status_note = Some(format!("terminal event error: {err}"));
                    }
                    None => break,
                }
            }
            maybe_confirm = confirm_sub.next(), if confirm_open => {
                match maybe_confirm {
                    Some(msg) => {
                        if let Ok(req) = parse_agent_confirm(&msg.payload) {
                            if app.is_cancelled(&req.trace_id) {
                                continue;
                            }
                            app.status_note = Some(format!(
                                "Approval requested for {} ({})",
                                req.tool, req.access
                            ));
                            app.pending_confirms.push_back((req, Instant::now()));
                        }
                    }
                    None => {
                        confirm_open = false;
                    }
                }
            }
            maybe_resp = resp_sub.next(), if resp_open => {
                match maybe_resp {
                    Some(msg) => {
                        if let Ok((env, reply)) = parse_agent_response(&msg.payload) {
                            if app.is_cancelled(&env.trace_id) {
                                continue;
                            }
                            if reply.is_final {
                                let expected_audio_count =
                                    if reply.text.trim().is_empty() || reply.error.is_some() {
                                        reply.seq
                                    } else {
                                        reply.seq + 1
                                    };
                                audio_player
                                    .mark_final_seq(env.trace_id.clone(), expected_audio_count);
                            }
                            app.apply_agent_chunk(
                                env.trace_id,
                                reply.seq,
                                reply.text,
                                reply.model,
                                reply.error,
                                reply.is_final,
                            );
                        }
                    }
                    None => {
                        resp_open = false;
                        app.status_note = Some("NATS response stream closed".to_string());
                    }
                }
            }
            maybe_state = state_sub.next(), if state_open => {
                match maybe_state {
                    Some(msg) => {
                        if let Ok(st) = parse_sys_state(msg.subject.as_str(), &msg.payload) {
                            if let Some(m) = &st.model {
                                if st.service == "core-go" && !m.is_empty() {
                                    app.active_model = m.clone();
                                }
                            }
                            if let Some(mode) = &st.mode {
                                if st.service == "core-go" && !mode.is_empty() {
                                    app.active_mode = mode.clone();
                                }
                            }
                            if st.service == "core-go" {
                                app.apply_focus_heartbeat(
                                    st.focus_mode,
                                    st.focus_reason.as_deref(),
                                    st.pending_digest_count,
                                );
                            }
                            app.services.insert(
                                st.service,
                                ServiceStatus {
                                    status: st.status,
                                    last_seen: Instant::now(),
                                },
                            );
                        }
                    }
                    None => {
                        state_open = false;
                    }
                }
            }
            maybe_digest = digest_sub.next(), if digest_open => {
                match maybe_digest {
                    Some(msg) => {
                        if let Ok(ev) = parse_agent_digest(&msg.payload) {
                            app.maybe_set_digest_status_note(&ev);
                            app.push_digest_event(ev);
                        }
                    }
                    None => {
                        digest_open = false;
                    }
                }
            }
            audio_res = audio_rx.recv() => {
                match audio_res {
                    Ok(evt) => audio_player.enqueue(evt.trace_id, evt.meta),
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            maybe_internal = internal_rx.recv() => {
                match maybe_internal {
                    Some(InternalMsg::SttDone { trace_id, result }) => {
                        if !trace_id.is_empty()
                            && (app.is_cancelled(&trace_id)
                                || app.active_trace_id.as_deref() != Some(trace_id.as_str()))
                        {
                            continue;
                        }
                        match result {
                            Ok(transcript) => {
                                let already_replied = app.has_agent_reply(&trace_id);
                                app.push_user_message(trace_id, format!("[stt] {transcript}"));
                                if !already_replied {
                                    app.activity = ActivityState::Thinking;
                                }
                                app.status_note = None;
                            }
                            Err(err) => {
                                if !trace_id.is_empty() {
                                    if app.active_trace_id.as_deref() == Some(trace_id.as_str()) {
                                        app.active_trace_id = None;
                                    }
                                    audio_player.stop_if_trace(&trace_id);
                                }
                                app.activity = if app.handsfree_enabled {
                                    ActivityState::Listening
                                } else {
                                    ActivityState::Idle
                                };
                                app.status_note = Some(err);
                            }
                        }
                    }
                    Some(InternalMsg::ContextCaptured { capture_seq, prompt, result }) => {
                        if !app.accept_context_capture(capture_seq) {
                            continue;
                        }
                        match result {
                            Ok((ctx, warnings)) => {
                                let mut notes: Vec<String> = Vec::new();
                                if ctx.is_truncated() {
                                    notes.push("context truncated".to_string());
                                }
                                for w in warnings {
                                    notes.push(sanitize_error_detail(&w));
                                }
                                let post_note = if notes.is_empty() {
                                    None
                                } else {
                                    Some(notes.join("; "))
                                };
                                match submit_prompt_with_context(
                                    &client,
                                    &mut app,
                                    &mut handsfree_proc,
                                    &audio_player,
                                    &prompt,
                                    Some(ctx),
                                )
                                .await
                                {
                                    Ok(true) => {
                                        if post_note.is_some() {
                                            app.status_note = post_note;
                                        }
                                    }
                                    Ok(false) => {}
                                    Err(err) => {
                                        app.status_note = Some(sanitize_error_detail(&err));
                                    }
                                }
                            }
                            Err(err) => {
                                app.status_note = Some(sanitize_error_detail(&err));
                            }
                        }
                    }
                    Some(InternalMsg::ActiveWindowPolled { result })
                        if auto_focus_tracker.is_enabled() =>
                    {
                        match result {
                            Ok(win) => {
                                if let Some((matched, payload)) =
                                    auto_focus_tracker.plan_window(&win)
                                {
                                    match publish_sys_focus(&client, &payload, "edge-rust/tui-auto")
                                        .await
                                    {
                                        Ok(()) => auto_focus_tracker.commit_transition(matched),
                                        Err(err) => {
                                            app.status_note = Some(sanitize_error_detail(&err));
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                let lower = err.to_ascii_lowercase();
                                if lower.contains("unavailable") || lower.contains("not found") {
                                    auto_focus_enabled = false;
                                    app.status_note = Some(format!(
                                        "Auto-focus disabled: {}",
                                        sanitize_error_detail(&err)
                                    ));
                                }
                            }
                        }
                    }
                    Some(InternalMsg::ActiveWindowPolled { .. }) => {}
                    None => {}
                }
            }
            maybe_frame = frame_rx.recv(), if app.handsfree_enabled => {
                if let Some(frame) = maybe_frame {
                    // Pause hands-free triggers while an Approval Gate modal awaits human input,
                    // resetting processor state so pre-approval audio does not linger on resume.
                    if !app.pending_confirms.is_empty() {
                        if let Some(proc) = handsfree_proc.as_mut() {
                            proc.reset();
                        }
                        continue;
                    }
                    if let Some(proc) = handsfree_proc.as_mut() {
                        let speaking_now = audio_player.is_speaking();
                        let actions = proc.process_frame(&frame, speaking_now);
                        for action in actions {
                            match action {
                                HandsFreeAction::WakeDetected { trace_id, keyword, confidence, engine } => {
                                    app.cancel_context_capture();
                                    if let Some(prev) = app.active_trace_id.take() {
                                        app.mark_cancelled(prev.clone());
                                        let _ = publish_agent_cancel(&client, &prev, CancelReason::NewInput).await;
                                    }
                                    audio_player.stop();
                                    play_wake_beep_async(playback_enabled);
                                    app.active_trace_id = Some(trace_id.clone());
                                    app.activity = ActivityState::Recording;
                                    app.status_note = Some(format!("Wake detected ({keyword})"));
                                    if let Err(err) = publish_audio_wake(&client, &trace_id, &keyword, confidence, engine).await {
                                        app.status_note = Some(err);
                                    }
                                }
                                HandsFreeAction::BargeInDetected { new_trace_id, reason } => {
                                    app.cancel_context_capture();
                                    let target = app
                                        .active_trace_id
                                        .take()
                                        .or_else(|| audio_player.active_trace_id());
                                    audio_player.stop();
                                    if let Some(target) = target {
                                        app.mark_cancelled(target.clone());
                                        if let Err(err) = publish_agent_cancel(&client, &target, reason).await {
                                            app.status_note = Some(err);
                                        }
                                    }
                                    app.active_trace_id = Some(new_trace_id);
                                    app.activity = ActivityState::Recording;
                                    app.status_note = Some("Barge-in: listening to new command".to_string());
                                }
                                HandsFreeAction::UtteranceReady { trace_id, pcm_bytes } => {
                                    if app.is_cancelled(&trace_id)
                                        || app.active_trace_id.as_deref() != Some(trace_id.as_str())
                                    {
                                        continue;
                                    }
                                    app.activity = ActivityState::Thinking;
                                    app.status_note = Some("Transcribing hands-free audio...".to_string());
                                    // Activate trace before gRPC TranscribeStream so fast audio.play events
                                    // arriving before TranscriptResponse are never dropped.
                                    audio_player.activate_trace(trace_id.clone());
                                    let grpc = grpc_url.clone();
                                    let tx = internal_tx.clone();
                                    tokio::spawn(async move {
                                        let res = grpc_client::transcribe_pcm(
                                            &grpc,
                                            &trace_id,
                                            pcm_bytes,
                                            TARGET_SAMPLE_RATE as i32,
                                        )
                                        .await
                                        .and_then(|tr| {
                                            let trimmed = tr.text.trim().to_string();
                                            if trimmed.is_empty() {
                                                Err("STT returned empty transcript".to_string())
                                            } else {
                                                Ok(trimmed)
                                            }
                                        });
                                        let _ = tx.send(InternalMsg::SttDone {
                                            trace_id,
                                            result: res,
                                        });
                                    });
                                }
                                HandsFreeAction::UtteranceDiscarded { trace_id } => {
                                    if app.is_cancelled(&trace_id)
                                        || app.active_trace_id.as_deref() != Some(trace_id.as_str())
                                    {
                                        continue;
                                    }
                                    app.active_trace_id = None;
                                    audio_player.stop_if_trace(&trace_id);
                                    app.activity = ActivityState::Listening;
                                    app.status_note = Some("Hands-free listening".to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    auto_focus_shutdown.store(true, Ordering::Relaxed);
    drop(term_guard);
    Ok(())
}

async fn resolve_pending_confirm(
    client: &async_nats::Client,
    app: &mut TuiApp,
    decision: ConfirmDecision,
    reason: &str,
) -> Result<(), String> {
    let Some((req, _)) = app.pending_confirms.pop_front() else {
        app.status_note = Some("No pending approval gate".to_string());
        return Ok(());
    };

    let env = Envelope::new_confirm_reply(&req.trace_id, &req.confirm_id, decision, Some(reason));
    let payload = serde_json::to_vec(&env).map_err(|e| format!("serialize confirm reply: {e}"))?;

    client
        .publish(SUBJECT_AGENT_CONFIRM_REPLY, payload.into())
        .await
        .map_err(|e| format!("publish confirm reply failed: {e}"))?;
    client
        .flush()
        .await
        .map_err(|e| format!("flush confirm reply failed: {e}"))?;

    let verb = match decision {
        ConfirmDecision::Approve => "approved",
        ConfirmDecision::Deny => "denied",
    };
    app.push_system_note(
        req.trace_id,
        format!("{verb} {} ({})", req.tool, req.access),
    );
    app.status_note = Some(format!("Approval {verb} for {}", req.tool));
    Ok(())
}

async fn stop_active_audio_and_cancel(
    client: &async_nats::Client,
    app: &mut TuiApp,
    handsfree_proc: &mut Option<HandsFreeProcessor>,
    audio_player: &AudioPlayerHandle,
) {
    app.cancel_context_capture();
    let target = app
        .active_trace_id
        .take()
        .or_else(|| audio_player.active_trace_id());
    if let Some(proc) = handsfree_proc.as_mut() {
        proc.reset();
    }
    audio_player.stop();
    if app.recording.is_none() {
        app.activity = if app.handsfree_enabled {
            ActivityState::Listening
        } else {
            ActivityState::Idle
        };
    }
    if let Some(tid) = target {
        app.mark_cancelled(tid.clone());
        if let Err(err) = publish_agent_cancel(client, &tid, CancelReason::UserStop).await {
            app.status_note = Some(format!("Audio stopped (cancel warning: {err})"));
            return;
        }
    }
    app.status_note = Some("Audio & active trace stopped".to_string());
}

fn disable_handsfree(
    app: &mut TuiApp,
    handsfree_proc: &mut Option<HandsFreeProcessor>,
    frame_rx: &mut mpsc::Receiver<Vec<f32>>,
) {
    app.handsfree_enabled = false;
    app.handsfree_stream = None;
    app.vad_engine_name = "off".to_string();
    if app.activity == ActivityState::Recording && app.recording.is_none() {
        app.active_trace_id = None;
    }
    if let Some(proc) = handsfree_proc.as_mut() {
        proc.reset();
    }
    // Drain stale buffered frames so re-enabling hands-free starts with fresh mic audio.
    while frame_rx.try_recv().is_ok() {}
}

fn toggle_handsfree(
    app: &mut TuiApp,
    handsfree_proc: &mut Option<HandsFreeProcessor>,
    frame_tx: &mpsc::Sender<Vec<f32>>,
    frame_rx: &mut mpsc::Receiver<Vec<f32>>,
    playback_enabled: bool,
) {
    if app.handsfree_enabled {
        disable_handsfree(app, handsfree_proc, frame_rx);
        if app.activity == ActivityState::Listening
            || (app.activity == ActivityState::Recording && app.recording.is_none())
        {
            app.activity = ActivityState::Idle;
        }
        app.status_note = Some("Hands-free disabled".to_string());
        return;
    }

    if app.recording.is_some() {
        app.status_note = Some("Stop PTT recording before enabling hands-free".to_string());
        return;
    }

    while frame_rx.try_recv().is_ok() {}

    match ContinuousInputStream::start(frame_tx.clone()) {
        Ok(stream) => {
            let (vad_engine, vad_warn) = create_vad_engine();
            let (wake_engine, wake_warn) = create_wake_engine();
            let proc = HandsFreeProcessor::new(
                vad_engine,
                wake_engine,
                HandsFreeConfig::from_env_with_playback(playback_enabled),
            );
            app.vad_engine_name = proc.vad_engine_name().to_string();
            *handsfree_proc = Some(proc);
            app.handsfree_stream = Some(stream);
            app.handsfree_enabled = true;
            app.activity = ActivityState::Listening;
            app.status_note = vad_warn
                .or(wake_warn)
                .or_else(|| Some("Hands-free listening".to_string()));
        }
        Err(err) => {
            app.handsfree_enabled = false;
            app.status_note = Some(format!("Hands-free unavailable: {err}"));
        }
    }
}

fn spawn_context_capture<F>(
    app: &mut TuiApp,
    cmd: ContextCommand,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    make_provider: F,
) where
    F: FnOnce(Arc<AtomicBool>, usize) -> Arc<dyn ContextProvider>,
{
    if !app.pending_confirms.is_empty() {
        app.status_note =
            Some("Resolve pending approval gate before capturing host context".to_string());
        return;
    }
    if app.recording.is_some() {
        app.status_note = Some("Stop PTT recording before capturing host context".to_string());
        return;
    }
    if app.capturing_context {
        app.status_note = Some("Context capture already in progress".to_string());
        return;
    }
    let (capture_seq, cancel_flag) = app.begin_context_capture();
    let max_bytes = max_context_field_bytes_from_env();
    let provider = make_provider(cancel_flag, max_bytes);
    let tx = internal_tx.clone();
    tokio::task::spawn_blocking(move || {
        let result = collect_host_context(&*provider, &cmd.sources, max_bytes, cmd.allow_partial);
        let _ = tx.send(InternalMsg::ContextCaptured {
            capture_seq,
            prompt: cmd.prompt,
            result,
        });
    });
}

async fn submit_prompt(
    client: &async_nats::Client,
    app: &mut TuiApp,
    handsfree_proc: &mut Option<HandsFreeProcessor>,
    audio_player: &AudioPlayerHandle,
    text: &str,
) -> Result<(), String> {
    app.cancel_context_capture();
    let _ =
        submit_prompt_with_context(client, app, handsfree_proc, audio_player, text, None).await?;
    Ok(())
}

async fn submit_prompt_with_context(
    client: &async_nats::Client,
    app: &mut TuiApp,
    handsfree_proc: &mut Option<HandsFreeProcessor>,
    audio_player: &AudioPlayerHandle,
    text: &str,
    context: Option<HostContext>,
) -> Result<bool, String> {
    if app.recording.is_some() {
        app.status_note = Some("Stop PTT recording before sending a text prompt".to_string());
        return Ok(false);
    }
    if let Some(proc) = handsfree_proc.as_mut() {
        proc.reset();
    }
    if let Some(prev) = app.active_trace_id.take() {
        app.mark_cancelled(prev.clone());
        let _ = publish_agent_cancel(client, &prev, CancelReason::NewInput).await;
    }
    let badge = context.as_ref().and_then(HostContext::badge_label);
    let env = Envelope::new_input_text_with_context(text, context);
    let trace_id = env.trace_id.clone();
    let payload = serde_json::to_vec(&env).map_err(|e| format!("serialize failed: {e}"))?;

    app.active_trace_id = Some(trace_id.clone());
    audio_player.activate_trace(trace_id.clone());
    // Store only the user prompt and discreet source badge; never render raw clipboard/OCR content.
    app.push_user_message_with_badge(trace_id.clone(), text.to_string(), badge);
    app.activity = ActivityState::Thinking;
    app.status_note = None;

    if let Err(e) = client.publish(SUBJECT_INPUT_TEXT, payload.into()).await {
        app.active_trace_id = None;
        audio_player.stop_if_trace(&trace_id);
        app.activity = if app.handsfree_enabled {
            ActivityState::Listening
        } else {
            ActivityState::Idle
        };
        return Err(format!("publish failed: {e}"));
    }
    if let Err(e) = client.flush().await {
        app.active_trace_id = None;
        audio_player.stop_if_trace(&trace_id);
        app.activity = if app.handsfree_enabled {
            ActivityState::Listening
        } else {
            ActivityState::Idle
        };
        return Err(format!("flush failed: {e}"));
    }
    Ok(true)
}

async fn toggle_ptt(
    client: &async_nats::Client,
    app: &mut TuiApp,
    handsfree_proc: &mut Option<HandsFreeProcessor>,
    frame_rx: &mut mpsc::Receiver<Vec<f32>>,
    grpc_url: &str,
    audio_player: &AudioPlayerHandle,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
) {
    if let Some(session) = app.recording.take() {
        let trace_id = Uuid::now_v7().to_string();
        app.active_trace_id = Some(trace_id.clone());
        audio_player.activate_trace(trace_id.clone());
        app.activity = ActivityState::Thinking;
        app.status_note = Some("Transcribing audio...".to_string());
        let stopped = session.stop();
        let grpc = grpc_url.to_string();
        let tx = internal_tx.clone();
        tokio::spawn(async move {
            let res = match stopped {
                Ok(pcm) if pcm.is_empty() => Err("no audio captured".to_string()),
                Ok(pcm) => match grpc_client::transcribe_pcm(
                    &grpc,
                    &trace_id,
                    pcm,
                    TARGET_SAMPLE_RATE as i32,
                )
                .await
                {
                    Ok(tr) if tr.text.trim().is_empty() => {
                        Err("STT returned empty transcript".to_string())
                    }
                    Ok(tr) => Ok(tr.text.trim().to_string()),
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            };
            let _ = tx.send(InternalMsg::SttDone {
                trace_id,
                result: res,
            });
        });
        return;
    }

    if app.handsfree_enabled {
        disable_handsfree(app, handsfree_proc, frame_rx);
    }
    app.cancel_context_capture();
    if let Some(prev) = app.active_trace_id.take() {
        app.mark_cancelled(prev.clone());
        let _ = publish_agent_cancel(client, &prev, CancelReason::NewInput).await;
    }
    audio_player.stop();
    match RecordingSession::start() {
        Ok(session) => {
            app.recording = Some(session);
            app.activity = ActivityState::Recording;
            app.status_note = Some("Recording... press Ctrl+R or /ptt to send".to_string());
        }
        Err(err) => {
            app.status_note = Some(format!("PTT unavailable: {err}"));
        }
    }
}

fn short_trace_id(trace_id: &str) -> &str {
    match trace_id.char_indices().rev().nth(7) {
        Some((idx, _)) => &trace_id[idx..],
        None => trace_id,
    }
}

fn format_entry_label(entry: &ChatEntry) -> String {
    let short_trace = short_trace_id(&entry.trace_id);
    match (&entry.model, &entry.context_badge, entry.role) {
        (Some(m), _, "jarvis") => format!("jarvis [{m} | {short_trace}]> "),
        (_, Some(badge), "you") => format!("you [{short_trace} | {badge}]> "),
        (Some(m), Some(badge), "urgent") | (Some(m), Some(badge), "digest") => {
            format!("{badge} ({m})> ")
        }
        _ => format!("{} [{short_trace}]> ", entry.role),
    }
}

fn draw_ui(f: &mut ratatui::Frame<'_>, app: &mut TuiApp, is_speaking: bool) {
    let has_confirm = !app.pending_confirms.is_empty();
    let wide_status = f.area().width >= 145;
    let status_height = if wide_status { 3 } else { 4 };
    let chunks = if has_confirm {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(status_height),
                Constraint::Min(5),
                Constraint::Length(7),
                Constraint::Length(3),
            ])
            .split(f.area())
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(status_height),
                Constraint::Min(5),
                Constraint::Length(3),
            ])
            .split(f.area())
    };

    let (core_lbl, core_col) = app.service_badge("core-go");
    let (ml_lbl, ml_col) = app.service_badge("ml-python");
    let (int_lbl, int_col) = app.service_badge("integrations-ts");
    let (edge_lbl, edge_col) = app.service_badge("edge-rust");
    let activity = app.effective_activity(is_speaking);

    let hf_label = if app.handsfree_enabled { "on" } else { "off" };
    let hf_color = if app.handsfree_enabled {
        Color::Green
    } else {
        Color::DarkGray
    };
    let focus_label = if app.focus_mode {
        if let Some(reason) = &app.focus_reason {
            format!("ON ({}) [{}]", app.pending_digest_count, reason)
        } else {
            format!("ON ({})", app.pending_digest_count)
        }
    } else {
        "OFF".to_string()
    };
    let focus_style = if app.focus_mode {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let status_lines = if wide_status {
        vec![Line::from(vec![
            Span::styled(" core-go:", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(core_lbl, Style::default().fg(core_col)),
            Span::raw(" | "),
            Span::styled("ml-python:", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(ml_lbl, Style::default().fg(ml_col)),
            Span::raw(" | "),
            Span::styled(
                "integrations-ts:",
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(int_lbl, Style::default().fg(int_col)),
            Span::raw(" | "),
            Span::styled("edge-rust:", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(edge_lbl, Style::default().fg(edge_col)),
            Span::raw(" | "),
            Span::styled("focus:", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(focus_label, focus_style),
            Span::raw(" | hf:"),
            Span::styled(hf_label, Style::default().fg(hf_color)),
            Span::raw(format!(
                " | vad:{} | {} | {} ",
                app.vad_engine_name, app.active_model, app.active_mode
            )),
        ])]
    } else {
        vec![
            Line::from(vec![
                Span::styled(" core:", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(core_lbl, Style::default().fg(core_col)),
                Span::raw(" | "),
                Span::styled("ml:", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(ml_lbl, Style::default().fg(ml_col)),
                Span::raw(" | "),
                Span::styled("int:", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(int_lbl, Style::default().fg(int_col)),
                Span::raw(" | "),
                Span::styled("edge:", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(edge_lbl, Style::default().fg(edge_col)),
                Span::raw(" "),
            ]),
            Line::from(vec![
                Span::styled(" focus:", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(focus_label, focus_style),
                Span::raw(" | hf:"),
                Span::styled(hf_label, Style::default().fg(hf_color)),
                Span::raw(format!(
                    " | vad:{} | {} | {} ",
                    app.vad_engine_name, app.active_model, app.active_mode
                )),
            ]),
        ]
    };

    let status_widget = Paragraph::new(status_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Jarvis V1.6 Status "),
    );
    f.render_widget(status_widget, chunks[0]);

    let mut lines: Vec<Line<'_>> = Vec::new();
    for entry in &app.entries {
        let header_style = if entry.role == "you" {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else if entry.role == "urgent" {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        } else if entry.role == "digest" {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else if entry.role == "approval" {
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD)
        } else if entry.error.is_some() {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        };

        let label = format_entry_label(entry);
        let body = entry.display_text();
        let suffix = if !entry.is_final { " ..." } else { "" };

        if body.contains('\n') {
            let mut body_lines = body.lines();
            let first = body_lines.next().unwrap_or("");
            lines.push(Line::from(vec![
                Span::styled(label, header_style),
                Span::raw(first.to_string()),
            ]));
            for rest_line in body_lines {
                lines.push(Line::raw(rest_line.to_string()));
            }
            if !suffix.is_empty() {
                lines.push(Line::raw(suffix.to_string()));
            }
        } else {
            lines.push(Line::from(vec![
                Span::styled(label, header_style),
                Span::raw(format!("{body}{suffix}")),
            ]));
        }
        lines.push(Line::raw(""));
    }

    let inner_height = chunks[1].height.saturating_sub(2) as usize;
    if app.auto_scroll {
        let total = lines.len();
        app.scroll_offset = total.saturating_sub(inner_height) as u16;
    }

    let conv_title = Line::from(vec![
        Span::raw(" Conversation "),
        Span::styled(
            activity.label(),
            Style::default()
                .fg(activity.color())
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ]);

    let conv_widget = Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL).title(conv_title))
        .wrap(Wrap { trim: false })
        .scroll((app.scroll_offset, 0));
    f.render_widget(conv_widget, chunks[1]);

    let input_chunk = if let Some((req, received_at)) = app.pending_confirms.front() {
        let remaining = req
            .timeout_sec
            .saturating_sub(received_at.elapsed().as_secs());
        let short_trace = short_trace_id(&req.trace_id);
        let compact_args = req
            .arguments_pretty
            .lines()
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(" ");
        let confirm_lines = vec![
            Line::from(vec![
                Span::styled(
                    format!(" Tool: {} ({}) ", req.tool, req.access),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!("| trace={short_trace} | expires in {remaining}s")),
            ]),
            Line::from(format!(" Summary: {}", req.summary)),
            Line::from(format!(" Args: {compact_args}")),
            Line::from(vec![
                Span::styled(
                    " [y] or /approve ",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("to allow   |   "),
                Span::styled(
                    " [n] or /deny ",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                Span::raw("to block"),
            ]),
        ];
        let confirm_widget = Paragraph::new(confirm_lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(" Approval Gate (Pending Confirmation) "),
            )
            .wrap(Wrap { trim: false });
        f.render_widget(confirm_widget, chunks[2]);
        chunks[3]
    } else {
        chunks[2]
    };

    let input_title = if let Some(note) = &app.status_note {
        format!(" Input ({note}) ")
    } else {
        HELP_BAR_TITLE.to_string()
    };
    let input_widget = Paragraph::new(format!("> {}", app.input))
        .block(Block::default().borders(Borders::ALL).title(input_title));
    f.render_widget(input_widget, input_chunk);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_trace_id_uses_trailing_random_uuidv7_chars() {
        let id1 = Uuid::now_v7().to_string();
        let id2 = Uuid::now_v7().to_string();

        let s1 = short_trace_id(&id1);
        let s2 = short_trace_id(&id2);

        assert_eq!(s1.chars().count(), 8);
        assert_eq!(s2.chars().count(), 8);
        assert_eq!(s1, &id1[id1.len() - 8..]);
        assert_eq!(s2, &id2[id2.len() - 8..]);
        assert_ne!(s1, s2);
    }

    #[test]
    fn short_trace_id_handles_short_and_utf8_strings() {
        assert_eq!(short_trace_id(""), "");
        assert_eq!(short_trace_id("abc"), "abc");
        assert_eq!(short_trace_id("1234567"), "1234567");
        assert_eq!(short_trace_id("12345678"), "12345678");
        assert_eq!(short_trace_id("áéíóú12345678"), "12345678");
    }

    #[test]
    fn cancelled_trace_chunks_are_ignored_and_do_not_clobber_recording_state() {
        let mut app = TuiApp::new();
        app.handsfree_enabled = true;
        app.active_trace_id = Some("trace-new".to_string());
        app.activity = ActivityState::Recording;
        app.mark_cancelled("trace-old".to_string());

        app.apply_agent_chunk(
            "trace-old".to_string(),
            0,
            "stale response".to_string(),
            Some("jarvis-fast".to_string()),
            None,
            true,
        );

        assert!(
            app.entries.is_empty(),
            "cancelled trace chunk must be ignored"
        );
        assert_eq!(app.activity, ActivityState::Recording);

        // Even an uncancelled non-active trace must not clobber active Recording state.
        app.apply_agent_chunk(
            "trace-other".to_string(),
            0,
            "background notice".to_string(),
            None,
            None,
            true,
        );
        assert_eq!(app.entries.len(), 1);
        assert_eq!(app.activity, ActivityState::Recording);
    }

    #[test]
    fn mark_cancelled_prunes_pending_confirms_and_fast_reply_preserves_order() {
        let mut app = TuiApp::new();
        app.pending_confirms.push_back((
            ConfirmRequest {
                trace_id: "trace-cancel".to_string(),
                confirm_id: "c1".to_string(),
                tool: "create_note".to_string(),
                access: "write".to_string(),
                arguments_pretty: "{}".to_string(),
                timeout_sec: 30,
                summary: "Create note".to_string(),
            },
            Instant::now(),
        ));
        app.mark_cancelled("trace-cancel".to_string());
        assert!(app.pending_confirms.is_empty());

        // Simulate fast agent reply arriving before SttDone.
        app.active_trace_id = Some("trace-fast".to_string());
        app.apply_agent_chunk(
            "trace-fast".to_string(),
            0,
            "Fast answer.".to_string(),
            Some("jarvis-fast".to_string()),
            None,
            true,
        );
        assert!(app.has_agent_reply("trace-fast"));
        app.push_user_message("trace-fast".to_string(), "[stt] Quick question".to_string());
        assert_eq!(app.entries.len(), 2);
        assert_eq!(app.entries[0].role, "you");
        assert_eq!(app.entries[1].role, "jarvis");
        assert_eq!(app.trace_to_idx.get("agent:trace-fast"), Some(&1));
    }

    #[test]
    fn user_context_badge_renders_discreetly_and_capture_cancel_discards_stale() {
        let mut app = TuiApp::new();
        app.push_user_message_with_badge(
            "019af000-0000-7000-8000-000012345678".to_string(),
            "Resuma".to_string(),
            Some("ctx:clip,win".to_string()),
        );
        assert_eq!(
            format_entry_label(&app.entries[0]),
            "you [12345678 | ctx:clip,win]> "
        );
        assert_eq!(app.entries[0].display_text(), "Resuma");

        app.push_user_message(
            "019af000-0000-7000-8000-0000abcdef01".to_string(),
            "Oi".to_string(),
        );
        assert_eq!(format_entry_label(&app.entries[1]), "you [abcdef01]> ");

        let (seq1, flag1) = app.begin_context_capture();
        assert!(app.capturing_context);
        assert!(!flag1.load(Ordering::Relaxed));
        app.cancel_context_capture();
        assert!(flag1.load(Ordering::Relaxed));
        assert!(!app.capturing_context);
        assert!(!app.accept_context_capture(seq1));

        let (seq2, flag2) = app.begin_context_capture();
        assert!(!app.accept_context_capture(seq1));
        assert!(app.accept_context_capture(seq2));
        assert!(!flag2.load(Ordering::Relaxed));
        assert!(!app.capturing_context);

        assert!(
            HELP_BAR_TITLE.chars().count() + 2 <= 80,
            "help bar title must fit inside an 80-column terminal"
        );
    }

    #[tokio::test]
    async fn spawn_context_capture_delivers_mock_result_and_guards_pending_confirm() {
        use crate::context::{ActiveWindowContext, ContextSource};

        struct FakeProvider;
        impl ContextProvider for FakeProvider {
            fn capture_clipboard(&self) -> Result<String, String> {
                Ok("TOP_SECRET_CLIP".to_string())
            }
            fn capture_active_window(&self) -> Result<ActiveWindowContext, String> {
                Err("no window".to_string())
            }
            fn capture_ocr(&self) -> Result<String, String> {
                Err("no ocr".to_string())
            }
        }

        let mut app = TuiApp::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cmd = ContextCommand {
            sources: vec![ContextSource::Clipboard, ContextSource::ActiveWindow],
            prompt: "Resuma".to_string(),
            allow_partial: true,
        };
        spawn_context_capture(&mut app, cmd, &tx, |_, _| Arc::new(FakeProvider));
        let msg = rx.recv().await.expect("receive ContextCaptured");
        match msg {
            InternalMsg::ContextCaptured {
                capture_seq,
                prompt,
                result,
            } => {
                assert!(app.accept_context_capture(capture_seq));
                assert_eq!(prompt, "Resuma");
                let (ctx, warns) = result.expect("partial capture ok");
                assert_eq!(ctx.badge_label().as_deref(), Some("ctx:clip"));
                assert_eq!(warns.len(), 1);
                assert!(app.entries.is_empty());
            }
            _ => panic!("unexpected InternalMsg variant"),
        }

        // Pending Approval Gate blocks new context capture.
        app.pending_confirms.push_back((
            ConfirmRequest {
                trace_id: "t-confirm".to_string(),
                confirm_id: "c1".to_string(),
                tool: "create_note".to_string(),
                access: "write".to_string(),
                arguments_pretty: "{}".to_string(),
                timeout_sec: 30,
                summary: "Create note".to_string(),
            },
            Instant::now(),
        ));
        let cmd2 = ContextCommand {
            sources: vec![ContextSource::Clipboard],
            prompt: "Test".to_string(),
            allow_partial: false,
        };
        spawn_context_capture(&mut app, cmd2, &tx, |_, _| Arc::new(FakeProvider));
        assert!(!app.capturing_context);
        assert!(app
            .status_note
            .as_deref()
            .unwrap_or("")
            .contains("approval gate"));
    }

    #[test]
    fn digest_and_urgent_entries_render_labels_cleanly() {
        use crate::events::{DigestItem, ProactivePriority};
        use ratatui::backend::TestBackend;

        let mut app = TuiApp::new();
        app.apply_focus_heartbeat(Some(true), Some("manual"), Some(3));
        assert!(app.focus_mode);
        assert_eq!(app.focus_reason.as_deref(), Some("manual"));
        assert_eq!(app.pending_digest_count, 3);

        let urgent = AgentDigestEvent {
            trace_id: "t-u".to_string(),
            kind: DigestKind::UrgentAlert,
            count: 1,
            summary: "Alerta\x1b[31m crítico".to_string(),
            items: vec![DigestItem {
                app: "n8n".to_string(),
                title: "Falha".to_string(),
                priority: ProactivePriority::Urgent,
                timestamp: "2026-12-26T17:00:00Z".to_string(),
            }],
            model: "deterministic-fallback\x1b[32m".to_string(),
        };
        let batch = AgentDigestEvent {
            trace_id: "t-d".to_string(),
            kind: DigestKind::Digest,
            count: 2,
            summary: "Resumo\n- gmail: Deploy".to_string(),
            items: vec![
                DigestItem {
                    app: "gmail".to_string(),
                    title: "Deploy".to_string(),
                    priority: ProactivePriority::High,
                    timestamp: "2026-12-26T17:01:00Z".to_string(),
                },
                DigestItem {
                    app: "whatsapp".to_string(),
                    title: "Oi".to_string(),
                    priority: ProactivePriority::Low,
                    timestamp: "2026-12-26T17:02:00Z".to_string(),
                },
            ],
            model: "jarvis-local".to_string(),
        };

        app.maybe_set_digest_status_note(&urgent);
        app.maybe_set_digest_status_note(&batch);
        assert_eq!(app.status_note.as_deref(), Some("[URGENT]"));

        app.push_digest_event(urgent);
        app.push_digest_event(batch);

        assert_eq!(
            format_entry_label(&app.entries[0]),
            "[URGENT] (deterministic-fallback)> "
        );
        assert_eq!(app.entries[0].display_text(), "Alerta crítico");
        assert_eq!(
            format_entry_label(&app.entries[1]),
            "[DIGEST — 2 eventos] (jarvis-local)> "
        );
        assert!(app.entries[1].display_text().contains('\n'));

        // Verify focus:ON:manual (3) is visible inside an 80-column terminal.
        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|f| draw_ui(f, &mut app, false))
            .expect("draw ui");
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            rendered.contains("focus:ON (3) [manual]"),
            "expected focus badge visible on 80-col terminal, got: {rendered}"
        );
        assert!(
            rendered.contains("- gmail: Deploy"),
            "expected multi-line digest line rendered"
        );

        // Clearing focus via omitted focus_reason clears stale reason.
        app.apply_focus_heartbeat(Some(false), None, Some(0));
        assert!(!app.focus_mode);
        assert!(app.focus_reason.is_none());
        assert_eq!(app.pending_digest_count, 0);
    }
}
