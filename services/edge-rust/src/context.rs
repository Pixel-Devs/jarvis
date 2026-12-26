use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_MAX_CONTEXT_FIELD_BYTES: usize = 8192;
pub const DEFAULT_CONTEXT_PROMPT: &str = "Analise o contexto anexado.";

const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(5);
const ACTIVE_WINDOW_TIMEOUT: Duration = Duration::from_secs(5);
const SLURP_TIMEOUT: Duration = Duration::from_secs(60);
const GRIM_TIMEOUT: Duration = Duration::from_secs(10);
const TESSERACT_TIMEOUT: Duration = Duration::from_secs(30);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

pub fn max_context_field_bytes_from_env() -> usize {
    std::env::var("MAX_CONTEXT_FIELD_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v > 0)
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
    #[allow(dead_code)]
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

pub trait ContextProvider: Send + Sync {
    fn capture_clipboard(&self) -> Result<String, String>;
    fn capture_active_window(&self) -> Result<ActiveWindowContext, String>;
    fn capture_ocr(&self) -> Result<String, String>;
}

#[derive(Debug, Default)]
pub struct HostContextProvider;

struct CmdOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Debug)]
enum CmdError {
    NotFound,
    Timeout(Duration),
    Failed(String),
}

fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<CmdOutput, CmdError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            CmdError::NotFound
        } else {
            CmdError::Failed(format!("failed to spawn {program}: {err}"))
        }
    })?;

    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| CmdError::Failed(format!("{program} stdout pipe unavailable")))?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| CmdError::Failed(format!("{program} stderr pipe unavailable")))?;

    // Drain stdout and stderr concurrently before waiting so large payloads cannot deadlock pipes.
    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let writer_handle = stdin_bytes.map(|bytes| {
        let payload = bytes.to_vec();
        let mut stdin_pipe = child.stdin.take();
        thread::spawn(move || {
            if let Some(mut pipe) = stdin_pipe.take() {
                let _ = pipe.write_all(&payload);
                let _ = pipe.flush();
            }
        })
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    if let Some(wh) = writer_handle {
                        let _ = wh.join();
                    }
                    return Err(CmdError::Timeout(timeout));
                }
                thread::sleep(WAIT_POLL_INTERVAL);
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                if let Some(wh) = writer_handle {
                    let _ = wh.join();
                }
                return Err(CmdError::Failed(format!("failed waiting on {program}: {err}")));
            }
        }
    };

    if let Some(wh) = writer_handle {
        let _ = wh.join();
    }
    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();

    Ok(CmdOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

fn is_empty_clipboard_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("nothing is copied")
        || lower.contains("no selection")
        || lower.contains("target string not available")
        || lower.contains("clipboard is empty")
}

