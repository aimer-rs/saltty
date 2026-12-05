//! Animated pill tab bar with X-axis expand/collapse transitions and drag-to-reposition.

use std::cell::{Cell as StdCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use aimer::time::Instant;

use aimer::canvas::{
    Canvas, FontFamily, FontStyle, Rect, RenderColor, TextHorizontalAlign, TextOverflowMode,
};
use aimer::cupid::utilities::Vec2d as CupidVec2d;
use aimer::events::element::ElementEvent;
use aimer::events::pointer::PointerButton;
use aimer::{
    AnyElement, BuildContext, Drawable, Element, EventElement, EventResult, EventTreeRole,
    InteractionBounds, InteractionSource, Key, LayoutElement, PointerKey, Rebuildable,
    ResolvedSize, Vec2d, VisitorElement, Widget,
};

use super::palette::TerminalTheme;

/// Snapshot of a single tab passed to [`TabBar`].
#[derive(Clone, Debug)]
pub struct TabBarItem {
    pub id: u64,
    pub title: String,
    pub active: bool,
    pub animate_open: bool,
    pub created_at: Instant,
    pub closing_at: Option<Instant>,
    pub pulse_at: Option<Instant>,
}

/// Top titlebar tab strip widget supporting X-axis open/close animations and horizontal drag reorder.
#[derive(Clone)]
pub struct TabBar {
    items: Vec<TabBarItem>,
    theme: TerminalTheme,
    font_family: FontFamily,
    left_inset: f32,
    right_inset: f32,
    height: f32,
    on_select: Rc<dyn Fn(u64)>,
    on_reorder: Rc<dyn Fn(usize, usize)>,
    on_close_finished: Rc<dyn Fn(u64)>,
    needs_update: Option<Rc<dyn Fn() -> bool>>,
    on_update: Option<Rc<dyn Fn()>>,
}

impl TabBar {
    /// Creates a new tab bar for the standalone window titlebar strip.
    pub fn new(
        items: Vec<TabBarItem>,
        on_select: impl Fn(u64) + 'static,
        on_reorder: impl Fn(usize, usize) + 'static,
        on_close_finished: impl Fn(u64) + 'static,
    ) -> Self {
        Self {
            items,
            theme: TerminalTheme::default(),
            font_family: FontFamily::SANS_SERIF,
            left_inset: 80.0,
            right_inset: 44.0,
            height: 40.0,
            on_select: Rc::new(on_select),
            on_reorder: Rc::new(on_reorder),
            on_close_finished: Rc::new(on_close_finished),
            needs_update: None,
            on_update: None,
        }
    }

    /// Sets the visual theme.
    pub fn theme(mut self, theme: TerminalTheme) -> Self {
        self.theme = theme;
        self
    }

    /// Registers a lightweight dirty check queried during `paint_needs_recording` so external
    /// updates (such as background tab title changes) can wake an otherwise idle tab bar.
    pub fn needs_update(mut self, check: impl Fn() -> bool + 'static) -> Self {
        self.needs_update = Some(Rc::new(check));
        self
    }

    /// Registers a per-frame callback invoked during the tab bar's update/paint pass.
    pub fn on_update(mut self, callback: impl Fn() + 'static) -> Self {
        self.on_update = Some(Rc::new(callback));
        self
    }
}

impl Widget for TabBar {
    fn key(&self) -> Option<Key> {
        Some(Key::from("saltty-tab-bar"))
    }

    fn to_element(self, _ctx: &BuildContext) -> AnyElement {
        TabBarElement {
            items: RefCell::new(self.items),
            theme: self.theme,
            font_family: self.font_family,
            left_inset: self.left_inset,
            right_inset: self.right_inset,
            height: self.height,
            on_select: RefCell::new(self.on_select),
            on_reorder: RefCell::new(self.on_reorder),
            on_close_finished: RefCell::new(self.on_close_finished),
            needs_update: self.needs_update,
            on_update: self.on_update,
            last_width: StdCell::new(890.0),
            bounds: InteractionBounds::new(),
            drag: RefCell::new(None),
            paint_ver: StdCell::new(1),
            last_painted_ver: StdCell::new(0),
            finished_notified: RefCell::new(Vec::new()),
        }
        .boxed()
    }
}

#[derive(Clone, Copy, Debug)]
struct DragState {
    tab_id: u64,
    start_pointer_x: f32,
    current_pointer_x: f32,
    /// Offset from the tab's left edge where the user grabbed it.
    grab_offset_x: f32,
    active: bool,
}

struct TabBarElement {
    items: RefCell<Vec<TabBarItem>>,
    theme: TerminalTheme,
    font_family: FontFamily,
    left_inset: f32,
    right_inset: f32,
    height: f32,
    on_select: RefCell<Rc<dyn Fn(u64)>>,
    on_reorder: RefCell<Rc<dyn Fn(usize, usize)>>,
    on_close_finished: RefCell<Rc<dyn Fn(u64)>>,
    needs_update: Option<Rc<dyn Fn() -> bool>>,
    on_update: Option<Rc<dyn Fn()>>,
    last_width: StdCell<f32>,
    bounds: InteractionBounds,
    drag: RefCell<Option<DragState>>,
    paint_ver: StdCell<u64>,
    last_painted_ver: StdCell<u64>,
    finished_notified: RefCell<Vec<u64>>,
}

impl TabBarElement {
    const TRACK_HEIGHT: f32 = 28.0;
    const TRACK_INSET: f32 = 2.0;
    const PILL_HEIGHT: f32 = Self::TRACK_HEIGHT - Self::TRACK_INSET * 2.0;
    const PILL_GAP: f32 = 0.0;
    const DIVIDER_HEIGHT: f32 = 14.0;
    const DRAG_THRESHOLD_PX: f32 = 4.0;
    const OPEN_DURATION_SECS: f32 = 0.17;
    const CLOSE_DURATION_SECS: f32 = 0.14;
    const PULSE_DURATION_SECS: f32 = 0.72;

    fn bump_paint(&self) {
        self.paint_ver.set(self.paint_ver.get().wrapping_add(1));
    }

    fn compute_layout(&self, now: Instant) -> (Vec<(f32, f32)>, bool, Vec<u64>) {
        let items = self.items.borrow();
        let inner_start_x = self.left_inset + Self::TRACK_INSET;
        let inner_w = (self.last_width.get()
            - self.left_inset
            - self.right_inset
            - Self::TRACK_INSET * 2.0)
            .max(20.0);
        let mut factors = Vec::with_capacity(items.len());
        let mut any_animating = false;
        let mut finished_closing = Vec::new();

        for item in items.iter() {
            let (factor, animating, done_closing) =
                tab_width_factor(item, now, Self::OPEN_DURATION_SECS, Self::CLOSE_DURATION_SECS);
            let (_, pulsing) = tab_pulse_strength(item.pulse_at, now, Self::PULSE_DURATION_SECS);
            factors.push(factor);
            if animating || pulsing {
                any_animating = true;
            }
            if done_closing {
                finished_closing.push(item.id);
            }
        }

        let rects = compute_pill_rects(&factors, inner_start_x, inner_w, Self::PILL_GAP);
        (rects, any_animating, finished_closing)
    }

    fn show_pill_mode(&self) -> bool {
        self.items.borrow().len() > 1
    }
}

impl LayoutElement for TabBarElement {
    fn computed_size(&self, ctx: &BuildContext) -> ResolvedSize {
        let scale = ctx.scale.max(1.0);
        let logical_w = (ctx.parent_size.width / scale).max(100.0);
        self.last_width.set(logical_w);
        ResolvedSize {
            width: ctx.parent_size.width.max(100.0),
            height: self.height * scale,
        }
    }

    fn content_size(&self, ctx: &BuildContext) -> ResolvedSize {
        self.computed_size(ctx)
    }

    fn pos_start_end(&self) -> Option<(Vec2d, Vec2d)> {
        self.bounds.pos_start_end()
    }
}

impl Drawable for TabBarElement {
    fn update(&self, ctx: &BuildContext) {
        let size = self.computed_size(ctx);
        let scale = ctx.scale.max(1.0);
        self.bounds.measure(&ctx.canvas, scale, size.width, size.height);

        let now = Instant::now();
        let (_, any_animating, finished_closing) = self.compute_layout(now);

        if any_animating {
            self.bump_paint();
            aimer::events::window::request_animation_frame();
        }

        if !finished_closing.is_empty() {
            let mut notified = self.finished_notified.borrow_mut();
            let cb = self.on_close_finished.borrow().clone();
            for tab_id in finished_closing {
                if !notified.contains(&tab_id) {
                    notified.push(tab_id);
                    cb(tab_id);
                }
            }
        }

        if let Some(cb) = &self.on_update {
            cb();
        }
    }

    fn interaction_size(&self, ctx: &BuildContext) -> Option<ResolvedSize> {
        Some(self.computed_size(ctx))
    }

    fn adopt_interaction_source(&self, source: InteractionSource) {
        self.bounds.adopt(source);
    }

    fn can_paint(&self, _ctx: &BuildContext) -> bool {
        true
    }

    fn paint_needs_recording(&self, _ctx: &BuildContext) -> bool {
        self.paint_ver.get() != self.last_painted_ver.get()
            || self.needs_update.as_ref().is_some_and(|check| check())
    }

    fn paint(&self, ctx: &BuildContext) {
        if let Some(cb) = &self.on_update {
            cb();
        }
        let size = self.computed_size(ctx);
        let scale = ctx.scale.max(1.0);
        let logical_w = size.width / scale;
        let canvas = Canvas::of(ctx);

        // Seamless titlebar background.
        canvas.fill_rect(
            Rect::new(0.0, 0.0, logical_w, self.height),
            self.theme.background,
        );

        let now = Instant::now();
        let (rects, _, _) = self.compute_layout(now);
        let items = self.items.borrow();

        if items.is_empty() {
            self.last_painted_ver.set(self.paint_ver.get());
            return;
        }

        // Single tab: clean vertically centered title beside the macOS traffic lights.
        if items.len() == 1 {
            let title = if items[0].title.is_empty() {
                "~"
            } else {
                items[0].title.as_str()
            };
            let (pulse, _) = tab_pulse_strength(items[0].pulse_at, now, Self::PULSE_DURATION_SECS);
            let muted = self.theme.title_muted;
            let text_color = if pulse > 0.0 {
                let lerp = |a: u8, b: u8| -> u8 {
                    (a as f32 + (b as f32 - a as f32) * pulse).round().clamp(0.0, 255.0) as u8
                };
                RenderColor::rgba8(
                    lerp(muted[0], 244),
                    lerp(muted[1], 114),
                    lerp(muted[2], 182),
                    255,
                )
            } else {
                RenderColor::rgba8(muted[0], muted[1], muted[2], muted[3])
            };
            let baseline_y = (self.height * 0.5) + 13.0 * 0.36;
            canvas.draw_text_styled(
                Arc::<str>::from(title),
                CupidVec2d::new(self.left_inset, baseline_y),
                13.0,
                text_color,
                Some((logical_w - self.left_inset - self.right_inset).max(40.0)),
                None,
                TextOverflowMode::Ellipsis,
                TextHorizontalAlign::Left,
                self.font_family,
                FontStyle::Normal,
                if pulse > 0.25 { 600 } else { 400 },
                None,
                true,
            );
            self.last_painted_ver.set(self.paint_ver.get());
            return;
        }

        let track_y = (self.height - Self::TRACK_HEIGHT) * 0.5;
        let track_w = (logical_w - self.left_inset - self.right_inset).max(24.0);
        let track_radius = [Self::TRACK_HEIGHT * 0.5; 4];

        // Outer segmented pill track containing all tabs.
        canvas.fill_rect_with_border(
            Rect::new(self.left_inset, track_y, track_w, Self::TRACK_HEIGHT),
            RenderColor::rgba8(33, 37, 45, 255),
            track_radius,
            1.0,
            RenderColor::rgba8(54, 60, 72, 255),
        );

        let pill_y = track_y + Self::TRACK_INSET;
        let pill_radius = [Self::PILL_HEIGHT * 0.5; 4];
        let drag = *self.drag.borrow();
        let dragged_id = drag.and_then(|d| d.active.then_some(d.tab_id));

        // Subtle vertical dividers between adjacent inactive tabs inside the track.
        let divider_y = track_y + (Self::TRACK_HEIGHT - Self::DIVIDER_HEIGHT) * 0.5;
        for i in 0..items.len().saturating_sub(1) {
            let left = &items[i];
            let right = &items[i + 1];
            let touches_active = left.active
                || right.active
                || dragged_id == Some(left.id)
                || dragged_id == Some(right.id);
            if touches_active {
                continue;
            }
            if let (Some(&(lx, lw)), Some(&(_, rw))) = (rects.get(i), rects.get(i + 1)) {
                if lw > 6.0 && rw > 6.0 {
                    canvas.fill_rect(
                        Rect::new(lx + lw - 0.5, divider_y, 1.0, Self::DIVIDER_HEIGHT),
                        [74, 80, 96, 170],
                    );
                }
            }
        }

        // Draw non-dragged tabs first, then draw the actively dragged pill on top.
        let mut dragged_draw: Option<(usize, f32, f32)> = None;

        for (idx, item) in items.iter().enumerate() {
            let Some(&(x, w)) = rects.get(idx) else {
                continue;
            };
            if w < 2.0 {
                continue;
            }
            if let Some(d) = drag {
                if d.active && d.tab_id == item.id {
                    let min_x = self.left_inset + Self::TRACK_INSET;
                    let max_x = (self.left_inset + track_w - Self::TRACK_INSET - w).max(min_x);
                    let dx = (d.current_pointer_x - d.grab_offset_x).clamp(min_x, max_x);
                    dragged_draw = Some((idx, dx, w));
                    continue;
                }
            }
            let (pulse, _) = tab_pulse_strength(item.pulse_at, now, Self::PULSE_DURATION_SECS);
            self.draw_tab(&canvas, item, x, pill_y, w, pill_radius, false, pulse);
        }

        if let Some((idx, dx, w)) = dragged_draw {
            if let Some(item) = items.get(idx) {
                let (pulse, _) = tab_pulse_strength(item.pulse_at, now, Self::PULSE_DURATION_SECS);
                self.draw_tab(&canvas, item, dx, pill_y, w, pill_radius, true, pulse);
            }
        }

        self.last_painted_ver.set(self.paint_ver.get());
    }
}

impl TabBarElement {
    #[allow(clippy::too_many_arguments)]
    fn draw_tab(
        &self,
        canvas: &Canvas,
        item: &TabBarItem,
        x: f32,
        y: f32,
        w: f32,
        radius: [f32; 4],
        is_dragged: bool,
        pulse: f32,
    ) {
        let (text_color, weight) = if item.active || is_dragged {
            let fill = if is_dragged {
                RenderColor::rgba8(54, 60, 74, 255)
            } else {
                RenderColor::rgba8(44, 49, 60, 255)
            };
            let base_border_alpha: f32 = if is_dragged { 220.0 } else { 135.0 };
            let border_alpha = (base_border_alpha + pulse * (255.0 - base_border_alpha))
                .round()
                .clamp(0.0, 255.0) as u8;
            let border_width = 1.0 + pulse * 1.25;
            let border_color = RenderColor::rgba8(244, 114, 182, border_alpha);
            canvas.fill_rect_with_border(
                Rect::new(x, y, w, Self::PILL_HEIGHT),
                fill,
                radius,
                border_width,
                border_color,
            );
            if pulse > 0.0 {
                let glow_alpha = (pulse * 78.0).round().clamp(0.0, 255.0) as u8;
                canvas.fill_rect_with_border(
                    Rect::new(x, y, w, Self::PILL_HEIGHT),
                    RenderColor::rgba8(244, 114, 182, glow_alpha),
                    radius,
                    0.0,
                    RenderColor::transparent(),
                );
            }
            (RenderColor::rgba8(244, 114, 182, 255), 700u16)
        } else {
            if pulse > 0.0 {
                let glow_alpha = (pulse * 56.0).round().clamp(0.0, 255.0) as u8;
                let border_alpha = (pulse * 180.0).round().clamp(0.0, 255.0) as u8;
                canvas.fill_rect_with_border(
                    Rect::new(x, y, w, Self::PILL_HEIGHT),
                    RenderColor::rgba8(244, 114, 182, glow_alpha),
                    radius,
                    1.0,
                    RenderColor::rgba8(244, 114, 182, border_alpha),
                );
            }
            (RenderColor::rgba8(166, 173, 190, 255), 400u16)
        };

        // Only draw label once tab is wide enough to hold text cleanly.
        if w >= 28.0 {
            let label = if item.title.is_empty() {
                "~"
            } else {
                item.title.as_str()
            };
            let pad = 10.0;
            let text_w = (w - pad * 2.0).max(8.0);
            let baseline_y = y + (Self::PILL_HEIGHT * 0.5) + 12.0 * 0.36;
            canvas.draw_text_styled(
                Arc::<str>::from(label),
                CupidVec2d::new(x + pad, baseline_y),
                12.0,
                text_color,
                Some(text_w),
                None,
                TextOverflowMode::Ellipsis,
                TextHorizontalAlign::Center,
                self.font_family,
                FontStyle::Normal,
                weight,
                None,
                true,
            );
        }
    }
}

impl EventElement for TabBarElement {
    fn event_tree_role(&self) -> EventTreeRole {
        EventTreeRole::IndexedHitTestBoundary
    }

    fn occludes_pointer_at(&self, pos: Vec2d) -> bool {
        self.show_pill_mode() && pos.x >= self.left_inset
    }

    fn on_event(&self, event: &ElementEvent) -> EventResult {
        if !self.show_pill_mode() {
            return EventResult::ignored();
        }

        match event {
            ElementEvent::PointerDown(info) => {
                if self.bounds.get_bounds().is_some()
                    && !self.bounds.is_inside(info.pos.x, info.pos.y)
                {
                    return EventResult::ignored();
                }
                let track_y = (self.height - Self::TRACK_HEIGHT) * 0.5;
                if info.button != PointerButton::Primary
                    || info.pos.x < self.left_inset
                    || info.pos.y < track_y
                    || info.pos.y > track_y + Self::TRACK_HEIGHT
                {
                    return EventResult::ignored();
                }
                let (rects, _, _) = self.compute_layout(Instant::now());
                let hit = {
                    let items = self.items.borrow();
                    rects.iter().enumerate().find_map(|(idx, &(x, w))| {
                        let item = items.get(idx)?;
                        if item.closing_at.is_none() && info.pos.x >= x && info.pos.x <= x + w {
                            Some((item.id, x, item.active))
                        } else {
                            None
                        }
                    })
                };

                let Some((tab_id, pill_x, already_active)) = hit else {
                    return EventResult::ignored();
                };

                *self.drag.borrow_mut() = Some(DragState {
                    tab_id,
                    start_pointer_x: info.pos.x,
                    current_pointer_x: info.pos.x,
                    grab_offset_x: info.pos.x - pill_x,
                    active: false,
                });

                if !already_active {
                    let on_select = self.on_select.borrow().clone();
                    on_select(tab_id);
                }
                self.bump_paint();
                EventResult::consumed()
                    .with_redraw()
                    .with_pointer_capture(PointerKey::new(info.source, info.id))
            }
            ElementEvent::PointerMove(info) => {
                let mut drag_ref = self.drag.borrow_mut();
                let Some(d) = drag_ref.as_mut() else {
                    return EventResult::ignored();
                };
                d.current_pointer_x = info.pos.x;
                if !d.active && (info.pos.x - d.start_pointer_x).abs() >= Self::DRAG_THRESHOLD_PX {
                    d.active = true;
                }
                if !d.active {
                    return EventResult::consumed();
                }

                let dragged_id = d.tab_id;
                let grab_offset = d.grab_offset_x;
                let pointer_x = d.current_pointer_x;
                drop(drag_ref);

                let (rects, _, _) = self.compute_layout(Instant::now());
                let maybe_move = {
                    let items = self.items.borrow();
                    items.iter().position(|t| t.id == dragged_id).and_then(|from| {
                        let &(_, w) = rects.get(from)?;
                        let dragged_center = (pointer_x - grab_offset) + w * 0.5;
                        let target = drag_target_index(&rects, from, dragged_center);
                        if target != from && items.get(target).is_some_and(|t| t.closing_at.is_none())
                        {
                            Some((from, target))
                        } else {
                            None
                        }
                    })
                };

                if let Some((from, to)) = maybe_move {
                    let on_reorder = self.on_reorder.borrow().clone();
                    on_reorder(from, to);
                }

                self.bump_paint();
                EventResult::consumed().with_redraw()
            }
            ElementEvent::PointerUp(info) => {
                if self.drag.borrow_mut().take().is_some() {
                    self.bump_paint();
                    return EventResult::consumed()
                        .with_redraw()
                        .with_pointer_release(PointerKey::new(info.source, info.id));
                }
                EventResult::ignored()
            }
            _ => EventResult::ignored(),
        }
    }
}

impl Rebuildable for TabBarElement {
    fn adopt_runtime_state_from(&self, old: &dyn Element) {
        if let Some(prev) = old.option_any().and_then(|a| a.downcast_ref::<Self>()) {
            *self.drag.borrow_mut() = *prev.drag.borrow();
            *self.finished_notified.borrow_mut() = prev.finished_notified.borrow().clone();
            self.last_width.set(prev.last_width.get());
        }
    }
}

impl VisitorElement for TabBarElement {}

impl Element for TabBarElement {
    fn name(&self) -> &'static str {
        "TabBar"
    }
}

