use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use crate::audio::play_pcm_i16;
use crate::events::AudioPlayMeta;
use crate::grpc_client;

enum AudioCmd {
    ActivateTrace(String),
    Enqueue { trace_id: String, meta: AudioPlayMeta },
    MarkFinalSeq { trace_id: String, final_seq: u64 },
    StopAll,
}

#[derive(Clone)]
pub struct AudioPlayerHandle {
    cmd_tx: mpsc::UnboundedSender<AudioCmd>,
    current_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    active_trace: Arc<Mutex<Option<String>>>,
    speaking_rx: watch::Receiver<bool>,
}

impl AudioPlayerHandle {
    pub fn spawn(grpc_url: String, playback_enabled: bool) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (speaking_tx, speaking_rx) = watch::channel(false);
        let current_cancel = Arc::new(Mutex::new(None));
        let active_trace = Arc::new(Mutex::new(None));
        let cancel_slot = Arc::clone(&current_cancel);
        let trace_slot = Arc::clone(&active_trace);

        tokio::spawn(run_audio_worker(
            grpc_url,
            playback_enabled,
            cmd_rx,
            cancel_slot,
            trace_slot,
            speaking_tx,
        ));

        Self {
            cmd_tx,
            current_cancel,
            active_trace,
            speaking_rx,
        }
    }

    pub fn activate_trace(&self, trace_id: String) {
        self.abort_current_playback();
        if let Ok(mut guard) = self.active_trace.lock() {
            *guard = Some(trace_id.clone());
        }
        let _ = self.cmd_tx.send(AudioCmd::ActivateTrace(trace_id));
    }

    pub fn enqueue(&self, trace_id: String, meta: AudioPlayMeta) {
        let _ = self.cmd_tx.send(AudioCmd::Enqueue { trace_id, meta });
    }

    pub fn mark_final_seq(&self, trace_id: String, final_seq: u64) {
        let _ = self
            .cmd_tx
            .send(AudioCmd::MarkFinalSeq { trace_id, final_seq });
    }

    pub fn stop(&self) {
        self.abort_current_playback();
        if let Ok(mut guard) = self.active_trace.lock() {
            *guard = None;
        }
        let _ = self.cmd_tx.send(AudioCmd::StopAll);
    }

    pub fn active_trace_id(&self) -> Option<String> {
        self.active_trace.lock().ok().and_then(|g| g.clone())
    }

    pub fn is_speaking(&self) -> bool {
        *self.speaking_rx.borrow()
    }

    fn abort_current_playback(&self) {
        if let Ok(mut guard) = self.current_cancel.lock() {
            if let Some(flag) = guard.take() {
                flag.store(true, Ordering::Relaxed);
            }
        }
    }
}

struct QueueState {
    active_trace: Option<String>,
    next_seq: u64,
    final_seq: Option<u64>,
    pending: BTreeMap<u64, AudioPlayMeta>,
    waiting_missing_since: Option<Instant>,
}

impl QueueState {
    fn new() -> Self {
        Self {
            active_trace: None,
            next_seq: 0,
            final_seq: None,
            pending: BTreeMap::new(),
            waiting_missing_since: None,
        }
    }

    fn reset(&mut self, trace_id: Option<String>) {
        self.active_trace = trace_id;
        self.next_seq = 0;
        self.final_seq = None;
        self.pending.clear();
        self.waiting_missing_since = None;
    }

    fn apply(&mut self, cmd: AudioCmd) {
        match cmd {
            AudioCmd::ActivateTrace(trace_id) => {
                self.reset(Some(trace_id));
            }
            AudioCmd::Enqueue { trace_id, meta } => {
                if self.active_trace.as_deref() == Some(trace_id.as_str())
                    && meta.seq >= self.next_seq
                {
                    self.pending.insert(meta.seq, meta);
                }
            }
            AudioCmd::MarkFinalSeq {
                trace_id,
                final_seq,
            } => {
                if self.active_trace.as_deref() == Some(trace_id.as_str()) {
                    self.final_seq = Some(final_seq);
                }
            }
            AudioCmd::StopAll => {
                self.reset(None);
            }
        }
    }

