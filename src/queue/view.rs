//! Task Studio (`QueuePanel`): displays installed `lumireel-video` skill info, hosts the
//! embedded planner Agent terminal, lets the user triage proposed tasks into the work queue,
//! drives the automated pipeline (produce → export → smart 9:16 & 16:9 cover → upload draft),
//! and sends native OS + in-app toast notifications when anything blocks.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use anyhow::{Result, anyhow, bail};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _,
    WindowExt as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    group_box::{GroupBox, GroupBoxVariants as _},
    h_flex,
    input::{Input, InputState, Textarea, TextareaState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    resizable::{ResizableState, h_resizable, resizable_panel},
    scroll::ScrollableElement as _,
    switch::Switch,
    tag::Tag,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use serde_json::{Value, json};

use crate::{
    agent::PRESETS,
    config::Services,
    history, library,
    notify::{self, NotifyKind},
    queue::{
        BlockInfo, DuplicateMatch, MAX_CONCURRENCY, MIN_CONCURRENCY, PublishPlatform, QueueState,
        TaskProposal, TaskStage, VideoTask, ensure_planner_workspace, now_secs,
        runner::{self, build_term_spec, worker_launch_command},
    },
    server::{RenderOptions, ServerHandle},
    session_history::{SessionHistoryEvent, SessionHistoryView},
    skills::SkillInventory,
    terminal::{AgentStatus, TermSession, TerminalEvent, TerminalView},
    ui::dialog_footer,
};

/// Snapshot of a project's live queue status, shown on the Editor's left project list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectQueueStatus {
    pub task_id: String,
    pub stage: TaskStage,
    pub progress: u8,
    pub label: String,
    pub detail: String,
}

/// Events emitted from `QueuePanel` up to `LumiReel`.
pub enum QueuePanelEvent {
    /// Switch back to Editor view and select the project at this path.
    OpenProject(PathBuf),
    /// A new project was created by the queue runner; refresh the project list.
    ProjectsChanged,
    /// User toggled default draft-upload platforms; persist in app config.
    DefaultPlatformsChanged(Vec<PublishPlatform>),
}

impl EventEmitter<QueuePanelEvent> for QueuePanel {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RightTab {
    Candidates,
    Queue,
}

/// Active worker terminal owned by a task during `Producing`, `CoverGenerating`, or `Uploading`.
struct WorkerSession {
    view: Entity<TerminalView>,
    agent_command: String,
    last_status: Option<AgentStatus>,
    _submit_task: Option<Task<()>>,
}

pub struct QueuePanel {
    library_dir: PathBuf,
    server: ServerHandle,
    services: Services,
    inventory: SkillInventory,
    skills_expanded: bool,
    wechat_copied: bool,
    _copy_reset: Option<Task<()>>,

    state: QueueState,
    default_publish_platforms: Vec<PublishPlatform>,
    right_tab: RightTab,
    selected_drafts: HashSet<String>,

    /// Default agent command for planner & worker terminals.
    agent_command: String,
    planner_dir: Option<PathBuf>,
    planner_terminal: Option<Entity<TerminalView>>,
    planner_error: Option<String>,
    planner_history_open: bool,
    planner_history: Entity<SessionHistoryView>,
    _planner_handoff_submit: Option<Task<()>>,

    /// Live worker terminals keyed by task id.
    workers: HashMap<String, WorkerSession>,
    /// When `Some(task_id)`, the left terminal pane shows that task's worker terminal instead of
    /// the planner terminal.
    viewing_worker: Option<String>,
    /// Active background export/cover async tasks keyed by task id (cancelled if dropped).
    stage_tasks: HashMap<String, Task<()>>,
    /// Task currently holding the shared renderer (`server.render`), plus FIFO waiters.
    active_export: Option<String>,
    pending_exports: VecDeque<String>,
    /// Task currently holding `ego-browser` for draft upload, plus FIFO waiters.
    active_upload: Option<String>,
    pending_uploads: VecDeque<String>,
    /// Re-entrancy guard while filling concurrent queue slots.
    dispatching: bool,

    columns: Entity<ResizableState>,
    /// True while the user is currently viewing Task Studio (used for OS notification suppression).
    visible: bool,
    error: Option<String>,
}

impl QueuePanel {
    pub fn new(
        library_dir: PathBuf,
        server: ServerHandle,
        services: Services,
        agent_command: String,
        default_publish_platforms: Vec<PublishPlatform>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let inventory = SkillInventory::scan(&services);
        let state = QueueState::load(&library_dir);
        let has_queue_items = state.tasks.iter().any(|t| !t.stage.is_draft());
        let right_tab = if has_queue_items {
            RightTab::Queue
        } else {
            RightTab::Candidates
        };
        let columns = cx.new(|_| ResizableState::default());
        let planner_history = cx.new(|cx| SessionHistoryView::new(window, cx));
        cx.subscribe_in(
            &planner_history,
            window,
            |this, _, event: &SessionHistoryEvent, window, cx| match event {
                SessionHistoryEvent::Resume(session) => {
                    this.planner_history_open = false;
                    this.resume_planner_session(session, window, cx);
                    cx.notify();
                }
                SessionHistoryEvent::StartWithHandoff(session, seed) => {
                    this.planner_history_open = false;
                    this.start_planner_with_handoff(session, seed, window, cx);
                    cx.notify();
                }
                SessionHistoryEvent::Close => {
                    this.planner_history_open = false;
                    this.focus_terminal(window, cx);
                    cx.notify();
                }
                SessionHistoryEvent::DialogOpening => {}
            },
        )
        .detach();

        let mut panel = Self {
            library_dir,
            server,
            services,
            inventory,
            skills_expanded: false,
            wechat_copied: false,
            _copy_reset: None,
            state,
            default_publish_platforms,
            right_tab,
            selected_drafts: HashSet::new(),
            agent_command,
            planner_dir: None,
            planner_terminal: None,
            planner_error: None,
            planner_history_open: false,
            planner_history,
            _planner_handoff_submit: None,
            workers: HashMap::new(),
            viewing_worker: None,
            stage_tasks: HashMap::new(),
            active_export: None,
            pending_exports: VecDeque::new(),
            active_upload: None,
            pending_uploads: VecDeque::new(),
            dispatching: false,
            columns,
            visible: false,
            error: None,
        };
        panel.start_planner(window, cx);
        panel
    }

    pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = visible;
        if visible {
            if self.planner_terminal.is_none() {
                self.start_planner(window, cx);
            }
            self.focus_terminal(window, cx);
        }
        cx.notify();
    }

    pub fn set_services(&mut self, services: Services, cx: &mut Context<Self>) {
        self.services = services;
        self.inventory = SkillInventory::scan(&self.services);
        cx.notify();
    }

