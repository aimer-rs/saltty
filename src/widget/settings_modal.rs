//! Settings modal (`Cmd+,` / `Ctrl+,`) for configuring terminal scroll behavior.

use std::rc::Rc;
use std::time::Duration;

use aimer::animation::curves;
use aimer::decoration::{BorderSlice, BorderStyle, BoxBorder, BoxDecoration, Decoration};
use aimer::input::button::{Button, ButtonVisualState};
use aimer::modal::ModalAnimation;
use aimer::style::*;
use aimer::*;

use super::scroll::{ScrollMode, ScrollSettings};

/// Modal dialog for configuring Saltty scroll behavior and display preferences.
#[derive(Clone, StatefulWidget)]
pub struct SettingsModal {
    initial: ScrollSettings,
    on_change: Rc<dyn Fn(ScrollSettings)>,
    initial_unix_paths: bool,
    on_unix_paths_change: Option<Rc<dyn Fn(bool)>>,
    on_close: Rc<dyn Fn()>,
}

impl SettingsModal {
    const ENTER_DURATION: Duration = Duration::from_millis(180);
    const EXIT_DURATION: Duration = Duration::from_millis(140);
    const CONTENT_SCALE_FROM: f32 = 0.94;

    const CARD_BG: Color = Color::Rgba(36, 40, 48, 255);
    const CARD_BORDER: Color = Color::Rgba(94, 1, 61, 255);
    const TITLE_FG: Color = Color::Rgba(238, 240, 246, 255);
    const MUTED_FG: Color = Color::Rgba(166, 173, 190, 255);
    const ACCENT_PINK: Color = Color::Rgba(244, 114, 182, 255);
    const ACCENT_FG: Color = Color::Rgba(24, 24, 30, 255);
    const INACTIVE_BG: Color = Color::Rgba(52, 57, 68, 255);
    const INACTIVE_FG: Color = Color::Rgba(220, 224, 234, 255);

    /// Creates a new settings modal initialized with `initial` scroll settings.
    pub fn new(
        initial: ScrollSettings,
        on_change: impl Fn(ScrollSettings) + 'static,
        on_close: impl Fn() + 'static,
    ) -> Self {
        Self {
            initial,
            on_change: Rc::new(on_change),
            initial_unix_paths: false,
            on_unix_paths_change: None,
            on_close: Rc::new(on_close),
        }
    }

    /// Configures the initial Unix-style path rendering toggle and change callback.
    pub fn unix_paths(
        mut self,
        initial: bool,
        on_change: impl Fn(bool) + 'static,
    ) -> Self {
        self.initial_unix_paths = initial;
        self.on_unix_paths_change = Some(Rc::new(on_change));
        self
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

    pub(crate) fn mode_description(mode: ScrollMode) -> &'static str {
        match mode {
            ScrollMode::Smooth => "Scrolls continuously pixel-by-pixel like native UI views.",
            ScrollMode::Line => "Snaps scrolling to whole terminal rows.",
        }
    }

    pub(crate) fn speed_label(speed: f32) -> String {
        format!("{speed:.1}\u{00d7}")
    }

    pub(crate) fn path_display_description(unix_paths: bool) -> &'static str {
        if unix_paths {
            "Renders Windows paths with / and translates path / input to \\."
        } else {
            "Shows paths and sends / input exactly as typed."
        }
    }
}

struct SettingsModalState {
    settings: ScrollSettings,
    on_change: Rc<dyn Fn(ScrollSettings)>,
    unix_paths: bool,
    on_unix_paths_change: Option<Rc<dyn Fn(bool)>>,
    on_close: Rc<dyn Fn()>,
}

impl SettingsModalState {
    fn set_mode(&mut self, mode: ScrollMode) {
        if self.settings.mode != mode {
            self.settings.mode = mode;
            (self.on_change)(self.settings);
        }
    }

    fn set_speed(&mut self, speed: f32) {
        let clamped = ScrollSettings::clamp_speed(speed);
        if (self.settings.speed - clamped).abs() > 1e-4 {
            self.settings.speed = clamped;
            (self.on_change)(self.settings);
        }
    }

    fn set_unix_paths(&mut self, enabled: bool) {
        if self.unix_paths != enabled {
            self.unix_paths = enabled;
            if let Some(cb) = &self.on_unix_paths_change {
                cb(enabled);
            }
        }
    }
}

impl State<SettingsModal> for SettingsModalState {
    fn create(widget: SettingsModal) -> Self {
        Self {
            settings: widget.initial,
            on_change: widget.on_change,
            unix_paths: widget.initial_unix_paths,
            on_unix_paths_change: widget.on_unix_paths_change,
            on_close: widget.on_close,
        }
    }

