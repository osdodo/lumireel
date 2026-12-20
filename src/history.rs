//! Past agent sessions: discovery of the transcripts the agents write.
//!
//! Ported from syro's `session.rs`, trimmed to what the agent panel's history menu needs: the
//! sessions of one project, newest first, with a title and the command that re-enters them.
//!
//! The file layouts are Claude Code (`~/.claude/projects/<encoded-cwd>/<id>.jsonl`), Pi
//! (`~/.pi/agent/sessions/--<encoded-cwd>--/*.jsonl`) and Codex's dated rollouts. OpenCode and
//! Antigravity (`agy`) keep their history in SQLite, so they are read through the same databases
//! their sessions live in.

use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use rust_i18n::t;
use serde_json::Value;

/// The head zone: large enough to get past Codex's ~110 KB session preamble (tool schemas,
/// developer instructions, world state, and injected AGENTS.md) to the first real user turn.
const HEAD_BYTES: u64 = 256 * 1024;
/// The tail zone: the newest turns, which is where the preview comes from.
const TAIL_BYTES: u64 = 128 * 1024;
/// How many characters a title keeps.
const TITLE_CHARS: usize = 80;
/// How many characters a preview keeps.
const PREVIEW_CHARS: usize = 80;
/// How many sessions the history panel keeps per project.
const LIMIT: usize = 100;
/// Tail window read when constructing a fresh-session handoff summary.
const HANDOFF_TAIL_BYTES: u64 = 128 * 1024;
/// Character budget for recent turns included in a handoff prompt.
const HANDOFF_CHARS: usize = 2_400;
/// Max characters kept for a single turn inside a handoff prompt.
const HANDOFF_TURN_CHARS: usize = 240;

/// The agent a transcript belongs to; its spelling is the preset's command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionAgent {
    Claude,
    Pi,
    Codex,
    OpenCode,
    Agy,
}

impl SessionAgent {
    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Pi => "pi",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Agy => "agy",
        }
    }

    pub fn display(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Pi => "Pi",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
            Self::Agy => "Antigravity",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "claude" => Some(Self::Claude),
            "pi" => Some(Self::Pi),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::OpenCode),
            "agy" => Some(Self::Agy),
            _ => None,
        }
    }
}

/// One past session, as the history panel lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub agent: SessionAgent,
    /// The agent's own session id (the file stem for Pi, the `sessionId` record for Claude).
    pub id: String,
    /// The transcript itself; for OpenCode and Antigravity, their database.
    pub path: PathBuf,
    /// The directory the agent worked in.
    pub cwd: PathBuf,
    pub title: String,
    pub preview: String,
    /// Number of readable turns/messages observed in the transcript.
    pub messages: u64,
    /// Model name when present in the transcript metadata.
    pub model: Option<String>,
    /// Last write: what the rows sort by.
    pub updated: SystemTime,
}

/// Where the agents keep their transcripts under a home directory.
#[derive(Clone, Debug)]
pub struct Roots {
    pub claude: PathBuf,
    pub pi: PathBuf,
    pub codex: PathBuf,
    /// OpenCode's SQLite database.
    pub opencode: PathBuf,
    /// Antigravity CLI's SQLite database.
    pub agy: PathBuf,
}

impl Roots {
    pub fn from_home(home: &Path) -> Self {
        Self {
            claude: home.join(".claude").join("projects"),
            pi: home.join(".pi").join("agent").join("sessions"),
            codex: home.join(".codex").join("sessions"),
            opencode: home
                .join(".local")
                .join("share")
                .join("opencode")
                .join("opencode.db"),
            agy: home
                .join(".gemini")
                .join("antigravity-cli")
                .join("conversation_summaries.db"),
        }
    }

    /// This user's roots, from the home directory.
    pub fn default_roots() -> Self {
        Self::from_home(&dirs::home_dir().unwrap_or_default())
    }
}

/// The sessions of `project`, newest first.
pub fn list(project: &Path) -> Vec<Session> {
    list_in(&Roots::default_roots(), project)
}

/// The same scan, with the roots handed in: a test points them at a fixture home.
pub fn list_in(roots: &Roots, project: &Path) -> Vec<Session> {
    let mut sessions = Vec::new();
    sessions.extend(claude(roots, project));
    sessions.extend(pi(roots, project));
    sessions.extend(codex(roots, project));
    sessions.extend(opencode(roots, project));
    sessions.extend(agy(roots, project));
    sessions.sort_by(|left, right| {
        right
            .updated
            .cmp(&left.updated)
            .then_with(|| left.id.cmp(&right.id))
    });
    sessions.truncate(LIMIT);
    sessions
}

/// The agent's command without another agent's resume flags: `claude` stays
/// `claude --dangerously-skip-permissions`, while `$SHELL` becomes the session's own agent.
pub fn agent_base(current: &str, agent: SessionAgent) -> String {
    let program = current.split_whitespace().next().unwrap_or_default();
    let program = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    if SessionAgent::from_id(program) == Some(agent) {
        current.trim().to_string()
    } else {
        agent.id().to_string()
    }
}

/// The shell command that re-enters `session` with `base`'s agent.
pub fn resume_command(base: &str, session: &Session) -> String {
    match session.agent {
        SessionAgent::Claude => format!("{base} --resume {}", quote(&session.id)),
        SessionAgent::Codex => format!("{base} resume {}", quote(&session.id)),
        SessionAgent::Pi => format!(
            "{base} --session {}",
            quote(&session.path.to_string_lossy())
        ),
        SessionAgent::OpenCode => format!("{base} --session {}", quote(&session.id)),
        SessionAgent::Agy => format!("{base} --resume {}", quote(&session.id)),
    }
}

