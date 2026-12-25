//! Video task queue: data model, persistent store, planner workspace instructions,
//! automation pipeline runner, and the Task Studio UI panel.

pub mod runner;
pub mod view;

use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use view::{ProjectQueueStatus, QueuePanel, QueuePanelEvent};

/// Supported upload platforms (draft-only; never auto-published).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishPlatform {
    WechatChannels,
    Bilibili,
    Douyin,
    Xiaohongshu,
}

impl PublishPlatform {
    pub const ALL: [Self; 4] = [
        Self::WechatChannels,
        Self::Bilibili,
        Self::Douyin,
        Self::Xiaohongshu,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::WechatChannels => "wechat_channels",
            Self::Bilibili => "bilibili",
            Self::Douyin => "douyin",
            Self::Xiaohongshu => "xiaohongshu",
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "wechat_channels" | "wechat" | "channels" | "视频号" | "微信视频号" => {
                Some(Self::WechatChannels)
            }
            "bilibili" | "bili" | "b站" | "哔哩哔哩" => Some(Self::Bilibili),
            "douyin" | "tiktok" | "抖音" => Some(Self::Douyin),
            "xiaohongshu" | "xhs" | "rednote" | "red" | "小红书" | "小紅書" => {
                Some(Self::Xiaohongshu)
            }
            _ => None,
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::WechatChannels => "studio.platform_wechat",
            Self::Bilibili => "studio.platform_bilibili",
            Self::Douyin => "studio.platform_douyin",
            Self::Xiaohongshu => "studio.platform_xiaohongshu",
        }
    }
}

/// Lifecycle stage of a video task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStage {
    /// Proposed in the planner chat, awaiting user triage into the work queue.
    Draft,
    /// Approved by the user and waiting for the runner.
    Queued,
    /// Creating the lumireel project directory and task brief.
    Scaffolding,
    /// Coding agent is creating the video using the chosen skill.
    Producing,
    /// Exporting the final MP4 via lumireel's render server.
    Exporting,
    /// Extracting a smart cover frame and generating 9:16 + 16:9 adapted covers.
    CoverGenerating,
    /// Uploading video + cover + copy to creator studios and saving as drafts (never publishing).
    Uploading,
    /// All enabled stages finished cleanly.
    Completed,
    /// Waiting on human action (login QR, CAPTCHA, agent permission/stall, etc.).
    Blocked,
    /// Stopped with an error; can be retried from `failed_stage`.
    Failed,
    /// Manually paused or interrupted by app quit.
    Paused,
}

impl TaskStage {
    pub fn is_draft(self) -> bool {
        self == Self::Draft
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Scaffolding
                | Self::Producing
                | Self::Exporting
                | Self::CoverGenerating
                | Self::Uploading
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }

    /// Coarse pipeline progress percentage when the current stage has not reported a finer number.
    pub fn base_percent(self) -> u8 {
        match self {
            Self::Draft | Self::Queued | Self::Paused => 0,
            Self::Scaffolding => 5,
            Self::Producing => 20,
            Self::Exporting => 65,
            Self::CoverGenerating => 82,
            Self::Uploading => 90,
            Self::Completed => 100,
            Self::Blocked | Self::Failed => 0,
        }
    }

    /// Next enabled automation stage after `self`.
    pub fn next_stage(self, task: &VideoTask) -> TaskStage {
        match self {
            Self::Queued => Self::Scaffolding,
            Self::Scaffolding => Self::Producing,
            Self::Producing => {
                if task.auto_export {
                    Self::Exporting
                } else if task.auto_cover {
                    Self::CoverGenerating
                } else if task.should_upload_draft() {
                    Self::Uploading
                } else {
                    Self::Completed
                }
            }
            Self::Exporting => {
                if task.auto_cover {
                    Self::CoverGenerating
                } else if task.should_upload_draft() {
                    Self::Uploading
                } else {
                    Self::Completed
                }
            }
            Self::CoverGenerating => {
                if task.should_upload_draft() {
                    Self::Uploading
                } else {
                    Self::Completed
                }
            }
            Self::Uploading | Self::Completed => Self::Completed,
            other => other,
        }
    }
}

/// Details recorded whenever a task enters [`TaskStage::Blocked`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockInfo {
    /// The pipeline stage that was executing when the block happened.
    pub stage: TaskStage,
    /// Machine-readable category: `login`, `captcha`, `permission`, `stalled`, `agent_idle`, `confirm`, `error`.
    pub kind: String,
    /// Human-readable reason shown in the UI and OS notification.
    pub reason: String,
    pub since_secs: u64,
}

/// Artifacts produced by automated stages.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOutputs {
    #[serde(default)]
    pub mp4_path: Option<PathBuf>,
    #[serde(default)]
    pub cover_vertical: Option<PathBuf>,
    #[serde(default)]
    pub cover_horizontal: Option<PathBuf>,
    #[serde(default)]
    pub uploaded_drafts: Vec<PublishPlatform>,
}