#[inline]
fn ease_out_cubic(t: f32) -> f32 {
    let clamped = t.clamp(0.0, 1.0);
    1.0 - (1.0 - clamped).powi(3)
}

/// Computes `(pulse_strength, still_pulsing)` in `0.0..=1.0` for a double-pulse highlight.
pub(crate) fn tab_pulse_strength(
    pulse_at: Option<Instant>,
    now: Instant,
    duration_secs: f32,
) -> (f32, bool) {
    let Some(started_at) = pulse_at else {
        return (0.0, false);
    };
    let elapsed = now.saturating_duration_since(started_at).as_secs_f32();
    if elapsed >= duration_secs || duration_secs <= 0.0 {
        return (0.0, false);
    }
    let p = (elapsed / duration_secs).clamp(0.0, 1.0);
    let wave = (p * 2.0 * std::f32::consts::PI).sin().abs();
    let decay = 1.0 - p * 0.45;
    ((wave * decay).clamp(0.0, 1.0), true)
}

/// Computes `(width_factor, still_animating, finished_closing)` for a tab at `now`.
fn tab_width_factor(
    item: &TabBarItem,
    now: Instant,
    open_secs: f32,
    close_secs: f32,
) -> (f32, bool, bool) {
    if let Some(closing_at) = item.closing_at {
        let elapsed = now.saturating_duration_since(closing_at).as_secs_f32();
        let p = (elapsed / close_secs).clamp(0.0, 1.0);
        let factor = 1.0 - ease_out_cubic(p);
        let done = p >= 1.0;
        (factor, !done, done)
    } else if item.animate_open {
        let elapsed = now.saturating_duration_since(item.created_at).as_secs_f32();
        let p = (elapsed / open_secs).clamp(0.0, 1.0);
        let factor = ease_out_cubic(p);
        (factor, p < 1.0, false)
    } else {
        (1.0, false, false)
    }
}

