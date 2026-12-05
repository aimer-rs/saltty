//! Native OS desktop notifications for terminal tabs backed by `aimer::notification::Notifier`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::Duration;

use aimer::WindowId;
use aimer::notification::{
    Notification, NotificationAction, NotificationActionId, NotificationEvent, NotificationId,
    Notifier,
};
use aimer::time::Instant;

use crate::pty::TerminalSession;
use crate::terminal::{TerminalNotification, activation_report, close_report};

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

/// Which notification of a tab one is, deciding what replaces it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    /// A notification with no name: every one is new.
    Plain,
    /// Named by the program with `OSC 99 ; i=`.
    Named(String),
    /// The tab's own "look at me", for a bell and the like. A tab has one.
    Alert,
}

/// A notification that has been shown and not yet seen to go away.
struct Tracked {
    id: NotificationId,
    target: NotificationTarget,
    source: Source,
    /// Where reports are written. Weak, so a shown notification does not keep a
    /// closed tab's shell alive.
    session: Weak<TerminalSession>,
    report_activation: bool,
    focus_on_activation: bool,
    report_close: bool,
}

impl Tracked {
    fn osc_id(&self) -> Option<&str> {
        match &self.source {
            Source::Named(id) => Some(id),
            Source::Plain | Source::Alert => None,
        }
    }

    fn report(&self, bytes: &[u8]) {
        if let Some(session) = self.session.upgrade() {
            // A shell that has exited has nobody left to tell.
            let _ = session.write_bytes(bytes);
        }
    }
}

/// Manages OS desktop notification delivery, click-to-focus window/tab routing and
/// the reports programs ask for, on the UI thread.
pub(crate) struct DesktopNotifier {
    notifier: Option<Notifier>,
    next_id: u64,
    tracked: VecDeque<Tracked>,
    events: Arc<Mutex<Vec<NotificationEvent>>>,
    events_version: Arc<AtomicU64>,
    synced_events_version: u64,
    pending_targets: VecDeque<NotificationTarget>,
    /// When to close the notifications that asked to expire.
    expiries: Vec<(Instant, NotificationId)>,
    /// Wakes the event loop for an expiry while nothing else is drawing.
    waker: Option<mpsc::Sender<Duration>>,
    #[cfg(test)]
    dispatched: Vec<(NotificationTarget, String, String)>,
    #[cfg(test)]
    closed: Vec<NotificationId>,
}

impl DesktopNotifier {
    fn new() -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_version = Arc::new(AtomicU64::new(0));

        let events_bg = Arc::clone(&events);
        let ver_bg = Arc::clone(&events_version);

