//! What a terminal's [`TerminalSignal`]s do to its tab: the policy between the
//! protocol the program spoke and what the user is shown.
//!
//! A tab is *watched* when it is the selected tab of a window that has the
//! keyboard. A notification the program asked for is always shown (unless it says
//! `o=unfocused`); a bell, an attention request and a finished command only matter
//! for a tab that is not watched.

use std::sync::Arc;
use std::time::Duration;

use aimer::Attention;

use crate::pty::TerminalSession;
use crate::terminal::{AttentionRequest, TerminalSignal, alive_report};

use super::notifications::{DesktopNotifier, NotificationTarget};

/// The tab whose signals are being applied.
pub(crate) struct SignalTab<'a> {
    pub(crate) target: NotificationTarget,
    pub(crate) title: &'a str,
    pub(crate) session: &'a Arc<TerminalSession>,
}

impl SignalTab<'_> {
    /// A command shorter than this is not worth announcing: the user was there
    /// when it started.
    pub(crate) const LONG_COMMAND: Duration = Duration::from_secs(10);

    /// Carries out `signals` in order. `attention` is the tab's "look at me" mark.
    pub(crate) fn apply(
        &self,
        notifier: &mut DesktopNotifier,
        signals: Vec<TerminalSignal>,
        watched: bool,
        attention: &mut bool,
    ) {
        for signal in signals {
            match signal {
                TerminalSignal::Notify(notification) => {
                    if watched && notification.only_unfocused {
                        continue;
                    }
                    let shown = notifier.notify(
                        self.target,
                        self.title,
                        &notification,
                        Some(self.session),
                    );
                    *attention |= !watched && shown.is_some();
                }
                TerminalSignal::CloseNotification(id) => notifier.close_named(self.target, &id),
                TerminalSignal::AliveQuery(query) => {
                    let reply = alive_report(&query, &notifier.alive_ids(self.target));
                    // A shell that has exited has nobody left to answer.
                    let _ = self.session.write_bytes(&reply);
                }
                TerminalSignal::Bell => {
                    if !watched && !*attention {
                        self.raise(notifier, attention, "Bell");
                    }
                }
                TerminalSignal::Attention(AttentionRequest::Cancel) => {
                    *attention = false;
                    notifier.close_alert(self.target);
                    self.target.window_id.request_attention(None);
                }
                TerminalSignal::Attention(request) => {
                    if watched {
                        continue;
                    }
                    let how = match request {
                        AttentionRequest::UntilSeen => Attention::UntilFocused,
                        _ => Attention::Once,
                    };
                    self.target.window_id.request_attention(Some(how));
                    if !*attention {
                        self.raise(notifier, attention, "Needs your attention");
                    }
                }
                TerminalSignal::CommandFinished { exit_code, elapsed } => {
                    if watched || elapsed < Self::LONG_COMMAND {
                        continue;
                    }
                    match exit_code {
                        Some(code) if code != 0 => {
                            let body = format!("Command failed with exit code {code}");
                            self.raise(notifier, attention, &body);
                        }
                        _ => self.raise(notifier, attention, "Command finished"),
                    }
                }
            }
        }
    }

    fn raise(&self, notifier: &mut DesktopNotifier, attention: &mut bool, body: &str) {
        *attention = true;
        notifier.alert(self.target, self.title, body);
    }
}

#[cfg(test)]
mod tests {
    use aimer::WindowId;
    use aimer::quiver::windows::host::{Request, WindowCommand, drain};

    use super::*;
    use crate::terminal::TerminalNotification;
    use crate::widget::notifications::shared_notifier;

    struct Tab {
        session: Arc<TerminalSession>,
        written: Arc<std::sync::Mutex<Vec<u8>>>,
        attention: bool,
    }

    impl Tab {
        const TARGET: NotificationTarget = NotificationTarget { window_id: WindowId::MAIN, tab_id: 7 };

        fn new() -> Self {
            let (session, written) = TerminalSession::for_test_capture(5, 40);
            Self { session, written, attention: false }
        }

