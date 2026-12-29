mod audio;
mod audio_queue;
mod context;
mod events;
mod focus;
mod grpc_client;
mod handsfree;
mod tui;
mod vad;
mod wake;

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_nats::Subscriber;
use futures::StreamExt;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

use audio::{
    play_pcm_i16, play_wake_beep_async, ContinuousInputStream, RecordingSession, TARGET_SAMPLE_RATE,
};
use audio_queue::AudioPlayerHandle;
use context::{
    collect_host_context, max_context_field_bytes_from_env, parse_context_command,
    sanitize_error_detail, ContextSource, HostContext, HostContextProvider, DEFAULT_CONTEXT_PROMPT,
};
use events::{
    parse_agent_digest, parse_agent_response, parse_audio_play, AgentDigestEvent, AgentReply,
    AudioPlayMeta, CancelReason, Envelope, SysFocusPayload, WakeEngineKind, SUBJECT_AGENT_CANCEL,
    SUBJECT_AGENT_DIGEST, SUBJECT_AGENT_RESPONSE, SUBJECT_AUDIO_PLAY, SUBJECT_AUDIO_WAKE,
    SUBJECT_INPUT_TEXT, SUBJECT_SYS_FOCUS, SUBJECT_SYS_STATE_EDGE,
};
use focus::{
    format_digest_header, parse_focus_command, sanitize_digest_text, sanitize_model_label,
};
use handsfree::{HandsFreeAction, HandsFreeConfig, HandsFreeProcessor};
use vad::create_vad_engine;
use wake::create_wake_engine;

#[derive(Debug, Clone)]
pub struct AudioPlayEvent {
    pub trace_id: String,
    pub meta: AudioPlayMeta,
}

#[derive(Debug, PartialEq, Eq)]
enum CliMode {
    Help,
    Once {
        prompt: String,
        sources: Vec<ContextSource>,
    },
    PushToTalk,
    HandsFree,
    Interactive,
    Tui,
}

fn push_unique_source(sources: &mut Vec<ContextSource>, src: ContextSource) {
    if !sources.contains(&src) {
        sources.push(src);
    }
}

