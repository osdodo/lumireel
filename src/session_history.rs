//! Session history management panel, inspired by `syro`'s `SessionPanel`.
//!
//! Renders over the terminal area (inside both the Editor's `AgentPanel` and Task Studio's
//! Planner terminal) with async background scanning, live search, agent filtering, resume,
//! fresh-context handoff, single delete with confirmation, and batch multi-select delete.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::SystemTime,
};

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement as _,
    tag::Tag,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

use crate::{
    history::{self, Session, SessionAgent},
    library,
    ui::dialog_footer,
};

/// Actions the session history panel asks its host terminal panel to perform.
pub enum SessionHistoryEvent {
    /// Re-enter the exact past session using the agent's native resume flag.
    Resume(Session),
    /// Start a fresh session with the session's agent, seeded with a compact context handoff.
    StartWithHandoff(Session, String),
    /// Return to the live terminal view.
    Close,
    /// About to open a modal dialog; host should hide any native views (such as the preview
    /// WebView) that would otherwise cover the dialog.
    DialogOpening,
}

impl EventEmitter<SessionHistoryEvent> for SessionHistoryView {}

pub struct SessionHistoryView {
    project: Option<PathBuf>,
    sessions: Vec<Session>,
    scanned: bool,
    scanning: bool,
    query: String,
    agent_filter: Option<SessionAgent>,
    picking: bool,
    chosen: HashSet<String>,
    search_input: Entity<InputState>,
    _search_sub: Subscription,
    _scan_task: Option<Task<()>>,
    focus: FocusHandle,
}