    pub fn sync_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.planner_history
            .update(cx, |v, cx| v.sync_locale(window, cx));
        cx.notify();
    }

    pub fn blocked_count(&self) -> usize {
        self.state.blocked_count()
    }

    pub fn active_count(&self) -> usize {
        self.state.queued_or_active_count()
    }

    /// Return the queue status associated with `project_dir`, preferring an active/blocked/queued
    /// task when multiple entries ever reference the same directory.
    pub fn status_for_project(&self, project_dir: &Path) -> Option<ProjectQueueStatus> {
        let matching: Vec<&VideoTask> = self
            .state
            .tasks
            .iter()
            .filter(|t| !t.stage.is_draft() && t.project_dir.as_deref() == Some(project_dir))
            .collect();
        let task = matching
            .iter()
            .rev()
            .find(|t| t.stage.is_active() || t.stage == TaskStage::Blocked)
            .or_else(|| {
                matching
                    .iter()
                    .rev()
                    .find(|t| matches!(t.stage, TaskStage::Queued | TaskStage::Failed | TaskStage::Paused))
            })
            .or_else(|| matching.last())
            .copied()?;
        let detail = if let Some(block) = &task.blocked {
            block.reason.clone()
        } else if !task.status_text.is_empty() {
            task.status_text.clone()
        } else {
            stage_status_text(task.stage)
        };
        Some(ProjectQueueStatus {
            task_id: task.id.clone(),
            stage: task.stage,
            progress: task.progress,
            label: stage_label(task.stage),
            detail,
        })
    }

    /// Switch the Task Studio view to the Queue tab (and open the task's worker terminal if live).
    pub fn reveal_project_task(
        &mut self,
        project_dir: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.right_tab = RightTab::Queue;
        if let Some(status) = self.status_for_project(project_dir)
            && self.workers.contains_key(&status.task_id)
        {
            self.planner_history_open = false;
            self.viewing_worker = Some(status.task_id);
            self.focus_terminal(window, cx);
        }
        cx.notify();
    }

    pub fn shutdown(&mut self) {
        self.planner_terminal = None;
        self.workers.clear();
        self.stage_tasks.clear();
        self.active_export = None;
        self.pending_exports.clear();
        self.active_upload = None;
        self.pending_uploads.clear();
        let _ = self.state.save(&self.library_dir);
    }

    fn save_state(&mut self) {
        if let Err(err) = self.state.save(&self.library_dir) {
            log::warn!("saving queue state: {err:#}");
            self.error = Some(format!("{err:#}"));
        }
    }

    fn refresh_skills(&mut self, cx: &mut Context<Self>) {
        self.inventory = SkillInventory::scan(&self.services);
        cx.notify();
    }

    fn copy_wechat_id(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string("_matrix".to_string()));
        self.wechat_copied = true;
        self._copy_reset = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(2))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.wechat_copied = false;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn start_planner(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cmd = self.agent_command.clone();
        self.start_planner_with(&cmd, window, cx);
    }

    fn start_planner_with(
        &mut self,
        command: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.planner_error = None;
        let dir = match ensure_planner_workspace(&self.library_dir) {
            Ok(dir) => dir,
            Err(err) => {
                self.planner_error = Some(format!("{err:#}"));
                cx.notify();
                return;
            }
        };
        self.planner_dir = Some(dir.clone());
        let spec = build_term_spec(&self.server, &dir, command, None);
        let session = match TermSession::spawn(spec) {
            Ok(session) => session,
            Err(err) => {
                self.planner_error = Some(format!("{err:#}"));
                cx.notify();
                return;
            }
        };
        let view = cx.new(|cx| TerminalView::new_for_agent(cx, session, command));
        cx.subscribe_in(
            &view,
            window,
            |this, _, event: &TerminalEvent, window, cx| match event {
                TerminalEvent::Exited(_) | TerminalEvent::StatusChanged { .. } => cx.notify(),
                TerminalEvent::RestartRequested => {
                    this.start_planner(window, cx);
                    this.focus_terminal(window, cx);
                }
            },
        )
        .detach();
        self.planner_terminal = Some(view);
        cx.notify();
    }

    fn toggle_planner_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.planner_history_open {
            self.planner_history_open = false;
            self.focus_terminal(window, cx);
        } else {
            let dir = match self.planner_dir.clone() {
                Some(dir) => dir,
                None => match ensure_planner_workspace(&self.library_dir) {
                    Ok(dir) => {
                        self.planner_dir = Some(dir.clone());
                        dir
                    }
                    Err(err) => {
                        self.planner_error = Some(format!("{err:#}"));
                        cx.notify();
                        return;
                    }
                },
            };
            self.planner_history
                .update(cx, |v, cx| v.open_for(&dir, window, cx));
            self.planner_history_open = true;
        }
        cx.notify();
    }

    fn update_agent_command(&mut self, command: String) {
        if self.agent_command == command {
            return;
        }
        if self.state.pin_active_queue_agents(&self.agent_command) > 0 {
            self.save_state();
        }
        self.agent_command = command;
    }

    fn resume_planner_session(
        &mut self,
        session: &history::Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let base = history::agent_base(&self.agent_command, session.agent);
        self.update_agent_command(base.clone());
        let command = history::resume_command(&base, session);
        self.start_planner_with(&command, window, cx);
        self.focus_terminal(window, cx);
    }

    fn start_planner_with_handoff(
        &mut self,
        session: &history::Session,
        seed: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dir = match ensure_planner_workspace(&self.library_dir) {
            Ok(dir) => dir,
            Err(err) => {
                self.planner_error = Some(format!("{err:#}"));
                cx.notify();
                return;
            }
        };
        let base = history::agent_base(&self.agent_command, session.agent);
        self.update_agent_command(base.clone());
        let _ = std::fs::write(dir.join("handoff.md"), seed);
        let prompt = "请阅读 handoff.md，承接上次策划会话的上下文继续。";
        let (launch_cmd, needs_pty_submit) = worker_launch_command(&base, prompt);
        self.start_planner_with(&launch_cmd, window, cx);
        if needs_pty_submit
            && let Some(view) = self.planner_terminal.clone()
        {
            let text = prompt.to_string();
            self._planner_handoff_submit = Some(cx.spawn(async move |_, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(2500))
                    .await;
                let _ = view.update(cx, |view, cx| {
                    if view.exit_status().is_none() {
                        view.submit_text(&text, cx);
                    }
                });
            }));
        }
        self.focus_terminal(window, cx);
    }

    fn set_agent_command(&mut self, command: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_command == command {
            return;
        }
        self.update_agent_command(command);
        self.start_planner(window, cx);
        self.focus_terminal(window, cx);
    }

    fn focus_terminal(&self, window: &mut Window, cx: &mut Context<Self>) {
        let view = self
            .viewing_worker
            .as_ref()
            .and_then(|id| self.workers.get(id).map(|w| w.view.clone()))
            .or_else(|| self.planner_terminal.clone());
        if let Some(view) = view {
            let focus = view.read(cx).focus_handle().clone();
            focus.focus(window, cx);
        }
    }

    fn paste_into_planner(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.viewing_worker = None;
        self.planner_history_open = false;
        if let Some(view) = &self.planner_terminal {
            view.read(cx).insert_text(text);
            let focus = view.read(cx).focus_handle().clone();
            focus.focus(window, cx);
        }
        cx.notify();
    }

    /// Hand a skill source directory or `.zip` archive to the Planner Agent terminal so the agent
    /// can read its README.md and install every skill inside it into the local agent skill folders.
    pub fn install_skill_source_via_agent(
        &mut self,
        source_path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.viewing_worker = None;
        self.planner_history_open = false;
        let prompt = if source_path.is_dir() {
            format!(
                "请帮我安装这个技能源码目录：{}\n请先查看其中的 README.md 和 skills/ 目录，按说明把所有技能安装并链接到本机对应的 Agent 技能目录（如 ~/.agents/skills、~/.claude/skills 等），完成后告诉我安装结果。",
                source_path.display()
            )
        } else {
            format!(
                "请帮我安装这个技能源码压缩包：{}\n请先解压查看其中的 README.md 和 skills/ 目录，按说明把所有技能安装并链接到本机对应的 Agent 技能目录（如 ~/.agents/skills、~/.claude/skills 等），完成后告诉我安装结果。",
                source_path.display()
            )
        };
        let fresh = self.planner_terminal.is_none();
        if fresh {
            let (launch_cmd, needs_pty_submit) =
                worker_launch_command(&self.agent_command, &prompt);
            self.start_planner_with(&launch_cmd, window, cx);
            if needs_pty_submit
                && let Some(view) = self.planner_terminal.clone()
            {
                let text = prompt.clone();
                self._planner_handoff_submit = Some(cx.spawn(async move |_, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(2500))
                        .await;
                    let _ = view.update(cx, |v, cx| {
                        if v.exit_status().is_none() {
                            v.submit_text(&text, cx);
                        }
                    });
                }));
            }
            self.focus_terminal(window, cx);
        } else if let Some(view) = self.planner_terminal.clone() {
            view.update(cx, |v, cx| v.submit_text(&prompt, cx));
            self.focus_terminal(window, cx);
        }
        cx.notify();
    }

    // --- Control API (`reel queue` / `reel task`) ---------------------------

    /// Handle a JSON request from `POST /__ctl/queue` on the UI thread.
    pub fn serve(
        &mut self,
        op: &Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Value> {
        let action = op.get("op").and_then(Value::as_str).unwrap_or_default();
        match action {
            "list" => {
                let existing_projects: Vec<String> = library::list_projects(&self.library_dir)
                    .into_iter()
                    .map(|p| p.name)
                    .collect();
                Ok(json!({
                    "running": self.state.running,
                    "default_publish_platforms": self.default_publish_platforms,
                    "existing_projects": existing_projects,
                    "tasks": self.state.tasks,
                }))
            }
            "propose" => {
                let items = op
                    .get("tasks")
                    .and_then(Value::as_array)
                    .ok_or_else(|| anyhow!("propose expects a `tasks` array"))?;
                let force = op.get("force").and_then(Value::as_bool).unwrap_or(false);
                let mut added = Vec::new();
                let mut skipped = Vec::new();
                for item in items {
                    let proposal: TaskProposal = serde_json::from_value(item.clone())
                        .map_err(|e| anyhow!("invalid task proposal: {e}"))?;
                    if proposal.title.trim().is_empty() {
                        bail!("each proposed task needs a non-empty `title`");
                    }
                    let title = proposal.title.trim().to_string();
                    match self.state.propose_checked(
                        &self.library_dir,
                        proposal,
                        &self.default_publish_platforms,
                        force,
                    ) {
                        Ok(task) => added.push(task),
                        Err(dup) => skipped.push(json!({
                            "title": title,
                            "match": dup,
                            "hint": "已存在同名任务或项目目录；如需重做/续做，请设置 allow_duplicate: true 或传 --force",
                        })),
                    }
                }
                if !added.is_empty() {
                    self.save_state();
                    if self.state.active_count() == 0 {
                        self.right_tab = RightTab::Candidates;
                    }
                    cx.notify();
                }
                Ok(json!({ "added": added, "skipped": skipped }))
            }
            "update" => {
                let id = op
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("update requires `id`"))?;
                let patch = op
                    .get("patch")
                    .ok_or_else(|| anyhow!("update requires `patch`"))?;
                if !self.state.apply_patch(id, patch) {
                    bail!("unknown task {id}");
                }
                self.save_state();
                cx.notify();
                Ok(json!({ "task": self.state.get(id) }))
            }
            "enqueue" => {
                let ids = op
                    .get("ids")
                    .and_then(Value::as_array)
                    .ok_or_else(|| anyhow!("enqueue requires `ids`"))?;
                let mut enqueued = Vec::new();
                for id in ids.iter().filter_map(Value::as_str) {
                    if self.enqueue_one(id) {
                        self.selected_drafts.remove(id);
                        enqueued.push(id.to_string());
                    }
                }
                self.save_state();
                self.dispatch_next(window, cx);
                cx.notify();
                Ok(json!({ "enqueued": enqueued }))
            }
            "delete" => {
                let id = op
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("delete requires `id`"))?;
                self.delete_task(id, window, cx);
                Ok(json!({ "deleted": id }))
            }
            "task_progress" => {
                let id = op
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("task_progress requires `id`"))?;
                let step = op.get("step").and_then(Value::as_str);
                let pct = op.get("percent").and_then(Value::as_u64).map(|n| n.min(100) as u8);
                let Some(task) = self.state.get_mut(id) else {
                    bail!("unknown task {id}");
                };
                if let Some(step) = step {
                    task.status_text = step.to_string();
                }
                if let Some(p) = pct {
                    task.progress = map_stage_progress(task.stage, p);
                }
                task.touch();
                self.save_state();
                cx.notify();
                Ok(json!({ "ok": true }))
            }
            "task_done" => {
                let id = op
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("task_done requires `id`"))?
                    .to_string();
                let stage_hint = op.get("stage").and_then(Value::as_str);
                let platform = op
                    .get("platform")
                    .and_then(Value::as_str)
                    .and_then(PublishPlatform::from_str_loose);
                let message = op.get("message").and_then(Value::as_str).map(str::to_string);
                self.handle_task_done(&id, stage_hint, platform, message, window, cx)?;
                Ok(json!({ "ok": true, "task": self.state.get(&id) }))
            }
            "task_block" => {
                let id = op
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("task_block requires `id`"))?
                    .to_string();
                let kind = op
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("confirm")
                    .to_string();
                let reason = op
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("需要人工介入")
                    .to_string();
                self.block_task(&id, kind, reason, window, cx);
                Ok(json!({ "ok": true }))
            }
            "task_fail" => {
                let id = op
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("task_fail requires `id`"))?
                    .to_string();
                let reason = op
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("任务执行失败")
                    .to_string();
                self.fail_task(&id, reason, window, cx);
                Ok(json!({ "ok": true }))
            }
            other => bail!("unknown queue op: {other}"),
        }
    }

    // --- Pipeline Orchestrator ----------------------------------------------

    fn toggle_running(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.running = !self.state.running;
        if self.state.running {
            self.dispatch_next(window, cx);
        }
        cx.notify();
    }

    fn set_max_concurrency(&mut self, limit: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.state.set_max_concurrency(limit);
        self.save_state();
        if self.state.running {
            self.dispatch_next(window, cx);
        }
        cx.notify();
    }

    fn dispatch_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.running || self.dispatching {
            return;
        }
        self.dispatching = true;
        let limit = self.state.effective_max_concurrency();
        while self.state.active_count() < limit {
            let Some(next_id) = self.state.next_queued().map(|t| t.id.clone()) else {
                break;
            };
            let next_stage = match self.state.get(&next_id) {
                Some(task) if task.project_dir.as_ref().is_some_and(|d| d.is_dir()) => {
                    task.failed_stage.unwrap_or(TaskStage::Producing)
                }
                Some(_) => TaskStage::Scaffolding,
                None => break,
            };
            self.start_stage(&next_id, next_stage, window, cx);
        }
        self.dispatching = false;
    }

    fn start_stage(
        &mut self,
        id: &str,
        stage: TaskStage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if stage != TaskStage::Completed {
            self.state
                .pin_agent_for_dir(id, None, &self.agent_command, true);
        }
        let Some(task) = self.state.get_mut(id) else {
            return;
        };
        task.stage = stage;
        task.blocked = None;
        task.last_error = None;
        task.failed_stage = None;
        task.progress = task.progress.max(stage.base_percent());
        task.status_text = stage_status_text(stage);
        task.touch();
        let snapshot = task.clone();
        self.save_state();
        cx.notify();

        match stage {
            TaskStage::Scaffolding => self.run_scaffolding(snapshot, window, cx),
            TaskStage::Producing => self.run_producing(snapshot, window, cx),
            TaskStage::Exporting => self.run_exporting(snapshot, window, cx),
            TaskStage::CoverGenerating => self.run_cover_generation(snapshot, window, cx),
            TaskStage::Uploading => self.run_uploading(snapshot, window, cx),
            TaskStage::Completed => {
                self.finish_task(&snapshot.id, window, cx);
            }
            _ => {}
        }
    }

    fn run_scaffolding(
        &mut self,
        task: VideoTask,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = match runner::scaffold_project(&self.library_dir, &task) {
            Ok(project) => project,
            Err(err) => {
                self.fail_task(&task.id, format!("{err:#}"), window, cx);
                return;
            }
        };
        if let Some(entry) = self.state.get_mut(&task.id) {
            entry.project_name = Some(project.name);
            entry.project_dir = Some(project.path);
            entry.progress = 10;
            entry.touch();
        }
        self.save_state();
        cx.emit(QueuePanelEvent::ProjectsChanged);
        self.start_stage(&task.id, TaskStage::Producing, window, cx);
    }

    fn run_producing(
        &mut self,
        task: VideoTask,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project_dir) = task.project_dir.clone() else {
            self.start_stage(&task.id, TaskStage::Scaffolding, window, cx);
            return;
        };
        if let Err(err) = runner::write_production_brief(&project_dir, &task) {
            self.fail_task(&task.id, format!("{err:#}"), window, cx);
            return;
        }
        let instruction = format!(
            "请阅读 .reel/task.md，使用 {} skill 制作视频，完成后运行 reel peek 检查并通过 `reel task done --stage producing` 上报完成。",
            task.skill
        );
        self.spawn_worker(
            &task.id,
            TaskStage::Producing,
            &project_dir,
            &instruction,
            window,
            cx,
        );
    }

    fn run_exporting(
        &mut self,
        task: VideoTask,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project_name) = task.project_name.clone() else {
            self.fail_task(&task.id, "项目尚未创建，无法导出".into(), window, cx);
            return;
        };
        // Drop production worker once we move to export.
        self.drop_worker(&task.id);

        // Serialize MP4 exports because `server.render` shares a single browser renderer and
        // progress counter. Other concurrent tasks keep producing or generating covers meantime.
        if let Some(holder) = self.active_export.as_deref()
            && holder != task.id
        {
            if !self.pending_exports.iter().any(|id| id == &task.id) {
                self.pending_exports.push_back(task.id.clone());
            }
            if let Some(entry) = self.state.get_mut(&task.id) {
                entry.status_text = t!("studio.status_waiting_export").to_string();
                entry.touch();
            }
            self.save_state();
            cx.notify();
            return;
        }

        self.pending_exports.retain(|id| id != &task.id);
        self.active_export = Some(task.id.clone());

        let options = RenderOptions {
            fps: 30.0,
            out: None,
            aspect: task.render_aspect(),
            crop: false,
        };
        let server = self.server.clone();
        let render_server = server.clone();
        let render_project = project_name.clone();
        let (done_tx, done_rx) = flume::bounded(1);
        std::thread::spawn(move || {
            let _ = done_tx.send(render_server.render(&render_project, &options));
        });
        let task_id = task.id.clone();
        let task_id_key = task_id.clone();
        let stage_task = cx.spawn_in(window, async move |this, cx| {
            let result = loop {
                if let Ok(result) = done_rx.try_recv() {
                    break result;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let progress = server.render_progress(&project_name);
                let alive = this.update(cx, |this, cx| {
                    if let Some(entry) = this.state.get_mut(&task_id)
                        && entry.stage == TaskStage::Exporting
                        && let Some((written, expected)) = progress
                        && expected > 0
                    {
                        let pct = (written * 100 / expected).min(100) as u8;
                        entry.progress = map_stage_progress(TaskStage::Exporting, pct);
                        entry.status_text = t!(
                            "studio.export_frames",
                            written = written,
                            expected = expected
                        )
                        .to_string();
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.stage_tasks.remove(&task_id);
                if this.active_export.as_deref() == Some(task_id.as_str()) {
                    this.active_export = None;
                }
                match result {
                    Ok(done) => {
                        let next = if let Some(entry) = this.state.get_mut(&task_id) {
                            entry.outputs.mp4_path = Some(done.file);
                            entry.progress = 80;
                            entry.touch();
                            Some(TaskStage::Exporting.next_stage(entry))
                        } else {
                            None
                        };
                        this.save_state();
                        if let Some(next) = next {
                            this.start_stage(&task_id, next, window, cx);
                        }
                    }
                    Err(err) => {
                        this.fail_task(&task_id, format!("{err:#}"), window, cx);
                    }
                }
                this.pump_pending_exports(window, cx);
            });
        });
        self.stage_tasks.insert(task_id_key, stage_task);
    }

    fn run_cover_generation(
        &mut self,
        task: VideoTask,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project_dir) = task.project_dir.clone() else {
            self.fail_task(&task.id, "项目路径缺失，无法生成封面".into(), window, cx);
            return;
        };
        let has_image_service = !self.services.image.url.trim().is_empty();
        if let Err(err) = runner::write_cover_brief(&project_dir, &task, has_image_service) {
            self.fail_task(&task.id, format!("{err:#}"), window, cx);
            return;
        }
        let instruction = "请阅读 .reel/cover_task.md，为当前视频生成封面（9:16 竖版和 16:9 横版），注意要全部显示：所有标题文字与核心主体必须完整落在画面安全区域内，四周留白充足、绝不超出或被裁切；生成后请亲自看图验收确认美观无错字，再执行 `reel task done --stage cover` 上报完成。";
        self.spawn_worker(
            &task.id,
            TaskStage::CoverGenerating,
            &project_dir,
            instruction,
            window,
            cx,
        );
    }

    fn finalize_cover_and_advance(
        &mut self,
        id: &str,
        message: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(task) = self.state.get(id).cloned() else {
            return;
        };
        let Some(project_dir) = task.project_dir.clone() else {
            let next = TaskStage::CoverGenerating.next_stage(&task);
            if next == TaskStage::Completed {
                self.finish_task(id, window, cx);
            } else {
                self.start_stage(id, next, window, cx);
            }
            return;
        };
        let mp4_path = task.outputs.mp4_path.clone().unwrap_or_else(|| {
            project_dir.join(format!(
                "{}.mp4",
                task.project_name.as_deref().unwrap_or("video")
            ))
        });

        let (done_tx, done_rx) = flume::bounded(1);
        std::thread::spawn(move || {
            let _ = done_tx.send(runner::collect_generated_covers(&project_dir, &mp4_path));
        });
        let task_id = id.to_string();
        let task_id_key = task_id.clone();
        let stage_task = cx.spawn_in(window, async move |this, cx| {
            let result = done_rx.recv_async().await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.stage_tasks.remove(&task_id);
                match result {
                    Ok(Ok(covers)) => {
                        let next = if let Some(entry) = this.state.get_mut(&task_id) {
                            entry.outputs.cover_vertical = Some(covers.vertical_9x16);
                            entry.outputs.cover_horizontal = Some(covers.horizontal_16x9);
                            entry.progress = 88;
                            entry.status_text = message
                                .clone()
                                .unwrap_or_else(|| t!("studio.cover_done").to_string());
                            entry.blocked = None;
                            entry.touch();
                            Some(TaskStage::CoverGenerating.next_stage(entry))
                        } else {
                            None
                        };
                        this.save_state();
                        if let Some(next) = next {
                            if next == TaskStage::Completed {
                                this.finish_task(&task_id, window, cx);
                            } else {
                                this.start_stage(&task_id, next, window, cx);
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        this.fail_task(&task_id, format!("{err:#}"), window, cx);
                    }
                    Err(_) => {}
                }
            });
        });
        self.stage_tasks.insert(task_id_key, stage_task);
    }

    fn run_uploading(
        &mut self,
        task: VideoTask,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project_dir) = task.project_dir.clone() else {
            self.fail_task(&task.id, "项目路径缺失，无法上传草稿".into(), window, cx);
            return;
        };
        let has_pending_platforms = task
            .publish_platforms
            .iter()
            .any(|p| !task.outputs.uploaded_drafts.contains(p));
        if !task.should_upload_draft() || !has_pending_platforms {
            self.finish_task(&task.id, window, cx);
            return;
        }
        // Serialize browser uploads so concurrent tasks never contend over the shared `ego-browser`.
        if let Some(holder) = self.active_upload.as_deref()
            && holder != task.id
        {
            if !self.pending_uploads.iter().any(|id| id == &task.id) {
                self.pending_uploads.push_back(task.id.clone());
            }
            if let Some(entry) = self.state.get_mut(&task.id) {
                entry.status_text = t!("studio.status_waiting_upload").to_string();
                entry.touch();
            }
            self.save_state();
            cx.notify();
            return;
        }
        self.pending_uploads.retain(|id| id != &task.id);
        self.active_upload = Some(task.id.clone());

        if let Err(err) = runner::write_upload_brief(&project_dir, &task) {
            self.fail_task(&task.id, format!("{err:#}"), window, cx);
            return;
        }
        let instruction = "请阅读 .reel/upload_task.md，使用 lumireel-publish 与 ego-browser 将视频、文案和对应比例封面上传并**仅保存草稿（严禁自动发布）**；遇到扫码或验证立即执行 `reel task block`；全部保存草稿后执行 `reel task done --stage uploading`。";
        self.spawn_worker(
            &task.id,
            TaskStage::Uploading,
            &project_dir,
            instruction,
            window,
            cx,
        );
    }

    fn pump_pending_exports(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_export.is_some() {
            return;
        }
        while let Some(next_id) = self.pending_exports.pop_front() {
            let Some(task) = self.state.get(&next_id).cloned() else {
                continue;
            };
            if task.stage != TaskStage::Exporting {
                continue;
            }
            if let Some(entry) = self.state.get_mut(&next_id) {
                entry.status_text = stage_status_text(TaskStage::Exporting);
                entry.touch();
            }
            self.run_exporting(task, window, cx);
            break;
        }
    }

    fn pump_pending_uploads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_upload.is_some() {
            return;
        }
        while let Some(next_id) = self.pending_uploads.pop_front() {
            let Some(task) = self.state.get(&next_id).cloned() else {
                continue;
            };
            if task.stage != TaskStage::Uploading {
                continue;
            }
            if let Some(entry) = self.state.get_mut(&next_id) {
                entry.status_text = stage_status_text(TaskStage::Uploading);
                entry.touch();
            }
            self.run_uploading(task, window, cx);
            break;
        }
    }

    fn release_export_slot(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_exports.retain(|item| item != id);
        if self.active_export.as_deref() == Some(id) {
            self.active_export = None;
            self.pump_pending_exports(window, cx);
        }
    }

    fn release_upload_slot(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_uploads.retain(|item| item != id);
        if self.active_upload.as_deref() == Some(id) {
            self.active_upload = None;
            self.pump_pending_uploads(window, cx);
        }
    }

    fn release_task_resources(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.drop_worker(id);
        self.stage_tasks.remove(id);
        self.release_export_slot(id, window, cx);
        self.release_upload_slot(id, window, cx);
    }

    fn spawn_worker(
        &mut self,
        task_id: &str,
        stage: TaskStage,
        project_dir: &PathBuf,
        instruction: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drop_worker(task_id);
        let (agent_cmd, pinned) = self.state.pin_agent_for_dir(
            task_id,
            Some(project_dir.as_path()),
            &self.agent_command,
            true,
        );
        if pinned {
            self.save_state();
        }
        if library::saved_agent(project_dir).as_deref() != Some(agent_cmd.as_str()) {
            let _ = library::save_agent(project_dir, &agent_cmd);
        }
        let (launch_cmd, needs_pty_submit) = worker_launch_command(&agent_cmd, instruction);
        let spec = build_term_spec(&self.server, project_dir, &launch_cmd, Some(task_id));
        let session = match TermSession::spawn(spec) {
            Ok(session) => session,
            Err(err) => {
                self.fail_task(task_id, format!("{err:#}"), window, cx);
                return;
            }
        };
        let view = cx.new(|cx| TerminalView::new_for_agent(cx, session, agent_cmd.clone()));

        let id_for_sub = task_id.to_string();
        cx.subscribe_in(
            &view,
            window,
            move |this, _, event: &TerminalEvent, window, cx| {
                this.on_worker_event(&id_for_sub, stage, event, window, cx);
            },
        )
        .detach();

        let submit_task = if needs_pty_submit {
            let view_for_submit = view.clone();
            let text = instruction.to_string();
            Some(cx.spawn(async move |_, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(2500))
                    .await;
                let _ = view_for_submit.update(cx, |view, cx| {
                    if view.exit_status().is_none() {
                        view.submit_text(&text, cx);
                    }
                });
            }))
        } else {
            None
        };

        self.workers.insert(
            task_id.to_string(),
            WorkerSession {
                view,
                agent_command: agent_cmd,
                last_status: None,
                _submit_task: submit_task,
            },
        );
        cx.notify();
    }

    /// Observe `syro`-style terminal status / stall / exit signals for a running worker.
    fn on_worker_event(
        &mut self,
        task_id: &str,
        stage: TaskStage,
        event: &TerminalEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let still_in_stage = self
            .state
            .get(task_id)
            .is_some_and(|t| t.stage == stage);
        if !still_in_stage {
            return;
        }
        match event {
            TerminalEvent::StatusChanged { status, stalled } => {
                let prev = self.workers.get(task_id).and_then(|w| w.last_status);
                if let Some(worker) = self.workers.get_mut(task_id) {
                    worker.last_status = *status;
                }
                if *stalled {
                    self.block_task(
                        task_id,
                        "stalled".into(),
                        t!("studio.block_stalled").to_string(),
                        window,
                        cx,
                    );
                } else if *status == Some(AgentStatus::Permission)
                    && prev != Some(AgentStatus::Permission)
                {
                    self.block_task(
                        task_id,
                        "permission".into(),
                        t!("studio.block_permission").to_string(),
                        window,
                        cx,
                    );
                } else if *status == Some(AgentStatus::Idle)
                    && prev == Some(AgentStatus::Working)
                {
                    self.block_task(
                        task_id,
                        "agent_idle".into(),
                        t!("studio.block_idle").to_string(),
                        window,
                        cx,
                    );
                }
            }
            TerminalEvent::Exited(exit) => {
                if !exit.success() {
                    let code = exit
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".to_string());
                    self.fail_task(
                        task_id,
                        t!("studio.agent_exited_error", code = code).to_string(),
                        window,
                        cx,
                    );
                } else {
                    self.block_task(
                        task_id,
                        "agent_idle".into(),
                        t!("studio.block_exited").to_string(),
                        window,
                        cx,
                    );
                }
            }
            TerminalEvent::RestartRequested => {}
        }
    }

    fn handle_task_done(
        &mut self,
        id: &str,
        stage_hint: Option<&str>,
        platform: Option<PublishPlatform>,
        message: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(task) = self.state.get_mut(id) else {
            bail!("unknown task {id}");
        };
        let current = match task.stage {
            TaskStage::Blocked => task
                .blocked
                .as_ref()
                .map(|b| b.stage)
                .unwrap_or(TaskStage::Producing),
            other => other,
        };
        if let Some(p) = platform {
            if !task.outputs.uploaded_drafts.contains(&p) {
                task.outputs.uploaded_drafts.push(p);
            }
            let total = task.publish_platforms.len().max(1);
            let done = task.outputs.uploaded_drafts.len();
            task.progress = map_stage_progress(TaskStage::Uploading, (done * 100 / total).min(100) as u8);
            task.status_text = message.unwrap_or_else(|| {
                t!(
                    "studio.draft_saved_progress",
                    done = done,
                    total = total
                )
                .to_string()
            });
            task.blocked = None;
            task.touch();
            let all_saved = task
                .publish_platforms
                .iter()
                .all(|req| task.outputs.uploaded_drafts.contains(req));
            self.save_state();
            if all_saved {
                self.drop_worker(id);
                self.finish_task(id, window, cx);
            } else {
                cx.notify();
            }
            return Ok(());
        }

        let completed_stage = match stage_hint {
            Some("producing") => TaskStage::Producing,
            Some("cover") | Some("cover_generating") => TaskStage::CoverGenerating,
            Some("uploading") => TaskStage::Uploading,
            _ => current,
        };
        if completed_stage == TaskStage::CoverGenerating {
            task.blocked = None;
            task.touch();
            self.save_state();
            self.drop_worker(id);
            self.finalize_cover_and_advance(id, message, window, cx);
            return Ok(());
        }
        if let Some(msg) = message {
            task.status_text = msg;
        }
        task.blocked = None;
        let next = completed_stage.next_stage(task);
        task.touch();
        self.save_state();
        self.drop_worker(id);

        if next == TaskStage::Completed {
            self.finish_task(id, window, cx);
        } else {
            self.start_stage(id, next, window, cx);
        }
        Ok(())
    }

    fn block_task(
        &mut self,
        id: &str,
        kind: String,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(task) = self.state.get_mut(id) else {
            return;
        };
        let stage = match task.stage {
            TaskStage::Blocked => task
                .blocked
                .as_ref()
                .map(|b| b.stage)
                .unwrap_or(TaskStage::Producing),
            s => s,
        };
        let already_same = task.stage == TaskStage::Blocked
            && task
                .blocked
                .as_ref()
                .is_some_and(|b| b.kind == kind && b.reason == reason);
        task.stage = TaskStage::Blocked;
        task.status_text = reason.clone();
        task.blocked = Some(BlockInfo {
            stage,
            kind,
            reason: reason.clone(),
            since_secs: now_secs(),
        });
        task.touch();
        let title_name = task.title.clone();
        self.save_state();

        if !already_same {
            notify::notify_task(
                id,
                NotifyKind::Blocked,
                t!("studio.notify_blocked_title", title = title_name).to_string(),
                reason,
                self.visible,
                Some(window),
                cx,
            );
        }
        cx.notify();
    }

    fn fail_task(
        &mut self,
        id: &str,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.release_task_resources(id, window, cx);
        let Some(task) = self.state.get_mut(id) else {
            return;
        };
        let failed_stage = match task.stage {
            TaskStage::Blocked => task.blocked.as_ref().map(|b| b.stage),
            s if s.is_active() => Some(s),
            _ => task.failed_stage,
        };
        task.failed_stage = failed_stage;
        task.stage = TaskStage::Failed;
        task.blocked = None;
        task.last_error = Some(reason.clone());
        task.status_text = reason.clone();
        task.touch();
        let title_name = task.title.clone();
        self.save_state();

        notify::notify_task(
            id,
            NotifyKind::Failed,
            t!("studio.notify_failed_title", title = title_name).to_string(),
            reason,
            self.visible,
            Some(window),
            cx,
        );
        self.dispatch_next(window, cx);
        cx.notify();
    }

    fn finish_task(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.release_task_resources(id, window, cx);
        let Some(task) = self.state.get_mut(id) else {
            return;
        };
        task.stage = TaskStage::Completed;
        task.progress = 100;
        task.blocked = None;
        task.last_error = None;
        task.status_text = t!("studio.stage_completed").to_string();
        task.touch();
        let title_name = task.title.clone();
        self.save_state();

        notify::notify_task(
            id,
            NotifyKind::Completed,
            t!("studio.notify_done_title").to_string(),
            t!("studio.notify_done_body", title = title_name).to_string(),
            self.visible,
            Some(window),
            cx,
        );
        self.dispatch_next(window, cx);
        cx.notify();
    }

    fn drop_worker(&mut self, id: &str) {
        self.workers.remove(id);
        if self.viewing_worker.as_deref() == Some(id) {
            self.viewing_worker = None;
        }
    }

    /// Resume a blocked, failed, or paused task from its interrupted stage.
    fn resume_task(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(task) = self.state.get(id).cloned() else {
            return;
        };
        match task.stage {
            TaskStage::Blocked => {
                let stage = task
                    .blocked
                    .as_ref()
                    .map(|b| b.stage)
                    .unwrap_or(TaskStage::Producing);
                if self.workers.contains_key(id) {
                    // Existing live terminal: clear blocked state and let the user/agent continue.
                    if let Some(entry) = self.state.get_mut(id) {
                        entry.stage = stage;
                        entry.blocked = None;
                        entry.status_text = stage_status_text(stage);
                        entry.touch();
                    }
                    self.save_state();
                    self.viewing_worker = Some(id.to_string());
                    self.focus_terminal(window, cx);
                    cx.notify();
                } else {
                    self.start_stage(id, stage, window, cx);
                }
            }
            TaskStage::Failed | TaskStage::Paused => {
                let stage = task.failed_stage.unwrap_or_else(|| {
                    if task.project_dir.as_ref().is_some_and(|d| d.is_dir()) {
                        TaskStage::Producing
                    } else {
                        TaskStage::Scaffolding
                    }
                });
                self.start_stage(id, stage, window, cx);
            }
            TaskStage::Queued => {
                self.start_stage(id, TaskStage::Scaffolding, window, cx);
            }
            _ => {}
        }
    }

    /// Advance a blocked/producing/uploading task directly to its next pipeline stage.
    fn advance_task_stage(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(task) = self.state.get(id).cloned() else {
            return;
        };
        let base = match task.stage {
            TaskStage::Blocked => task
                .blocked
                .as_ref()
                .map(|b| b.stage)
                .unwrap_or(TaskStage::Producing),
            other => other,
        };
        self.release_task_resources(id, window, cx);
        if base == TaskStage::CoverGenerating {
            self.finalize_cover_and_advance(id, None, window, cx);
            return;
        }
        let next = base.next_stage(&task);
        if next == TaskStage::Completed {
            self.finish_task(id, window, cx);
        } else {
            self.start_stage(id, next, window, cx);
        }
    }

    fn regenerate_cover(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(task) = self.state.get_mut(id) {
            if task.project_dir.is_none() {
                return;
            }
            task.auto_cover = true;
            task.touch();
        } else {
            return;
        }
        self.start_stage(id, TaskStage::CoverGenerating, window, cx);
        self.viewing_worker = Some(id.to_string());
        self.focus_terminal(window, cx);
    }

    fn delete_task(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.release_task_resources(id, window, cx);
        self.selected_drafts.remove(id);
        self.state.remove(id);
        self.save_state();
        self.dispatch_next(window, cx);
        cx.notify();
    }

    fn move_task_to_draft(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.release_task_resources(id, window, cx);
        if self.state.move_to_draft(id) {
            self.save_state();
            self.dispatch_next(window, cx);
            cx.notify();
        }
    }

    fn confirm_delete_task(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(task) = self.state.get(&id).cloned() else {
            return;
        };
        let weak = cx.entity().downgrade();
        let title = t!("studio.delete_task_title", title = task.title).to_string();
        let body = if task.project_dir.is_some() {
            t!("studio.delete_task_body_with_project").to_string()
        } else {
            t!("studio.delete_task_body").to_string()
        };
        let confirm_label = t!("settings.delete").to_string();
        window.open_dialog(cx, move |dialog, _, cx| {
            let weak = weak.clone();
            let id = id.clone();
            dialog
                .title(title.clone())
                .w(px(420.))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(body.clone()),
                )
                .footer(dialog_footer(
                    Button::new("confirm-delete-task")
                        .danger()
                        .label(confirm_label.clone()),
                ))
                .on_ok(move |_, window, cx| {
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| this.delete_task(&id, window, cx));
                    }
                    true
                })
        });
    }

    fn confirm_clear_completed(
        &mut self,
        count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if count == 0 {
            return;
        }
        let weak = cx.entity().downgrade();
        let title = t!("studio.clear_completed_title", count = count).to_string();
        let body = t!("studio.clear_completed_body").to_string();
        let confirm_label = t!("studio.clear_completed").to_string();
        window.open_dialog(cx, move |dialog, _, cx| {
            let weak = weak.clone();
            dialog
                .title(title.clone())
                .w(px(420.))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(body.clone()),
                )
                .footer(dialog_footer(
                    Button::new("confirm-clear-completed")
                        .danger()
                        .label(confirm_label.clone()),
                ))
                .on_ok(move |_, _, cx| {
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| this.clear_completed(cx));
                    }
                    true
                })
        });
    }

    fn enqueue_one(&mut self, id: &str) -> bool {
        let was_draft = self
            .state
            .get(id)
            .is_some_and(|t| t.stage.is_draft());
        if self.state.enqueue(id) {
            self.state
                .pin_agent_for_dir(id, None, &self.agent_command, !was_draft);
            true
        } else {
            false
        }
    }

    fn enqueue_task(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.enqueue_one(id) {
            self.selected_drafts.remove(id);
            self.save_state();
            self.dispatch_next(window, cx);
            cx.notify();
        }
    }

    fn enqueue_selected_or_all_drafts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids: Vec<String> = if self.selected_drafts.is_empty() {
            self.state
                .tasks
                .iter()
                .filter(|t| t.stage.is_draft())
                .map(|t| t.id.clone())
                .collect()
        } else {
            self.selected_drafts.iter().cloned().collect()
        };
        for id in ids {
            self.enqueue_one(&id);
        }
        self.selected_drafts.clear();
        self.save_state();
        self.right_tab = RightTab::Queue;
        self.dispatch_next(window, cx);
        cx.notify();
    }

    fn clear_completed(&mut self, cx: &mut Context<Self>) {
        self.state
            .tasks
            .retain(|t| t.stage != TaskStage::Completed);
        self.save_state();
        cx.notify();
    }

    fn toggle_default_platform(&mut self, platform: PublishPlatform, cx: &mut Context<Self>) {
        if let Some(pos) = self
            .default_publish_platforms
            .iter()
            .position(|p| *p == platform)
        {
            self.default_publish_platforms.remove(pos);
        } else {
            self.default_publish_platforms.push(platform);
            self.default_publish_platforms.sort_by_key(|p| {
                PublishPlatform::ALL
                    .iter()
                    .position(|x| x == p)
                    .unwrap_or(usize::MAX)
            });
        }
        cx.emit(QueuePanelEvent::DefaultPlatformsChanged(
            self.default_publish_platforms.clone(),
        ));
        cx.notify();
    }

    fn apply_default_platforms_to_drafts(&mut self, cx: &mut Context<Self>) {
        if self
            .state
            .apply_platforms_to_drafts(&self.default_publish_platforms)
            > 0
        {
            self.save_state();
            cx.notify();
        }
    }

    fn toggle_task_platform(&mut self, id: &str, platform: PublishPlatform, cx: &mut Context<Self>) {
        if self.state.toggle_task_platform(id, platform) {
            self.save_state();
            cx.notify();
        }
    }

    fn remake_task(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.state.clone_for_remake(id).is_some() {
            self.save_state();
            self.right_tab = RightTab::Candidates;
            cx.notify();
        }
    }

    // --- Task Edit / Manual Create Dialog -----------------------------------

    fn open_task_dialog(
        &mut self,
        editing: Option<VideoTask>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        let is_edit = editing.is_some();
        let existing_id = editing.as_ref().map(|t| t.id.clone());
        let title_input = cx.new(|cx| {
            let s = InputState::new(window, cx)
                .placeholder(t!("studio.field_title_placeholder").to_string());
            match &editing {
                Some(t) => s.default_value(t.title.clone()),
                None => s,
            }
        });
        let genre_input = cx.new(|cx| {
            let s = InputState::new(window, cx)
                .placeholder(t!("studio.field_genre_placeholder").to_string());
            match &editing {
                Some(t) => s.default_value(t.genre.clone()),
                None => s,
            }
        });
        let duration_input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder("45s");
            match &editing {
                Some(t) => s.default_value(t.duration_hint.clone()),
                None => s,
            }
        });
        let prompt_input = cx.new(|cx| {
            let s = TextareaState::new(window, cx)
                .rows(6)
                .placeholder(t!("studio.field_prompt_placeholder").to_string());
            match &editing {
                Some(t) => s.default_value(t.prompt.clone()),
                None => s,
            }
        });

        let available_skills = self.inventory.video_skill_names();
        let skill_cell = Rc::new(std::cell::RefCell::new(
            editing
                .as_ref()
                .map(|t| t.skill.clone())
                .unwrap_or_else(|| "lumireel-video".to_string()),
        ));
        let default_agent_cmd = self.agent_command.clone();
        let initial_agent = editing
            .as_ref()
            .and_then(|t| t.agent.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut agent_choices: Vec<Option<String>> = vec![None];
        for preset in PRESETS {
            if *preset != "$SHELL" {
                agent_choices.push(Some((*preset).to_string()));
            }
        }
        if let Some(custom) = &initial_agent
            && !agent_choices.iter().any(|c| c.as_deref() == Some(custom.as_str()))
        {
            agent_choices.push(Some(custom.clone()));
        }
        let agent_cell = Rc::new(std::cell::RefCell::new(initial_agent));
        let aspect_cell = Rc::new(std::cell::RefCell::new(
            editing
                .as_ref()
                .map(|t| t.aspect.clone())
                .unwrap_or_else(|| "9:16".to_string()),
        ));
        let auto_export = Rc::new(Cell::new(
            editing.as_ref().map(|t| t.auto_export).unwrap_or(true),
        ));
        let auto_cover = Rc::new(Cell::new(
            editing.as_ref().map(|t| t.auto_cover).unwrap_or(true),
        ));
        let default_platforms = self.default_publish_platforms.clone();
        let auto_upload = Rc::new(Cell::new(
            editing
                .as_ref()
                .map(|t| t.auto_upload_draft)
                .unwrap_or(!default_platforms.is_empty()),
        ));
        let platforms_cell = Rc::new(std::cell::RefCell::new(
            editing
                .as_ref()
                .map(|t| t.publish_platforms.clone())
                .unwrap_or(default_platforms),
        ));
        let allow_dup = Rc::new(Cell::new(false));
        let first_focus = Cell::new(true);

        window.open_dialog(cx, move |dialog, window, cx| {
            if first_focus.replace(false) {
                let focus = title_input.read(cx).focus_handle(cx).clone();
                focus.focus(window, cx);
            }
            let weak = weak.clone();
            let existing_id = existing_id.clone();
            let title_input = title_input.clone();
            let genre_input = genre_input.clone();
            let duration_input = duration_input.clone();
            let prompt_input = prompt_input.clone();
            let skill_cell = skill_cell.clone();
            let agent_cell = agent_cell.clone();
            let agent_choices = agent_choices.clone();
            let default_agent_cmd = default_agent_cmd.clone();
            let aspect_cell = aspect_cell.clone();
            let auto_export = auto_export.clone();
            let auto_cover = auto_cover.clone();
            let auto_upload = auto_upload.clone();
            let platforms_cell = platforms_cell.clone();
            let available_skills = available_skills.clone();
            let allow_dup = allow_dup.clone();

            let typed_title = title_input.read(cx).value().trim().to_string();
            let dup_match = if !is_edit && !typed_title.is_empty() {
                weak.upgrade().and_then(|this| {
                    let panel = this.read(cx);
                    panel.state.find_duplicate(&panel.library_dir, &typed_title)
                })
            } else {
                None
            };
            let dup_allowed = allow_dup.get();

            let current_skill = skill_cell.borrow().clone();
            let current_agent = agent_cell.borrow().clone();
            let current_aspect = aspect_cell.borrow().clone();
            let exp_on = auto_export.get();
            let cov_on = auto_cover.get();
            let upl_on = auto_upload.get();
            let current_platforms = platforms_cell.borrow().clone();

            let theme = cx.theme().clone();
            let muted = theme.muted_foreground;
            let radius = theme.radius;
            let warning_color = theme.warning;

            let section = |title: String| {
                GroupBox::new()
                    .outline()
                    .title(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(muted)
                            .child(title),
                    )
                    .content_style(StyleRefinement::default().p_3().gap_2p5())
            };

            let form_row = |label: String, control: AnyElement| {
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .w(px(72.))
                            .flex_none()
                            .whitespace_nowrap()
                            .text_xs()
                            .text_color(muted)
                            .child(label),
                    )
                    .child(div().flex_1().min_w_0().child(control))
            };

            let skill_row = h_flex().gap_2().flex_wrap().children(
                available_skills.iter().enumerate().map(|(i, s)| {
                    let s_name = s.clone();
                    let on = current_skill == s_name;
                    let cell = skill_cell.clone();
                    h_flex()
                        .id(("dlg-skill", i))
                        .flex_none()
                        .h(px(30.))
                        .px_2p5()
                        .gap_1p5()
                        .items_center()
                        .rounded(radius)
                        .border_1()
                        .cursor_pointer()
                        .text_xs()
                        .when(on, |el| {
                            el.border_color(theme.primary)
                                .bg(theme.primary.opacity(0.14))
                                .text_color(theme.foreground)
                                .font_medium()
                        })
                        .when(!on, |el| {
                            el.border_color(theme.border)
                                .bg(theme.muted.opacity(0.25))
                                .text_color(muted)
                                .hover(|h| h.bg(theme.muted.opacity(0.5)))
                        })
                        .child(
                            div()
                                .size(px(6.))
                                .rounded_full()
                                .bg(if on { theme.primary } else { theme.border }),
                        )
                        .child(s_name.clone())
                        .on_click(move |_, window, _| {
                            *cell.borrow_mut() = s_name.clone();
                            window.refresh();
                        })
                }),
            );

            let agent_row = h_flex().gap_2().flex_wrap().children(
                agent_choices.iter().enumerate().map(|(i, choice)| {
                    let choice_val = choice.clone();
                    let on = current_agent == choice_val;
                    let cell = agent_cell.clone();
                    let label = match &choice_val {
                        None => t!("studio.agent_default", agent = default_agent_cmd.as_str())
                            .to_string(),
                        Some(name) => name.clone(),
                    };
                    h_flex()
                        .id(("dlg-agent", i))
                        .flex_none()
                        .h(px(30.))
                        .px_2p5()
                        .gap_1p5()
                        .items_center()
                        .rounded(radius)
                        .border_1()
                        .cursor_pointer()
                        .text_xs()
                        .when(on, |el| {
                            el.border_color(theme.primary)
                                .bg(theme.primary.opacity(0.14))
                                .text_color(theme.foreground)
                                .font_medium()
                        })
                        .when(!on, |el| {
                            el.border_color(theme.border)
                                .bg(theme.muted.opacity(0.25))
                                .text_color(muted)
                                .hover(|h| h.bg(theme.muted.opacity(0.5)))
                        })
                        .child(
                            div()
                                .size(px(6.))
                                .rounded_full()
                                .bg(if on { theme.primary } else { theme.border }),
                        )
                        .child(label)
                        .on_click(move |_, window, _| {
                            *cell.borrow_mut() = choice_val.clone();
                            window.refresh();
                        })
                }),
            );

            const ASPECT_CHOICES: [&str; 3] = ["9:16", "16:9", "1:1"];
            let aspect_cell_click = aspect_cell.clone();
            let aspect_group = ButtonGroup::new("dlg-aspect")
                .small()
                .outline()
                .w_full()
                .children(ASPECT_CHOICES.iter().enumerate().map(|(i, a)| {
                    Button::new(("dlg-aspect-opt", i))
                        .flex_1()
                        .label(*a)
                        .selected(current_aspect == *a)
                }))
                .on_click(move |clicked: &Vec<usize>, window, _| {
                    if let Some(a) = clicked.first().and_then(|i| ASPECT_CHOICES.get(*i)) {
                        *aspect_cell_click.borrow_mut() = (*a).to_string();
                        window.refresh();
                    }
                });

            let switch_row = |id: &'static str,
                              title: String,
                              hint: String,
                              checked: bool,
                              toggle: Rc<Cell<bool>>| {
                h_flex()
                    .w_full()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_medium().child(title))
                            .child(div().text_xs().text_color(muted).child(hint)),
                    )
                    .child(
                        Switch::new(id)
                            .checked(checked)
                            .on_click(move |_: &bool, window, _| {
                                toggle.set(!toggle.get());
                                window.refresh();
                            }),
                    )
            };

            let plat_grid = div()
                .w_full()
                .grid()
                .grid_cols(4)
                .gap_2()
                .pt_1()
                .children(PublishPlatform::ALL.into_iter().enumerate().map(|(i, p)| {
                    let on = current_platforms.contains(&p);
                    let cell = platforms_cell.clone();
                    let upl = auto_upload.clone();
                    let name = t!(p.label_key()).to_string();
                    h_flex()
                        .id(("dlg-plat", i))
                        .h(px(34.))
                        .px_2p5()
                        .gap_2()
                        .items_center()
                        .rounded(radius)
                        .border_1()
                        .cursor_pointer()
                        .when(on, |el| {
                            el.border_color(theme.primary)
                                .bg(theme.primary.opacity(0.14))
                                .text_color(theme.foreground)
                                .font_medium()
                        })
                        .when(!on, |el| {
                            el.border_color(theme.border)
                                .bg(theme.muted.opacity(0.25))
                                .text_color(muted)
                                .hover(|h| h.bg(theme.muted.opacity(0.5)))
                        })
                        .child(
                            div()
                                .flex_none()
                                .size(px(15.))
                                .rounded(px(3.))
                                .border_1()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(10.))
                                .font_bold()
                                .when(on, |b| {
                                    b.border_color(theme.primary)
                                        .bg(theme.primary)
                                        .text_color(theme.primary_foreground)
                                        .child("✓")
                                })
                                .when(!on, |b| b.border_color(theme.border)),
                        )
                        .child(div().text_xs().truncate().child(name))
                        .on_click(move |_, window, _| {
                            let mut list = cell.borrow_mut();
                            if let Some(pos) = list.iter().position(|x| *x == p) {
                                list.remove(pos);
                            } else {
                                list.push(p);
                                list.sort_by_key(|item| {
                                    PublishPlatform::ALL
                                        .iter()
                                        .position(|x| x == item)
                                        .unwrap_or(usize::MAX)
                                });
                            }
                            upl.set(!list.is_empty());
                            window.refresh();
                        })
                }));

            let title_save = title_input.clone();
            let genre_save = genre_input.clone();
            let duration_save = duration_input.clone();
            let prompt_save = prompt_input.clone();
            let skill_save = skill_cell.clone();
            let agent_save = agent_cell.clone();
            let aspect_save = aspect_cell.clone();
            let exp_save = auto_export.clone();
            let cov_save = auto_cover.clone();
            let upl_save = auto_upload.clone();
            let plat_save = platforms_cell.clone();
            let allow_dup_toggle = allow_dup.clone();
            let allow_dup_save = allow_dup.clone();

            dialog
                .title(
                    t!(if is_edit {
                        "studio.edit_task"
                    } else {
                        "studio.new_task"
                    })
                    .to_string(),
                )
                .w(px(640.))
                .child(
                    v_flex()
                        .gap_3p5()
                        .pt_1()
                        .child(
                            section(t!("studio.section_basic").to_string())
                                .child(form_row(
                                    t!("studio.field_title").to_string(),
                                    Input::new(&title_input)
                                        .small()
                                        .bordered(false)
                                        .focus_bordered(false)
                                        .into_any_element(),
                                ))
                                .when_some(dup_match, |sec, dup| {
                                    let msg = match dup {
                                        DuplicateMatch::DuplicateTask {
                                            existing_task_id, ..
                                        } => t!("studio.dup_task_warn", id = existing_task_id)
                                            .to_string(),
                                        DuplicateMatch::ExistingProject { existing_project } => {
                                            t!(
                                                "studio.dup_project_warn",
                                                project = existing_project
                                            )
                                            .to_string()
                                        }
                                    };
                                    let toggle = allow_dup_toggle.clone();
                                    sec.child(
                                        h_flex()
                                            .px_2p5()
                                            .py_1p5()
                                            .gap_2()
                                            .items_center()
                                            .justify_between()
                                            .rounded(radius)
                                            .bg(warning_color.opacity(0.12))
                                            .border_1()
                                            .border_color(warning_color.opacity(0.45))
                                            .child(
                                                h_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .text_xs()
                                                    .text_color(warning_color)
                                                    .child(
                                                        Icon::new(IconName::TriangleAlert).xsmall(),
                                                    )
                                                    .child(div().truncate().child(msg)),
                                            )
                                            .child(
                                                Button::new("dlg-allow-dup")
                                                    .flex_none()
                                                    .xsmall()
                                                    .map(|btn| {
                                                        if dup_allowed {
                                                            btn.primary()
                                                        } else {
                                                            btn.outline()
                                                        }
                                                    })
                                                    .label(if dup_allowed {
                                                        format!(
                                                            "✓ {}",
                                                            t!("studio.allow_duplicate")
                                                        )
                                                    } else {
                                                        t!("studio.allow_duplicate").to_string()
                                                    })
                                                    .on_click(move |_, window, _| {
                                                        toggle.set(!toggle.get());
                                                        window.refresh();
                                                    }),
                                            ),
                                    )
                                })
                                .child(form_row(
                                    t!("studio.field_genre").to_string(),
                                    h_flex()
                                        .gap_3()
                                        .items_center()
                                        .child(
                                            div().flex_1().min_w_0().child(
                                                Input::new(&genre_input)
                                                    .small()
                                                    .bordered(false)
                                                    .focus_bordered(false),
                                            ),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_none()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(muted)
                                                        .whitespace_nowrap()
                                                        .child(
                                                            t!("studio.field_duration").to_string(),
                                                        ),
                                                )
                                                .child(
                                                    div().w(px(96.)).child(
                                                        Input::new(&duration_input)
                                                            .small()
                                                            .bordered(false)
                                                            .focus_bordered(false),
                                                    ),
                                                ),
                                        )
                                        .into_any_element(),
                                )),
                        )
                        .child(
                            section(t!("studio.section_production").to_string())
                                .child(form_row(
                                    t!("studio.field_skill").to_string(),
                                    skill_row.into_any_element(),
                                ))
                                .child(form_row(
                                    t!("studio.field_agent").to_string(),
                                    agent_row.into_any_element(),
                                ))
                                .child(form_row(
                                    t!("studio.field_aspect").to_string(),
                                    aspect_group.into_any_element(),
                                )),
                        )
                        .child(
                            section(t!("studio.section_automation").to_string())
                                .child(switch_row(
                                    "dlg-auto-export",
                                    t!("studio.auto_export").to_string(),
                                    t!("studio.auto_export_hint").to_string(),
                                    exp_on,
                                    auto_export.clone(),
                                ))
                                .child(switch_row(
                                    "dlg-auto-cover",
                                    t!("studio.auto_cover").to_string(),
                                    t!("studio.auto_cover_hint").to_string(),
                                    cov_on,
                                    auto_cover.clone(),
                                ))
                                .child(switch_row(
                                    "dlg-auto-upload",
                                    t!("studio.auto_upload_draft").to_string(),
                                    t!("studio.auto_upload_hint").to_string(),
                                    upl_on,
                                    auto_upload.clone(),
                                ))
                                .child(plat_grid),
                        )
                        .child(
                            section(t!("studio.field_prompt").to_string()).child(
                                div()
                                    .rounded(radius)
                                    .bg(theme.input_background())
                                    .p_1()
                                    .child(Textarea::new(&prompt_input).bordered(false)),
                            ),
                        ),
                )
                .footer(dialog_footer(
                    Button::new("save-task")
                        .primary()
                        .label(t!("common.save").to_string()),
                ))
                .on_ok(move |_, _, cx| {
                    let title = title_save.read(cx).value().trim().to_string();
                    if title.is_empty() {
                        return false;
                    }
                    let genre = genre_save.read(cx).value().trim().to_string();
                    let duration = duration_save.read(cx).value().trim().to_string();
                    let prompt = prompt_save.read(cx).value().trim().to_string();
                    let skill = skill_save.borrow().clone();
                    let agent = agent_save.borrow().clone();
                    let aspect = aspect_save.borrow().clone();
                    let exp = exp_save.get();
                    let cov = cov_save.get();
                    let upl = upl_save.get();
                    let platforms: Vec<String> = plat_save
                        .borrow()
                        .iter()
                        .map(|p| p.id().to_string())
                        .collect();

                    let Some(this) = weak.upgrade() else {
                        return false;
                    };
                    let allow = allow_dup_save.get();
                    this.update(cx, |this, cx| {
                        if let Some(id) = existing_id.as_deref() {
                            let patch = json!({
                                "title": title,
                                "genre": genre,
                                "duration_hint": duration,
                                "prompt": prompt,
                                "skill": skill,
                                "agent": agent,
                                "aspect": aspect,
                                "auto_export": exp,
                                "auto_cover": cov,
                                "auto_upload_draft": upl,
                                "publish_platforms": platforms,
                            });
                            this.state.apply_patch(id, &patch);
                            this.save_state();
                            cx.notify();
                            true
                        } else {
                            match this.state.propose_checked(
                                &this.library_dir,
                                TaskProposal {
                                    title,
                                    skill: Some(skill),
                                    agent,
                                    genre: Some(genre),
                                    duration_hint: Some(duration),
                                    aspect: Some(aspect),
                                    summary: None,
                                    prompt: Some(prompt),
                                    group: None,
                                    auto_export: Some(exp),
                                    auto_cover: Some(cov),
                                    auto_upload_draft: Some(upl),
                                    publish_platforms: Some(platforms),
                                    allow_duplicate: allow,
                                },
                                &this.default_publish_platforms,
                                allow,
                            ) {
                                Ok(_) => {
                                    this.save_state();
                                    cx.notify();
                                    true
                                }
                                Err(_) => false,
                            }
                        }
                    })
                })
        });
    }

    // --- Rendering helpers --------------------------------------------------

    fn render_skill_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let video = self.inventory.video_skill.as_ref();
        let publish = self.inventory.publish_skill.as_ref();
        let ego = self.inventory.ego_browser.as_ref();

        let status_pill = h_flex()
            .id("skill-status-pill")
            .flex_none()
            .h(px(22.))
            .px_2()
            .gap_1()
            .items_center()
            .rounded_full()
            .border_1()
            .cursor_pointer()
            .text_xs()
            .font_medium()
            .when(video.is_some(), |el| {
                el.border_color(theme.success.opacity(0.45))
                    .bg(theme.success.opacity(0.12))
                    .text_color(theme.success)
                    .hover(|h| h.bg(theme.success.opacity(0.2)))
                    .child(div().size(px(5.)).rounded_full().bg(theme.success))
                    .child(t!("studio.skill_installed").to_string())
            })
            .when(video.is_none(), |el| {
                el.border_color(theme.warning.opacity(0.55))
                    .bg(theme.warning.opacity(0.14))
                    .text_color(theme.warning)
                    .hover(|h| h.bg(theme.warning.opacity(0.24)))
                    .child(div().size(px(5.)).rounded_full().bg(theme.warning))
                    .child(t!("studio.skill_missing").to_string())
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.skills_expanded = !this.skills_expanded;
                cx.notify();
            }));

        let header_row = h_flex()
            .w_full()
            .gap_2()
            .items_center()
            .justify_between()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(
                        Icon::new(Lucide::Sparkles)
                            .small()
                            .text_color(theme.primary),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child("lumireel-video-skill"),
                    )
                    .child(status_pill)
                    .when_some(video.and_then(|s| s.git_rev.clone()), |el, rev| {
                        el.child(Tag::secondary().small().child(rev))
                    })
                    .child(env_pill(
                        "ffmpeg",
                        self.inventory.ffmpeg_ok && self.inventory.ffprobe_ok,
                        theme,
                    ))
                    .child(env_pill(
                        "lumireel-publish",
                        publish.is_some(),
                        theme,
                    ))
                    .child(env_pill("ego-browser", ego.is_some(), theme))
                    .child(env_pill(
                        &t!("settings.speech").to_string(),
                        self.inventory.speech_ready,
                        theme,
                    ))
                    .child(env_pill(
                        &t!("settings.image").to_string(),
                        self.inventory.image_ready,
                        theme,
                    ))
                    .child(env_pill(
                        &t!("settings.video").to_string(),
                        self.inventory.video_ready,
                        theme,
                    )),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_1()
                    .items_center()
                    .when_some(video.map(|s| s.path.clone()), |el, path| {
                        el.child(
                            Button::new("reveal-video-skill")
                                .xsmall()
                                .ghost()
                                .icon(IconName::FolderOpen)
                                .tooltip(t!("studio.open_skill_dir").to_string())
                                .on_click(move |_, _, _| library::reveal_in_file_manager(&path)),
                        )
                    })
                    .child(
                        Button::new("refresh-skills")
                            .xsmall()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .tooltip(t!("studio.refresh_skills").to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_skills(cx))),
                    )
                    .child(
                        Button::new("toggle-skill-details")
                            .xsmall()
                            .ghost()
                            .icon(if self.skills_expanded {
                                Lucide::ChevronDown
                            } else {
                                Lucide::ChevronRight
                            })
                            .label(
                                t!(if self.skills_expanded {
                                    "studio.hide_details"
                                } else {
                                    "studio.show_details"
                                })
                                .to_string(),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.skills_expanded = !this.skills_expanded;
                                cx.notify();
                            })),
                    ),
            );

        let details = self.skills_expanded.then(|| {
            let companions = &self.inventory.companions;
            v_flex()
                .gap_2()
                .pt_2()
                .border_t_1()
                .border_color(theme.border)
                .when_some(video, |el, s| {
                    let genres_label = clean_field_label(&t!("studio.skill_genres"));
                    let companions_label = clean_field_label(&t!("studio.companion_skills"));
                    let scripts_label = clean_field_label(&t!("studio.skill_scripts"));
                    let max_left_chars = [
                        (!s.genres.is_empty()).then_some(genres_label.chars().count()),
                        (!companions.is_empty()).then_some(companions_label.chars().count()),
                        (!s.scripts.is_empty()).then_some(scripts_label.chars().count()),
                    ]
                    .into_iter()
                    .flatten()
                    .max()
                    .unwrap_or(4);
                    let label_col_w = if max_left_chars <= 6 {
                        px(60.)
                    } else {
                        px(108.)
                    };
                    let has_body = !s.genres.is_empty()
                        || !companions.is_empty()
                        || !s.scripts.is_empty();

                    el.child(
                        v_flex()
                            .w_full()
                            .px_3p5()
                            .py_2p5()
                            .gap_2p5()
                            .rounded(theme.radius_lg)
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.background.opacity(0.85))
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_3()
                                    .items_center()
                                    .justify_between()
                                    .when(has_body, |row| {
                                        row.pb_2()
                                            .border_b_1()
                                            .border_color(theme.border.opacity(0.6))
                                    })
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                Icon::new(Lucide::FolderOpen)
                                                    .xsmall()
                                                    .flex_none()
                                                    .text_color(muted),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .font_family(theme.mono_font_family.clone())
                                                    .text_color(theme.foreground.opacity(0.8))
                                                    .child(tidy_home_path(&s.path)),
                                            ),
                                    )
                                    .when(!s.sources.is_empty(), |row| {
                                        row.child(
                                            h_flex().flex_none().gap_1p5().items_center().children(
                                                s.sources.iter().map(|src| {
                                                    h_flex()
                                                        .flex_none()
                                                        .h(px(20.))
                                                        .px_1p5()
                                                        .items_center()
                                                        .rounded(px(4.))
                                                        .border_1()
                                                        .border_color(theme.border.opacity(0.75))
                                                        .bg(theme.muted.opacity(0.35))
                                                        .text_size(px(11.))
                                                        .font_family(theme.mono_font_family.clone())
                                                        .text_color(muted)
                                                        .child(src.clone())
                                                }),
                                            ),
                                        )
                                    }),
                            )
                            .when(!s.genres.is_empty(), |card| {
                                card.child(
                                    h_flex()
                                        .w_full()
                                        .gap_3()
                                        .items_start()
                                        .child(
                                            div()
                                                .w(label_col_w)
                                                .flex_none()
                                                .pt(px(3.))
                                                .text_xs()
                                                .text_color(muted)
                                                .child(genres_label.clone()),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_1p5()
                                                .flex_wrap()
                                                .items_center()
                                                .children(s.genres.iter().map(|g| {
                                                    skill_detail_pill(
                                                        short_genre_label(g),
                                                        false,
                                                        theme,
                                                    )
                                                })),
                                        ),
                                )
                            })
                            .when(!companions.is_empty(), |card| {
                                card.child(
                                    h_flex()
                                        .w_full()
                                        .gap_3()
                                        .items_start()
                                        .child(
                                            div()
                                                .w(label_col_w)
                                                .flex_none()
                                                .pt(px(3.))
                                                .text_xs()
                                                .text_color(muted)
                                                .child(companions_label.clone()),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_1p5()
                                                .flex_wrap()
                                                .items_center()
                                                .children(companions.iter().map(|c| {
                                                    skill_detail_pill(c.name.clone(), true, theme)
                                                })),
                                        ),
                                )
                            })
                            .when(!s.scripts.is_empty(), |card| {
                                card.child(
                                    h_flex()
                                        .w_full()
                                        .gap_3()
                                        .items_start()
                                        .child(
                                            div()
                                                .w(label_col_w)
                                                .flex_none()
                                                .pt(px(3.))
                                                .text_xs()
                                                .text_color(muted)
                                                .child(scripts_label.clone()),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_1p5()
                                                .flex_wrap()
                                                .items_center()
                                                .children(s.scripts.iter().map(|sc| {
                                                    skill_detail_pill(sc.clone(), true, theme)
                                                })),
                                        ),
                                )
                            }),
                    )
                })
                .when(video.is_none(), |el| {
                    let copied = self.wechat_copied;
                    el.child(
                        h_flex()
                            .w_full()
                            .p_3()
                            .gap_3p5()
                            .items_center()
                            .justify_between()
                            .rounded(theme.radius_lg)
                            .border_1()
                            .border_color(theme.warning.opacity(0.35))
                            .bg(theme.background.opacity(0.85))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_3()
                                    .items_start()
                                    .child(
                                        div()
                                            .flex_none()
                                            .size_9()
                                            .rounded(theme.radius)
                                            .border_1()
                                            .border_color(theme.warning.opacity(0.35))
                                            .bg(theme.warning.opacity(0.12))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                Icon::new(Lucide::Sparkles)
                                                    .small()
                                                    .text_color(theme.warning),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1()
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_semibold()
                                                            .text_color(theme.foreground)
                                                            .child(
                                                                t!("studio.skill_missing_title")
                                                                    .to_string(),
                                                            ),
                                                    )
                                                    .child(
                                                        Tag::warning()
                                                            .outline()
                                                            .small()
                                                            .child("lumireel-video"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.foreground.opacity(0.82))
                                                    .child(
                                                        t!("studio.skill_missing_desc").to_string(),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(
                                                        t!("studio.skill_missing_hint").to_string(),
                                                    ),
                                            ),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .flex_none()
                                    .px_3()
                                    .py_2p5()
                                    .gap_1p5()
                                    .rounded(theme.radius)
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(theme.sidebar)
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(t!("studio.skill_contact_title").to_string()),
                                    )
                                    .child(
                                        h_flex()
                                            .h(px(32.))
                                            .pl_2p5()
                                            .pr_1()
                                            .gap_2()
                                            .items_center()
                                            .rounded(theme.radius)
                                            .bg(theme.muted.opacity(0.45))
                                            .border_1()
                                            .border_color(theme.border)
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(
                                                        t!("studio.skill_contact_wechat")
                                                            .to_string(),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_semibold()
                                                    .font_family(theme.mono_font_family.clone())
                                                    .text_color(theme.foreground)
                                                    .child("_matrix"),
                                            )
                                            .child(div().w(px(1.)).h(px(14.)).bg(theme.border))
                                            .child(
                                                Button::new("copy-wechat-id")
                                                    .flex_none()
                                                    .xsmall()
                                                    .map(|btn| {
                                                        if copied {
                                                            btn.outline()
                                                        } else {
                                                            btn.primary()
                                                        }
                                                    })
                                                    .icon(IconName::Copy)
                                                    .label(
                                                        t!(if copied {
                                                            "studio.skill_copied"
                                                        } else {
                                                            "studio.skill_copy_wechat"
                                                        })
                                                        .to_string(),
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.copy_wechat_id(cx);
                                                    })),
                                            ),
                                    ),
                            ),
                    )
                })
                .when(video.is_none() && !companions.is_empty(), |el| {
                    el.child(
                        h_flex()
                            .px_1()
                            .pt_1()
                            .gap_1p5()
                            .flex_wrap()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(t!("studio.companion_skills").to_string()),
                            )
                            .children(
                                companions
                                    .iter()
                                    .map(|c| skill_detail_pill(c.name.clone(), true, theme)),
                            ),
                    )
                })
        });

        v_flex()
            .flex_none()
            .px_3()
            .py_2()
            .gap_1()
            .bg(theme.sidebar)
            .border_b_1()
            .border_color(theme.border)
            .child(header_row)
            .when_some(details, |el, d| el.child(d))
            .into_any_element()
    }

    fn render_terminal_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let weak = cx.entity().downgrade();
        let current_cmd = self.agent_command.clone();
        let active_worker = self
            .viewing_worker
            .as_ref()
            .and_then(|id| self.workers.get(id).map(|w| (id.clone(), w)));

        let command_picker = {
            let weak = weak.clone();
            let current_for_menu = current_cmd.clone();
            Button::new("studio-agent-cmd")
                .xsmall()
                .ghost()
                .label(current_cmd.clone())
                .dropdown_caret(true)
                .tooltip(t!("agent.choose").to_string())
                .dropdown_menu(move |mut menu, _, _| {
                    for preset in PRESETS {
                        let weak = weak.clone();
                        menu = menu.item(
                            PopupMenuItem::new(*preset)
                                .checked(*preset == current_for_menu)
                                .on_click(move |_, window, cx| {
                                    if let Some(this) = weak.upgrade() {
                                        this.update(cx, |this, cx| {
                                            this.set_agent_command(preset.to_string(), window, cx);
                                        });
                                    }
                                }),
                        );
                    }
                    menu
                })
        };

        let header = match &active_worker {
            Some((task_id, worker)) => {
                let title = self
                    .state
                    .get(task_id)
                    .map(|t| t.title.clone())
                    .unwrap_or_else(|| task_id.clone());
                let worker_agent = worker.agent_command.clone();
                h_flex()
                    .h(px(36.))
                    .flex_none()
                    .px_3()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("back-to-planner")
                                    .xsmall()
                                    .ghost()
                                    .icon(Lucide::ArrowLeft)
                                    .label(t!("studio.planner_terminal").to_string())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.viewing_worker = None;
                                        this.focus_terminal(window, cx);
                                        cx.notify();
                                    })),
                            )
                            .child(Tag::secondary().outline().small().child(worker_agent))
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .truncate()
                                    .child(format!("{} · {title}", t!("studio.worker_terminal"))),
                            ),
                    )
            }
            None => {
                let starter = t!("studio.quick_prompt_text").to_string();
                h_flex()
                    .h(px(36.))
                    .flex_none()
                    .px_3()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(Lucide::MessageSquare)
                                    .xsmall()
                                    .text_color(theme.muted_foreground),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme.muted_foreground)
                                    .child(t!("studio.planner_terminal").to_string()),
                            )
                            .child(command_picker),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new("quick-propose-prompt")
                                    .xsmall()
                                    .outline()
                                    .icon(Lucide::Sparkles)
                                    .label(t!("studio.quick_prompt_btn").to_string())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.planner_history_open = false;
                                        this.paste_into_planner(&starter, window, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .mx_0p5()
                                    .w(px(1.))
                                    .h(px(14.))
                                    .bg(theme.border),
                            )
                            .child(
                                Button::new("planner-history")
                                    .xsmall()
                                    .map(|btn| {
                                        if self.planner_history_open {
                                            btn.primary()
                                        } else {
                                            btn.ghost()
                                        }
                                    })
                                    .icon(IconName::Inbox)
                                    .tooltip(t!("agent.history").to_string())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_planner_history(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("restart-planner")
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::RefreshCw)
                                    .tooltip(t!("agent.restart").to_string())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.planner_history_open = false;
                                        this.start_planner(window, cx);
                                        this.focus_terminal(window, cx);
                                    })),
                            ),
                    )
            }
        };

        let show_planner_history = active_worker.is_none() && self.planner_history_open;
        let terminal_entity = active_worker
            .map(|(_, w)| w.view.clone())
            .or_else(|| self.planner_terminal.clone());

        let body = if show_planner_history {
            div()
                .flex_1()
                .min_h_0()
                .child(self.planner_history.clone())
                .into_any_element()
        } else {
            match terminal_entity {
                Some(view) => {
                    let has_selection = view.read(cx).selection_text().is_some();
                    let copy_view = view.clone();
                    let paste_view = view.clone();
                    div()
                        .id("studio-terminal-body")
                        .flex_1()
                        .min_h_0()
                        .child(view)
                        .context_menu(move |menu, _, _| {
                            let copy_view = copy_view.clone();
                            let paste_view = paste_view.clone();
                            menu.item(
                                PopupMenuItem::new(t!("agent.copy").to_string())
                                    .icon(IconName::Copy)
                                    .disabled(!has_selection)
                                    .on_click(move |_, _, cx| {
                                        copy_view.update(cx, |v, cx| v.copy_selection(cx));
                                    }),
                            )
                            .item(
                                PopupMenuItem::new(t!("agent.paste").to_string()).on_click(
                                    move |_, _, cx| {
                                        paste_view.update(cx, |v, cx| v.paste(cx));
                                    },
                                ),
                            )
                        })
                        .into_any_element()
                }
                None => div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(t!("agent.starting", command = current_cmd).to_string())
                    .into_any_element(),
            }
        };

        let worker_tabs: Vec<(String, String, bool)> = self
            .state
            .tasks
            .iter()
            .filter(|t| self.workers.contains_key(&t.id))
            .map(|t| (t.id.clone(), t.title.clone(), t.stage == TaskStage::Blocked))
            .collect();

        let worker_strip = (!worker_tabs.is_empty()).then(|| {
            let viewing = self.viewing_worker.as_deref();
            let planner_active = viewing.is_none();
            h_flex()
                .flex_none()
                .px_3()
                .py_1()
                .gap_1p5()
                .flex_wrap()
                .items_center()
                .bg(theme.sidebar.opacity(0.55))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .id("term-tab-planner")
                        .flex_none()
                        .h(px(22.))
                        .px_2()
                        .gap_1()
                        .items_center()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_xs()
                        .border_1()
                        .when(planner_active, |el| {
                            el.bg(theme.background)
                                .border_color(theme.border)
                                .text_color(theme.foreground)
                                .font_medium()
                        })
                        .when(!planner_active, |el| {
                            el.border_color(transparent_black())
                                .text_color(theme.muted_foreground)
                                .hover(|h| h.text_color(theme.foreground))
                        })
                        .child(t!("studio.planner_terminal").to_string())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.viewing_worker = None;
                            this.focus_terminal(window, cx);
                            cx.notify();
                        })),
                )
                .children(worker_tabs.into_iter().enumerate().map(
                    |(idx, (task_id, title, is_blocked))| {
                        let is_active = viewing == Some(task_id.as_str());
                        let dot_color = if is_blocked {
                            theme.warning
                        } else {
                            theme.success
                        };
                        let id_for_click = task_id.clone();
                        h_flex()
                            .id(("term-tab-worker", idx))
                            .flex_none()
                            .h(px(22.))
                            .px_2()
                            .gap_1p5()
                            .items_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .text_xs()
                            .border_1()
                            .when(is_active, |el| {
                                el.bg(theme.background)
                                    .border_color(if is_blocked {
                                        theme.warning.opacity(0.5)
                                    } else {
                                        theme.border
                                    })
                                    .text_color(theme.foreground)
                                    .font_medium()
                            })
                            .when(!is_active, |el| {
                                el.border_color(transparent_black())
                                    .text_color(theme.muted_foreground)
                                    .hover(|h| h.text_color(theme.foreground))
                            })
                            .child(div().size(px(6.)).rounded_full().bg(dot_color))
                            .child(clip_text(&title, 18))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.planner_history_open = false;
                                this.viewing_worker = Some(id_for_click.clone());
                                this.focus_terminal(window, cx);
                                cx.notify();
                            }))
                    },
                ))
        });

        v_flex()
            .size_full()
            .bg(theme.background)
            .border_r_1()
            .border_color(theme.border)
            .child(header)
            .when_some(worker_strip, |el, strip| el.child(strip))
            .when_some(self.planner_error.clone(), |el, err| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .bg(theme.danger.opacity(0.12))
                        .text_color(theme.danger)
                        .text_xs()
                        .child(err),
                )
            })
            .child(body)
            .into_any_element()
    }

    fn render_right_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let draft_count = self
            .state
            .tasks
            .iter()
            .filter(|t| t.stage.is_draft())
            .count();
        let queue_count = self.state.tasks.len() - draft_count;
        let blocked_count = self.state.blocked_count();

        let tab_pill = |id: &'static str, label: String, active: bool| {
            h_flex()
                .id(id)
                .h(px(24.))
                .px_2p5()
                .items_center()
                .rounded(px(4.))
                .cursor_pointer()
                .text_xs()
                .when(active, |el| {
                    el.bg(theme.background)
                        .border_1()
                        .border_color(theme.border)
                        .text_color(theme.foreground)
                        .font_semibold()
                })
                .when(!active, |el| {
                    el.border_1()
                        .border_color(transparent_black())
                        .text_color(theme.muted_foreground)
                        .hover(|h| h.text_color(theme.foreground))
                })
                .child(label)
        };

        let max_concurrency = self.state.effective_max_concurrency();
        let weak_conc = cx.entity().downgrade();
        let concurrency_picker = Button::new("queue-concurrency")
            .xsmall()
            .outline()
            .icon(Lucide::Layers)
            .label(t!("studio.concurrency_label", count = max_concurrency).to_string())
            .dropdown_caret(true)
            .tooltip(t!("studio.concurrency_tooltip").to_string())
            .dropdown_menu(move |mut menu, _, _| {
                for n in MIN_CONCURRENCY..=MAX_CONCURRENCY {
                    let weak = weak_conc.clone();
                    menu = menu.item(
                        PopupMenuItem::new(
                            t!("studio.concurrency_option", count = n).to_string(),
                        )
                        .checked(n == max_concurrency)
                        .on_click(move |_, window, cx| {
                            if let Some(this) = weak.upgrade() {
                                this.update(cx, |this, cx| {
                                    this.set_max_concurrency(n, window, cx);
                                });
                            }
                        }),
                    );
                }
                menu
            });

        let header = h_flex()
            .h(px(36.))
            .flex_none()
            .px_3()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        h_flex()
                            .p(px(2.))
                            .gap(px(2.))
                            .items_center()
                            .rounded(theme.radius)
                            .bg(theme.muted.opacity(0.45))
                            .border_1()
                            .border_color(theme.border.opacity(0.6))
                            .child(
                                tab_pill(
                                    "tab-candidates",
                                    t!("studio.tab_candidates", count = draft_count).to_string(),
                                    self.right_tab == RightTab::Candidates,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.right_tab = RightTab::Candidates;
                                    cx.notify();
                                })),
                            )
                            .child(
                                tab_pill(
                                    "tab-queue",
                                    t!("studio.tab_queue", count = queue_count).to_string(),
                                    self.right_tab == RightTab::Queue,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.right_tab = RightTab::Queue;
                                    cx.notify();
                                })),
                            ),
                    )
                    .when(blocked_count > 0, |el| {
                        el.child(
                            h_flex()
                                .flex_none()
                                .h(px(22.))
                                .px_2()
                                .gap_1p5()
                                .items_center()
                                .rounded_full()
                                .border_1()
                                .border_color(theme.danger.opacity(0.38))
                                .bg(theme.danger.opacity(0.12))
                                .text_xs()
                                .font_medium()
                                .text_color(theme.danger)
                                .child(div().size(px(5.5)).rounded_full().bg(theme.danger))
                                .child(
                                    t!("studio.blocked_badge", count = blocked_count).to_string(),
                                ),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Button::new("manual-new-task")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Plus)
                            .label(t!("studio.new_task").to_string())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_task_dialog(None, window, cx);
                            })),
                    )
                    .child(concurrency_picker)
                    .child(
                        Button::new("toggle-queue-run")
                            .xsmall()
                            .ghost()
                            .map(|btn| {
                                if self.state.running {
                                    btn.icon(Lucide::Pause)
                                        .label(t!("studio.pause_queue").to_string())
                                } else {
                                    btn.icon(Lucide::Play)
                                        .label(t!("studio.start_queue").to_string())
                                }
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_running(window, cx);
                            })),
                    ),
            );

        let content = match self.right_tab {
            RightTab::Candidates => self.render_candidates_list(cx),
            RightTab::Queue => self.render_queue_list(cx),
        };
        let platforms_bar = self.render_platforms_bar(draft_count, cx);

        v_flex()
            .size_full()
            .bg(theme.background)
            .child(header)
            .child(platforms_bar)
            .when_some(self.error.clone(), |el, err| {
                el.child(
                    div()
                        .px_3()
                        .py_1p5()
                        .bg(theme.danger.opacity(0.12))
                        .text_color(theme.danger)
                        .text_xs()
                        .child(err),
                )
            })
            .child(div().flex_1().min_h_0().p_3().overflow_y_scrollbar().child(content))
            .into_any_element()
    }

    fn render_platforms_bar(&self, draft_count: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let selected_summary = if self.default_publish_platforms.is_empty() {
            t!("studio.platforms_none").to_string()
        } else {
            self.default_publish_platforms
                .iter()
                .map(|p| t!(p.label_key()).to_string())
                .collect::<Vec<_>>()
                .join(" · ")
        };

        h_flex()
            .flex_none()
            .px_3()
            .py_1p5()
            .gap_2()
            .items_center()
            .justify_between()
            .flex_wrap()
            .bg(theme.sidebar.opacity(0.6))
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .flex_wrap()
                    .child(
                        Icon::new(Lucide::Upload)
                            .xsmall()
                            .text_color(muted),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("studio.default_platforms").to_string()),
                    )
                    .children(PublishPlatform::ALL.into_iter().enumerate().map(|(i, p)| {
                        let on = self.default_publish_platforms.contains(&p);
                        let name = t!(p.label_key()).to_string();
                        platform_pill(("default-plat", i), name, on, theme).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.toggle_default_platform(p, cx);
                            },
                        ))
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .text_color(if self.default_publish_platforms.is_empty() {
                                muted
                            } else {
                                theme.foreground
                            })
                            .child(selected_summary),
                    )
                    .when(draft_count > 0, |el| {
                        el.child(
                            Button::new("apply-default-platforms")
                                .xsmall()
                                .ghost()
                                .label(t!("studio.apply_platforms_to_drafts").to_string())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.apply_default_platforms_to_drafts(cx);
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_candidates_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let drafts: Vec<&VideoTask> = self
            .state
            .tasks
            .iter()
            .filter(|t| t.stage.is_draft())
            .collect();

        if drafts.is_empty() {
            return v_flex()
                .items_center()
                .justify_center()
                .gap_3()
                .py_12()
                .child(Icon::new(Lucide::Sparkles).size_8().text_color(muted))
                .child(
                    div()
                        .text_sm()
                        .font_medium()
                        .child(t!("studio.candidates_empty_title").to_string()),
                )
                .child(
                    div()
                        .max_w(px(420.))
                        .text_xs()
                        .text_color(muted)
                        .text_center()
                        .child(t!("studio.candidates_empty_hint").to_string()),
                )
                .child(
                    Button::new("empty-add-task")
                        .small()
                        .outline()
                        .icon(IconName::Plus)
                        .label(t!("studio.new_task").to_string())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_task_dialog(None, window, cx);
                        })),
                )
                .into_any_element();
        }

        let selected_count = self.selected_drafts.len();
        let batch_label = if selected_count > 0 {
            t!("studio.enqueue_selected", count = selected_count).to_string()
        } else {
            t!("studio.enqueue_all", count = drafts.len()).to_string()
        };

        let mut list = v_flex().gap_2p5().child(
            h_flex()
                .gap_2()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(muted)
                        .child(t!("studio.candidates_bar_hint").to_string()),
                )
                .child(
                    Button::new("enqueue-batch")
                        .flex_none()
                        .xsmall()
                        .map(|btn| {
                            if selected_count > 0 {
                                btn.primary()
                            } else {
                                btn.outline()
                            }
                        })
                        .icon(Lucide::Play)
                        .label(batch_label)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.enqueue_selected_or_all_drafts(window, cx);
                        })),
                ),
        );

        for (idx, task) in drafts.into_iter().enumerate() {
            list = list.child(self.render_candidate_card(idx, task, cx));
        }
        list.into_any_element()
    }

    fn render_candidate_card(
        &self,
        idx: usize,
        task: &VideoTask,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let selected = self.selected_drafts.contains(&task.id);
        let id_select = task.id.clone();
        let id_enqueue = task.id.clone();
        let id_delete = task.id.clone();
        let task_for_edit = task.clone();

        let preview_text = if !task.summary.is_empty() {
            task.summary.clone()
        } else {
            clip_text(&task.prompt, 140)
        };

        v_flex()
            .id(("candidate-card", idx))
            .p_3()
            .gap_2()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(if selected {
                theme.primary
            } else {
                theme.border
            })
            .bg(if selected {
                theme.primary.opacity(0.06)
            } else {
                theme.sidebar.opacity(0.5)
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .id(("cand-sel", idx))
                                    .flex_none()
                                    .size(px(18.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_bold()
                                    .when(selected, |box_el| {
                                        box_el
                                            .border_color(theme.primary)
                                            .bg(theme.primary)
                                            .text_color(theme.primary_foreground)
                                            .child("✓")
                                    })
                                    .when(!selected, |box_el| {
                                        box_el
                                            .border_color(theme.border)
                                            .bg(theme.background)
                                            .hover(|el| el.border_color(theme.primary.opacity(0.8)))
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.selected_drafts.remove(&id_select) {
                                            this.selected_drafts.insert(id_select.clone());
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .font_semibold()
                                    .truncate()
                                    .child(task.title.clone()),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new(("cand-edit", idx))
                                    .xsmall()
                                    .ghost()
                                    .icon(Lucide::Pencil)
                                    .tooltip(t!("settings.edit").to_string())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_task_dialog(
                                            Some(task_for_edit.clone()),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new(("cand-del", idx))
                                    .xsmall()
                                    .ghost()
                                    .icon(Lucide::Trash)
                                    .tooltip(t!("settings.delete").to_string())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.confirm_delete_task(id_delete.clone(), window, cx);
                                    })),
                            )
                            .child(
                                Button::new(("cand-enqueue", idx))
                                    .xsmall()
                                    .primary()
                                    .icon(Lucide::Play)
                                    .label(t!("studio.add_to_queue").to_string())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.enqueue_task(&id_enqueue, window, cx);
                                    })),
                            ),
                    ),
            )
            .when(!preview_text.is_empty(), |el| {
                el.child(
                    div()
                        .pl(px(26.))
                        .text_xs()
                        .text_color(muted)
                        .child(preview_text),
                )
            })
            .child(
                h_flex()
                    .pl(px(26.))
                    .gap_1p5()
                    .flex_wrap()
                    .items_center()
                    .child(Tag::secondary().small().child(task.skill.clone()))
                    .when_some(task.agent.clone(), |el, agent| {
                        el.child(Tag::secondary().outline().small().child(agent))
                    })
                    .when_some(task.remake_of.clone(), |el, origin| {
                        el.child(
                            Tag::warning()
                                .outline()
                                .small()
                                .child(t!("studio.remake_tag", origin = origin).to_string()),
                        )
                    })
                    .when(!task.genre.is_empty(), |el| {
                        el.child(Tag::secondary().outline().small().child(task.genre.clone()))
                    })
                    .when(!task.duration_hint.is_empty(), |el| {
                        el.child(
                            Tag::secondary()
                                .outline()
                                .small()
                                .child(task.duration_hint.clone()),
                        )
                    })
                    .child(Tag::secondary().outline().small().child(task.aspect.clone()))
                    .when(task.auto_export, |el| {
                        el.child(subtle_feature_pill(
                            t!("studio.auto_export").to_string(),
                            theme,
                        ))
                    })
                    .when(task.auto_cover, |el| {
                        el.child(subtle_feature_pill(
                            t!("studio.auto_cover").to_string(),
                            theme,
                        ))
                    }),
            )
            .child(
                h_flex()
                    .mt_0p5()
                    .pt_2()
                    .pl(px(26.))
                    .gap_1p5()
                    .items_center()
                    .flex_wrap()
                    .border_t_1()
                    .border_color(theme.border.opacity(0.55))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("studio.field_platforms").to_string()),
                    )
                    .children(PublishPlatform::ALL.into_iter().enumerate().map(|(pi, p)| {
                        let on = task.publish_platforms.contains(&p);
                        let name = t!(p.label_key()).to_string();
                        let task_id = task.id.clone();
                        platform_pill(("cand-plat", idx * 8 + pi), name, on, theme).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.toggle_task_platform(&task_id, p, cx);
                            }),
                        )
                    })),
            )
            .into_any_element()
    }

    fn render_queue_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let items: Vec<&VideoTask> = self
            .state
            .tasks
            .iter()
            .filter(|t| !t.stage.is_draft())
            .collect();

        if items.is_empty() {
            return v_flex()
                .items_center()
                .justify_center()
                .gap_3()
                .py_12()
                .child(Icon::new(Lucide::Layers).size_8().text_color(muted))
                .child(
                    div()
                        .text_sm()
                        .font_medium()
                        .child(t!("studio.queue_empty_title").to_string()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(t!("studio.queue_empty_hint").to_string()),
                )
                .into_any_element();
        }

        let completed_count = items
            .iter()
            .filter(|t| t.stage == TaskStage::Completed)
            .count();
        let active_count = self.state.active_count();
        let max_concurrency = self.state.effective_max_concurrency();

        let mut list = v_flex().gap_2p5().child(
            h_flex()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div().text_xs().text_color(muted).child(
                                t!(
                                    "studio.queue_summary",
                                    running = if self.state.running {
                                        t!("studio.queue_running").to_string()
                                    } else {
                                        t!("studio.queue_paused").to_string()
                                    },
                                    total = items.len(),
                                    done = completed_count
                                )
                                .to_string(),
                            ),
                        )
                        .when(active_count > 0 || max_concurrency > 1, |el| {
                            el.child(
                                h_flex()
                                    .h(px(20.))
                                    .px_1p5()
                                    .gap_1()
                                    .items_center()
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(if active_count > 0 {
                                        theme.success.opacity(0.35)
                                    } else {
                                        theme.border
                                    })
                                    .bg(if active_count > 0 {
                                        theme.success.opacity(0.08)
                                    } else {
                                        theme.muted.opacity(0.25)
                                    })
                                    .text_size(px(11.))
                                    .text_color(if active_count > 0 {
                                        theme.success
                                    } else {
                                        muted
                                    })
                                    .child(
                                        div()
                                            .size(px(5.))
                                            .rounded_full()
                                            .bg(if active_count > 0 {
                                                theme.success
                                            } else {
                                                muted.opacity(0.6)
                                            }),
                                    )
                                    .child(
                                        t!(
                                            "studio.concurrency_active",
                                            active = active_count,
                                            limit = max_concurrency
                                        )
                                        .to_string(),
                                    ),
                            )
                        }),
                )
                .when(completed_count > 0, |el| {
                    el.child(
                        Button::new("clear-completed")
                            .xsmall()
                            .ghost()
                            .label(t!("studio.clear_completed").to_string())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.confirm_clear_completed(completed_count, window, cx);
                            })),
                    )
                }),
        );

        for (idx, task) in items.into_iter().enumerate() {
            list = list.child(self.render_queue_card(idx, task, cx));
        }
        list.into_any_element()
    }

    fn render_queue_card(
        &self,
        idx: usize,
        task: &VideoTask,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let is_blocked = task.stage == TaskStage::Blocked;
        let is_failed = task.stage == TaskStage::Failed;
        let is_done = task.stage == TaskStage::Completed;
        let has_worker = self.workers.contains_key(&task.id);

        let stage_tag = queue_stage_pill(task.stage, theme);

        let bar_color = if is_blocked {
            theme.warning
        } else if is_failed {
            theme.danger
        } else if is_done {
            theme.success
        } else {
            theme.foreground.opacity(0.85)
        };
        let pct_ratio = (task.progress as f32 / 100.0).clamp(0.0, 1.0);

        let id_up = task.id.clone();
        let id_down = task.id.clone();
        let id_term = task.id.clone();
        let id_resume = task.id.clone();
        let id_next = task.id.clone();
        let id_back = task.id.clone();
        let id_remake = task.id.clone();
        let id_regen_cover = task.id.clone();
        let id_del = task.id.clone();
        let open_dir = task.project_dir.clone();
        let can_regen_cover = !task.stage.is_active() && task.project_dir.is_some();
        let mp4_path = task.outputs.mp4_path.clone();
        let cover_v = task.outputs.cover_vertical.clone();
        let cover_h = task.outputs.cover_horizontal.clone();

        v_flex()
            .id(("queue-card", idx))
            .px_3p5()
            .py_3()
            .gap_2p5()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(if is_blocked {
                theme.warning.opacity(0.45)
            } else if is_failed {
                theme.danger.opacity(0.45)
            } else if task.stage.is_active() {
                theme.foreground.opacity(0.22)
            } else {
                theme.border
            })
            .bg(if task.stage.is_active() {
                theme.sidebar.opacity(0.72)
            } else {
                theme.sidebar.opacity(0.48)
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(stage_tag)
                            .when_some(task.agent.clone(), |el, agent| {
                                el.child(Tag::secondary().outline().small().child(agent))
                            })
                            .when_some(task.remake_of.clone(), |el, origin| {
                                el.child(
                                    Tag::warning()
                                        .outline()
                                        .small()
                                        .child(
                                            t!("studio.remake_tag", origin = origin).to_string(),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .font_semibold()
                                    .truncate()
                                    .child(task.title.clone()),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .items_center()
                            .when(task.stage == TaskStage::Queued, |el| {
                                el.child(
                                    Button::new(("q-up", idx))
                                        .xsmall()
                                        .ghost()
                                        .label("↑")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if this.state.reorder(&id_up, true) {
                                                this.save_state();
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    Button::new(("q-down", idx))
                                        .xsmall()
                                        .ghost()
                                        .label("↓")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if this.state.reorder(&id_down, false) {
                                                this.save_state();
                                                cx.notify();
                                            }
                                        })),
                                )
                            })
                            .when(has_worker, |el| {
                                el.child(
                                    Button::new(("q-term", idx))
                                        .xsmall()
                                        .outline()
                                        .icon(Lucide::MessageSquare)
                                        .label(t!("studio.view_terminal").to_string())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.planner_history_open = false;
                                            this.viewing_worker = Some(id_term.clone());
                                            this.focus_terminal(window, cx);
                                            cx.notify();
                                        })),
                                )
                            })
                            .when_some(open_dir, |el, dir| {
                                el.child(
                                    Button::new(("q-open", idx))
                                        .xsmall()
                                        .ghost()
                                        .icon(Lucide::ExternalLink)
                                        .tooltip(t!("studio.open_in_editor").to_string())
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(QueuePanelEvent::OpenProject(dir.clone()));
                                        })),
                                )
                            })
                            .when(!is_done, |el| {
                                el.child(
                                    Button::new(("q-back", idx))
                                        .xsmall()
                                        .ghost()
                                        .icon(Lucide::ArrowLeft)
                                        .tooltip(t!("studio.move_to_candidates").to_string())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.move_task_to_draft(&id_back, window, cx);
                                        })),
                                )
                            })
                            .when(matches!(task.stage, TaskStage::Completed | TaskStage::Failed), |el| {
                                el.child(
                                    Button::new(("q-remake", idx))
                                        .xsmall()
                                        .outline()
                                        .icon(IconName::Copy)
                                        .label(t!("studio.remake_btn").to_string())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remake_task(&id_remake, cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new(("q-del", idx))
                                    .xsmall()
                                    .ghost()
                                    .icon(Lucide::Trash)
                                    .tooltip(t!("settings.delete").to_string())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.confirm_delete_task(id_del.clone(), window, cx);
                                    })),
                            ),
                    ),
            )
            // Progress bar + live status text
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .w_full()
                            .h(px(4.))
                            .rounded_full()
                            .bg(theme.muted.opacity(0.6))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(pct_ratio))
                                    .bg(bar_color)
                                    .rounded_full(),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_between()
                            .items_center()
                            .text_xs()
                            .text_color(muted)
                            .child(
                                div().truncate().child(if task.status_text.is_empty() {
                                    stage_status_text(task.stage)
                                } else {
                                    task.status_text.clone()
                                }),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(theme.foreground.opacity(0.72))
                                    .child(format!("{}%", task.progress)),
                            ),
                    ),
            )
            // Selected upload-draft platforms (editable while not yet uploading/completed)
            .child(
                h_flex()
                    .pt_2()
                    .gap_1p5()
                    .items_center()
                    .flex_wrap()
                    .border_t_1()
                    .border_color(theme.border.opacity(0.45))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("studio.field_platforms").to_string()),
                    )
                    .map(|row| {
                        let editable = !matches!(
                            task.stage,
                            TaskStage::Uploading | TaskStage::Completed
                        );
                        if editable {
                            row.children(PublishPlatform::ALL.into_iter().enumerate().map(
                                |(pi, p)| {
                                    let on = task.publish_platforms.contains(&p);
                                    let name = t!(p.label_key()).to_string();
                                    let task_id = task.id.clone();
                                    platform_pill(("q-plat", idx * 8 + pi), name, on, theme)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_task_platform(&task_id, p, cx);
                                        }))
                                },
                            ))
                        } else if task.publish_platforms.is_empty() {
                            row.child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(t!("studio.platforms_none").to_string()),
                            )
                        } else {
                            row.children(task.publish_platforms.iter().map(|p| {
                                let name = t!(p.label_key()).to_string();
                                skill_detail_pill(format!("✓ {name}"), false, theme)
                            }))
                        }
                    }),
            )
            // Blocked callout with immediate recovery actions
            .when_some(task.blocked.clone(), |el, block| {
                let id_r = id_resume.clone();
                let id_n = id_next.clone();
                el.child(
                    v_flex()
                        .p_2p5()
                        .gap_2()
                        .rounded(theme.radius)
                        .bg(theme.warning.opacity(0.12))
                        .border_1()
                        .border_color(theme.warning.opacity(0.45))
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .text_xs()
                                .text_color(theme.warning)
                                .child(Icon::new(IconName::TriangleAlert).xsmall())
                                .child(
                                    div()
                                        .font_medium()
                                        .child(format!(
                                            "{}：{}",
                                            stage_label(block.stage),
                                            block.reason
                                        )),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .child(
                                    Button::new(("blk-resume", idx))
                                        .xsmall()
                                        .primary()
                                        .label(t!("studio.resume_stage").to_string())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.resume_task(&id_r, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("blk-next", idx))
                                        .xsmall()
                                        .outline()
                                        .label(t!("studio.next_stage").to_string())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.advance_task_stage(&id_n, window, cx);
                                        })),
                                ),
                        ),
                )
            })
            // Failed / Paused recovery bar
            .when(matches!(task.stage, TaskStage::Failed | TaskStage::Paused), |el| {
                let id_r = id_resume.clone();
                el.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .when_some(task.last_error.clone(), |row, err| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(theme.danger)
                                    .truncate()
                                    .child(err),
                            )
                        })
                        .child(
                            Button::new(("retry-task", idx))
                                .xsmall()
                                .outline()
                                .icon(IconName::RefreshCw)
                                .label(
                                    t!(if is_failed {
                                        "studio.retry_stage"
                                    } else {
                                        "studio.resume_stage"
                                    })
                                    .to_string(),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.resume_task(&id_r, window, cx);
                                })),
                        ),
                )
            })
            // Output artifact pills (MP4, 9:16 + 16:9 covers, saved drafts)
            .when(
                mp4_path.is_some()
                    || cover_v.is_some()
                    || cover_h.is_some()
                    || !task.outputs.uploaded_drafts.is_empty(),
                |el| {
                    el.child(
                        h_flex()
                            .gap_1p5()
                            .flex_wrap()
                            .when_some(mp4_path, |row, path| {
                                row.child(
                                    Button::new(("out-mp4", idx))
                                        .xsmall()
                                        .outline()
                                        .icon(Lucide::Video)
                                        .label("MP4")
                                        .on_click(move |_, _, _| {
                                            library::reveal_in_file_manager(&path);
                                        }),
                                )
                            })
                            .when_some(cover_v, |row, path| {
                                row.child(
                                    Button::new(("out-cov-v", idx))
                                        .xsmall()
                                        .outline()
                                        .icon(Lucide::Image)
                                        .label("9:16 封面")
                                        .on_click(move |_, _, _| {
                                            library::reveal_in_file_manager(&path);
                                        }),
                                )
                            })
                            .when_some(cover_h, |row, path| {
                                row.child(
                                    Button::new(("out-cov-h", idx))
                                        .xsmall()
                                        .outline()
                                        .icon(Lucide::Image)
                                        .label("16:9 封面")
                                        .on_click(move |_, _, _| {
                                            library::reveal_in_file_manager(&path);
                                        }),
                                )
                            })
                            .when(can_regen_cover, |row| {
                                let id_cov = id_regen_cover.clone();
                                row.child(
                                    Button::new(("out-cov-regen", idx))
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::RefreshCw)
                                        .label(t!("studio.regenerate_cover").to_string())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.regenerate_cover(&id_cov, window, cx);
                                        })),
                                )
                            })
                            .when(!task.outputs.uploaded_drafts.is_empty(), |row| {
                                let names = task
                                    .outputs
                                    .uploaded_drafts
                                    .iter()
                                    .map(|p| t!(p.label_key()).to_string())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                row.child(subtle_feature_pill(
                                    t!("studio.draft_saved_tag", platforms = names).to_string(),
                                    theme,
                                ))
                            }),
                    )
                },
            )
            .into_any_element()
    }
}