fn parse_args_from<I, S>(args: I) -> Result<CliMode, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut iter = args.into_iter().map(Into::into);
    let mut sources: Vec<ContextSource> = Vec::new();
    let mut fixed_mode: Option<(&'static str, CliMode)> = None;

    while let Some(arg) = iter.next() {
        if let Some((mode_flag, _)) = &fixed_mode {
            return match arg.as_str() {
                "--clip" | "--win" | "--ocr" => Err(format!(
                    "--clip/--win/--ocr cannot be combined with {mode_flag}"
                )),
                other => Err(format!("unexpected argument after {mode_flag}: {other}")),
            };
        }

        match arg.as_str() {
            "-h" | "--help" => {
                fixed_mode = Some(("--help", CliMode::Help));
            }
            "--clip" => push_unique_source(&mut sources, ContextSource::Clipboard),
            "--win" => push_unique_source(&mut sources, ContextSource::ActiveWindow),
            "--ocr" => push_unique_source(&mut sources, ContextSource::Ocr),
            "--tui" => {
                if !sources.is_empty() {
                    return Err("--clip/--win/--ocr cannot be combined with --tui (use /clip /win /ocr /ctx inside the TUI)".to_string());
                }
                fixed_mode = Some(("--tui", CliMode::Tui));
            }
            "--ptt" => {
                if !sources.is_empty() {
                    return Err("--clip/--win/--ocr cannot be combined with --ptt".to_string());
                }
                fixed_mode = Some(("--ptt", CliMode::PushToTalk));
            }
            "--handsfree" => {
                if !sources.is_empty() {
                    return Err(
                        "--clip/--win/--ocr cannot be combined with --handsfree".to_string()
                    );
                }
                fixed_mode = Some(("--handsfree", CliMode::HandsFree));
            }
            "--once" | "-p" => {
                let mut prompt_parts: Vec<String> = Vec::new();
                let mut accepting_flags = true;
                for token in iter {
                    if accepting_flags {
                        match token.as_str() {
                            "--clip" => {
                                push_unique_source(&mut sources, ContextSource::Clipboard);
                                continue;
                            }
                            "--win" => {
                                push_unique_source(&mut sources, ContextSource::ActiveWindow);
                                continue;
                            }
                            "--ocr" => {
                                push_unique_source(&mut sources, ContextSource::Ocr);
                                continue;
                            }
                            "--" => {
                                accepting_flags = false;
                                continue;
                            }
                            _ => accepting_flags = false,
                        }
                    }
                    prompt_parts.push(token);
                }
                let has_explicit_prompt_arg = !prompt_parts.is_empty();
                let joined = prompt_parts.join(" ").trim().to_string();
                let prompt = if joined.is_empty() {
                    if sources.is_empty() || has_explicit_prompt_arg {
                        return Err(format!("{arg} requires a non-empty prompt"));
                    }
                    DEFAULT_CONTEXT_PROMPT.to_string()
                } else {
                    joined
                };
                return Ok(CliMode::Once { prompt, sources });
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if let Some((_, mode)) = fixed_mode {
        return Ok(mode);
    }

    if !sources.is_empty() {
        return Ok(CliMode::Once {
            prompt: DEFAULT_CONTEXT_PROMPT.to_string(),
            sources,
        });
    }

    Ok(CliMode::Interactive)
}

fn parse_args() -> Result<CliMode, String> {
    parse_args_from(std::env::args().skip(1))
}

fn print_usage() {
    println!(
        "jarvis-edge — native host CLI, TUI and push-to-talk audio edge for Jarvis\n\n\
         USAGE:\n  \
           jarvis-edge                Start interactive REPL (/clip /win /ocr /ctx, /focus, /digest, /ptt, /stop, /quit)\n  \
           jarvis-edge --tui          Start interactive ratatui TUI with live service status\n  \
           jarvis-edge --handsfree    Start continuous hands-free voice loop (VAD/Wake/Barge-in)\n  \
           jarvis-edge --ptt          Record one push-to-talk voice command and exit\n  \
           jarvis-edge --once <TEXT>  Send one text prompt and exit\n  \
           jarvis-edge --clip [--win] [--ocr] [--once [--] <TEXT>]\n                             \
                                      Attach opt-in host context to a single request (default prompt if omitted;\n                             \
                                      incompatible with --tui, --handsfree and --ptt)\n  \
           jarvis-edge -p [--clip|--win|--ocr] <TEXT>\n                             \
                                      Alias for --once\n  \
           jarvis-edge --help         Show this help message\n\n\
         ENV:\n  \
           NATS_URL                   NATS server URL (default: nats://127.0.0.1:4222)\n  \
           NATS_AUTH_TOKEN            Optional NATS authentication token (used in HomeLab profile)\n  \
           ML_GRPC_URL                ml-python gRPC URL (default: http://127.0.0.1:50051)\n  \
           AUDIO_PLAYBACK             Play TTS audio over speakers (default: true)\n  \
           RESPONSE_TIMEOUT_SECS      Response timeout in seconds (default: 300)\n  \
           MAX_CONTEXT_FIELD_BYTES    Max UTF-8 bytes per context field (default: 8192, max: 262144)\n  \
           SILERO_VAD_MODEL_PATH      Optional path to silero_vad.onnx\n  \
           WAKE_MODEL_PATH            Optional path to wake word .onnx model\n  \
           ORT_DYLIB_PATH             Optional path to libonnxruntime.so\n  \
           VAD_SILENCE_MS             Silence endpointing duration in ms (default: 900)\n  \
           BARGE_IN_ENABLED           Enable barge-in interruption (default: true)\n  \
           BARGE_IN_RMS_THRESHOLD     RMS threshold for barge-in echo rejection (default: 0.045)\n  \
           FOCUS_AUTO_DETECT          Opt-in active-window auto-focus detection in --tui (default: false)\n  \
           FOCUS_AUTO_APPS            Comma-separated window classes for auto-focus (default: code,zed,nvim,zoom)"
    );
}

fn cancel_active_audio(active: &mut Option<Arc<AtomicBool>>) {
    if let Some(flag) = active.take() {
        flag.store(true, Ordering::Relaxed);
    }
}

pub async fn publish_audio_wake(
    client: &async_nats::Client,
    trace_id: &str,
    keyword: &str,
    confidence: f32,
    engine: WakeEngineKind,
) -> Result<(), String> {
    let env = Envelope::new_audio_wake(trace_id, keyword, confidence, engine);
    let payload =
        serde_json::to_vec(&env).map_err(|e| format!("failed to serialize audio.wake: {e}"))?;
    client
        .publish(SUBJECT_AUDIO_WAKE, payload.into())
        .await
        .map_err(|e| format!("failed to publish {SUBJECT_AUDIO_WAKE}: {e}"))?;
    client
        .flush()
        .await
        .map_err(|e| format!("failed to flush {SUBJECT_AUDIO_WAKE}: {e}"))?;
    Ok(())
}

pub async fn publish_sys_focus(
    client: &async_nats::Client,
    payload: &SysFocusPayload,
    source: &str,
) -> Result<(), String> {
    let env = Envelope::new_sys_focus(payload, source);
    let data =
        serde_json::to_vec(&env).map_err(|e| format!("failed to serialize sys.focus: {e}"))?;
    let publish_fut = async {
        client
            .publish(SUBJECT_SYS_FOCUS, data.into())
            .await
            .map_err(|e| format!("failed to publish {SUBJECT_SYS_FOCUS}: {e}"))?;
        client
            .flush()
            .await
            .map_err(|e| format!("failed to flush {SUBJECT_SYS_FOCUS}: {e}"))
    };
    tokio::time::timeout(Duration::from_secs(2), publish_fut)
        .await
        .map_err(|_| format!("timed out publishing {SUBJECT_SYS_FOCUS}"))?
}

fn print_digest(ev: &AgentDigestEvent) {
    use std::io::IsTerminal;
    let header = format_digest_header(ev);
    let model = sanitize_model_label(&ev.model);
    let summary = sanitize_digest_text(&ev.summary);
    if io::stdout().is_terminal() {
        print!("\r\x1b[2K");
    }
    println!("\n{header} ({model})>\n{summary}");
}

pub async fn publish_agent_cancel(
    client: &async_nats::Client,
    target_trace_id: &str,
    reason: CancelReason,
) -> Result<(), String> {
    let env = Envelope::new_agent_cancel(target_trace_id, reason);
    let payload =
        serde_json::to_vec(&env).map_err(|e| format!("failed to serialize agent.cancel: {e}"))?;
    client
        .publish(SUBJECT_AGENT_CANCEL, payload.into())
        .await
        .map_err(|e| format!("failed to publish {SUBJECT_AGENT_CANCEL}: {e}"))?;
    client
        .flush()
        .await
        .map_err(|e| format!("failed to flush {SUBJECT_AGENT_CANCEL}: {e}"))?;
    Ok(())
}

async fn run_handsfree_loop(
    client: async_nats::Client,
    grpc_url: String,
    playback_enabled: bool,
    mut resp_sub: Subscriber,
    mut digest_sub: Subscriber,
    mut audio_rx: broadcast::Receiver<AudioPlayEvent>,
    audio_player: AudioPlayerHandle,
) -> Result<(), String> {
    let (vad_engine, vad_warn) = create_vad_engine();
    let (wake_engine, wake_warn) = create_wake_engine();
    if let Some(w) = vad_warn {
        eprintln!("[handsfree] {w}");
    }
    if let Some(w) = wake_warn {
        eprintln!("[handsfree] {w}");
    }

    let mut processor = HandsFreeProcessor::new(
        vad_engine,
        wake_engine,
        HandsFreeConfig::from_env_with_playback(playback_enabled),
    );
    let (frame_tx, mut frame_rx) = mpsc::channel::<Vec<f32>>(128);
    let _input_stream = ContinuousInputStream::start(frame_tx)?;
    let (stt_tx, mut stt_rx) = mpsc::unbounded_channel::<(String, Result<String, String>)>();
    let mut active_trace_id: Option<String> = None;
    let mut digest_open = true;

    println!(
        "Jarvis Hands-Free active (vad={}, playback={playback_enabled}). Speak to begin; press Ctrl+C to exit.",
        processor.vad_engine_name()
    );

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                if let Some(tid) = active_trace_id.take().or_else(|| audio_player.active_trace_id()) {
                    let _ = publish_agent_cancel(&client, &tid, CancelReason::UserStop).await;
                }
                audio_player.stop();
                println!("\nbye.");
                break;
            }
            maybe_frame = frame_rx.recv() => {
                let Some(frame) = maybe_frame else {
                    return Err("audio input stream closed".to_string());
                };
                let is_speaking = audio_player.is_speaking();
                for action in processor.process_frame(&frame, is_speaking) {
                    match action {
                        HandsFreeAction::WakeDetected { trace_id, keyword, confidence, engine } => {
                            if let Some(prev) = active_trace_id.take() {
                                let _ = publish_agent_cancel(&client, &prev, CancelReason::NewInput).await;
                            }
                            // Stop any active playback before opening the local wake beep stream.
                            audio_player.stop();
                            play_wake_beep_async(playback_enabled);
                            active_trace_id = Some(trace_id.clone());
                            if let Err(err) = publish_audio_wake(&client, &trace_id, &keyword, confidence, engine).await {
                                eprintln!("[handsfree] warning: {err}");
                            }
                            println!("[wake | trace={trace_id}] listening...");
                        }
                        HandsFreeAction::BargeInDetected { new_trace_id, reason } => {
                            // Capture target before audio_player.stop() clears active_trace_id().
                            let target = active_trace_id
                                .take()
                                .or_else(|| audio_player.active_trace_id());
                            audio_player.stop();
                            if let Some(target) = target {
                                if let Err(err) = publish_agent_cancel(&client, &target, reason).await {
                                    eprintln!("[handsfree] warning: {err}");
                                }
                                println!("[barge-in | cancelled={target} | next={new_trace_id}]");
                            }
                            active_trace_id = Some(new_trace_id);
                        }
                        HandsFreeAction::UtteranceReady { trace_id, pcm_bytes } => {
                            println!("[stt | trace={trace_id}] transcribing {} bytes...", pcm_bytes.len());
                            // Activate trace before gRPC TranscribeStream because ml-python publishes
                            // jarvis.input.text before returning TranscriptResponse.
                            audio_player.activate_trace(trace_id.clone());
                            let grpc = grpc_url.clone();
                            let tx = stt_tx.clone();
                            tokio::spawn(async move {
                                let res = grpc_client::transcribe_pcm(
                                    &grpc,
                                    &trace_id,
                                    pcm_bytes,
                                    TARGET_SAMPLE_RATE as i32,
                                )
                                .await
                                .and_then(|tr| {
                                    let text = tr.text.trim().to_string();
                                    if text.is_empty() {
                                        Err("STT returned empty transcript".to_string())
                                    } else {
                                        Ok(text)
                                    }
                                });
                                let _ = tx.send((trace_id, res));
                            });
                        }
                        HandsFreeAction::UtteranceDiscarded { trace_id } => {
                            if active_trace_id.as_deref() == Some(trace_id.as_str()) {
                                active_trace_id = None;
                            }
                            audio_player.stop_if_trace(&trace_id);
                        }
                    }
                }
            }
            maybe_stt = stt_rx.recv() => {
                if let Some((trace_id, res)) = maybe_stt {
                    if active_trace_id.as_deref() != Some(trace_id.as_str()) {
                        continue;
                    }
                    match res {
                        Ok(text) => {
                            println!("you [{trace_id}]> {text}");
                        }
                        Err(err) => {
                            eprintln!("[stt | trace={trace_id}] {err}");
                            active_trace_id = None;
                            audio_player.stop_if_trace(&trace_id);
                        }
                    }
                }
            }
            maybe_resp = resp_sub.next() => {
                let Some(msg) = maybe_resp else {
                    return Err("NATS response subscription closed".to_string());
                };
                if let Ok((env, reply)) = parse_agent_response(&msg.payload) {
                    if active_trace_id.as_deref() == Some(env.trace_id.as_str()) {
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
                        if !reply.text.trim().is_empty() || reply.error.is_some() {
                            print_reply(&env.trace_id, &reply);
                        }
                    }
                }
            }
            maybe_digest = digest_sub.next(), if digest_open => {
                match maybe_digest {
                    Some(msg) => {
                        if let Ok(ev) = parse_agent_digest(&msg.payload) {
                            print_digest(&ev);
                        }
                    }
                    None => {
                        digest_open = false;
                    }
                }
            }
            audio_res = audio_rx.recv() => {
                if let Ok(evt) = audio_res {
                    audio_player.enqueue(evt.trace_id, evt.meta);
                }
            }
        }
    }

    Ok(())
}