impl SessionHistoryView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("history.search_placeholder").to_string())
        });
        let _search_sub = cx.subscribe(&search_input, |this, input, _event: &InputEvent, cx| {
            let next = input.read(cx).value().to_string();
            if this.query != next {
                this.query = next;
                cx.notify();
            }
        });
        Self {
            project: None,
            sessions: Vec::new(),
            scanned: false,
            scanning: false,
            query: String::new(),
            agent_filter: None,
            picking: false,
            chosen: HashSet::new(),
            search_input,
            _search_sub,
            _scan_task: None,
            focus: cx.focus_handle(),
        }
    }

    /// Rebuild placeholder text after a runtime locale switch.
    pub fn sync_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.query.clone();
        self.search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("history.search_placeholder").to_string())
                .default_value(current)
        });
        self._search_sub =
            cx.subscribe(&self.search_input, |this, input, _event: &InputEvent, cx| {
                let next = input.read(cx).value().to_string();
                if this.query != next {
                    this.query = next;
                    cx.notify();
                }
            });
        cx.notify();
    }

    /// Point the panel at `dir` and kick off a fresh background scan.
    pub fn open_for(&mut self, dir: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.project.as_deref() != Some(dir);
        self.project = Some(dir.to_path_buf());
        if changed {
            self.sessions.clear();
            self.scanned = false;
            self.agent_filter = None;
            self.picking = false;
            self.chosen.clear();
            self.query.clear();
            self.search_input
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.refresh(cx);
        let focus = self.search_input.read(cx).focus_handle(cx).clone();
        focus.focus(window, cx);
    }

    /// Scan transcripts for the current project off the UI thread.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.project.clone() else {
            self.sessions.clear();
            self.scanned = true;
            self.scanning = false;
            cx.notify();
            return;
        };
        self.scanning = true;
        self._scan_task = Some(cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move { history::list(&dir) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.sessions = found;
                // Drop chosen ids that no longer exist.
                let live: HashSet<String> = this.sessions.iter().map(|s| s.id.clone()).collect();
                this.chosen.retain(|id| live.contains(id));
                this.scanned = true;
                this.scanning = false;
                this._scan_task = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn filtered_sessions(&self) -> Vec<&Session> {
        self.sessions
            .iter()
            .filter(|s| self.agent_filter.is_none_or(|a| s.agent == a))
            .filter(|s| history::matches_query(s, &self.query))
            .collect()
    }

    fn available_agents(&self) -> Vec<SessionAgent> {
        let mut agents = Vec::new();
        for s in &self.sessions {
            if !agents.contains(&s.agent) {
                agents.push(s.agent);
            }
        }
        agents
    }

    fn toggle_chosen(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.chosen.remove(id) {
            self.chosen.insert(id.to_string());
        }
        cx.notify();
    }

    fn toggle_select_all_visible(&mut self, cx: &mut Context<Self>) {
        let visible_ids: Vec<String> = self
            .filtered_sessions()
            .into_iter()
            .map(|s| s.id.clone())
            .collect();
        let all_selected = !visible_ids.is_empty()
            && visible_ids.iter().all(|id| self.chosen.contains(id));
        if all_selected {
            for id in visible_ids {
                self.chosen.remove(&id);
            }
        } else {
            for id in visible_ids {
                self.chosen.insert(id);
            }
        }
        cx.notify();
    }

    fn start_handoff(&mut self, session: Session, cx: &mut Context<Self>) {
        let seed = history::handoff(&session).unwrap_or_else(|| {
            format!("Continuing previous session: {}", session.title)
        });
        cx.emit(SessionHistoryEvent::StartWithHandoff(session, seed));
    }

    fn confirm_delete_one(
        &mut self,
        session: Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        let title = t!("history.delete_title").to_string();
        let body = t!("history.delete_body", title = session.title).to_string();
        let confirm = t!("settings.delete").to_string();
        cx.emit(SessionHistoryEvent::DialogOpening);
        window.open_dialog(cx, move |dialog, _, cx| {
            let weak = weak.clone();
            let session = session.clone();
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
                    Button::new("confirm-delete-session")
                        .danger()
                        .label(confirm.clone()),
                ))
                .on_ok(move |_, _, cx| {
                    let _ = history::delete(&session);
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| this.refresh(cx));
                    }
                    true
                })
        });
    }

    fn confirm_delete_chosen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let targets: Vec<Session> = self
            .sessions
            .iter()
            .filter(|s| self.chosen.contains(&s.id))
            .cloned()
            .collect();
        if targets.is_empty() {
            return;
        }
        let count = targets.len();
        let weak = cx.entity().downgrade();
        let title = t!("history.delete_many_title", count = count).to_string();
        let body = t!("history.delete_many_body", count = count).to_string();
        let confirm = t!("settings.delete").to_string();
        cx.emit(SessionHistoryEvent::DialogOpening);
        window.open_dialog(cx, move |dialog, _, cx| {
            let weak = weak.clone();
            let targets = targets.clone();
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
                    Button::new("confirm-delete-sessions")
                        .danger()
                        .label(confirm.clone()),
                ))
                .on_ok(move |_, _, cx| {
                    for session in &targets {
                        let _ = history::delete(session);
                    }
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| {
                            this.chosen.clear();
                            this.picking = false;
                            this.refresh(cx);
                        });
                    }
                    true
                })
        });
    }

    fn render_session_card(
        &self,
        idx: usize,
        session: &Session,
        now: SystemTime,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let selected = self.chosen.contains(&session.id);

        let mut meta_parts = vec![session.agent.display().to_string()];
        if session.messages > 0 {
            meta_parts.push(t!("history.messages", count = session.messages).to_string());
        }
        meta_parts.push(library::ago(session.updated, now));
        if let Some(model) = &session.model {
            meta_parts.push(model.clone());
        }

        let id_pick = session.id.clone();
        let id_row_pick = session.id.clone();
        let session_resume = session.clone();
        let session_handoff = session.clone();
        let session_delete = session.clone();
        let picking = self.picking;

        v_flex()
            .id(("hist-card", idx))
            .p_2p5()
            .gap_1p5()
            .rounded(theme.radius)
            .border_1()
            .border_color(if picking && selected {
                theme.primary
            } else {
                theme.border
            })
            .bg(if picking && selected {
                theme.primary.opacity(0.08)
            } else {
                theme.sidebar.opacity(0.45)
            })
            .when(picking, |el| {
                el.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_chosen(&id_row_pick, cx);
                }))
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
                            .when(picking, |row| {
                                row.child(
                                    div()
                                        .id(("hist-sel", idx))
                                        .flex_none()
                                        .size(px(16.))
                                        .rounded(px(4.))
                                        .border_1()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(10.))
                                        .font_bold()
                                        .when(selected, |b| {
                                            b.border_color(theme.primary)
                                                .bg(theme.primary)
                                                .text_color(theme.primary_foreground)
                                                .child("✓")
                                        })
                                        .when(!selected, |b| {
                                            b.border_color(theme.border).bg(theme.background)
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_chosen(&id_pick, cx);
                                            cx.stop_propagation();
                                        })),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .font_medium()
                                    .truncate()
                                    .child(session.title.clone()),
                            ),
                    )
                    .when(!picking, |row| {
                        row.child(
                            h_flex()
                                .flex_none()
                                .gap_1()
                                .items_center()
                                .child(
                                    Button::new(("hist-resume", idx))
                                        .xsmall()
                                        .primary()
                                        .icon(Lucide::Play)
                                        .label(t!("history.resume").to_string())
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(SessionHistoryEvent::Resume(
                                                session_resume.clone(),
                                            ));
                                        })),
                                )
                                .child(
                                    Button::new(("hist-handoff", idx))
                                        .xsmall()
                                        .outline()
                                        .icon(Lucide::Sparkles)
                                        .tooltip(t!("history.handoff_tooltip").to_string())
                                        .label(t!("history.handoff").to_string())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.start_handoff(session_handoff.clone(), cx);
                                        })),
                                )
                                .child(
                                    Button::new(("hist-del", idx))
                                        .xsmall()
                                        .ghost()
                                        .icon(Lucide::Trash)
                                        .tooltip(t!("settings.delete").to_string())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.confirm_delete_one(
                                                session_delete.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                    }),
            )
            .when(!session.preview.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .truncate()
                        .child(session.preview.clone()),
                )
            })
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .flex_wrap()
                    .child(Tag::secondary().small().child(session.agent.display()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .truncate()
                            .child(meta_parts[1..].join(" · ")),
                    ),
            )
            .into_any_element()
    }
}

