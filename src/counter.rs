use aimer::decoration::Decoration;
use aimer::input::button::Button;
use aimer::input::callback::VoidCallback;
use aimer::style::*;
use aimer::*;

#[derive(StatefulWidget)]
pub struct Counter(pub i32);

struct CounterState {
    count: i32,
}

// implement the State trait for CounterState
impl State<Counter> for CounterState {
    fn create(widget: Counter) -> Self {
        CounterState { count: widget.0 }
    }

    // build the widget with state
    fn build(this: StateView<Self>, _: &BuildContext) -> impl Widget {
        Container::new()
            .color(Color::WHITE)
            .padding(LayoutSpacing::new().top(20))
            .child(
                Column::new()
                    .vertical_alignment(BoxAlignment::Center)
                    .horizontal_alignment(BoxAlignment::Center)
                    .children([
                        Text::new("Widget with State")
                            .text_style(
                                TextStyle::new()
                                    .font_size(30)
                                    .color(Colors::Black)
                                    .font_weight(FontWeight::Bold),
                            )
                            .boxed(),
                        SizedBox::new().height(50).boxed(),
                        Text::new(format!("Clicked: {}", this.count))
                            .text_style(TextStyle::new().font_size(25).color(Colors::Black))
                            .boxed(),
                        SizedBox::new().height(50).boxed(),
                        my_button("Increase", move || {
                            this.set_state(|state| {
                                state.count += 1;
                            });
                        }),
                        SizedBox::new().height(20).boxed(),
                        my_button("Decrease", move || {
                            this.set_state(|state| {
                                state.count -= 1;
                            });
                        }),
                    ]),
            )
    }
}

// functional style widget
fn my_button(label: &str, on_click: impl Into<VoidCallback>) -> AnyWidget {
    Button::new()
        .on_press(on_click)
        .decoration([BorderRadius::all(8.px()).notype(), Color::BLACK.notype()])
        .box_child(
            Container::new().width(200).height(50).child(
                Text::new(label.to_string())
                    .text_align(TextAlign::MidCenter)
                    .text_style(TextStyle::new().color(Color::WHITE)),
            ),
        )
}