async fn wait_for_agent_reply(
    subscriber: &mut Subscriber,
    trace_id: &str,
    timeout: Duration,
) -> Result<AgentReply, String> {
    tokio::time::timeout(timeout, async {
        let mut chunks: BTreeMap<u64, String> = BTreeMap::new();
        while let Some(msg) = subscriber.next().await {
            match parse_agent_response(&msg.payload) {
                Ok((resp_env, reply)) => {
                    if resp_env.trace_id != trace_id {
                        continue;
                    }
                    if !reply.text.trim().is_empty() {
                        chunks.insert(reply.seq, reply.text.clone());
                    }
                    if reply.is_final || reply.error.is_some() {
                        let combined = chunks
                            .values()
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        return Ok(AgentReply {
                            text: combined,
                            seq: reply.seq,
                            is_final: true,
                            model: reply.model,
                            iterations: reply.iterations,
                            error: reply.error,
                        });
                    }
                }
                Err(err) => {
                    eprintln!("warning: ignored invalid agent response: {err}");
                }
            }
        }
        Err("NATS subscription closed before response arrived".to_string())
    })
    .await
    .map_err(|_| {
        format!(
            "timed out after {}s waiting for trace={trace_id}",
            timeout.as_secs()
        )
    })?
}

async fn wait_for_audio_event(
    rx: &mut broadcast::Receiver<AudioPlayEvent>,
    trace_id: &str,
    timeout: Duration,
) -> Result<AudioPlayMeta, String> {
    tokio::time::timeout(timeout, async {
        loop {
            match rx.recv().await {
                Ok(evt) if evt.trace_id == trace_id => return Ok(evt.meta),
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    return Err("audio.play dispatcher closed".to_string());
                }
            }
        }
    })
    .await
    .map_err(|_| {
        format!(
            "timed out after {}s waiting for TTS audio on trace={trace_id}",
            timeout.as_secs()
        )
    })?
}