impl Render for QueuePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let left_width = (viewport.width * 0.44).max(px(380.));
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(self.render_skill_banner(cx))
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("studio-columns")
                        .with_state(&self.columns)
                        .child(
                            resizable_panel()
                                .size(left_width)
                                .child(self.render_terminal_pane(cx)),
                        )
                        .child(resizable_panel().child(self.render_right_pane(cx))),
                ),
            )
    }
}

fn env_pill(label: &str, ok: bool, theme: &gpui_kit::component::Theme) -> AnyElement {
    h_flex()
        .flex_none()
        .h(px(22.))
        .px_2()
        .gap_1p5()
        .items_center()
        .rounded(theme.radius)
        .border_1()
        .text_xs()
        .when(ok, |el| {
            el.border_color(theme.border)
                .bg(theme.muted.opacity(0.35))
                .text_color(theme.foreground.opacity(0.85))
                .child(div().size(px(5.)).rounded_full().bg(theme.success))
        })
        .when(!ok, |el| {
            el.border_color(theme.border.opacity(0.65))
                .text_color(theme.muted_foreground)
                .child(
                    div()
                        .size(px(5.))
                        .rounded_full()
                        .bg(theme.warning.opacity(0.75)),
                )
        })
        .child(label.to_string())
        .into_any_element()
}

