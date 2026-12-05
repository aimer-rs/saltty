//! Confirmation modal shown when closing a tab with an active foreground process, and
//! for each window when the application is asked to quit.

use std::rc::Rc;
use std::time::Duration;

use aimer::animation::curves;
use aimer::decoration::{BorderSlice, BorderStyle, BoxBorder, BoxDecoration, Decoration};
use aimer::input::button::{Button, ButtonVisualState};
use aimer::modal::ModalAnimation;
use aimer::style::*;
use aimer::*;

/// What the dialog is about to close.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Subject {
    Tab,
    /// A window, with this many tabs that have a process running.
    Window { running: usize },
}

/// Modal dialog asking the user to confirm closing a terminal tab with a running
/// process, or a window.
#[derive(Clone, StatelessWidget)]
pub struct CloseConfirmModal {
    subject: Subject,
    process_name: Option<String>,
    on_confirm: Rc<dyn Fn()>,
    on_cancel: Rc<dyn Fn()>,
}

impl CloseConfirmModal {
    const ENTER_DURATION: Duration = Duration::from_millis(180);
    const EXIT_DURATION: Duration = Duration::from_millis(140);
    const CONTENT_SCALE_FROM: f32 = 0.94;
    const BODY_BOLD_COLOR: Color = Color::Rgba(238, 240, 246, 255);

    /// Creates a new close confirmation dialog with optional foreground process name
    /// and confirm/cancel callbacks.
    pub fn new(
        process_name: Option<String>,
        on_confirm: impl Fn() + 'static,
        on_cancel: impl Fn() + 'static,
    ) -> Self {
        Self {
            subject: Subject::Tab,
            process_name,
            on_confirm: Rc::new(on_confirm),
            on_cancel: Rc::new(on_cancel),
        }
    }

    /// Creates the dialog confirming that a whole window is to be closed. `running`
    /// counts its tabs with a foreground process, and `process_name` names the
    /// process when there is exactly one.
    pub fn for_window(
        running: usize,
        process_name: Option<String>,
        on_confirm: impl Fn() + 'static,
        on_cancel: impl Fn() + 'static,
    ) -> Self {
        Self {
            subject: Subject::Window { running },
            ..Self::new(process_name, on_confirm, on_cancel)
        }
    }

    /// Builds the body span of the window dialog.
    pub(crate) fn window_message_span(running: usize, process_name: Option<&str>) -> TextSpan {
        match running {
            0 => TextSpan::root([TextSpan::new("Its tabs will be closed.")]),
            1 => Self::message_span(process_name),
            n => TextSpan::root([TextSpan::new(format!("{n} processes will be terminated."))]),
        }
    }

    /// Returns the enter and exit transition used when presenting or dismissing this modal.
    pub fn transition() -> ModalAnimation {
        ModalAnimation::new()
            .enter_duration(Self::ENTER_DURATION)
            .exit_duration(Self::EXIT_DURATION)
            .enter_curve(curves::EASE_OUT)
            .exit_curve(curves::EASE_IN)
            .content_scale_from(Self::CONTENT_SCALE_FROM)
    }

    /// Builds the confirmation body span with `process_name` emphasized in bold when available.
    pub(crate) fn message_span(process_name: Option<&str>) -> TextSpan {
        match process_name.map(str::trim).filter(|name| !name.is_empty()) {
            Some(name) => TextSpan::root([
                TextSpan::new(name).style(
                    SpanStyle::new()
                        .font_weight(FontWeight::Bold)
                        .color(Self::BODY_BOLD_COLOR),
                ),
                TextSpan::new(" will be terminated."),
            ]),
            None => TextSpan::root([TextSpan::new("The process will be terminated.")]),
        }
    }