fn spawn_tts_playback(
    mut rx: broadcast::Receiver<AudioPlayEvent>,
    grpc_url: String,
    trace_id: String,
    active_audio: &mut Option<Arc<AtomicBool>>,
    playback_enabled: bool,
) {
    cancel_active_audio(active_audio);
    if !playback_enabled {
        return;
    }

    let cancel = Arc::new(AtomicBool::new(false));
    *active_audio = Some(Arc::clone(&cancel));

    tokio::spawn(async move {
        let mut pending: BTreeMap<u64, AudioPlayMeta> = BTreeMap::new();
        let mut next_seq: u64 = 0;

        loop {
            if cancel.load(Ordering::Relaxed) {
                return;
            }

            if let Some(meta) = pending.remove(&next_seq) {
                next_seq += 1;
                play_single_meta(&grpc_url, &trace_id, &meta, Arc::clone(&cancel)).await;
                if meta.is_final {
                    return;
                }
                continue;
            }

            match wait_for_audio_event(&mut rx, &trace_id, Duration::from_secs(60)).await {
                Ok(meta) => {
                    if meta.seq >= next_seq {
                        pending.insert(meta.seq, meta);
                    }
                }
                Err(err) => {
                    if !cancel.load(Ordering::Relaxed) && next_seq == 0 {
                        eprintln!("warning: {err}");
                    }
                    return;
                }
            }
        }
    });
}

async fn play_single_meta(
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
            if let Err(err) =
                tokio::task::spawn_blocking(move || play_pcm_i16(&pcm, effective_rate, cancel))
                    .await
                    .map_err(|e| format!("playback task panicked: {e}"))
                    .and_then(|r| r)
            {
                eprintln!("warning: audio playback failed: {err}");
            }
        }
        Err(err) => {
            if !cancel.load(Ordering::Relaxed) {
                eprintln!("warning: failed to fetch TTS audio via gRPC: {err}");
            }
        }
    }
}

