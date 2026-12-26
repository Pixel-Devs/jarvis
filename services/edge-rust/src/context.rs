use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_MAX_CONTEXT_FIELD_BYTES: usize = 8192;
pub const MAX_ALLOWED_CONTEXT_FIELD_BYTES: usize = 256 * 1024;
pub const DEFAULT_CONTEXT_PROMPT: &str = "Analise o contexto anexado.";

const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(5);
const ACTIVE_WINDOW_TIMEOUT: Duration = Duration::from_secs(5);
const SLURP_TIMEOUT: Duration = Duration::from_secs(60);
const GRIM_TIMEOUT: Duration = Duration::from_secs(10);
const TESSERACT_TIMEOUT: Duration = Duration::from_secs(30);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const THREAD_JOIN_GRACE: Duration = Duration::from_millis(250);
const MAX_META_STDOUT_BYTES: usize = 64 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;
const MAX_OCR_PNG_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_DETAIL_CHARS: usize = 160;

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

pub fn max_context_field_bytes_from_env() -> usize {
    std::env::var("MAX_CONTEXT_FIELD_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v > 0)
        .map(|v| v.min(MAX_ALLOWED_CONTEXT_FIELD_BYTES))
        .unwrap_or(DEFAULT_MAX_CONTEXT_FIELD_BYTES)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSource {
    Clipboard,
    ActiveWindow,
    Ocr,
}

impl ContextSource {
    pub fn short_badge(self) -> &'static str {
        match self {
            ContextSource::Clipboard => "clip",
            ContextSource::ActiveWindow => "win",
            ContextSource::Ocr => "ocr",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveWindowContext {
    pub class: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostContext {
    pub sources: Vec<ContextSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window: Option<ActiveWindowContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

impl HostContext {
    pub fn is_truncated(&self) -> bool {
        self.truncated.unwrap_or(false)
    }

    pub fn badge_label(&self) -> Option<String> {
        if self.sources.is_empty() {
            return None;
        }
        let joined = self
            .sources
            .iter()
            .map(|s| s.short_badge())
            .collect::<Vec<_>>()
            .join(",");
        Some(format!("ctx:{joined}"))
    }
}

/// Truncates `s` to at most `max_bytes` bytes without splitting a UTF-8 code point.
/// Returns `(truncated_string, was_truncated)`.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    if max_bytes == 0 {
        return (String::new(), !s.is_empty());
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

/// Strips ASCII control characters and Unicode bidi overrides, collapsing newlines/tabs,
/// and truncates surfaced diagnostics so error strings stay single-line and bounded.
pub fn sanitize_error_detail(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        if matches!(ch, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}') {
            continue;
        }
        let mapped = match ch {
            '\r' | '\n' | '\t' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        if chars >= MAX_ERROR_DETAIL_CHARS {
            truncated = true;
            break;
        }
        out.push(mapped);
        chars += 1;
    }
    let trimmed = out.trim().to_string();
    if truncated {
        format!("{trimmed}...")
    } else {
        trimmed
    }
}

pub trait ContextProvider: Send + Sync {
    fn capture_clipboard(&self) -> Result<String, String>;
    fn capture_active_window(&self) -> Result<ActiveWindowContext, String>;
    fn capture_ocr(&self) -> Result<String, String>;
}

#[derive(Debug, Clone)]
pub struct HostContextProvider {
    cancel: Option<Arc<AtomicBool>>,
    max_text_bytes: usize,
}

impl Default for HostContextProvider {
    fn default() -> Self {
        Self {
            cancel: None,
            max_text_bytes: DEFAULT_MAX_CONTEXT_FIELD_BYTES,
        }
    }
}

impl HostContextProvider {
    pub fn with_cancel(cancel: Arc<AtomicBool>, max_text_bytes: usize) -> Self {
        let clamped = if max_text_bytes == 0 {
            DEFAULT_MAX_CONTEXT_FIELD_BYTES
        } else {
            max_text_bytes.min(MAX_ALLOWED_CONTEXT_FIELD_BYTES)
        };
        Self {
            cancel: Some(cancel),
            max_text_bytes: clamped,
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
    }

    fn text_read_limit(&self) -> usize {
        self.max_text_bytes.saturating_add(64)
    }
}

struct CmdOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_overflow: bool,
}

#[derive(Debug)]
enum CmdError {
    NotFound,
    Timeout(Duration),
    Cancelled,
    Failed(String),
}

fn kill_process_group(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        if pid > 0 {
            // SAFETY: child was spawned with CommandExt::process_group(0), so -pid targets only it.
            unsafe {
                let _ = kill(-pid, 9);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn read_bounded<R: Read>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut limited = reader.by_ref().take(limit.saturating_add(1) as u64);
    let _ = limited.read_to_end(&mut buf);
    let overflow = buf.len() > limit;
    if overflow {
        buf.truncate(limit);
    }
    (buf, overflow)
}

fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<CmdOutput, CmdError> {
    if cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
        return Err(CmdError::Cancelled);
    }

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            CmdError::NotFound
        } else {
            CmdError::Failed(format!("failed to spawn {program}: {err}"))
        }
    })?;

    let stdout_pipe = match child.stdout.take() {
        Some(p) => p,
        None => {
            kill_process_group(&mut child);
            return Err(CmdError::Failed(format!(
                "{program} stdout pipe unavailable"
            )));
        }
    };
    let stderr_pipe = match child.stderr.take() {
        Some(p) => p,
        None => {
            kill_process_group(&mut child);
            return Err(CmdError::Failed(format!(
                "{program} stderr pipe unavailable"
            )));
        }
    };

    let stdout_done = Arc::new(AtomicBool::new(false));
    let stdout_overflow_flag = Arc::new(AtomicBool::new(false));
    let (stdout_tx, stdout_rx) = mpsc::sync_channel::<(Vec<u8>, bool)>(1);
    let out_done_c = Arc::clone(&stdout_done);
    let out_ovf_c = Arc::clone(&stdout_overflow_flag);
    thread::spawn(move || {
        let (buf, overflow) = read_bounded(stdout_pipe, max_stdout_bytes);
        if overflow {
            out_ovf_c.store(true, Ordering::Relaxed);
        }
        out_done_c.store(true, Ordering::Relaxed);
        let _ = stdout_tx.send((buf, overflow));
    });

    let (stderr_tx, stderr_rx) = mpsc::sync_channel::<(Vec<u8>, bool)>(1);
    thread::spawn(move || {
        let res = read_bounded(stderr_pipe, max_stderr_bytes);
        let _ = stderr_tx.send(res);
    });

    let writer_rx = stdin_bytes.map(|bytes| {
        let payload = bytes.to_vec();
        let mut stdin_pipe = child.stdin.take();
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        thread::spawn(move || {
            if let Some(mut pipe) = stdin_pipe.take() {
                let _ = pipe.write_all(&payload);
                let _ = pipe.flush();
            }
            let _ = tx.send(());
        });
        rx
    });

    let start = Instant::now();
    let mut killed_for_overflow = false;
    let status_success = loop {
        if cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            kill_process_group(&mut child);
            let _ = stdout_rx.recv_timeout(THREAD_JOIN_GRACE);
            let _ = stderr_rx.recv_timeout(THREAD_JOIN_GRACE);
            if let Some(rx) = writer_rx {
                let _ = rx.recv_timeout(THREAD_JOIN_GRACE);
            }
            return Err(CmdError::Cancelled);
        }
        if stdout_overflow_flag.load(Ordering::Relaxed) {
            kill_process_group(&mut child);
            killed_for_overflow = true;
            break true;
        }
        match child.try_wait() {
            Ok(Some(st)) => break st.success(),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    kill_process_group(&mut child);
                    let _ = stdout_rx.recv_timeout(THREAD_JOIN_GRACE);
                    let _ = stderr_rx.recv_timeout(THREAD_JOIN_GRACE);
                    if let Some(rx) = writer_rx {
                        let _ = rx.recv_timeout(THREAD_JOIN_GRACE);
                    }
                    return Err(CmdError::Timeout(timeout));
                }
                thread::sleep(WAIT_POLL_INTERVAL);
            }
            Err(err) => {
                kill_process_group(&mut child);
                let _ = stdout_rx.recv_timeout(THREAD_JOIN_GRACE);
                let _ = stderr_rx.recv_timeout(THREAD_JOIN_GRACE);
                if let Some(rx) = writer_rx {
                    let _ = rx.recv_timeout(THREAD_JOIN_GRACE);
                }
                return Err(CmdError::Failed(format!(
                    "failed waiting on {program}: {err}"
                )));
            }
        }
    };

    if let Some(rx) = writer_rx {
        let _ = rx.recv_timeout(THREAD_JOIN_GRACE);
    }
    let (stdout, stdout_overflow) = stdout_rx
        .recv_timeout(Duration::from_secs(1))
        .unwrap_or_default();
    let (stderr, _) = stderr_rx
        .recv_timeout(Duration::from_secs(1))
        .unwrap_or_default();

    Ok(CmdOutput {
        success: status_success,
        stdout,
        stderr,
        stdout_overflow: stdout_overflow || killed_for_overflow,
    })
}

