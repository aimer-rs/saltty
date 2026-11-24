//! Confirmation modal shown when closing a tab with an active foreground process.

use std::rc::Rc;

use aimer::decoration::{BorderSlice, BorderStyle, BoxBorder, BoxDecoration, Decoration};
use aimer::input::button::Button;
use aimer::style::*;
use aimer::*;

/// Modal dialog asking the user to confirm closing a terminal tab with a running process.
#[derive(Clone, StatelessWidget)]
pub struct CloseConfirmModal {
    on_confirm: Rc<dyn Fn()>,
    on_cancel: Rc<dyn Fn()>,
}

impl CloseConfirmModal {
    /// Creates a new close confirmation dialog with confirm and cancel callbacks.
    pub fn new(on_confirm: impl Fn() + 'static, on_cancel: impl Fn() + 'static) -> Self {
        Self {
            on_confirm: Rc::new(on_confirm),
            on_cancel: Rc::new(on_cancel),
        }
    }

    fn build(&self, _ctx: &BuildContext) -> impl Widget {
        let font = FontFamily::SANS_SERIF;
        let confirm_key = Rc::clone(&self.on_confirm);
        let cancel_key = Rc::clone(&self.on_cancel);
        let confirm_btn = Rc::clone(&self.on_confirm);
        let cancel_btn = Rc::clone(&self.on_cancel);

        let card = Container::new()
            .width(400)
            .height(148)
            .padding(LayoutSpacing::all(Spacing::Px(20)))
            .decoration(
                BoxDecoration::new()
                    .background_color(Color::Rgba(36, 40, 48, 255))
                    .border_radius(BorderRadius::all(12.px()))
                    .border(BoxBorder::all(
                        BorderSlice::new()
                            .stroke(1.px())
                            .color(Color::Rgba(68, 74, 88, 255))
                            .style(BorderStyle::Solid),
                    )),
            )
            .child(
                Column::new()
                    .horizontal_alignment(BoxAlignment::Start)
                    .children([
                        Text::new("Close this tab?")
                            .text_style(
                                TextStyle::new()
                                    .font_family(font)
                                    .font_size(15)
                                    .font_weight(FontWeight::Bold)
                                    .color(Color::Rgba(238, 240, 246, 255)),
                            )
                            .boxed(),
                        SizedBox::new().height(8).boxed(),
                        Text::new("A process is still running in this terminal.")
                            .text_style(
                                TextStyle::new()
                                    .font_family(font)
                                    .font_size(13)
                                    .color(Color::Rgba(166, 173, 190, 255)),
                            )
                            .boxed(),
                        SizedBox::new().height(20).boxed(),
                        Row::new()
                            .horizontal_alignment(BoxAlignment::End)
                            .vertical_alignment(BoxAlignment::Center)
                            .children([
                                action_button(
                                    "Cancel (Esc)",
                                    font,
                                    Color::Rgba(52, 57, 68, 255),
                                    Color::Rgba(220, 224, 234, 255),
                                    move || cancel_btn(),
                                ),
                                SizedBox::new().width(10).boxed(),
                                action_button(
                                    "Close Tab (Enter)",
                                    font,
                                    Color::Rgba(244, 114, 182, 255),
                                    Color::Rgba(24, 24, 30, 255),
                                    move || confirm_btn(),
                                ),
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
    label: &str,
    font: FontFamily,
    bg: Color,
    fg: Color,
    on_press: impl Fn() + 'static,
) -> AnyWidget {
    Button::new()
        .on_press(on_press)
        .decoration([BorderRadius::all(8.px()).notype(), bg.notype()])
        .box_child(
            Container::new()
                .padding(LayoutSpacing::new().left(14).right(14).top(8).bottom(8))
                .child(
                    Text::new(label.to_string()).text_style(
                        TextStyle::new()
                            .font_family(font)
                            .font_size(12)
                            .font_weight(FontWeight::Bold)
                            .color(fg),
                    ),
                ),
        )
}
