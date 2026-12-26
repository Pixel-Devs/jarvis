use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch, Notify};

use crate::audio::play_pcm_i16;
use crate::events::AudioPlayMeta;
use crate::grpc_client;

const INTER_SENTENCE_SPEAKING_GRACE: Duration = Duration::from_secs(4);
const FINAL_CHUNK_WAIT_TIMEOUT: Duration = Duration::from_secs(12);
const FETCH_AUDIO_TIMEOUT: Duration = Duration::from_secs(30);

enum AudioCmd {
    ActivateTrace(String),
    Enqueue {
        trace_id: String,
        meta: AudioPlayMeta,
    },
    MarkFinalSeq {
        trace_id: String,
        final_seq: u64,
    },
    StopIfTrace(String),
    StopAll,
}

#[derive(Clone)]
pub struct AudioPlayerHandle {
    cmd_tx: mpsc::UnboundedSender<AudioCmd>,
    current_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    abort_notify: Arc<Notify>,
    active_trace: Arc<Mutex<Option<String>>>,
    speaking_rx: watch::Receiver<bool>,
}

impl AudioPlayerHandle {
    pub fn spawn(grpc_url: String, playback_enabled: bool) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (speaking_tx, speaking_rx) = watch::channel(false);
        let current_cancel = Arc::new(Mutex::new(None));
        let abort_notify = Arc::new(Notify::new());
        let active_trace = Arc::new(Mutex::new(None));
        let cancel_slot = Arc::clone(&current_cancel);
        let notify_slot = Arc::clone(&abort_notify);
        let trace_slot = Arc::clone(&active_trace);

        tokio::spawn(run_audio_worker(
            grpc_url,
            playback_enabled,
            cmd_rx,
            cancel_slot,
            notify_slot,
            trace_slot,
            speaking_tx,
        ));

        Self {
            cmd_tx,
            current_cancel,
            abort_notify,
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
        let _ = self.cmd_tx.send(AudioCmd::MarkFinalSeq {
            trace_id,
            final_seq,
        });
    }

    pub fn stop(&self) {
        self.abort_current_playback();
        if let Ok(mut guard) = self.active_trace.lock() {
            *guard = None;
        }
        let _ = self.cmd_tx.send(AudioCmd::StopAll);
    }

    pub fn stop_if_trace(&self, trace_id: &str) {
        let matched = if let Ok(mut guard) = self.active_trace.lock() {
            if guard.as_deref() == Some(trace_id) {
                *guard = None;
                true
            } else {
                false
            }
        } else {
            false
        };
        if matched {
            self.abort_current_playback();
        }
        let _ = self
            .cmd_tx
            .send(AudioCmd::StopIfTrace(trace_id.to_string()));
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
                flag.store(true, Ordering::Release);
            }
        }
        self.abort_notify.notify_waiters();
    }
}

fn clear_trace_slot_if_matches(trace_slot: &Arc<Mutex<Option<String>>>, trace_id: &str) {
    if let Ok(mut guard) = trace_slot.lock() {
        if guard.as_deref() == Some(trace_id) {
            *guard = None;
        }
    }
}

struct QueueState {
    active_trace: Option<String>,
    next_seq: u64,
    final_seq: Option<u64>,
    pending: BTreeMap<u64, AudioPlayMeta>,
    waiting_missing_since: Option<Instant>,
    last_chunk_finished_at: Option<Instant>,
    final_wait_since: Option<Instant>,
}

impl QueueState {
    fn new() -> Self {
        Self {
            active_trace: None,
            next_seq: 0,
            final_seq: None,
            pending: BTreeMap::new(),
            waiting_missing_since: None,
            last_chunk_finished_at: None,
            final_wait_since: None,
        }
    }

    fn reset(&mut self, trace_id: Option<String>) {
        self.active_trace = trace_id;
        self.next_seq = 0;
        self.final_seq = None;
        self.pending.clear();
        self.waiting_missing_since = None;
        self.last_chunk_finished_at = None;
        self.final_wait_since = None;
    }

    /// Applies an incoming command and returns `true` if any currently playing chunk must abort.
    fn apply(&mut self, cmd: AudioCmd, playing_trace: Option<&str>) -> bool {
        match cmd {
            AudioCmd::ActivateTrace(trace_id) => {
                self.reset(Some(trace_id));
                playing_trace.is_some()
            }
            AudioCmd::Enqueue { trace_id, meta } => {
                if self.active_trace.as_deref() == Some(trace_id.as_str())
                    && meta.seq >= self.next_seq
                {
                    self.pending.insert(meta.seq, meta);
                    self.final_wait_since = None;
                }
                false
            }
            AudioCmd::MarkFinalSeq {
                trace_id,
                final_seq,
            } => {
                if self.active_trace.as_deref() == Some(trace_id.as_str()) {
                    self.final_seq = Some(final_seq);
                    if self.pending.is_empty() && self.next_seq < final_seq {
                        self.final_wait_since.get_or_insert_with(Instant::now);
                    }
                }
                false
            }
            AudioCmd::StopIfTrace(trace_id) => {
                let abort_playing = playing_trace == Some(trace_id.as_str());
                if self.active_trace.as_deref() == Some(trace_id.as_str()) {
                    self.reset(None);
                }
                abort_playing
            }
            AudioCmd::StopAll => {
                self.reset(None);
                playing_trace.is_some()
            }
        }
    }