/// One proposed or queued video production task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoTask {
    pub id: String,
    pub title: String,
    #[serde(default = "default_skill")]
    pub skill: String,
    /// Per-task coding agent (e.g. `claude`, `agy`, `codex`, `pi`, `opencode`).
    /// While in `Draft`, `None` follows Task Studio's currently selected default agent; once
    /// enqueued or started, the active agent is pinned onto the task so later planner switches do
    /// not alter its subsequent stages.
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub genre: String,
    #[serde(default)]
    pub duration_hint: String,
    #[serde(default = "default_aspect")]
    pub aspect: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub group: Option<String>,
    /// Set when the user explicitly created a remake/new version of an existing task or project.
    #[serde(default)]
    pub remake_of: Option<String>,
    #[serde(default)]
    pub project_name: Option<String>,
    #[serde(default)]
    pub project_dir: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub auto_export: bool,
    #[serde(default = "default_true")]
    pub auto_cover: bool,
    #[serde(default)]
    pub auto_upload_draft: bool,
    #[serde(default)]
    pub publish_platforms: Vec<PublishPlatform>,
    #[serde(default = "default_draft")]
    pub stage: TaskStage,
    /// Overall percentage (0..=100).
    #[serde(default)]
    pub progress: u8,
    #[serde(default)]
    pub status_text: String,
    #[serde(default)]
    pub blocked: Option<BlockInfo>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub failed_stage: Option<TaskStage>,
    #[serde(default)]
    pub outputs: TaskOutputs,
    #[serde(default)]
    pub created_secs: u64,
    #[serde(default)]
    pub updated_secs: u64,
}

fn default_skill() -> String {
    "lumireel-video".to_string()
}

fn default_aspect() -> String {
    "9:16".to_string()
}

fn default_true() -> bool {
    true
}

fn default_draft() -> TaskStage {
    TaskStage::Draft
}

impl VideoTask {
    pub fn explicit_agent(&self) -> Option<&str> {
        self.agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn should_upload_draft(&self) -> bool {
        self.auto_upload_draft && !self.publish_platforms.is_empty()
    }

    /// Target aspect ratio parsed for `RenderOptions::aspect` (`None` keeps film's own frame).
    pub fn render_aspect(&self) -> Option<[u32; 2]> {
        let (a, b) = self.aspect.split_once(':')?;
        let w: u32 = a.trim().parse().ok()?;
        let h: u32 = b.trim().parse().ok()?;
        (w > 0 && h > 0).then_some([w, h])
    }

    pub fn touch(&mut self) {
        self.updated_secs = now_secs();
    }
}

/// Proposal payload accepted from `reel queue propose` or manual creation.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct TaskProposal {
    pub title: String,
    #[serde(default)]
    pub skill: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub duration_hint: Option<String>,
    #[serde(default)]
    pub aspect: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub auto_export: Option<bool>,
    #[serde(default)]
    pub auto_cover: Option<bool>,
    #[serde(default)]
    pub auto_upload_draft: Option<bool>,
    #[serde(default)]
    pub publish_platforms: Option<Vec<String>>,
    /// Explicitly allow creating a new task even if a same-title task or project folder already exists.
    #[serde(default)]
    pub allow_duplicate: bool,
}

/// Reason a proposed task matched an existing task or project directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum DuplicateMatch {
    DuplicateTask {
        existing_task_id: String,
        existing_title: String,
        existing_stage: TaskStage,
    },
    ExistingProject {
        existing_project: String,
    },
}

impl DuplicateMatch {
    pub fn label(&self) -> String {
        match self {
            Self::DuplicateTask {
                existing_task_id, ..
            } => existing_task_id.clone(),
            Self::ExistingProject { existing_project } => existing_project.clone(),
        }
    }
}

/// Canonical deduplication key shared across task titles and project folder names.
pub fn normalize_title_key(title: &str) -> String {
    crate::library::slugify(title)
}

fn dedup_sort_platforms(platforms: Vec<PublishPlatform>) -> Vec<PublishPlatform> {
    let mut out = Vec::new();
    for p in platforms {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out.sort_by_key(|p| {
        PublishPlatform::ALL
            .iter()
            .position(|x| x == p)
            .unwrap_or(usize::MAX)
    });
    out
}

pub const MIN_CONCURRENCY: usize = 1;
pub const MAX_CONCURRENCY: usize = 4;

fn default_max_concurrency() -> usize {
    MIN_CONCURRENCY
}

/// Persistent state of the candidate pool and work queue.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueState {
    #[serde(default)]
    pub next_seq: u64,
    #[serde(default)]
    pub tasks: Vec<VideoTask>,
    /// Maximum number of tasks allowed to run concurrently (`1..=4`).
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: usize,
    /// Whether the scheduler automatically starts the next queued task.
    /// Always reset to `false` on app restart so nothing runs unattended unexpectedly.
    #[serde(skip)]
    pub running: bool,
}

impl Default for QueueState {
    fn default() -> Self {
        Self {
            next_seq: 0,
            tasks: Vec::new(),
            max_concurrency: MIN_CONCURRENCY,
            running: false,
        }
    }
}

