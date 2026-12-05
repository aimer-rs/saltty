//! Native OS desktop notifications for terminal tabs backed by `aimer::notification::Notifier`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use aimer::WindowId;
use aimer::notification::{Notification, NotificationEvent, NotificationId, Notifier};

use crate::terminal::TerminalNotification;

const MAX_TRACKED_NOTIFICATIONS: usize = 64;
const MAX_PENDING_CLICKS: usize = 16;

/// Identifies the exact window and tab that originated a desktop notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NotificationTarget {
    pub(crate) window_id: WindowId,
    pub(crate) tab_id: u64,
}

thread_local! {
    static SHARED_NOTIFIER: RefCell<Option<Rc<RefCell<DesktopNotifier>>>> =
        const { RefCell::new(None) };
}

/// Returns the main-thread shared [`DesktopNotifier`], initializing `aimer::notification::Notifier`
/// and requesting OS notification permission once per process.
pub(crate) fn shared_notifier() -> Rc<RefCell<DesktopNotifier>> {
    SHARED_NOTIFIER.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(existing) = guard.as_ref() {
            return Rc::clone(existing);
        }
        let notifier = Rc::new(RefCell::new(DesktopNotifier::new()));
        *guard = Some(Rc::clone(&notifier));
        notifier
    })
}

/// Manages OS desktop notification delivery and click-to-focus window/tab routing on the UI thread.
pub(crate) struct DesktopNotifier {
    notifier: Option<Notifier>,
    next_id: u64,
    id_to_target: VecDeque<(NotificationId, NotificationTarget)>,
    clicked_ids: Arc<Mutex<Vec<NotificationId>>>,
    clicked_version: Arc<AtomicU64>,
    synced_clicked_version: u64,
    pending_targets: VecDeque<NotificationTarget>,
    #[cfg(test)]
    dispatched: Vec<(NotificationTarget, String, String)>,
}

impl DesktopNotifier {
    fn new() -> Self {
        let clicked_ids = Arc::new(Mutex::new(Vec::new()));
        let clicked_version = Arc::new(AtomicU64::new(0));

        let clicked_bg = Arc::clone(&clicked_ids);
        let ver_bg = Arc::clone(&clicked_version);

        // In headless tests or non-bundle binaries `Notifier::build` may return `Unsupported`
        // or `Platform`; degrade gracefully without panicking.
        let notifier = if cfg!(test) {
            None
        } else {
            Notifier::new()
                .on_event(move |event| {
                    if let NotificationEvent::Clicked(id) = event {
                        if let Ok(mut queue) = clicked_bg.lock() {
                            queue.push(id);
                        }
                        ver_bg.fetch_add(1, Ordering::Release);
                        aimer::events::window::request_animation_frame();
                    }
                })
                .build()
                .ok()
        };

        if let Some(n) = &notifier {
            n.request_permission(Box::new(|_| {}));
        }

        Self {
            notifier,
            next_id: 1,
            id_to_target: VecDeque::with_capacity(MAX_TRACKED_NOTIFICATIONS),
            clicked_ids,
            clicked_version,
            synced_clicked_version: 0,
            pending_targets: VecDeque::with_capacity(MAX_PENDING_CLICKS),
            #[cfg(test)]
            dispatched: Vec::new(),
        }
    }

    /// Posts a desktop notification for `target`, falling back to `tab_title` or `"Saltty"`
    /// when the terminal sequence omitted a title.
    pub(crate) fn notify(
        &mut self,
        target: NotificationTarget,
        tab_title: &str,
        notif: &TerminalNotification,
    ) -> Option<NotificationId> {
        let id = NotificationId(self.next_id);
        let (title, body) = resolve_notification_text(tab_title, notif)?;
        self.next_id = self.next_id.wrapping_add(1).max(1);

        let mut msg = Notification::new(id).title(title.clone());
        if !body.is_empty() {
            msg = msg.body(body.clone());
        }

        if let Some(n) = &self.notifier {
            let _ = n.show(&msg);
        }

        if self.id_to_target.len() >= MAX_TRACKED_NOTIFICATIONS {
            self.id_to_target.pop_front();
        }
        self.id_to_target.push_back((id, target));

        #[cfg(test)]
        self.dispatched.push((target, title, body));

        Some(id)
    }

    /// Lock-free check for whether any clicked notification is waiting to be routed to `window_id`
    /// or needs its target window focused.
    #[inline]
    pub(crate) fn has_pending_clicks(&self) -> bool {
        self.clicked_version.load(Ordering::Acquire) != self.synced_clicked_version
            || !self.pending_targets.is_empty()
    }

    /// Drains newly clicked notification IDs from the OS callback queue, focuses their target
    /// windows, and claims the latest clicked `tab_id` belonging to `window_id` without
    /// consuming clicks meant for other windows.
    pub(crate) fn claim_clicked_tab_for(&mut self, window_id: WindowId) -> Option<u64> {
        self.drain_clicked_ids();

        let mut matched_tab = None;
        let mut remaining = VecDeque::with_capacity(self.pending_targets.len());
        while let Some(target) = self.pending_targets.pop_front() {
            if target.window_id == window_id {
                matched_tab = Some(target.tab_id);
            } else {
                remaining.push_back(target);
            }
        }
        self.pending_targets = remaining;
        matched_tab
    }