impl Render for SessionHistoryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let now = SystemTime::now();
        let filtered: Vec<Session> = self.filtered_sessions().into_iter().cloned().collect();
        let total = self.sessions.len();
        let shown = filtered.len();
        let agents = self.available_agents();
        let all_visible_selected =
            !filtered.is_empty() && filtered.iter().all(|s| self.chosen.contains(&s.id));

        let summary = if self.scanning && !self.scanned {
            t!("history.scanning").to_string()
        } else if shown == total {
            t!("history.count", count = total).to_string()
        } else {
            t!("history.count_filtered", shown = shown, total = total).to_string()
        };

        v_flex()
            .id("session-history-view")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.emit(SessionHistoryEvent::Close);
                    cx.stop_propagation();
                }
            }))
            .size_full()
            .bg(theme.background)
            // Toolbar
            .child(
                h_flex()
                    .flex_none()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar.opacity(0.6))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .child(t!("agent.history").to_string()),
                            )
                            .child(div().text_xs().text_color(muted).child(summary)),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .items_center()
                            .when(self.picking, |bar| {
                                bar.child(
                                    Button::new("hist-select-all")
                                        .xsmall()
                                        .ghost()
                                        .label(
                                            t!(if all_visible_selected {
                                                "history.deselect_all"
                                            } else {
                                                "history.select_all"
                                            })
                                            .to_string(),
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_select_all_visible(cx);
                                        })),
                                )
                                .child(
                                    Button::new("hist-del-chosen")
                                        .xsmall()
                                        .danger()
                                        .disabled(self.chosen.is_empty())
                                        .label(
                                            t!("history.delete_chosen", count = self.chosen.len())
                                                .to_string(),
                                        )
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm_delete_chosen(window, cx);
                                        })),
                                )
                            })
                            .when(total > 0, |bar| {
                                bar.child(
                                    Button::new("hist-pick")
                                        .xsmall()
                                        .outline()
                                        .label(
                                            t!(if self.picking {
                                                "history.done"
                                            } else {
                                                "history.select"
                                            })
                                            .to_string(),
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.picking = !this.picking;
                                            this.chosen.clear();
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                Button::new("hist-refresh")
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::RefreshCw)
                                    .loading(self.scanning)
                                    .tooltip(t!("history.refresh").to_string())
                                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                            )
                            .child(
                                Button::new("hist-close")
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Close)
                                    .tooltip(t!("history.back_to_terminal").to_string())
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(SessionHistoryEvent::Close);
                                    })),
                            ),
                    ),
            )
            // Search + Agent filter strip
            .child(
                v_flex()
                    .flex_none()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        Input::new(&self.search_input)
                            .small()
                            .bordered(false)
                            .focus_bordered(false),
                    )
                    .when(agents.len() > 1, |el| {
                        el.child(
                            h_flex()
                                .gap_1()
                                .flex_wrap()
                                .child(
                                    Button::new("hist-agent-all")
                                        .xsmall()
                                        .map(|b| {
                                            if self.agent_filter.is_none() {
                                                b.primary()
                                            } else {
                                                b.outline()
                                            }
                                        })
                                        .label(t!("history.all_agents").to_string())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.agent_filter = None;
                                            cx.notify();
                                        })),
                                )
                                .children(agents.into_iter().enumerate().map(|(i, agent)| {
                                    let active = self.agent_filter == Some(agent);
                                    Button::new(("hist-agent", i))
                                        .xsmall()
                                        .map(|b| if active { b.primary() } else { b.outline() })
                                        .label(agent.display())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.agent_filter = Some(agent);
                                            cx.notify();
                                        }))
                                })),
                        )
                    }),
            )
            // Scrollable session list
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_3()
                    .overflow_y_scrollbar()
                    .child(if filtered.is_empty() {
                        v_flex()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .py_10()
                            .text_xs()
                            .text_color(muted)
                            .child(Icon::new(IconName::Inbox).size_6().text_color(muted))
                            .child(if self.scanning && !self.scanned {
                                t!("history.scanning").to_string()
                            } else if self.sessions.is_empty() {
                                t!("agent.no_history").to_string()
                            } else {
                                t!("history.no_match").to_string()
                            })
                            .into_any_element()
                    } else {
                        let mut list = v_flex().gap_2();
                        for (idx, session) in filtered.iter().enumerate() {
                            list = list.child(self.render_session_card(idx, session, now, cx));
                        }
                        list.into_any_element()
                    }),
            )
    }
}