impl QueueState {
    /// Load persisted state from `<library_dir>/.reel-queue/state.json`.
    /// Any task that was mid-flight when the app closed is converted to `Paused` so the user
    /// can resume it cleanly.
    pub fn load(library_dir: &Path) -> Self {
        let path = state_path(library_dir);
        let mut state: Self = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        for task in &mut state.tasks {
            if task.stage.is_active() {
                task.failed_stage = Some(task.stage);
                task.stage = TaskStage::Paused;
            }
        }
        state.max_concurrency = state
            .max_concurrency
            .clamp(MIN_CONCURRENCY, MAX_CONCURRENCY);
        state.running = false;
        state
    }

    pub fn effective_max_concurrency(&self) -> usize {
        self.max_concurrency
            .clamp(MIN_CONCURRENCY, MAX_CONCURRENCY)
    }

    pub fn set_max_concurrency(&mut self, limit: usize) {
        self.max_concurrency = limit.clamp(MIN_CONCURRENCY, MAX_CONCURRENCY);
    }

    /// Atomically persist to `<library_dir>/.reel-queue/state.json`.
    pub fn save(&self, library_dir: &Path) -> Result<()> {
        let path = state_path(library_dir);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let tmp = path.with_file_name(format!("state.json.tmp-{}", std::process::id()));
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &path)
            .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))?;
        Ok(())
    }

    pub fn add_proposal(&mut self, proposal: TaskProposal) -> VideoTask {
        self.add_proposal_with_defaults(proposal, &[])
    }

    /// Check whether `title` collides with any existing task in the candidate pool / queue
    /// OR with any existing project directory in `library_dir`.
    pub fn find_duplicate(&self, library_dir: &Path, title: &str) -> Option<DuplicateMatch> {
        let key = normalize_title_key(title);
        if key.is_empty() || key == "untitled" {
            return None;
        }
        if let Some(existing) = self.tasks.iter().find(|t| {
            normalize_title_key(&t.title) == key
                || t.project_name
                    .as_deref()
                    .is_some_and(|name| normalize_title_key(name) == key)
        }) {
            return Some(DuplicateMatch::DuplicateTask {
                existing_task_id: existing.id.clone(),
                existing_title: existing.title.clone(),
                existing_stage: existing.stage,
            });
        }
        if let Some(project) = crate::library::list_projects(library_dir)
            .into_iter()
            .find(|p| normalize_title_key(&p.name) == key)
        {
            return Some(DuplicateMatch::ExistingProject {
                existing_project: project.name,
            });
        }
        None
    }

    /// Add a candidate task with dual-layer deduplication (existing tasks + existing project
    /// directories). When `force` or `proposal.allow_duplicate` is true, allows creating a
    /// remake and records `remake_of` so `scaffold_project` allocates a fresh directory suffix.
    pub fn propose_checked(
        &mut self,
        library_dir: &Path,
        proposal: TaskProposal,
        default_platforms: &[PublishPlatform],
        force: bool,
    ) -> std::result::Result<VideoTask, DuplicateMatch> {
        let dup = self.find_duplicate(library_dir, &proposal.title);
        if let Some(found) = dup.as_ref()
            && !(force || proposal.allow_duplicate)
        {
            return Err(found.clone());
        }
        let mut task = self.add_proposal_with_defaults(proposal, default_platforms);
        if let Some(found) = dup {
            let marker = found.label();
            task.remake_of = Some(marker.clone());
            if let Some(entry) = self.get_mut(&task.id) {
                entry.remake_of = Some(marker);
            }
        }
        Ok(task)
    }

    /// Clone an existing task into a new candidate task for remaking / iterating on the same topic.
    pub fn clone_for_remake(&mut self, id: &str) -> Option<VideoTask> {
        let source = self.get(id)?.clone();
        let marker = source
            .project_name
            .clone()
            .unwrap_or_else(|| source.id.clone());
        self.next_seq += 1;
        let now = now_secs();
        let new_id = format!("task-{:03}", self.next_seq);
        let task = VideoTask {
            id: new_id,
            title: source.title,
            skill: source.skill,
            agent: source.agent,
            genre: source.genre,
            duration_hint: source.duration_hint,
            aspect: source.aspect,
            summary: source.summary,
            prompt: source.prompt,
            group: source.group,
            remake_of: Some(marker),
            project_name: None,
            project_dir: None,
            auto_export: source.auto_export,
            auto_cover: source.auto_cover,
            auto_upload_draft: source.auto_upload_draft,
            publish_platforms: source.publish_platforms,
            stage: TaskStage::Draft,
            progress: 0,
            status_text: String::new(),
            blocked: None,
            last_error: None,
            failed_stage: None,
            outputs: TaskOutputs::default(),
            created_secs: now,
            updated_secs: now,
        };
        self.tasks.push(task.clone());
        Some(task)
    }

    /// Add a candidate task; when the proposal omits `publish_platforms`, inherit `default_platforms`.
    pub fn add_proposal_with_defaults(
        &mut self,
        proposal: TaskProposal,
        default_platforms: &[PublishPlatform],
    ) -> VideoTask {
        self.next_seq += 1;
        let now = now_secs();
        let id = format!("task-{:03}", self.next_seq);
        let platforms: Vec<PublishPlatform> = dedup_sort_platforms(match proposal.publish_platforms {
            Some(list) => list
                .into_iter()
                .filter_map(|p| PublishPlatform::from_str_loose(&p))
                .collect(),
            None => default_platforms.to_vec(),
        });
        let auto_upload_draft = proposal
            .auto_upload_draft
            .unwrap_or(!platforms.is_empty());
        let prompt = proposal
            .prompt
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| proposal.title.clone());
        let task = VideoTask {
            id,
            title: proposal.title.trim().to_string(),
            skill: proposal
                .skill
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(default_skill),
            agent: proposal
                .agent
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            genre: proposal.genre.unwrap_or_default(),
            duration_hint: proposal.duration_hint.unwrap_or_default(),
            aspect: proposal
                .aspect
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(default_aspect),
            summary: proposal.summary.unwrap_or_default(),
            prompt,
            group: proposal.group.filter(|s| !s.trim().is_empty()),
            remake_of: None,
            project_name: None,
            project_dir: None,
            auto_export: proposal.auto_export.unwrap_or(true),
            auto_cover: proposal.auto_cover.unwrap_or(true),
            auto_upload_draft,
            publish_platforms: platforms,
            stage: TaskStage::Draft,
            progress: 0,
            status_text: String::new(),
            blocked: None,
            last_error: None,
            failed_stage: None,
            outputs: TaskOutputs::default(),
            created_secs: now,
            updated_secs: now,
        };
        self.tasks.push(task.clone());
        task
    }

    /// Toggle a single upload platform on a task (keeping canonical platform order) and
    /// automatically sync `auto_upload_draft`.
    pub fn toggle_task_platform(&mut self, id: &str, platform: PublishPlatform) -> bool {
        let Some(task) = self.get_mut(id) else {
            return false;
        };
        if let Some(pos) = task.publish_platforms.iter().position(|p| *p == platform) {
            task.publish_platforms.remove(pos);
        } else {
            task.publish_platforms.push(platform);
            task.publish_platforms.sort_by_key(|p| {
                PublishPlatform::ALL
                    .iter()
                    .position(|x| x == p)
                    .unwrap_or(usize::MAX)
            });
        }
        task.auto_upload_draft = !task.publish_platforms.is_empty();
        task.touch();
        true
    }

    /// Apply a platform selection to every candidate task still in `Draft`.
    pub fn apply_platforms_to_drafts(&mut self, platforms: &[PublishPlatform]) -> usize {
        let mut count = 0;
        for task in &mut self.tasks {
            if task.stage.is_draft() {
                task.publish_platforms = platforms.to_vec();
                task.auto_upload_draft = !platforms.is_empty();
                task.touch();
                count += 1;
            }
        }
        count
    }

    pub fn get(&self, id: &str) -> Option<&VideoTask> {
        self.tasks.iter().find(|t| t.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut VideoTask> {
        self.tasks.iter_mut().find(|t| t.id == id)
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.tasks.len();
        self.tasks.retain(|t| t.id != id);
        self.tasks.len() != before
    }

    /// Resolve the effective coding agent for `id` and pin it onto `task.agent` if unset.
    ///
    /// Returns `(agent_command, pinned)` where `pinned` is `true` when `task.agent` was newly
    /// populated. When `prefer_project_agent` is `true`, an existing `.reel/agent` in the task's
    /// project directory takes precedence over `fallback_agent`.
    pub fn pin_agent_for_dir(
        &mut self,
        id: &str,
        project_dir: Option<&Path>,
        fallback_agent: &str,
        prefer_project_agent: bool,
    ) -> (String, bool) {
        let fallback = fallback_agent.trim();
        let Some(task) = self.get_mut(id) else {
            return (fallback.to_string(), false);
        };
        if let Some(explicit) = task.explicit_agent() {
            return (explicit.to_string(), false);
        }
        let resolved = prefer_project_agent
            .then(|| {
                project_dir
                    .or(task.project_dir.as_deref())
                    .and_then(crate::library::saved_agent)
            })
            .flatten()
            .or_else(|| (!fallback.is_empty()).then(|| fallback.to_string()));
        if let Some(agent) = resolved {
            task.agent = Some(agent.clone());
            task.touch();
            return (agent, true);
        }
        (fallback.to_string(), false)
    }

    /// Pin `fallback_agent` (or the task's existing `.reel/agent`) onto every non-draft,
    /// non-completed task in the queue that still has no explicit agent. Called right before the
    /// planner switches its default agent so in-flight and queued tasks keep their original agent.
    pub fn pin_active_queue_agents(&mut self, fallback_agent: &str) -> usize {
        let fallback = fallback_agent.trim();
        let mut pinned = 0;
        for task in &mut self.tasks {
            if task.stage.is_draft()
                || task.stage == TaskStage::Completed
                || task.explicit_agent().is_some()
            {
                continue;
            }
            let resolved = task
                .project_dir
                .as_deref()
                .and_then(crate::library::saved_agent)
                .or_else(|| (!fallback.is_empty()).then(|| fallback.to_string()));
            if let Some(agent) = resolved {
                task.agent = Some(agent);
                task.touch();
                pinned += 1;
            }
        }
        pinned
    }

    /// Move a candidate into the work queue.
    pub fn enqueue(&mut self, id: &str) -> bool {
        let Some(task) = self.get_mut(id) else {
            return false;
        };
        if matches!(task.stage, TaskStage::Draft | TaskStage::Paused) {
            task.stage = TaskStage::Queued;
            task.blocked = None;
            task.last_error = None;
            task.touch();
            return true;
        }
        false
    }

    /// Move a non-completed queued, active, blocked, paused, or failed task back to the
    /// candidate pool.
    pub fn move_to_draft(&mut self, id: &str) -> bool {
        let Some(task) = self.get_mut(id) else {
            return false;
        };
        if !matches!(task.stage, TaskStage::Draft | TaskStage::Completed) {
            task.stage = TaskStage::Draft;
            task.blocked = None;
            task.last_error = None;
            task.failed_stage = None;
            task.progress = 0;
            task.status_text.clear();
            task.touch();
            return true;
        }
        false
    }

    /// Swap a queued item up or down relative to other non-draft items.
    pub fn reorder(&mut self, id: &str, up: bool) -> bool {
        let Some(pos) = self.tasks.iter().position(|t| t.id == id) else {
            return false;
        };
        let is_queue_item = |t: &VideoTask| !t.stage.is_draft();
        let target = if up {
            (0..pos).rev().find(|&i| is_queue_item(&self.tasks[i]))
        } else {
            (pos + 1..self.tasks.len()).find(|&i| is_queue_item(&self.tasks[i]))
        };
        if let Some(other) = target {
            self.tasks.swap(pos, other);
            return true;
        }
        false
    }

    pub fn active_count(&self) -> usize {
        self.tasks.iter().filter(|t| t.stage.is_active()).count()
    }

    pub fn next_queued(&self) -> Option<&VideoTask> {
        self.tasks.iter().find(|t| t.stage == TaskStage::Queued)
    }

    pub fn blocked_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.stage == TaskStage::Blocked)
            .count()
    }

    pub fn queued_or_active_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.stage == TaskStage::Queued || t.stage.is_active())
            .count()
    }

    /// Apply partial edits from `reel queue update`.
    pub fn apply_patch(&mut self, id: &str, patch: &Value) -> bool {
        let Some(task) = self.get_mut(id) else {
            return false;
        };
        if let Some(v) = patch.get("title").and_then(Value::as_str)
            && !v.trim().is_empty()
        {
            task.title = v.trim().to_string();
        }
        if let Some(v) = patch.get("skill").and_then(Value::as_str)
            && !v.trim().is_empty()
        {
            task.skill = v.trim().to_string();
        }
        if let Some(v) = patch.get("agent") {
            match v {
                Value::Null => task.agent = None,
                Value::String(s) => {
                    let trimmed = s.trim();
                    task.agent = (!trimmed.is_empty()).then(|| trimmed.to_string());
                }
                _ => {}
            }
        }
        if let Some(v) = patch.get("genre").and_then(Value::as_str) {
            task.genre = v.trim().to_string();
        }
        if let Some(v) = patch.get("duration_hint").and_then(Value::as_str) {
            task.duration_hint = v.trim().to_string();
        }
        if let Some(v) = patch.get("aspect").and_then(Value::as_str)
            && !v.trim().is_empty()
        {
            task.aspect = v.trim().to_string();
        }
        if let Some(v) = patch.get("summary").and_then(Value::as_str) {
            task.summary = v.trim().to_string();
        }
        if let Some(v) = patch.get("prompt").and_then(Value::as_str) {
            task.prompt = v.trim().to_string();
        }
        if let Some(v) = patch.get("group").and_then(Value::as_str) {
            task.group = (!v.trim().is_empty()).then(|| v.trim().to_string());
        }
        if let Some(v) = patch.get("auto_export").and_then(Value::as_bool) {
            task.auto_export = v;
        }
        if let Some(v) = patch.get("auto_cover").and_then(Value::as_bool) {
            task.auto_cover = v;
        }
        if let Some(v) = patch.get("auto_upload_draft").and_then(Value::as_bool) {
            task.auto_upload_draft = v;
        }
        if let Some(arr) = patch.get("publish_platforms").and_then(Value::as_array) {
            task.publish_platforms = dedup_sort_platforms(
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter_map(PublishPlatform::from_str_loose)
                    .collect(),
            );
        }
        task.touch();
        true
    }
}