    fn drain_clicked_ids(&mut self) {
        let ver = self.clicked_version.load(Ordering::Acquire);
        if ver == self.synced_clicked_version {
            return;
        }
        self.synced_clicked_version = ver;
        let ids = match self.clicked_ids.lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(_) => return,
        };
        for id in ids {
            if let Some(&(_, target)) = self
                .id_to_target
                .iter()
                .rev()
                .find(|(tracked_id, _)| *tracked_id == id)
            {
                // Un-minimize and bring the originating window to the front immediately so
                // even if another window ran this update pass, the target window wakes up.
                target.window_id.set_minimized(false);
                target.window_id.focus();
                if self.pending_targets.len() >= MAX_PENDING_CLICKS {
                    self.pending_targets.pop_front();
                }
                self.pending_targets.push_back(target);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn take_dispatched_for_test(&mut self) -> Vec<(NotificationTarget, String, String)> {
        std::mem::take(&mut self.dispatched)
    }

    #[cfg(test)]
    pub(crate) fn last_notification_id_for_test(&self) -> Option<NotificationId> {
        self.id_to_target.back().map(|(id, _)| *id)
    }

    #[cfg(test)]
    pub(crate) fn simulate_click_for_test(&self, id: NotificationId) {
        self.clicked_ids
            .lock()
            .expect("clicked_ids mutex poisoned")
            .push(id);
        self.clicked_version.fetch_add(1, Ordering::Release);
    }
}

/// Resolves `(title, body)` for a terminal notification, returning `None` if both are empty.
pub(crate) fn resolve_notification_text(
    tab_title: &str,
    notif: &TerminalNotification,
) -> Option<(String, String)> {
    let explicit_title = notif
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let body = notif.body.trim();
    if explicit_title.is_none() && body.is_empty() {
        return None;
    }
    let fallback_tab = tab_title.trim();
    let title = if let Some(t) = explicit_title {
        t.to_string()
    } else if !fallback_tab.is_empty() && fallback_tab != "~" {
        fallback_tab.to_string()
    } else {
        "Saltty".to_string()
    };
    Some((title, body.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_title_fallback_and_ignores_blank_notifications() {
        let blank = TerminalNotification {
            title: Some("   ".to_string()),
            body: "  ".to_string(),
        };
        assert_eq!(resolve_notification_text("cargo", &blank), None);

        let body_only = TerminalNotification {
            title: None,
            body: "Task complete".to_string(),
        };
        assert_eq!(
            resolve_notification_text("claude-code", &body_only),
            Some(("claude-code".to_string(), "Task complete".to_string()))
        );
        assert_eq!(
            resolve_notification_text("~", &body_only),
            Some(("Saltty".to_string(), "Task complete".to_string()))
        );

        let explicit = TerminalNotification {
            title: Some("Codex".to_string()),
            body: "Ready for review".to_string(),
        };
        assert_eq!(
            resolve_notification_text("ignored", &explicit),
            Some(("Codex".to_string(), "Ready for review".to_string()))
        );
    }

    #[test]
    fn routes_clicked_notification_to_matching_window_and_tab_only() {
        let mut notifier = DesktopNotifier::new();
        let secondary_window = aimer::NewWindow::new()
            .builder(|_| aimer::SizedBox::new())
            .open();
        // Clear the synthetic `Open` command from the global window queue.
        let _ = aimer::quiver::windows::host::drain();

        let notif = TerminalNotification {
            title: Some("Agent".to_string()),
            body: "Done".to_string(),
        };
        let target_win2 = NotificationTarget {
            window_id: secondary_window,
            tab_id: 2,
        };
        let id = notifier
            .notify(target_win2, "~", &notif)
            .expect("non-empty notification should produce an id");
        assert!(!notifier.has_pending_clicks());

        notifier.simulate_click_for_test(id);
        assert!(notifier.has_pending_clicks());

        // Main window claiming must NOT steal the click belonging to `secondary_window`,
        // but draining it immediately queues un-minimize + focus for `secondary_window`.
        assert_eq!(notifier.claim_clicked_tab_for(WindowId::MAIN), None);
        assert!(notifier.has_pending_clicks());

        let commands = aimer::quiver::windows::host::drain();
        assert!(
            commands.iter().any(|req| matches!(
                req,
                aimer::quiver::windows::host::Request::Command(
                    win,
                    aimer::quiver::windows::host::WindowCommand::Focus
                ) if *win == secondary_window
            )),
            "clicking a notification should queue WindowCommand::Focus for the originating window"
        );

        // Secondary window claims its exact tab_id and clears the pending queue.
        assert_eq!(notifier.claim_clicked_tab_for(secondary_window), Some(2));
        assert!(!notifier.has_pending_clicks());
    }
}