/// Whether `session` matches a user search query (title, preview, agent, model, or id).
pub fn matches_query(session: &Session, query: &str) -> bool {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return true;
    }
    session.title.to_lowercase().contains(&needle)
        || session.preview.to_lowercase().contains(&needle)
        || session.agent.display().to_ascii_lowercase().contains(&needle)
        || session.agent.id().contains(&needle)
        || session
            .model
            .as_deref()
            .is_some_and(|m| m.to_ascii_lowercase().contains(&needle))
        || session.id.to_ascii_lowercase().contains(&needle)
}

/// Remove one session's stored history (ported from `syro`, plus Antigravity SQLite support).
///
/// For JSONL-backed agents (Claude, Pi, Codex), removes the transcript file.
/// For OpenCode, deletes the session row with foreign keys enabled so messages cascade.
/// For Antigravity (`agy`), marks `killed = 1` in `conversation_summaries`.
pub fn delete(session: &Session) -> bool {
    match session.agent {
        SessionAgent::Claude | SessionAgent::Pi | SessionAgent::Codex => {
            fs::remove_file(&session.path).is_ok()
        }
        SessionAgent::OpenCode => {
            let Ok(connection) = rusqlite::Connection::open(&session.path) else {
                return false;
            };
            let _ = connection.busy_timeout(std::time::Duration::from_secs(2));
            let _ = connection.execute_batch("PRAGMA foreign_keys = ON;");
            connection
                .execute(
                    "delete from session_v2 where id = ?1",
                    [session.id.as_str()],
                )
                .map(|removed| removed > 0)
                .unwrap_or(false)
        }
        SessionAgent::Agy => {
            let Ok(connection) = rusqlite::Connection::open(&session.path) else {
                return false;
            };
            let _ = connection.busy_timeout(std::time::Duration::from_secs(2));
            connection
                .execute(
                    "update conversation_summaries set killed = 1 where conversation_id = ?1",
                    [session.id.as_str()],
                )
                .map(|updated| updated > 0)
                .unwrap_or(false)
        }
    }
}

/// Build a compact handoff prompt from a past session so a fresh context window can pick up
/// where the previous conversation left off without making an extra LLM call (ported from `syro`).
pub fn handoff(session: &Session) -> Option<String> {
    let turns = recent_turns(session, HANDOFF_CHARS);
    let has_title = !session.title.trim().is_empty()
        && session.title != t!("history.untitled").to_string();
    if !has_title && turns.is_empty() {
        return None;
    }
    let mut out = String::from(
        "Continuing a previous session in a fresh context window. Below is what carried over.\n\n",
    );
    if has_title {
        out.push_str("Original request: ");
        out.push_str(&session.title);
        out.push_str("\n\n");
    }
    if !turns.is_empty() {
        out.push_str("Recent turns (oldest first):\n");
        for (role, text) in turns {
            out.push_str(&role);
            out.push_str(": ");
            out.push_str(&text);
            out.push('\n');
        }
    } else if !session.preview.trim().is_empty() {
        out.push_str("Last reply: ");
        out.push_str(&session.preview);
        out.push('\n');
    }
    out.push_str("\nPick up where this left off.");
    Some(out)
}

fn recent_turns(session: &Session, budget: usize) -> Vec<(String, String)> {
    match session.agent {
        SessionAgent::OpenCode => opencode_recent_turns(&session.path, &session.id, budget),
        SessionAgent::Agy => Vec::new(),
        SessionAgent::Claude | SessionAgent::Pi | SessionAgent::Codex => {
            let Ok(mut file) = File::open(&session.path) else {
                return Vec::new();
            };
            let Ok(len) = file.metadata().map(|m| m.len()) else {
                return Vec::new();
            };
            let start = len.saturating_sub(HANDOFF_TAIL_BYTES);
            if file.seek(SeekFrom::Start(start)).is_err() {
                return Vec::new();
            }
            let mut reader = BufReader::new(file);
            let mut line = String::new();
            if start > 0 {
                let _ = reader.read_line(&mut line);
            }
            let mut turns: VecDeque<(String, String)> = VecDeque::new();
            let mut total = 0usize;
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let Some((role, text)) = turn_of(session.agent, &line) else {
                    continue;
                };
                let cut = one_line(&text, HANDOFF_TURN_CHARS);
                total += cut.chars().count() + role.chars().count() + 2;
                turns.push_back((role, cut));
                while total > budget && turns.len() > 1 {
                    let (r, t) = turns.pop_front().unwrap();
                    total = total.saturating_sub(t.chars().count() + r.chars().count() + 2);
                }
            }
            turns.into_iter().collect()
        }
    }
}

fn opencode_recent_turns(db: &Path, id: &str, budget: usize) -> Vec<(String, String)> {
    let Some(connection) = open_sqlite(db) else {
        return Vec::new();
    };
    let Ok(mut stmt) = connection.prepare(
        "select type, data from session_message \
         where session_id = ?1 and type in ('user', 'assistant') \
         order by time_created desc limit 16",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return Vec::new();
    };
    let mut collected = Vec::new();
    let mut total = 0usize;
    for (role, data) in rows.flatten() {
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let text = if role == "user" {
            value
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| value.get("content").and_then(texts))
        } else {
            value.get("content").and_then(texts)
        };
        let Some(text) = text else { continue };
        let cut = one_line(&text, HANDOFF_TURN_CHARS);
        let cost = cut.chars().count() + role.chars().count() + 2;
        if total + cost > budget && !collected.is_empty() {
            break;
        }
        total += cost;
        collected.push((role, cut));
    }
    collected.reverse();
    collected
}

