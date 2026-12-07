//! Animated pill tab bar with X-axis expand/collapse transitions and drag-to-reposition.

use std::cell::{Cell as StdCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use aimer::time::Instant;

use aimer::animation::{Curve, PaintPresentation, curves};
use aimer::canvas::{
    Canvas, FontFamily, FontStyle, Mat3, Rect, RenderColor, TextHorizontalAlign, TextOverflowMode,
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
use super::tab_badge::TabBadge;

/// Snapshot of a single tab passed to [`TabBar`].
#[derive(Clone, Debug)]
pub struct TabBarItem {
    pub id: u64,
    pub title: String,
    pub active: bool,
    pub animate_open: bool,
    pub created_at: Instant,
    pub closing_at: Option<Instant>,
}

/// Tooltip metadata emitted when the pointer hovers over an ellipsized tab title.
#[derive(Clone, Debug, PartialEq)]
pub struct TabTooltip {
    pub tab_id: u64,
    pub title: String,
    pub anchor_center_x: f32,
    pub bar_width: f32,
}

#[derive(Clone, Debug)]
struct EllipsizedTab {
    tab_id: u64,
    title: String,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// Top titlebar tab strip widget supporting X-axis open/close animations and horizontal drag reorder.
#[derive(Clone)]
pub struct TabBar {
    items: Vec<TabBarItem>,
    badges: Vec<(u64, TabBadge)>,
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
    on_hover_tooltip: Option<Rc<dyn Fn(Option<TabTooltip>)>>,
    layout_rects: Option<Rc<RefCell<Vec<(u64, f32, f32)>>>>,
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
            badges: Vec::new(),
            theme: TerminalTheme::default(),
            font_family: FontFamily::SANS_SERIF,
            left_inset: if cfg!(target_os = "windows") {
                12.0
            } else {
                80.0
            },
            right_inset: if cfg!(target_os = "windows") {
                184.0
            } else {
                44.0
            },
            height: 40.0,
            on_select: Rc::new(on_select),
            on_reorder: Rc::new(on_reorder),
            on_close_finished: Rc::new(on_close_finished),
            needs_update: None,
            on_update: None,
            on_hover_tooltip: None,
            layout_rects: None,
        }
    }

    /// Sets the visual theme.
    pub fn theme(mut self, theme: TerminalTheme) -> Self {
        self.theme = theme;
        self
    }

    /// Sets the left inset in logical pixels (e.g. macOS traffic lights vs Windows margin).
    pub fn left_inset(mut self, inset: f32) -> Self {
        self.left_inset = inset.max(0.0);
        self
    }

    /// Sets the right inset in logical pixels (e.g. Windows caption buttons and drag gap).
    pub fn right_inset(mut self, inset: f32) -> Self {
        self.right_inset = inset.max(0.0);
        self
    }

    /// Sets the [`TabBadge`] of each tab, by id. A tab not listed has none.
    pub fn badges(mut self, badges: Vec<(u64, TabBadge)>) -> Self {
        self.badges = badges;
        self
    }

    /// Shares live `(tab_id, x, width)` pill geometry so compositor overlays like `AnimatedPaint`
    /// can align directly over any tab pill without re-recording the tab bar.
    pub fn layout_rects(mut self, rects: Rc<RefCell<Vec<(u64, f32, f32)>>>) -> Self {
        self.layout_rects = Some(rects);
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

    /// Registers a callback invoked when the pointer enters or leaves an ellipsized tab title.
    pub fn on_hover_tooltip(mut self, callback: impl Fn(Option<TabTooltip>) + 'static) -> Self {
        self.on_hover_tooltip = Some(Rc::new(callback));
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
            badges: self.badges,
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
            on_hover_tooltip: self.on_hover_tooltip,
            layout_rects: self.layout_rects,
            last_width: StdCell::new(890.0),
            bounds: InteractionBounds::new(),
            drag: RefCell::new(None),
            paint_ver: StdCell::new(1),
            last_painted_ver: StdCell::new(0),
            finished_notified: RefCell::new(Vec::new()),
            ellipsized_tabs: RefCell::new(Vec::new()),
            hovered_tooltip: RefCell::new(None),
            tab_full_widths: RefCell::new(Vec::new()),
            hover_progress: RefCell::new(Vec::new()),
            last_hover_tick: StdCell::new(Instant::now()),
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
    badges: Vec<(u64, TabBadge)>,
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
    on_hover_tooltip: Option<Rc<dyn Fn(Option<TabTooltip>)>>,
    layout_rects: Option<Rc<RefCell<Vec<(u64, f32, f32)>>>>,
    last_width: StdCell<f32>,
    bounds: InteractionBounds,
    drag: RefCell<Option<DragState>>,
    paint_ver: StdCell<u64>,
    last_painted_ver: StdCell<u64>,
    finished_notified: RefCell<Vec<u64>>,
    ellipsized_tabs: RefCell<Vec<EllipsizedTab>>,
    hovered_tooltip: RefCell<Option<TabTooltip>>,
    tab_full_widths: RefCell<Vec<(u64, f32)>>,
    hover_progress: RefCell<Vec<(u64, f32)>>,
    last_hover_tick: StdCell<Instant>,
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
    const HOVER_EXPAND_SECS: f32 = 0.16;
    const MIN_NEIGHBOR_WIDTH: f32 = 56.0;
    const HOVER_EXTRA_PAD: f32 = 24.0;

    fn badge(&self, tab_id: u64) -> Option<TabBadge> {
        self.badges.iter().find(|(id, _)| *id == tab_id).map(|&(_, badge)| badge)
    }

    fn bump_paint(&self) {
        self.paint_ver.set(self.paint_ver.get().wrapping_add(1));
    }

    fn advance_hover_progress(&self, now: Instant) -> bool {
        let prev_tick = self.last_hover_tick.replace(now);
        let dt = now.saturating_duration_since(prev_tick).as_secs_f32().min(0.1);
        let step = if dt <= 0.0 {
            0.0
        } else {
            dt / Self::HOVER_EXPAND_SECS
        };

        let hovered_id = if self.drag.borrow().is_some() {
            None
        } else {
            self.hovered_tooltip.borrow().as_ref().map(|t| t.tab_id)
        };
        let items = self.items.borrow();
        let mut progress = self.hover_progress.borrow_mut();

        // Keep entries only for current tabs.
        progress.retain(|(id, _)| items.iter().any(|t| t.id == *id));
        if let Some(hid) = hovered_id {
            if !progress.iter().any(|(id, _)| *id == hid) {
                progress.push((hid, 0.0));
            }
        }

        let mut animating = false;
        for (id, val) in progress.iter_mut() {
            let target = if hovered_id == Some(*id) { 1.0 } else { 0.0 };
            if (*val - target).abs() > 1e-3 {
                if *val < target {
                    *val = (*val + step).min(target);
                } else {
                    *val = (*val - step).max(target);
                }
                if (*val - target).abs() > 1e-3 {
                    animating = true;
                } else {
                    *val = target;
                }
            }
        }
        progress.retain(|(id, val)| hovered_id == Some(*id) || *val > 1e-3);
        animating
    }

    fn compute_layout(&self, now: Instant) -> (Vec<(f32, f32)>, bool, Vec<u64>) {
        let hover_animating = self.advance_hover_progress(now);
        let items = self.items.borrow();
        let inner_start_x = self.left_inset + Self::TRACK_INSET;
        let inner_w = (self.last_width.get()
            - self.left_inset
            - self.right_inset
            - Self::TRACK_INSET * 2.0)
            .max(20.0);
        let open_count = items.iter().filter(|t| t.closing_at.is_none()).count();
        let full_widths = self.tab_full_widths.borrow();
        let hover_progress = self.hover_progress.borrow();
        let mut factors = Vec::with_capacity(items.len());
        let mut any_animating = hover_animating;
        let mut finished_closing = Vec::new();

        for item in items.iter() {
            let (mut factor, animating, done_closing) =
                tab_width_factor(item, now, Self::OPEN_DURATION_SECS, Self::CLOSE_DURATION_SECS);

            if item.closing_at.is_none() && open_count > 1 {
                let p = hover_progress
                    .iter()
                    .find(|(id, _)| *id == item.id)
                    .map(|(_, v)| *v)
                    .unwrap_or(0.0);
                if p > 0.0 {
                    if let Some(&(_, text_w)) = full_widths.iter().find(|(id, _)| *id == item.id) {
                        let target_factor = hover_expansion_factor(
                            text_w + Self::HOVER_EXTRA_PAD,
                            inner_w,
                            open_count,
                            Self::MIN_NEIGHBOR_WIDTH,
                        );
                        factor *= 1.0 + ease_out_cubic(p) * (target_factor - 1.0);
                    }
                }
            }

            factors.push(factor);
            if animating {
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

    fn set_hovered_tooltip(&self, next: Option<TabTooltip>) {
        let changed = {
            let mut slot = self.hovered_tooltip.borrow_mut();
            if *slot == next {
                false
            } else {
                *slot = next.clone();
                true
            }
        };
        if changed {
            self.bump_paint();
            aimer::events::window::request_animation_frame();
            if let Some(cb) = &self.on_hover_tooltip {
                cb(next);
            }
        }
    }

    fn tooltip_at(&self, pos: Vec2d) -> Option<TabTooltip> {
        let ellipsized = self.ellipsized_tabs.borrow();
        let bar_width = self.last_width.get();
        ellipsized.iter().find_map(|tab| {
            if pos.x >= tab.x
                && pos.x <= tab.x + tab.w
                && pos.y >= tab.y
                && pos.y <= tab.y + tab.h
            {
                Some(TabTooltip {
                    tab_id: tab.tab_id,
                    title: tab.title.clone(),
                    anchor_center_x: tab.x + tab.w * 0.5,
                    bar_width,
                })
            } else {
                None
            }
        })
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

        let mut ellipsized = Vec::new();

        // Single tab: clean vertically centered title beside the macOS traffic lights.
        if items.len() == 1 {
            let title = if items[0].title.is_empty() {
                "~"
            } else {
                items[0].title.as_str()
            };
            let muted = self.theme.title_muted;
            let text_color = RenderColor::rgba8(muted[0], muted[1], muted[2], muted[3]);
            let weight = 400u16;
            let avail_w = (logical_w - self.left_inset - self.right_inset).max(40.0);
            let (display_title, is_ellipsized) = ellipsize_to_width(title, avail_w, |s| {
                ctx.canvas
                    .measure_text_styled(s, 13.0, self.font_family, FontStyle::Normal, weight)
            });
            if is_ellipsized {
                ellipsized.push(EllipsizedTab {
                    tab_id: items[0].id,
                    title: title.to_string(),
                    x: self.left_inset,
                    y: 0.0,
                    w: avail_w,
                    h: self.height,
                });
            }
            if let Some(sink) = &self.layout_rects {
                let mut out = sink.borrow_mut();
                out.clear();
                out.push((items[0].id, self.left_inset, avail_w));
            }
            let baseline_y = (self.height * 0.5) + 13.0 * 0.36;
            canvas.draw_text_styled(
                Arc::<str>::from(display_title.as_ref()),
                CupidVec2d::new(self.left_inset, baseline_y),
                13.0,
                text_color,
                Some(avail_w),
                Some(18.0),
                TextOverflowMode::Clip,
                TextHorizontalAlign::Left,
                self.font_family,
                FontStyle::Normal,
                weight,
                None,
                true,
            );
            // The lone title has no pill: the badge sits just before and under it.
            if let Some(badge) = self.badge(items[0].id) {
                let pad = TabBadge::PROGRESS_INSET;
                badge.paint(
                    &canvas,
                    Rect::new(
                        self.left_inset - pad,
                        (self.height - Self::PILL_HEIGHT) * 0.5,
                        avail_w + pad * 2.0,
                        Self::PILL_HEIGHT,
                    ),
                );
            }
            *self.ellipsized_tabs.borrow_mut() = ellipsized;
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
        let hovered_id = if dragged_id.is_some() {
            None
        } else {
            self.hovered_tooltip.borrow().as_ref().map(|t| t.tab_id)
        };
        let open_count = items.iter().filter(|t| t.closing_at.is_none()).count().max(1);
        let inner_w = (track_w - Self::TRACK_INSET * 2.0).max(20.0);
        let natural_tab_w = inner_w / (open_count as f32);
        let natural_text_w = (natural_tab_w - 20.0).max(8.0);
        let mut measured_widths = Vec::with_capacity(items.len());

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
            let is_hovered = hovered_id == Some(item.id);
            let full_text_w = self.draw_tab(
                ctx,
                &canvas,
                item,
                x,
                pill_y,
                w,
                pill_radius,
                false,
                is_hovered,
            );
            measured_widths.push((item.id, full_text_w));

            // Keep tracking any tab whose title overflows its natural un-expanded width so
            // expanding it on hover never cancels its own hover hit target.
            if full_text_w > natural_text_w + 0.5 || natural_tab_w < 28.0 {
                let label = if item.title.is_empty() {
                    "~"
                } else {
                    item.title.as_str()
                };
                ellipsized.push(EllipsizedTab {
                    tab_id: item.id,
                    title: label.to_string(),
                    x,
                    y: track_y,
                    w,
                    h: Self::TRACK_HEIGHT,
                });
            }
        }

        if let Some((idx, dx, w)) = dragged_draw {
            if let Some(item) = items.get(idx) {
                let full_text_w = self.draw_tab(
                    ctx,
                    &canvas,
                    item,
                    dx,
                    pill_y,
                    w,
                    pill_radius,
                    true,
                    false,
                );
                measured_widths.push((item.id, full_text_w));
            }
        }

        if let Some(sink) = &self.layout_rects {
            let mut out = sink.borrow_mut();
            out.clear();
            for (idx, item) in items.iter().enumerate() {
                if let Some(&(x, w)) = rects.get(idx) {
                    out.push((item.id, x, w));
                }
            }
        }

        *self.tab_full_widths.borrow_mut() = measured_widths;
        *self.ellipsized_tabs.borrow_mut() = ellipsized;
        self.last_painted_ver.set(self.paint_ver.get());
    }
}

impl TabBarElement {
    /// Draws one pill tab and returns the full un-truncated measured width of its title.
    #[allow(clippy::too_many_arguments)]
    fn draw_tab(
        &self,
        ctx: &BuildContext,
        canvas: &Canvas,
        item: &TabBarItem,
        x: f32,
        y: f32,
        w: f32,
        radius: [f32; 4],
        is_dragged: bool,
        is_hovered: bool,
    ) -> f32 {
        let (text_color, weight) = if item.active || is_dragged {
            let fill = if is_dragged {
                RenderColor::rgba8(54, 60, 74, 255)
            } else if is_hovered {
                RenderColor::rgba8(48, 54, 66, 255)
            } else {
                RenderColor::rgba8(44, 49, 60, 255)
            };
            let border_alpha = if is_dragged {
                220
            } else if is_hovered {
                175
            } else {
                135
            };
            let border_color = RenderColor::rgba8(244, 114, 182, border_alpha);
            canvas.fill_rect_with_border(
                Rect::new(x, y, w, Self::PILL_HEIGHT),
                fill,
                radius,
                1.0,
                border_color,
            );
            (RenderColor::rgba8(244, 114, 182, 255), 700u16)
        } else {
            if is_hovered {
                canvas.fill_rect_with_border(
                    Rect::new(x, y, w, Self::PILL_HEIGHT),
                    RenderColor::rgba8(40, 45, 55, 255),
                    radius,
                    0.0,
                    RenderColor::transparent(),
                );
            }
            let fg = if is_hovered {
                RenderColor::rgba8(212, 218, 232, 255)
            } else {
                RenderColor::rgba8(166, 173, 190, 255)
            };
            (fg, 400u16)
        };

        let label = if item.title.is_empty() {
            "~"
        } else {
            item.title.as_str()
        };
        let full_text_w = ctx.canvas.measure_text_styled(
            label,
            12.0,
            self.font_family,
            FontStyle::Normal,
            weight,
        );

        // Only draw label once tab is wide enough to hold text cleanly.
        if w >= 28.0 {
            let pad = 10.0;
            let text_w = (w - pad * 2.0).max(8.0);
            let (display_label, _) = ellipsize_to_width(label, text_w, |s| {
                ctx.canvas
                    .measure_text_styled(s, 12.0, self.font_family, FontStyle::Normal, weight)
            });
            let baseline_y = y + (Self::PILL_HEIGHT * 0.5) + 12.0 * 0.36;
            canvas.draw_text_styled(
                Arc::<str>::from(display_label.as_ref()),
                CupidVec2d::new(x + pad, baseline_y),
                12.0,
                text_color,
                Some(text_w),
                Some(16.0),
                TextOverflowMode::Clip,
                TextHorizontalAlign::Center,
                self.font_family,
                FontStyle::Normal,
                weight,
                None,
                true,
            );
        }
        if let Some(badge) = self.badge(item.id) {
            badge.paint(canvas, Rect::new(x, y, w, Self::PILL_HEIGHT));
        }
        full_text_w
    }
}

impl EventElement for TabBarElement {
    fn event_tree_role(&self) -> EventTreeRole {
        EventTreeRole::IndexedHitTestBoundary
    }

    fn occludes_pointer_at(&self, pos: Vec2d) -> bool {
        let right_edge = (self.last_width.get() - self.right_inset).max(self.left_inset);
        self.show_pill_mode() && pos.x >= self.left_inset && pos.x <= right_edge
    }

    fn on_event(&self, event: &ElementEvent) -> EventResult {
        match event {
            ElementEvent::FocusLost => {
                self.set_hovered_tooltip(None);
                return EventResult::ignored();
            }
            ElementEvent::PointerMove(info) if self.drag.borrow().is_none() => {
                let inside = self
                    .bounds
                    .get_bounds()
                    .map(|_| self.bounds.is_inside(info.pos.x, info.pos.y))
                    .unwrap_or(info.pos.y >= 0.0 && info.pos.y <= self.height);
                let next = if inside {
                    self.tooltip_at(info.pos)
                } else {
                    None
                };
                self.set_hovered_tooltip(next);
                return EventResult::ignored();
            }
            _ => {}
        }

        if !self.show_pill_mode() {
            return EventResult::ignored();
        }

        match event {
            ElementEvent::PointerDown(info) => {
                self.set_hovered_tooltip(None);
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
            *self.ellipsized_tabs.borrow_mut() = prev.ellipsized_tabs.borrow().clone();
            *self.hovered_tooltip.borrow_mut() = prev.hovered_tooltip.borrow().clone();
            *self.tab_full_widths.borrow_mut() = prev.tab_full_widths.borrow().clone();
            *self.hover_progress.borrow_mut() = prev.hover_progress.borrow().clone();
            self.last_hover_tick.set(prev.last_hover_tick.get());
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

/// Truncates `text` to a single line ending with `…` so its measured width fits within `max_w`.
/// Returns `(display_text, was_ellipsized)` without allocating when `text` already fits.
pub(crate) fn ellipsize_to_width<'a>(
    text: &'a str,
    max_w: f32,
    measure: impl Fn(&str) -> f32,
) -> (std::borrow::Cow<'a, str>, bool) {
    if text.is_empty() || measure(text) <= max_w + 0.5 {
        return (std::borrow::Cow::Borrowed(text), false);
    }
    let boundaries: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let mut lo = 0usize;
    let mut hi = boundaries.len();
    let mut best = 0usize;
    let mut buf = String::with_capacity(text.len() + 3);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let end = boundaries[mid];
        buf.clear();
        buf.push_str(&text[..end]);
        buf.push('…');
        if measure(&buf) <= max_w + 0.5 {
            best = end;
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    buf.clear();
    buf.push_str(&text[..best]);
    buf.push('…');
    (std::borrow::Cow::Owned(buf), true)
}

/// Computes the target flex factor (`>= 1.0`) for a hovered ellipsized tab so it expands
/// smoothly in-track to `desired_w` while guaranteeing at least `min_neighbor_w` for each
/// remaining open tab.
pub(crate) fn hover_expansion_factor(
    desired_w: f32,
    inner_w: f32,
    open_count: usize,
    min_neighbor_w: f32,
) -> f32 {
    if open_count <= 1 || inner_w <= 0.0 {
        return 1.0;
    }
    let natural_w = inner_w / (open_count as f32);
    if desired_w <= natural_w + 0.5 {
        return 1.0;
    }
    let other_count = (open_count - 1) as f32;
    let max_hovered_w = (inner_w - other_count * min_neighbor_w).max(natural_w);
    let target_w = desired_w.min(max_hovered_w);
    let remaining_w = (inner_w - target_w).max(1.0);
    (other_count * (target_w / remaining_w)).max(1.0)
}

#[inline]
fn ease_out_cubic(t: f32) -> f32 {
    let clamped = t.clamp(0.0, 1.0);
    1.0 - (1.0 - clamped).powi(3)
}

/// Computes the `AnimatedPaint` compositor presentation for the tab bar's entrance transition.
pub(crate) fn tab_bar_entrance_presentation(progress: f32) -> PaintPresentation {
    let p = progress.clamp(0.0, 1.0);
    if p >= 0.999 {
        return PaintPresentation::IDENTITY_OPAQUE;
    }
    let eased = curves::EASE_OUT.transform(p);
    PaintPresentation {
        transform: Mat3::translate(0.0, (1.0 - eased) * -2.0),
        opacity: 0.65 + 0.35 * eased,
        corner_radius: 0.0,
        reveal: None,
    }
}

/// Computes the `AnimatedPaint` compositor presentation for the double-pulse highlight pill
/// aligned directly over `tab_rect = Some((x, width))`.
pub(crate) fn tab_pulse_presentation(
    progress: f32,
    tab_rect: Option<(f32, f32)>,
    child_size: ResolvedSize,
) -> PaintPresentation {
    let p = progress.clamp(0.0, 1.0);
    let Some((x, w)) = tab_rect else {
        return PaintPresentation {
            opacity: 0.0,
            ..PaintPresentation::IDENTITY_OPAQUE
        };
    };
    if p <= 0.0 || p >= 1.0 || w <= 2.0 || child_size.width <= 0.0 || child_size.height <= 0.0 {
        return PaintPresentation {
            opacity: 0.0,
            ..PaintPresentation::IDENTITY_OPAQUE
        };
    }
    let wave = (p * 2.0 * std::f32::consts::PI).sin().abs();
    let strength = (wave * (1.0 - p * 0.45)).clamp(0.0, 1.0);
    let pill_h = TabBarElement::PILL_HEIGHT;
    let pill_y = (40.0 - TabBarElement::TRACK_HEIGHT) * 0.5 + TabBarElement::TRACK_INSET;
    let scale_x = (w / child_size.width) * (1.0 + strength * 0.012);
    let scale_y = (pill_h / child_size.height) * (1.0 + strength * 0.08);
    let scaled_w = child_size.width * scale_x;
    let scaled_h = child_size.height * scale_y;
    let tx = x - (scaled_w - w) * 0.5;
    let ty = pill_y - (scaled_h - pill_h) * 0.5;
    PaintPresentation {
        transform: Mat3::translate(tx, ty).mul(&Mat3::scale(scale_x, scale_y)),
        opacity: (strength * 0.9).clamp(0.0, 1.0),
        corner_radius: pill_h * 0.5,
        reveal: None,
    }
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
            },
            TabBarItem {
                id: 2,
                title: "/tmp".to_string(),
                active: true,
                animate_open: false,
                created_at: now,
                closing_at: None,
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
    fn animated_paint_pulse_presentation_peaks_twice_and_hides_at_bounds() {
        let child = ResolvedSize {
            width: 100.0,
            height: 24.0,
        };
        assert_eq!(
            tab_pulse_presentation(0.0, Some((82.0, 200.0)), child).opacity,
            0.0
        );
        assert_eq!(
            tab_pulse_presentation(1.0, Some((82.0, 200.0)), child).opacity,
            0.0
        );
        assert_eq!(tab_pulse_presentation(0.25, None, child).opacity, 0.0);

        let first = tab_pulse_presentation(0.25, Some((82.0, 200.0)), child);
        let second = tab_pulse_presentation(0.75, Some((82.0, 200.0)), child);
        assert!(first.opacity > 0.75);
        assert!(second.opacity > 0.45 && second.opacity < first.opacity);
        assert!(first.is_finite());

        assert_eq!(
            tab_bar_entrance_presentation(1.0),
            PaintPresentation::IDENTITY_OPAQUE
        );
    }

    #[test]
    fn hovering_ellipsized_tab_emits_full_title_tooltip_and_clears_on_leave() {
        use aimer::quiver::winit::dpi::PhysicalPosition;
        use aimer::quiver::winit::event::{DeviceId, WindowEvent};
        use aimer::AimerApp;

        let long_title = "very-long-coding-agent-session-title-that-will-definitely-overflow-a-tab-pill-width-in-saltty";
        let events: Rc<RefCell<Vec<Option<String>>>> = Rc::new(RefCell::new(Vec::new()));
        let events_cb = Rc::clone(&events);
        let now = Instant::now();
        let items = vec![
            TabBarItem {
                id: 1,
                title: long_title.to_string(),
                active: true,
                animate_open: false,
                created_at: now,
                closing_at: None,
            },
            TabBarItem {
                id: 2,
                title: "~".to_string(),
                active: false,
                animate_open: false,
                created_at: now,
                closing_at: None,
            },
        ];

        let bar = TabBar::new(items, |_| {}, |_, _| {}, |_| {}).on_hover_tooltip(move |tip| {
            events_cb
                .borrow_mut()
                .push(tip.map(|t| t.title));
        });

        let mut app = AimerApp::start_headless(bar);
        app.render_frame();

        let dev = DeviceId::dummy();
        // Hover over tab 0 (long ellipsized title).
        app.send_window_event(WindowEvent::CursorMoved {
            device_id: dev,
            position: PhysicalPosition::new(250.0, 20.0),
        });
        app.render_frame();
        assert_eq!(
            events.borrow().last().cloned(),
            Some(Some(long_title.to_string())),
            "hovering an ellipsized tab should emit its full title"
        );

        // Move onto tab 1 (short non-ellipsized "~" title) -> clears tooltip.
        app.send_window_event(WindowEvent::CursorMoved {
            device_id: dev,
            position: PhysicalPosition::new(900.0, 20.0),
        });
        app.render_frame();
        assert_eq!(events.borrow().last().cloned(), Some(None));
    }

    #[test]
    fn ellipsize_to_width_truncates_utf8_on_char_boundaries_with_ellipsis() {
        let measure = |s: &str| (s.chars().count() as f32) * 10.0;
        let (fit, truncated) = ellipsize_to_width("short", 60.0, measure);
        assert_eq!(fit, "short");
        assert!(!truncated);

        let (cut, truncated) = ellipsize_to_width("abcdefghij", 50.0, measure);
        assert_eq!(cut, "abcd…");
        assert!(truncated);

        let (utf8_cut, truncated) = ellipsize_to_width("构建完成🚀项目", 40.0, measure);
        assert_eq!(utf8_cut, "构建完…");
        assert!(truncated);
    }

    #[test]
    fn hover_expansion_factor_yields_exact_target_width_without_crushing_neighbors() {
        // Two tabs in 760px (380px each); hovered tab wants 480px -> neighbor keeps 280px.
        let factor = hover_expansion_factor(480.0, 760.0, 2, 56.0);
        let rects = compute_pill_rects(&[factor, 1.0], 0.0, 760.0, 0.0);
        assert!((rects[0].1 - 480.0).abs() < 1e-2);
        assert!((rects[1].1 - 280.0).abs() < 1e-2);

        // Huge title wanting 2000px must still leave every neighbor at least 56px.
        let capped = hover_expansion_factor(2000.0, 760.0, 3, 56.0);
        let rects = compute_pill_rects(&[capped, 1.0, 1.0], 0.0, 760.0, 0.0);
        assert!(rects[1].1 >= 55.9 && rects[2].1 >= 55.9);

        // Title that already fits naturally stays at factor 1.0.
        assert_eq!(hover_expansion_factor(200.0, 760.0, 2, 56.0), 1.0);
    }
}