/// Computes `(x, width)` pill positions that expand proportionally to `factors` across `avail_w`.
pub(crate) fn compute_pill_rects(
    factors: &[f32],
    start_x: f32,
    avail_w: f32,
    gap: f32,
) -> Vec<(f32, f32)> {
    let n = factors.len();
    if n == 0 {
        return Vec::new();
    }
    let total_factor: f32 = factors.iter().sum();
    if total_factor <= 1e-4 {
        return vec![(start_x, 0.0); n];
    }

    // Scale inter-tab gaps smoothly with the smaller neighboring factor so closing a tab
    // collapses its gap seamlessly too.
    let mut total_gap = 0.0f32;
    for i in 0..(n - 1) {
        total_gap += gap * factors[i].min(factors[i + 1]).clamp(0.0, 1.0);
    }
    let usable_w = (avail_w - total_gap).max(0.0);

    let mut out = Vec::with_capacity(n);
    let mut x = start_x;
    for i in 0..n {
        let w = usable_w * (factors[i] / total_factor);
        out.push((x, w));
        if i + 1 < n {
            let pair_gap = gap * factors[i].min(factors[i + 1]).clamp(0.0, 1.0);
            x += w + pair_gap;
        }
    }
    out
}

/// Computes the target tab index when dragging `dragged_idx` so its center is at `dragged_center_x`.
pub(crate) fn drag_target_index(
    rects: &[(f32, f32)],
    dragged_idx: usize,
    dragged_center_x: f32,
) -> usize {
    if rects.len() <= 1 || dragged_idx >= rects.len() {
        return dragged_idx;
    }
    for (idx, &(x, w)) in rects.iter().enumerate() {
        let center = x + w * 0.5;
        if idx < dragged_idx && dragged_center_x < center {
            return idx;
        }
        if idx > dragged_idx && dragged_center_x > center {
            return idx;
        }
    }
    dragged_idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pill_rects_split_equally_and_expand_smoothly() {
        // Two settled tabs share 50/50 minus the 8px gap.
        let rects = compute_pill_rects(&[1.0, 1.0], 80.0, 808.0, 8.0);
        assert_eq!(rects.len(), 2);
        assert!((rects[0].0 - 80.0).abs() < 1e-3);
        assert!((rects[0].1 - 400.0).abs() < 1e-3);
        assert!((rects[1].0 - 488.0).abs() < 1e-3);
        assert!((rects[1].1 - 400.0).abs() < 1e-3);

        // Mid-open animation: new tab at 0.25 factor takes 20% of width while first holds 80%.
        let anim = compute_pill_rects(&[1.0, 0.25], 80.0, 802.0, 8.0);
        assert!(anim[0].1 > anim[1].1 * 3.5);
        assert!(anim[1].1 > 0.0);
    }

    #[test]
    fn drag_target_index_swaps_when_crossing_neighbor_center() {
        let rects = compute_pill_rects(&[1.0, 1.0, 1.0], 0.0, 316.0, 8.0);
        // Centers are at 50, 158, 266.
        assert_eq!(drag_target_index(&rects, 0, 100.0), 0);
        assert_eq!(drag_target_index(&rects, 0, 170.0), 1);
        assert_eq!(drag_target_index(&rects, 2, 140.0), 1);
        assert_eq!(drag_target_index(&rects, 2, 40.0), 0);
    }

    #[test]
    fn dragging_second_pill_left_invokes_on_reorder_in_headless_app() {
        use aimer::quiver::winit::dpi::PhysicalPosition;
        use aimer::quiver::winit::event::{DeviceId, ElementState, MouseButton, WindowEvent};
        use aimer::AimerApp;

        let reordered: Rc<RefCell<Vec<(usize, usize)>>> = Rc::new(RefCell::new(Vec::new()));
        let reordered_cb = Rc::clone(&reordered);
        let now = Instant::now();
        let items = vec![
            TabBarItem {
                id: 1,
                title: "~".to_string(),
                active: false,
                animate_open: false,
                created_at: now,
                closing_at: None,
                pulse_at: None,
            },
            TabBarItem {
                id: 2,
                title: "/tmp".to_string(),
                active: true,
                animate_open: false,
                created_at: now,
                closing_at: None,
                pulse_at: None,
            },
        ];

        let bar = TabBar::new(
            items,
            |_| {},
            move |from, to| reordered_cb.borrow_mut().push((from, to)),
            |_| {},
        );
        let mut app = AimerApp::start_headless(bar);
        app.render_frame();

        let dev = DeviceId::dummy();
        // Default headless window is 1280px wide, so tab 0 is ~80..670 and tab 1 is ~678..1268.
        app.send_window_event(WindowEvent::CursorMoved {
            device_id: dev,
            position: PhysicalPosition::new(900.0, 20.0),
        });
        app.send_window_event(WindowEvent::MouseInput {
            device_id: dev,
            state: ElementState::Pressed,
            button: MouseButton::Left,
        });
        app.send_window_event(WindowEvent::CursorMoved {
            device_id: dev,
            position: PhysicalPosition::new(200.0, 20.0),
        });
        app.send_window_event(WindowEvent::MouseInput {
            device_id: dev,
            state: ElementState::Released,
            button: MouseButton::Left,
        });
        app.render_frame();

        assert_eq!(*reordered.borrow(), vec![(1, 0)]);
    }

    #[test]
    fn pulse_strength_peaks_twice_and_stops_after_duration() {
        use std::time::Duration;

        let start = Instant::now();
        assert_eq!(tab_pulse_strength(None, start, 0.72), (0.0, false));

        let (first_peak, active1) =
            tab_pulse_strength(Some(start), start + Duration::from_millis(180), 0.72);
        assert!(active1);
        assert!(first_peak > 0.8, "expected strong first peak, got {first_peak}");

        let (second_peak, active2) =
            tab_pulse_strength(Some(start), start + Duration::from_millis(540), 0.72);
        assert!(active2);
        assert!(
            second_peak > 0.5 && second_peak < first_peak,
            "expected decaying second peak, got {second_peak} vs {first_peak}"
        );

        assert_eq!(
            tab_pulse_strength(Some(start), start + Duration::from_millis(750), 0.72),
            (0.0, false)
        );
    }
}