fn turn_of(agent: SessionAgent, line: &str) -> Option<(String, String)> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    match agent {
        SessionAgent::Claude => {
            let kind = value.get("type")?.as_str()?;
            if !matches!(kind, "user" | "assistant") {
                return None;
            }
            let text = value.get("message")?.get("content").and_then(texts)?;
            Some((kind.to_string(), text))
        }
        SessionAgent::Pi => {
            if value.get("type")?.as_str()? != "message" {
                return None;
            }
            let message = value.get("message")?;
            let role = message.get("role")?.as_str()?;
            if !matches!(role, "user" | "assistant") {
                return None;
            }
            let text = message.get("content").and_then(texts)?;
            Some((role.to_string(), text))
        }
        SessionAgent::Codex => {
            if value.get("type")?.as_str()? != "response_item" {
                return None;
            }
            let payload = value.get("payload")?;
            if payload.get("type")?.as_str()? != "message" {
                return None;
            }
            let role = payload.get("role")?.as_str()?;
            if !matches!(role, "user" | "assistant") {
                return None;
            }
            let text = payload.get("content").and_then(texts)?;
            if role == "user" && is_codex_injected_user_message(&text) {
                return None;
            }
            Some((role.to_string(), text))
        }
        SessionAgent::OpenCode | SessionAgent::Agy => None,
    }
}

/// One shell word, quoted only when it needs to be.
fn quote(text: &str) -> String {
    crate::platform::quote_shell_word(text)
}

fn claude(roots: &Roots, project: &Path) -> Vec<Session> {
    let Ok(buckets) = fs::read_dir(&roots.claude) else {
        return Vec::new();
    };
    let mut sessions = Vec::new();
    for bucket in buckets.flatten() {
        let Ok(files) = fs::read_dir(bucket.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(metadata) = file.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Some(fold) = fold(&path, SessionAgent::Claude) else {
                continue;
            };
            let Some(cwd) = fold.cwd.clone() else {
                continue;
            };
            if !under(&cwd, project) {
                continue;
            }
            sessions.push(session(
                SessionAgent::Claude,
                fold.id.clone().unwrap_or_else(|| file_stem(&path)),
                path,
                cwd,
                fold,
                metadata,
            ));
        }
    }
    sessions
}

fn pi(roots: &Roots, project: &Path) -> Vec<Session> {
    let Ok(buckets) = fs::read_dir(&roots.pi) else {
        return Vec::new();
    };
    let mut sessions = Vec::new();
    for bucket in buckets.flatten() {
        let Ok(files) = fs::read_dir(bucket.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(metadata) = file.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Some(fold) = fold(&path, SessionAgent::Pi) else {
                continue;
            };
            let Some(cwd) = fold.cwd.clone() else {
                continue;
            };
            if !under(&cwd, project) {
                continue;
            }
            sessions.push(session(
                SessionAgent::Pi,
                fold.id.clone().unwrap_or_else(|| file_stem(&path)),
                path,
                cwd,
                fold,
                metadata,
            ));
        }
    }
    sessions
}

/// Codex sorts its rollouts into year/month/day directories under its root rather than one
/// bucket per project, so the walk goes by depth rather than by shape.
fn codex(roots: &Roots, project: &Path) -> Vec<Session> {
    /// Enough for the dated tree with room to spare.
    const DEPTH: usize = 4;

    let titles = codex_titles(roots);
    let mut sessions = Vec::new();
    let mut dirs = vec![(roots.codex.clone(), 0_usize)];
    while let Some((dir, depth)) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if depth < DEPTH {
                    dirs.push((path, depth + 1));
                }
                continue;
            }
            if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Some((id, cwd)) = codex_header(&path) else {
                continue;
            };
            if !under(&cwd, project) {
                continue;
            }
            let Some(mut fold) = fold(&path, SessionAgent::Codex) else {
                continue;
            };
            let session_id = fold.id.clone().unwrap_or(id);
            if let Some(indexed_title) = titles.get(&session_id) {
                fold.title = Some(indexed_title.clone());
            }
            sessions.push(session(
                SessionAgent::Codex,
                session_id,
                path,
                cwd,
                fold,
                metadata,
            ));
        }
    }
    sessions
}

/// Session titles recorded by Codex in `~/.codex/session_index.jsonl` (`id` -> `thread_name`).
/// Later lines override earlier ones when a thread is renamed.
fn codex_titles(roots: &Roots) -> HashMap<String, String> {
    let mut titles = HashMap::new();
    let Some(path) = roots
        .codex
        .parent()
        .map(|dir| dir.join("session_index.jsonl"))
    else {
        return titles;
    };
    let Ok(file) = File::open(path) else {
        return titles;
    };
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(id) = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(name) = value
            .get("thread_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        titles.insert(id.to_string(), one_line(name, TITLE_CHARS));
    }
    titles
}

/// Boilerplate context blocks Codex injects as `role: "user"` ahead of the human's actual prompt.
fn is_codex_injected_user_message(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("# AGENTS.md instructions for ")
        || trimmed.starts_with("<environment_context>")
        || trimmed.starts_with("<INSTRUCTIONS>")
        || trimmed.starts_with("<user_instructions>")
        || trimmed.starts_with("<permissions instructions>")
        || trimmed.starts_with("<collaboration_mode>")
        || trimmed.starts_with("<turn_aborted>")
}