    fn build(this: StateView<Self>, _ctx: &BuildContext) -> impl Widget {
        let font = FontFamily::SANS_SERIF;
        let current = this.settings;
        let unix_paths = this.unix_paths;
        let close_esc = Rc::clone(&this.on_close);
        let close_shortcut = Rc::clone(&this.on_close);
        let close_btn = Rc::clone(&this.on_close);

        let shortcut_hint = if cfg!(target_vendor = "apple") {
            "\u{2318},"
        } else {
            "Ctrl+,"
        };

        let mut speed_buttons: Vec<AnyWidget> = Vec::with_capacity(7);
        for (idx, preset) in ScrollSettings::SPEED_PRESETS.iter().copied().enumerate() {
            if idx > 0 {
                speed_buttons.push(SizedBox::new().width(8).boxed());
            }
            let active = (current.speed - preset).abs() < 1e-3;
            let label = SettingsModal::speed_label(preset);
            speed_buttons.push(Expanded::new().box_child(pill_button(
                label,
                font,
                active,
                move || {
                    this.set_state(move |state| state.set_speed(preset));
                },
            )));
        }

        let card = Container::new()
            .width(380)
            .height(384)
            .padding(LayoutSpacing::all(20))
            .decoration(
                BoxDecoration::new()
                    .background_color(SettingsModal::CARD_BG)
                    .border_radius(BorderRadius::all(24.px()))
                    .border(BoxBorder::all(
                        BorderSlice::new()
                            .stroke(1.px())
                            .color(SettingsModal::CARD_BORDER)
                            .style(BorderStyle::Solid),
                    )),
            )
            .child(
                Column::new()
                    .horizontal_alignment(BoxAlignment::Start)
                    .children([
                        Row::new()
                            .vertical_alignment(BoxAlignment::Center)
                            .children([
                                Text::new("Settings")
                                    .text_style(
                                        TextStyle::new()
                                            .font_family(font)
                                            .font_size(17)
                                            .font_weight(FontWeight::Bold)
                                            .color(SettingsModal::TITLE_FG),
                                    )
                                    .boxed(),
                                Expanded::new().box_child(ZeroSizedBox),
                                Text::new(shortcut_hint)
                                    .text_style(
                                        TextStyle::new()
                                            .font_family(font)
                                            .font_size(12)
                                            .color(SettingsModal::MUTED_FG),
                                    )
                                    .boxed(),
                            ])
                            .boxed(),
                        SizedBox::new().height(18).boxed(),
                        Text::new("Scroll Behavior")
                            .text_style(
                                TextStyle::new()
                                    .font_family(font)
                                    .font_size(13)
                                    .font_weight(FontWeight::Bold)
                                    .color(SettingsModal::TITLE_FG),
                            )
                            .boxed(),
                        SizedBox::new().height(8).boxed(),
                        Row::new()
                            .vertical_alignment(BoxAlignment::Center)
                            .children([
                                Expanded::new().box_child(pill_button(
                                    "Smooth".to_string(),
                                    font,
                                    current.mode == ScrollMode::Smooth,
                                    move || {
                                        this.set_state(|state| state.set_mode(ScrollMode::Smooth));
                                    },
                                )),
                                SizedBox::new().width(8).boxed(),
                                Expanded::new().box_child(pill_button(
                                    "Line".to_string(),
                                    font,
                                    current.mode == ScrollMode::Line,
                                    move || {
                                        this.set_state(|state| state.set_mode(ScrollMode::Line));
                                    },
                                )),
                            ])
                            .boxed(),
                        SizedBox::new().height(8).boxed(),
                        Text::new(SettingsModal::mode_description(current.mode))
                            .text_style(
                                TextStyle::new()
                                    .font_family(font)
                                    .font_size(12)
                                    .color(SettingsModal::MUTED_FG)
                                    .text_overflow(TextOverflow::Wrap),
                            )
                            .boxed(),
                        SizedBox::new().height(16).boxed(),
                        Text::new("Scroll Speed")
                            .text_style(
                                TextStyle::new()
                                    .font_family(font)
                                    .font_size(13)
                                    .font_weight(FontWeight::Bold)
                                    .color(SettingsModal::TITLE_FG),
                            )
                            .boxed(),
                        SizedBox::new().height(8).boxed(),
                        Row::new()
                            .vertical_alignment(BoxAlignment::Center)
                            .children(speed_buttons)
                            .boxed(),
                        SizedBox::new().height(16).boxed(),
                        Text::new("Path Display")
                            .text_style(
                                TextStyle::new()
                                    .font_family(font)
                                    .font_size(13)
                                    .font_weight(FontWeight::Bold)
                                    .color(SettingsModal::TITLE_FG),
                            )
                            .boxed(),
                        SizedBox::new().height(8).boxed(),
                        Row::new()
                            .vertical_alignment(BoxAlignment::Center)
                            .children([
                                Expanded::new().box_child(pill_button(
                                    "Native".to_string(),
                                    font,
                                    !unix_paths,
                                    move || {
                                        this.set_state(|state| state.set_unix_paths(false));
                                    },
                                )),
                                SizedBox::new().width(8).boxed(),
                                Expanded::new().box_child(pill_button(
                                    "Unix (/)".to_string(),
                                    font,
                                    unix_paths,
                                    move || {
                                        this.set_state(|state| state.set_unix_paths(true));
                                    },
                                )),
                            ])
                            .boxed(),
                        SizedBox::new().height(8).boxed(),
                        Text::new(SettingsModal::path_display_description(unix_paths))
                            .text_style(
                                TextStyle::new()
                                    .font_family(font)
                                    .font_size(12)
                                    .color(SettingsModal::MUTED_FG)
                                    .text_overflow(TextOverflow::Wrap),
                            )
                            .boxed(),
                        Expanded::new().box_child(ZeroSizedBox),
                        Row::new()
                            .horizontal_alignment(BoxAlignment::End)
                            .children([
                                Expanded::new().box_child(ZeroSizedBox),
                                pill_button("Done".to_string(), font, true, move || close_btn()),
                            ])
                            .boxed(),
                    ]),
            );

        Shortcuts::new()
            .window(true)
            .bind_str("Escape", move || close_esc())
            .bind_str("CmdOrCtrl+,", move || close_shortcut())
            .child(card)
    }
}

