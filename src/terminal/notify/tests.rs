use std::time::Duration;

use super::*;
use crate::terminal::Terminal;

fn feed(bytes: &[u8]) -> Terminal {
    let mut term = Terminal::new(3, 20);
    term.feed(bytes);
    term
}

fn notifications(term: &mut Terminal) -> Vec<TerminalNotification> {
    term.take_signals()
        .into_iter()
        .filter_map(|signal| match signal {
            TerminalSignal::Notify(notification) => Some(notification),
            _ => None,
        })
        .collect()
}

fn only_notification(bytes: &[u8]) -> TerminalNotification {
    let mut all = notifications(&mut feed(bytes));
    assert_eq!(all.len(), 1, "{all:?}");
    all.remove(0)
}

#[test]
fn conemu_commands_are_not_notifications() {
    let mut term = feed(
        b"\x1b]9;1;100\x07\x1b]9;9;\"C:\\\\work\"\x07\x1b]9;4;1;5\x07\x1b]9;12\x07\x1b]9;3;t\x07",
    );
    assert!(term.take_signals().is_empty());

    // A message that only looks numeric is still a message.
    assert_eq!(only_notification(b"\x1b]9;42\x07").body, "42");
    assert_eq!(only_notification(b"\x1b]9;4 tests passed\x07").body, "4 tests passed");
    assert!(notifications(&mut feed(b"\x1b]9;\x07")).is_empty());
}

#[test]
fn a_final_chunk_of_an_unhandled_kind_still_completes_the_notification() {
    let notification = only_notification(
        b"\x1b]99;i=a:d=0;Title\x1b\\\x1b]99;i=a:p=icon:e=1;aGVsbG8=\x1b\\",
    );
    assert_eq!(notification.title.as_deref(), Some("Title"));
    assert_eq!(notification.body, "");

    // With nothing buffered, such a chunk is nothing.
    assert!(feed(b"\x1b]99;i=a:p=icon:e=1;aGVsbG8=\x1b\\").take_signals().is_empty());
}

#[test]
fn the_support_query_is_answered_with_what_is_implemented() {
    let mut term = feed(b"\x1b]99;i=q1:p=?;\x1b\\");
    let reply = String::from_utf8(term.take_replies()).expect("ascii reply");

    assert!(reply.starts_with("\x1b]99;i=q1:p=?;a=focus,report:o=always,unfocused:"), "{reply:?}");
    assert!(reply.ends_with("\x1b\\"), "{reply:?}");
    assert!(reply.contains(":p=title,body,?,close,alive"), "{reply:?}");
    assert_eq!(reply.contains(",buttons"), cfg!(not(target_os = "windows")), "{reply:?}");
    assert!(reply.contains(":s=system,silent:w=1"), "{reply:?}");
    assert_eq!(reply.contains(":c=1"), cfg!(not(target_os = "macos")), "{reply:?}");
    assert!(!reply.contains(":u="), "urgency is not implemented: {reply:?}");
    assert!(term.take_signals().is_empty());
}

#[test]
fn an_id_sent_back_to_the_program_is_stripped_of_anything_it_could_inject() {
    let mut term = feed("\x1b]99;i=a b\n$(x)é.+-_:p=?;\x1b\\".as_bytes());
    let reply = String::from_utf8(term.take_replies()).expect("ascii reply");
    assert!(reply.starts_with("\x1b]99;i=abx.+-_:p=?;"), "{reply:?}");

    let mut anonymous = feed(b"\x1b]99;p=?;\x1b\\");
    let reply = String::from_utf8(anonymous.take_replies()).expect("ascii reply");
    assert!(reply.starts_with("\x1b]99;i=0:p=?;"), "{reply:?}");
}