        // In headless tests or non-bundle binaries `Notifier::build` may return `Unsupported`
        // or `Platform`; degrade gracefully without panicking.
        let notifier = if cfg!(test) {
            None
        } else {
            Notifier::new()
                .on_event(move |event| {
                    if matches!(
                        event,
                        NotificationEvent::Clicked(_)
                            | NotificationEvent::Action { .. }
                            | NotificationEvent::Dismissed(_)
                    ) {
                        if let Ok(mut queue) = events_bg.lock() {
                            queue.push(event);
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
            tracked: VecDeque::with_capacity(MAX_TRACKED_NOTIFICATIONS),
            events,
            events_version,
            synced_events_version: 0,
            pending_targets: VecDeque::with_capacity(MAX_PENDING_CLICKS),
            expiries: Vec::new(),
            waker: None,
            #[cfg(test)]
            dispatched: Vec::new(),
            #[cfg(test)]
            closed: Vec::new(),
        }
    }

    /// Posts a desktop notification for `target`, falling back to `tab_title` or `"Saltty"`
    /// when the terminal sequence omitted a title. Reports the program asked for are
    /// written to `session`.
    pub(crate) fn notify(
        &mut self,
        target: NotificationTarget,
        tab_title: &str,
        notif: &TerminalNotification,
        session: Option<&Arc<TerminalSession>>,
    ) -> Option<NotificationId> {
        let source = notif.id.clone().map_or(Source::Plain, Source::Named);
        self.show(target, source, tab_title, notif, session)
    }

    /// Posts the tab's own alert, replacing the one it already has.
    pub(crate) fn alert(&mut self, target: NotificationTarget, tab_title: &str, body: &str) {
        let notif = TerminalNotification {
            body: body.to_string(),
            ..TerminalNotification::default()
        };
        self.show(target, Source::Alert, tab_title, &notif, None);
    }

    fn show(
        &mut self,
        target: NotificationTarget,
        source: Source,
        tab_title: &str,
        notif: &TerminalNotification,
        session: Option<&Arc<TerminalSession>>,
    ) -> Option<NotificationId> {
        let replaced = match source {
            Source::Plain => None,
            _ => self.position(target, &source),
        };
        let id = match replaced {
            Some(pos) => self.tracked[pos].id,
            None => NotificationId(self.next_id),
        };
        let (msg, _title, _body) = Self::build(id, tab_title, notif)?;
        match replaced {
            Some(pos) => {
                self.tracked.remove(pos);
                self.expiries.retain(|(_, expiring)| *expiring != id);
            }
            None => self.next_id = self.next_id.wrapping_add(1).max(1),
        }

        if let Some(n) = &self.notifier {
            let _ = n.show(&msg);
        }

        let mut tracked = Tracked {
            id,
            target,
            source,
            session: session.map_or_else(Weak::new, Arc::downgrade),
            report_activation: notif.report_activation,
            focus_on_activation: notif.focus_on_activation,
            report_close: notif.report_close,
        };
        // macOS does not say when a notification is swiped away, which the
        // protocol wants declared at once.
        if tracked.report_close && cfg!(target_os = "macos") {
            tracked.report(&close_report(tracked.osc_id(), true));
            tracked.report_close = false;
        }
        if self.tracked.len() >= MAX_TRACKED_NOTIFICATIONS {
            self.tracked.pop_front();
        }
        self.tracked.push_back(tracked);

        if let Some(after) = notif.expires_after {
            self.expire_after(id, after);
        }

        #[cfg(test)]
        self.dispatched.push((target, _title, _body));

        Some(id)
    }

    /// The system notification for `notif`, with its resolved title and body, or
    /// `None` when it has no text.
    pub(crate) fn build(
        id: NotificationId,
        tab_title: &str,
        notif: &TerminalNotification,
    ) -> Option<(Notification, String, String)> {
        let (title, body) = resolve_notification_text(tab_title, notif)?;
        let mut msg = Notification::new(id).title(title.clone()).sound(!notif.silent);
        if !body.is_empty() {
            msg = msg.body(body.clone());
        }
        for (number, label) in (1..).zip(&notif.buttons) {
            msg = msg.action(NotificationAction::new(NotificationActionId(number), label.clone()));
        }
        Some((msg, title, body))
    }

    fn position(&self, target: NotificationTarget, source: &Source) -> Option<usize> {
        self.tracked
            .iter()
            .position(|t| t.target == target && t.source == *source)
    }

    /// Closes the notification the program named `id`, if it is still tracked.
    pub(crate) fn close_named(&mut self, target: NotificationTarget, id: &str) {
        if let Some(pos) = self.position(target, &Source::Named(id.to_string())) {
            self.close_at(pos);
        }
    }

    /// Withdraws the tab's alert, once the user has seen the tab.
    pub(crate) fn close_alert(&mut self, target: NotificationTarget) {
        if let Some(pos) = self.position(target, &Source::Alert) {
            self.close_at(pos);
        }
    }

    fn close_at(&mut self, pos: usize) {
        let Some(tracked) = self.tracked.remove(pos) else {
            return;
        };
        self.expiries.retain(|(_, id)| *id != tracked.id);
        if let Some(n) = &self.notifier {
            let _ = n.close(tracked.id);
        }
        if tracked.report_close {
            tracked.report(&close_report(tracked.osc_id(), false));
        }
        #[cfg(test)]
        self.closed.push(tracked.id);
    }

    /// The program's names for `target`'s notifications that have not gone away,
    /// as far as the platform says.
    pub(crate) fn alive_ids(&self, target: NotificationTarget) -> Vec<&str> {
        self.tracked
            .iter()
            .filter(|t| t.target == target)
            .filter_map(Tracked::osc_id)
            .collect()
    }

    fn expire_after(&mut self, id: NotificationId, after: Duration) {
        // Far enough that no process lives to see it, and safe to add to now.
        let after = after.min(Duration::from_secs(60 * 60 * 24));
        self.expiries.push((Instant::now() + after, id));
        if cfg!(test) {
            return;
        }
        let waker = self.waker.get_or_insert_with(spawn_waker);
        let _ = waker.send(after);
    }

    /// Whether [`Self::expire`] has something to close at `now`.
    #[inline]
    pub(crate) fn has_expired(&self, now: Instant) -> bool {
        self.expiries.iter().any(|(at, _)| *at <= now)
    }

    pub(crate) fn expire(&mut self, now: Instant) {
        while let Some(due) = self.expiries.iter().position(|(at, _)| *at <= now) {
            let (_, id) = self.expiries.swap_remove(due);
            if let Some(pos) = self.tracked.iter().position(|t| t.id == id) {
                self.close_at(pos);
            }
        }
    }

    /// Lock-free check for whether any clicked notification is waiting to be routed to `window_id`
    /// or needs its target window focused.
    #[inline]
    pub(crate) fn has_pending_clicks(&self) -> bool {
        self.events_version.load(Ordering::Acquire) != self.synced_events_version
            || !self.pending_targets.is_empty()
    }

    /// Drains what the OS said about the notifications, focuses the windows of the
    /// activated ones, and claims the latest clicked `tab_id` belonging to `window_id`
    /// without consuming clicks meant for other windows.
    pub(crate) fn claim_clicked_tab_for(&mut self, window_id: WindowId) -> Option<u64> {
        self.drain_events();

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

    fn drain_events(&mut self) {
        let ver = self.events_version.load(Ordering::Acquire);
        if ver == self.synced_events_version {
            return;
        }
        self.synced_events_version = ver;
        let events = match self.events.lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(_) => return,
        };
        for event in events {
            match event {
                NotificationEvent::Clicked(id) => self.activated(id, None),
                NotificationEvent::Action { notification, action } => {
                    self.activated(notification, Some(action.0));
                }
                NotificationEvent::Dismissed(id) => {
                    if let Some(tracked) = self.take(id) {
                        if tracked.report_close {
                            tracked.report(&close_report(tracked.osc_id(), false));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Stops tracking `id`: activating or dismissing a notification takes it down.
    fn take(&mut self, id: NotificationId) -> Option<Tracked> {
        let pos = self.tracked.iter().rposition(|t| t.id == id)?;
        self.expiries.retain(|(_, expiring)| *expiring != id);
        self.tracked.remove(pos)
    }

    fn activated(&mut self, id: NotificationId, button: Option<u32>) {
        let Some(tracked) = self.take(id) else {
            return;
        };
        if tracked.report_activation {
            tracked.report(&activation_report(tracked.osc_id(), button));
        }
        if tracked.report_close {
            tracked.report(&close_report(tracked.osc_id(), false));
        }
        if !tracked.focus_on_activation {
            return;
        }
        // Un-minimize and bring the originating window to the front immediately so
        // even if another window ran this update pass, the target window wakes up.
        let target = tracked.target;
        target.window_id.set_minimized(false);
        target.window_id.focus();
        if self.pending_targets.len() >= MAX_PENDING_CLICKS {
            self.pending_targets.pop_front();
        }
        self.pending_targets.push_back(target);
    }

    #[cfg(test)]
    pub(crate) fn take_dispatched_for_test(&mut self) -> Vec<(NotificationTarget, String, String)> {
        std::mem::take(&mut self.dispatched)
    }

    #[cfg(test)]
    pub(crate) fn take_closed_for_test(&mut self) -> Vec<NotificationId> {
        std::mem::take(&mut self.closed)
    }

    #[cfg(test)]
    pub(crate) fn last_notification_id_for_test(&self) -> Option<NotificationId> {
        self.tracked.back().map(|t| t.id)
    }

    #[cfg(test)]
    pub(crate) fn simulate_click_for_test(&self, id: NotificationId) {
        self.simulate_event_for_test(NotificationEvent::Clicked(id));
    }

    #[cfg(test)]
    pub(crate) fn simulate_event_for_test(&self, event: NotificationEvent) {
        self.events.lock().expect("events mutex poisoned").push(event);
        self.events_version.fetch_add(1, Ordering::Release);
    }
}

/// A thread that asks for a frame when the next of the delays it is sent runs out,
/// so an idle application still gets round to closing an expired notification.
/// It ends when the notifier is dropped.
fn spawn_waker() -> mpsc::Sender<Duration> {
    let (sender, receiver) = mpsc::channel::<Duration>();
    let _ = std::thread::Builder::new()
        .name("saltty-notification-expiry".to_string())
        .spawn(move || {
            let mut due: Vec<std::time::Instant> = Vec::new();
            loop {
                let now = std::time::Instant::now();
                let received = match due.iter().min() {
                    Some(next) => receiver.recv_timeout(next.saturating_duration_since(now)),
                    None => receiver.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                };
                match received {
                    Ok(after) => due.push(std::time::Instant::now() + after),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let now = std::time::Instant::now();
                        due.retain(|at| *at > now);
                        aimer::events::window::request_animation_frame();
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
    sender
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
            ..TerminalNotification::default()
        };
        assert_eq!(resolve_notification_text("cargo", &blank), None);

        let body_only = TerminalNotification {
            title: None,
            body: "Task complete".to_string(),
            ..TerminalNotification::default()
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
            ..TerminalNotification::default()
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
            ..TerminalNotification::default()
        };
        let target_win2 = NotificationTarget {
            window_id: secondary_window,
            tab_id: 2,
        };
        let id = notifier
            .notify(target_win2, "~", &notif, None)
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