/// Refined toggleable platform chip: uses soft tinted primary highlight instead of blinding
/// solid-white primary buttons, keeping visual focus on the true action CTAs.
fn platform_pill(
    id: impl Into<ElementId>,
    name: String,
    selected: bool,
    theme: &gpui_kit::component::Theme,
) -> Stateful<Div> {
    h_flex()
        .id(id)
        .flex_none()
        .h(px(24.))
        .px_2()
        .gap_1()
        .items_center()
        .rounded(theme.radius)
        .border_1()
        .cursor_pointer()
        .text_xs()
        .when(selected, |el| {
            el.border_color(theme.foreground.opacity(0.35))
                .bg(theme.foreground.opacity(0.10))
                .text_color(theme.foreground)
                .font_medium()
                .child(
                    div()
                        .text_size(px(10.))
                        .font_bold()
                        .text_color(theme.foreground.opacity(0.85))
                        .child("✓"),
                )
        })
        .when(!selected, |el| {
            el.border_color(theme.border)
                .bg(theme.muted.opacity(0.2))
                .text_color(theme.muted_foreground)
                .hover(|h| h.bg(theme.muted.opacity(0.45)))
        })
        .child(name)
}

/// Restrained, high-contrast status badge for queue cards (avoids loud solid-color tags).
fn queue_stage_pill(stage: TaskStage, theme: &gpui_kit::component::Theme) -> AnyElement {
    let label = stage_label(stage);
    let base = h_flex()
        .flex_none()
        .h(px(22.))
        .px_2()
        .gap_1p5()
        .items_center()
        .rounded_full()
        .border_1()
        .text_xs()
        .font_medium();

    match stage {
        TaskStage::Scaffolding
        | TaskStage::Producing
        | TaskStage::Exporting
        | TaskStage::CoverGenerating
        | TaskStage::Uploading => base
            .border_color(theme.foreground.opacity(0.2))
            .bg(theme.muted.opacity(0.55))
            .text_color(theme.foreground)
            .child(div().size(px(5.5)).rounded_full().bg(theme.success))
            .child(label),
        TaskStage::Completed => base
            .border_color(theme.success.opacity(0.32))
            .bg(theme.success.opacity(0.10))
            .text_color(theme.success)
            .child(div().size(px(5.5)).rounded_full().bg(theme.success))
            .child(label),
        TaskStage::Blocked => base
            .border_color(theme.warning.opacity(0.38))
            .bg(theme.warning.opacity(0.12))
            .text_color(theme.warning)
            .child(div().size(px(5.5)).rounded_full().bg(theme.warning))
            .child(label),
        TaskStage::Failed => base
            .border_color(theme.danger.opacity(0.38))
            .bg(theme.danger.opacity(0.12))
            .text_color(theme.danger)
            .child(div().size(px(5.5)).rounded_full().bg(theme.danger))
            .child(label),
        TaskStage::Queued | TaskStage::Paused | TaskStage::Draft => base
            .border_color(theme.border)
            .bg(theme.muted.opacity(0.32))
            .text_color(theme.muted_foreground)
            .child(
                div()
                    .size(px(5.5))
                    .rounded_full()
                    .bg(theme.muted_foreground.opacity(0.55)),
            )
            .child(label),
    }
    .into_any_element()
}

