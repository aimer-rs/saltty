//! Windows-style window caption buttons (minimize, maximize/restore, close)
//! placed on the top-right edge of the extended titlebar strip.

use std::cell::{Cell as StdCell, RefCell};
use std::rc::Rc;

use aimer::input::button::{Button, ButtonVisualState};
use aimer::style::*;
use aimer::{Svg, SvgDocument, *};

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptionIcon {
    Minimize,
    Maximize,
    Restore,
    Close,
    CloseHover,
}

struct CachedIcons {
    minimize: SvgDocument,
    maximize: SvgDocument,
    restore: SvgDocument,
    close: SvgDocument,
    close_hover: SvgDocument,
}

thread_local! {
    static CAPTION_ICONS: RefCell<Option<CachedIcons>> = const { RefCell::new(None) };
}

fn parse_caption_svg(svg: &str) -> SvgDocument {
    SvgDocument::from_svg(svg.as_bytes()).expect("built-in window caption SVG must be valid")
}

fn caption_icon(kind: CaptionIcon) -> SvgDocument {
    CAPTION_ICONS.with(|slot| {
        let mut cache = slot.borrow_mut();
        let icons = cache.get_or_insert_with(|| CachedIcons {
            minimize: parse_caption_svg(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><line x1="0" y1="5" x2="10" y2="5" stroke="#d2d6e0" stroke-width="1"/></svg>"##,
            ),
            maximize: parse_caption_svg(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect x="0.5" y="0.5" width="9" height="9" fill="none" stroke="#d2d6e0" stroke-width="1"/></svg>"##,
            ),
            restore: parse_caption_svg(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect x="0.5" y="2.5" width="7" height="7" fill="none" stroke="#d2d6e0" stroke-width="1"/><path d="M2.5 2.5V0.5H9.5V7.5H7.5" fill="none" stroke="#d2d6e0" stroke-width="1"/></svg>"##,
            ),
            close: parse_caption_svg(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><line x1="0.5" y1="0.5" x2="9.5" y2="9.5" stroke="#d2d6e0" stroke-width="1"/><line x1="9.5" y1="0.5" x2="0.5" y2="9.5" stroke="#d2d6e0" stroke-width="1"/></svg>"##,
            ),
            close_hover: parse_caption_svg(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><line x1="0.5" y1="0.5" x2="9.5" y2="9.5" stroke="#ffffff" stroke-width="1"/><line x1="9.5" y1="0.5" x2="0.5" y2="9.5" stroke="#ffffff" stroke-width="1"/></svg>"##,
            ),
        });
        match kind {
            CaptionIcon::Minimize => icons.minimize.clone(),
            CaptionIcon::Maximize => icons.maximize.clone(),
            CaptionIcon::Restore => icons.restore.clone(),
            CaptionIcon::Close => icons.close.clone(),
            CaptionIcon::CloseHover => icons.close_hover.clone(),
        }
    })
}

/// Top-right minimize, maximize/restore, and close buttons for Windows extended titlebars.
#[derive(Clone, StatelessWidget)]
pub struct WindowCaptionButtons {
    window_id: Rc<StdCell<Option<WindowId>>>,
    on_close: Option<Rc<dyn Fn()>>,
}

impl WindowCaptionButtons {
    /// Logical width of one Windows 11 caption button.
    pub const BUTTON_WIDTH: f32 = 46.0;
    /// Logical height matching the standalone titlebar strip.
    pub const BUTTON_HEIGHT: f32 = 40.0;
    /// Total logical width reserved by all three caption buttons.
    pub const TOTAL_WIDTH: f32 = Self::BUTTON_WIDTH * 3.0;
    const ICON_SIZE: f32 = 10.0;
    const HOVER_BG: Color = Color::Rgba(255, 255, 255, 18);
    const PRESSED_BG: Color = Color::Rgba(255, 255, 255, 30);
    const CLOSE_HOVER_BG: Color = Color::Rgba(196, 43, 28, 255);
    const CLOSE_PRESSED_BG: Color = Color::Rgba(178, 38, 25, 255);

    /// Creates caption controls targeting the window identified by `window_id`.
    pub fn new(window_id: Rc<StdCell<Option<WindowId>>>) -> Self {
        Self {
            window_id,
            on_close: None,
        }
    }

    /// Overrides the close (`×`) button action so the host shell can prompt for confirmation
    /// before closing the window and its tabs.
    pub fn on_close(mut self, callback: impl Fn() + 'static) -> Self {
        self.on_close = Some(Rc::new(callback));
        self
    }

    fn resolve_window(slot: &StdCell<Option<WindowId>>) -> WindowId {
        slot.get().unwrap_or(WindowId::MAIN)
    }

    fn build(&self, _ctx: &BuildContext) -> impl Widget {
        let min_win = Rc::clone(&self.window_id);
        let max_win = Rc::clone(&self.window_id);
        let close_win = Rc::clone(&self.window_id);
        let on_close = self.on_close.clone();
        let is_maximized = Self::resolve_window(&self.window_id).is_maximized();

        let min_btn = caption_button(
            CaptionIcon::Minimize,
            CaptionIcon::Minimize,
            false,
            move || {
                Self::resolve_window(&min_win).set_minimized(true);
            },
        );
        let max_icon = if is_maximized {
            CaptionIcon::Restore
        } else {
            CaptionIcon::Maximize
        };
        let max_btn = caption_button(max_icon, max_icon, false, move || {
            Self::resolve_window(&max_win).toggle_maximized();
        });
        let close_btn = caption_button(
            CaptionIcon::Close,
            CaptionIcon::CloseHover,
            true,
            move || {
                if let Some(cb) = &on_close {
                    cb();
                } else {
                    Self::resolve_window(&close_win).close();
                }
            },
        );

        Container::new()
            .width(Self::TOTAL_WIDTH)
            .height(Self::BUTTON_HEIGHT)
            .child(Row::new().children([min_btn, max_btn, close_btn]))
    }
}

