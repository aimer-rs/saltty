//! Embeddable Aimer terminal viewport widget (`TerminalView`).
//!
//! Renders the active terminal grid using batched per-row draw commands directly on
//! `Canvas::of(ctx)`, avoiding per-cell widgets so frame time stays proportional to visible rows.

use std::cell::{Cell as StdCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aimer::canvas::{
    Canvas, FontFamily, FontStyle, Rect, RenderColor, TextHorizontalAlign, TextOverflowMode,
};
use aimer::console::info;
use aimer::cupid::utilities::Vec2d as CupidVec2d;
use aimer::events::element::{
    ElementEvent, KeyAction, Modifiers as AimerModifiers, NamedKey,
};
use aimer::events::pointer::{PointerButton, note_scroll_used};
use aimer::shortcut::{ChordMods, Key as ShortcutKey, KeyChord};
use aimer::venus::{TaskId, Venus};
use aimer::{
    AnyElement, BuildContext, Drawable, Element, EventElement, EventResult, EventTreeRole,
    FocusNode, InteractionBounds, InteractionSource, Key, LayoutElement, PointerKey, Rebuildable,
    ResolvedSize, Vec2d, VisitorElement, Widget,
};

use crate::pty::TerminalSession;
use crate::terminal::path_display::{
    mark_row_windows_path_slashes, should_translate_terminal_slash, translate_terminal_slash_text,
};
use crate::terminal::{
    CellFlags, CellStyle, CursorShape, GridPos, Modifiers, MouseAction, MouseButton, MouseMode,
    SearchMatch, Selection, SelectionMode, TermColor, TermKey, TerminalEvent, encode_mouse,
    word_bounds_at,
};

use super::palette::TerminalTheme;
use super::scroll::{
    ScrollMode, ScrollSettings, ScrollSnap, SnapStep, accumulate_scroll_lines, apply_smooth_scroll,
    scrollbar_thumb_y,
};
use super::tui_scroll::TuiScrollAnim;

/// Embeddable terminal widget for standalone Saltty and Refractor.
#[derive(Clone)]
pub struct TerminalView {
    session: Arc<TerminalSession>,
    theme: TerminalTheme,
    font_family: FontFamily,
    font_size: f32,
    padding: f32,
    padding_top: Option<f32>,
    show_title_in_inset: bool,
    handle_zoom_locally: bool,
    passthrough_shortcuts: Arc<[KeyChord]>,
    scroll_settings: ScrollSettings,
    unix_paths: bool,
    auto_focus: bool,
    focus_node: Option<FocusNode>,
    drop_hovered: bool,
    on_title_change: Option<Rc<dyn Fn(String)>>,
    on_focus: Option<Rc<dyn Fn()>>,
    on_exit: Option<Rc<dyn Fn()>>,
    search_matches: Arc<Vec<SearchMatch>>,
    active_search_match: Option<usize>,
    widget_key: Option<Key>,
}

impl TerminalView {
    /// Creates a new terminal view bound to `session`.
    pub fn new(session: Arc<TerminalSession>) -> Self {
        Self {
            session,
            theme: TerminalTheme::default(),
            font_family: crate::fonts::terminal_family(),
            font_size: 14.0,
            padding: 12.0,
            padding_top: None,
            show_title_in_inset: false,
            handle_zoom_locally: true,
            passthrough_shortcuts: Arc::from([]),
            scroll_settings: ScrollSettings::default(),
            unix_paths: false,
            auto_focus: true,
            focus_node: None,
            drop_hovered: false,
            on_title_change: None,
            on_focus: None,
            on_exit: None,
            search_matches: Arc::new(Vec::new()),
            active_search_match: None,
            widget_key: None,
        }
    }

    /// Controls whether `TerminalView` requests keyboard focus when mounted (`true` by default).
    pub fn auto_focus(mut self, auto_focus: bool) -> Self {
        self.auto_focus = auto_focus;
        self
    }

    /// Uses an externally managed `FocusNode` so host apps (like Refractor) can inspect or
    /// coordinate keyboard focus with the embedded terminal.
    pub fn focus_node(mut self, focus_node: FocusNode) -> Self {
        self.focus_node = Some(focus_node);
        self
    }

    /// Highlights the viewport as an active file-drop target without altering layout size.
    pub fn drop_hovered(mut self, hovered: bool) -> Self {
        self.drop_hovered = hovered;
        self
    }

    /// Registers a callback invoked when this terminal receives keyboard or pointer focus.
    pub fn on_focus(mut self, callback: impl Fn() + 'static) -> Self {
        self.on_focus = Some(Rc::new(callback));
        self
    }

    /// Registers a callback invoked once when the backing shell process exits.
    pub fn on_exit(mut self, callback: impl Fn() + 'static) -> Self {
        self.on_exit = Some(Rc::new(callback));
        self
    }

    /// Highlights search matches across scrollback and the active screen.
    pub fn search_highlights(
        mut self,
        matches: Arc<Vec<SearchMatch>>,
        active: Option<usize>,
    ) -> Self {
        self.search_matches = matches;
        self.active_search_match = active;
        self
    }

    /// Controls whether `TerminalView` handles zoom shortcuts internally (`true` by default)
    /// or lets an enclosing shell manage zoom across tabs (`false`).
    pub fn handle_zoom_locally(mut self, local: bool) -> Self {
        self.handle_zoom_locally = local;
        self
    }

    /// Registers key chords that should bubble out of `TerminalView` to enclosing
    /// `Shortcuts` scopes instead of being forwarded to the PTY.
    ///
    /// On Apple platforms `Cmd` chords already bubble automatically (except copy, paste,
    /// and local zoom). On Windows and Linux, `Ctrl`-based shortcuts overlap with terminal
    /// control keys, so a host shell passes its bound chords here to let them reach its
    /// `Shortcuts` scope while keeping all other `Ctrl` keys flowing to the PTY.
    pub fn passthrough_shortcuts(mut self, chords: impl Into<Arc<[KeyChord]>>) -> Self {
        self.passthrough_shortcuts = chords.into();
        self
    }

    /// Configures scroll behavior (pixel-smooth vs line-stepped and speed multiplier).
    pub fn scroll_settings(mut self, settings: ScrollSettings) -> Self {
        self.scroll_settings = settings;
        self
    }

    /// Renders Windows-style paths with forward slashes (`/`) for display only without
    /// modifying the underlying terminal grid, copied text, or PTY stream (`false` by default).
    pub fn unix_paths(mut self, enabled: bool) -> Self {
        self.unix_paths = enabled;
        self
    }

    /// Assigns an explicit Aimer widget key (used when switching between tabs).
    pub fn with_key(mut self, key: Key) -> Self {
        self.widget_key = Some(key);
        self
    }

    /// Registers a UI-thread callback invoked when the terminal emits OSC 0/2 title updates.
    pub fn on_title_change(mut self, callback: impl Fn(String) + 'static) -> Self {
        self.on_title_change = Some(Rc::new(callback));
        self
    }

    /// Sets the visual theme/palette.
    pub fn theme(mut self, theme: TerminalTheme) -> Self {
        self.theme = theme;
        self
    }

    /// Sets the monospace font family used to render terminal cells.
    pub fn font_family(mut self, font_family: FontFamily) -> Self {
        self.font_family = font_family;
        self
    }

    /// Sets the monospace font size in logical pixels.
    pub fn font_size(mut self, font_size: f32) -> Self {
        self.font_size = font_size.max(6.0);
        self
    }

    /// Sets the uniform inner padding around the terminal grid in logical pixels.
    pub fn padding(mut self, padding: f32) -> Self {
        self.padding = padding.max(0.0);
        self
    }

    /// Overrides the top inset (useful in standalone macOS windows with a transparent titlebar).
    pub fn padding_top(mut self, padding_top: f32) -> Self {
        self.padding_top = Some(padding_top.max(0.0));
        self
    }

    /// Draws the terminal title/cwd next to the macOS traffic lights inside the top inset.
    pub fn show_title_in_inset(mut self, show: bool) -> Self {
        self.show_title_in_inset = show;
        self
    }
}

impl Widget for TerminalView {
    fn key(&self) -> Option<Key> {
        self.widget_key.clone()
    }

    fn to_element(self, _ctx: &BuildContext) -> AnyElement {
        TerminalViewElement::from_widget(self).boxed()
    }
}

struct ClickRecord {
    time: Instant,
    pos: GridPos,
    count: u8,
}

struct TerminalViewElement {
    session: Arc<TerminalSession>,
    theme: TerminalTheme,
    font_family: FontFamily,
    default_font_size: f32,
    font_size: StdCell<f32>,
    padding: f32,
    padding_top: f32,
    show_title_in_inset: bool,
    handle_zoom_locally: bool,
    passthrough_shortcuts: Arc<[KeyChord]>,
    scroll_settings: ScrollSettings,
    unix_paths: bool,
    last_painted_unix_paths: StdCell<bool>,
    drop_hovered: bool,
    last_painted_drop_hovered: StdCell<bool>,
    on_title_change: Option<Rc<dyn Fn(String)>>,
    on_focus: Option<Rc<dyn Fn()>>,
    on_exit: Option<Rc<dyn Fn()>>,
    exit_notified: StdCell<bool>,
    search_matches: Arc<Vec<SearchMatch>>,
    active_search_match: Option<usize>,
    focus_node: FocusNode,
    focused: StdCell<bool>,
    blink_origin: StdCell<Instant>,
    blink_visible: StdCell<bool>,
    blink_task: StdCell<Option<TaskId>>,
    last_painted_cursor_vis: StdCell<bool>,
    last_size: StdCell<ResolvedSize>,
    bounds: InteractionBounds,
    last_grid: StdCell<(usize, usize)>,
    /// Cached `(cell_w, cell_h, baseline_offset)`.
    cell_metrics: StdCell<(f32, f32, f32)>,
    last_painted_gen: StdCell<u64>,
    last_painted_focused: StdCell<bool>,
    last_painted_sel_ver: StdCell<u64>,
    font_ver: StdCell<u64>,
    last_painted_font_ver: StdCell<u64>,
    selection: RefCell<Option<Selection>>,
    selection_ver: StdCell<u64>,
    dragging: StdCell<bool>,
    drag_moved: StdCell<bool>,
    /// Mouse button currently held and forwarded to the PTY under terminal mouse tracking.
    mouse_pressed_button: StdCell<Option<MouseButton>>,
    /// Last `(vis_row, col)` reported to the PTY during drag/hover to deduplicate per-pixel moves.
    last_mouse_motion_cell: StdCell<Option<(usize, usize)>>,
    last_click: RefCell<Option<ClickRecord>>,
    scroll_remainder_px: StdCell<f32>,
    scroll_sub_px: StdCell<f32>,
    last_painted_scroll_sub_px: StdCell<f32>,
    scroll_snap: StdCell<ScrollSnap>,
    tui_scroll: RefCell<TuiScrollAnim>,
    last_painted_tui_slide_px: StdCell<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZoomAction {
    In,
    Out,
    Reset,
}

impl TerminalViewElement {
    const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);
    const MEASURE_SAMPLE_100: &'static str = "MMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMM";
    const MIN_FONT_SIZE: f32 = 8.0;
    const MAX_FONT_SIZE: f32 = 36.0;
    const ZOOM_STEP: f32 = 2.0;

    fn from_widget(widget: TerminalView) -> Self {
        let top_pad = widget.padding_top.unwrap_or(widget.padding);
        let focus_node = widget.focus_node.unwrap_or_else(FocusNode::new);
        // Keep Tab and Shift+Tab inside the terminal for shell completion and TUI navigation,
        // and grab focus immediately when mounted unless an overlay (like SearchBar) owns focus.
        focus_node.set_claims_tab(true);
        focus_node.set_holds_tab(true);
        if widget.auto_focus {
            focus_node.request_focus();
        }
        Self {
            session: widget.session,
            theme: widget.theme,
            font_family: widget.font_family,
            default_font_size: widget.font_size,
            font_size: StdCell::new(widget.font_size),
            padding: widget.padding,
            padding_top: top_pad,
            show_title_in_inset: widget.show_title_in_inset,
            handle_zoom_locally: widget.handle_zoom_locally,
            passthrough_shortcuts: widget.passthrough_shortcuts,
            scroll_settings: widget.scroll_settings,
            unix_paths: widget.unix_paths,
            last_painted_unix_paths: StdCell::new(false),
            drop_hovered: widget.drop_hovered,
            last_painted_drop_hovered: StdCell::new(false),
            on_title_change: widget.on_title_change,
            on_focus: widget.on_focus,
            on_exit: widget.on_exit,
            exit_notified: StdCell::new(false),
            search_matches: widget.search_matches,
            active_search_match: widget.active_search_match,
            focus_node,
            focused: StdCell::new(true),
            blink_origin: StdCell::new(Instant::now()),
            blink_visible: StdCell::new(true),
            blink_task: StdCell::new(None),
            last_painted_cursor_vis: StdCell::new(true),
            last_size: StdCell::new(ResolvedSize::default()),
            bounds: InteractionBounds::new(),
            last_grid: StdCell::new((0, 0)),
            cell_metrics: StdCell::new((0.0, 0.0, 0.0)),
            last_painted_gen: StdCell::new(0),
            last_painted_focused: StdCell::new(false),
            last_painted_sel_ver: StdCell::new(0),
            font_ver: StdCell::new(0),
            last_painted_font_ver: StdCell::new(0),
            selection: RefCell::new(None),
            selection_ver: StdCell::new(0),
            dragging: StdCell::new(false),
            drag_moved: StdCell::new(false),
            mouse_pressed_button: StdCell::new(None),
            last_mouse_motion_cell: StdCell::new(None),
            last_click: RefCell::new(None),
            scroll_remainder_px: StdCell::new(0.0),
            scroll_sub_px: StdCell::new(0.0),
            last_painted_scroll_sub_px: StdCell::new(0.0),
            scroll_snap: StdCell::new(ScrollSnap::new()),
            tui_scroll: RefCell::new(TuiScrollAnim::new()),
            last_painted_tui_slide_px: StdCell::new(0.0),
        }
    }

    fn should_passthrough_key(&self, key: &NamedKey, modifiers: AimerModifiers) -> bool {
        if cfg!(target_vendor = "apple") && modifiers.meta {
            return true;
        }
        if self.passthrough_shortcuts.is_empty() {
            return false;
        }
        KeyChord::from_event(key, &modifiers)
            .is_some_and(|chord| self.passthrough_shortcuts.contains(&chord))
    }

    fn should_passthrough_char(&self, ch: char, modifiers: AimerModifiers) -> bool {
        if cfg!(target_vendor = "apple") && modifiers.meta {
            return true;
        }
        if self.passthrough_shortcuts.is_empty() {
            return false;
        }
        let key = if ch == ' ' {
            ShortcutKey::Space
        } else {
            ShortcutKey::Char(ch.to_lowercase().next().unwrap_or(ch))
        };
        let chord = KeyChord::new(ChordMods::from_event(&modifiers), key);
        self.passthrough_shortcuts.contains(&chord)
    }

    fn apply_zoom(&self, action: ZoomAction) -> bool {
        let current = self.font_size.get();
        let next = match action {
            ZoomAction::In => (current + Self::ZOOM_STEP).min(Self::MAX_FONT_SIZE),
            ZoomAction::Out => (current - Self::ZOOM_STEP).max(Self::MIN_FONT_SIZE),
            ZoomAction::Reset => self.default_font_size,
        };
        if (next - current).abs() < f32::EPSILON {
            return false;
        }
        self.font_size.set(next);
        self.cell_metrics.set((0.0, 0.0, 0.0));
        self.scroll_sub_px.set(0.0);
        self.scroll_snap.set(ScrollSnap::new());
        self.font_ver.set(self.font_ver.get().wrapping_add(1));
        true
    }

    fn resolve_cell_metrics(&self, ctx: &BuildContext) -> (f32, f32, f32) {
        let cached = self.cell_metrics.get();
        if cached.0 > 0.0 && cached.1 > 0.0 {
            return cached;
        }
        let font_size = self.font_size.get();
        let metrics = ctx.canvas.measure_text_metrics_styled(
            "M",
            font_size,
            1000.0,
            self.font_family,
            FontStyle::Normal,
            400,
        );
        // Measure a 100-char run so accumulated advance and sidebearings are exact.
        let run_w = ctx.canvas.measure_text_styled(
            Self::MEASURE_SAMPLE_100,
            font_size,
            self.font_family,
            FontStyle::Normal,
            400,
        );
        let cell_w = if run_w > 100.0 {
            run_w / 100.0
        } else if metrics.width > 1.0 {
            metrics.width
        } else {
            (font_size * 0.6).max(6.0)
        };
        let cell_h = if metrics.line_height > font_size * 0.8 {
            metrics.line_height.ceil()
        } else {
            (font_size * 1.35).ceil().max(10.0)
        };
        let baseline = if metrics.ascent > 1.0 {
            metrics.ascent
        } else {
            font_size * 0.82
        };
        self.cell_metrics.set((cell_w, cell_h, baseline));
        (cell_w, cell_h, baseline)
    }

    fn sync_grid_size(&self, logical_w: f32, logical_h: f32, cell_w: f32, cell_h: f32) {
        // Reserve a small horizontal margin so subpixel rounding never clips the last column.
        let usable_w = (logical_w - self.padding * 2.0 - 2.0).max(cell_w);
        let usable_h = (logical_h - self.padding_top - self.padding).max(cell_h);
        let cols = (usable_w / cell_w).floor().max(1.0) as usize;
        let rows = (usable_h / cell_h).floor().max(1.0) as usize;
        if (rows, cols) != self.last_grid.get() {
            self.last_grid.set((rows, cols));
            let _ = self.session.resize(rows, cols);
        }
    }

    fn bump_selection_ver(&self) {
        self.selection_ver.set(self.selection_ver.get().wrapping_add(1));
    }

    fn clear_selection(&self) {
        if self.selection.borrow_mut().take().is_some() {
            self.bump_selection_ver();
        }
    }

    fn reset_viewport(&self) {
        self.scroll_sub_px.set(0.0);
        self.scroll_remainder_px.set(0.0);
        self.scroll_snap.set(ScrollSnap::new());
        self.session.with_terminal_mut(|t| t.reset_viewport());
    }

    fn tick_scroll_snap(&self, cell_h: f32) {
        if self.scroll_settings.mode != ScrollMode::Smooth {
            self.scroll_snap.set(ScrollSnap::new());
            return;
        }
        let mut snap = self.scroll_snap.get();
        let cur_sub = self.scroll_sub_px.get();
        let step = self.session.with_terminal_mut(|term| {
            let sb_len = term.scrollback_len();
            let cur_vp = term.viewport_offset();
            let step = snap.tick(Instant::now(), cur_vp, cur_sub, cell_h, sb_len);
            if let SnapStep::Updated {
                vp_offset,
                sub_row_px,
                ..
            } = step
            {
                if vp_offset != cur_vp {
                    term.scroll_viewport(vp_offset as isize - cur_vp as isize);
                }
                self.scroll_sub_px.set(sub_row_px);
            }
            step
        });
        self.scroll_snap.set(snap);

        match step {
            SnapStep::Idle => {}
            SnapStep::Waiting => {
                aimer::events::window::request_animation_frame();
            }
            SnapStep::Updated { done, .. } => {
                self.session.mark_dirty();
                if !done {
                    aimer::events::window::request_animation_frame();
                }
            }
        }
    }

    /// Maps window-local pointer coordinates to `(visible_row, col)` clamped to grid bounds.
    fn point_to_cell(&self, pos: Vec2d) -> Option<(usize, usize)> {
        let (cell_w, cell_h, _) = self.cell_metrics.get();
        if cell_w <= 0.0 || cell_h <= 0.0 {
            return None;
        }
        let (rows, cols) = self.session.with_terminal(|t| (t.rows(), t.cols()));
        if rows == 0 || cols == 0 {
            return None;
        }
        let origin = self
            .bounds
            .pos_start_end()
            .map(|(start, _)| start)
            .unwrap_or(Vec2d { x: 0.0, y: 0.0 });
        let sub_px = if self.scroll_settings.mode == ScrollMode::Smooth {
            self.scroll_sub_px.get().clamp(0.0, cell_h)
        } else {
            0.0
        };
        let col = ((pos.x - origin.x - self.padding) / cell_w)
            .floor()
            .max(0.0) as usize;
        let row = ((pos.y - origin.y - self.padding_top - sub_px) / cell_h)
            .floor()
            .max(0.0) as usize;
        Some((row.min(rows - 1), col.min(cols - 1)))
    }

    /// Foreground weight (out of 255) kept when blending `CellFlags::DIM` (SGR 2) toward `bg`.
    ///
    /// Blending RGB toward `bg` in sRGB space (instead of lowering alpha) avoids linear-space
    /// gamma lift on GPU text backends and makes bright dim styles such as PowerShell PSReadLine's
    /// `\x1b[97;2;3m` inline predictions clearly dimmer than normal foreground text.
    const DIM_FG_WEIGHT: u16 = 128;

    fn resolve_cell_colors(&self, style: CellStyle) -> ([u8; 4], [u8; 4], bool) {
        let mut fg = self.theme.resolve(style.fg, true);
        let mut bg = self.theme.resolve(style.bg, false);
        let mut has_bg = style.bg != TermColor::Default;

        if style.flags.contains(CellFlags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
            has_bg = true;
        }
        if style.flags.contains(CellFlags::DIM) {
            let fg_w = Self::DIM_FG_WEIGHT;
            let bg_w = 255 - fg_w;
            for ch in 0..3 {
                fg[ch] = ((fg[ch] as u16 * fg_w + bg[ch] as u16 * bg_w + 127) / 255) as u8;
            }
        }
        if style.flags.contains(CellFlags::HIDDEN) {
            fg[3] = 0;
        }
        (fg, bg, has_bg)
    }

    const CURSOR_BLINK_HALF_PERIOD: Duration = Duration::from_millis(530);

    fn ensure_blink_ticker(&self) {
        if self.blink_task.get().is_some() {
            return;
        }
        let Some(venus) = Venus::current() else {
            return;
        };
        let mut ticker = venus.interval(Self::CURSOR_BLINK_HALF_PERIOD);
        let task_id = venus.spawn(async move {
            while ticker.tick().await.is_ok() {
                aimer::events::window::request_animation_frame();
            }
        });
        self.blink_task.set(Some(task_id));
    }

    fn stop_blink_ticker(&self) {
        if let Some(task_id) = self.blink_task.take() {
            if let Some(venus) = Venus::current() {
                venus.abort(task_id);
            }
        }
    }

    fn reset_cursor_blink(&self) {
        self.blink_origin.set(Instant::now());
        self.blink_visible.set(true);
    }

    fn tick_cursor_blink(&self) {
        let elapsed = Instant::now().saturating_duration_since(self.blink_origin.get());
        let half_ms = Self::CURSOR_BLINK_HALF_PERIOD.as_millis();
        let visible = (elapsed.as_millis() / half_ms) % 2 == 0;
        self.blink_visible.set(visible);
    }

    fn tick_tui_scroll(&self, cell_h: f32) {
        if self.scroll_settings.mode != ScrollMode::Smooth {
            self.tui_scroll.borrow_mut().reset();
            return;
        }
        let now = Instant::now();
        let gen_now = self.session.generation();
        let mut anim = self.tui_scroll.borrow_mut();
        self.session.with_terminal(|term| {
            anim.observe(term, gen_now, cell_h, now);
        });
        anim.advance(now);
        if anim.is_sliding() || anim.is_holding() {
            aimer::events::window::request_animation_frame();
        }
    }

    fn drain_host_events(&self) {
        let events = self.session.with_terminal_mut(|t| t.take_events());
        for ev in events {
            match ev {
                TerminalEvent::ClipboardSet(text) => {
                    let _ = aimer::native::clipboard::set_text(&text);
                }
                TerminalEvent::TitleChanged(title) => {
                    if let Some(cb) = &self.on_title_change {
                        cb(title);
                    }
                }
                TerminalEvent::CwdChanged(_)
                | TerminalEvent::Notification(_)
                | TerminalEvent::Bell => {}
            }
        }
    }
}

impl LayoutElement for TerminalViewElement {
    fn computed_size(&self, ctx: &BuildContext) -> ResolvedSize {
        let size = ResolvedSize {
            width: ctx.parent_size.width.max(100.0),
            height: ctx.parent_size.height.max(60.0),
        };
        self.last_size.set(size);
        size
    }

    fn content_size(&self, ctx: &BuildContext) -> ResolvedSize {
        self.computed_size(ctx)
    }

    fn pos_start_end(&self) -> Option<(Vec2d, Vec2d)> {
        self.bounds.pos_start_end()
    }
}

impl Drawable for TerminalViewElement {
    fn update(&self, ctx: &BuildContext) {
        let size = self.computed_size(ctx);
        let scale = ctx.scale.max(1.0);
        let logical_w = size.width / scale;
        let logical_h = size.height / scale;
        self.bounds.measure(&ctx.canvas, scale, size.width, size.height);
        let (cell_w, cell_h, _) = self.resolve_cell_metrics(ctx);
        self.sync_grid_size(logical_w, logical_h, cell_w, cell_h);
        self.tick_scroll_snap(cell_h);
        self.tick_tui_scroll(cell_h);
        self.drain_host_events();

        if !self.session.is_running() && !self.exit_notified.replace(true) {
            if let Some(cb) = &self.on_exit {
                cb();
            }
        }

        if self.focused.get() {
            self.tick_cursor_blink();
            self.ensure_blink_ticker();
        } else {
            self.stop_blink_ticker();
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
        self.session.generation() != self.last_painted_gen.get()
            || self.focused.get() != self.last_painted_focused.get()
            || self.selection_ver.get() != self.last_painted_sel_ver.get()
            || self.font_ver.get() != self.last_painted_font_ver.get()
            || self.blink_visible.get() != self.last_painted_cursor_vis.get()
            || self.drop_hovered != self.last_painted_drop_hovered.get()
            || self.unix_paths != self.last_painted_unix_paths.get()
            || (self.scroll_sub_px.get() - self.last_painted_scroll_sub_px.get()).abs() > 1e-4
            || self.tui_scroll.borrow().is_sliding()
            || self.last_painted_tui_slide_px.get() != 0.0
    }

    fn paint(&self, ctx: &BuildContext) {
        let size = self.computed_size(ctx);
        let scale = ctx.scale.max(1.0);
        let logical_w = size.width / scale;
        let logical_h = size.height / scale;
        let (cell_w, cell_h, baseline) = self.resolve_cell_metrics(ctx);
        let canvas = Canvas::of(ctx);

        // Background fill for the entire viewport (including behind transparent titlebar).
        canvas.fill_rect(
            Rect::new(0.0, 0.0, logical_w, logical_h),
            self.theme.background,
        );

        let origin_x = self.padding;
        let origin_y = self.padding_top;
        let focused = self.focused.get();
        let active_sel = *self.selection.borrow();

        // Reusable run buffer avoids per-run heap allocations while coalescing styled spans.
        let mut run_text = String::with_capacity(128);
        // Lazy scratch buffers for render-only Unix path display (untouched unless enabled and `\` appears).
        let mut row_chars: Vec<char> = Vec::new();
        let mut row_cell_indices: Vec<usize> = Vec::new();
        let mut row_char_mask: Vec<bool> = Vec::new();
        let mut row_slash_mask: Vec<bool> = Vec::new();

        let gen_now = self.session.generation();
        let mut painted_gen = gen_now;
        self.session.with_terminal_mut(|term| {
            // Optional title label next to macOS traffic lights in standalone mode.
            if self.show_title_in_inset && self.padding_top >= 28.0 {
                let tab_title = term.tab_title_with_unix_paths(self.unix_paths);
                let label = if !tab_title.is_empty() {
                    tab_title.as_str()
                } else {
                    "Saltty"
                };
                let title_color = self.theme.title_muted;
                // Align cap-height midpoint with macOS traffic lights (y=14, height=12 -> center=20).
                let title_baseline = 20.0 + 12.5 * 0.36;
                canvas.draw_text_styled(
                    Arc::<str>::from(label),
                    CupidVec2d::new(80.0, title_baseline),
                    12.5,
                    RenderColor::rgba8(
                        title_color[0],
                        title_color[1],
                        title_color[2],
                        title_color[3],
                    ),
                    Some((logical_w - 100.0).max(40.0)),
                    None,
                    TextOverflowMode::Ellipsis,
                    TextHorizontalAlign::Left,
                    FontFamily::SANS_SERIF,
                    FontStyle::Normal,
                    400,
                    None,
                    true,
                );
            }

            let rows = term.rows();
            let cols = term.cols();
            let sb_len = term.scrollback_len();
            let vp_offset = term.viewport_offset();
            let sub_px = if self.scroll_settings.mode == ScrollMode::Smooth
                && sb_len > 0
                && vp_offset < sb_len
            {
                self.scroll_sub_px.get().clamp(0.0, cell_h)
            } else {
                if self.scroll_sub_px.get() != 0.0 {
                    self.scroll_sub_px.set(0.0);
                }
                0.0
            };

            let clip_h = (logical_h - origin_y - self.padding).max(cell_h);
            canvas.push_clip(Rect::new(0.0, origin_y, logical_w, clip_h), [0.0; 4]);

            let mut paint_row = |row: &crate::terminal::Row, abs_row: usize, y: f32| {
                let cells = row.cells();
                let has_unix_slashes = self.unix_paths
                    && mark_row_windows_path_slashes(
                        cells,
                        cols,
                        &mut row_chars,
                        &mut row_cell_indices,
                        &mut row_char_mask,
                        &mut row_slash_mask,
                    );
                let mut c = 0usize;

                while c < cols && c < cells.len() {
                    let first = cells[c];
                    if first.style.flags.is_wide_spacer() {
                        c += 1;
                        continue;
                    }

                    let run_style = first.style;
                    let run_start = c;
                    run_text.clear();

                    while c < cols && c < cells.len() {
                        let cell = cells[c];
                        if cell.style.flags.is_wide_spacer() {
                            c += 1;
                            continue;
                        }
                        if cell.style.fg != run_style.fg
                            || cell.style.bg != run_style.bg
                            || cell.style.flags.without(CellFlags::WIDE_CHAR)
                                != run_style.flags.without(CellFlags::WIDE_CHAR)
                        {
                            break;
                        }
                        let ch = if has_unix_slashes
                            && row_slash_mask.get(c).copied().unwrap_or(false)
                        {
                            '/'
                        } else {
                            cell.c
                        };
                        run_text.push(ch);
                        c += if cell.style.flags.is_wide() { 2 } else { 1 };
                    }

                    let run_cols = c - run_start;
                    let x = origin_x + (run_start as f32) * cell_w;
                    let w = (run_cols as f32) * cell_w;
                    let (fg, bg, has_bg) = self.resolve_cell_colors(run_style);

                    if has_bg {
                        canvas.fill_rect(Rect::new(x, y, w, cell_h), bg);
                    }

                    if run_text.bytes().any(|b| b != b' ') {
                        let font_weight = if run_style.flags.contains(CellFlags::BOLD) {
                            700
                        } else {
                            400
                        };
                        let font_style = if run_style.flags.contains(CellFlags::ITALIC) {
                            FontStyle::Italic
                        } else {
                            FontStyle::Normal
                        };
                        canvas.draw_text_styled(
                            Arc::<str>::from(run_text.as_str()),
                            CupidVec2d::new(x, y + baseline),
                            self.font_size.get(),
                            RenderColor::rgba8(fg[0], fg[1], fg[2], fg[3]),
                            None,
                            None,
                            TextOverflowMode::Clip,
                            TextHorizontalAlign::Left,
                            self.font_family,
                            font_style,
                            font_weight,
                            None,
                            true,
                        );
                    }

                    if run_style.flags.contains(CellFlags::UNDERLINE)
                        || run_style.flags.contains(CellFlags::DOUBLE_UNDERLINE)
                    {
                        canvas.fill_rect(Rect::new(x, y + cell_h - 2.0, w, 1.0), fg);
                    }
                    if run_style.flags.contains(CellFlags::STRIKETHROUGH) {
                        canvas.fill_rect(Rect::new(x, y + cell_h * 0.5, w, 1.0), fg);
                    }
                }

                // Draw search match highlights for this row.
                if !self.search_matches.is_empty() {
                    for (m_idx, m) in self.search_matches.iter().enumerate() {
                        if m.abs_row != abs_row {
                            continue;
                        }
                        let sx = origin_x + (m.start_col as f32) * cell_w;
                        let sw = ((m.end_col.saturating_sub(m.start_col) + 1) as f32) * cell_w;
                        let is_active = self.active_search_match == Some(m_idx);
                        let color = if is_active {
                            [244, 114, 182, 165]
                        } else {
                            [245, 194, 78, 85]
                        };
                        canvas.fill_rect(Rect::new(sx, y, sw, cell_h), color);
                    }
                }

                // Draw selection overlay for this row as a single coalesced rect.
                if let Some(sel) = active_sel {
                    let mut sel_start: Option<usize> = None;
                    let mut sel_end: usize = 0;
                    for col_idx in 0..cols {
                        if sel.contains(abs_row, col_idx) {
                            if sel_start.is_none() {
                                sel_start = Some(col_idx);
                            }
                            sel_end = col_idx;
                        }
                    }
                    if let Some(s) = sel_start {
                        let sx = origin_x + (s as f32) * cell_w;
                        let sw = ((sel_end - s + 1) as f32) * cell_w;
                        canvas.fill_rect(Rect::new(sx, y, sw, cell_h), self.theme.selection);
                    }
                }
            };

            if sub_px > 0.0 {
                let top_abs = sb_len - vp_offset - 1;
                if let Some(row) = term.row_at_abs(top_abs) {
                    paint_row(row, top_abs, origin_y - cell_h + sub_px);
                }
            }

            // Smooth alternate-screen apps are painted from the animator's last complete frame,
            // so output still arriving cannot tear what is on screen.
            let mut tui_anim = self.tui_scroll.borrow_mut();
            let smooth_tui =
                self.scroll_settings.mode == ScrollMode::Smooth && term.modes().alt_screen;
            if smooth_tui {
                tui_anim.advance(Instant::now());
            }
            let frame = if smooth_tui { tui_anim.frame(rows, cols) } else { None };
            if frame.is_some() && tui_anim.generation() != gen_now {
                painted_gen = tui_anim.generation();
                aimer::events::window::request_animation_frame();
            }
            let slide = if frame.is_some() { tui_anim.slide() } else { None };
            self.last_painted_tui_slide_px
                .set(slide.as_ref().map_or(0.0, |view| view.offset_px));
            // Rows a full-width slide repaints in full need no unshifted pass.
            let covered = slide
                .as_ref()
                .filter(|view| view.band.left_col == 0 && view.band.right_col + 1 >= cols)
                .map(|view| view.band.top_row..=view.band.bottom_row);

            for r in 0..rows {
                if covered.as_ref().is_some_and(|band| band.contains(&r)) {
                    continue;
                }
                let Some(row) = frame.and_then(|f| f.get(r)).or_else(|| term.visible_row(r)) else {
                    continue;
                };
                let abs_row = term.visible_to_abs_row(r);
                let y = origin_y + (r as f32) * cell_h + sub_px;
                paint_row(row, abs_row, y);
            }

            if let Some(view) = slide {
                let band = view.band;
                let slide_px = view.offset_px;
                let band_y = origin_y + (band.top_row as f32) * cell_h;
                let band_h = (band.height() as f32) * cell_h;
                let (clip_x, clip_w) = if covered.is_some() {
                    (0.0, logical_w)
                } else {
                    (
                        origin_x + (band.left_col as f32) * cell_w,
                        ((band.right_col - band.left_col + 1) as f32) * cell_w,
                    )
                };
                let clip_rect = Rect::new(clip_x, band_y, clip_w, band_h);
                canvas.push_clip(clip_rect, [0.0; 4]);
                canvas.fill_rect(clip_rect, self.theme.background);
                for index in view.strip_range(cell_h) {
                    let Some(row) = view.strip_row(index) else {
                        continue;
                    };
                    let abs_row = usize::try_from(index)
                        .ok()
                        .filter(|&r| (band.top_row..=band.bottom_row).contains(&r))
                        .map_or(usize::MAX, |r| term.visible_to_abs_row(r));
                    let y = origin_y + (index as f32) * cell_h + slide_px;
                    paint_row(row, abs_row, y);
                }
                canvas.pop_clip();

                // Re-paint stationary floating overlays (e.g. pills/popups sitting on top
                // of the scrolling panel) at their exact unshifted positions.
                for span in view.stationary_spans {
                    let Some(row) = frame.and_then(|f| f.get(span.row)) else {
                        continue;
                    };
                    let sy = origin_y + (span.row as f32) * cell_h;
                    let sx = origin_x + (span.start_col as f32) * cell_w;
                    let sw = ((span.end_col - span.start_col + 1) as f32) * cell_w;
                    let span_rect = Rect::new(sx, sy, sw, cell_h);
                    canvas.push_clip(span_rect, [0.0; 4]);
                    canvas.fill_rect(span_rect, self.theme.background);
                    paint_row(row, term.visible_to_abs_row(span.row), sy);
                    canvas.pop_clip();
                }
            }
            drop(tui_anim);

            // Draw cursor when on live viewport and cursor is visible (respecting blink while focused).
            let cursor_blink_on = !focused || self.blink_visible.get();
            if vp_offset == 0 && term.modes().cursor_visible && cursor_blink_on {
                let cursor = term.cursor();
                if cursor.row < rows && cursor.col < cols {
                    let cx = origin_x + (cursor.col as f32) * cell_w;
                    let cy = origin_y + (cursor.row as f32) * cell_h + sub_px;
                    let color = self.theme.cursor;

                    match term.modes().cursor_shape {
                        CursorShape::Block => {
                            if focused {
                                canvas.fill_rect(
                                    Rect::new(cx, cy, cell_w, cell_h),
                                    [color[0], color[1], color[2], 190],
                                );
                            } else {
                                canvas.fill_rect_with_border(
                                    Rect::new(cx, cy, cell_w, cell_h),
                                    RenderColor::transparent(),
                                    [0.0; 4],
                                    1.0,
                                    RenderColor::rgba8(color[0], color[1], color[2], color[3]),
                                );
                            }
                        }
                        CursorShape::Underline => {
                            canvas.fill_rect(
                                Rect::new(cx, cy + cell_h - 2.0, cell_w, 2.0),
                                color,
                            );
                        }
                        CursorShape::Beam => {
                            canvas.fill_rect(Rect::new(cx, cy, 2.0, cell_h), color);
                        }
                    }
                }
            }

            canvas.pop_clip();

            // Draw a subtle vertical scrollbar thumb when scrolled up in history.
            if sb_len > 0 && (vp_offset > 0 || sub_px > 0.0) {
                let track_top = origin_y;
                let track_h = (logical_h - origin_y - self.padding).max(20.0);
                let total_lines = (sb_len + rows) as f32;
                let thumb_h = ((rows as f32 / total_lines) * track_h).clamp(24.0, track_h);
                let thumb_y = scrollbar_thumb_y(
                    track_top,
                    track_h,
                    thumb_h,
                    vp_offset,
                    sub_px,
                    cell_h,
                    sb_len,
                );
                let thumb_w = 4.0;
                let thumb_x = (logical_w - thumb_w - 3.0).max(0.0);
                canvas.fill_rect_with_border(
                    Rect::new(thumb_x, thumb_y, thumb_w, thumb_h),
                    RenderColor::rgba8(166, 173, 190, 145),
                    [2.0; 4],
                    0.0,
                    RenderColor::transparent(),
                );
            }

            self.last_painted_scroll_sub_px.set(sub_px);
            term.clear_dirty();
        });

        // Paint file-drop highlight overlay directly without affecting layout or grid size.
        if self.drop_hovered {
            canvas.fill_rect_with_border(
                Rect::new(0.0, 0.0, logical_w, logical_h),
                RenderColor::rgba8(244, 114, 182, 18),
                [0.0; 4],
                2.0,
                RenderColor::rgba8(244, 114, 182, 180),
            );
        }

        self.last_painted_gen.set(painted_gen);
        self.last_painted_focused.set(focused);
        self.last_painted_sel_ver.set(self.selection_ver.get());
        self.last_painted_font_ver.set(self.font_ver.get());
        self.last_painted_cursor_vis.set(self.blink_visible.get());
        self.last_painted_drop_hovered.set(self.drop_hovered);
        self.last_painted_unix_paths.set(self.unix_paths);
    }
}

impl EventElement for TerminalViewElement {
    fn event_tree_role(&self) -> EventTreeRole {
        EventTreeRole::IndexedHitTestBoundary
    }

    fn focus_node(&self) -> Option<&FocusNode> {
        Some(&self.focus_node)
    }

    fn autofocus(&self) -> bool {
        true
    }

    fn occludes_pointer_at(&self, _pos: Vec2d) -> bool {
        true
    }

    fn on_event(&self, event: &ElementEvent) -> EventResult {
        match event {
            ElementEvent::FocusGained => {
                info!("Focus gain");
                self.focused.set(true);
                self.reset_cursor_blink();
                if let Some(cb) = &self.on_focus {
                    cb();
                }
                EventResult::consumed().with_redraw()
            }
            ElementEvent::FocusLost => {
                info!("Focus lost");
                self.focused.set(false);
                self.mouse_pressed_button.set(None);
                self.last_mouse_motion_cell.set(None);
                self.stop_blink_ticker();
                EventResult::consumed().with_redraw()
            }
            ElementEvent::PointerDown(info) => {
                // Ignore broadcast PointerDown events outside our own bounds (e.g. titlebar drags).
                if self.bounds.get_bounds().is_some()
                    && !self.bounds.is_inside(info.pos.x, info.pos.y)
                {
                    return EventResult::ignored();
                }

                self.focus_node.request_focus();
                self.focused.set(true);
                self.reset_cursor_blink();
                if let Some(cb) = &self.on_focus {
                    cb();
                }

                // Leave the transparent titlebar drag band alone for native window dragging.
                if self.show_title_in_inset && info.pos.y < self.padding_top {
                    return EventResult::ignored();
                }

                let Some((vis_row, col)) = self.point_to_cell(info.pos) else {
                    return EventResult::consumed().with_redraw();
                };
                let raw_mods = AimerModifiers::current();
                // Cmd+Click (macOS) / Ctrl+Click (other) opens OSC 8 hyperlinks or detected URLs.
                if info.button == PointerButton::Primary && raw_mods.command() {
                    let link = self.session.with_terminal(|t| t.link_at(vis_row, col));
                    if let Some(url) = link {
                        open_external_url(&url);
                        return EventResult::consumed();
                    }
                }
                let mods = convert_modifiers(raw_mods);

                // Forward to PTY when mouse tracking is active and Shift is not held.
                let mouse_report = self.session.with_terminal(|term| {
                    if term.modes().mouse_mode != MouseMode::None && !mods.shift {
                        convert_pointer_button(info.button).and_then(|btn| {
                            encode_mouse(btn, MouseAction::Press, vis_row, col, mods, term.modes())
                                .map(|bytes| (btn, bytes))
                        })
                    } else {
                        None
                    }
                });
                if let Some((btn, bytes)) = mouse_report {
                    let _ = self.session.write_bytes(&bytes);
                    self.mouse_pressed_button.set(Some(btn));
                    self.last_mouse_motion_cell.set(Some((vis_row, col)));
                    return EventResult::consumed()
                        .with_pointer_capture(PointerKey::new(info.source, info.id));
                }

                if info.button != PointerButton::Primary {
                    return EventResult::consumed();
                }

                let abs_row = self.session.with_terminal(|t| t.visible_to_abs_row(vis_row));
                let pos = GridPos { abs_row, col };
                let now = Instant::now();

                let click_count = {
                    let mut last = self.last_click.borrow_mut();
                    let next = match *last {
                        Some(ref prev)
                            if prev.pos == pos
                                && now.duration_since(prev.time) <= Self::DOUBLE_CLICK_WINDOW =>
                        {
                            (prev.count % 3) + 1
                        }
                        _ => 1,
                    };
                    *last = Some(ClickRecord {
                        time: now,
                        pos,
                        count: next,
                    });
                    next
                };

                let sel = match click_count {
                    2 => {
                        let (w_start, w_end) = self.session.with_terminal(|t| {
                            t.visible_row(vis_row)
                                .map(|row| word_bounds_at(row, col))
                                .unwrap_or((col, col))
                        });
                        Selection {
                            anchor: GridPos {
                                abs_row,
                                col: w_start,
                            },
                            end: GridPos {
                                abs_row,
                                col: w_end,
                            },
                            mode: SelectionMode::Word,
                        }
                    }
                    3 => Selection::new(pos, SelectionMode::Line),
                    _ => Selection::new(pos, SelectionMode::Char),
                };

                *self.selection.borrow_mut() = Some(sel);
                self.bump_selection_ver();
                self.dragging.set(true);
                self.drag_moved.set(click_count > 1);
                EventResult::consumed().with_redraw()
            }
            ElementEvent::PointerMove(info) => {
                // Forward button drag (?1002 / ?1003) when a TUI mouse press is active.
                if let Some(btn) = self.mouse_pressed_button.get() {
                    if let Some((vis_row, col)) = self.point_to_cell(info.pos) {
                        if self.last_mouse_motion_cell.get() != Some((vis_row, col)) {
                            self.last_mouse_motion_cell.set(Some((vis_row, col)));
                            let mods = convert_modifiers(AimerModifiers::current());
                            let mouse_report = self.session.with_terminal(|term| {
                                encode_mouse(
                                    btn,
                                    MouseAction::Drag,
                                    vis_row,
                                    col,
                                    mods,
                                    term.modes(),
                                )
                            });
                            if let Some(bytes) = mouse_report {
                                let _ = self.session.write_bytes(&bytes);
                            }
                        }
                    }
                    return EventResult::consumed();
                }

                if self.dragging.get() {
                    let Some((vis_row, col)) = self.point_to_cell(info.pos) else {
                        return EventResult::ignored();
                    };
                    let abs_row = self.session.with_terminal(|t| t.visible_to_abs_row(vis_row));
                    let mut sel_ref = self.selection.borrow_mut();
                    if let Some(sel) = sel_ref.as_mut() {
                        let next_end = GridPos { abs_row, col };
                        if sel.end != next_end {
                            sel.end = next_end;
                            self.drag_moved.set(true);
                            self.bump_selection_ver();
                            return EventResult::consumed().with_redraw();
                        }
                    }
                    return EventResult::consumed();
                }

                // Forward no-button hover motion when AnyEvent (?1003) tracking is active.
                if self.bounds.get_bounds().is_some()
                    && !self.bounds.is_inside(info.pos.x, info.pos.y)
                {
                    return EventResult::ignored();
                }
                if self.show_title_in_inset && info.pos.y < self.padding_top {
                    return EventResult::ignored();
                }

                let mods = convert_modifiers(AimerModifiers::current());
                if mods.shift {
                    return EventResult::ignored();
                }
                let is_any_event = self
                    .session
                    .with_terminal(|term| term.modes().mouse_mode == MouseMode::AnyEvent);
                if !is_any_event {
                    return EventResult::ignored();
                }

                let Some((vis_row, col)) = self.point_to_cell(info.pos) else {
                    return EventResult::ignored();
                };
                if self.last_mouse_motion_cell.get() == Some((vis_row, col)) {
                    return EventResult::ignored();
                }
                self.last_mouse_motion_cell.set(Some((vis_row, col)));

                let mouse_report = self.session.with_terminal(|term| {
                    encode_mouse(
                        MouseButton::None,
                        MouseAction::Move,
                        vis_row,
                        col,
                        mods,
                        term.modes(),
                    )
                });
                if let Some(bytes) = mouse_report {
                    let _ = self.session.write_bytes(&bytes);
                    return EventResult::consumed();
                }
                EventResult::ignored()
            }
            ElementEvent::PointerUp(info) => {
                if let Some(btn) = self.mouse_pressed_button.take() {
                    self.last_mouse_motion_cell.set(None);
                    let mods = convert_modifiers(AimerModifiers::current());
                    if let Some((vis_row, col)) = self.point_to_cell(info.pos) {
                        let mouse_report = self.session.with_terminal(|term| {
                            if term.modes().mouse_mode != MouseMode::None {
                                encode_mouse(
                                    btn,
                                    MouseAction::Release,
                                    vis_row,
                                    col,
                                    mods,
                                    term.modes(),
                                )
                            } else {
                                None
                            }
                        });
                        if let Some(bytes) = mouse_report {
                            let _ = self.session.write_bytes(&bytes);
                        }
                    }
                    return EventResult::consumed()
                        .with_pointer_release(PointerKey::new(info.source, info.id));
                }

                if self.dragging.replace(false) && !self.drag_moved.get() {
                    // A plain click without dragging clears any active selection.
                    self.clear_selection();
                    return EventResult::consumed().with_redraw();
                }
                EventResult::consumed()
            }
            ElementEvent::Scroll { delta, .. } => {
                // Aimer's wheel normalizer delivers both `Line` and `Pixel` deltas in logical pixels.
                // Do not reset `scroll_remainder_px` on `TouchPhase::Started`: Aimer's smoother
                // emits short `Started -> Moved -> Ended` bursts whose sub-line deltas must
                // accumulate smoothly across bursts (direction reversal resets automatically).
                let cell_h = self.cell_metrics.get().1.max(12.0);
                let scaled_delta_y = delta.y * ScrollSettings::clamp_speed(self.scroll_settings.speed);
                let mods = convert_modifiers(AimerModifiers::current());
                let (mouse_reporting, alt_scroll) = self.session.with_terminal(|term| {
                    let modes = term.modes();
                    (
                        modes.mouse_mode != MouseMode::None && !mods.shift,
                        modes.alt_screen && modes.alternate_scroll,
                    )
                });

                note_scroll_used();
                if mouse_reporting {
                    let mut rem = self.scroll_remainder_px.get();
                    let lines = accumulate_scroll_lines(&mut rem, scaled_delta_y, cell_h);
                    self.scroll_remainder_px.set(rem);
                    if lines != 0 {
                        let bytes = self.session.with_terminal(|term| {
                            let btn = if lines > 0 {
                                MouseButton::WheelUp
                            } else {
                                MouseButton::WheelDown
                            };
                            let cursor = term.cursor();
                            let count = lines.unsigned_abs().min(3);
                            let mut buf = Vec::new();
                            for _ in 0..count {
                                if let Some(b) = encode_mouse(
                                    btn,
                                    MouseAction::Press,
                                    cursor.row,
                                    cursor.col,
                                    mods,
                                    term.modes(),
                                ) {
                                    buf.extend_from_slice(&b);
                                }
                            }
                            buf
                        });
                        if !bytes.is_empty() {
                            let _ = self.session.write_bytes(&bytes);
                        }
                    }
                    return EventResult::consumed();
                }

                if alt_scroll {
                    let mut rem = self.scroll_remainder_px.get();
                    let lines = accumulate_scroll_lines(&mut rem, scaled_delta_y, cell_h);
                    self.scroll_remainder_px.set(rem);
                    if lines != 0 {
                        let key = if lines > 0 {
                            TermKey::Up
                        } else {
                            TermKey::Down
                        };
                        let count = lines.unsigned_abs().min(3);
                        for _ in 0..count {
                            let _ = self.session.send_key(key, Modifiers::default());
                        }
                    }
                    return EventResult::consumed();
                }

                match self.scroll_settings.mode {
                    ScrollMode::Smooth => {
                        let cur_sub = self.scroll_sub_px.get();
                        let mut changed = false;
                        self.session.with_terminal_mut(|term| {
                            let sb_len = term.scrollback_len();
                            let cur_vp = term.viewport_offset();
                            let (next_vp, next_sub) = apply_smooth_scroll(
                                cur_vp,
                                cur_sub,
                                scaled_delta_y,
                                cell_h,
                                sb_len,
                            );
                            if next_vp != cur_vp {
                                term.scroll_viewport(next_vp as isize - cur_vp as isize);
                                changed = true;
                            }
                            if (next_sub - cur_sub).abs() > 1e-4 {
                                changed = true;
                            }
                            self.scroll_sub_px.set(next_sub);
                        });
                        if changed {
                            let mut snap = self.scroll_snap.get();
                            snap.on_scroll(Instant::now());
                            self.scroll_snap.set(snap);
                            self.session.mark_dirty();
                            return EventResult::consumed().with_redraw();
                        }
                    }
                    ScrollMode::Line => {
                        if self.scroll_sub_px.get() != 0.0 {
                            self.scroll_sub_px.set(0.0);
                        }
                        let mut rem = self.scroll_remainder_px.get();
                        let lines = accumulate_scroll_lines(&mut rem, scaled_delta_y, cell_h);
                        self.scroll_remainder_px.set(rem);
                        if lines != 0 {
                            self.session.with_terminal_mut(|term| {
                                term.scroll_viewport(lines);
                            });
                            self.session.mark_dirty();
                            return EventResult::consumed().with_redraw();
                        }
                    }
                }
                EventResult::consumed()
            }
            ElementEvent::CharInput {
                ch,
                action,
                modifiers,
            } => {
                if !matches!(action, KeyAction::Pressed | KeyAction::Repeat) {
                    return EventResult::ignored();
                }
                if let Some(zoom) = zoom_action_for_char(*ch, *modifiers) {
                    if !self.handle_zoom_locally {
                        return EventResult::ignored();
                    }
                    if self.apply_zoom(zoom) {
                        return EventResult::consumed().with_redraw();
                    }
                    return EventResult::consumed();
                }
                // Copy shortcut (Cmd+C on macOS, Ctrl+Shift+C elsewhere).
                let is_copy = if cfg!(target_vendor = "apple") {
                    modifiers.meta && (*ch == 'c' || *ch == 'C')
                } else {
                    modifiers.ctrl
                        && modifiers.shift
                        && !modifiers.alt
                        && !modifiers.meta
                        && (*ch == 'c' || *ch == 'C')
                };
                if is_copy {
                    if let Some(sel) = *self.selection.borrow() {
                        let text = self.session.with_terminal(|t| t.extract_selection(&sel));
                        if !text.is_empty() {
                            let _ = aimer::native::clipboard::set_text(&text);
                        }
                    }
                    return EventResult::consumed();
                }

                // Paste shortcut (Cmd+V on macOS, Ctrl+Shift+V elsewhere).
                let is_paste = if cfg!(target_vendor = "apple") {
                    modifiers.meta && (*ch == 'v' || *ch == 'V')
                } else {
                    modifiers.ctrl
                        && modifiers.shift
                        && !modifiers.alt
                        && !modifiers.meta
                        && (*ch == 'v' || *ch == 'V')
                };
                if is_paste {
                    if let Ok(text) = aimer::native::clipboard::get_text() {
                        self.clear_selection();
                        self.reset_viewport();
                        let _ = self.session.send_paste(&text);
                        self.session.mark_dirty();
                        return EventResult::consumed().with_redraw();
                    }
                    return EventResult::consumed();
                }

                // Let OS / host shortcuts bubble up to enclosing `Shortcuts` scopes.
                if self.should_passthrough_char(*ch, *modifiers) {
                    return EventResult::ignored();
                }
                self.clear_selection();
                self.reset_cursor_blink();
                self.reset_viewport();
                let ch_to_send = if self.unix_paths
                    && *ch == '/'
                    && !modifiers.ctrl
                    && !modifiers.alt
                    && !modifiers.meta
                    && self.session.with_terminal(should_translate_terminal_slash)
                {
                    '\\'
                } else {
                    *ch
                };
                let _ = self
                    .session
                    .send_key(TermKey::Char(ch_to_send), convert_modifiers(*modifiers));
                EventResult::consumed().with_redraw()
            }
            ElementEvent::TextInput {
                text,
                action,
                modifiers,
            } => {
                if !matches!(action, KeyAction::Pressed | KeyAction::Repeat) {
                    return EventResult::ignored();
                }
                if cfg!(target_vendor = "apple") && modifiers.meta {
                    return EventResult::ignored();
                }
                self.clear_selection();
                self.reset_cursor_blink();
                self.reset_viewport();
                if self.unix_paths
                    && text.contains('/')
                    && !modifiers.ctrl
                    && !modifiers.alt
                    && !modifiers.meta
                {
                    let translated = self
                        .session
                        .with_terminal(|t| translate_terminal_slash_text(t, text).into_owned());
                    let _ = self.session.write_bytes(translated.as_bytes());
                } else {
                    let _ = self.session.write_bytes(text.as_bytes());
                }
                EventResult::consumed().with_redraw()
            }
            ElementEvent::KeyInput {
                key,
                action,
                modifiers,
            } => {
                if !matches!(action, KeyAction::Pressed | KeyAction::Repeat) {
                    return EventResult::ignored();
                }

                // Aimer delivers modified letter chords (Cmd+C, Cmd+V, Ctrl+C, etc.) as
                // `KeyInput { key: NamedKey::Other(s) }`.
                if let NamedKey::Other(name) = key {
                    let mut chars = name.chars();
                    if let (Some(ch), None) = (chars.next(), chars.next()) {
                        if let Some(zoom) = zoom_action_for_char(ch, *modifiers) {
                            if !self.handle_zoom_locally {
                                return EventResult::ignored();
                            }
                            if self.apply_zoom(zoom) {
                                return EventResult::consumed().with_redraw();
                            }
                            return EventResult::consumed();
                        }
                        let is_copy = if cfg!(target_vendor = "apple") {
                            modifiers.meta && (ch == 'c' || ch == 'C')
                        } else {
                            modifiers.ctrl
                                && modifiers.shift
                                && !modifiers.alt
                                && !modifiers.meta
                                && (ch == 'c' || ch == 'C')
                        };
                        if is_copy {
                            if let Some(sel) = *self.selection.borrow() {
                                let text =
                                    self.session.with_terminal(|t| t.extract_selection(&sel));
                                if !text.is_empty() {
                                    let _ = aimer::native::clipboard::set_text(&text);
                                }
                            }
                            return EventResult::consumed();
                        }

                        let is_paste = if cfg!(target_vendor = "apple") {
                            modifiers.meta && (ch == 'v' || ch == 'V')
                        } else {
                            modifiers.ctrl
                                && modifiers.shift
                                && !modifiers.alt
                                && !modifiers.meta
                                && (ch == 'v' || ch == 'V')
                        };
                        if is_paste {
                            if let Ok(text) = aimer::native::clipboard::get_text() {
                                self.clear_selection();
                                self.reset_viewport();
                                let _ = self.session.send_paste(&text);
                                self.session.mark_dirty();
                                return EventResult::consumed().with_redraw();
                            }
                            return EventResult::consumed();
                        }

                        if self.should_passthrough_key(key, *modifiers) {
                            return EventResult::ignored();
                        }

                        if modifiers.ctrl || modifiers.alt {
                            self.clear_selection();
                            self.reset_viewport();
                            let _ = self
                                .session
                                .send_key(TermKey::Char(ch), convert_modifiers(*modifiers));
                            return EventResult::consumed().with_redraw();
                        }
                    }
                }

                // Let OS / host shortcuts (e.g. Cmd+Left on macOS, Ctrl+Shift+Left on Windows)
                // bubble up to enclosing `Shortcuts` scopes.
                if self.should_passthrough_key(key, *modifiers) {
                    return EventResult::ignored();
                }

                let Some(term_key) = convert_named_key(key) else {
                    return EventResult::ignored();
                };
                self.clear_selection();
                self.reset_viewport();
                let _ = self
                    .session
                    .send_key(term_key, convert_modifiers(*modifiers));
                EventResult::consumed().with_redraw()
            }
            _ => EventResult::ignored(),
        }
    }
}

impl Drop for TerminalViewElement {
    fn drop(&mut self) {
        self.stop_blink_ticker();
    }
}

impl Rebuildable for TerminalViewElement {
    fn adopt_runtime_state_from(&self, old: &dyn Element) {
        if let Some(prev) = old.option_any().and_then(|a| a.downcast_ref::<Self>()) {
            // If parent kept the same configured size, preserve any element-local zoom;
            // if parent changed the configured size (e.g. SalttyShell zoom), adopt the new size.
            let mut font_changed = false;
            if (self.default_font_size - prev.default_font_size).abs() < f32::EPSILON {
                let prev_size = prev.font_size.get();
                if (prev_size - self.font_size.get()).abs() > f32::EPSILON {
                    self.font_size.set(prev_size);
                    self.cell_metrics.set((0.0, 0.0, 0.0));
                    self.font_ver.set(self.font_ver.get().wrapping_add(1));
                    font_changed = true;
                } else {
                    self.cell_metrics.set(prev.cell_metrics.get());
                    self.last_grid.set(prev.last_grid.get());
                }
            } else {
                self.cell_metrics.set((0.0, 0.0, 0.0));
                self.font_ver.set(self.font_ver.get().wrapping_add(1));
                font_changed = true;
            }
            *self.selection.borrow_mut() = *prev.selection.borrow();
            self.selection_ver.set(prev.selection_ver.get());
            self.mouse_pressed_button
                .set(prev.mouse_pressed_button.get());
            self.last_mouse_motion_cell
                .set(prev.last_mouse_motion_cell.get());
            self.scroll_remainder_px.set(prev.scroll_remainder_px.get());
            let (prev_sub, prev_snap) =
                if self.scroll_settings.mode == ScrollMode::Smooth && !font_changed {
                    (prev.scroll_sub_px.get(), prev.scroll_snap.get())
                } else {
                    (0.0, ScrollSnap::new())
                };
            self.scroll_sub_px.set(prev_sub);
            self.scroll_snap.set(prev_snap);
            self.last_painted_scroll_sub_px
                .set(prev.last_painted_scroll_sub_px.get());
            if self.scroll_settings.mode == ScrollMode::Smooth && !font_changed {
                std::mem::swap(
                    &mut *self.tui_scroll.borrow_mut(),
                    &mut *prev.tui_scroll.borrow_mut(),
                );
                self.last_painted_tui_slide_px
                    .set(prev.last_painted_tui_slide_px.get());
            } else {
                self.tui_scroll.borrow_mut().reset();
                self.last_painted_tui_slide_px.set(0.0);
            }
            self.focused.set(prev.focused.get());
        }
    }
}
impl VisitorElement for TerminalViewElement {}

impl Element for TerminalViewElement {
    fn name(&self) -> &'static str {
        "TerminalView"
    }
}

/// Opens an `http://` or `https://` URL in the OS default browser.
fn open_external_url(url: &str) {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
}

fn zoom_action_for_char(ch: char, modifiers: AimerModifiers) -> Option<ZoomAction> {
    if !modifiers.command() || modifiers.alt {
        return None;
    }
    match ch {
        '+' | '=' => Some(ZoomAction::In),
        '-' | '_' => Some(ZoomAction::Out),
        '0' => Some(ZoomAction::Reset),
        _ => None,
    }
}

fn convert_pointer_button(btn: PointerButton) -> Option<MouseButton> {
    match btn {
        PointerButton::Primary => Some(MouseButton::Left),
        PointerButton::Middle => Some(MouseButton::Middle),
        PointerButton::Secondary => Some(MouseButton::Right),
        PointerButton::Other(_) => None,
    }
}

fn convert_modifiers(m: AimerModifiers) -> Modifiers {
    Modifiers {
        shift: m.shift,
        ctrl: m.ctrl,
        alt: m.alt,
        meta: m.meta,
    }
}

fn convert_named_key(key: &NamedKey) -> Option<TermKey> {
    match key {
        NamedKey::Backspace => Some(TermKey::Backspace),
        NamedKey::Delete => Some(TermKey::Delete),
        NamedKey::ArrowUp => Some(TermKey::Up),
        NamedKey::ArrowDown => Some(TermKey::Down),
        NamedKey::ArrowLeft => Some(TermKey::Left),
        NamedKey::ArrowRight => Some(TermKey::Right),
        NamedKey::PageUp => Some(TermKey::PageUp),
        NamedKey::PageDown => Some(TermKey::PageDown),
        NamedKey::Home => Some(TermKey::Home),
        NamedKey::End => Some(TermKey::End),
        NamedKey::Enter => Some(TermKey::Enter),
        NamedKey::Escape => Some(TermKey::Escape),
        NamedKey::Tab => Some(TermKey::Tab),
        NamedKey::Other(name) => match name.as_str() {
            "Insert" => Some(TermKey::Insert),
            "F1" => Some(TermKey::F(1)),
            "F2" => Some(TermKey::F(2)),
            "F3" => Some(TermKey::F(3)),
            "F4" => Some(TermKey::F(4)),
            "F5" => Some(TermKey::F(5)),
            "F6" => Some(TermKey::F(6)),
            "F7" => Some(TermKey::F(7)),
            "F8" => Some(TermKey::F(8)),
            "F9" => Some(TermKey::F(9)),
            "F10" => Some(TermKey::F(10)),
            "F11" => Some(TermKey::F(11)),
            "F12" => Some(TermKey::F(12)),
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::PtyConfig;
    use aimer::AimerApp;

    #[cfg(not(windows))]
    #[test]
    fn renders_terminal_view_in_headless_aimer_app() {
        let mut cfg = PtyConfig::new(10, 40);
        cfg.program = Some("/bin/sh".to_string());
        cfg.args = vec!["-c".to_string(), "printf 'saltty headless\\n'".to_string()];

        let session = Arc::new(TerminalSession::spawn(cfg, None).expect("spawn /bin/sh"));
        let mut app = AimerApp::start_headless(TerminalView::new(Arc::clone(&session)));
        app.render_frame();

        let (rows, cols) = session.with_terminal(|t| (t.rows(), t.cols()));
        assert!(rows > 0 && cols > 0);
    }

    #[cfg(not(windows))]
    #[test]
    fn terminal_view_holds_tab_and_shift_tab_for_shell_completion() {
        let mut cfg = PtyConfig::new(6, 40);
        cfg.program = Some("/bin/sh".to_string());
        cfg.args = vec!["-c".to_string(), "true".to_string()];
        let session = Arc::new(TerminalSession::spawn(cfg, None).expect("spawn /bin/sh"));

        let elem = TerminalViewElement::from_widget(TerminalView::new(session));
        let node = elem.focus_node().expect("TerminalView must expose FocusNode");
        assert!(node.claims_tab(), "TerminalView must claim Tab for shell completion");
        assert!(node.holds_tab(), "TerminalView must hold Shift+Tab for shell completion");
    }

    #[test]
    fn smooth_scroll_updates_sub_row_offset_and_hit_testing_without_waiting_for_full_line() {
        let (session, _) = TerminalSession::for_test_capture(4, 20);
        session.with_terminal_mut(|t| {
            for i in 0..20 {
                t.feed(format!("row {i}\r\n").as_bytes());
            }
        });

        let elem = TerminalViewElement::from_widget(
            TerminalView::new(Arc::clone(&session))
                .padding(0.0)
                .padding_top(0.0)
                .scroll_settings(ScrollSettings::new(ScrollMode::Smooth, 1.0)),
        );
        elem.cell_metrics.set((10.0, 20.0, 16.0));
        elem.bounds.save(1.0, 0.0, 0.0, 200.0, 80.0);

        // A 7px scroll is less than one 20px row, yet smooth mode updates sub-row offset & redraws.
        let res = elem.on_event(&ElementEvent::Scroll {
            delta: Vec2d { x: 0.0, y: 7.0 },
            phase: aimer::events::element::TouchPhase::Moved,
            kind: aimer::events::element::ScrollDeltaKind::Pixel,
            is_direct_manipulation: false,
        });
        assert!(res.is_consumed() && res.needs_redraw());
        assert_eq!(session.with_terminal(|t| t.viewport_offset()), 0);
        assert!((elem.scroll_sub_px.get() - 7.0).abs() < 1e-4);

        // Visually, row 0 now occupies y = 7..27, so y = 25 must still map to row 0 (not row 1).
        assert_eq!(elem.point_to_cell(Vec2d { x: 15.0, y: 25.0 }), Some((0, 1)));
        assert_eq!(elem.point_to_cell(Vec2d { x: 15.0, y: 28.0 }), Some((1, 1)));

        // Switching to Line mode via rebuild snaps sub-row offset back to 0.
        let line_elem = TerminalViewElement::from_widget(
            TerminalView::new(Arc::clone(&session))
                .scroll_settings(ScrollSettings::new(ScrollMode::Line, 1.0)),
        );
        line_elem.adopt_runtime_state_from(&elem);
        assert_eq!(line_elem.scroll_sub_px.get(), 0.0);
    }

    #[test]
    fn line_scroll_mode_ignores_sub_line_redraw_until_full_row_accumulated() {
        let (session, _) = TerminalSession::for_test_capture(4, 20);
        session.with_terminal_mut(|t| {
            for i in 0..20 {
                t.feed(format!("row {i}\r\n").as_bytes());
            }
        });

        let elem = TerminalViewElement::from_widget(
            TerminalView::new(Arc::clone(&session))
                .scroll_settings(ScrollSettings::new(ScrollMode::Line, 1.0)),
        );
        elem.cell_metrics.set((10.0, 20.0, 16.0));

        let res1 = elem.on_event(&ElementEvent::Scroll {
            delta: Vec2d { x: 0.0, y: 8.0 },
            phase: aimer::events::element::TouchPhase::Moved,
            kind: aimer::events::element::ScrollDeltaKind::Pixel,
            is_direct_manipulation: false,
        });
        assert!(res1.is_consumed() && !res1.needs_redraw());
        assert_eq!(elem.scroll_sub_px.get(), 0.0);
        assert_eq!(session.with_terminal(|t| t.viewport_offset()), 0);

        let res2 = elem.on_event(&ElementEvent::Scroll {
            delta: Vec2d { x: 0.0, y: 12.0 },
            phase: aimer::events::element::TouchPhase::Moved,
            kind: aimer::events::element::ScrollDeltaKind::Pixel,
            is_direct_manipulation: false,
        });
        assert!(res2.is_consumed() && res2.needs_redraw());
        assert_eq!(elem.scroll_sub_px.get(), 0.0);
        assert_eq!(session.with_terminal(|t| t.viewport_offset()), 1);
    }

    #[test]
    fn alt_screen_scroll_sends_arrow_keys_when_mode_1007_enabled() {
        let (session, written) = TerminalSession::for_test_capture(6, 30);
        session.with_terminal_mut(|t| t.feed(b"\x1b[?1049h"));

        let elem = TerminalViewElement::from_widget(TerminalView::new(Arc::clone(&session)));
        elem.cell_metrics.set((10.0, 20.0, 16.0));

        // Scroll up 1 line -> sends Up arrow (\x1b[A); scroll down 1 line -> sends Down arrow (\x1b[B).
        let _ = elem.on_event(&ElementEvent::Scroll {
            delta: Vec2d { x: 0.0, y: 20.0 },
            phase: aimer::events::element::TouchPhase::Moved,
            kind: aimer::events::element::ScrollDeltaKind::Pixel,
            is_direct_manipulation: false,
        });
        let _ = elem.on_event(&ElementEvent::Scroll {
            delta: Vec2d { x: 0.0, y: -20.0 },
            phase: aimer::events::element::TouchPhase::Moved,
            kind: aimer::events::element::ScrollDeltaKind::Pixel,
            is_direct_manipulation: false,
        });
        assert_eq!(&*written.lock().expect("lock"), b"\x1b[A\x1b[B");

        // Disabling ?1007l stops arrow-key translation.
        written.lock().expect("lock").clear();
        session.with_terminal_mut(|t| t.feed(b"\x1b[?1007l"));
        let _ = elem.on_event(&ElementEvent::Scroll {
            delta: Vec2d { x: 0.0, y: 20.0 },
            phase: aimer::events::element::TouchPhase::Moved,
            kind: aimer::events::element::ScrollDeltaKind::Pixel,
            is_direct_manipulation: false,
        });
        assert!(written.lock().expect("lock").is_empty());
    }

    #[test]
    fn accumulates_small_trackpad_scroll_deltas_smoothly() {
        let mut rem = 0.0f32;
        let mut total_lines = 0isize;
        // Ten 3px ticks with 18px line height -> 30px total -> 1 line + 12px remainder.
        for _ in 0..10 {
            total_lines += accumulate_scroll_lines(&mut rem, 3.0, 18.0);
        }
        assert_eq!(total_lines, 1);
        assert!((rem - 12.0).abs() < 1e-4);

        // Two more 3px ticks -> +6px -> 18px -> 1 more line, 0 remainder.
        total_lines += accumulate_scroll_lines(&mut rem, 3.0, 18.0);
        total_lines += accumulate_scroll_lines(&mut rem, 3.0, 18.0);
        assert_eq!(total_lines, 2);
        assert!(rem.abs() < 1e-4);

        // Reversing direction clears stale remainder immediately.
        rem = 10.0;
        let rev = accumulate_scroll_lines(&mut rem, -18.0, 18.0);
        assert_eq!(rev, -1);
        assert!(rem.abs() < 1e-4);
    }

    #[cfg(not(windows))]
    #[test]
    fn scrolls_terminal_viewport_on_mouse_wheel_in_headless_app() {
        use aimer::quiver::winit::dpi::PhysicalPosition;
        use aimer::quiver::winit::event::{DeviceId, MouseScrollDelta, TouchPhase, WindowEvent};

        let mut cfg = PtyConfig::new(5, 40);
        cfg.program = Some("/bin/sh".to_string());
        cfg.args = vec!["-c".to_string(), "true".to_string()];
        let session = Arc::new(TerminalSession::spawn(cfg, None).expect("spawn /bin/sh"));

        let mut app = AimerApp::start_headless(TerminalView::new(Arc::clone(&session)));
        app.render_frame();

        // Populate scrollback deterministically so viewport_offset can scroll up.
        session.with_terminal_mut(|t| {
            for i in 0..80 {
                t.feed(format!("line {i}\r\n").as_bytes());
            }
        });
        assert!(session.with_terminal(|t| t.scrollback_len()) > 10);

        app.send_window_event(WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(100.0, 100.0),
        });
        app.send_window_event(WindowEvent::MouseWheel {
            device_id: DeviceId::dummy(),
            delta: MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 60.0)),
            phase: TouchPhase::Moved,
        });
        app.render_frame();

        let offset = session.with_terminal(|t| t.viewport_offset());
        assert!(offset > 0, "expected scroll up to increase viewport_offset, got {offset}");
    }

    #[cfg(not(windows))]
    #[test]
    fn zoom_shortcuts_in_out_reset_and_clamp_font_size() {
        let mut cfg = PtyConfig::new(6, 40);
        cfg.program = Some("/bin/sh".to_string());
        cfg.args = vec!["-c".to_string(), "true".to_string()];
        let session = Arc::new(TerminalSession::spawn(cfg, None).expect("spawn /bin/sh"));

        let elem = TerminalViewElement::from_widget(TerminalView::new(session).font_size(14.0));
        let cmd = AimerModifiers {
            meta: cfg!(target_vendor = "apple"),
            ctrl: !cfg!(target_vendor = "apple"),
            ..AimerModifiers::default()
        };

        let res_in = elem.on_event(&ElementEvent::KeyInput {
            key: NamedKey::Other("=".to_string()),
            action: KeyAction::Pressed,
            modifiers: cmd,
        });
        assert!(res_in.is_consumed() && res_in.needs_redraw());
        assert_eq!(elem.font_size.get(), 16.0);

        let res_out = elem.on_event(&ElementEvent::KeyInput {
            key: NamedKey::Other("-".to_string()),
            action: KeyAction::Pressed,
            modifiers: cmd,
        });
        assert!(res_out.is_consumed() && res_out.needs_redraw());
        assert_eq!(elem.font_size.get(), 14.0);

        // Zoom out past minimum clamps at MIN_FONT_SIZE.
        for _ in 0..20 {
            let _ = elem.apply_zoom(ZoomAction::Out);
        }
        assert_eq!(elem.font_size.get(), TerminalViewElement::MIN_FONT_SIZE);

        // Reset restores default size.
        let res_reset = elem.on_event(&ElementEvent::KeyInput {
            key: NamedKey::Other("0".to_string()),
            action: KeyAction::Pressed,
            modifiers: cmd,
        });
        assert!(res_reset.is_consumed() && res_reset.needs_redraw());
        assert_eq!(elem.font_size.get(), 14.0);
    }

    #[cfg(not(windows))]
    #[test]
    fn ignores_pointer_down_outside_bounds_for_titlebar_drag() {
        use aimer::events::pointer::{PointerInfo, PointerSource};

        let mut cfg = PtyConfig::new(6, 40);
        cfg.program = Some("/bin/sh".to_string());
        cfg.args = vec!["-c".to_string(), "true".to_string()];
        let session = Arc::new(TerminalSession::spawn(cfg, None).expect("spawn /bin/sh"));

        let elem = TerminalViewElement::from_widget(TerminalView::new(session));
        // Terminal starts at y = 40 below the 40px titlebar.
        elem.bounds.save(1.0, 0.0, 40.0, 890.0, 468.0);

        let titlebar_press = ElementEvent::PointerDown(PointerInfo {
            pos: Vec2d { x: 300.0, y: 15.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Primary,
        });
        assert!(
            !elem.on_event(&titlebar_press).is_consumed(),
            "broadcast PointerDown in the titlebar must not be consumed by TerminalView"
        );
    }

    #[test]
    fn forwards_mouse_drag_and_deduplicates_cells_in_button_event_mode() {
        use aimer::events::pointer::{PointerInfo, PointerSource};

        let (session, captured) = TerminalSession::for_test_capture(10, 40);
        session.with_terminal_mut(|t| t.feed(b"\x1b[?1002h\x1b[?1006h"));

        let elem = TerminalViewElement::from_widget(TerminalView::new(session).padding(0.0));
        elem.bounds.save(1.0, 0.0, 0.0, 400.0, 200.0);
        elem.cell_metrics.set((10.0, 20.0, 15.0));

        let take_bytes = || {
            let mut guard = captured.lock().expect("capture lock");
            std::mem::take(&mut *guard)
        };

        // Hover without a button pressed must NOT be reported in ?1002 (ButtonEvent) mode.
        let hover_res = elem.on_event(&ElementEvent::PointerMove(PointerInfo {
            pos: Vec2d { x: 15.0, y: 25.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Primary,
        }));
        assert!(!hover_res.is_consumed());
        assert_eq!(take_bytes(), b"");

        // Press at cell (row=0, col=0).
        let down_res = elem.on_event(&ElementEvent::PointerDown(PointerInfo {
            pos: Vec2d { x: 5.0, y: 5.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Primary,
        }));
        assert!(down_res.is_consumed());
        assert_eq!(take_bytes(), b"\x1b[<0;1;1M");

        // Move within the same cell (row=0, col=0) must be deduplicated.
        let same_cell_res = elem.on_event(&ElementEvent::PointerMove(PointerInfo {
            pos: Vec2d { x: 8.0, y: 12.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Primary,
        }));
        assert!(same_cell_res.is_consumed());
        assert_eq!(take_bytes(), b"");

        // Drag into cell (row=1, col=2) -> SGR cb=32 (left+motion), col=3, row=2.
        let drag_res = elem.on_event(&ElementEvent::PointerMove(PointerInfo {
            pos: Vec2d { x: 25.0, y: 25.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Primary,
        }));
        assert!(drag_res.is_consumed());
        assert_eq!(take_bytes(), b"\x1b[<32;3;2M");

        // Release at cell (row=1, col=2).
        let up_res = elem.on_event(&ElementEvent::PointerUp(PointerInfo {
            pos: Vec2d { x: 25.0, y: 25.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Primary,
        }));
        assert!(up_res.is_consumed());
        assert_eq!(take_bytes(), b"\x1b[<0;3;2m");

        // Moving after release must NOT emit drag reports.
        let after_res = elem.on_event(&ElementEvent::PointerMove(PointerInfo {
            pos: Vec2d { x: 35.0, y: 45.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Primary,
        }));
        assert!(!after_res.is_consumed());
        assert_eq!(take_bytes(), b"");
    }

    #[test]
    fn forwards_mouse_hover_and_drag_in_any_event_mode() {
        use aimer::events::pointer::{PointerInfo, PointerSource};

        let (session, captured) = TerminalSession::for_test_capture(10, 40);
        session.with_terminal_mut(|t| t.feed(b"\x1b[?1003h\x1b[?1006h"));

        let elem = TerminalViewElement::from_widget(TerminalView::new(session).padding(0.0));
        elem.bounds.save(1.0, 0.0, 0.0, 400.0, 200.0);
        elem.cell_metrics.set((10.0, 20.0, 15.0));

        let take_bytes = || {
            let mut guard = captured.lock().expect("capture lock");
            std::mem::take(&mut *guard)
        };

        // Hover at cell (row=0, col=1) -> SGR cb=35 (no-button+motion), col=2, row=1.
        let h1 = elem.on_event(&ElementEvent::PointerMove(PointerInfo {
            pos: Vec2d { x: 15.0, y: 5.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Primary,
        }));
        assert!(h1.is_consumed());
        assert_eq!(take_bytes(), b"\x1b[<35;2;1M");

        // Same cell hover is deduplicated.
        let h2 = elem.on_event(&ElementEvent::PointerMove(PointerInfo {
            pos: Vec2d { x: 18.0, y: 10.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Primary,
        }));
        assert!(!h2.is_consumed());
        assert_eq!(take_bytes(), b"");

        // Move to cell (row=1, col=2).
        let h3 = elem.on_event(&ElementEvent::PointerMove(PointerInfo {
            pos: Vec2d { x: 25.0, y: 25.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Primary,
        }));
        assert!(h3.is_consumed());
        assert_eq!(take_bytes(), b"\x1b[<35;3;2M");

        // Hover outside terminal bounds must be ignored.
        let h_out = elem.on_event(&ElementEvent::PointerMove(PointerInfo {
            pos: Vec2d { x: 450.0, y: 25.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Primary,
        }));
        assert!(!h_out.is_consumed());
        assert_eq!(take_bytes(), b"");

        // Right-button press + drag + release sends button 2 / 34 / 2m.
        let r_down = elem.on_event(&ElementEvent::PointerDown(PointerInfo {
            pos: Vec2d { x: 25.0, y: 25.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Secondary,
        }));
        assert!(r_down.is_consumed());
        assert_eq!(take_bytes(), b"\x1b[<2;3;2M");

        let r_drag = elem.on_event(&ElementEvent::PointerMove(PointerInfo {
            pos: Vec2d { x: 35.0, y: 25.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Secondary,
        }));
        assert!(r_drag.is_consumed());
        assert_eq!(take_bytes(), b"\x1b[<34;4;2M");

        let r_up = elem.on_event(&ElementEvent::PointerUp(PointerInfo {
            pos: Vec2d { x: 35.0, y: 25.0 },
            source: PointerSource::Mouse,
            id: 0,
            button: PointerButton::Secondary,
        }));
        assert!(r_up.is_consumed());
        assert_eq!(take_bytes(), b"\x1b[<2;4;2m");
    }

    #[test]
    fn delivers_hover_and_drag_through_headless_aimer_app() {
        use aimer::quiver::winit::dpi::PhysicalPosition;
        use aimer::quiver::winit::event::{DeviceId, ElementState, MouseButton, WindowEvent};

        let (session, captured) = TerminalSession::for_test_capture(20, 60);
        session.with_terminal_mut(|t| t.feed(b"\x1b[?1003h\x1b[?1006h"));

        let mut app = AimerApp::start_headless(TerminalView::new(Arc::clone(&session)));
        app.render_frame();

        let take_str = || {
            let mut guard = captured.lock().expect("capture lock");
            String::from_utf8_lossy(&std::mem::take(&mut *guard)).into_owned()
        };

        // Hover over the terminal should emit ?1003 motion (cb=35).
        app.send_window_event(WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(50.0, 50.0),
        });
        let hover_out = take_str();
        assert!(
            hover_out.starts_with("\x1b[<35;"),
            "expected ?1003 hover sequence, got {hover_out:?}"
        );

        // Press, drag to a distant cell, then release.
        app.send_window_event(WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state: ElementState::Pressed,
            button: MouseButton::Left,
        });
        let press_out = take_str();
        assert!(
            press_out.starts_with("\x1b[<0;"),
            "expected SGR left press sequence, got {press_out:?}"
        );

        app.send_window_event(WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(150.0, 120.0),
        });
        let drag_out = take_str();
        assert!(
            drag_out.starts_with("\x1b[<32;"),
            "expected SGR left drag sequence, got {drag_out:?}"
        );

        app.send_window_event(WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state: ElementState::Released,
            button: MouseButton::Left,
        });
        let release_out = take_str();
        assert!(
            release_out.starts_with("\x1b[<0;") && release_out.ends_with('m'),
            "expected SGR left release sequence, got {release_out:?}"
        );
    }

    #[cfg(not(target_vendor = "apple"))]
    #[test]
    fn ctrl_shift_copy_without_selection_is_consumed_and_does_not_send_sigint() {
        let (session, captured) = TerminalSession::for_test_capture(10, 40);
        let elem = TerminalViewElement::from_widget(TerminalView::new(session));
        let ctrl_shift = AimerModifiers {
            ctrl: true,
            shift: true,
            ..AimerModifiers::default()
        };

        let key_res = elem.on_event(&ElementEvent::KeyInput {
            key: NamedKey::Other("c".to_string()),
            action: KeyAction::Pressed,
            modifiers: ctrl_shift,
        });
        assert!(key_res.is_consumed());
        assert!(
            captured.lock().expect("capture lock").is_empty(),
            "Ctrl+Shift+C with no selection must not leak Ctrl+C (SIGINT) to PTY"
        );

        let char_res = elem.on_event(&ElementEvent::CharInput {
            ch: 'C',
            action: KeyAction::Pressed,
            modifiers: ctrl_shift,
        });
        assert!(char_res.is_consumed());
        assert!(
            captured.lock().expect("capture lock").is_empty(),
            "CharInput Ctrl+Shift+C with no selection must not leak Ctrl+C (SIGINT) to PTY"
        );
    }

    #[test]
    fn passthrough_shortcuts_bubble_while_unbound_ctrl_keys_reach_pty() {
        let (session, captured) = TerminalSession::for_test_capture(10, 40);
        let passthrough = [
            KeyChord::parse("Ctrl+Shift+T").expect("valid chord"),
            KeyChord::parse("Ctrl+Shift+Left").expect("valid chord"),
            KeyChord::parse("Ctrl+,").expect("valid chord"),
        ];
        let elem = TerminalViewElement::from_widget(
            TerminalView::new(session).passthrough_shortcuts(passthrough),
        );

        let ctrl = AimerModifiers {
            ctrl: true,
            ..AimerModifiers::default()
        };
        let ctrl_shift = AimerModifiers {
            ctrl: true,
            shift: true,
            ..AimerModifiers::default()
        };

        // Passthrough chords return ignored and write nothing to the PTY.
        for (key, mods) in [
            (NamedKey::Other("t".to_string()), ctrl_shift),
            (NamedKey::ArrowLeft, ctrl_shift),
            (NamedKey::Other(",".to_string()), ctrl),
        ] {
            let res = elem.on_event(&ElementEvent::KeyInput {
                key,
                action: KeyAction::Pressed,
                modifiers: mods,
            });
            assert!(!res.is_consumed(), "passthrough shortcut must bubble");
        }
        let char_res = elem.on_event(&ElementEvent::CharInput {
            ch: ',',
            action: KeyAction::Pressed,
            modifiers: ctrl,
        });
        assert!(!char_res.is_consumed(), "CharInput passthrough shortcut must bubble");
        assert!(captured.lock().expect("capture lock").is_empty());

        // Non-passthrough Ctrl chords (like Ctrl+T and Ctrl+Left) still reach the PTY.
        let ctrl_t = elem.on_event(&ElementEvent::KeyInput {
            key: NamedKey::Other("t".to_string()),
            action: KeyAction::Pressed,
            modifiers: ctrl,
        });
        assert!(ctrl_t.is_consumed());
        assert_eq!(
            std::mem::take(&mut *captured.lock().expect("capture lock")),
            b"\x14"
        );

        let ctrl_left = elem.on_event(&ElementEvent::KeyInput {
            key: NamedKey::ArrowLeft,
            action: KeyAction::Pressed,
            modifiers: ctrl,
        });
        assert!(ctrl_left.is_consumed());
        assert_eq!(
            std::mem::take(&mut *captured.lock().expect("capture lock")),
            b"\x1b[1;5D"
        );
    }

    #[test]
    fn dim_text_blends_foreground_toward_background() {
        let (session, _) = TerminalSession::for_test_capture(10, 40);
        let elem = TerminalViewElement::from_widget(TerminalView::new(session));

        let (normal_fg, normal_bg, _) = elem.resolve_cell_colors(CellStyle::DEFAULT);

        // PowerShell PSReadLine renders inline predictions with `\x1b[97;2;3m`
        // (bright white + DIM + ITALIC). Its resolved RGB must be clearly dimmer
        // than normal foreground and keep full alpha so linear-space GPU blending
        // does not lift it back toward normal brightness.
        let mut prediction_flags = CellFlags::EMPTY;
        prediction_flags.insert(CellFlags::DIM);
        prediction_flags.insert(CellFlags::ITALIC);
        let prediction_style = CellStyle {
            fg: TermColor::Indexed(15),
            bg: TermColor::Default,
            flags: prediction_flags,
        };
        let (pred_fg, pred_bg, _) = elem.resolve_cell_colors(prediction_style);
        assert_eq!(pred_bg, normal_bg);
        assert_eq!(pred_fg[3], 255);
        assert!(
            pred_fg[0] < normal_fg[0] - 60
                && pred_fg[1] < normal_fg[1] - 60
                && pred_fg[2] < normal_fg[2] - 60,
            "dim bright-white prediction {pred_fg:?} should be clearly dimmer than normal {normal_fg:?}"
        );
        assert!(
            pred_fg[0] > normal_bg[0] + 60,
            "dim bright-white prediction {pred_fg:?} should remain readable over {normal_bg:?}"
        );

        // INVERSE | DIM blends the swapped foreground toward the swapped background.
        let mut inverse_dim = CellFlags::EMPTY;
        inverse_dim.insert(CellFlags::INVERSE);
        inverse_dim.insert(CellFlags::DIM);
        let (inv_fg, inv_bg, has_bg) = elem.resolve_cell_colors(CellStyle {
            fg: TermColor::Default,
            bg: TermColor::Default,
            flags: inverse_dim,
        });
        assert!(has_bg);
        assert_eq!(inv_bg, normal_fg);
        assert_eq!(inv_fg[3], 255);
        assert!(inv_fg[0] > normal_bg[0] && inv_fg[0] < normal_fg[0]);

        // HIDDEN must still make foreground transparent even when combined with DIM.
        let mut hidden_dim = CellFlags::EMPTY;
        hidden_dim.insert(CellFlags::DIM);
        hidden_dim.insert(CellFlags::HIDDEN);
        let (hidden_fg, _, _) = elem.resolve_cell_colors(CellStyle {
            fg: TermColor::Default,
            bg: TermColor::Default,
            flags: hidden_dim,
        });
        assert_eq!(hidden_fg[3], 0);
    }

    #[test]
    fn unix_paths_mode_is_render_only_and_translates_path_slash_input() {
        let (session, captured) = TerminalSession::for_test_capture(4, 60);
        session.with_terminal_mut(|t| t.feed(br"PS C:\Users\lycut> cd ."));

        // Rendering with unix_paths(true) must not mutate the underlying terminal grid.
        let mut app = AimerApp::start_headless(
            TerminalView::new(Arc::clone(&session)).unix_paths(true),
        );
        app.render_frame();
        let raw_line = session.with_terminal(|t| {
            t.screen_row(0).expect("row 0").text_trimmed()
        });
        assert_eq!(raw_line, r"PS C:\Users\lycut> cd .");

        // Typing `/` after `cd .` translates to `\` when unix_paths is enabled.
        let elem = TerminalViewElement::from_widget(
            TerminalView::new(Arc::clone(&session)).unix_paths(true),
        );
        let res = elem.on_event(&ElementEvent::CharInput {
            ch: '/',
            action: KeyAction::Pressed,
            modifiers: AimerModifiers::default(),
        });
        assert!(res.is_consumed());
        assert_eq!(
            std::mem::take(&mut *captured.lock().expect("capture lock")),
            b"\\"
        );

        // TextInput path typing translates path slashes while preserving URLs and flags.
        let res_text = elem.on_event(&ElementEvent::TextInput {
            text: "Desktop/saltty https://example.com/a".to_string(),
            action: KeyAction::Pressed,
            modifiers: AimerModifiers::default(),
        });
        assert!(res_text.is_consumed());
        assert_eq!(
            std::mem::take(&mut *captured.lock().expect("capture lock")),
            br"Desktop\saltty https://example.com/a"
        );

        // With unix_paths disabled (default), `/` is sent verbatim.
        let native_elem = TerminalViewElement::from_widget(TerminalView::new(session));
        let res_native = native_elem.on_event(&ElementEvent::CharInput {
            ch: '/',
            action: KeyAction::Pressed,
            modifiers: AimerModifiers::default(),
        });
        assert!(res_native.is_consumed());
        assert_eq!(
            std::mem::take(&mut *captured.lock().expect("capture lock")),
            b"/"
        );
    }
}