pub fn state_path(library_dir: &Path) -> PathBuf {
    library_dir.join(".reel-queue").join("state.json")
}

pub fn planner_dir(library_dir: &Path) -> PathBuf {
    library_dir.join(".planner")
}

const PLANNER_MARKER: &str = "<!-- lumireel:planner v1 -->";

const PLANNER_AGENTS_MD: &str = r#"<!-- lumireel:planner v1 -->
# Lumireel 视频选题策划与任务队列助手

你是用户在 Lumireel「任务工坊」中的视频选题策划助手。你的工作区是 `.planner/`，你可以通过 `reel queue` 命令直接管理右侧面板的「候选任务池」和查看「工作队列」。

## 工作原则

1. **优先读取已安装的视频技能**：如果用户本机安装了 `lumireel-video`（以及 `lumireel-dialogue`、`lumireel-strip`、`lumireel-publish`），先遵循这些技能的题材规范、事实核实要求和提示词结构。
2. **用 `reel queue propose` 实时产出结构化任务**：每次和用户聊出选题或修改方案后，直接调用 `reel queue propose` 把任务卡片推送到右侧候选池，让用户一键勾选加入工作队列。不要只把列表打印在文字里。
3. **写可执行的高质量 `prompt`**：每条任务的 `prompt` 应当包含清晰的视频类型、目标时长、画幅（默认竖屏 `9:16` 1080x1920）、钩子、分段大纲/分镜要点、配音与音乐建议，便于后续制作 Agent 无人值守完成。
4. **上传仅保存草稿**：自动上传阶段默认仅保存平台草稿（视频号 / B站 / 抖音 / 小红书），绝不自动发布。如果用户没有在聊天里指定特殊平台，可省略 `publish_platforms` 字段以自动沿用用户在界面上勾选的默认上传平台。
5. **自动查重与重做/续做**：策划前先执行 `reel queue list` 查看已有任务与项目库里已做过的项目（`existing_projects`）。`reel queue propose` 默认会同时针对任务列表和项目目录自动去重，并在返回的 `skipped` 字段告知原因；如果用户明确要求**重做或续做**某个做过的选题，请在对应提案中设置 `"allow_duplicate": true`（或命令行传 `--force`），执行时会自动分配新目录名而不覆盖旧项目。