#[test]
fn close_and_alive_requests_are_signals() {
    let mut term = feed(
        b"\x1b]99;i=a:d=0;never shown\x1b\\\x1b]99;i=a:p=close;\x1b\\\x1b]99;i=q:p=alive;\x1b\\\x1b]99;p=close;\x1b\\",
    );
    assert_eq!(
        term.take_signals(),
        vec![
            TerminalSignal::CloseNotification("a".to_string()),
            TerminalSignal::AliveQuery("q".to_string()),
        ]
    );
    // Closing dropped the half-sent notification.
    term.feed(b"\x1b]99;i=a:p=body;late\x1b\\");
    assert_eq!(notifications(&mut term)[0].title, None);
}

#[test]
fn options_are_read_from_the_chunks_that_state_them() {
    // `s=` is base64: "c2lsZW50" is "silent".
    let notification = only_notification(
        b"\x1b]99;i=o:d=0:a=report,-focus:c=1:o=unfocused:s=c2lsZW50:w=2500;T\x1b\\\x1b]99;i=o:p=body;B\x1b\\",
    );
    assert_eq!(
        notification,
        TerminalNotification {
            title: Some("T".to_string()),
            body: "B".to_string(),
            id: Some("o".to_string()),
            report_activation: true,
            focus_on_activation: false,
            report_close: true,
            only_unfocused: true,
            silent: true,
            expires_after: Some(Duration::from_millis(2500)),
            ..TerminalNotification::default()
        }
    );

    // Never expiring, the system's choice, unknown keys and `i=0` change nothing.
    let plain = only_notification(b"\x1b]99;i=0:w=0:o=always:zz=1:u=2;T\x1b\\");
    assert_eq!(plain, TerminalNotification {
        title: Some("T".to_string()),
        ..TerminalNotification::default()
    });
    assert_eq!(only_notification(b"\x1b]99;w=-1;T\x1b\\").expires_after, None);
}

#[test]
fn buttons_are_split_on_the_line_separator() {
    let notification = only_notification(
        "\x1b]99;i=b:d=0;Deploy?\x1b\\\x1b]99;i=b:p=buttons;Yes\u{2028}Non, merci\u{2028}\u{2028}後で\x1b\\"
            .as_bytes(),
    );
    assert_eq!(notification.buttons, vec!["Yes", "Non, merci", "後で"]);

    // Buttons alone are not a notification.
    assert!(feed("\x1b]99;p=buttons;Yes\x1b\\".as_bytes()).take_signals().is_empty());
}

#[test]
fn a_character_split_across_base64_chunks_survives() {
    // "é" is C3 A9; "ww==" is C3 alone and "qQ==" is A9 alone.
    let notification = only_notification(
        b"\x1b]99;i=u:d=0:e=1;ww==\x1b\\\x1b]99;i=u:e=1;qQ==\x1b\\",
    );
    assert_eq!(notification.title.as_deref(), Some("é"));
}

#[test]
fn text_a_program_never_finishes_cannot_grow_without_bound() {
    let mut term = Terminal::new(3, 20);
    let chunk = format!("\x1b]99;i=big:d=0;{}\x1b\\", "x".repeat(4000));
    for _ in 0..20 {
        term.feed(chunk.as_bytes());
    }
    term.feed(b"\x1b]99;i=big;\x1b\\");
    let title = notifications(&mut term)[0].title.clone().expect("title");
    assert_eq!(title.len(), NotifyState::MAX_TEXT_BYTES);

    for n in 0..200 {
        term.feed(format!("\x1b]9;message {n}\x07").as_bytes());
    }
    let queued = notifications(&mut term);
    assert_eq!(queued.len(), NotifyState::MAX_SIGNALS);
    assert_eq!(queued.last().expect("last").body, "message 199");
}

#[test]
fn bells_are_signals_and_a_run_of_them_is_one() {
    let mut term = feed(b"a\x07\x07\x07b");
    assert_eq!(term.take_signals(), vec![TerminalSignal::Bell]);

    // The BEL that ends an OSC is not a bell.
    assert!(feed(b"\x1b]2;title\x07").take_signals().is_empty());
}