/// A Codex rollout's first line: the session's own id and the directory it ran in.
fn codex_header(path: &Path) -> Option<(String, PathBuf)> {
    let file = File::open(path).ok()?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line).ok()?;
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    if value.get("type")?.as_str()? != "session_meta" {
        return None;
    }
    let payload = value.get("payload")?;
    let cwd = PathBuf::from(payload.get("cwd")?.as_str()?);
    let id = payload
        .get("session_id")
        .and_then(Value::as_str)
        .or_else(|| payload.get("id").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string();
    Some((id, cwd))
}

fn session(
    agent: SessionAgent,
    id: String,
    path: PathBuf,
    cwd: PathBuf,
    fold: Fold,
    metadata: fs::Metadata,
) -> Session {
    let id = if id.is_empty() { file_stem(&path) } else { id };
    Session {
        agent,
        id,
        path,
        cwd,
        title: fold
            .title
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| t!("history.untitled").to_string()),
        preview: fold.preview.unwrap_or_default(),
        messages: fold.messages,
        model: fold.model,
        updated: metadata.modified().unwrap_or(UNIX_EPOCH),
    }
}

/// OpenCode's newest sessions for `project`, from its SQLite database.
fn opencode(roots: &Roots, project: &Path) -> Vec<Session> {
    let Some(connection) = open_sqlite(&roots.opencode) else {
        return Vec::new();
    };
    let directory = project.to_string_lossy();
    let directory = directory.trim_end_matches('/');
    let Ok(mut statement) = connection.prepare(
        "select id, directory, title, time_updated from session_v2 \
         where directory = ?1 or substr(directory, 1, length(?1) + 1) = ?1 || '/' \
         order by time_updated desc limit ?2",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map(rusqlite::params![directory, LIMIT as i64], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
        ))
    }) else {
        return Vec::new();
    };
    rows.flatten()
        .map(|(id, directory, title, updated)| {
            let cwd = PathBuf::from(directory);
            let title = title
                .filter(|title| !title.trim().is_empty())
                .map(|title| one_line(&title, TITLE_CHARS))
                .or_else(|| first_user_text(&connection, &id))
                .unwrap_or_else(|| t!("history.untitled").to_string());
            Session {
                agent: SessionAgent::OpenCode,
                id: id.clone(),
                path: roots.opencode.clone(),
                cwd,
                title,
                preview: last_assistant_text(&connection, &id).unwrap_or_default(),
                messages: opencode_message_count(&connection, &id),
                model: None,
                updated: from_millis(updated),
            }
        })
        .collect()
}

/// Antigravity CLI's newest sessions for `project`, from its SQLite database.
fn agy(roots: &Roots, project: &Path) -> Vec<Session> {
    let Some(connection) = open_sqlite(&roots.agy) else {
        return Vec::new();
    };
    let Ok(mut statement) = connection.prepare(
        "select conversation_id, title, preview, workspace_uris, \
                cast(unixepoch(last_modified_time, 'subsec') * 1000 as integer), \
                step_count \
         from conversation_summaries \
         where parent_conversation_id = '' \
           and nesting_depth = 0 \
           and killed = 0 \
           and step_count > 0 \
         order by last_modified_time desc",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, Option<i64>>(5)?,
        ))
    }) else {
        return Vec::new();
    };

    let mut sessions = Vec::new();
    for (id, title, preview, workspace_uris, updated, steps) in rows.flatten() {
        let Ok(uris) = serde_json::from_str::<Vec<String>>(&workspace_uris) else {
            continue;
        };
        let Some(cwd) = uris
            .iter()
            .filter_map(|uri| file_uri_to_path(uri))
            .find(|cwd| under(cwd, project))
        else {
            continue;
        };
        let (title, preview) = if !title.trim().is_empty() {
            let title = one_line(&title, TITLE_CHARS);
            let preview = (!preview.trim().is_empty())
                .then(|| one_line(&preview, PREVIEW_CHARS))
                .filter(|preview| preview != &title)
                .unwrap_or_default();
            (title, preview)
        } else if !preview.trim().is_empty() {
            (one_line(&preview, TITLE_CHARS), String::new())
        } else {
            (t!("history.untitled").to_string(), String::new())
        };
        sessions.push(Session {
            agent: SessionAgent::Agy,
            id,
            path: roots.agy.clone(),
            cwd,
            title,
            preview,
            messages: steps.unwrap_or(0).max(0) as u64,
            model: None,
            updated: from_millis(updated.unwrap_or(0)),
        });
        if sessions.len() >= LIMIT {
            break;
        }
    }
    sessions
}

/// Convert a `file://` workspace URI (possibly percent-encoded) to a local path.
fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .strip_prefix("file://localhost")
        .or_else(|| uri.strip_prefix("file://"))?;
    if !rest.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(rest);
    let bytes = decoded.as_bytes();
    let path = if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/')
    {
        &decoded[1..]
    } else {
        &decoded
    };
    Some(PathBuf::from(path))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// A read-only connection to an agent's SQLite database. `None` when the agent has never run here,