fn trim_single_trailing_newline(mut s: String) -> String {
    if s.ends_with('\n') {
        s.pop();
        if s.ends_with('\r') {
            s.pop();
        }
    }
    s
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

impl ContextProvider for HostContextProvider {
    fn capture_clipboard(&self) -> Result<String, String> {
        let candidates: [(&str, &[&str], bool); 3] = [
            ("wl-paste", &["--no-newline"], false),
            ("xclip", &["-o", "-selection", "clipboard"], true),
            ("xsel", &["-ob"], true),
        ];

        let mut saw_empty = false;
        let mut saw_available = false;
        let mut last_err: Option<String> = None;

        for (bin, args, strip_trailing_nl) in candidates {
            match run_command_with_timeout(bin, args, None, CLIPBOARD_TIMEOUT) {
                Ok(out) if out.success => {
                    saw_available = true;
                    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                    if strip_trailing_nl {
                        text = trim_single_trailing_newline(text);
                    }
                    if text.trim().is_empty() {
                        saw_empty = true;
                        continue;
                    }
                    return Ok(text);
                }
                Ok(out) => {
                    saw_available = true;
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    if is_empty_clipboard_stderr(&stderr) {
                        saw_empty = true;
                    } else if !stderr.is_empty() {
                        last_err = Some(format!("{bin}: {stderr}"));
                    } else {
                        last_err = Some(format!("{bin} exited with non-zero status"));
                    }
                }
                Err(CmdError::NotFound) => continue,
                Err(CmdError::Timeout(dur)) => {
                    saw_available = true;
                    last_err = Some(format!("{bin} timed out after {}s", dur.as_secs()));
                }
                Err(CmdError::Failed(msg)) => {
                    saw_available = true;
                    last_err = Some(msg);
                }
            }
        }

        if saw_empty {
            return Err("clipboard is empty".to_string());
        }
        if !saw_available {
            return Err(
                "clipboard unavailable: install wl-paste (Wayland) or xclip/xsel (X11)".to_string(),
            );
        }
        Err(format!(
            "clipboard capture failed: {}",
            last_err.unwrap_or_else(|| "unknown error".to_string())
        ))
    }

    fn capture_active_window(&self) -> Result<ActiveWindowContext, String> {
        let mut hypr_err: Option<String> = None;

        match run_command_with_timeout("hyprctl", &["activewindow", "-j"], None, ACTIVE_WINDOW_TIMEOUT)
        {
            Ok(out) if out.success => {
                let raw = String::from_utf8_lossy(&out.stdout);
                return parse_hyprctl_active_window(&raw);
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                hypr_err = Some(if !stderr.is_empty() {
                    format!("hyprctl: {stderr}")
                } else if !stdout.is_empty() {
                    format!("hyprctl: {stdout}")
                } else {
                    "hyprctl activewindow failed".to_string()
                });
            }
            Err(CmdError::NotFound) => {}
            Err(CmdError::Timeout(dur)) => {
                hypr_err = Some(format!("hyprctl timed out after {}s", dur.as_secs()));
            }
            Err(CmdError::Failed(msg)) => {
                hypr_err = Some(msg);
            }
        }

        match run_command_with_timeout(
            "xdotool",
            &["getactivewindow", "getwindowname"],
            None,
            ACTIVE_WINDOW_TIMEOUT,
        ) {
            Ok(out) if out.success => {
                let title = trim_single_trailing_newline(
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                );
                let title = title.trim().to_string();
                if title.is_empty() {
                    return Err("no active window is currently focused".to_string());
                }
                Ok(ActiveWindowContext {
                    class: String::new(),
                    title,
                    workspace: None,
                })
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Err(format!(
                    "active window capture failed: {}",
                    if !stderr.is_empty() {
                        format!("xdotool: {stderr}")
                    } else {
                        hypr_err.unwrap_or_else(|| "xdotool exited with non-zero status".to_string())
                    }
                ))
            }
            Err(CmdError::NotFound) => {
                if let Some(err) = hypr_err {
                    Err(format!("active window unavailable ({err}; xdotool not found)"))
                } else {
                    Err("active window unavailable: install hyprctl (Hyprland) or xdotool (X11)".to_string())
                }
            }
            Err(CmdError::Timeout(dur)) => Err(format!(
                "active window capture timed out after {}s",
                dur.as_secs()
            )),
            Err(CmdError::Failed(msg)) => Err(format!("active window capture failed: {msg}")),
        }
    }

    fn capture_ocr(&self) -> Result<String, String> {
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

        let slurp_out = run_command_with_timeout("slurp", &[], None, SLURP_TIMEOUT).map_err(
            |err| match err {
                CmdError::NotFound => "OCR unavailable: slurp not found".to_string(),
                CmdError::Timeout(dur) => {
                    format!("OCR region selection timed out after {}s", dur.as_secs())
                }
                CmdError::Failed(msg) => format!("OCR region selection failed: {msg}"),
            },
        )?;

        if !slurp_out.success {
            return Err("OCR region selection cancelled or failed".to_string());
        }

        let region = String::from_utf8_lossy(&slurp_out.stdout).trim().to_string();
        if region.is_empty() || region.starts_with('-') {
            return Err("OCR region selection cancelled or returned invalid geometry".to_string());
        }

        let grim_out =
            run_command_with_timeout("grim", &["-g", &region, "-"], None, GRIM_TIMEOUT).map_err(
                |err| match err {
                    CmdError::NotFound => "OCR unavailable: grim not found".to_string(),
                    CmdError::Timeout(dur) => {
                        format!("OCR screenshot timed out after {}s", dur.as_secs())
                    }
                    CmdError::Failed(msg) => format!("OCR screenshot failed: {msg}"),
                },
            )?;

        if !grim_out.success || grim_out.stdout.is_empty() {
            let stderr = String::from_utf8_lossy(&grim_out.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                "OCR screenshot failed or returned empty image".to_string()
            } else {
                format!("OCR screenshot failed: {stderr}")
            });
        }

        let png_bytes = grim_out.stdout;
        let ocr_out = match run_command_with_timeout(
            "tesseract",
            &["stdin", "stdout", "-l", "por+eng"],
            Some(&png_bytes),
            TESSERACT_TIMEOUT,
        ) {
            Ok(out) if out.success => out,
            Ok(_) => {
                // Retry with English-only traineddata when `por` is not installed.
                run_command_with_timeout(
                    "tesseract",
                    &["stdin", "stdout", "-l", "eng"],
                    Some(&png_bytes),
                    TESSERACT_TIMEOUT,
                )
                .map_err(|err| match err {
                    CmdError::NotFound => "OCR unavailable: tesseract not found".to_string(),
                    CmdError::Timeout(dur) => {
                        format!("OCR recognition timed out after {}s", dur.as_secs())
                    }
                    CmdError::Failed(msg) => format!("OCR recognition failed: {msg}"),
                })?
            }
            Err(err) => {
                return Err(match err {
                    CmdError::NotFound => "OCR unavailable: tesseract not found".to_string(),
                    CmdError::Timeout(dur) => {
                        format!("OCR recognition timed out after {}s", dur.as_secs())
                    }
                    CmdError::Failed(msg) => format!("OCR recognition failed: {msg}"),
                });
            }
        };

        if !ocr_out.success {
            let stderr = String::from_utf8_lossy(&ocr_out.stderr).trim().to_string();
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

        let no_ws = r#"{"class": "firefox", "title": "Docs"}"#;
        let parsed_no_ws = parse_hyprctl_active_window(no_ws).expect("parse without workspace");
        assert_eq!(parsed_no_ws.class, "firefox");
        assert_eq!(parsed_no_ws.title, "Docs");
        assert_eq!(parsed_no_ws.workspace, None);

        assert!(parse_hyprctl_active_window("{}").is_err());
        assert!(parse_hyprctl_active_window(r#"{"class":"  ","title":""}"#).is_err());
        assert!(parse_hyprctl_active_window("not json").is_err());
    }

    #[test]
    fn truncate_utf8_bytes_respects_multibyte_boundaries() {
        // 'é' is 2 bytes, '🚀' is 4 bytes.
        let sample = "aé🚀z";
        assert_eq!(sample.len(), 8);

        let (full, trunc) = truncate_utf8_bytes(sample, 8);
        assert_eq!(full, sample);
        assert!(!trunc);

        // Cutting at 4 bytes lands inside '🚀' (bytes 3..7), so it must stop at "aé" (3 bytes).
        let (cut_emoji, trunc_emoji) = truncate_utf8_bytes(sample, 4);
        assert_eq!(cut_emoji, "aé");
        assert!(trunc_emoji);

        // Cutting at 2 bytes lands inside 'é' (bytes 1..3), so it must stop at "a" (1 byte).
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

        let win = parse_context_command("/win").expect("parse bare /win");
        assert_eq!(win.sources, vec![ContextSource::ActiveWindow]);
        assert_eq!(win.prompt, DEFAULT_CONTEXT_PROMPT);
        assert!(!win.allow_partial);

        let ocr = parse_context_command("  /ocr   Traduza isto  ").expect("parse /ocr");
        assert_eq!(ocr.sources, vec![ContextSource::Ocr]);
        assert_eq!(ocr.prompt, "Traduza isto");
        assert!(!ocr.allow_partial);

        let ctx = parse_context_command("/ctx").expect("parse bare /ctx");
        assert_eq!(
            ctx.sources,
            vec![ContextSource::Clipboard, ContextSource::ActiveWindow]
        );
        assert_eq!(ctx.prompt, DEFAULT_CONTEXT_PROMPT);
        assert!(ctx.allow_partial);

        assert!(parse_context_command("/clipboard hello").is_none());
        assert!(parse_context_command("/window").is_none());
        assert!(parse_context_command("normal text /clip").is_none());
    }

    #[test]
    fn collect_host_context_with_mock_provider_covers_truncation_and_partial() {
        let provider = MockProvider {
            clipboard: Ok("ação rápida".to_string()),
            window: Ok(ActiveWindowContext {
                class: "kitty".to_string(),
                title: "Jarvis".to_string(),
                workspace: Some("1".to_string()),
            }),
            ocr: Ok("Texto OCR".to_string()),
        };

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

        let partial_provider = MockProvider {
            clipboard: Err("clipboard is empty".to_string()),
            window: Ok(ActiveWindowContext {
                class: "Alacritty".to_string(),
                title: "shell".to_string(),
                workspace: None,
            }),
            ocr: Err("OCR unavailable".to_string()),
        };

        assert!(
            collect_host_context(
                &partial_provider,
                &[ContextSource::Clipboard, ContextSource::ActiveWindow],
                1024,
                false,
            )
            .is_err(),
            "strict mode must fail on first missing source"
        );

        let (partial_ctx, partial_warns) = collect_host_context(
            &partial_provider,
            &[ContextSource::Clipboard, ContextSource::ActiveWindow],
            1024,
            true,
        )
        .expect("allow_partial must succeed when at least one source succeeds");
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
}