    fn build(&self, _ctx: &BuildContext) -> impl Widget {
        let font = FontFamily::SANS_SERIF;
        let (question, confirm_label, message) = match self.subject {
            Subject::Tab => (
                "Do you want to terminate the process in this tab ?",
                "Close Tab",
                Self::message_span(self.process_name.as_deref()),
            ),
            Subject::Window { running } => (
                "Do you want to close this window ?",
                "Close Window",
                Self::window_message_span(running, self.process_name.as_deref()),
            ),
        };
        let confirm_key = Rc::clone(&self.on_confirm);
        let cancel_key = Rc::clone(&self.on_cancel);
        let confirm_btn = Rc::clone(&self.on_confirm);
        let cancel_btn = Rc::clone(&self.on_cancel);

        let card = Container::new()
            .width(300)
            .height(168)
            .padding(LayoutSpacing::all(18).top(4))
            .decoration(
                BoxDecoration::new()
                    .background_color(Color::Rgba(36, 40, 48, 255))
                    .border_radius(BorderRadius::all(26.px()))
                    .border(BoxBorder::all(
                        BorderSlice::new()
                            .stroke(1.px())
                            .color(Color::Rgba(94, 1, 61, 255))
                            .style(BorderStyle::Solid),
                    )),
            )
            .child(
                Column::new()
                    .horizontal_alignment(BoxAlignment::Start)
                    .children([
                        SizedBox::new().height(12).boxed(),
                        Text::new(question)
                            .text_style(
                                TextStyle::new()
                                    .font_family(font)
                                    .font_size(17)
                                    .font_weight(FontWeight::Bold)
                                    .color(Color::Rgba(238, 240, 246, 255))
                                    .text_overflow(TextOverflow::Wrap),
                            )
                            .boxed(),
                        SizedBox::new().height(16).boxed(),
                        RichText::new(message)
                            .text_style(
                                TextStyle::new()
                                    .font_family(font)
                                    .font_size(13)
                                    .color(Color::Rgba(166, 173, 190, 255))
                                    .text_overflow(TextOverflow::Wrap),
                            )
                            .wrapped()
                            .boxed(),
                        Expanded::new().box_child(ZeroSizedBox),
                        Row::new()
                            .horizontal_alignment(BoxAlignment::Center)
                            .vertical_alignment(BoxAlignment::Center)
                            .children([
                                Expanded::new().box_child(action_button(
                                    "Cancel",
                                    font,
                                    Color::Rgba(52, 57, 68, 255),
                                    Color::Rgba(220, 224, 234, 255),
                                    move || cancel_btn(),
                                )),
                                SizedBox::new().width(10).boxed(),
                                Expanded::new().box_child(action_button(
                                    confirm_label,
                                    font,
                                    Color::Rgba(244, 114, 182, 255),
                                    Color::Rgba(24, 24, 30, 255),
                                    move || confirm_btn(),
                                )),
                            ])
                            .boxed(),
                    ]),
            );

        Shortcuts::new()
            .window(true)
            .bind_str("Enter", move || confirm_key())
            .bind_str("Escape", move || cancel_key())
            .child(card)
    }
}

fn action_button(
    label: &'static str,
    font: FontFamily,
    bg: Color,
    fg: Color,
    on_press: impl Fn() + 'static,
) -> AnyWidget {
    Button::new()
        .no_decor()
        .on_press(on_press)
        .build(move |state| {
            Container::new()
                .decoration([
                    BorderRadius::all(20.px()).notype(),
                    create_background(&state, bg, fg).notype(),
                ])
                .padding(LayoutSpacing::new().left(14).right(14).top(10).bottom(10))
                .child(
                    Text::new(label)
                        .text_align(TextAlign::MidCenter)
                        .text_style(
                            TextStyle::new()
                                .font_family(font)
                                .font_size(13)
                                .font_weight(FontWeight::Bold)
                                .color(fg),
                        ),
                )
        })
        .notype()
}

fn create_background(state: &ButtonVisualState, bg: Color, fg: Color) -> Color {
    if state.is_hovered {
        bg.blend(fg, 0.2)
    } else if state.is_pressed {
        bg.blend(fg, 0.6)
    } else {
        bg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_span_bolds_process_name_when_present() {
        let base = TextStyle::new().font_size(13);
        let spans = CloseConfirmModal::message_span(Some("cargo")).flatten(&base);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].text.as_ref(), "cargo");
        assert_eq!(spans[0].style.font_weight, FontWeight::Bold);
        assert_eq!(spans[1].text.as_ref(), " will be terminated.");
        assert_ne!(spans[1].style.font_weight, FontWeight::Bold);
    }

    #[test]
    fn message_span_falls_back_when_process_name_missing_or_blank() {
        let base = TextStyle::new().font_size(13);
        for missing in [None, Some(""), Some("   ")] {
            let spans = CloseConfirmModal::message_span(missing).flatten(&base);
            assert_eq!(spans.len(), 1);
            assert_eq!(spans[0].text.as_ref(), "The process will be terminated.");
            assert_ne!(spans[0].style.font_weight, FontWeight::Bold);
        }
    }

    #[test]
    fn window_message_says_what_closing_it_ends() {
        let base = TextStyle::new().font_size(13);
        let text = |running, name: Option<&str>| {
            CloseConfirmModal::window_message_span(running, name)
                .flatten(&base)
                .iter()
                .map(|span| span.text.as_ref().to_string())
                .collect::<String>()
        };
        assert_eq!(text(0, None), "Its tabs will be closed.");
        assert_eq!(text(1, Some("vim")), "vim will be terminated.");
        assert_eq!(text(1, None), "The process will be terminated.");
        assert_eq!(text(3, Some("vim")), "3 processes will be terminated.");
    }

    #[test]
    fn transition_configures_enter_and_exit_scale_animation() {
        let anim = CloseConfirmModal::transition();
        assert!(anim.content_scale() < 1.0 && anim.content_scale() > 0.0);
    }
}