async fn play_tts_blocking(
    rx: &mut broadcast::Receiver<AudioPlayEvent>,
    grpc_url: &str,
    trace_id: &str,
) {
    let mut pending: BTreeMap<u64, AudioPlayMeta> = BTreeMap::new();
    let mut next_seq: u64 = 0;

    loop {
        if let Some(meta) = pending.remove(&next_seq) {
            next_seq += 1;
            let cancel = Arc::new(AtomicBool::new(false));
            play_single_meta(grpc_url, trace_id, &meta, cancel).await;
            if meta.is_final {
                return;
            }
            continue;
        }

        match wait_for_audio_event(rx, trace_id, Duration::from_secs(60)).await {
            Ok(meta) => {
                if meta.seq >= next_seq {
                    pending.insert(meta.seq, meta);
                }
            }
            Err(err) => {
                if next_seq == 0 {
                    eprintln!("warning: {err}");
                }
                return;
            }
        }
    }
}

async fn capture_context_blocking(
    sources: Vec<ContextSource>,
    allow_partial: bool,
    cancel: Arc<AtomicBool>,
) -> Result<(HostContext, Vec<String>), String> {
    let max_bytes = max_context_field_bytes_from_env();
    tokio::task::spawn_blocking(move || {
        let provider = HostContextProvider::with_cancel(cancel, max_bytes);
        collect_host_context(&provider, &sources, max_bytes, allow_partial)
    })
    .await
    .map_err(|e| format!("context capture task failed: {e}"))?
}

async fn send_text_and_wait_with_env(
    client: &async_nats::Client,
    resp_sub: &mut Subscriber,
    env: Envelope,
    timeout: Duration,
) -> Result<(String, AgentReply), String> {
    let trace_id = env.trace_id.clone();
    let payload =
        serde_json::to_vec(&env).map_err(|err| format!("failed to serialize request: {err}"))?;

    client
        .publish(SUBJECT_INPUT_TEXT, payload.into())
        .await
        .map_err(|err| format!("failed to publish to {SUBJECT_INPUT_TEXT}: {err}"))?;
    client
        .flush()
        .await
        .map_err(|err| format!("failed to flush NATS connection: {err}"))?;

    eprintln!("[thinking | trace={trace_id}] ...");
    let reply = wait_for_agent_reply(resp_sub, &trace_id, timeout).await?;
    Ok((trace_id, reply))
}

async fn run_push_to_talk_with_trace(
    lines: &mut tokio::io::Lines<BufReader<tokio::io::Stdin>>,
    resp_sub: &mut Subscriber,
    grpc_url: &str,
    trace_id: String,
    timeout: Duration,
) -> Result<(String, AgentReply), String> {
    let session = RecordingSession::start()?;
    println!("[PTT] Recording... press Enter to stop.");
    let _ = io::stdout().flush();

    let _ = lines.next_line().await;
    let pcm_bytes = session.stop()?;
    if pcm_bytes.is_empty() {
        return Err("no audio captured".to_string());
    }

    let transcript =
        grpc_client::transcribe_pcm(grpc_url, &trace_id, pcm_bytes, TARGET_SAMPLE_RATE as i32)
            .await?;

    if transcript.text.trim().is_empty() {
        return Err(format!("STT returned empty transcript (trace={trace_id})"));
    }

    println!("[stt | trace={trace_id}] {}", transcript.text.trim());
    eprintln!("[thinking | trace={trace_id}] ...");

    let reply = wait_for_agent_reply(resp_sub, &trace_id, timeout).await?;
    Ok((trace_id, reply))
}

async fn run_push_to_talk(
    lines: &mut tokio::io::Lines<BufReader<tokio::io::Stdin>>,
    resp_sub: &mut Subscriber,
    grpc_url: &str,
    timeout: Duration,
) -> Result<(String, AgentReply), String> {
    run_push_to_talk_with_trace(
        lines,
        resp_sub,
        grpc_url,
        Uuid::now_v7().to_string(),
        timeout,
    )
    .await
}

