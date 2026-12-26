use crate::context::ActiveWindowContext;
use crate::events::{AgentDigestEvent, DigestKind, FocusAction, FocusModeSource, SysFocusPayload};

pub const DEFAULT_FOCUS_AUTO_APPS: &str = "code,zed,nvim,zoom";
pub const MAX_FOCUS_DURATION_MIN: u64 = 10_080;

pub fn parse_focus_duration_min(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("duration must not be empty".to_string());
    }
    let (num_str, mult) = if let Some(stripped) = trimmed.strip_suffix('m') {
        (stripped, 1u64)
    } else if let Some(stripped) = trimmed.strip_suffix('h') {
        (stripped, 60u64)
    } else {
        (trimmed.as_str(), 1u64)
    };
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "invalid focus duration {raw:?} (use e.g. 30m, 45, or 1h)"
        ));
    }
    let val: u64 = num_str
        .parse()
        .map_err(|_| format!("invalid focus duration {raw:?} (use e.g. 30m, 45, or 1h)"))?;
    let mins = val
        .checked_mul(mult)
        .ok_or_else(|| "focus duration overflow".to_string())?;
    if mins == 0 || mins > MAX_FOCUS_DURATION_MIN {
        return Err(format!(
            "focus duration must be between 1m and {}m",
            MAX_FOCUS_DURATION_MIN
        ));
    }
    Ok(mins)
}