/// Calm, low-saturation status pill for automated pipeline features on candidate cards.
fn subtle_feature_pill(label: String, theme: &gpui_kit::component::Theme) -> AnyElement {
    h_flex()
        .flex_none()
        .h(px(20.))
        .px_1p5()
        .gap_1()
        .items_center()
        .rounded(px(4.))
        .border_1()
        .border_color(theme.success.opacity(0.32))
        .bg(theme.success.opacity(0.08))
        .text_size(px(11.))
        .text_color(theme.success.opacity(0.9))
        .child(label)
        .into_any_element()
}

fn map_stage_progress(stage: TaskStage, sub_percent: u8) -> u8 {
    let (start, end) = match stage {
        TaskStage::Producing => (10u16, 62u16),
        TaskStage::Exporting => (65u16, 80u16),
        TaskStage::CoverGenerating => (82u16, 88u16),
        TaskStage::Uploading => (90u16, 99u16),
        _ => return stage.base_percent(),
    };
    let span = end.saturating_sub(start);
    (start + span * u16::from(sub_percent.min(100)) / 100) as u8
}

fn stage_label(stage: TaskStage) -> String {
    let key = match stage {
        TaskStage::Draft => "studio.stage_draft",
        TaskStage::Queued => "studio.stage_queued",
        TaskStage::Scaffolding => "studio.stage_scaffolding",
        TaskStage::Producing => "studio.stage_producing",
        TaskStage::Exporting => "studio.stage_exporting",
        TaskStage::CoverGenerating => "studio.stage_cover",
        TaskStage::Uploading => "studio.stage_uploading",
        TaskStage::Completed => "studio.stage_completed",
        TaskStage::Blocked => "studio.stage_blocked",
        TaskStage::Failed => "studio.stage_failed",
        TaskStage::Paused => "studio.stage_paused",
    };
    t!(key).to_string()
}