/// or when the database is locked in a way SQLite's read-only mode cannot recover from; both mean
/// the same thing to a scan: nothing to read.
fn open_sqlite(db: &Path) -> Option<rusqlite::Connection> {
    if !db.is_file() {
        return None;
    }
    let connection = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    // The agent writes while it runs; a short wait reads the committed rows.
    let _ = connection.busy_timeout(std::time::Duration::from_secs(2));
    Some(connection)
}

/// The first thing the user asked in an OpenCode session.
fn first_user_text(connection: &rusqlite::Connection, id: &str) -> Option<String> {
    let data: String = connection
        .query_row(
            "select data from session_message \
             where session_id = ?1 and type = 'user' \
             order by time_created limit 1",
            [id],
            |row| row.get(0),
        )
        .ok()?;
    let value: Value = serde_json::from_str(&data).ok()?;
    let text = value.get("text")?.as_str()?.trim();
    (!text.is_empty()).then(|| one_line(text, TITLE_CHARS))
}

/// The newest assistant answer in an OpenCode session.
fn last_assistant_text(connection: &rusqlite::Connection, id: &str) -> Option<String> {
    let data: String = connection
        .query_row(
            "select data from session_message \
             where session_id = ?1 and type = 'assistant' \
             order by time_created desc limit 1",
            [id],
            |row| row.get(0),
        )
        .ok()?;
    let value: Value = serde_json::from_str(&data).ok()?;
    texts(value.get("content")?).map(|text| one_line(&text, PREVIEW_CHARS))
}

/// Count user + assistant messages in an OpenCode session.
fn opencode_message_count(connection: &rusqlite::Connection, id: &str) -> u64 {
    connection
        .query_row(
            "select count(*) from session_message \
             where session_id = ?1 and type in ('user', 'assistant')",
            [id],
            |row| row.get::<_, i64>(0),
        )
        .ok()
        .unwrap_or(0)
        .max(0) as u64
}

/// Everything one transcript's pass accumulates.
#[derive(Default)]
struct Fold {
    id: Option<String>,
    cwd: Option<PathBuf>,
    title: Option<String>,
    preview: Option<String>,
    messages: u64,
    model: Option<String>,
}

/// Fold one transcript: the head names it and holds the first user turn; the tail holds the
/// newest answer. A file small enough to be both is read once.
fn fold(path: &Path, agent: SessionAgent) -> Option<Fold> {
    let len = fs::metadata(path).ok()?.len();
    let mut fold = Fold::default();
    let mut first_user = String::new();
    let mut last_assistant = String::new();

    if len <= HEAD_BYTES + TAIL_BYTES {
        let file = File::open(path).ok()?;
        read_lines(
            BufReader::new(file),
            agent,
            &mut fold,
            &mut first_user,
            &mut last_assistant,
            true,
        )
        .ok()?;
    } else {
        let file = File::open(path).ok()?;
        read_lines(
            BufReader::new(file.take(HEAD_BYTES)),
            agent,
            &mut fold,
            &mut first_user,
            &mut last_assistant,
            true,
        )
        .ok()?;

        let mut file = File::open(path).ok()?;
        file.seek(SeekFrom::Start(len - TAIL_BYTES)).ok()?;
        let mut reader = BufReader::new(file);
        // The tail may begin mid-record; that partial line is not one to read.
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        read_lines(
            reader,
            agent,
            &mut fold,
            &mut first_user,
            &mut last_assistant,
            false,
        )
        .ok()?;
    }

    fold.title = (!first_user.is_empty()).then(|| one_line(&first_user, TITLE_CHARS));
    fold.preview = (!last_assistant.is_empty()).then(|| one_line(&last_assistant, PREVIEW_CHARS));
    Some(fold)
}

/// Fold every line a reader yields in.
fn read_lines(
    mut reader: impl BufRead,
    agent: SessionAgent,
    fold: &mut Fold,
    first_user: &mut String,
    last_assistant: &mut String,
    head: bool,
) -> std::io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        consume(agent, &line, fold, first_user, last_assistant, head);
    }
    Ok(())
}