fn is_empty_clipboard_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("nothing is copied")
        || lower.contains("no selection")
        || lower.contains("selection clipboard is empty")
        || lower.contains("target string not available")
        || lower.contains("clipboard is empty")
}

fn is_non_text_clipboard_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("no suitable type")
        || lower.contains("no matching mime type")
        || lower.contains("not available in")
}

fn is_wayland_unavailable_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("wayland")
        || lower.contains("display")
        || lower.contains("connection refused")
        || lower.contains("failed to connect")
        || lower.contains("compositor")
}

fn is_missing_tessdata_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("error opening data file")
        || lower.contains("failed loading language")
        || lower.contains("por.traineddata")
}

fn binary_exists_in_path(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return true;
        }
    }
    false
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

pub fn parse_hyprctl_active_window(raw: &str) -> Result<ActiveWindowContext, String> {
    let value: Value = serde_json::from_str(raw.trim())
        .map_err(|err| format!("failed to parse hyprctl activewindow JSON: {err}"))?;
    let Some(obj) = value.as_object() else {
        return Err("hyprctl activewindow returned non-object JSON".to_string());
    };
    if obj.is_empty() {
        return Err("no active window is currently focused".to_string());
    }

    let class = obj
        .get("class")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let workspace = obj
        .get("workspace")
        .and_then(Value::as_object)
        .and_then(|ws| ws.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    if class.trim().is_empty() && title.trim().is_empty() {
        return Err("no active window is currently focused".to_string());
    }

    Ok(ActiveWindowContext {
        class,
        title,
        workspace,
    })
}

/// Validates exact `slurp` geometry output: `<signed_int>,<signed_int> <pos_int>x<pos_int>`.
pub fn parse_slurp_geometry(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let (xy, wh) = trimmed
        .split_once(' ')
        .ok_or_else(|| "OCR region selection returned invalid geometry".to_string())?;
    let (x_str, y_str) = xy
        .split_once(',')
        .ok_or_else(|| "OCR region selection returned invalid geometry".to_string())?;
    let (w_str, h_str) = wh
        .split_once('x')
        .ok_or_else(|| "OCR region selection returned invalid geometry".to_string())?;
    if wh.contains(' ') {
        return Err("OCR region selection returned invalid geometry".to_string());
    }
    let x: i64 = x_str
        .parse()
        .map_err(|_| "OCR region selection returned invalid geometry".to_string())?;
    let y: i64 = y_str
        .parse()
        .map_err(|_| "OCR region selection returned invalid geometry".to_string())?;
    let w: u64 = w_str
        .parse()
        .map_err(|_| "OCR region selection returned invalid geometry".to_string())?;
    let h: u64 = h_str
        .parse()
        .map_err(|_| "OCR region selection returned invalid geometry".to_string())?;
    if w == 0 || h == 0 {
        return Err("OCR region selection returned empty geometry".to_string());
    }
    Ok(format!("{x},{y} {w}x{h}"))
}

impl ContextProvider for HostContextProvider {
    fn capture_clipboard(&self) -> Result<String, String> {
        let limit = self.text_read_limit();
        let cancel = self.cancel.as_ref();

        // Wayland primary path: request text MIME type so copied images aren't decoded as garbage.
        match run_command_with_timeout(
            "wl-paste",
            &["--no-newline", "--type", "text"],
            None,
            CLIPBOARD_TIMEOUT,
            limit,
            MAX_STDERR_BYTES,
            cancel,
        ) {
            Ok(out) if out.success => {
                let text = String::from_utf8_lossy(&out.stdout).into_owned();
                if text.trim().is_empty() && !out.stdout_overflow {
                    return Err("clipboard is empty".to_string());
                }
                return Ok(text);
            }
            Ok(out) => {
                let stderr = sanitize_error_detail(&String::from_utf8_lossy(&out.stderr));
                if is_empty_clipboard_stderr(&stderr) {
                    return Err("clipboard is empty".to_string());
                }
                if is_non_text_clipboard_stderr(&stderr) {
                    return Err("clipboard does not contain text".to_string());
                }
                if !is_wayland_unavailable_stderr(&stderr) {
                    return Err(if stderr.is_empty() {
                        "clipboard capture failed: wl-paste exited with non-zero status".to_string()
                    } else {
                        format!("clipboard capture failed: wl-paste: {stderr}")
                    });
                }
            }
            Err(CmdError::NotFound) => {}
            Err(CmdError::Cancelled) => return Err("context capture cancelled".to_string()),
            Err(CmdError::Timeout(dur)) => {
                return Err(format!(
                    "clipboard capture timed out after {}s",
                    dur.as_secs()
                ));
            }
            Err(CmdError::Failed(msg)) => {
                return Err(format!(
                    "clipboard capture failed: {}",
                    sanitize_error_detail(&msg)
                ));
            }
        }

        // X11 fallback path (xclip/xsel do not append a synthetic trailing newline).
        let x11_candidates: [(&str, &[&str]); 2] = [
            ("xclip", &["-o", "-selection", "clipboard"]),
            ("xsel", &["-ob"]),
        ];

        let mut saw_empty = false;
        let mut saw_available = false;
        let mut last_err: Option<String> = None;

        for (bin, args) in x11_candidates {
            match run_command_with_timeout(
                bin,
                args,
                None,
                CLIPBOARD_TIMEOUT,
                limit,
                MAX_STDERR_BYTES,
                cancel,
            ) {
                Ok(out) if out.success => {
                    saw_available = true;
                    let text = String::from_utf8_lossy(&out.stdout).into_owned();
                    if text.trim().is_empty() && !out.stdout_overflow {
                        saw_empty = true;
                        continue;
                    }
                    return Ok(text);
                }
                Ok(out) => {
                    saw_available = true;
                    let stderr = sanitize_error_detail(&String::from_utf8_lossy(&out.stderr));
                    if is_empty_clipboard_stderr(&stderr) {
                        saw_empty = true;
                    } else if !stderr.is_empty() {
                        last_err = Some(format!("{bin}: {stderr}"));
                    } else {
                        last_err = Some(format!("{bin} exited with non-zero status"));
                    }
                }
                Err(CmdError::NotFound) => continue,
                Err(CmdError::Cancelled) => return Err("context capture cancelled".to_string()),
                Err(CmdError::Timeout(dur)) => {
                    return Err(format!("{bin} timed out after {}s", dur.as_secs()));
                }
                Err(CmdError::Failed(msg)) => {
                    saw_available = true;
                    last_err = Some(sanitize_error_detail(&msg));
                }
            }
        }

        if let Some(err) = last_err {
            return Err(format!("clipboard capture failed: {err}"));
        }
        if saw_empty {
            return Err("clipboard is empty".to_string());
        }
        if !saw_available {
            return Err(
                "clipboard unavailable: install wl-paste (Wayland) or xclip/xsel (X11)".to_string(),
            );
        }
        Err("clipboard capture failed: unknown error".to_string())
    }

    fn capture_active_window(&self) -> Result<ActiveWindowContext, String> {
        let cancel = self.cancel.as_ref();
        let mut hypr_err: Option<String> = None;

        match run_command_with_timeout(
            "hyprctl",
            &["activewindow", "-j"],
            None,
            ACTIVE_WINDOW_TIMEOUT,
            MAX_META_STDOUT_BYTES,
            MAX_STDERR_BYTES,
            cancel,
        ) {
            Ok(out) if out.success => {
                if out.stdout_overflow {
                    return Err("active window metadata exceeded size limit".to_string());
                }
                let raw = String::from_utf8_lossy(&out.stdout);
                return parse_hyprctl_active_window(&raw);
            }
            Ok(out) => {
                // Never echo raw hyprctl stdout in errors (it may contain window title/class).
                let stderr = sanitize_error_detail(&String::from_utf8_lossy(&out.stderr));
                hypr_err = Some(if !stderr.is_empty() {
                    format!("hyprctl: {stderr}")
                } else {
                    "hyprctl activewindow failed".to_string()
                });
            }
            Err(CmdError::NotFound) => {}
            Err(CmdError::Cancelled) => return Err("context capture cancelled".to_string()),
            Err(CmdError::Timeout(dur)) => {
                return Err(format!(
                    "active window capture timed out after {}s",
                    dur.as_secs()
                ));
            }
            Err(CmdError::Failed(msg)) => {
                hypr_err = Some(sanitize_error_detail(&msg));
            }
        }

        match run_command_with_timeout(
            "xdotool",
            &["getactivewindow", "getwindowname"],
            None,
            ACTIVE_WINDOW_TIMEOUT,
            MAX_META_STDOUT_BYTES,
            MAX_STDERR_BYTES,
            cancel,
        ) {
            Ok(out) if out.success => {
                let raw_title = String::from_utf8_lossy(&out.stdout);
                let title = raw_title
                    .strip_suffix('\n')
                    .unwrap_or(&raw_title)
                    .strip_suffix('\r')
                    .unwrap_or_else(|| raw_title.strip_suffix('\n').unwrap_or(&raw_title))
                    .trim()
                    .to_string();
                if title.is_empty() {
                    return Err("no active window is currently focused".to_string());
                }
                let class = run_command_with_timeout(
                    "xdotool",
                    &["getactivewindow", "getwindowclassname"],
                    None,
                    ACTIVE_WINDOW_TIMEOUT,
                    MAX_META_STDOUT_BYTES,
                    MAX_STDERR_BYTES,
                    cancel,
                )
                .ok()
                .filter(|c| c.success)
                .map(|c| String::from_utf8_lossy(&c.stdout).trim().to_string())
                .unwrap_or_default();
                Ok(ActiveWindowContext {
                    class,
                    title,
                    workspace: None,
                })
            }
            Ok(out) => {
                let stderr = sanitize_error_detail(&String::from_utf8_lossy(&out.stderr));
                Err(format!(
                    "active window capture failed: {}",
                    if !stderr.is_empty() {
                        format!("xdotool: {stderr}")
                    } else {
                        hypr_err
                            .unwrap_or_else(|| "xdotool exited with non-zero status".to_string())
                    }
                ))
            }
            Err(CmdError::NotFound) => {
                if let Some(err) = hypr_err {
                    Err(format!(
                        "active window unavailable ({err}; xdotool not found)"
                    ))
                } else {
                    Err(
                        "active window unavailable: install hyprctl (Hyprland) or xdotool (X11)"
                            .to_string(),
                    )
                }
            }
            Err(CmdError::Cancelled) => Err("context capture cancelled".to_string()),
            Err(CmdError::Timeout(dur)) => Err(format!(
                "active window capture timed out after {}s",
                dur.as_secs()
            )),
            Err(CmdError::Failed(msg)) => Err(format!(
                "active window capture failed: {}",
                sanitize_error_detail(&msg)
            )),
        }
    }

    fn capture_ocr(&self) -> Result<String, String> {
        if self.is_cancelled() {
            return Err("context capture cancelled".to_string());
        }
        let missing: Vec<&str> = ["slurp", "grim", "tesseract"]
            .into_iter()
            .filter(|bin| !binary_exists_in_path(bin))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "OCR unavailable: missing required binary/binaries: {} (install grim, slurp, and tesseract)",
                missing.join(", ")
            ));
        }

        let cancel = self.cancel.as_ref();
        let slurp_out = run_command_with_timeout(
            "slurp",
            &[],
            None,
            SLURP_TIMEOUT,
            MAX_META_STDOUT_BYTES,
            MAX_STDERR_BYTES,
            cancel,
        )
        .map_err(|err| match err {
            CmdError::NotFound => "OCR unavailable: slurp not found".to_string(),
            CmdError::Cancelled => "context capture cancelled".to_string(),
            CmdError::Timeout(dur) => {
                format!("OCR region selection timed out after {}s", dur.as_secs())
            }
            CmdError::Failed(msg) => {
                format!(
                    "OCR region selection failed: {}",
                    sanitize_error_detail(&msg)
                )
            }
        })?;

        if !slurp_out.success {
            return Err("OCR region selection cancelled or failed".to_string());
        }

        let region = parse_slurp_geometry(&String::from_utf8_lossy(&slurp_out.stdout))?;

        let grim_out = run_command_with_timeout(
            "grim",
            &["-g", &region, "-"],
            None,
            GRIM_TIMEOUT,
            MAX_OCR_PNG_BYTES,
            MAX_STDERR_BYTES,
            cancel,
        )
        .map_err(|err| match err {
            CmdError::NotFound => "OCR unavailable: grim not found".to_string(),
            CmdError::Cancelled => "context capture cancelled".to_string(),
            CmdError::Timeout(dur) => format!("OCR screenshot timed out after {}s", dur.as_secs()),
            CmdError::Failed(msg) => {
                format!("OCR screenshot failed: {}", sanitize_error_detail(&msg))
            }
        })?;

        if grim_out.stdout_overflow {
            return Err("OCR screenshot exceeded 16 MiB memory limit".to_string());
        }
        if !grim_out.success || grim_out.stdout.is_empty() {
            let stderr = sanitize_error_detail(&String::from_utf8_lossy(&grim_out.stderr));
            return Err(if stderr.is_empty() {
                "OCR screenshot failed or returned empty image".to_string()
            } else {
                format!("OCR screenshot failed: {stderr}")
            });
        }

        let png_bytes = grim_out.stdout;
        let text_limit = self.text_read_limit();
        let ocr_out = match run_command_with_timeout(
            "tesseract",
            &["stdin", "stdout", "-l", "por+eng"],
            Some(&png_bytes),
            TESSERACT_TIMEOUT,
            text_limit,
            MAX_STDERR_BYTES,
            cancel,
        ) {
            Ok(out) if out.success => out,
            Ok(out) => {
                let first_stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                if self.is_cancelled() {
                    return Err("context capture cancelled".to_string());
                }
                if is_missing_tessdata_stderr(&first_stderr) {
                    // Retry with English-only traineddata when `por` is not installed.
                    run_command_with_timeout(
                        "tesseract",
                        &["stdin", "stdout", "-l", "eng"],
                        Some(&png_bytes),
                        TESSERACT_TIMEOUT,
                        text_limit,
                        MAX_STDERR_BYTES,
                        cancel,
                    )
                    .map_err(|err| match err {
                        CmdError::NotFound => "OCR unavailable: tesseract not found".to_string(),
                        CmdError::Cancelled => "context capture cancelled".to_string(),
                        CmdError::Timeout(dur) => {
                            format!("OCR recognition timed out after {}s", dur.as_secs())
                        }
                        CmdError::Failed(msg) => {
                            format!("OCR recognition failed: {}", sanitize_error_detail(&msg))
                        }
                    })?
                } else {
                    let detail = sanitize_error_detail(&first_stderr);
                    return Err(if detail.is_empty() {
                        "OCR recognition failed".to_string()
                    } else {
                        format!("OCR recognition failed: {detail}")
                    });
                }
            }
            Err(err) => {
                return Err(match err {
                    CmdError::NotFound => "OCR unavailable: tesseract not found".to_string(),
                    CmdError::Cancelled => "context capture cancelled".to_string(),
                    CmdError::Timeout(dur) => {
                        format!("OCR recognition timed out after {}s", dur.as_secs())
                    }
                    CmdError::Failed(msg) => {
                        format!("OCR recognition failed: {}", sanitize_error_detail(&msg))
                    }
                });
            }
        };

        if !ocr_out.success {
            let stderr = sanitize_error_detail(&String::from_utf8_lossy(&ocr_out.stderr));
            return Err(if stderr.is_empty() {
                "OCR recognition failed".to_string()
            } else {
                format!("OCR recognition failed: {stderr}")
            });
        }

        let text = String::from_utf8_lossy(&ocr_out.stdout).trim().to_string();
        if text.is_empty() {
            return Err("OCR found no readable text in selected region".to_string());
        }
        Ok(text)
    }
}