fn stage_status_text(stage: TaskStage) -> String {
    let key = match stage {
        TaskStage::Queued => "studio.status_queued",
        TaskStage::Scaffolding => "studio.status_scaffolding",
        TaskStage::Producing => "studio.status_producing",
        TaskStage::Exporting => "studio.status_exporting",
        TaskStage::CoverGenerating => "studio.status_cover",
        TaskStage::Uploading => "studio.status_uploading",
        TaskStage::Completed => "studio.stage_completed",
        TaskStage::Blocked => "studio.stage_blocked",
        TaskStage::Failed => "studio.stage_failed",
        TaskStage::Paused => "studio.status_paused",
        TaskStage::Draft => "studio.stage_draft",
    };
    t!(key).to_string()
}

/// Crisp, flat metadata pill used inside the expanded skill details card.
fn skill_detail_pill(
    label: impl Into<SharedString>,
    mono: bool,
    theme: &gpui_kit::component::Theme,
) -> AnyElement {
    let label = label.into();
    h_flex()
        .flex_none()
        .h(px(22.))
        .px_2()
        .items_center()
        .rounded(px(4.))
        .border_1()
        .border_color(theme.border.opacity(0.85))
        .bg(theme.muted.opacity(0.28))
        .text_xs()
        .text_color(theme.foreground.opacity(0.88))
        .when(mono, |el| el.font_family(theme.mono_font_family.clone()))
        .child(label)
        .into_any_element()
}