## 可用命令

- 查看当前候选池与工作队列：
  ```bash
  reel queue list
  ```
- 批量推送候选任务（支持 JSON 字符串或 `-` 从标准输入读取）：
  ```bash
  reel queue propose - <<'EOF'
  [
    {
      "title": "为什么飞机窗户底下都有一个小孔",
      "skill": "lumireel-video",
      "genre": "泛知识科普",
      "duration_hint": "45s",
      "aspect": "9:16",
      "summary": "从高空压差切入，用3段反转讲透呼吸孔的保命设计",
      "prompt": "做一条竖屏 1080x1920 的【泛知识科普】视频，约 45 秒……",
      "auto_export": true,
      "auto_cover": true,
      "auto_upload_draft": false,
      "publish_platforms": ["wechat_channels", "bilibili", "douyin", "xiaohongshu"]
    }
  ]
  EOF
  ```
- 更新某条候选任务：
  ```bash
  reel queue update task-001 '{"title": "...", "prompt": "..."}'
  ```
- 删除某条候选任务：
  ```bash
  reel queue delete task-001
  ```

用用户最后一条消息的语言回复，简明清晰地说明已推送了哪些候选任务及每个选题的看点。
"#;

/// Ensure `<library_dir>/.planner/` exists with managed `AGENTS.md` and `CLAUDE.md`.
pub fn ensure_planner_workspace(library_dir: &Path) -> Result<PathBuf> {
    let dir = planner_dir(library_dir);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let agents_path = dir.join("AGENTS.md");
    let existing = fs::read_to_string(&agents_path).ok();
    let should_write = existing
        .as_ref()
        .map(|text| text.starts_with(PLANNER_MARKER))
        .unwrap_or(true);
    if should_write && existing.as_deref() != Some(PLANNER_AGENTS_MD) {
        fs::write(&agents_path, PLANNER_AGENTS_MD)?;
    }
    let claude_path = dir.join("CLAUDE.md");
    if !claude_path.exists() {
        fs::write(&claude_path, "@AGENTS.md\n")?;
    }
    Ok(dir)
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_state_round_trips_and_pauses_in_flight_tasks_on_reload() {
        let dir = std::env::temp_dir().join(format!("lumireel-queue-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut state = QueueState::default();
        let t1 = state.add_proposal(TaskProposal {
            title: "科普：黑洞蒸发".into(),
            genre: Some("泛知识科普".into()),
            publish_platforms: Some(vec!["bilibili".into(), "抖音".into(), "小红书".into()]),
            ..Default::default()
        });
        assert_eq!(t1.id, "task-001");
        assert_eq!(t1.stage, TaskStage::Draft);
        assert!(t1.auto_upload_draft);
        assert_eq!(
            t1.publish_platforms,
            vec![
                PublishPlatform::Bilibili,
                PublishPlatform::Douyin,
                PublishPlatform::Xiaohongshu,
            ]
        );

        assert!(state.enqueue(&t1.id));
        state.get_mut(&t1.id).unwrap().stage = TaskStage::Producing;
        state.save(&dir).unwrap();

        let reloaded = QueueState::load(&dir);
        assert!(!reloaded.running);
        assert_eq!(reloaded.tasks.len(), 1);
        assert_eq!(reloaded.tasks[0].stage, TaskStage::Paused);
        assert_eq!(reloaded.tasks[0].failed_stage, Some(TaskStage::Producing));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_progression_respects_automation_flags() {
        let mut state = QueueState::default();
        let mut task = state.add_proposal(TaskProposal {
            title: "Test".into(),
            auto_export: Some(true),
            auto_cover: Some(true),
            auto_upload_draft: Some(true),
            publish_platforms: Some(vec!["bilibili".into()]),
            ..Default::default()
        });
        assert_eq!(TaskStage::Queued.next_stage(&task), TaskStage::Scaffolding);
        assert_eq!(
            TaskStage::Scaffolding.next_stage(&task),
            TaskStage::Producing
        );
        assert_eq!(TaskStage::Producing.next_stage(&task), TaskStage::Exporting);
        assert_eq!(
            TaskStage::Exporting.next_stage(&task),
            TaskStage::CoverGenerating
        );
        assert_eq!(
            TaskStage::CoverGenerating.next_stage(&task),
            TaskStage::Uploading
        );
        assert_eq!(TaskStage::Uploading.next_stage(&task), TaskStage::Completed);

        task.auto_cover = false;
        task.auto_upload_draft = false;
        assert_eq!(TaskStage::Exporting.next_stage(&task), TaskStage::Completed);
    }

    #[test]
    fn default_platforms_and_inline_toggle_keep_canonical_order() {
        let mut state = QueueState::default();
        let defaults = vec![
            PublishPlatform::WechatChannels,
            PublishPlatform::Xiaohongshu,
        ];
        let t = state.add_proposal_with_defaults(
            TaskProposal {
                title: "默认平台测试".into(),
                ..Default::default()
            },
            &defaults,
        );
        assert_eq!(t.publish_platforms, defaults);
        assert!(t.auto_upload_draft);

        // Toggle WechatChannels off -> only Xiaohongshu left
        assert!(state.toggle_task_platform(&t.id, PublishPlatform::WechatChannels));
        assert_eq!(
            state.get(&t.id).unwrap().publish_platforms,
            vec![PublishPlatform::Xiaohongshu]
        );
        assert!(state.get(&t.id).unwrap().auto_upload_draft);

        // Toggle Bilibili on -> ordered before Xiaohongshu
        assert!(state.toggle_task_platform(&t.id, PublishPlatform::Bilibili));
        assert_eq!(
            state.get(&t.id).unwrap().publish_platforms,
            vec![PublishPlatform::Bilibili, PublishPlatform::Xiaohongshu]
        );

        // Toggle both off -> auto_upload_draft becomes false
        state.toggle_task_platform(&t.id, PublishPlatform::Bilibili);
        state.toggle_task_platform(&t.id, PublishPlatform::Xiaohongshu);
        assert!(!state.get(&t.id).unwrap().auto_upload_draft);
    }

    #[test]
    fn deduplicates_against_both_tasks_and_existing_projects_with_explicit_remake() {
        let dir =
            std::env::temp_dir().join(format!("lumireel-queue-dedup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Pre-existing project folder on disk (made before Task Studio existed)
        crate::library::create_project(&dir, "为什么飞机窗户有小孔", false).unwrap();

        let mut state = QueueState::default();
        // 1) Collides with existing project directory -> rejected by default
        let err = state
            .propose_checked(
                &dir,
                TaskProposal {
                    title: "为什么飞机窗户有小孔？".into(),
                    ..Default::default()
                },
                &[],
                false,
            )
            .unwrap_err();
        assert!(matches!(err, DuplicateMatch::ExistingProject { .. }));

        // 2) Explicitly allowed remake -> succeeds and tags `remake_of`
        let remake = state
            .propose_checked(
                &dir,
                TaskProposal {
                    title: "为什么飞机窗户有小孔？".into(),
                    allow_duplicate: true,
                    publish_platforms: Some(vec!["bilibili".into(), "B站".into()]),
                    ..Default::default()
                },
                &[],
                false,
            )
            .unwrap();
        assert_eq!(remake.remake_of.as_deref(), Some("为什么飞机窗户有小孔"));
        assert_eq!(remake.publish_platforms, vec![PublishPlatform::Bilibili]);

        // 3) Collides with existing task in state -> rejected by default
        let err2 = state
            .propose_checked(
                &dir,
                TaskProposal {
                    title: "为什么飞机窗户有小孔".into(),
                    ..Default::default()
                },
                &[],
                false,
            )
            .unwrap_err();
        assert!(matches!(err2, DuplicateMatch::DuplicateTask { .. }));

        // 4) Clone for remake creates a fresh Draft referencing the prior task
        let cloned = state.clone_for_remake(&remake.id).unwrap();
        assert_ne!(cloned.id, remake.id);
        assert_eq!(cloned.stage, TaskStage::Draft);
        assert_eq!(cloned.remake_of.as_deref(), Some(remake.id.as_str()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrency_limit_clamps_and_persists() {
        let dir = std::env::temp_dir().join(format!(
            "lumireel-queue-concurrency-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut state = QueueState::default();
        assert_eq!(state.effective_max_concurrency(), 1);

        state.set_max_concurrency(0);
        assert_eq!(state.effective_max_concurrency(), MIN_CONCURRENCY);

        state.set_max_concurrency(99);
        assert_eq!(state.effective_max_concurrency(), MAX_CONCURRENCY);

        state.set_max_concurrency(3);
        state.save(&dir).unwrap();

        let loaded = QueueState::load(&dir);
        assert_eq!(loaded.effective_max_concurrency(), 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_agent_override_patches_clones_and_resets_to_default() {
        let mut state = QueueState::default();
        let task = state.add_proposal(TaskProposal {
            title: "测试 Agent 选择".into(),
            agent: Some("claude".into()),
            ..Default::default()
        });
        assert_eq!(task.agent.as_deref(), Some("claude"));

        // Clone preserves the explicit agent override
        let cloned = state.clone_for_remake(&task.id).unwrap();
        assert_eq!(cloned.agent.as_deref(), Some("claude"));

        // Patch updates the agent override
        assert!(state.apply_patch(&task.id, &serde_json::json!({ "agent": "agy" })));
        assert_eq!(state.get(&task.id).unwrap().agent.as_deref(), Some("agy"));

        // Patch with null resets to None (follow Task Studio default)
        assert!(state.apply_patch(&task.id, &serde_json::json!({ "agent": null })));
        assert_eq!(state.get(&task.id).unwrap().agent, None);
    }

    #[test]
    fn move_to_draft_accepts_active_and_blocked_tasks_but_not_completed() {
        let mut state = QueueState::default();
        let task = state.add_proposal(TaskProposal {
            title: "运行中移出队列测试".into(),
            ..Default::default()
        });
        {
            let entry = state.get_mut(&task.id).unwrap();
            entry.stage = TaskStage::Producing;
            entry.progress = 35;
            entry.status_text = "制作中".into();
        }
        assert!(state.move_to_draft(&task.id));
        let entry = state.get(&task.id).unwrap();
        assert_eq!(entry.stage, TaskStage::Draft);
        assert_eq!(entry.progress, 0);
        assert!(entry.status_text.is_empty());

        state.get_mut(&task.id).unwrap().stage = TaskStage::Blocked;
        assert!(state.move_to_draft(&task.id));
        assert_eq!(state.get(&task.id).unwrap().stage, TaskStage::Draft);

        state.get_mut(&task.id).unwrap().stage = TaskStage::Completed;
        assert!(!state.move_to_draft(&task.id));
    }

    #[test]
    fn pinning_agent_keeps_queued_and_active_tasks_on_original_agent_when_planner_switches() {
        let dir = std::env::temp_dir().join(format!(
            "lumireel-queue-pin-agent-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let saved_proj = crate::library::create_project(&dir, "saved-proj", false).unwrap();
        crate::library::save_agent(&saved_proj.path, "claude").unwrap();

        let mut state = QueueState::default();
        let draft = state.add_proposal(TaskProposal {
            title: "仍在候选池".into(),
            ..Default::default()
        });
        let producing = state.add_proposal(TaskProposal {
            title: "正在制作的视频".into(),
            ..Default::default()
        });
        let paused_with_saved = state.add_proposal(TaskProposal {
            title: "已有项目目录的暂停任务".into(),
            ..Default::default()
        });
        let completed = state.add_proposal(TaskProposal {
            title: "已完成任务".into(),
            ..Default::default()
        });

        state.get_mut(&producing.id).unwrap().stage = TaskStage::Producing;
        {
            let entry = state.get_mut(&paused_with_saved.id).unwrap();
            entry.stage = TaskStage::Paused;
            entry.project_dir = Some(saved_proj.path.clone());
        }
        state.get_mut(&completed.id).unwrap().stage = TaskStage::Completed;

        // Switching planner from `codex` -> `agy` pins all non-draft, non-completed tasks first.
        let count = state.pin_active_queue_agents("codex");
        assert_eq!(count, 2);
        assert_eq!(state.get(&producing.id).unwrap().agent.as_deref(), Some("codex"));
        assert_eq!(
            state.get(&paused_with_saved.id).unwrap().agent.as_deref(),
            Some("claude")
        );
        // Draft stays unpinned (follows new default), Completed stays untouched.
        assert_eq!(state.get(&draft.id).unwrap().agent, None);
        assert_eq!(state.get(&completed.id).unwrap().agent, None);

        // Next stage (e.g. CoverGenerating) after planner switched to `agy` still resolves `codex`.
        let (cover_agent, newly_pinned) =
            state.pin_agent_for_dir(&producing.id, None, "agy", true);
        assert_eq!(cover_agent, "codex");
        assert!(!newly_pinned);

        // Enqueuing a Draft task under `agy` pins `agy`, even if it previously had a project dir
        // whose `.reel/agent` was `claude` and the user explicitly reset `agent` to `None`.
        state.get_mut(&draft.id).unwrap().project_dir = Some(saved_proj.path.clone());
        let (draft_agent, draft_pinned) =
            state.pin_agent_for_dir(&draft.id, None, "agy", false);
        assert_eq!(draft_agent, "agy");
        assert!(draft_pinned);
        assert_eq!(state.get(&draft.id).unwrap().agent.as_deref(), Some("agy"));

        let _ = fs::remove_dir_all(&dir);
    }
}