fn print_reply(trace_id: &str, reply: &AgentReply) {
    if let Some(err) = &reply.error {
        println!("jarvis [error | trace={trace_id}]> {err}");
    } else {
        let model = reply.model.as_deref().unwrap_or("unknown");
        println!("jarvis [{model} | trace={trace_id}]> {}", reply.text);
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let mode = match parse_args() {
        Ok(CliMode::Help) => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        Ok(mode) => mode,
        Err(err) => {
            eprintln!("error: {err}");
            print_usage();
            return ExitCode::FAILURE;
        }
    };

    let nats_url =
        std::env::var("NATS_URL").unwrap_or_else(|_| "nats://127.0.0.1:4222".to_string());
    let nats_auth_token = std::env::var("NATS_AUTH_TOKEN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let grpc_url =
        std::env::var("ML_GRPC_URL").unwrap_or_else(|_| "http://127.0.0.1:50051".to_string());
    let playback_enabled = !matches!(
        std::env::var("AUDIO_PLAYBACK").ok().as_deref(),
        Some("false") | Some("0")
    );
    let timeout_secs: u64 = std::env::var("RESPONSE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v| v > 0)
        .unwrap_or(300);
    let timeout = Duration::from_secs(timeout_secs);

    let connect_res = match nats_auth_token {
        Some(token) => {
            async_nats::ConnectOptions::with_token(token)
                .connect(&nats_url)
                .await
        }
        None => async_nats::connect(&nats_url).await,
    };
    let client = match connect_res {
        Ok(c) => c,
        Err(err) => {
            eprintln!("failed to connect to NATS at {nats_url}: {err}");
            return ExitCode::FAILURE;
        }
    };

    // Subscribe before publishing so no fast reply or TTS event is missed.
    let mut resp_sub = match client.subscribe(SUBJECT_AGENT_RESPONSE).await {
        Ok(s) => s,
        Err(err) => {
            eprintln!("failed to subscribe to {SUBJECT_AGENT_RESPONSE}: {err}");
            return ExitCode::FAILURE;
        }
    };
    let mut audio_sub = match client.subscribe(SUBJECT_AUDIO_PLAY).await {
        Ok(s) => s,
        Err(err) => {
            eprintln!("failed to subscribe to {SUBJECT_AUDIO_PLAY}: {err}");
            return ExitCode::FAILURE;
        }
    };
    let digest_sub = if matches!(mode, CliMode::HandsFree | CliMode::Interactive) {
        match client.subscribe(SUBJECT_AGENT_DIGEST).await {
            Ok(s) => Some(s),
            Err(err) => {
                eprintln!("failed to subscribe to {SUBJECT_AGENT_DIGEST}: {err}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    let quiet_stderr = matches!(mode, CliMode::Tui);
    let (audio_tx, _) = broadcast::channel::<AudioPlayEvent>(64);
    let audio_tx_clone = audio_tx.clone();
    tokio::spawn(async move {
        while let Some(msg) = audio_sub.next().await {
            match parse_audio_play(&msg.payload) {
                Ok((env, meta)) => {
                    let _ = audio_tx_clone.send(AudioPlayEvent {
                        trace_id: env.trace_id,
                        meta,
                    });
                }
                Err(err) => {
                    if !quiet_stderr {
                        eprintln!("warning: ignored invalid audio.play event: {err}");
                    }
                }
            }
        }
    });

    let mode_label = match &mode {
        CliMode::Tui => "tui",
        CliMode::HandsFree => "handsfree",
        CliMode::PushToTalk => "ptt",
        CliMode::Once { .. } => "once",
        CliMode::Interactive => "repl",
        CliMode::Help => "help",
    };

    if let Ok(state_bytes) =
        serde_json::to_vec(&Envelope::new_state_heartbeat("ready", 0, mode_label))
    {
        let _ = client
            .publish(SUBJECT_SYS_STATE_EDGE, state_bytes.into())
            .await;
    }

    let started_at = Instant::now();
    let hb_client = client.clone();
    let hb_mode = mode_label.to_string();
    let hb_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        interval.tick().await;
        loop {
            interval.tick().await;
            let uptime = started_at.elapsed().as_secs();
            if let Ok(bytes) =
                serde_json::to_vec(&Envelope::new_state_heartbeat("ready", uptime, &hb_mode))
            {
                let _ = hb_client
                    .publish(SUBJECT_SYS_STATE_EDGE, bytes.into())
                    .await;
            }
        }
    });

    let exit_code = match mode {
        CliMode::Help => ExitCode::SUCCESS,
        CliMode::Tui => {
            drop(resp_sub);
            let audio_rx = audio_tx.subscribe();
            let audio_player = AudioPlayerHandle::spawn(grpc_url.clone(), playback_enabled);
            match tui::run_tui(
                client.clone(),
                grpc_url,
                playback_enabled,
                audio_rx,
                audio_player,
            )
            .await
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("tui error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        CliMode::HandsFree => {
            let audio_rx = audio_tx.subscribe();
            let audio_player = AudioPlayerHandle::spawn(grpc_url.clone(), playback_enabled);
            match run_handsfree_loop(
                client.clone(),
                grpc_url,
                playback_enabled,
                resp_sub,
                digest_sub.expect("digest_sub initialized for handsfree"),
                audio_rx,
                audio_player,
            )
            .await
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("handsfree error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        CliMode::Once { prompt, sources } => {
            let captured_ctx = if sources.is_empty() {
                None
            } else {
                let cancel_flag = Arc::new(AtomicBool::new(false));
                let cap_res = tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        cancel_flag.store(true, Ordering::Relaxed);
                        eprintln!("cancelled.");
                        hb_task.abort();
                        return ExitCode::FAILURE;
                    }
                    res = capture_context_blocking(sources, false, Arc::clone(&cancel_flag)) => res,
                };
                match cap_res {
                    Ok((ctx, _)) => {
                        if let Some(badge) = ctx.badge_label() {
                            let trunc = if ctx.is_truncated() {
                                " | truncated"
                            } else {
                                ""
                            };
                            eprintln!("[context | {badge}{trunc}]");
                        }
                        Some(ctx)
                    }
                    Err(err) => {
                        eprintln!("error: {}", sanitize_error_detail(&err));
                        hb_task.abort();
                        return ExitCode::FAILURE;
                    }
                }
            };
            let env = match captured_ctx {
                Some(ctx) => Envelope::new_input_text_with_context(&prompt, Some(ctx)),
                None => Envelope::new_input_text(&prompt),
            };
            match send_text_and_wait_with_env(&client, &mut resp_sub, env, timeout).await {
                Ok((trace_id, reply)) => {
                    print_reply(&trace_id, &reply);
                    if reply.error.is_some() {
                        ExitCode::FAILURE
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        CliMode::PushToTalk => {
            let mut audio_rx = audio_tx.subscribe();
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            match run_push_to_talk(&mut lines, &mut resp_sub, &grpc_url, timeout).await {
                Ok((trace_id, reply)) => {
                    print_reply(&trace_id, &reply);
                    if reply.error.is_none() && playback_enabled {
                        play_tts_blocking(&mut audio_rx, &grpc_url, &trace_id).await;
                    }
                    if reply.error.is_some() {
                        ExitCode::FAILURE
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        CliMode::Interactive => {
            println!(
                "Jarvis Edge CLI connected to {nats_url} (gRPC: {grpc_url}). Commands: /clip /win /ocr /ctx, /focus [on [30m]|off], /digest, /ptt (voice), /stop (mute), /quit."
            );
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            let mut active_audio: Option<Arc<AtomicBool>> = None;
            let mut last_trace_id: Option<String> = None;
            let mut digest_sub = digest_sub.expect("digest_sub initialized for REPL");
            let mut digest_open = true;

            loop {
                print!("you> ");
                let _ = io::stdout().flush();

                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        cancel_active_audio(&mut active_audio);
                        if let Some(tid) = last_trace_id.take() {
                            let _ = publish_agent_cancel(&client, &tid, CancelReason::UserStop).await;
                        }
                        println!("\nbye.");
                        break;
                    }
                    maybe_digest = digest_sub.next(), if digest_open => {
                        match maybe_digest {
                            Some(msg) => {
                                if let Ok(ev) = parse_agent_digest(&msg.payload) {
                                    print_digest(&ev);
                                }
                            }
                            None => {
                                digest_open = false;
                            }
                        }
                    }
                    line_res = lines.next_line() => {
                        match line_res {
                            Ok(Some(line)) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                if matches!(trimmed, "/quit" | "/exit") {
                                    cancel_active_audio(&mut active_audio);
                                    if let Some(tid) = last_trace_id.take() {
                                        let _ = publish_agent_cancel(&client, &tid, CancelReason::UserStop).await;
                                    }
                                    println!("bye.");
                                    break;
                                }
                                if matches!(trimmed, "/stop" | "/s") {
                                    cancel_active_audio(&mut active_audio);
                                    if let Some(tid) = last_trace_id.take() {
                                        let _ = publish_agent_cancel(&client, &tid, CancelReason::UserStop).await;
                                    }
                                    println!("[audio stopped]");
                                    continue;
                                }
                                if let Some(focus_res) = parse_focus_command(trimmed) {
                                    match focus_res {
                                        Ok(payload) => {
                                            if let Err(err) = publish_sys_focus(&client, &payload, "edge-rust/cli").await {
                                                eprintln!("error: {err}");
                                            } else {
                                                println!("[focus command sent: {}]", payload.action.as_str());
                                            }
                                        }
                                        Err(err) => eprintln!("error: {err}"),
                                    }
                                    continue;
                                }
                                if matches!(trimmed, "/ptt" | "/v") {
                                    cancel_active_audio(&mut active_audio);
                                    if let Some(tid) = last_trace_id.take() {
                                        let _ = publish_agent_cancel(&client, &tid, CancelReason::NewInput).await;
                                    }
                                    let ptt_trace_id = Uuid::now_v7().to_string();
                                    let audio_rx = audio_tx.subscribe();
                                    tokio::select! {
                                        _ = tokio::signal::ctrl_c() => {
                                            cancel_active_audio(&mut active_audio);
                                            let _ = publish_agent_cancel(&client, &ptt_trace_id, CancelReason::UserStop).await;
                                            println!("\nbye.");
                                            break;
                                        }
                                        res = run_push_to_talk_with_trace(&mut lines, &mut resp_sub, &grpc_url, ptt_trace_id.clone(), timeout) => {
                                            match res {
                                                Ok((trace_id, reply)) => {
                                                    print_reply(&trace_id, &reply);
                                                    if reply.error.is_none() {
                                                        last_trace_id = Some(trace_id.clone());
                                                        spawn_tts_playback(
                                                            audio_rx,
                                                            grpc_url.clone(),
                                                            trace_id,
                                                            &mut active_audio,
                                                            playback_enabled,
                                                        );
                                                    }
                                                }
                                                Err(err) => eprintln!("error: {err}"),
                                            }
                                        }
                                    }
                                    continue;
                                }
                                let (prompt_to_send, context_to_send) =
                                    if let Some(cmd) = parse_context_command(trimmed) {
                                        let cancel_flag = Arc::new(AtomicBool::new(false));
                                        let cap_res = tokio::select! {
                                            _ = tokio::signal::ctrl_c() => {
                                                cancel_flag.store(true, Ordering::Relaxed);
                                                cancel_active_audio(&mut active_audio);
                                                if let Some(tid) = last_trace_id.take() {
                                                    let _ = publish_agent_cancel(&client, &tid, CancelReason::UserStop).await;
                                                }
                                                println!("\nbye.");
                                                break;
                                            }
                                            res = capture_context_blocking(cmd.sources, cmd.allow_partial, Arc::clone(&cancel_flag)) => res,
                                        };
                                        match cap_res {
                                            Ok((ctx, warnings)) => {
                                                if let Some(badge) = ctx.badge_label() {
                                                    let trunc = if ctx.is_truncated() {
                                                        " | truncated"
                                                    } else {
                                                        ""
                                                    };
                                                    println!("[context | {badge}{trunc}]");
                                                }
                                                for w in warnings {
                                                    eprintln!("[context warning] {}", sanitize_error_detail(&w));
                                                }
                                                (cmd.prompt, Some(ctx))
                                            }
                                            Err(err) => {
                                                eprintln!("error: {}", sanitize_error_detail(&err));
                                                continue;
                                            }
                                        }
                                    } else if trimmed.starts_with('/') {
                                        println!("Unknown command {trimmed:?}. Commands: /clip /win /ocr /ctx, /focus [on [30m]|off], /digest, /ptt (voice), /stop (stop audio), /quit.");
                                        continue;
                                    } else {
                                        (trimmed.to_string(), None)
                                    };

                                cancel_active_audio(&mut active_audio);
                                if let Some(tid) = last_trace_id.take() {
                                    let _ = publish_agent_cancel(&client, &tid, CancelReason::NewInput).await;
                                }
                                let req_env = Envelope::new_input_text_with_context(&prompt_to_send, context_to_send);
                                let req_trace_id = req_env.trace_id.clone();
                                let audio_rx = audio_tx.subscribe();
                                tokio::select! {
                                    _ = tokio::signal::ctrl_c() => {
                                        cancel_active_audio(&mut active_audio);
                                        let _ = publish_agent_cancel(&client, &req_trace_id, CancelReason::UserStop).await;
                                        println!("\nbye.");
                                        break;
                                    }
                                    res = send_text_and_wait_with_env(&client, &mut resp_sub, req_env, timeout) => {
                                        match res {
                                            Ok((trace_id, reply)) => {
                                                print_reply(&trace_id, &reply);
                                                if reply.error.is_none() {
                                                    last_trace_id = Some(trace_id.clone());
                                                    spawn_tts_playback(
                                                        audio_rx,
                                                        grpc_url.clone(),
                                                        trace_id,
                                                        &mut active_audio,
                                                        playback_enabled,
                                                    );
                                                }
                                            }
                                            Err(err) => eprintln!("error: {err}"),
                                        }
                                    }
                                }
                            }
                            Ok(None) => {
                                cancel_active_audio(&mut active_audio);
                                if let Some(tid) = last_trace_id.take() {
                                    let _ = publish_agent_cancel(&client, &tid, CancelReason::UserStop).await;
                                }
                                println!("\nbye.");
                                break;
                            }
                            Err(err) => {
                                cancel_active_audio(&mut active_audio);
                                eprintln!("stdin error: {err}");
                                return ExitCode::FAILURE;
                            }
                        }
                    }
                }
            }

            ExitCode::SUCCESS
        }
    };

    hb_task.abort();
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_context_flags_and_rejects_invalid_combinations() {
        assert_eq!(
            parse_args_from(["--once", "hello"]).unwrap(),
            CliMode::Once {
                prompt: "hello".to_string(),
                sources: vec![],
            }
        );

        assert_eq!(
            parse_args_from(["--clip", "--win", "--once", "Resuma", "isto"]).unwrap(),
            CliMode::Once {
                prompt: "Resuma isto".to_string(),
                sources: vec![ContextSource::Clipboard, ContextSource::ActiveWindow],
            }
        );

        assert_eq!(
            parse_args_from(["-p", "--ocr", "--clip", "Explique"]).unwrap(),
            CliMode::Once {
                prompt: "Explique".to_string(),
                sources: vec![ContextSource::Ocr, ContextSource::Clipboard],
            }
        );

        assert_eq!(
            parse_args_from(["--clip"]).unwrap(),
            CliMode::Once {
                prompt: DEFAULT_CONTEXT_PROMPT.to_string(),
                sources: vec![ContextSource::Clipboard],
            }
        );

        assert_eq!(
            parse_args_from(["--once", "--win"]).unwrap(),
            CliMode::Once {
                prompt: DEFAULT_CONTEXT_PROMPT.to_string(),
                sources: vec![ContextSource::ActiveWindow],
            }
        );

        assert_eq!(
            parse_args_from::<[&str; 0], &str>([]).unwrap(),
            CliMode::Interactive
        );
        assert_eq!(parse_args_from(["--help"]).unwrap(), CliMode::Help);
        assert_eq!(parse_args_from(["-h"]).unwrap(), CliMode::Help);

        assert_eq!(
            parse_args_from(["--clip", "--clip", "--win", "--once", "Resuma", "isto"]).unwrap(),
            CliMode::Once {
                prompt: "Resuma isto".to_string(),
                sources: vec![ContextSource::Clipboard, ContextSource::ActiveWindow],
            }
        );

        assert_eq!(
            parse_args_from(["--once", "--", "--clip"]).unwrap(),
            CliMode::Once {
                prompt: "--clip".to_string(),
                sources: vec![],
            }
        );

        assert!(parse_args_from(["--once"]).is_err());
        assert!(parse_args_from(["--clip", "--once", ""]).is_err());
        assert!(parse_args_from(["--clip", "--once", "   "]).is_err());
        assert!(parse_args_from(["--clip", "--tui"]).is_err());
        assert!(parse_args_from(["--tui", "--clip"]).is_err());
        assert!(parse_args_from(["--ocr", "--handsfree"]).is_err());
        assert!(parse_args_from(["--handsfree", "--ocr"]).is_err());
        assert!(parse_args_from(["--win", "--ptt"]).is_err());
        assert!(parse_args_from(["--ptt", "--win"]).is_err());
        assert!(parse_args_from(["--help", "--clip"]).is_err());
        assert!(parse_args_from(["--unknown"]).is_err());
    }
}
