//! Terminal title → coding-agent status classifier and stall detector.
//!
//! Ported from `syro`'s `crates/core/src/agent/mod.rs` + `builtin.toml` without pulling in a
//! regex dependency.

use std::{path::Path, time::Duration};

/// What a hosted coding agent is doing, inferred from its terminal title.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentStatus {
    Idle,
    Working,
    Permission,
}

/// How long a `Working` agent may remain silent on its terminal before reading as stalled.
pub const STALL_AFTER: Duration = Duration::from_secs(180);

/// Whether the terminal reads as stalled: the agent announced `Working` and then produced no
/// output for at least [`STALL_AFTER`].
pub fn stalled(status: Option<AgentStatus>, silent_for: Duration) -> bool {
    status == Some(AgentStatus::Working) && silent_for >= STALL_AFTER
}

/// Whether a status transition warrants notifying the user (ported from `syro/crates/app/src/state.rs`).
pub fn wants_status_notification(previous: Option<AgentStatus>, status: AgentStatus) -> bool {
    match status {
        AgentStatus::Permission => true,
        AgentStatus::Idle => previous == Some(AgentStatus::Working),
        AgentStatus::Working => false,
    }
}

/// Normalize a shell command string (e.g. `claude --dangerously-skip-permissions`) into one of
/// the known agent ids (`pi`, `claude`, `codex`, `opencode`, `antigravity`).
pub fn agent_id_from_command(command: &str) -> Option<&'static str> {
    let first = command.split_whitespace().next()?;
    let stem = Path::new(first)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(first);
    let stem = stem
        .strip_suffix(".exe")
        .or_else(|| stem.strip_suffix(".cmd"))
        .or_else(|| stem.strip_suffix(".bat"))
        .or_else(|| stem.strip_suffix(".ps1"))
        .unwrap_or(stem);
    match stem.to_ascii_lowercase().as_str() {
        "pi" | "omp" => Some("pi"),
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "opencode" => Some("opencode"),
        "agy" | "antigravity" => Some("antigravity"),
        _ => None,
    }
}

/// Classify a terminal window `title` for the given agent `command`.
pub fn classify(command: &str, title: &str) -> Option<AgentStatus> {
    if title.is_empty() {
        return None;
    }
    let id = agent_id_from_command(command)?;
    match id {
        "pi" => classify_pi(title),
        "claude" => classify_claude(title),
        "codex" => classify_codex(title),
        "opencode" => classify_opencode(title),
        "antigravity" => classify_antigravity(title),
        _ => None,
    }
}

fn has_spinner(title: &str) -> bool {
    title
        .chars()
        .any(|c| matches!(c, '\u{2800}'..='\u{28FF}' | '\u{25D0}'..='\u{25D3}'))
}

fn strip_leading_braille(s: &str) -> &str {
    let s = s.trim_start();
    let mut chars = s.chars();
    if let Some(c) = chars.next()
        && ('\u{2800}'..='\u{28FF}').contains(&c)
    {
        return chars.as_str().trim_start();
    }
    s
}

