//! Minimal floating scrollback search bar (`Cmd+F` / `Ctrl+F`) using Lucide icons.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use aimer::decoration::{BorderSlice, BorderStyle, BoxBorder, BoxDecoration};
use aimer::events::element::{Modifiers, NamedKey};
use aimer::input::TextEditingController;
use aimer::input::button::Button;
use aimer::input::input::TextField;
use aimer::style::*;
use aimer::{Icons, StaticSvg, Svg, SvgDocument, *};

thread_local! {
    static TINTED_ICONS: RefCell<HashMap<(usize, [u8; 4]), SvgDocument>> =
        RefCell::new(HashMap::new());
}

fn tinted_icon(icon: &'static StaticSvg, color: Color) -> SvgDocument {
    let (r, g, b, a) = color.to_rgba();
    let key = (icon.source().as_ptr() as usize, [r, g, b, a]);
    TINTED_ICONS.with(|cache| {
        cache
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| {
                let source = icon
                    .source()
                    .replace("currentColor", &format!("#{r:02x}{g:02x}{b:02x}"));
                SvgDocument::from_svg(source.as_bytes()).expect("Lucide icon is valid SVG")
            })
            .clone()
    })
}

/// Minimal floating search overlay positioned in the top-right corner of the terminal.
#[derive(Clone, StatelessWidget)]
pub struct SearchBar {
    controller: TextEditingController,
    focus_node: FocusNode,
    match_count: usize,
    active_match: Option<usize>,
    on_query_change: Rc<dyn Fn(String)>,
    on_next: Rc<dyn Fn()>,
    on_prev: Rc<dyn Fn()>,
    on_close: Rc<dyn Fn()>,
}

impl SearchBar {
    /// Creates a new search bar bound to `controller`, `focus_node`, and navigation callbacks.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        controller: TextEditingController,
        focus_node: FocusNode,
        match_count: usize,
        active_match: Option<usize>,
        on_query_change: impl Fn(String) + 'static,
        on_next: impl Fn() + 'static,
        on_prev: impl Fn() + 'static,
        on_close: impl Fn() + 'static,
    ) -> Self {
        Self {
            controller,
            focus_node,
            match_count,
            active_match,
            on_query_change: Rc::new(on_query_change),
            on_next: Rc::new(on_next),
            on_prev: Rc::new(on_prev),
            on_close: Rc::new(on_close),
        }
    }

    fn build(&self, _ctx: &BuildContext) -> impl Widget {
        let font = FontFamily::SANS_SERIF;
        let on_change = Rc::clone(&self.on_query_change);
        let on_next_key = Rc::clone(&self.on_next);
        let on_prev_key = Rc::clone(&self.on_prev);
        let on_close_key = Rc::clone(&self.on_close);
        let on_next_btn = Rc::clone(&self.on_next);
        let on_prev_btn = Rc::clone(&self.on_prev);
        let on_close_btn = Rc::clone(&self.on_close);
        let on_next_field = Rc::clone(&self.on_next);
        let on_prev_field = Rc::clone(&self.on_prev);
        let on_close_field = Rc::clone(&self.on_close);

        let has_matches = self.match_count > 0;
        let nav_color = if has_matches {
            Color::Rgba(188, 194, 208, 255)
        } else {
            Color::Rgba(106, 112, 126, 255)
        };
        let close_color = Color::Rgba(176, 182, 196, 255);

        // 36px outer height - 2px border = 34px inner height; 13px font (~16px line) centers at top=9.
        let field = TextField::new()
            .controller(self.controller.clone())
            .focus_node(self.focus_node.clone())
            .auto_focus(true)
            .hint("Find")
            .hint_style(
                TextStyle::new()
                    .font_family(font)
                    .font_size(13)
                    .color(Color::Rgba(142, 148, 162, 255)),
            )
            .text_style(
                TextStyle::new()
                    .font_family(font)
                    .font_size(13)
                    .color(Color::Rgba(238, 240, 246, 255)),
            )
            .decoration(Color::Transparent)
            .padding(LayoutSpacing::new().left(4).right(4).top(9))
            .on_changed(move |text: String| on_change(text))
            .on_key(move |key: &NamedKey, mods: &Modifiers| match key {
                NamedKey::Escape => {
                    on_close_field();
                    true
                }
                NamedKey::Enter => {
                    if mods.shift {
                        on_prev_field();
                    } else {
                        on_next_field();
                    }
                    true
                }
                _ => false,
            });

        let mut row_items: Vec<AnyWidget> = vec![Expanded::new().box_child(field)];

        if let (Some(idx), total) = (self.active_match, self.match_count) {
            if total > 0 {
                row_items.push(SizedBox::new().width(6).boxed());
                row_items.push(
                    Text::new(format!("{}/{}", idx + 1, total))
                        .text_style(
                            TextStyle::new()
                                .font_family(font)
                                .font_size(11)
                                .color(Color::Rgba(142, 148, 162, 255)),
                        )
                        .boxed(),
                );
            }
        }

        row_items.push(SizedBox::new().width(6).boxed());
        row_items.push(lucide_icon_btn(
            Icons::CHEVRON_UP,
            15.0,
            nav_color,
            move || on_prev_btn(),
        ));
        row_items.push(lucide_icon_btn(
            Icons::CHEVRON_DOWN,
            15.0,
            nav_color,
            move || on_next_btn(),
        ));
        row_items.push(lucide_icon_btn(
            Icons::X,
            14.0,
            close_color,
            move || on_close_btn(),
        ));

        let bar = Container::new()
            .width(292)
            .height(36)
            .padding(LayoutSpacing::new().left(12).right(8))
            .decoration(
                BoxDecoration::new()
                    .background_color(Color::Rgba(38, 41, 49, 248))
                    .border_radius(BorderRadius::all(12.px()))
                    .border(BoxBorder::all(
                        BorderSlice::new()
                            .stroke(1.px())
                            .color(Color::Rgba(70, 76, 90, 200))
                            .style(BorderStyle::Solid),
                    )),
            )
            .child(
                Row::new()
                    .vertical_alignment(BoxAlignment::Center)
                    .children(row_items),
            );

        Shortcuts::new()
            .window(true)
            .bind_str("Enter", move || on_next_key())
            .bind_str("Shift+Enter", move || on_prev_key())
            .bind_str("Escape", move || on_close_key())
            .child(bar)
    }
}

fn lucide_icon_btn(
    icon: &'static StaticSvg,
    icon_size: f32,
    color: Color,
    on_press: impl Fn() + 'static,
) -> AnyWidget {
    Button::new()
        .on_press(on_press)
        .decoration(Color::Transparent)
        .box_child(
            Container::new().width(24).height(24).child(
                Center::new().child(
                    Svg::new(tinted_icon(icon, color))
                        .width(icon_size.px())
                        .height(icon_size.px()),
                ),
            ),
        )
}