#[test]
fn request_attention_reads_every_value() {
    let mut term = feed(
        b"\x1b]1337;RequestAttention=yes\x07\x1b]1337;RequestAttention=once\x07\x1b]1337;RequestAttention=fireworks\x07\x1b]1337;RequestAttention=no\x07\x1b]1337;RequestAttention=maybe\x07\x1b]1337;SetMark\x07",
    );
    assert_eq!(
        term.take_signals(),
        vec![
            TerminalSignal::Attention(AttentionRequest::UntilSeen),
            TerminalSignal::Attention(AttentionRequest::Once),
            TerminalSignal::Attention(AttentionRequest::Once),
            TerminalSignal::Attention(AttentionRequest::Cancel),
        ]
    );
}

#[test]
fn progress_follows_every_state_and_bumps_the_version_only_on_change() {
    let mut term = Terminal::new(3, 20);
    assert_eq!(term.progress(), None);

    let expect = |term: &mut Terminal, bytes: &[u8], state, percent| {
        term.feed(bytes);
        assert_eq!(term.progress(), Some(Progress { state, percent }));
    };
    expect(&mut term, b"\x1b]9;4;1;50\x07", ProgressState::Normal, 50);
    let version = term.signal_version();
    term.feed(b"\x1b]9;4;1;50\x07");
    assert_eq!(term.signal_version(), version);
    expect(&mut term, b"\x1b]9;4;2;250\x07", ProgressState::Error, 100);
    expect(&mut term, b"\x1b]9;4;3\x07", ProgressState::Indeterminate, 0);
    expect(&mut term, b"\x1b]9;4;4;7\x07", ProgressState::Paused, 7);
    term.feed(b"\x1b]9;4;9;1\x07");
    assert_eq!(term.progress().expect("kept").percent, 7);
    term.feed(b"\x1b]9;4;0\x07");
    assert_eq!(term.progress(), None);
    assert!(term.signal_version() > version);
    assert!(term.take_signals().is_empty());

    // A program that died mid-way leaves its bar to the next prompt, or a reset.
    expect(&mut term, b"\x1b]9;4;1;10\x07", ProgressState::Normal, 10);
    term.feed(b"\x1b]133;A\x07");
    assert_eq!(term.progress(), None);
    expect(&mut term, b"\x1b]9;4;1;10\x07", ProgressState::Normal, 10);
    term.feed(b"\x1bc");
    assert_eq!(term.progress(), None);
}

#[test]
fn a_marked_command_reports_its_exit_code_once() {
    let mut term = feed(b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07out\x1b]133;D;2\x07\x1b]133;D;2\x07");
    let signals = term.take_signals();
    assert!(
        matches!(signals[..], [TerminalSignal::CommandFinished { exit_code: Some(2), .. }]),
        "{signals:?}"
    );

    // No exit code, and a `D` with no command running (an empty prompt line).
    term.feed(b"\x1b]133;C;cmdline_url=ls\x07\x1b]133;D\x07\x1b]133;D;0\x07");
    let signals = term.take_signals();
    assert!(
        matches!(signals[..], [TerminalSignal::CommandFinished { exit_code: None, .. }]),
        "{signals:?}"
    );
}

#[test]
fn reports_to_the_program_follow_the_protocol() {
    assert_eq!(activation_report(Some("a1"), None), b"\x1b]99;i=a1;\x1b\\");
    assert_eq!(activation_report(None, None), b"\x1b]99;i=0;\x1b\\");
    assert_eq!(activation_report(Some("a1"), Some(2)), b"\x1b]99;i=a1;2\x1b\\");
    assert_eq!(close_report(Some("a1"), false), b"\x1b]99;i=a1:p=close;\x1b\\");
    assert_eq!(close_report(None, true), b"\x1b]99;i=0:p=close;untracked\x1b\\");
    assert_eq!(alive_report("q", &["a", "b"]), b"\x1b]99;i=q:p=alive;a,b\x1b\\");
    assert_eq!(alive_report("q", &[]), b"\x1b]99;i=q:p=alive;\x1b\\");
}