    fn pop_next_ready(&mut self) -> Option<(String, AudioPlayMeta)> {
        let trace_id = self.active_trace.clone()?;

        if let Some(meta) = self.pending.remove(&self.next_seq) {
            self.next_seq += 1;
            self.waiting_missing_since = None;
            return Some((trace_id, meta));
        }

        if let Some(&first_seq) = self.pending.keys().next() {
            if first_seq > self.next_seq {
                let elapsed = self
                    .waiting_missing_since
                    .get_or_insert_with(Instant::now)
                    .elapsed();
                if elapsed >= Duration::from_secs(8) {
                    self.next_seq = first_seq + 1;
                    self.waiting_missing_since = None;
                    let meta = self.pending.remove(&first_seq)?;
                    return Some((trace_id, meta));
                }
            }
        } else {
            self.waiting_missing_since = None;
            if let Some(limit) = self.final_seq {
                if self.next_seq >= limit {
                    self.active_trace = None;
                }
            }
        }

        None
    }
}

async fn run_audio_worker(
    grpc_url: String,
    playback_enabled: bool,
    mut cmd_rx: mpsc::UnboundedReceiver<AudioCmd>,
    cancel_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    trace_slot: Arc<Mutex<Option<String>>>,
    speaking_tx: watch::Sender<bool>,
) {
    let mut state = QueueState::new();
    let mut tick = tokio::time::interval(Duration::from_millis(200));

    loop {
        if let Some((trace_id, meta)) = state.pop_next_ready() {
            if !playback_enabled {
                if meta.is_final {
                    state.reset(None);
                    if let Ok(mut guard) = trace_slot.lock() {
                        *guard = None;
                    }
                }
                continue;
            }

            let cancel = Arc::new(AtomicBool::new(false));
            if let Ok(mut guard) = cancel_slot.lock() {
                *guard = Some(Arc::clone(&cancel));
            }
            let _ = speaking_tx.send(true);

            let play_fut = play_chunk(&grpc_url, &trace_id, &meta, Arc::clone(&cancel));
            tokio::pin!(play_fut);

            loop {
                tokio::select! {
                    _ = &mut play_fut => {
                        break;
                    }
                    maybe_cmd = cmd_rx.recv() => {
                        match maybe_cmd {
                            Some(cmd) => state.apply(cmd),
                            None => return,
                        }
                    }
                }
            }

            if let Ok(mut guard) = cancel_slot.lock() {
                *guard = None;
            }
            if meta.is_final && state.active_trace.as_deref() == Some(trace_id.as_str()) {
                state.reset(None);
            }
            if state.pending.is_empty() && state.active_trace.is_none() {
                if let Ok(mut guard) = trace_slot.lock() {
                    *guard = None;
                }
                let _ = speaking_tx.send(false);
            }
            continue;
        }

        let _ = speaking_tx.send(false);
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(cmd) => state.apply(cmd),
                    None => break,
                }
            }
            _ = tick.tick() => {}
        }
    }
}

async fn play_chunk(
    grpc_url: &str,
    trace_id: &str,
    meta: &AudioPlayMeta,
    cancel: Arc<AtomicBool>,
) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }

    match grpc_client::fetch_audio(grpc_url, trace_id, &meta.audio_id).await {
        Ok((pcm, rate)) => {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let effective_rate = if rate > 0 { rate } else { meta.sample_rate };
            let _ = tokio::task::spawn_blocking(move || {
                let _ = play_pcm_i16(&pcm, effective_rate, cancel);
            })
            .await;
        }
        Err(_) => {
            // Best-effort playback; avoid corrupting TUI stdout/stderr.
        }
    }
}