pub fn collect_host_context(
    provider: &dyn ContextProvider,
    requested: &[ContextSource],
    max_field_bytes: usize,
    allow_partial: bool,
) -> Result<(HostContext, Vec<String>), String> {
    let mut deduped: Vec<ContextSource> = Vec::new();
    for &src in requested {
        if !deduped.contains(&src) {
            deduped.push(src);
        }
    }
    if deduped.is_empty() {
        return Err("no context sources requested".to_string());
    }

    let mut captured_sources: Vec<ContextSource> = Vec::new();
    let mut clipboard: Option<String> = None;
    let mut active_window: Option<ActiveWindowContext> = None;
    let mut ocr_text: Option<String> = None;
    let mut truncated = false;
    let mut warnings: Vec<String> = Vec::new();

    for src in deduped {
        match src {
            ContextSource::Clipboard => match provider.capture_clipboard() {
                Ok(raw) => {
                    let (text, was_trunc) = truncate_utf8_bytes(&raw, max_field_bytes);
                    if text.is_empty() {
                        let msg = "clipboard content could not fit in MAX_CONTEXT_FIELD_BYTES"
                            .to_string();
                        if !allow_partial {
                            return Err(msg);
                        }
                        warnings.push(format!("clipboard skipped: {msg}"));
                        continue;
                    }
                    truncated |= was_trunc;
                    clipboard = Some(text);
                    captured_sources.push(ContextSource::Clipboard);
                }
                Err(err) => {
                    if !allow_partial {
                        return Err(err);
                    }
                    warnings.push(format!("clipboard skipped: {err}"));
                }
            },
            ContextSource::ActiveWindow => match provider.capture_active_window() {
                Ok(raw_win) => {
                    let (class, c_trunc) = truncate_utf8_bytes(&raw_win.class, max_field_bytes);
                    let (title, t_trunc) = truncate_utf8_bytes(&raw_win.title, max_field_bytes);
                    let workspace = raw_win.workspace.map(|ws| {
                        let (w, w_trunc) = truncate_utf8_bytes(&ws, max_field_bytes);
                        truncated |= w_trunc;
                        w
                    });
                    truncated |= c_trunc || t_trunc;
                    active_window = Some(ActiveWindowContext {
                        class,
                        title,
                        workspace,
                    });
                    captured_sources.push(ContextSource::ActiveWindow);
                }
                Err(err) => {
                    if !allow_partial {
                        return Err(err);
                    }
                    warnings.push(format!("active window skipped: {err}"));
                }
            },
            ContextSource::Ocr => match provider.capture_ocr() {
                Ok(raw) => {
                    let (text, was_trunc) = truncate_utf8_bytes(&raw, max_field_bytes);
                    if text.is_empty() {
                        let msg =
                            "OCR content could not fit in MAX_CONTEXT_FIELD_BYTES".to_string();
                        if !allow_partial {
                            return Err(msg);
                        }
                        warnings.push(format!("ocr skipped: {msg}"));
                        continue;
                    }
                    truncated |= was_trunc;
                    ocr_text = Some(text);
                    captured_sources.push(ContextSource::Ocr);
                }
                Err(err) => {
                    if !allow_partial {
                        return Err(err);
                    }
                    warnings.push(format!("ocr skipped: {err}"));
                }
            },
        }
    }

    if captured_sources.is_empty() {
        return Err(if warnings.is_empty() {
            "no context could be captured".to_string()
        } else {
            warnings.join("; ")
        });
    }

    let ctx = HostContext {
        sources: captured_sources,
        clipboard,
        active_window,
        ocr_text,
        truncated: if truncated { Some(true) } else { None },
    };

    Ok((ctx, warnings))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCommand {
    pub sources: Vec<ContextSource>,
    pub prompt: String,
    pub allow_partial: bool,
}

pub fn parse_context_command(input: &str) -> Option<ContextCommand> {
    let trimmed = input.trim();
    let (cmd, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((c, r)) => (c, r.trim()),
        None => (trimmed, ""),
    };

    let (sources, allow_partial) = match cmd {
        "/clip" => (vec![ContextSource::Clipboard], false),
        "/win" => (vec![ContextSource::ActiveWindow], false),
        "/ocr" => (vec![ContextSource::Ocr], false),
        "/ctx" => (
            vec![ContextSource::Clipboard, ContextSource::ActiveWindow],
            true,
        ),
        _ => return None,
    };

    let prompt = if rest.is_empty() {
        DEFAULT_CONTEXT_PROMPT.to_string()
    } else {
        rest.to_string()
    };

    Some(ContextCommand {
        sources,
        prompt,
        allow_partial,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockProvider {
        clipboard: Result<String, String>,
        window: Result<ActiveWindowContext, String>,
        ocr: Result<String, String>,
    }

    impl ContextProvider for MockProvider {
        fn capture_clipboard(&self) -> Result<String, String> {
            self.clipboard.clone()
        }

        fn capture_active_window(&self) -> Result<ActiveWindowContext, String> {
            self.window.clone()
        }

        fn capture_ocr(&self) -> Result<String, String> {
            self.ocr.clone()
        }
    }

    #[test]
    fn parse_hyprctl_active_window_handles_full_minimal_and_empty() {
        let full = r#"{
            "address": "0x123",
            "class": "kitty",
            "title": "nvim src/main.rs",
            "workspace": {"id": 2, "name": "2:code"}
        }"#;
        let parsed = parse_hyprctl_active_window(full).expect("parse full hyprctl JSON");
        assert_eq!(parsed.class, "kitty");
        assert_eq!(parsed.title, "nvim src/main.rs");
        assert_eq!(parsed.workspace.as_deref(), Some("2:code"));

        let no_ws = r#"{"class": "firefox", "title": "Docs", "workspace": {"name": "  "}}"#;
        let parsed_no_ws = parse_hyprctl_active_window(no_ws).expect("parse without workspace");
        assert_eq!(parsed_no_ws.class, "firefox");
        assert_eq!(parsed_no_ws.title, "Docs");
        assert_eq!(parsed_no_ws.workspace, None);

        assert!(parse_hyprctl_active_window("{}").is_err());
        assert!(parse_hyprctl_active_window("[]").is_err());
        assert!(parse_hyprctl_active_window(r#"{"class": 123, "title": 456}"#).is_err());
        assert!(parse_hyprctl_active_window(r#"{"class":"  ","title":""}"#).is_err());
        assert!(parse_hyprctl_active_window("not json").is_err());
    }

    #[test]
    fn parse_slurp_geometry_accepts_negative_multimonitor_coords_and_rejects_bad() {
        assert_eq!(
            parse_slurp_geometry("-500,200 300x400\n").unwrap(),
            "-500,200 300x400"
        );
        assert_eq!(
            parse_slurp_geometry("0,-10 100x50").unwrap(),
            "0,-10 100x50"
        );
        assert!(parse_slurp_geometry("").is_err());
        assert!(parse_slurp_geometry("-badflag").is_err());
        assert!(parse_slurp_geometry("10,20 0x50").is_err());
        assert!(parse_slurp_geometry("10,20 50x0").is_err());
        assert!(parse_slurp_geometry("10,20 50x50 extra").is_err());
    }

    #[test]
    fn truncate_utf8_bytes_respects_multibyte_boundaries() {
        let sample = "aé🚀z";
        assert_eq!(sample.len(), 8);

        let (full, trunc) = truncate_utf8_bytes(sample, 8);
        assert_eq!(full, sample);
        assert!(!trunc);

        let (cut_emoji, trunc_emoji) = truncate_utf8_bytes(sample, 4);
        assert_eq!(cut_emoji, "aé");
        assert!(trunc_emoji);

        let (cut_accent, trunc_accent) = truncate_utf8_bytes(sample, 2);
        assert_eq!(cut_accent, "a");
        assert!(trunc_accent);

        let (cut_zero, trunc_zero) = truncate_utf8_bytes(sample, 0);
        assert_eq!(cut_zero, "");
        assert!(trunc_zero);

        let (empty, trunc_empty) = truncate_utf8_bytes("", 0);
        assert_eq!(empty, "");
        assert!(!trunc_empty);
    }

    #[test]
    fn parse_context_command_handles_all_aliases_defaults_and_non_matches() {
        let clip = parse_context_command("/clip Explique este erro").expect("parse /clip");
        assert_eq!(clip.sources, vec![ContextSource::Clipboard]);
        assert_eq!(clip.prompt, "Explique este erro");
        assert!(!clip.allow_partial);

        let tab_clip = parse_context_command("/clip\tLinha").expect("parse tab /clip");
        assert_eq!(tab_clip.prompt, "Linha");
        let nl_clip = parse_context_command("/clip\nLinha").expect("parse newline /clip");
        assert_eq!(nl_clip.prompt, "Linha");

        let win = parse_context_command("/win").expect("parse bare /win");
        assert_eq!(win.sources, vec![ContextSource::ActiveWindow]);
        assert_eq!(win.prompt, DEFAULT_CONTEXT_PROMPT);

        let ocr = parse_context_command("  /ocr   Traduza isto  ").expect("parse /ocr");
        assert_eq!(ocr.sources, vec![ContextSource::Ocr]);
        assert_eq!(ocr.prompt, "Traduza isto");

        let ctx = parse_context_command("/ctx").expect("parse bare /ctx");
        assert_eq!(
            ctx.sources,
            vec![ContextSource::Clipboard, ContextSource::ActiveWindow]
        );
        assert_eq!(ctx.prompt, DEFAULT_CONTEXT_PROMPT);
        assert!(ctx.allow_partial);

        assert!(parse_context_command("/CLIP hello").is_none());
        assert!(parse_context_command("/clipboard hello").is_none());
        assert!(parse_context_command("/window").is_none());
        assert!(parse_context_command("normal text /clip").is_none());
    }

    #[test]
    fn collect_host_context_with_mock_provider_covers_truncation_and_partial() {
        let provider = MockProvider {
            clipboard: Ok("ação rápida".to_string()),
            window: Ok(ActiveWindowContext {
                class: "kitty-term".to_string(),
                title: "Jarvis-Long-Title".to_string(),
                workspace: Some("workspace-1".to_string()),
            }),
            ocr: Ok("Texto OCR".to_string()),
        };

        assert!(collect_host_context(&provider, &[], 8, false).is_err());
        assert!(collect_host_context(&provider, &[ContextSource::Clipboard], 0, false).is_err());

        let (ctx, warnings) = collect_host_context(
            &provider,
            &[
                ContextSource::Clipboard,
                ContextSource::ActiveWindow,
                ContextSource::Clipboard,
                ContextSource::Ocr,
            ],
            8,
            false,
        )
        .expect("collect all sources");
        assert!(warnings.is_empty());
        assert_eq!(
            ctx.sources,
            vec![
                ContextSource::Clipboard,
                ContextSource::ActiveWindow,
                ContextSource::Ocr
            ]
        );
        assert_eq!(ctx.badge_label().as_deref(), Some("ctx:clip,win,ocr"));
        assert!(ctx.is_truncated());
        assert_eq!(ctx.clipboard.as_deref(), Some("ação r"));
        assert_eq!(ctx.ocr_text.as_deref(), Some("Texto OC"));
        let w = ctx.active_window.expect("active window");
        assert_eq!(w.class, "kitty-te");
        assert_eq!(w.title, "Jarvis-L");
        assert_eq!(w.workspace.as_deref(), Some("workspac"));

        let partial_provider = MockProvider {
            clipboard: Err("clipboard is empty".to_string()),
            window: Ok(ActiveWindowContext {
                class: "Alacritty".to_string(),
                title: "shell".to_string(),
                workspace: None,
            }),
            ocr: Err("OCR unavailable".to_string()),
        };

        assert!(collect_host_context(
            &partial_provider,
            &[ContextSource::Clipboard, ContextSource::ActiveWindow],
            1024,
            false,
        )
        .is_err());

        let (partial_ctx, partial_warns) = collect_host_context(
            &partial_provider,
            &[ContextSource::Clipboard, ContextSource::ActiveWindow],
            1024,
            true,
        )
        .expect("allow_partial succeeds with one source");
        assert_eq!(partial_ctx.sources, vec![ContextSource::ActiveWindow]);
        assert_eq!(partial_ctx.badge_label().as_deref(), Some("ctx:win"));
        assert!(partial_ctx.clipboard.is_none());
        assert!(!partial_ctx.is_truncated());
        assert_eq!(partial_warns.len(), 1);

        let all_fail = MockProvider {
            clipboard: Err("empty".to_string()),
            window: Err("no window".to_string()),
            ocr: Err("no ocr".to_string()),
        };
        assert!(collect_host_context(
            &all_fail,
            &[ContextSource::Clipboard, ContextSource::ActiveWindow],
            1024,
            true,
        )
        .is_err());
    }

    #[test]
    fn sanitize_error_detail_strips_control_chars_and_truncates() {
        let dirty = "line1\n\x1b[31m\u{202e}line2\t".to_string() + &"x".repeat(250);
        let clean = sanitize_error_detail(&dirty);
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\u{202e}'));
        assert!(clean.ends_with("..."));
        assert!(clean.chars().count() <= MAX_ERROR_DETAIL_CHARS + 3);
    }

    #[cfg(unix)]
    #[test]
    fn run_command_with_timeout_covers_bounds_stdin_timeout_and_cancel() {
        // Large stdin round-trip without deadlock.
        let payload = vec![b'A'; 128 * 1024];
        let out = run_command_with_timeout(
            "cat",
            &[],
            Some(&payload),
            Duration::from_secs(5),
            256 * 1024,
            MAX_STDERR_BYTES,
            None,
        )
        .expect("cat large payload");
        assert!(out.success);
        assert_eq!(out.stdout.len(), payload.len());
        assert!(!out.stdout_overflow);

        // Bounded stdout triggers overflow kill cleanly.
        let capped = run_command_with_timeout(
            "cat",
            &[],
            Some(&payload),
            Duration::from_secs(5),
            1024,
            MAX_STDERR_BYTES,
            None,
        )
        .expect("capped cat");
        assert!(capped.stdout_overflow);
        assert_eq!(capped.stdout.len(), 1024);

        // NotFound.
        assert!(matches!(
            run_command_with_timeout(
                "definitely-not-a-jarvis-binary-xyz",
                &[],
                None,
                Duration::from_secs(1),
                1024,
                1024,
                None
            ),
            Err(CmdError::NotFound)
        ));

        // Timeout kill.
        let timed = run_command_with_timeout(
            "sh",
            &["-c", "sleep 5"],
            None,
            Duration::from_millis(80),
            1024,
            1024,
            None,
        );
        assert!(matches!(timed, Err(CmdError::Timeout(_))));

        // Active cancel kills running child immediately.
        let flag = Arc::new(AtomicBool::new(false));
        let flag_c = Arc::clone(&flag);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            flag_c.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let cancelled = run_command_with_timeout(
            "sh",
            &["-c", "sleep 5"],
            None,
            Duration::from_secs(5),
            1024,
            1024,
            Some(&flag),
        );
        assert!(matches!(cancelled, Err(CmdError::Cancelled)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn helpers_cover_clipboard_and_tessdata_classifiers() {
        assert!(is_empty_clipboard_stderr("Selection clipboard is empty"));
        assert!(is_non_text_clipboard_stderr(
            "No suitable type of content copied"
        ));
        assert!(is_wayland_unavailable_stderr(
            "Failed to connect to Wayland display"
        ));
        assert!(is_missing_tessdata_stderr(
            "Error opening data file /usr/share/tessdata/por.traineddata"
        ));
        assert!(!is_missing_tessdata_stderr(
            "Error in pixReadMemPng: corrupt file"
        ));
    }
}