/// True when `title` contains `token` as a whole word (not glued to word chars, `.`, `/`, `\`, `-`).
fn names_agent(title: &str, token: &str) -> bool {
    let lower_title = title.to_ascii_lowercase();
    let lower_token = token.to_ascii_lowercase();
    let bytes = lower_title.as_bytes();
    let tlen = lower_token.len();
    if tlen == 0 || bytes.len() < tlen {
        return false;
    }
    let mut offset = 0;
    while let Some(pos) = lower_title[offset..].find(&lower_token) {
        let start = offset + pos;
        let before_ok = start == 0 || !is_token_glue(bytes[start - 1]);
        let mut end = start + tlen;
        // Allow optional `.exe` / `.cmd` / `.bat` / `.ps1`.
        for ext in [".exe", ".cmd", ".bat", ".ps1"] {
            if lower_title[end..].starts_with(ext) {
                end += ext.len();
                break;
            }
        }
        let after_ok = end == bytes.len() || !is_token_glue(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn is_token_glue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'\\' | b'-')
}

fn has_permission_keyword(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    lower.contains("action required")
        || lower.contains("permission")
        || lower.contains("waiting")
}

fn has_bounded_keyword(title: &str, words: &[&str]) -> bool {
    let lower = title.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for word in words {
        let wlen = word.len();
        let mut offset = 0;
        while let Some(pos) = lower[offset..].find(word) {
            let start = offset + pos;
            let end = start + wlen;
            let before_ok = start == 0 || !is_token_glue(bytes[start - 1]);
            let after_ok = end == bytes.len()
                || !(bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'));
            if before_ok && after_ok {
                return true;
            }
            offset = start + 1;
        }
    }
    false
}

fn classify_pi(title: &str) -> Option<AgentStatus> {
    // Turn markers: `π !`, `π >`, `π :` (also `Pi` / `OMP`).
    for brand in ["π", "Pi", "OMP"] {
        if let Some(status) = pi_turn_marker(title, brand) {
            return Some(status);
        }
    }
    if has_spinner(title) {
        return Some(AgentStatus::Working);
    }
    let stripped = strip_leading_braille(title).trim();
    let lower = stripped.to_ascii_lowercase();
    if lower == "pi - action required" || lower == "omp - action required" {
        return Some(AgentStatus::Permission);
    }
    if matches!(
        lower.as_str(),
        "pi" | "omp" | "pi ready" | "pi idle" | "pi done" | "omp ready" | "omp idle" | "omp done"
    ) {
        return Some(AgentStatus::Idle);
    }
    if let Some(rest) = stripped.strip_prefix('π')
        && (rest.starts_with(':') || rest.starts_with('-') || rest.starts_with(' '))
        && !rest.trim().is_empty()
    {
        return Some(AgentStatus::Idle);
    }
    if (stripped.starts_with("π:")
        || stripped.starts_with("Pi:")
        || stripped.starts_with("OMP:"))
        && stripped.len() > 2
    {
        return Some(AgentStatus::Idle);
    }
    if names_agent(title, "pi") && has_permission_keyword(title) {
        return Some(AgentStatus::Permission);
    }
    None
}

fn pi_turn_marker(title: &str, brand: &str) -> Option<AgentStatus> {
    let mut offset = 0;
    while let Some(pos) = title[offset..].find(brand) {
        let start = offset + pos;
        let before_ok = start == 0
            || title[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_whitespace() || c == '|');
        if before_ok {
            let rest = &title[start + brand.len()..];
            let trimmed = rest.trim_start_matches([' ', '\t']);
            if trimmed.len() < rest.len() {
                if let Some(after) = trimmed.strip_prefix('!')
                    && (after.is_empty() || after.starts_with(char::is_whitespace))
                {
                    return Some(AgentStatus::Permission);
                }
                if let Some(after) = trimmed.strip_prefix('>')
                    && (after.is_empty() || after.starts_with(char::is_whitespace))
                {
                    return Some(AgentStatus::Idle);
                }
                if let Some(after) = trimmed.strip_prefix(':')
                    && (after.is_empty() || after.starts_with(char::is_whitespace))
                {
                    return Some(AgentStatus::Working);
                }
            }
        }
        offset = start + brand.len();
    }
    None
}

fn classify_claude(title: &str) -> Option<AgentStatus> {
    if title == "✳" || title.starts_with("✳ ") {
        return Some(AgentStatus::Idle);
    }
    if has_spinner(title) {
        return Some(AgentStatus::Working);
    }
    if names_agent(title, "claude") {
        if has_permission_keyword(title) {
            return Some(AgentStatus::Permission);
        }
        if has_bounded_keyword(title, &["ready", "idle", "done"]) {
            return Some(AgentStatus::Idle);
        }
        if has_bounded_keyword(title, &["working", "thinking", "running"]) {
            return Some(AgentStatus::Working);
        }
    }
    if title.starts_with(". ") {
        return Some(AgentStatus::Working);
    }
    if title.starts_with("* ") {
        return Some(AgentStatus::Idle);
    }
    let lower = title.trim().to_ascii_lowercase();
    let lower = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .or_else(|| lower.strip_suffix(".ps1"))
        .unwrap_or(&lower);
    if matches!(lower, "claude" | "claude code") {
        return Some(AgentStatus::Idle);
    }
    None
}

fn classify_codex(title: &str) -> Option<AgentStatus> {
    if has_spinner(title) {
        return Some(AgentStatus::Working);
    }
    if !names_agent(title, "codex") {
        return None;
    }
    if has_permission_keyword(title) {
        return Some(AgentStatus::Permission);
    }
    if has_bounded_keyword(title, &["ready", "idle", "done"]) {
        return Some(AgentStatus::Idle);
    }
    if has_bounded_keyword(title, &["working", "thinking", "running"]) {
        return Some(AgentStatus::Working);
    }
    Some(AgentStatus::Idle)
}

fn classify_opencode(title: &str) -> Option<AgentStatus> {
    if has_spinner(title) {
        return Some(AgentStatus::Working);
    }
    let trimmed = title.trim_start();
    if let Some(rest) = trimmed
        .strip_prefix("OC")
        .or_else(|| trimmed.strip_prefix("oc"))
        .or_else(|| trimmed.strip_prefix("Oc"))
        && let Some(after_bar) = rest.trim_start().strip_prefix('|')
        && !after_bar.trim().is_empty()
    {
        return Some(AgentStatus::Working);
    }
    if !names_agent(title, "opencode") {
        return None;
    }
    if has_permission_keyword(title) {
        return Some(AgentStatus::Permission);
    }
    if has_bounded_keyword(title, &["ready", "idle", "done"]) {
        return Some(AgentStatus::Idle);
    }
    if has_bounded_keyword(title, &["working", "thinking", "running"]) {
        return Some(AgentStatus::Working);
    }
    Some(AgentStatus::Idle)
}

fn classify_antigravity(title: &str) -> Option<AgentStatus> {
    if has_spinner(title) {
        return Some(AgentStatus::Working);
    }
    if !names_agent(title, "antigravity") && !names_agent(title, "agy") {
        return None;
    }
    if has_permission_keyword(title) {
        return Some(AgentStatus::Permission);
    }
    if has_bounded_keyword(title, &["ready", "idle", "done"]) {
        return Some(AgentStatus::Idle);
    }
    if has_bounded_keyword(title, &["working", "thinking", "running"]) {
        return Some(AgentStatus::Working);
    }
    Some(AgentStatus::Idle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corpus_matches_syro_expectations() {
        use AgentStatus::{Idle, Permission, Working};
        let cases: &[(&str, &str, Option<AgentStatus>)] = &[
            ("claude", "✳ Claude Code", Some(Idle)),
            ("claude", "⠂ Claude Code", Some(Working)),
            ("claude", "Claude Code - action required", Some(Permission)),
            ("claude", ". Compare Opencode Vs Zed", Some(Working)),
            ("claude", "* Review Codex behavior", Some(Idle)),
            ("claude", "claude agents", None),
            ("claude", "~/codex/working", None),
            ("codex", "⠋ Codex is thinking", Some(Working)),
            ("codex", "codex - permission needed", Some(Permission)),
            ("codex", "Codex: fix cursor offsets", Some(Idle)),
            ("codex", "~/codex-scratch", None),
            ("pi", "π ! my-project", Some(Permission)),
            ("pi", "π > my-project", Some(Idle)),
            ("pi", "π : my-project", Some(Working)),
            ("pi", "⠋ π - my-project", Some(Working)),
            ("opencode", "OC | Screenshot UI issue", Some(Working)),
            ("opencode", "OpenCode - action required", Some(Permission)),
            ("agy", "Antigravity CLI: thinking", Some(Working)),
            ("agy", "⠋ Antigravity CLI", Some(Working)),
            ("agy", "Antigravity waiting", Some(Permission)),
            ("agy", "agy.exe", Some(Idle)),
            ("$SHELL", "zsh", None),
        ];
        for (cmd, title, expected) in cases {
            assert_eq!(classify(cmd, title), *expected, "{cmd} <- {title:?}");
        }
    }

    #[test]
    fn stall_only_triggers_for_working() {
        assert!(stalled(Some(AgentStatus::Working), STALL_AFTER));
        assert!(!stalled(
            Some(AgentStatus::Working),
            STALL_AFTER - Duration::from_secs(1)
        ));
        assert!(!stalled(Some(AgentStatus::Permission), STALL_AFTER));
        assert!(!stalled(Some(AgentStatus::Idle), STALL_AFTER));
    }

    #[test]
    fn notification_triggers_on_permission_and_working_to_idle() {
        use AgentStatus::{Idle, Permission, Working};
        assert!(wants_status_notification(None, Permission));
        assert!(wants_status_notification(Some(Working), Permission));
        assert!(wants_status_notification(Some(Working), Idle));
        assert!(!wants_status_notification(None, Idle));
        assert!(!wants_status_notification(Some(Permission), Idle));
        assert!(!wants_status_notification(Some(Idle), Working));
    }
}