    fn note_chunk_finished(&mut self) {
        self.last_chunk_finished_at = Some(Instant::now());
    }

    /// Keeps `is_speaking` true across brief inter-sentence synthesis gaps once at least one
    /// chunk of the active trace has played, so barge-in does not flicker into wake detection.
    fn in_inter_sentence_grace(&self) -> bool {
        if self.active_trace.is_none() || self.next_seq == 0 {
            return false;
        }
        if let Some(limit) = self.final_seq {
            if self.next_seq >= limit {
                return false;
            }
        }
        self.last_chunk_finished_at
            .map(|t| t.elapsed() < INTER_SENTENCE_SPEAKING_GRACE)
            .unwrap_or(false)
    }

    /// Pops the next ready chunk, or returns `Err(closed_trace_id)` when the active trace finishes.
    fn pop_next_ready(&mut self) -> Result<Option<(String, AudioPlayMeta)>, String> {
        let Some(trace_id) = self.active_trace.clone() else {
            return Ok(None);
        };

        if let Some(meta) = self.pending.remove(&self.next_seq) {
            self.next_seq += 1;
            self.waiting_missing_since = None;
            self.final_wait_since = None;
            return Ok(Some((trace_id, meta)));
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
                    if let Some(meta) = self.pending.remove(&first_seq) {
                        return Ok(Some((trace_id, meta)));
                    }
                }
            }
        } else {
            self.waiting_missing_since = None;
            if let Some(limit) = self.final_seq {
                if self.next_seq >= limit {
                    self.reset(None);
                    return Err(trace_id);
                }
                let waited = self
                    .final_wait_since
                    .get_or_insert_with(Instant::now)
                    .elapsed();
                if waited >= FINAL_CHUNK_WAIT_TIMEOUT {
                    self.reset(None);
                    return Err(trace_id);
                }
            }
        }

        Ok(None)
    }
}