/// Shortens a filesystem path by replacing the user's home directory prefix with `~`.
fn tidy_home_path(path: &Path) -> String {
    if let Some(home) = dirs::home_dir() {
        if let Ok(rel) = path.strip_prefix(&home) {
            return if rel.as_os_str().is_empty() {
                "~".to_string()
            } else {
                format!("~/{}", rel.display())
            };
        }
    }
    path.display().to_string()
}

/// Strips trailing duration/meta parentheticals like ` (30–60 s)` or ` (2–3 min, often no narration)`
/// so genre pills stay concise and scannable.
fn short_genre_label(raw: &str) -> String {
    let trimmed = raw.trim();
    for (open, close) in [('(', ')'), ('（', '）')] {
        if let Some(body) = trimmed.strip_suffix(close) {
            if let Some(idx) = body.rfind(open) {
                let head = body[..idx].trim();
                if !head.is_empty() {
                    return head.to_string();
                }
            }
        }
    }
    trimmed.to_string()
}

/// Strips trailing colons (`:` / `：`) from localized field labels for tabular alignment.
fn clean_field_label(raw: &str) -> String {
    raw.trim_end_matches(|c: char| c == ':' || c == '：' || c.is_whitespace())
        .to_string()
}

fn clip_text(text: &str, max_chars: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max_chars {
        one_line
    } else {
        let mut s: String = one_line.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}