/// Parses `/focus`, `/focus on [30m]`, `/focus off`, and `/digest`.
/// Returns `None` when the input is not a focus/digest command.
pub fn parse_focus_command(input: &str) -> Option<Result<SysFocusPayload, String>> {
    let trimmed = input.trim();
    let mut parts = trimmed.split_whitespace();
    let cmd = parts.next()?;

    match cmd {
        "/digest" => {
            if parts.next().is_some() {
                return Some(Err("usage: /digest".to_string()));
            }
            Some(Ok(SysFocusPayload {
                action: FocusAction::Digest,
                enabled: None,
                mode: FocusModeSource::Manual,
                reason: None,
                duration_min: None,
            }))
        }
        "/focus" => {
            let sub = parts.next();
            match sub.map(|s| s.to_ascii_lowercase()).as_deref() {
                None => Some(Ok(SysFocusPayload {
                    action: FocusAction::Toggle,
                    enabled: None,
                    mode: FocusModeSource::Manual,
                    reason: None,
                    duration_min: None,
                })),
                Some("on") => {
                    let dur_arg = parts.next();
                    if parts.next().is_some() {
                        return Some(Err("usage: /focus [on [30m]|off]".to_string()));
                    }
                    let duration_min = match dur_arg {
                        Some(raw) => match parse_focus_duration_min(raw) {
                            Ok(m) => Some(m),
                            Err(err) => return Some(Err(err)),
                        },
                        None => None,
                    };
                    Some(Ok(SysFocusPayload {
                        action: FocusAction::Set,
                        enabled: Some(true),
                        mode: FocusModeSource::Manual,
                        reason: Some("manual".to_string()),
                        duration_min,
                    }))
                }
                Some("off") => {
                    if parts.next().is_some() {
                        return Some(Err("usage: /focus [on [30m]|off]".to_string()));
                    }
                    Some(Ok(SysFocusPayload {
                        action: FocusAction::Set,
                        enabled: Some(false),
                        mode: FocusModeSource::Manual,
                        reason: Some("manual".to_string()),
                        duration_min: None,
                    }))
                }
                Some(_) => Some(Err("usage: /focus [on [30m]|off]".to_string())),
            }
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFocusConfig {
    pub enabled: bool,
    pub apps: Vec<String>,
}

impl AutoFocusConfig {
    pub fn from_env() -> Self {
        let enabled = matches!(
            std::env::var("FOCUS_AUTO_DETECT")
                .ok()
                .map(|v| v.trim().to_ascii_lowercase())
                .as_deref(),
            Some("true") | Some("1")
        );
        let raw_apps = std::env::var("FOCUS_AUTO_APPS")
            .ok()
            .unwrap_or_else(|| DEFAULT_FOCUS_AUTO_APPS.to_string());
        Self::from_parts(enabled, &raw_apps)
    }

    pub fn from_parts(enabled: bool, raw_apps: &str) -> Self {
        let mut apps: Vec<String> = raw_apps
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if apps.is_empty() {
            apps = DEFAULT_FOCUS_AUTO_APPS
                .split(',')
                .map(ToOwned::to_owned)
                .collect();
        }
        Self { enabled, apps }
    }

    pub fn match_window_class(&self, win_class: &str) -> Option<String> {
        let lower = win_class.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        let tokens: Vec<&str> = lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        for app in &self.apps {
            if lower == *app || tokens.contains(&app.as_str()) {
                return Some(app.clone());
            }
            if app == "code" && tokens.contains(&"vscode") {
                return Some(app.clone());
            }
        }
        None
    }
}

#[derive(Debug, Clone)]
pub struct AutoFocusTracker {
    config: AutoFocusConfig,
    last_matched: Option<bool>,
}

impl AutoFocusTracker {
    pub fn new(config: AutoFocusConfig) -> Self {
        Self {
            config,
            last_matched: None,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Plans a transition without committing `last_matched`, so callers only commit after publish succeeds.
    /// Returns `None` if auto-focus is disabled, window class is empty (e.g. X11 without class),
    /// or there is no state transition (suppressing spurious startup `auto:clear`).
    pub fn plan_window(&mut self, win: &ActiveWindowContext) -> Option<(bool, SysFocusPayload)> {
        if !self.config.enabled || win.class.trim().is_empty() {
            return None;
        }
        let matched_app = self.config.match_window_class(&win.class);
        let is_match = matched_app.is_some();
        match self.last_matched {
            None if !is_match => {
                // Record baseline without sending a redundant startup auto:clear.
                self.last_matched = Some(false);
                return None;
            }
            Some(prev) if prev == is_match => return None,
            _ => {}
        }

        let payload = if let Some(app) = matched_app {
            SysFocusPayload {
                action: FocusAction::Set,
                enabled: Some(true),
                mode: FocusModeSource::Auto,
                reason: Some(format!("auto:{app}")),
                duration_min: None,
            }
        } else {
            SysFocusPayload {
                action: FocusAction::Set,
                enabled: Some(false),
                mode: FocusModeSource::Auto,
                reason: Some("auto:clear".to_string()),
                duration_min: None,
            }
        };
        Some((is_match, payload))
    }

    pub fn commit_transition(&mut self, matched: bool) {
        self.last_matched = Some(matched);
    }

    #[cfg(test)]
    pub fn evaluate_window(&mut self, win: &ActiveWindowContext) -> Option<SysFocusPayload> {
        let (matched, payload) = self.plan_window(win)?;
        self.commit_transition(matched);
        Some(payload)
    }
}

fn strip_ansi_sequences(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    // CSI sequence: ESC [ <params> <intermediates> <final 0x40..=0x7e>
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                    continue;
                }
                Some(']') => {
                    // OSC sequence: ESC ] ... (BEL or ESC \)
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                    continue;
                }
                _ => continue,
            }
        }
        out.push(ch);
    }
    out
}

pub fn sanitize_digest_text(raw: &str) -> String {
    let deescaped = strip_ansi_sequences(raw);
    let mut out = String::with_capacity(deescaped.len());
    for ch in deescaped.chars() {
        if matches!(
            ch,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        ) {
            continue;
        }
        if ch == '\t' {
            out.push(' ');
            continue;
        }
        if ch == '\x7f' || (ch.is_control() && ch != '\n') {
            continue;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

pub fn sanitize_model_label(raw: &str) -> String {
    let deescaped = strip_ansi_sequences(raw);
    let mut out = String::with_capacity(deescaped.len().min(64));
    for ch in deescaped.chars() {
        if matches!(
            ch,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        ) {
            continue;
        }
        if matches!(ch, '\r' | '\n' | '\t') {
            out.push(' ');
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if out.chars().count() >= 64 {
            break;
        }
        out.push(ch);
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn format_digest_header(ev: &AgentDigestEvent) -> String {
    match ev.kind {
        DigestKind::UrgentAlert => {
            if ev.count > 1 {
                format!("[URGENT — {} eventos]", ev.count)
            } else {
                "[URGENT]".to_string()
            }
        }
        DigestKind::Digest => {
            if ev.count == 1 {
                "[DIGEST — 1 evento]".to_string()
            } else {
                format!("[DIGEST — {} eventos]", ev.count)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_focus_command_handles_all_variants_and_errors() {
        assert_eq!(
            parse_focus_command("/focus"),
            Some(Ok(SysFocusPayload {
                action: FocusAction::Toggle,
                enabled: None,
                mode: FocusModeSource::Manual,
                reason: None,
                duration_min: None,
            }))
        );
        assert_eq!(
            parse_focus_command("  /focus   on  "),
            Some(Ok(SysFocusPayload {
                action: FocusAction::Set,
                enabled: Some(true),
                mode: FocusModeSource::Manual,
                reason: Some("manual".to_string()),
                duration_min: None,
            }))
        );
        assert_eq!(
            parse_focus_command("/focus on 30m"),
            Some(Ok(SysFocusPayload {
                action: FocusAction::Set,
                enabled: Some(true),
                mode: FocusModeSource::Manual,
                reason: Some("manual".to_string()),
                duration_min: Some(30),
            }))
        );
        assert_eq!(
            parse_focus_command("/focus on 2h")
                .unwrap()
                .unwrap()
                .duration_min,
            Some(120)
        );
        assert_eq!(
            parse_focus_command("/focus on 15")
                .unwrap()
                .unwrap()
                .duration_min,
            Some(15)
        );
        assert_eq!(
            parse_focus_command("/focus off"),
            Some(Ok(SysFocusPayload {
                action: FocusAction::Set,
                enabled: Some(false),
                mode: FocusModeSource::Manual,
                reason: Some("manual".to_string()),
                duration_min: None,
            }))
        );
        assert_eq!(
            parse_focus_command("/digest"),
            Some(Ok(SysFocusPayload {
                action: FocusAction::Digest,
                enabled: None,
                mode: FocusModeSource::Manual,
                reason: None,
                duration_min: None,
            }))
        );

        assert!(parse_focus_command("/focus maybe").unwrap().is_err());
        assert!(parse_focus_command("/focus on 0m").unwrap().is_err());
        assert!(parse_focus_command("/focus on +30m").unwrap().is_err());
        assert!(parse_focus_command("/focus on 200h").unwrap().is_err());
        assert!(parse_focus_command("/focus on abc").unwrap().is_err());
        assert!(parse_focus_command("/focus off extra").unwrap().is_err());
        assert!(parse_focus_command("/digest now").unwrap().is_err());

        assert!(parse_focus_command("/clip oi").is_none());
        assert!(parse_focus_command("hello /focus").is_none());
    }

    #[test]
    fn auto_focus_tracker_is_opt_in_and_edge_triggered() {
        let disabled = AutoFocusConfig::from_parts(false, "code,zed,nvim,zoom");
        let mut tracker_off = AutoFocusTracker::new(disabled);
        let code_win = ActiveWindowContext {
            class: "code-oss".to_string(),
            title: "SECRET_FILE.env".to_string(),
            workspace: Some("1".to_string()),
        };
        assert!(tracker_off.evaluate_window(&code_win).is_none());

        let enabled = AutoFocusConfig::from_parts(true, "code,zed,nvim,zoom");
        let mut tracker = AutoFocusTracker::new(enabled);

        // First match emits auto ON with class-based reason (never window title).
        let on_ev = tracker.evaluate_window(&code_win).expect("emit auto ON");
        assert_eq!(on_ev.action, FocusAction::Set);
        assert_eq!(on_ev.enabled, Some(true));
        assert_eq!(on_ev.mode, FocusModeSource::Auto);
        assert_eq!(on_ev.reason.as_deref(), Some("auto:code"));

        // Staying in matching window emits nothing.
        assert!(tracker.evaluate_window(&code_win).is_none());

        // False positive substring like "unicode" must turn auto focus OFF.
        let non_match = ActiveWindowContext {
            class: "unicode-viewer".to_string(),
            title: "Docs".to_string(),
            workspace: None,
        };
        let off_ev = tracker.evaluate_window(&non_match).expect("emit auto OFF");
        assert_eq!(off_ev.enabled, Some(false));
        assert_eq!(off_ev.mode, FocusModeSource::Auto);
        assert_eq!(off_ev.reason.as_deref(), Some("auto:clear"));

        // Initial non-matching window does NOT emit a spurious auto:clear.
        let mut tracker_nonmatch =
            AutoFocusTracker::new(AutoFocusConfig::from_parts(true, "code,zed"));
        let browser = ActiveWindowContext {
            class: "firefox".to_string(),
            title: "Docs".to_string(),
            workspace: None,
        };
        assert!(tracker_nonmatch.evaluate_window(&browser).is_none());

        // Empty window class (e.g. X11 without WM_CLASS) is skipped safely.
        let mut tracker_empty = AutoFocusTracker::new(AutoFocusConfig::from_parts(true, "code"));
        assert!(tracker_empty
            .evaluate_window(&ActiveWindowContext {
                class: "".to_string(),
                title: "no-class".to_string(),
                workspace: None,
            })
            .is_none());

        // plan_window does not commit until commit_transition is called.
        let (matched, _) = tracker_empty.plan_window(&code_win).expect("plan auto ON");
        assert!(matched);
        assert!(tracker_empty.plan_window(&code_win).is_some());
        tracker_empty.commit_transition(true);
        assert!(tracker_empty.plan_window(&code_win).is_none());

        // Staying outside emits nothing.
        assert!(tracker.evaluate_window(&non_match).is_none());
    }

    #[test]
    fn digest_header_and_sanitization() {
        let urgent = AgentDigestEvent {
            trace_id: "t1".to_string(),
            kind: DigestKind::UrgentAlert,
            count: 1,
            summary: "ok".to_string(),
            items: vec![],
            model: "deterministic-fallback".to_string(),
        };
        assert_eq!(format_digest_header(&urgent), "[URGENT]");

        let batch = AgentDigestEvent {
            count: 3,
            kind: DigestKind::Digest,
            ..urgent.clone()
        };
        assert_eq!(format_digest_header(&batch), "[DIGEST — 3 eventos]");

        let single = AgentDigestEvent {
            count: 1,
            kind: DigestKind::Digest,
            ..urgent
        };
        assert_eq!(format_digest_header(&single), "[DIGEST — 1 evento]");

        let cleaned =
            sanitize_digest_text("line1\x1b[31m\x1b]52;c;abc\x07\u{009b}\u{202e}\nline2\t!");
        assert_eq!(cleaned, "line1\nline2 !");
        assert_eq!(
            sanitize_model_label("jarvis-local\x1b[32m\n\u{202e}"),
            "jarvis-local"
        );
    }
}