fn pill_button(
    label: String,
    font: FontFamily,
    active: bool,
    on_press: impl Fn() + 'static,
) -> AnyWidget {
    let (bg, fg) = if active {
        (SettingsModal::ACCENT_PINK, SettingsModal::ACCENT_FG)
    } else {
        (SettingsModal::INACTIVE_BG, SettingsModal::INACTIVE_FG)
    };
    Button::new()
        .no_decor()
        .on_press(on_press)
        .build(move |state| {
            Container::new()
                .decoration([
                    BorderRadius::all(18.px()).notype(),
                    button_bg(&state, bg, fg).notype(),
                ])
                .padding(LayoutSpacing::new().left(14).right(14).top(9).bottom(9))
                .child(
                    Text::new(label.clone())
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

fn button_bg(state: &ButtonVisualState, bg: Color, fg: Color) -> Color {
    if state.is_pressed {
        bg.blend(fg, 0.35)
    } else if state.is_hovered {
        bg.blend(fg, 0.16)
    } else {
        bg
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[test]
    fn settings_modal_state_updates_mode_and_speed_and_notifies_callback() {
        let updates: Rc<RefCell<Vec<ScrollSettings>>> = Rc::new(RefCell::new(Vec::new()));
        let updates_cb = Rc::clone(&updates);

        let modal = SettingsModal::new(
            ScrollSettings::default(),
            move |next| updates_cb.borrow_mut().push(next),
            || {},
        );
        let mut state = SettingsModalState::create(modal);

        state.set_mode(ScrollMode::Line);
        state.set_mode(ScrollMode::Line); // duplicate is a no-op
        state.set_speed(1.5);
        state.set_speed(99.0); // clamped to MAX_SPEED

        assert_eq!(
            *updates.borrow(),
            vec![
                ScrollSettings::new(ScrollMode::Line, 1.0),
                ScrollSettings::new(ScrollMode::Line, 1.5),
                ScrollSettings::new(ScrollMode::Line, ScrollSettings::MAX_SPEED),
            ]
        );
    }

    #[test]
    fn settings_modal_state_toggles_unix_paths_and_deduplicates_updates() {
        let updates: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
        let updates_cb = Rc::clone(&updates);

        let modal = SettingsModal::new(ScrollSettings::default(), |_| {}, || {})
            .unix_paths(false, move |enabled| updates_cb.borrow_mut().push(enabled));
        let mut state = SettingsModalState::create(modal);

        assert!(!state.unix_paths);
        state.set_unix_paths(false); // duplicate is a no-op
        state.set_unix_paths(true);
        state.set_unix_paths(true); // duplicate is a no-op
        state.set_unix_paths(false);

        assert_eq!(*updates.borrow(), vec![true, false]);
    }

    #[test]
    fn settings_modal_renders_in_headless_app() {
        let modal = SettingsModal::new(ScrollSettings::default(), |_| {}, || {})
            .unix_paths(true, |_| {});
        let mut app = AimerApp::start_headless(modal);
        app.render_frame();
    }
}
