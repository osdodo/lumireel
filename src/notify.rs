//! System native notifications and in-app toast notifications, modeled after `syro`.
//!
//! Call [`init_identity`] once on app startup; GPUI silently drops OS notifications when the app
//! has not registered a bundle identifier and display name.

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::{Notification, NotificationType};
use gpui_kit::{
    App, InteractiveElement as _, IntoElement as _, ParentElement as _, SharedString, Styled as _,
    SystemNotification, Window, div,
};

/// Matches `CFBundleIdentifier` in `scripts/bundle-macos.sh`.
pub const BUNDLE_ID: &str = "com.osdodo.lumireel";
pub const APP_NAME: &str = "lumireel";

/// Register lumireel's identity with the OS notification center.
pub fn init_identity(cx: &mut App) {
    cx.set_app_identity(BUNDLE_ID, APP_NAME);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyKind {
    Blocked,
    Completed,
    Failed,
    Info,
}

/// Tag used to coalesce/replace OS notifications belonging to the same task.
pub fn task_tag(task_id: &str) -> String {
    format!("lumireel/task/{task_id}")
}

/// Whether we should fire an OS-level notification.
///
/// Follows `syro`'s anti-noise rule: if the user already has the app focused AND is looking at
/// the Task Studio view, skip the OS banner (the in-app toast + highlighted card already shows it).
pub fn wants_system_notification(window_active: bool, watching_studio: bool) -> bool {
    !(window_active && watching_studio)
}

/// Send an in-app toast notification and (when the user isn't actively watching the studio view)
/// an OS native notification.
pub fn notify_task(
    task_id: &str,
    kind: NotifyKind,
    title: impl Into<String>,
    body: impl Into<String>,
    watching_studio: bool,
    window: Option<&mut Window>,
    cx: &mut App,
) {
    let title = title.into();
    let body = body.into();

    if wants_system_notification(cx.active_window().is_some(), watching_studio) {
        cx.show_system_notification(SystemNotification {
            tag: task_tag(task_id).into(),
            title: title.clone().into(),
            body: body.clone().into(),
            actions: Vec::new(),
        });
    }

    if let Some(window) = window {
        let toast_type = match kind {
            NotifyKind::Blocked => NotificationType::Warning,
            NotifyKind::Completed => NotificationType::Success,
            NotifyKind::Failed => NotificationType::Error,
            NotifyKind::Info => NotificationType::Info,
        };
        let title_str = SharedString::from(title);
        let body_str = SharedString::from(body);
        let id_str = SharedString::from(format!("task-toast-{task_id}"));
        window.defer(cx, move |window, cx| {
            let title_for_view = title_str.clone();
            let body_for_view = body_str.clone();
            let id_for_view = id_str.clone();
            window.push_notification(
                Notification::new()
                    .with_type(toast_type)
                    .title(title_for_view)
                    .content(move |_, _, _| {
                        div()
                            .id(id_for_view.clone())
                            .text_sm()
                            .child(body_for_view.clone())
                            .into_any_element()
                    }),
                cx,
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppresses_os_banner_only_when_actively_watching_studio() {
        assert!(!wants_system_notification(true, true));
        assert!(wants_system_notification(true, false));
        assert!(wants_system_notification(false, true));
        assert!(wants_system_notification(false, false));
    }

    #[test]
    fn tags_coalesce_per_task() {
        assert_eq!(task_tag("t-42"), "lumireel/task/t-42");
    }
}