async fn run_audio_worker(
    grpc_url: String,
    playback_enabled: bool,
    mut cmd_rx: mpsc::UnboundedReceiver<AudioCmd>,
    cancel_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    abort_notify: Arc<Notify>,
    trace_slot: Arc<Mutex<Option<String>>>,
    speaking_tx: watch::Sender<bool>,
) {
    let mut state = QueueState::new();
    let mut tick = tokio::time::interval(Duration::from_millis(200));

    loop {
        match state.pop_next_ready() {
            Ok(Some((trace_id, meta))) => {
                if !playback_enabled {
                    if meta.is_final && state.active_trace.as_deref() == Some(trace_id.as_str()) {
                        state.reset(None);
                        clear_trace_slot_if_matches(&trace_slot, &trace_id);
                    }
                    continue;
                }

                let cancel = Arc::new(AtomicBool::new(false));
                if let Ok(mut guard) = cancel_slot.lock() {
                    *guard = Some(Arc::clone(&cancel));
                }

                // Drain any already-queued Stop/Activate commands before starting playback
                // to eliminate the TOCTOU window between pop_next_ready and cancel_slot write.
                let mut aborted_early = false;
                while let Ok(cmd) = cmd_rx.try_recv() {
                    if state.apply(cmd, Some(&trace_id)) {
                        cancel.store(true, Ordering::Release);
                        abort_notify.notify_waiters();
                        aborted_early = true;
                    }
                }
                if aborted_early {
                    if let Ok(mut guard) = cancel_slot.lock() {
                        *guard = None;
                    }
                    continue;
                }

                let _ = speaking_tx.send(true);

                let play_fut = play_chunk(
                    &grpc_url,
                    &trace_id,
                    &meta,
                    Arc::clone(&cancel),
                    Arc::clone(&abort_notify),
                );
                tokio::pin!(play_fut);

                loop {
                    tokio::select! {
                        _ = &mut play_fut => {
                            break;
                        }
                        maybe_cmd = cmd_rx.recv() => {
                            match maybe_cmd {
                                Some(cmd) => {
                                    if state.apply(cmd, Some(&trace_id)) {
                                        cancel.store(true, Ordering::Release);
                                        abort_notify.notify_waiters();
                                    }
                                }
                                None => {
                                    cancel.store(true, Ordering::Release);
                                    abort_notify.notify_waiters();
                                    return;
                                }
                            }
                        }
                    }
                }

                if let Ok(mut guard) = cancel_slot.lock() {
                    *guard = None;
                }

                let was_cancelled = cancel.load(Ordering::Acquire);
                if !was_cancelled && state.active_trace.as_deref() == Some(trace_id.as_str()) {
                    state.note_chunk_finished();
                    if meta.is_final {
                        state.reset(None);
                        clear_trace_slot_if_matches(&trace_slot, &trace_id);
                    }
                }
                if state.active_trace.is_none() {
                    let _ = speaking_tx.send(false);
                }
                continue;
            }
            Err(finished_trace) => {
                clear_trace_slot_if_matches(&trace_slot, &finished_trace);
                let _ = speaking_tx.send(false);
            }
            Ok(None) => {
                let _ = speaking_tx.send(state.in_inter_sentence_grace());
            }
        }

        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(cmd) => {
                        let _ = state.apply(cmd, None);
                    }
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
    abort_notify: Arc<Notify>,
) {
    // Register Notify waiter BEFORE checking cancel so notify_waiters() can never be missed.
    let notified = abort_notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    if cancel.load(Ordering::Acquire) {
        return;
    }

    let fetch_res = tokio::select! {
        biased;
        _ = &mut notified => return,
        res = tokio::time::timeout(
            FETCH_AUDIO_TIMEOUT,
            grpc_client::fetch_audio(grpc_url, trace_id, &meta.audio_id),
        ) => res,
    };

    if cancel.load(Ordering::Acquire) {
        return;
    }

    if let Ok(Ok((pcm, rate))) = fetch_res {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let effective_rate = if rate > 0 { rate } else { meta.sample_rate };
        let _ = tokio::task::spawn_blocking(move || {
            let _ = play_pcm_i16(&pcm, effective_rate, cancel);
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(seq: u64, is_final: bool) -> AudioPlayMeta {
        AudioPlayMeta {
            audio_id: format!("trace-1:{seq}"),
            seq,
            is_final,
            sample_rate: 22_050,
        }
    }

    #[test]
    fn queue_state_keeps_trace_alive_for_non_empty_final_chunk() {
        let mut q = QueueState::new();
        q.apply(AudioCmd::ActivateTrace("trace-1".to_string()), None);
        q.apply(
            AudioCmd::Enqueue {
                trace_id: "trace-1".to_string(),
                meta: meta(0, false),
            },
            None,
        );
        // Non-empty final chunk at seq=1 means 2 audio clips expected (0 and 1).
        q.apply(
            AudioCmd::MarkFinalSeq {
                trace_id: "trace-1".to_string(),
                final_seq: 2,
            },
            None,
        );

        let first = q
            .pop_next_ready()
            .expect("not closed")
            .expect("seq 0 should pop");
        assert_eq!(first.1.seq, 0);
        q.note_chunk_finished();

        // Inter-sentence grace keeps is_speaking true while waiting for seq=1.
        assert!(q.in_inter_sentence_grace());

        // Before seq=1 arrives, active_trace must remain set so seq=1 is not dropped.
        assert!(q.pop_next_ready().expect("still waiting").is_none());
        assert_eq!(q.active_trace.as_deref(), Some("trace-1"));

        q.apply(
            AudioCmd::Enqueue {
                trace_id: "trace-1".to_string(),
                meta: meta(1, true),
            },
            None,
        );
        let second = q
            .pop_next_ready()
            .expect("not closed")
            .expect("seq 1 should pop");
        assert_eq!(second.1.seq, 1);
        assert!(second.1.is_final);
    }

    #[test]
    fn queue_state_closes_trace_after_empty_final_marker_and_stop_commands() {
        let mut q = QueueState::new();
        q.apply(AudioCmd::ActivateTrace("trace-2".to_string()), None);
        q.apply(
            AudioCmd::Enqueue {
                trace_id: "trace-2".to_string(),
                meta: meta(0, false),
            },
            None,
        );
        // Empty final marker at seq=1 means only seq 0 is expected.
        q.apply(
            AudioCmd::MarkFinalSeq {
                trace_id: "trace-2".to_string(),
                final_seq: 1,
            },
            None,
        );

        let first = q
            .pop_next_ready()
            .expect("not closed")
            .expect("seq 0 should pop");
        assert_eq!(first.1.seq, 0);
        // Next poll closes trace-2 and reports its id so trace_slot can be cleared.
        assert_eq!(q.pop_next_ready(), Err("trace-2".to_string()));
        assert_eq!(q.active_trace, None);

        // StopIfTrace only aborts matching trace, never a newer active trace.
        q.apply(AudioCmd::ActivateTrace("trace-3".to_string()), None);
        assert!(!q.apply(
            AudioCmd::StopIfTrace("trace-2".to_string()),
            Some("trace-3")
        ));
        assert_eq!(q.active_trace.as_deref(), Some("trace-3"));
        assert!(q.apply(
            AudioCmd::StopIfTrace("trace-3".to_string()),
            Some("trace-3")
        ));
        assert_eq!(q.active_trace, None);

        // StopAll aborts playing trace and ignores subsequent stale enqueues.
        q.apply(AudioCmd::ActivateTrace("trace-4".to_string()), None);
        assert!(q.apply(AudioCmd::StopAll, Some("trace-4")));
        q.apply(
            AudioCmd::Enqueue {
                trace_id: "trace-4".to_string(),
                meta: meta(0, true),
            },
            None,
        );
        assert!(q.pop_next_ready().expect("no active trace").is_none());
    }
}