/// Fold one record in. Only the records that name the session or carry a turn are read.
fn consume(
    agent: SessionAgent,
    line: &str,
    fold: &mut Fold,
    first_user: &mut String,
    last_assistant: &mut String,
    head: bool,
) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    let value: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => return,
    };
    let (kind, text) = match agent {
        SessionAgent::Claude => {
            if head {
                if fold.id.is_none() {
                    fold.id = value
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                if fold.cwd.is_none() {
                    fold.cwd = value.get("cwd").and_then(Value::as_str).map(PathBuf::from);
                }
            }
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(m) = value
                .get("message")
                .and_then(|msg| msg.get("model"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                fold.model = Some(m.to_string());
            }
            let text = value
                .get("message")
                .and_then(|message| message.get("content"))
                .and_then(texts);
            (kind, text)
        }
        SessionAgent::Pi => {
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if head && kind == "session" {
                if fold.id.is_none() {
                    fold.id = value.get("id").and_then(Value::as_str).map(str::to_string);
                }
                if fold.cwd.is_none() {
                    fold.cwd = value.get("cwd").and_then(Value::as_str).map(PathBuf::from);
                }
            }
            if kind == "model_change"
                && let Some(m) = value.get("modelId").and_then(Value::as_str)
                && !m.is_empty()
            {
                fold.model = Some(m.to_string());
            }
            if kind != "message" {
                return;
            }
            if let Some(m) = value
                .get("message")
                .and_then(|msg| msg.get("model"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                fold.model = Some(m.to_string());
            }
            let role = value
                .get("message")
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let text = value
                .get("message")
                .and_then(|message| message.get("content"))
                .and_then(texts);
            (role, text)
        }
        SessionAgent::Codex => {
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if kind == "turn_context"
                && let Some(m) = value
                    .get("payload")
                    .and_then(|p| p.get("model"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                fold.model = Some(m.to_string());
            }
            if kind != "response_item" {
                return;
            }
            let payload = match value.get("payload") {
                Some(payload) => payload,
                None => return,
            };
            if payload.get("type").and_then(Value::as_str) != Some("message") {
                return;
            }
            let role = payload
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let text = payload
                .get("content")
                .and_then(texts)
                .filter(|t| role != "user" || !is_codex_injected_user_message(t));
            (role, text)
        }
        SessionAgent::OpenCode | SessionAgent::Agy => return,
    };

    let Some(text) = text else {
        return;
    };
    match kind {
        "user" => {
            fold.messages += 1;
            if head && first_user.is_empty() {
                *first_user = text;
            }
        }
        "assistant" => {
            fold.messages += 1;
            *last_assistant = text;
        }
        _ => {}
    }
}

/// The text of a message's content: a bare string, or the array's text blocks.
fn texts(content: &Value) -> Option<String> {
    let joined = match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Whitespace collapsed to single spaces, cut to `limit` characters.
fn one_line(text: &str, limit: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= limit {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(limit.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Whether `path` is `root` or inside it, by path components — `…/app` must not claim
/// `…/app-secret`.
fn under(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

fn from_millis(millis: i64) -> SystemTime {
    let millis = millis.max(0) as u64;
    UNIX_EPOCH + std::time::Duration::from_millis(millis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lumireel-history-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_millis())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, lines: &[String]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = String::new();
        for line in lines {
            body.push_str(line);
            body.push('\n');
        }
        fs::write(path, body).unwrap();
    }

    fn claude_line(kind: &str, cwd: &str, text: &str) -> String {
        serde_json::json!({
            "type": kind,
            "sessionId": "8f2c1d4e",
            "cwd": cwd,
            "message": {
                "role": kind,
                "content": [{"type": "text", "text": text}],
            },
        })
        .to_string()
    }

    #[test]
    fn claude_sessions_are_listed_with_their_first_and_last_turns() {
        let home = home("claude");
        let project = Path::new("/Users/ada/code/reel");
        let path = home
            .join(".claude/projects/-Users-ada-code-reel")
            .join("8f2c1d4e.jsonl");
        write(
            &path,
            &[
                claude_line("user", "/Users/ada/code/reel", "Make a rap video"),
                claude_line("assistant", "/Users/ada/code/reel", "On it."),
            ],
        );

        let sessions = list_in(&Roots::from_home(&home), project);
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.agent, SessionAgent::Claude);
        assert_eq!(session.id, "8f2c1d4e");
        assert_eq!(session.cwd.as_path(), project);
        assert_eq!(session.title, "Make a rap video");
        assert_eq!(session.preview, "On it.");
        assert_eq!(
            resume_command("claude", session),
            "claude --resume 8f2c1d4e"
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn pi_sessions_are_listed_by_their_bucket() {
        let home = home("pi");
        let project = Path::new("/Users/ada/code/reel");
        let path = home
            .join(".pi/agent/sessions/--Users-ada-code-reel--")
            .join("2026-10-12T01-00-01-191Z_pi-one.jsonl");
        write(
            &path,
            &[
                serde_json::json!({
                    "type": "session",
                    "id": "pi-one",
                    "cwd": "/Users/ada/code/reel",
                })
                .to_string(),
                serde_json::json!({
                    "type": "message",
                    "message": {
                        "role": "user",
                        "content": [{"type": "text", "text": "Fix the flaky test"}],
                    },
                })
                .to_string(),
                serde_json::json!({
                    "type": "message",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Done."}],
                    },
                })
                .to_string(),
            ],
        );

        let sessions = list_in(&Roots::from_home(&home), project);
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.agent, SessionAgent::Pi);
        assert_eq!(session.id, "pi-one");
        assert_eq!(session.title, "Fix the flaky test");
        assert_eq!(session.preview, "Done.");
        assert_eq!(
            resume_command("pi", session),
            format!("pi --session {}", quote(&session.path.to_string_lossy()))
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn codex_sessions_are_listed_by_their_rollout() {
        let home = home("codex");
        let project = Path::new("/Users/ada/code/reel");
        let path = home
            .join(".codex/sessions/2026/11/11")
            .join("rollout-2026-11-11T01-00-00-01a1.jsonl");
        write(
            &path,
            &[
                serde_json::json!({
                    "type": "session_meta",
                    "payload": {
                        "session_id": "01a1",
                        "id": "01a1",
                        "cwd": "/Users/ada/code/reel",
                    },
                })
                .to_string(),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "text", "text": "Ship it"}],
                    },
                })
                .to_string(),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Shipped."}],
                    },
                })
                .to_string(),
            ],
        );

        let sessions = list_in(&Roots::from_home(&home), project);
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.agent, SessionAgent::Codex);
        assert_eq!(session.id, "01a1");
        assert_eq!(session.title, "Ship it");
        assert_eq!(session.preview, "Shipped.");
        assert_eq!(resume_command("codex", session), "codex resume 01a1");

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn codex_skips_injected_preamble_and_prefers_session_index_title() {
        let home = home("codex-preamble");
        let project = Path::new("/Users/ada/code/reel");

        // 1) Large preamble (> 64 KB) + injected AGENTS.md / environment_context user records
        //    without a session_index entry falls back to the first real user prompt.
        let path_a = home
            .join(".codex/sessions/2026/12/20")
            .join("rollout-2026-12-20T16-49-37-01a2.jsonl");
        let big_dev = "x".repeat(90_000);
        let big_tail = "y".repeat(220_000);
        write(
            &path_a,
            &[
                serde_json::json!({
                    "type": "session_meta",
                    "payload": { "id": "01a2", "cwd": "/Users/ada/code/reel" }
                })
                .to_string(),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "developer",
                        "content": [{"type": "input_text", "text": big_dev}]
                    }
                })
                .to_string(),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "# AGENTS.md instructions for /Users/ada/code/reel\n..."}]
                    }
                })
                .to_string(),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "<environment_context>\n  <cwd>/Users/ada/code/reel</cwd>\n</environment_context>"}]
                    }
                })
                .to_string(),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "做一条270米水下遇难纪录片"}]
                    }
                })
                .to_string(),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call_output",
                        "output": big_tail
                    }
                })
                .to_string(),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "已完成分镜与旁白。"}]
                    }
                })
                .to_string(),
            ],
        );

        // 2) A session present in `~/.codex/session_index.jsonl` uses its latest `thread_name`.
        let path_b = home
            .join(".codex/sessions/2026/12/20")
            .join("rollout-2026-12-20T17-03-16-01a3.jsonl");
        write(
            &path_b,
            &[
                serde_json::json!({
                    "type": "session_meta",
                    "payload": { "id": "01a3", "cwd": "/Users/ada/code/reel" }
                })
                .to_string(),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "请阅读 .reel/task.md"}]
                    }
                })
                .to_string(),
            ],
        );
        write(
            &home.join(".codex/session_index.jsonl"),
            &[
                serde_json::json!({ "id": "01a3", "thread_name": "旧标题" }).to_string(),
                serde_json::json!({ "id": "01a3", "thread_name": "制作红色视觉科普视频" }).to_string(),
            ],
        );

        let sessions = list_in(&Roots::from_home(&home), project);
        assert_eq!(sessions.len(), 2);
        let s_a = sessions.iter().find(|s| s.id == "01a2").unwrap();
        assert_eq!(s_a.title, "做一条270米水下遇难纪录片");
        assert_eq!(s_a.preview, "已完成分镜与旁白。");
        assert_eq!(s_a.messages, 2);

        let s_b = sessions.iter().find(|s| s.id == "01a3").unwrap();
        assert_eq!(s_b.title, "制作红色视觉科普视频");

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn opencode_sessions_are_listed_from_the_database() {
        let home = home("opencode");
        let project = Path::new("/Users/ada/code/reel");
        let db = home.join(".local/share/opencode/opencode.db");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "create table session_v2 (
                    id text primary key,
                    directory text,
                    title text,
                    time_updated integer,
                    model text
                );
                create table session_message (
                    id text primary key,
                    session_id text,
                    type text,
                    time_created integer,
                    data text
                );",
            )
            .unwrap();
        connection
            .execute(
                "insert into session_v2 values ('ses_one', ?1, 'Make a rap video', 1000, null)",
                [project.to_string_lossy().as_ref()],
            )
            .unwrap();
        connection
            .execute(
                "insert into session_message values ('m1', 'ses_one', 'user', 900, '{\"text\":\"Make a rap video\"}')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "insert into session_message values ('m2', 'ses_one', 'assistant', 950, '{\"content\":[{\"type\":\"text\",\"text\":\"On it.\"}]}')",
                [],
            )
            .unwrap();
        drop(connection);

        let sessions = list_in(&Roots::from_home(&home), project);
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.agent, SessionAgent::OpenCode);
        assert_eq!(session.id, "ses_one");
        assert_eq!(session.cwd.as_path(), project);
        assert_eq!(session.title, "Make a rap video");
        assert_eq!(session.preview, "On it.");
        assert_eq!(session.path, db);
        assert_eq!(
            resume_command("opencode", session),
            "opencode --session ses_one"
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn agy_sessions_are_listed_from_the_database() {
        let home = home("agy");
        let project = Path::new("/Users/ada/Movies/lumireel/1962年-视频");
        let db = home.join(".gemini/antigravity-cli/conversation_summaries.db");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "create table conversation_summaries (
                    conversation_id text primary key,
                    title text not null default '',
                    preview text not null default '',
                    step_count integer not null default 0,
                    last_modified_time datetime not null,
                    workspace_uris text not null,
                    parent_conversation_id text not null default '',
                    nesting_depth integer not null default 0,
                    killed numeric not null default false
                );",
            )
            .unwrap();
        let matching_uri =
            r#"["file:///Users/ada/Movies/lumireel/1962%E5%B9%B4-%E8%A7%86%E9%A2%91"]"#;
        let other_uri =
            r#"["file:///Users/ada/Movies/lumireel/1962%E5%B9%B4-%E8%A7%86%E9%A2%91-2"]"#;
        connection
            .execute(
                "insert into conversation_summaries values
                 ('agy-1', '1962年视频', '1962年视频', 12, '2026-12-19 13:21:31.003223+00:00', ?1, '', 0, 0),
                 ('agy-2', '', 'Make an intro', 2, '2026-12-19 13:20:00.5+00:00', ?1, '', 0, 0),
                 ('agy-3', 'Custom title', 'Latest reply', 4, '2026-12-19 13:19:00+00:00', ?1, '', 0, 0),
                 ('agy-sub', 'Subagent', 'Subagent', 5, '2026-12-19 13:22:00+00:00', ?1, 'agy-1', 1, 0),
                 ('agy-empty', '', '', 0, '0001-01-01 00:00:00+00:00', ?1, '', 0, 0),
                 ('agy-killed', 'Killed', 'Killed', 3, '2026-12-19 13:23:00+00:00', ?1, '', 0, 1),
                 ('agy-other', 'Other project', 'Other', 5, '2026-12-19 13:24:00+00:00', ?2, '', 0, 0)",
                [matching_uri, other_uri],
            )
            .unwrap();
        drop(connection);

        let sessions = list_in(&Roots::from_home(&home), project);
        assert_eq!(sessions.len(), 3);

        assert_eq!(sessions[0].agent, SessionAgent::Agy);
        assert_eq!(sessions[0].id, "agy-1");
        assert_eq!(sessions[0].cwd.as_path(), project);
        assert_eq!(sessions[0].title, "1962年视频");
        assert_eq!(sessions[0].preview, "");
        assert_eq!(sessions[0].path, db);
        assert_eq!(resume_command("agy", &sessions[0]), "agy --resume agy-1");

        assert_eq!(sessions[1].id, "agy-2");
        assert_eq!(sessions[1].title, "Make an intro");
        assert_eq!(sessions[1].preview, "");

        assert_eq!(sessions[2].id, "agy-3");
        assert_eq!(sessions[2].title, "Custom title");
        assert_eq!(sessions[2].preview, "Latest reply");

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn file_uris_decode_to_local_paths() {
        assert_eq!(
            file_uri_to_path("file:///Users/ada/my%20code/%E4%B8%AD%E6%96%87"),
            Some(PathBuf::from("/Users/ada/my code/中文"))
        );
        assert_eq!(
            file_uri_to_path("file://localhost/Users/ada/code"),
            Some(PathBuf::from("/Users/ada/code"))
        );
        assert_eq!(
            file_uri_to_path("file:///C:/Users/ada/code"),
            Some(PathBuf::from("C:/Users/ada/code"))
        );
        assert_eq!(
            file_uri_to_path("file:///c%3A/Users/ada/code"),
            Some(PathBuf::from("c:/Users/ada/code"))
        );
        assert_eq!(file_uri_to_path("https://example.com/a"), None);
    }

    #[test]
    fn sessions_of_another_project_are_ignored() {
        let home = home("filter");
        let project = Path::new("/Users/ada/code/reel");
        let path = home
            .join(".claude/projects/-Users-ada-code-other")
            .join("other.jsonl");
        write(
            &path,
            &[claude_line("user", "/Users/ada/code/other", "Not this one")],
        );

        assert!(list_in(&Roots::from_home(&home), project).is_empty());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_base_command_keeps_its_flags_only_for_its_own_agent() {
        assert_eq!(
            agent_base(
                "claude --dangerously-skip-permissions",
                SessionAgent::Claude
            ),
            "claude --dangerously-skip-permissions"
        );
        assert_eq!(
            agent_base("/opt/homebrew/bin/opencode", SessionAgent::OpenCode),
            "/opt/homebrew/bin/opencode"
        );
        assert_eq!(
            agent_base("agy --model pro", SessionAgent::Agy),
            "agy --model pro"
        );
        assert_eq!(
            agent_base("claude --dangerously-skip-permissions", SessionAgent::Agy),
            "agy"
        );
        assert_eq!(
            agent_base("claude --dangerously-skip-permissions", SessionAgent::Codex),
            "codex"
        );
        assert_eq!(agent_base("$SHELL", SessionAgent::Pi), "pi");
    }

    #[test]
    fn a_resume_path_with_spaces_is_one_shell_word() {
        let session = Session {
            agent: SessionAgent::Pi,
            id: "pi-one".into(),
            path: PathBuf::from("/Users/ada/my code/session.jsonl"),
            cwd: PathBuf::from("/Users/ada/my code"),
            title: "title".into(),
            preview: String::new(),
            messages: 2,
            model: None,
            updated: UNIX_EPOCH,
        };
        assert_eq!(
            resume_command("pi", &session),
            "pi --session '/Users/ada/my code/session.jsonl'"
        );
    }

    #[test]
    fn handoff_and_delete_work_for_transcripts() {
        let home = home("handoff-delete");
        let project = Path::new("/Users/ada/code/film");
        let path = home
            .join(".claude/projects/-Users-ada-code-film")
            .join("s1.jsonl");
        write(
            &path,
            &[
                claude_line("user", "/Users/ada/code/film", "Make an opening title"),
                claude_line("assistant", "/Users/ada/code/film", "Added shots/title.js"),
            ],
        );

        let sessions = list_in(&Roots::from_home(&home), project);
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.messages, 2);
        assert!(matches_query(s, "opening"));
        assert!(matches_query(s, "claude"));
        assert!(!matches_query(s, "unrelated"));

        let summary = handoff(s).expect("handoff summary");
        assert!(summary.contains("Make an opening title"));
        assert!(summary.contains("Added shots/title.js"));

        assert!(delete(s));
        assert!(!path.exists());
        assert!(list_in(&Roots::from_home(&home), project).is_empty());

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_long_title_is_cut_to_one_line() {
        let text = "one\ntwo ".repeat(200);
        let cut = one_line(&text, 20);
        assert_eq!(cut.chars().count(), 20);
        assert!(cut.ends_with('…'));
    }
}