fn caption_button(
    normal_icon: CaptionIcon,
    hover_icon: CaptionIcon,
    is_close: bool,
    on_press: impl Fn() + 'static,
) -> AnyWidget {
    Button::new()
        .no_decor()
        .on_press(on_press)
        .build(move |state: ButtonVisualState| {
            let bg = if is_close {
                if state.is_pressed {
                    WindowCaptionButtons::CLOSE_PRESSED_BG
                } else if state.is_hovered {
                    WindowCaptionButtons::CLOSE_HOVER_BG
                } else {
                    Color::Transparent
                }
            } else if state.is_pressed {
                WindowCaptionButtons::PRESSED_BG
            } else if state.is_hovered {
                WindowCaptionButtons::HOVER_BG
            } else {
                Color::Transparent
            };
            let icon = if state.is_hovered || state.is_pressed {
                caption_icon(hover_icon)
            } else {
                caption_icon(normal_icon)
            };
            Container::new()
                .width(WindowCaptionButtons::BUTTON_WIDTH)
                .height(WindowCaptionButtons::BUTTON_HEIGHT)
                .color(bg)
                .child(
                    Center::new().child(
                        Svg::new(icon)
                            .width(WindowCaptionButtons::ICON_SIZE.px())
                            .height(WindowCaptionButtons::ICON_SIZE.px()),
                    ),
                )
        })
        .notype()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_caption_button_svgs_parse_cleanly() {
        for kind in [
            CaptionIcon::Minimize,
            CaptionIcon::Maximize,
            CaptionIcon::Restore,
            CaptionIcon::Close,
            CaptionIcon::CloseHover,
        ] {
            let _ = caption_icon(kind);
        }
    }

    #[test]
    fn window_caption_buttons_render_and_dispatch_window_commands_on_click() {
        use aimer::quiver::windows::host::{Request, WindowCommand, drain};
        use aimer::quiver::winit::dpi::PhysicalPosition;
        use aimer::quiver::winit::event::{DeviceId, ElementState, MouseButton, WindowEvent};

        let slot = Rc::new(StdCell::new(Some(WindowId::MAIN)));
        let mut app = AimerApp::start_headless(WindowCaptionButtons::new(slot));
        app.render_frame();
        drain();

        let click_at = |app: &mut aimer::quiver::HeadlessAimerApp<_>, x: f64, y: f64| {
            let device_id = DeviceId::dummy();
            app.send_window_event(WindowEvent::CursorMoved {
                device_id,
                position: PhysicalPosition::new(x, y),
            });
            for state in [ElementState::Pressed, ElementState::Released] {
                app.send_window_event(WindowEvent::MouseInput {
                    device_id,
                    state,
                    button: MouseButton::Left,
                });
            }
            app.render_frame();
        };

        // Minimize (x=23), Maximize/Restore (x=69), Close (x=115).
        click_at(&mut app, 23.0, 20.0);
        click_at(&mut app, 69.0, 20.0);
        click_at(&mut app, 115.0, 20.0);

        let commands: Vec<WindowCommand> = drain()
            .into_iter()
            .filter_map(|req| match req {
                Request::Command(WindowId::MAIN, cmd) => Some(cmd),
                _ => None,
            })
            .collect();
        assert_eq!(
            commands,
            vec![
                WindowCommand::SetMinimized(true),
                WindowCommand::ToggleMaximized,
                WindowCommand::Close,
            ]
        );
    }

    #[test]
    fn custom_on_close_intercepts_close_button_without_closing_window_immediately() {
        use aimer::quiver::windows::host::{Request, WindowCommand, drain};
        use aimer::quiver::winit::dpi::PhysicalPosition;
        use aimer::quiver::winit::event::{DeviceId, ElementState, MouseButton, WindowEvent};

        let close_clicks = Rc::new(StdCell::new(0usize));
        let close_clicks_cb = Rc::clone(&close_clicks);
        let slot = Rc::new(StdCell::new(Some(WindowId::MAIN)));
        let mut app = AimerApp::start_headless(
            WindowCaptionButtons::new(slot).on_close(move || {
                close_clicks_cb.set(close_clicks_cb.get() + 1);
            }),
        );
        app.render_frame();
        drain();

        let device_id = DeviceId::dummy();
        app.send_window_event(WindowEvent::CursorMoved {
            device_id,
            position: PhysicalPosition::new(115.0, 20.0),
        });
        for state in [ElementState::Pressed, ElementState::Released] {
            app.send_window_event(WindowEvent::MouseInput {
                device_id,
                state,
                button: MouseButton::Left,
            });
        }
        app.render_frame();

        assert_eq!(close_clicks.get(), 1);
        let closed = drain()
            .into_iter()
            .any(|req| matches!(req, Request::Command(_, WindowCommand::Close)));
        assert!(!closed, "custom on_close must prevent immediate WindowCommand::Close");
    }
}