        /// Feeds `output` as the program would and applies what it signalled.
        fn run(&mut self, output: &str, watched: bool) -> Vec<String> {
            self.session.with_terminal_mut(|t| t.feed(output.as_bytes()));
            let signals = self.session.take_signals();
            self.apply(signals, watched)
        }

        /// Returns the bodies (or titles, when there is no body) of what was shown.
        fn apply(&mut self, signals: Vec<TerminalSignal>, watched: bool) -> Vec<String> {
            let notifier = shared_notifier();
            let mut notifier = notifier.borrow_mut();
            let tab = SignalTab { target: Self::TARGET, title: "job", session: &self.session };
            tab.apply(&mut notifier, signals, watched, &mut self.attention);
            notifier
                .take_dispatched_for_test()
                .into_iter()
                .map(|(_, title, body)| if body.is_empty() { title } else { body })
                .collect()
        }

        fn written(&self) -> String {
            let mut buf = self.written.lock().expect("capture");
            String::from_utf8(std::mem::take(&mut *buf)).expect("utf-8 reports")
        }
    }

    fn attention_commands() -> Vec<Option<Attention>> {
        drain()
            .into_iter()
            .filter_map(|request| match request {
                Request::Command(_, WindowCommand::RequestAttention(attention)) => Some(attention),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_bell_marks_and_announces_an_unwatched_tab_once() {
        let mut tab = Tab::new();
        assert!(tab.run("\x07", true).is_empty());
        assert!(!tab.attention);

        assert_eq!(tab.run("\x07", false), vec!["Bell"]);
        assert!(tab.attention);
        assert!(tab.run("\x07", false).is_empty(), "already marked");
    }

    #[test]
    fn a_requested_notification_is_shown_even_when_watched_unless_it_says_otherwise() {
        let mut tab = Tab::new();
        assert_eq!(tab.run("\x1b]9;done\x07", true), vec!["done"]);
        assert!(!tab.attention, "the user is looking at it");
        assert!(tab.run("\x1b]99;o=unfocused;quiet\x1b\\", true).is_empty());
        assert_eq!(tab.run("\x1b]99;o=unfocused;loud\x1b\\", false), vec!["loud"]);
        assert!(tab.attention);
    }

    #[test]
    fn attention_requests_bounce_the_dock_and_can_be_withdrawn() {
        drain();
        let mut tab = Tab::new();
        assert!(tab.run("\x1b]1337;RequestAttention=yes\x07", true).is_empty());
        assert!(attention_commands().is_empty());

        assert_eq!(tab.run("\x1b]1337;RequestAttention=yes\x07", false), vec!["Needs your attention"]);
        assert!(tab.attention);
        assert_eq!(attention_commands(), vec![Some(Attention::UntilFocused)]);

        tab.run("\x1b]1337;RequestAttention=once\x07", false);
        assert_eq!(attention_commands(), vec![Some(Attention::Once)]);

        let notifier = shared_notifier();
        notifier.borrow_mut().take_closed_for_test();
        tab.run("\x1b]1337;RequestAttention=no\x07", false);
        assert!(!tab.attention);
        assert_eq!(attention_commands(), vec![None]);
        assert_eq!(notifier.borrow_mut().take_closed_for_test().len(), 1);
    }

    #[test]
    fn only_a_long_command_on_an_unwatched_tab_is_announced() {
        let finished = |exit_code, secs| TerminalSignal::CommandFinished {
            exit_code,
            elapsed: Duration::from_secs(secs),
        };
        let mut tab = Tab::new();
        assert!(tab.apply(vec![finished(Some(0), 9)], false).is_empty());
        assert!(tab.apply(vec![finished(Some(0), 600)], true).is_empty());
        assert!(!tab.attention);

        assert_eq!(tab.apply(vec![finished(Some(0), 10)], false), vec!["Command finished"]);
        assert!(tab.attention);
        assert_eq!(
            tab.apply(vec![finished(Some(101), 11)], false),
            vec!["Command failed with exit code 101"]
        );
        assert_eq!(tab.apply(vec![finished(None, 11)], false), vec!["Command finished"]);
    }

    #[test]
    fn activation_close_and_alive_are_reported_back_to_the_program() {
        use aimer::notification::{NotificationActionId, NotificationEvent};

        let mut tab = Tab::new();
        let notifier = shared_notifier();
        tab.run("\x1b]99;i=a:a=report;first\x1b\\\x1b]99;i=b:a=report,-focus;second\x1b\\", false);
        let second = notifier.borrow().last_notification_id_for_test().expect("tracked");

        tab.run("\x1b]99;i=q:p=alive;\x1b\\", false);
        assert_eq!(tab.written(), "\x1b]99;i=q:p=alive;a,b\x1b\\");

        // A button: reported by number, and `-focus` leaves the window alone.
        notifier.borrow().simulate_event_for_test(NotificationEvent::Action {
            notification: second,
            action: NotificationActionId(2),
        });
        assert_eq!(notifier.borrow_mut().claim_clicked_tab_for(WindowId::MAIN), None);
        assert_eq!(tab.written(), "\x1b]99;i=b;2\x1b\\");

        tab.run("\x1b]99;i=q:p=alive;\x1b\\", false);
        assert_eq!(tab.written(), "\x1b]99;i=q:p=alive;a\x1b\\", "an activated one is gone");

        notifier.borrow_mut().take_closed_for_test();
        tab.run("\x1b]99;i=a:p=close;\x1b\\\x1b]99;i=unknown:p=close;\x1b\\", false);
        assert_eq!(notifier.borrow_mut().take_closed_for_test().len(), 1);
        tab.run("\x1b]99;i=q:p=alive;\x1b\\", false);
        assert_eq!(tab.written(), "\x1b]99;i=q:p=alive;\x1b\\");
    }

    #[test]
    fn the_same_id_replaces_and_expiry_closes() {
        let mut tab = Tab::new();
        let notifier = shared_notifier();
        tab.run("\x1b]99;i=x;one\x1b\\", false);
        let first = notifier.borrow().last_notification_id_for_test();
        tab.run("\x1b]99;i=x:w=1000;two\x1b\\", false);
        assert_eq!(notifier.borrow().last_notification_id_for_test(), first);

        let now = aimer::time::Instant::now();
        notifier.borrow_mut().take_closed_for_test();
        assert!(!notifier.borrow().has_expired(now));
        let later = now + Duration::from_secs(2);
        assert!(notifier.borrow().has_expired(later));
        notifier.borrow_mut().expire(later);
        assert_eq!(notifier.borrow_mut().take_closed_for_test(), vec![first.expect("id")]);
        assert!(!notifier.borrow().has_expired(later));
    }

    #[test]
    fn a_close_report_is_sent_or_declared_untracked() {
        let mut tab = Tab::new();
        tab.run("\x1b]99;i=c:c=1;watch me\x1b\\", false);
        if cfg!(target_os = "macos") {
            assert_eq!(tab.written(), "\x1b]99;i=c:p=close;untracked\x1b\\");
        } else {
            assert_eq!(tab.written(), "");
            tab.run("\x1b]99;i=c:p=close;\x1b\\", false);
            assert_eq!(tab.written(), "\x1b]99;i=c:p=close;\x1b\\");
        }
    }

    #[test]
    fn buttons_and_silence_reach_the_notification() {
        let notification = TerminalNotification {
            body: "Deploy?".to_string(),
            buttons: vec!["Yes".to_string(), "No".to_string()],
            silent: true,
            ..TerminalNotification::default()
        };
        let built = DesktopNotifier::build(
            aimer::notification::NotificationId(3),
            "job",
            &notification,
        )
        .expect("has text");
        let expected = aimer::notification::Notification::new(aimer::notification::NotificationId(3))
            .title("job")
            .body("Deploy?")
            .sound(false)
            .action(aimer::notification::NotificationAction::new(
                aimer::notification::NotificationActionId(1),
                "Yes",
            ))
            .action(aimer::notification::NotificationAction::new(
                aimer::notification::NotificationActionId(2),
                "No",
            ));
        assert_eq!(built.0, expected);
    }
}
