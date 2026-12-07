//! Standalone multi-tab terminal shell with animated full-width pill tabs,
//! drag-to-reposition, macOS menu bar integration, multi-window support, and close confirmation.

use std::cell::{Cell as StdCell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use aimer::time::Instant;

use aimer::animation::{AnimationController, curves};
use aimer::input::TextEditingController;
use aimer::modal::{Modal, ModalHandle, ModalScope};
use aimer::provider::{Observation, Provider, ProviderHandle};
use aimer::quit_request::{self, QuitRequestSubscription};
use aimer::shortcut::KeyChord;
use aimer::shortcut::menu::{AppMenu, Menu, set_app_menu};
use aimer::style::*;
use aimer::*;

use crate::pty::{PtyConfig, TerminalSession};
use crate::settings::SalttySettings;
use crate::terminal::{SearchMatch, format_dropped_paths};

use super::close_confirm_modal::CloseConfirmModal;
use super::palette::TerminalTheme;
use super::scroll::ScrollSettings;
use super::search_bar::SearchBar;
use super::settings_modal::SettingsModal;
use super::shell_tab_bar::{ShellTabBar, TabTitleEntry, TabTitleStore};
use super::tab_bar::TabBarItem;
use super::terminal_view::TerminalView;

const DEFAULT_FONT_SIZE: f32 = 14.0;
const MIN_FONT_SIZE: f32 = 8.0;
const MAX_FONT_SIZE: f32 = 36.0;
const ZOOM_STEP: f32 = 2.0;
const DEFAULT_WINDOW_WIDTH: u32 = 890;
const DEFAULT_WINDOW_HEIGHT: u32 = 508;

#[derive(Clone, Copy)]
enum ShellCommand {
    NewWindow,
    NewTab,
    DetachTabToWindow,
    CloseActiveTab,
    OpenSettings,
    Find,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    PrevTab,
    NextTab,
    SelectTab(usize),
}

impl ShellCommand {
    const NEW_WINDOW_CHORD: &'static str = "CmdOrCtrl+N";
    const DETACH_TAB_CHORD: &'static str = "CmdOrCtrl+Shift+N";
    const NEW_TAB_CHORD: &'static str = if cfg!(target_vendor = "apple") {
        "Cmd+T"
    } else {
        "Ctrl+Shift+T"
    };
    const CLOSE_TAB_CHORD: &'static str = if cfg!(target_vendor = "apple") {
        "Cmd+W"
    } else {
        "Ctrl+Shift+W"
    };
    const PREV_TAB_CHORD: &'static str = if cfg!(target_vendor = "apple") {
        "Cmd+Left"
    } else {
        "Ctrl+Shift+Left"
    };
    const NEXT_TAB_CHORD: &'static str = if cfg!(target_vendor = "apple") {
        "Cmd+Right"
    } else {
        "Ctrl+Shift+Right"
    };
    const FIND_CHORD: &'static str = "CmdOrCtrl+F";
    const SETTINGS_CHORD: &'static str = "CmdOrCtrl+,";
    const ZOOM_IN_CHORD: &'static str = "CmdOrCtrl+=";
    const ZOOM_IN_SHIFT_CHORD: &'static str = "CmdOrCtrl+Shift+=";
    const ZOOM_OUT_CHORD: &'static str = "CmdOrCtrl+-";
    const ZOOM_RESET_CHORD: &'static str = "CmdOrCtrl+0";

    fn select_tab_chord(idx: usize) -> String {
        if cfg!(target_vendor = "apple") {
            format!("Cmd+{}", idx + 1)
        } else {
            format!("Ctrl+{}", idx + 1)
        }
    }

    /// Cached shell shortcut chords that `TerminalView` lets bubble up to `SalttyShell`'s
    /// `Shortcuts` scope instead of forwarding to the PTY.
    fn passthrough_chords() -> Arc<[KeyChord]> {
        static CHORDS: OnceLock<Arc<[KeyChord]>> = OnceLock::new();
        Arc::clone(CHORDS.get_or_init(|| {
            let mut chords = Vec::with_capacity(21);
            for raw in [
                Self::NEW_WINDOW_CHORD,
                Self::DETACH_TAB_CHORD,
                Self::NEW_TAB_CHORD,
                Self::CLOSE_TAB_CHORD,
                Self::PREV_TAB_CHORD,
                Self::NEXT_TAB_CHORD,
                Self::FIND_CHORD,
                Self::SETTINGS_CHORD,
                Self::ZOOM_IN_CHORD,
                Self::ZOOM_IN_SHIFT_CHORD,
                Self::ZOOM_OUT_CHORD,
                Self::ZOOM_RESET_CHORD,
            ] {
                chords.push(KeyChord::parse(raw).expect("shell shortcut chord must be valid"));
            }
            for idx in 0..9usize {
                let raw = Self::select_tab_chord(idx);
                chords.push(KeyChord::parse(&raw).expect("tab shortcut chord must be valid"));
            }
            Arc::from(chords)
        }))
    }
}

thread_local! {
    static SHELL_COMMAND_HANDLER: RefCell<Option<Rc<dyn Fn(ShellCommand)>>> =
        const { RefCell::new(None) };
    static LAST_MENU_TABS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn dispatch_shell_command(cmd: ShellCommand) {
    let handler = SHELL_COMMAND_HANDLER.with(|slot| slot.borrow().clone());
    if let Some(cb) = handler {
        cb(cmd);
    }
}

/// Installs or updates the native application menu with shortcuts and only the currently open tabs.
pub fn install_menu(tab_titles: &[&str]) {
    let mut tab_menu = Menu::new("Tab")
        .item("Previous Tab", ShellCommand::PREV_TAB_CHORD, || {
            dispatch_shell_command(ShellCommand::PrevTab);
        })
        .item("Next Tab", ShellCommand::NEXT_TAB_CHORD, || {
            dispatch_shell_command(ShellCommand::NextTab);
        });

    let visible_count = tab_titles.len().min(9);
    if visible_count > 0 {
        tab_menu = tab_menu.separator();
        for (idx, title) in tab_titles.iter().take(visible_count).enumerate() {
            let chord = ShellCommand::select_tab_chord(idx);
            let label = if title.is_empty() {
                format!("Tab {}", idx + 1)
            } else {
                format!("{}. {}", idx + 1, title)
            };
            tab_menu = tab_menu.item(label, &chord, move || {
                dispatch_shell_command(ShellCommand::SelectTab(idx));
            });
        }
    }

    // Named `"File"` so Aimer's macOS menu builder replaces its built-in `File` menu
    // (which otherwise binds `Cmd+W` to `PredefinedMenuItem::close_window` before user menus).
    set_app_menu(
        AppMenu::new()
            .menu(
                Menu::new("File")
                    .item("New Window", ShellCommand::NEW_WINDOW_CHORD, || {
                        dispatch_shell_command(ShellCommand::NewWindow);
                    })
                    .item("New Tab", ShellCommand::NEW_TAB_CHORD, || {
                        dispatch_shell_command(ShellCommand::NewTab);
                    })
                    .item("Move Tab to New Window", ShellCommand::DETACH_TAB_CHORD, || {
                        dispatch_shell_command(ShellCommand::DetachTabToWindow);
                    })
                    .separator()
                    .item("Settings\u{2026}", ShellCommand::SETTINGS_CHORD, || {
                        dispatch_shell_command(ShellCommand::OpenSettings);
                    })
                    .separator()
                    .item("Close Tab", ShellCommand::CLOSE_TAB_CHORD, || {
                        dispatch_shell_command(ShellCommand::CloseActiveTab);
                    }),
            )
            .menu(
                Menu::new("View")
                    .item("Find\u{2026}", ShellCommand::FIND_CHORD, || {
                        dispatch_shell_command(ShellCommand::Find);
                    })
                    .separator()
                    .item("Zoom In", ShellCommand::ZOOM_IN_CHORD, || {
                        dispatch_shell_command(ShellCommand::ZoomIn);
                    })
                    .item("Zoom Out", ShellCommand::ZOOM_OUT_CHORD, || {
                        dispatch_shell_command(ShellCommand::ZoomOut);
                    })
                    .item("Actual Size", ShellCommand::ZOOM_RESET_CHORD, || {
                        dispatch_shell_command(ShellCommand::ZoomReset);
                    }),
            )
            .menu(tab_menu),
    );
}

struct TabEntry {
    id: u64,
    title: String,
    session: Arc<TerminalSession>,
    animate_open: bool,
    created_at: Instant,
    closing_at: Option<Instant>,
}

/// Standalone Saltty window shell managing terminal tabs, shortcuts, multi-window, and modals.
#[derive(Clone, StatefulWidget)]
pub struct SalttyShell {
    default_rows: usize,
    default_cols: usize,
    initial_font_size: f32,
    initial_tab: Option<(Arc<TerminalSession>, String)>,
    window_id: Rc<StdCell<Option<WindowId>>>,
}

impl SalttyShell {
    /// Creates a new standalone shell whose tabs start at `default_rows` by `default_cols`.
    pub fn new(default_rows: usize, default_cols: usize) -> Self {
        Self {
            default_rows: default_rows.max(1),
            default_cols: default_cols.max(1),
            initial_font_size: DEFAULT_FONT_SIZE,
            initial_tab: None,
            window_id: Rc::new(StdCell::new(Some(WindowId::MAIN))),
        }
    }

    fn for_secondary_window(
        default_rows: usize,
        default_cols: usize,
        font_size: f32,
        initial_tab: Option<(Arc<TerminalSession>, String)>,
        window_id: Rc<StdCell<Option<WindowId>>>,
    ) -> Self {
        Self {
            default_rows: default_rows.max(1),
            default_cols: default_cols.max(1),
            initial_font_size: font_size,
            initial_tab,
            window_id,
        }
    }
}

/// What a close confirmation dialog is asking about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseTarget {
    Tab(u64),
    /// This window, asked about because the application is quitting.
    Window { running: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingClose {
    request_id: u64,
    target: CloseTarget,
    process_name: Option<String>,
}

struct SalttyShellState {
    default_rows: usize,
    default_cols: usize,
    font_size: f32,
    window_id: Rc<StdCell<Option<WindowId>>>,
    tabs: Vec<TabEntry>,
    title_store: ProviderHandle<TabTitleStore>,
    _title_observer: Observation,
    bar_entrance_controller: AnimationController,
    pulse_controller: AnimationController,
    pulse_tab_id: Rc<StdCell<Option<u64>>>,
    tab_layout_rects: Rc<RefCell<Vec<(u64, f32, f32)>>>,
    active_index: usize,
    next_id: u64,
    next_close_request_id: u64,
    pending_close: Option<PendingClose>,
    /// Holds a quit request back until this window has been asked about it.
    quit_subscription: RefCell<Option<QuitRequestSubscription>>,
    /// Holds OS close requests (`Alt+F4`, taskbar close, native close button) back for this window.
    close_subscription: RefCell<Option<(WindowId, aimer::CloseRequestSubscription)>>,
    active_modal: RefCell<Option<(u64, ModalHandle)>>,
    settings_open: bool,
    settings_modal: RefCell<Option<ModalHandle>>,
    scroll_settings: ScrollSettings,
    unix_paths: bool,
    search_open: bool,
    search_query: String,
    search_matches: Arc<Vec<SearchMatch>>,
    search_index: Option<usize>,
    search_controller: TextEditingController,
    search_focus: FocusNode,
}

impl SalttyShellState {
    fn spawn_tab(&mut self, animate_open: bool) -> TabEntry {
        let id = self.next_id;
        self.next_id += 1;
        let session = Arc::new(
            TerminalSession::spawn(
                PtyConfig::new(self.default_rows, self.default_cols),
                Some(Arc::new(aimer::events::window::request_animation_frame)),
            )
            .expect("failed to spawn shell PTY for tab"),
        );
        TabEntry {
            id,
            title: "~".to_string(),
            session,
            animate_open,
            created_at: Instant::now(),
            closing_at: None,
        }
    }

    /// Reconciles `title_store` entries with `self.tabs` while preserving live synced titles.
    fn sync_title_store_structure(&self) {
        self.title_store.update(|store| {
            store.unix_paths = self.unix_paths;
            let prev = std::mem::take(&mut store.entries);
            store.entries = self
                .tabs
                .iter()
                .map(|tab| {
                    if let Some(existing) = prev.iter().find(|e| e.id == tab.id) {
                        TabTitleEntry {
                            id: tab.id,
                            title: existing.title.clone(),
                            session: Arc::clone(&tab.session),
                            synced_title_version: existing.synced_title_version,
                            synced_signal_version: existing.synced_signal_version,
                            closing: tab.closing_at.is_some(),
                            attention: existing.attention,
                            progress: existing.progress,
                        }
                    } else {
                        TabTitleEntry {
                            id: tab.id,
                            title: tab.title.clone(),
                            session: Arc::clone(&tab.session),
                            synced_title_version: 0,
                            synced_signal_version: 0,
                            closing: tab.closing_at.is_some(),
                            attention: false,
                            progress: None,
                        }
                    }
                })
                .collect();
        });
    }

    fn dismiss_modal(&self) {
        if let Some((_, handle)) = self.active_modal.borrow_mut().take() {
            handle.dismiss();
        }
    }

    /// Withdraws a question about a tab. The question about the whole window, which a
    /// quit request asked, stands until the user answers it.
    fn drop_tab_confirmation(&mut self) {
        if matches!(self.pending_close, Some(PendingClose { target: CloseTarget::Tab(_), .. })) {
            self.dismiss_modal();
            self.pending_close = None;
        }
    }

    /// A dialog closed by `Escape` or a click outside it was answered "no": the modal
    /// closes itself without telling the shell, so the registry is asked.
    fn forget_dismissed_confirmation(&mut self) {
        let dismissed = match (&self.pending_close, &*self.active_modal.borrow()) {
            (Some(pending), Some((request_id, handle))) => {
                *request_id == pending.request_id && !handle.is_showing()
            }
            _ => false,
        };
        if dismissed {
            self.dismiss_modal();
            self.pending_close = None;
        }
    }

    /// Answers a request to quit the application by asking about this window.
    fn request_quit(&mut self) {
        self.forget_dismissed_confirmation();
        // A minimized window's question would never be seen.
        self.window_id.get().unwrap_or(WindowId::MAIN).set_minimized(false);
        if matches!(self.pending_close, Some(PendingClose { target: CloseTarget::Window { .. }, .. })) {
            return;
        }
        let busy: Vec<&TabEntry> = self
            .tabs
            .iter()
            .filter(|t| t.closing_at.is_none() && t.session.has_running_foreground_process())
            .collect();
        let running = busy.len();
        let process_name = match busy[..] {
            [only] => only.session.foreground_process_name(),
            _ => None,
        };
        self.ask_to_close(CloseTarget::Window { running }, process_name);
    }

    fn ask_to_close(&mut self, target: CloseTarget, process_name: Option<String>) {
        let request_id = self.next_close_request_id;
        self.next_close_request_id += 1;
        self.pending_close = Some(PendingClose { request_id, target, process_name });
    }

    fn dismiss_settings_modal(&self) {
        if let Some(handle) = self.settings_modal.borrow_mut().take() {
            handle.dismiss();
        }
    }

    fn persist_settings(&self) {
        #[cfg(not(test))]
        {
            let settings = SalttySettings {
                scroll: self.scroll_settings,
                unix_paths: self.unix_paths,
            };
            if let Err(err) = settings.save() {
                aimer::console::warn!("Failed to persist Saltty settings: {err}");
            }
        }
    }

    fn toggle_settings(&mut self) {
        // Settings wait for an open question, not for one already dismissed.
        self.forget_dismissed_confirmation();
        if self.settings_open {
            let was_visible = self
                .settings_modal
                .borrow_mut()
                .take()
                .is_some_and(|handle| handle.dismiss());
            // If the user already closed the modal via barrier click, re-open it immediately.
            self.settings_open = !was_visible;
        } else {
            self.settings_open = true;
        }
    }

    fn close_this_window(&self) {
        self.window_id.get().unwrap_or(WindowId::MAIN).close();
    }

    /// Starts the X-axis collapse animation for `tab_id`, or returns `true` immediately
    /// if no other open tabs remain (signaling this window should close).
    fn begin_close_tab(&mut self, tab_id: u64) -> bool {
        self.drop_tab_confirmation();

        let open_count = self.tabs.iter().filter(|t| t.closing_at.is_none()).count();
        if open_count <= 1 {
            self.tabs.retain(|t| t.id != tab_id);
            self.sync_title_store_structure();
            return true;
        }

        let Some(pos) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return false;
        };
        if self.tabs[pos].closing_at.is_some() {
            return false;
        }
        self.tabs[pos].closing_at = Some(Instant::now());

        // Immediately focus a non-closing neighbor so typing continues uninterrupted.
        if self.active_index == pos {
            if let Some(next_idx) = self.find_neighbor_open_tab(pos) {
                self.active_index = next_idx;
            }
        }

        self.sync_title_store_structure();
        false
    }

    fn find_neighbor_open_tab(&self, pos: usize) -> Option<usize> {
        self.tabs
            .iter()
            .enumerate()
            .rev()
            .find(|(i, t)| *i < pos && t.closing_at.is_none())
            .or_else(|| {
                self.tabs
                    .iter()
                    .enumerate()
                    .find(|(i, t)| *i > pos && t.closing_at.is_none())
            })
            .map(|(i, _)| i)
    }

    /// Removes `tab_id` once its collapse animation completes. Returns `true` if no tabs remain.
    fn finalize_close_tab(&mut self, tab_id: u64) -> bool {
        let active_id = self.tabs.get(self.active_index).map(|t| t.id);
        if let Some(pos) = self.tabs.iter().position(|t| t.id == tab_id) {
            self.tabs.remove(pos);
        }
        if self.tabs.is_empty() {
            self.sync_title_store_structure();
            return true;
        }
        if let Some(aid) = active_id {
            if let Some(new_idx) = self.tabs.iter().position(|t| t.id == aid) {
                self.active_index = new_idx;
                self.sync_title_store_structure();
                return false;
            }
        }
        self.active_index = self.active_index.min(self.tabs.len() - 1);
        self.sync_title_store_structure();
        false
    }

    /// Moves a tab from `from` to `to`, keeping `active_index` on the active tab.
    fn reorder_tab(&mut self, from: usize, to: usize) {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return;
        }
        let active_id = self.tabs.get(self.active_index).map(|t| t.id);
        let entry = self.tabs.remove(from);
        self.tabs.insert(to, entry);
        if let Some(aid) = active_id {
            if let Some(idx) = self.tabs.iter().position(|t| t.id == aid) {
                self.active_index = idx;
            }
        }
        self.sync_title_store_structure();
    }

    /// Moves focus to the previous (`step = -1`) or next (`step = 1`) open tab, wrapping around.
    fn step_active_tab(&mut self, step: isize) {
        let open_indices: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(i, t)| t.closing_at.is_none().then_some(i))
            .collect();
        if open_indices.len() <= 1 {
            return;
        }
        let cur_pos = open_indices
            .iter()
            .position(|&i| i == self.active_index)
            .unwrap_or(0);
        let len = open_indices.len() as isize;
        let next_pos = (cur_pos as isize + step).rem_euclid(len) as usize;
        self.active_index = open_indices[next_pos];
    }

    /// Selects the `zero_based` open tab (`0..=8`). Slot `8` (`Cmd+9`) selects the last open tab
    /// if there are more than 9 open tabs.
    fn select_open_tab_index(&mut self, zero_based: usize) {
        let open_indices: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(i, t)| t.closing_at.is_none().then_some(i))
            .collect();
        if open_indices.is_empty() {
            return;
        }
        if zero_based == 8 && open_indices.len() > 9 {
            if let Some(&last) = open_indices.last() {
                self.active_index = last;
            }
            return;
        }
        if let Some(&target) = open_indices.get(zero_based) {
            self.active_index = target;
        }
    }

    /// Updates search matches against the active tab and jumps to the latest match.
    fn update_search_query(&mut self, query: String) {
        self.search_query = query;
        let matches = self
            .tabs
            .get(self.active_index)
            .map(|tab| tab.session.with_terminal(|t| t.search(&self.search_query)))
            .unwrap_or_default();
        let next_idx = if matches.is_empty() {
            None
        } else {
            Some(matches.len() - 1)
        };
        if let (Some(idx), Some(tab)) = (next_idx, self.tabs.get(self.active_index)) {
            let abs_row = matches[idx].abs_row;
            tab.session.with_terminal_mut(|t| t.scroll_to_abs_row(abs_row));
            tab.session.mark_dirty();
        }
        self.search_matches = Arc::new(matches);
        self.search_index = next_idx;
    }

    fn step_search_match(&mut self, step: isize) {
        let len = self.search_matches.len();
        if len == 0 {
            self.search_index = None;
            return;
        }
        let cur = self.search_index.unwrap_or(0) as isize;
        let next = (cur + step).rem_euclid(len as isize) as usize;
        self.search_index = Some(next);
        if let Some(tab) = self.tabs.get(self.active_index) {
            let abs_row = self.search_matches[next].abs_row;
            tab.session.with_terminal_mut(|t| t.scroll_to_abs_row(abs_row));
            tab.session.mark_dirty();
        }
    }

    fn close_search(&mut self) {
        self.search_open = false;
        self.search_matches = Arc::new(Vec::new());
        self.search_index = None;
    }

    /// Detaches the active tab (preserving its live PTY session) when 2+ open tabs exist.
    fn detach_active_tab(&mut self) -> Option<(Arc<TerminalSession>, String)> {
        let open_count = self.tabs.iter().filter(|t| t.closing_at.is_none()).count();
        if open_count <= 1 || self.active_index >= self.tabs.len() {
            return None;
        }
        self.drop_tab_confirmation();
        let removed = self.tabs.remove(self.active_index);
        let live_title = self
            .title_store
            .read()
            .title_for(removed.id)
            .map(str::to_string)
            .unwrap_or(removed.title);
        if self.active_index >= self.tabs.len() {
            self.active_index = self.tabs.len().saturating_sub(1);
        }
        self.sync_title_store_structure();
        Some((removed.session, live_title))
    }
}

impl State<SalttyShell> for SalttyShellState {
    fn create(widget: SalttyShell) -> Self {
        let title_store = ProviderHandle::new(TabTitleStore::default());
        let title_observer = title_store.observe(|snapshot| {
            sync_menu_titles_if_changed(&snapshot.open_titles());
        });
        let bar_entrance_controller = AnimationController::with_millis(180, curves::EASE_OUT);
        bar_entrance_controller.set_value(1.0);
        let pulse_controller = AnimationController::with_millis(720, curves::LINEAR);
        #[cfg(not(test))]
        let initial_settings = SalttySettings::load();
        #[cfg(test)]
        let initial_settings = SalttySettings::default();

        let mut state = Self {
            default_rows: widget.default_rows,
            default_cols: widget.default_cols,
            font_size: widget.initial_font_size,
            window_id: widget.window_id,
            tabs: Vec::new(),
            title_store,
            _title_observer: title_observer,
            bar_entrance_controller,
            pulse_controller,
            pulse_tab_id: Rc::new(StdCell::new(None)),
            tab_layout_rects: Rc::new(RefCell::new(Vec::new())),
            active_index: 0,
            next_id: 1,
            next_close_request_id: 1,
            pending_close: None,
            quit_subscription: RefCell::new(None),
            close_subscription: RefCell::new(None),
            active_modal: RefCell::new(None),
            settings_open: false,
            settings_modal: RefCell::new(None),
            scroll_settings: initial_settings.scroll,
            unix_paths: initial_settings.unix_paths,
            search_open: false,
            search_query: String::new(),
            search_matches: Arc::new(Vec::new()),
            search_index: None,
            search_controller: TextEditingController::new(),
            search_focus: FocusNode::new(),
        };
        if let Some((session, title)) = widget.initial_tab {
            let id = state.next_id;
            state.next_id += 1;
            state.tabs.push(TabEntry {
                id,
                title,
                session,
                animate_open: false,
                created_at: Instant::now(),
                closing_at: None,
            });
        } else {
            let first = state.spawn_tab(false);
            state.tabs.push(first);
        }
        state.sync_title_store_structure();
        state
    }

    fn build(this: StateView<Self>, ctx: &BuildContext) -> impl Widget {
        // Bind menu bar commands to this shell's state and sync open tabs to the live native menu.
        bind_active_window_handler(this);
        sync_menu_titles_if_changed(&this.title_store.read().open_titles());
        if this.quit_subscription.borrow().is_none() {
            let subscription = quit_request::subscribe(move || {
                // `None` only for a window already on its way out.
                let _ = this.try_set_state(|state| state.request_quit());
            });
            *this.quit_subscription.borrow_mut() = Some(subscription);
        }
        let target_window = this.window_id.get().unwrap_or(WindowId::MAIN);
        let needs_close_sub = this
            .close_subscription
            .borrow()
            .as_ref()
            .is_none_or(|(bound_id, _)| *bound_id != target_window);
        if needs_close_sub {
            let subscription = target_window.on_close_request(move || {
                let _ = this.try_set_state(|state| state.request_quit());
            });
            *this.close_subscription.borrow_mut() = Some((target_window, subscription));
        }

        let theme = TerminalTheme::default();
        let bg = Color::Rgba(
            theme.background[0],
            theme.background[1],
            theme.background[2],
            theme.background[3],
        );

        // Synchronize the confirmation modal overlay with `pending_close`.
        if let Some(pending) = this.pending_close.clone() {
            let already_presented = this
                .active_modal
                .borrow()
                .as_ref()
                .is_some_and(|(req_id, _)| *req_id == pending.request_id);
            if !already_presented {
                this.dismiss_modal();
                let target = pending.target;
                let scope = ModalScope::capture(ctx);
                let on_confirm = move || {
                    this.set_state(move |state| match target {
                        CloseTarget::Tab(tab_id) => {
                            if state.begin_close_tab(tab_id) {
                                state.close_this_window();
                            }
                        }
                        CloseTarget::Window { .. } => {
                            state.dismiss_modal();
                            state.pending_close = None;
                            state.close_this_window();
                        }
                    });
                };
                let on_cancel = move || {
                    this.set_state(|state| {
                        state.dismiss_modal();
                        state.pending_close = None;
                    });
                };
                let dialog = match target {
                    CloseTarget::Tab(_) => {
                        CloseConfirmModal::new(pending.process_name, on_confirm, on_cancel)
                    }
                    CloseTarget::Window { running } => CloseConfirmModal::for_window(
                        running,
                        pending.process_name,
                        on_confirm,
                        on_cancel,
                    ),
                };
                let handle = Modal::new()
                    .alignment(Alignment::MidCenter)
                    .barrier_dismissible(true)
                    .escape_dismissible(true)
                    .animation(CloseConfirmModal::transition())
                    .scope(scope)
                    .child(dialog)
                    .show();
                *this.active_modal.borrow_mut() = Some((pending.request_id, handle));
            }
        } else {
            this.dismiss_modal();
        }

        // Synchronize the settings modal overlay with `settings_open`.
        if this.settings_open && this.pending_close.is_none() {
            let already_presented = this.settings_modal.borrow().is_some();
            if !already_presented {
                let scope = ModalScope::capture(ctx);
                let initial = this.scroll_settings;
                let initial_unix_paths = this.unix_paths;
                let on_change = move |next: ScrollSettings| {
                    this.set_state(move |state| {
                        state.scroll_settings = next;
                        state.persist_settings();
                    });
                };
                let on_unix_paths_change = move |enabled: bool| {
                    this.set_state(move |state| {
                        state.unix_paths = enabled;
                        state.persist_settings();
                        state.title_store.update(|store| {
                            store.set_unix_paths(enabled);
                        });
                    });
                };
                let on_close = move || {
                    this.set_state(|state| {
                        state.dismiss_settings_modal();
                        state.settings_open = false;
                    });
                };
                let handle = Modal::new()
                    .alignment(Alignment::MidCenter)
                    .barrier_dismissible(true)
                    .escape_dismissible(true)
                    .animation(SettingsModal::transition())
                    .scope(scope)
                    .child(
                        SettingsModal::new(initial, on_change, on_close)
                            .unix_paths(initial_unix_paths, on_unix_paths_change),
                    )
                    .show();
                *this.settings_modal.borrow_mut() = Some(handle);
            }
        } else {
            this.dismiss_settings_modal();
        }

        let active_tab = this.tabs.get(this.active_index);
        let tab_items: Vec<TabBarItem> = this
            .tabs
            .iter()
            .enumerate()
            .map(|(idx, t)| TabBarItem {
                id: t.id,
                title: t.title.clone(),
                active: idx == this.active_index && t.closing_at.is_none(),
                animate_open: t.animate_open,
                created_at: t.created_at,
                closing_at: t.closing_at,
            })
            .collect();

        let tab_bar = ShellTabBar {
            window_id: Rc::clone(&this.window_id),
            items: tab_items,
            theme: theme.clone(),
            bar_entrance_controller: this.bar_entrance_controller.clone(),
            pulse_controller: this.pulse_controller.clone(),
            pulse_tab_id: Rc::clone(&this.pulse_tab_id),
            tab_layout_rects: Rc::clone(&this.tab_layout_rects),
            on_select: Rc::new(move |tab_id| {
                this.set_state(move |state| {
                    if let Some(idx) = state
                        .tabs
                        .iter()
                        .position(|t| t.id == tab_id && t.closing_at.is_none())
                    {
                        state.active_index = idx;
                    }
                });
            }),
            on_notification_select: Rc::new(move |tab_id| {
                this.set_state(move |state| {
                    if let Some(idx) = state
                        .tabs
                        .iter()
                        .position(|t| t.id == tab_id && t.closing_at.is_none())
                    {
                        state.active_index = idx;
                        state.pulse_tab_id.set(Some(tab_id));
                        state.pulse_controller.reset();
                        state.pulse_controller.forward_from_first_tick();
                    }
                });
            }),
            on_reorder: Rc::new(move |from, to| {
                this.set_state(move |state| {
                    state.reorder_tab(from, to);
                });
            }),
            on_close_finished: Rc::new(move |tab_id| {
                this.set_state(move |state| {
                    if state.finalize_close_tab(tab_id) {
                        state.close_this_window();
                    }
                });
            }),
            #[cfg(target_os = "windows")]
            on_close_window: Rc::new(move || {
                this.set_state(|state| state.request_quit());
            }),
        }
        .boxed();

        let body: AnyWidget = if let Some(tab) = active_tab {
            let tab_id = tab.id;
            let drop_session = Arc::clone(&tab.session);
            let term_session = Arc::clone(&tab.session);
            let search_matches = if this.search_open {
                Arc::clone(&this.search_matches)
            } else {
                Arc::new(Vec::new())
            };
            let active_match = if this.search_open {
                this.search_index
            } else {
                None
            };
            let font_size = this.font_size;
            let scroll_settings = this.scroll_settings;
            let unix_paths = this.unix_paths;
            let search_open = this.search_open;
            let settings_open = this.settings_open;

            let terminal = DropZone::new()
                .on_drop(move |paths: Vec<PathBuf>| {
                    let text = format_dropped_paths(&paths);
                    if !text.is_empty() {
                        drop_session.with_terminal_mut(|t| t.reset_viewport());
                        let _ = drop_session.send_paste(&text);
                        drop_session.mark_dirty();
                    }
                })
                .child(move |drag_state: DragTargetState| {
                    TerminalView::new(Arc::clone(&term_session))
                        .with_key(Key::from(tab_id))
                        .theme(theme.clone())
                        .font_size(font_size)
                        .scroll_settings(scroll_settings)
                        .unix_paths(unix_paths)
                        .handle_zoom_locally(false)
                        .passthrough_shortcuts(ShellCommand::passthrough_chords())
                        .auto_focus(!search_open && !settings_open)
                        .drop_hovered(drag_state.is_hovered)
                        .padding_top(6.0)
                        .show_title_in_inset(false)
                        .search_highlights(Arc::clone(&search_matches), active_match)
                        .on_focus(move || {
                            bind_active_window_handler(this);
                            sync_menu_titles_if_changed(&this.title_store.read().open_titles());
                        })
                        .on_exit(move || {
                            this.set_state(move |state| {
                                if state.begin_close_tab(tab_id) {
                                    state.close_this_window();
                                }
                            });
                        })
                })
                .boxed();

            if this.search_open {
                let search_overlay = Positioned::new()
                    .top(8.0)
                    .right(12.0)
                    .child(SearchBar::new(
                        this.search_controller.clone(),
                        this.search_focus.clone(),
                        this.search_matches.len(),
                        this.search_index,
                        move |query| {
                            this.set_state(move |state| state.update_search_query(query));
                        },
                        move || {
                            this.set_state(|state| state.step_search_match(1));
                        },
                        move || {
                            this.set_state(|state| state.step_search_match(-1));
                        },
                        move || {
                            this.set_state(|state| state.close_search());
                        },
                    ))
                    .boxed();
                Stack::new().children([terminal, search_overlay]).boxed()
            } else {
                terminal
            }
        } else {
            SizedBox::new().boxed()
        };

        let mut shortcuts = Shortcuts::new()
            .window(true)
            .bind_str(ShellCommand::NEW_WINDOW_CHORD, move || {
                handle_shell_command(this, ShellCommand::NewWindow);
            })
            .bind_str(ShellCommand::DETACH_TAB_CHORD, move || {
                handle_shell_command(this, ShellCommand::DetachTabToWindow);
            })
            .bind_str(ShellCommand::NEW_TAB_CHORD, move || {
                handle_shell_command(this, ShellCommand::NewTab);
            })
            .bind_str(ShellCommand::CLOSE_TAB_CHORD, move || {
                handle_shell_command(this, ShellCommand::CloseActiveTab);
            })
            .bind_str(ShellCommand::PREV_TAB_CHORD, move || {
                handle_shell_command(this, ShellCommand::PrevTab);
            })
            .bind_str(ShellCommand::NEXT_TAB_CHORD, move || {
                handle_shell_command(this, ShellCommand::NextTab);
            })
            .bind_str(ShellCommand::FIND_CHORD, move || {
                handle_shell_command(this, ShellCommand::Find);
            })
            .bind_str(ShellCommand::SETTINGS_CHORD, move || {
                handle_shell_command(this, ShellCommand::OpenSettings);
            })
            .bind_str(ShellCommand::ZOOM_IN_CHORD, move || {
                handle_shell_command(this, ShellCommand::ZoomIn);
            })
            .bind_str(ShellCommand::ZOOM_IN_SHIFT_CHORD, move || {
                handle_shell_command(this, ShellCommand::ZoomIn);
            })
            .bind_str(ShellCommand::ZOOM_OUT_CHORD, move || {
                handle_shell_command(this, ShellCommand::ZoomOut);
            })
            .bind_str(ShellCommand::ZOOM_RESET_CHORD, move || {
                handle_shell_command(this, ShellCommand::ZoomReset);
            });

        for idx in 0..9usize {
            let chord = ShellCommand::select_tab_chord(idx);
            shortcuts = shortcuts.bind_str(&chord, move || {
                handle_shell_command(this, ShellCommand::SelectTab(idx));
            });
        }

        Provider::new().handle(this.title_store.clone()).child(
            shortcuts.child(
                Container::new().color(bg).child(
                    Column::new().children([
                        tab_bar,
                        Expanded::new().box_child(body),
                    ]),
                ),
            ),
        )
    }
}

fn sync_menu_titles_if_changed(titles: &[String]) {
    let changed = LAST_MENU_TABS.with(|slot| {
        let mut last = slot.borrow_mut();
        if last.as_slice() == titles {
            false
        } else {
            *last = titles.to_vec();
            true
        }
    });
    if changed {
        let refs: Vec<&str> = titles.iter().map(String::as_str).collect();
        install_menu(&refs);
    }
}

fn bind_active_window_handler(this: StateView<SalttyShellState>) {
    SHELL_COMMAND_HANDLER.with(|slot| {
        *slot.borrow_mut() = Some(Rc::new(move |cmd| handle_shell_command(this, cmd)));
    });
}

fn handle_shell_command(this: StateView<SalttyShellState>, cmd: ShellCommand) {
    match cmd {
        ShellCommand::NewWindow => {
            open_new_terminal_window(this.default_rows, this.default_cols, this.font_size, None);
        }
        ShellCommand::NewTab => {
            this.set_state(|state| {
                let was_single = state.tabs.iter().filter(|t| t.closing_at.is_none()).count() <= 1;
                let tab = state.spawn_tab(true);
                state.tabs.push(tab);
                state.active_index = state.tabs.len() - 1;
                if was_single {
                    state.bar_entrance_controller.reset();
                    state.bar_entrance_controller.forward_from_first_tick();
                }
                state.sync_title_store_structure();
            });
        }
        ShellCommand::DetachTabToWindow => {
            this.set_state(|state| {
                let rows = state.default_rows;
                let cols = state.default_cols;
                let font_size = state.font_size;
                if let Some(detached) = state.detach_active_tab() {
                    open_new_terminal_window(rows, cols, font_size, Some(detached));
                }
            });
        }
        ShellCommand::CloseActiveTab => {
            this.set_state(|state| {
                let Some(tab) = state.tabs.get(state.active_index) else {
                    state.close_this_window();
                    return;
                };
                let tab_id = tab.id;
                if tab.session.has_running_foreground_process() {
                    let process_name = tab.session.foreground_process_name();
                    state.ask_to_close(CloseTarget::Tab(tab_id), process_name);
                } else if state.begin_close_tab(tab_id) {
                    state.close_this_window();
                }
            });
        }
        ShellCommand::OpenSettings => {
            this.set_state(|state| {
                state.toggle_settings();
            });
        }
        ShellCommand::Find => {
            this.set_state(|state| {
                state.search_open = true;
                state.search_focus.request_focus();
                let existing = state.search_query.clone();
                if !existing.is_empty() {
                    state.update_search_query(existing);
                }
            });
        }
        ShellCommand::ZoomIn => adjust_zoom(this, Some(ZOOM_STEP)),
        ShellCommand::ZoomOut => adjust_zoom(this, Some(-ZOOM_STEP)),
        ShellCommand::ZoomReset => adjust_zoom(this, None),
        ShellCommand::PrevTab => {
            this.set_state(|state| state.step_active_tab(-1));
        }
        ShellCommand::NextTab => {
            this.set_state(|state| state.step_active_tab(1));
        }
        ShellCommand::SelectTab(idx) => {
            this.set_state(move |state| state.select_open_tab_index(idx));
        }
    }
}

fn adjust_zoom(this: StateView<SalttyShellState>, delta: Option<f32>) {
    this.set_state(move |state| {
        let next = match delta {
            Some(d) => (state.font_size + d).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE),
            None => DEFAULT_FONT_SIZE,
        };
        if (next - state.font_size).abs() > f32::EPSILON {
            state.font_size = next;
        }
    });
}

fn open_new_terminal_window(
    rows: usize,
    cols: usize,
    font_size: f32,
    initial_tab: Option<(Arc<TerminalSession>, String)>,
) {
    let win_id_slot: Rc<StdCell<Option<WindowId>>> = Rc::new(StdCell::new(None));
    let win_id_for_builder = Rc::clone(&win_id_slot);
    let initial_slot = RefCell::new(initial_tab);

    let id = NewWindow::new()
        .title("Saltty")
        .size(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT)
        .extend_into_titlebar(cfg!(target_os = "windows"))
        .titlebar_drag_height(40.0)
        .builder(move |_| {
            let tab = initial_slot.borrow_mut().take();
            SalttyShell::for_secondary_window(
                rows,
                cols,
                font_size,
                tab,
                Rc::clone(&win_id_for_builder),
            )
        })
        .open();

    win_id_slot.set(Some(id));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widget::notifications::{NotificationTarget, shared_notifier};

    #[cfg(not(windows))]
    #[test]
    fn closing_and_reordering_tabs_preserves_active_tab_and_animates_close() {
        let mut state = SalttyShellState::create(SalttyShell::new(25, 100));
        let second = state.spawn_tab(true);
        let third = state.spawn_tab(true);
        let first_id = state.tabs[0].id;
        let second_id = second.id;
        let third_id = third.id;
        state.tabs.push(second);
        state.tabs.push(third);
        state.active_index = 2;

        // Reorder third tab to index 0; active_index must follow third_id.
        state.reorder_tab(2, 0);
        assert_eq!(state.tabs[0].id, third_id);
        assert_eq!(state.active_index, 0);

        // Closing third_id starts collapse animation without exiting and switches active tab.
        assert!(!state.begin_close_tab(third_id));
        assert!(state.tabs[0].closing_at.is_some());
        assert_ne!(state.tabs[state.active_index].id, third_id);

        // Finalizing removes third_id and keeps the other two tabs alive.
        assert!(!state.finalize_close_tab(third_id));
        assert_eq!(state.tabs.len(), 2);
        assert!(state.tabs.iter().any(|t| t.id == first_id));
        assert!(state.tabs.iter().any(|t| t.id == second_id));

        // Closing second_id leaves first_id; closing first_id reports empty (exit).
        assert!(!state.begin_close_tab(second_id));
        assert!(!state.finalize_close_tab(second_id));
        assert!(state.begin_close_tab(first_id));
    }

    #[cfg(not(windows))]
    #[test]
    fn tab_navigation_and_detach_work_across_multiple_tabs() {
        let mut state = SalttyShellState::create(SalttyShell::new(25, 100));
        let second = state.spawn_tab(true);
        let third = state.spawn_tab(true);
        state.tabs[0].title = "tab1".to_string();
        state.tabs.push(TabEntry {
            title: "tab2".to_string(),
            ..second
        });
        state.tabs.push(TabEntry {
            title: "tab3".to_string(),
            ..third
        });
        state.active_index = 0;

        // Cmd+Left wraps from first to last; Cmd+Right wraps from last to first.
        state.step_active_tab(-1);
        assert_eq!(state.active_index, 2);
        state.step_active_tab(1);
        assert_eq!(state.active_index, 0);

        // Cmd+1..9 direct selection (and out-of-range is a safe no-op).
        state.select_open_tab_index(1);
        assert_eq!(state.active_index, 1);
        state.select_open_tab_index(7);
        assert_eq!(state.active_index, 1);

        // Detaching active tab (tab2) returns its live session and leaves 2 tabs.
        let detached = state.detach_active_tab().expect("should detach tab2");
        assert_eq!(detached.1, "tab2");
        assert_eq!(state.tabs.len(), 2);

        // Detaching down to 1 tab works, then detaching the sole remaining tab returns None.
        assert!(state.detach_active_tab().is_some());
        assert_eq!(state.tabs.len(), 1);
        assert!(state.detach_active_tab().is_none());
    }

    #[test]
    fn main_window_shell_targets_window_id_main_instead_of_exiting_process() {
        let shell = SalttyShell::new(25, 100);
        assert_eq!(
            shell.window_id.get(),
            Some(WindowId::MAIN),
            "main window must close via WindowId::MAIN so secondary windows stay alive"
        );
    }

    #[test]
    fn background_tab_osc_title_updates_tab_bar_while_unselected() {
        let (bg_session, _) = TerminalSession::for_test_capture(24, 80);

        let mut shell = SalttyShell::new(24, 80);
        shell.initial_tab = Some((Arc::clone(&bg_session), "~".to_string()));

        let mut app = AimerApp::start_headless(shell);
        app.render_frame();

        // Open a second tab so the first tab (`bg_session`) is no longer selected.
        dispatch_shell_command(ShellCommand::NewTab);
        app.render_frame();

        // Emit an OSC 2 title update from the unselected background tab's process.
        bg_session.with_terminal_mut(|t| t.feed(b"\x1b]2;background-job\x07"));
        app.render_frame();
        app.render_frame();

        let titles = LAST_MENU_TABS.with(|slot| slot.borrow().clone());
        assert_eq!(
            titles.first().map(String::as_str),
            Some("background-job"),
            "unselected tab title should update in tab bar and menu, got {titles:?}"
        );

        // Repeated identical title must not bump `title_version`, while a new UTF-8 OSC 0 title
        // and clearing to empty must both propagate while still unselected.
        let ver_after_first = bg_session.title_version();
        bg_session.with_terminal_mut(|t| t.feed(b"\x1b]2;background-job\x07"));
        assert_eq!(bg_session.title_version(), ver_after_first);

        bg_session.with_terminal_mut(|t| t.feed("\x1b]0;构建完成 🚀\x07".as_bytes()));
        app.render_frame();
        app.render_frame();
        let titles = LAST_MENU_TABS.with(|slot| slot.borrow().clone());
        assert_eq!(titles.first().map(String::as_str), Some("构建完成 🚀"));

        bg_session.with_terminal_mut(|t| t.feed(b"\x1b]2;\x07"));
        app.render_frame();
        app.render_frame();
        let titles = LAST_MENU_TABS.with(|slot| slot.borrow().clone());
        assert_eq!(titles.first().map(String::as_str), Some(""));
    }

    #[test]
    fn background_tab_osc_notification_dispatches_while_unselected() {
        let notifier = shared_notifier();
        notifier.borrow_mut().take_dispatched_for_test();

        let (bg_session, _) = TerminalSession::for_test_capture(24, 80);
        let mut shell = SalttyShell::new(24, 80);
        shell.initial_tab = Some((Arc::clone(&bg_session), "claude".to_string()));

        let mut app = AimerApp::start_headless(shell);
        app.render_frame();

        // Open a second tab so `bg_session` is unselected.
        dispatch_shell_command(ShellCommand::NewTab);
        app.render_frame();

        // Emit OSC 9 and OSC 777 notifications from the unselected background tab.
        bg_session.with_terminal_mut(|t| {
            t.feed(b"\x1b]9;Waiting for input\x07");
            t.feed(b"\x1b]777;notify;Agent;Tests passed\x07");
        });
        app.render_frame();
        app.render_frame();

        let dispatched = notifier.borrow_mut().take_dispatched_for_test();
        let expected_target = NotificationTarget {
            window_id: WindowId::MAIN,
            tab_id: 1,
        };
        assert_eq!(
            dispatched,
            vec![
                (
                    expected_target,
                    "claude".to_string(),
                    "Waiting for input".to_string()
                ),
                (
                    expected_target,
                    "Agent".to_string(),
                    "Tests passed".to_string()
                ),
            ]
        );

        // Clicking the notification focuses its window and switches active tab back to tab 1.
        let notif_id = notifier
            .borrow()
            .last_notification_id_for_test()
            .expect("notification id should be tracked");
        notifier.borrow().simulate_click_for_test(notif_id);
        app.render_frame();
        app.render_frame();
        assert!(!notifier.borrow().has_pending_clicks());
    }

    #[test]
    fn bell_marks_an_unwatched_tab_until_the_user_looks_at_it() {
        use aimer::quiver::windows::host::mark_focused;

        let notifier = shared_notifier();
        let (bg_session, _) = TerminalSession::for_test_capture(24, 80);
        let mut shell = SalttyShell::new(24, 80);
        shell.initial_tab = Some((Arc::clone(&bg_session), "claude".to_string()));

        let mut app = AimerApp::start_headless(shell);
        app.render_frame();
        dispatch_shell_command(ShellCommand::NewTab);
        app.render_frame();
        mark_focused(WindowId::MAIN, true);
        notifier.borrow_mut().take_dispatched_for_test();
        notifier.borrow_mut().take_closed_for_test();

        let ring = |app: &mut _| {
            bg_session.with_terminal_mut(|t| t.feed(b"\x07"));
            render_twice(app);
            notifier.borrow_mut().take_dispatched_for_test()
        };
        let target = NotificationTarget { window_id: WindowId::MAIN, tab_id: 1 };
        let alert = vec![(target, "claude".to_string(), "Bell".to_string())];

        assert_eq!(ring(&mut app), alert, "an unselected tab is not watched");
        assert!(notifier.borrow_mut().take_closed_for_test().is_empty());

        // Selecting the tab withdraws the alert, and a watched tab raises none.
        dispatch_shell_command(ShellCommand::SelectTab(0));
        render_twice(&mut app);
        assert_eq!(notifier.borrow_mut().take_closed_for_test().len(), 1);
        assert!(ring(&mut app).is_empty());

        // The selected tab of a window without the keyboard is not watched either.
        mark_focused(WindowId::MAIN, false);
        assert_eq!(ring(&mut app), alert);
        mark_focused(WindowId::MAIN, true);
        bg_session.with_terminal_mut(|t| t.feed(b"."));
        app.send_window_event(aimer::quiver::winit::event::WindowEvent::Focused(true));
        render_twice(&mut app);
        assert_eq!(notifier.borrow_mut().take_closed_for_test().len(), 1);
        mark_focused(WindowId::MAIN, false);
    }

    fn render_twice<W: Widget + 'static>(app: &mut aimer::quiver::HeadlessAimerApp<W>) {
        app.render_frame();
        app.render_frame();
    }

    #[test]
    fn every_window_asks_before_a_quit_request_is_carried_out() {
        assert!(!aimer::quit_request::dispatch(), "nothing to hold a quit back yet");

        let (first, _) = TerminalSession::for_test_capture(24, 80);
        let mut shell = SalttyShell::new(24, 80);
        shell.initial_tab = Some((first, "~".to_string()));
        let mut app = AimerApp::start_headless(shell);
        app.render_frame();

        assert!(aimer::quit_request::dispatch(), "the window holds the quit back");
        app.render_frame();
        // Asking again while the dialog is up is harmless.
        assert!(aimer::quit_request::dispatch());
        app.render_frame();
    }

    #[test]
    fn a_window_asks_again_after_its_question_was_clicked_away() {
        use aimer::quiver::windows::host::{Request, WindowCommand, drain};
        use aimer::quiver::winit::dpi::PhysicalPosition;
        use aimer::quiver::winit::event::{DeviceId, ElementState, MouseButton, WindowEvent};

        // The headless window is 1150 by 800, with the dialog centered in it.
        const OUTSIDE_THE_DIALOG: (f64, f64) = (20.0, 700.0);
        const CLOSE_WINDOW_BUTTON: (f64, f64) = (642.0, 447.0);

        fn settle<W: Widget + 'static>(app: &mut aimer::quiver::HeadlessAimerApp<W>) {
            app.render_frame();
            // Longer than the dialog's enter and exit transitions.
            std::thread::sleep(std::time::Duration::from_millis(300));
            app.render_frame();
            app.render_frame();
        }
        fn click<W: Widget + 'static>(
            app: &mut aimer::quiver::HeadlessAimerApp<W>,
            (x, y): (f64, f64),
        ) {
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
            settle(app);
        }
        let closes = || {
            drain()
                .into_iter()
                .filter(|r| matches!(r, Request::Command(_, WindowCommand::Close)))
                .count()
        };

        let (session, _) = TerminalSession::for_test_capture(24, 80);
        let mut shell = SalttyShell::new(24, 80);
        shell.initial_tab = Some((session, "~".to_string()));
        let mut app = AimerApp::start_headless(shell);
        app.render_frame();

        aimer::quit_request::dispatch();
        settle(&mut app);
        click(&mut app, OUTSIDE_THE_DIALOG);
        assert_eq!(closes(), 0);

        aimer::quit_request::dispatch();
        settle(&mut app);
        click(&mut app, CLOSE_WINDOW_BUTTON);
        assert_eq!(closes(), 1, "the second request must show the question again");
    }

    #[test]
    fn a_quit_request_puts_a_window_confirmation_that_a_closing_tab_does_not_dismiss() {
        let mut state = SalttyShellState::create(SalttyShell::new(25, 100));
        let second = state.spawn_tab(false);
        let second_id = second.id;
        state.tabs.push(second);

        state.request_quit();
        let pending = state.pending_close.clone().expect("a confirmation");
        assert!(matches!(pending.target, CloseTarget::Window { .. }));

        state.request_quit();
        assert_eq!(state.pending_close.as_ref(), Some(&pending), "one dialog, not two");

        // A background shell exiting must not answer the question for the user.
        assert!(!state.begin_close_tab(second_id));
        assert_eq!(state.pending_close.as_ref(), Some(&pending));
    }

    #[cfg(not(windows))]
    #[test]
    fn dropping_file_on_terminal_drop_zone_delivers_path_without_resizing() {
        use aimer::quiver::winit::dpi::PhysicalPosition;
        use aimer::quiver::winit::event::{DeviceId, WindowEvent};

        let mut cfg = PtyConfig::new(10, 40);
        cfg.program = Some("/bin/sh".to_string());
        cfg.args = vec!["-c".to_string(), "true".to_string()];
        let session = Arc::new(TerminalSession::spawn(cfg, None).expect("spawn /bin/sh"));

        let dropped: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
        let dropped_cb = Rc::clone(&dropped);
        let view_session = Arc::clone(&session);

        let page = DropZone::new()
            .on_drop(move |paths: Vec<PathBuf>| {
                dropped_cb.borrow_mut().extend(paths);
            })
            .child(move |drag_state: DragTargetState| {
                TerminalView::new(Arc::clone(&view_session)).drop_hovered(drag_state.is_hovered)
            });

        let mut app = AimerApp::start_headless(page);
        app.render_frame();
        let initial_size = session.with_terminal(|t| (t.rows(), t.cols()));

        app.send_window_event(WindowEvent::Focused(false));
        app.send_window_event(WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(200.0, 200.0),
        });
        app.send_window_event(WindowEvent::HoveredFile(PathBuf::from("/tmp/hello world.txt")));
        app.render_frame();
        assert_eq!(
            session.with_terminal(|t| (t.rows(), t.cols())),
            initial_size,
            "hovering a file must not resize the terminal grid"
        );

        // macOS often sends `Focused(true)` immediately after `DroppedFile` before the next frame.
        app.send_window_event(WindowEvent::DroppedFile(PathBuf::from("/tmp/hello world.txt")));
        app.send_window_event(WindowEvent::Focused(true));
        app.render_frame();

        assert_eq!(*dropped.borrow(), vec![PathBuf::from("/tmp/hello world.txt")]);
    }

    #[test]
    fn open_settings_command_toggles_settings_modal_in_headless_app() {
        let (session, _) = TerminalSession::for_test_capture(24, 80);
        let mut shell = SalttyShell::new(24, 80);
        shell.initial_tab = Some((session, "~".to_string()));

        let mut app = AimerApp::start_headless(shell);
        app.render_frame();

        // First CmdOrCtrl+, opens the settings modal; second dismisses it cleanly.
        dispatch_shell_command(ShellCommand::OpenSettings);
        app.render_frame();
        dispatch_shell_command(ShellCommand::OpenSettings);
        app.render_frame();
    }

    #[cfg(not(target_vendor = "apple"))]
    #[test]
    fn ctrl_shortcuts_reach_saltty_shell_while_terminal_view_is_focused() {
        use aimer::events::element::{ElementEvent, KeyAction, Modifiers, NamedKey};
        use aimer::quiver::aimer_app::AimerNativePlatformEvent;

        let (session, captured) = TerminalSession::for_test_capture(24, 80);
        let mut shell = SalttyShell::new(24, 80);
        shell.initial_tab = Some((Arc::clone(&session), "tab-one".to_string()));

        let mut app = AimerApp::start_headless(shell);
        app.render_frame();
        app.render_frame();

        fn send_key<W: Widget + 'static>(
            app: &mut aimer::quiver::HeadlessAimerApp<W>,
            key: NamedKey,
            modifiers: Modifiers,
        ) {
            app.send_user_event(AimerNativePlatformEvent::NativeInput {
                event: ElementEvent::KeyInput {
                    key,
                    action: KeyAction::Pressed,
                    modifiers,
                },
                modifiers,
            });
            app.render_frame();
            app.render_frame();
        }

        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        let ctrl_shift = Modifiers {
            ctrl: true,
            shift: true,
            ..Modifiers::default()
        };

        // Plain terminal control keys must keep reaching the PTY.
        send_key(&mut app, NamedKey::Other("c".to_string()), ctrl);
        send_key(&mut app, NamedKey::Other("d".to_string()), ctrl);
        assert_eq!(
            std::mem::take(&mut *captured.lock().expect("capture lock")),
            b"\x03\x04",
            "Ctrl+C and Ctrl+D must still be forwarded to the PTY"
        );

        // Ctrl+Shift+T must open a second tab and NOT leak ^T (\x14) to the first tab's PTY.
        send_key(&mut app, NamedKey::Other("t".to_string()), ctrl_shift);
        assert!(
            captured.lock().expect("capture lock").is_empty(),
            "Ctrl+Shift+T must not leak bytes to the PTY"
        );
        let titles_after_new = LAST_MENU_TABS.with(|slot| slot.borrow().clone());
        assert_eq!(
            titles_after_new.len(),
            2,
            "Ctrl+Shift+T should open a second tab, got {titles_after_new:?}"
        );

        // Ctrl+Shift+Left must switch back to tab 1 so typing goes to tab 1's captured PTY.
        send_key(&mut app, NamedKey::ArrowLeft, ctrl_shift);
        send_key(&mut app, NamedKey::Other("l".to_string()), ctrl);
        assert_eq!(
            std::mem::take(&mut *captured.lock().expect("capture lock")),
            b"\x0c",
            "Ctrl+Shift+Left should focus tab 1 so Ctrl+L reaches tab 1's PTY"
        );

        // Ctrl+Shift+Right switches back to tab 2; Ctrl+1 returns to tab 1.
        send_key(&mut app, NamedKey::ArrowRight, ctrl_shift);
        send_key(&mut app, NamedKey::Other("1".to_string()), ctrl);
        send_key(&mut app, NamedKey::Other("a".to_string()), ctrl);
        assert_eq!(
            std::mem::take(&mut *captured.lock().expect("capture lock")),
            b"\x01",
            "Ctrl+1 should select tab 1 so Ctrl+A reaches tab 1's PTY"
        );

        // Ctrl+Shift+W on tab 2 closes it without leaking ^W.
        send_key(&mut app, NamedKey::Other("2".to_string()), ctrl);
        send_key(&mut app, NamedKey::Other("w".to_string()), ctrl_shift);
        let titles_after_close = LAST_MENU_TABS.with(|slot| slot.borrow().clone());
        assert_eq!(
            titles_after_close.len(),
            1,
            "Ctrl+Shift+W should close the second tab, got {titles_after_close:?}"
        );

        // Ctrl+F opens search and Escape closes it without leaking bytes to the PTY.
        send_key(&mut app, NamedKey::Other("f".to_string()), ctrl);
        send_key(&mut app, NamedKey::Escape, Modifiers::default());
        assert!(
            captured.lock().expect("capture lock").is_empty(),
            "Ctrl+F and Escape while searching must not leak bytes to the PTY"
        );

        // Ctrl+, opens settings and a second Ctrl+, dismisses it without leaking bytes.
        send_key(&mut app, NamedKey::Other(",".to_string()), ctrl);
        send_key(&mut app, NamedKey::Other(",".to_string()), ctrl);
        assert!(
            captured.lock().expect("capture lock").is_empty(),
            "Ctrl+, toggling settings must not leak bytes to the PTY"
        );

        // Ctrl+=, Ctrl+Shift+=, Ctrl+-, Ctrl+0 trigger zoom without leaking bytes.
        send_key(&mut app, NamedKey::Other("=".to_string()), ctrl);
        send_key(&mut app, NamedKey::Other("=".to_string()), ctrl_shift);
        send_key(&mut app, NamedKey::Other("-".to_string()), ctrl);
        send_key(&mut app, NamedKey::Other("0".to_string()), ctrl);
        assert!(
            captured.lock().expect("capture lock").is_empty(),
            "Zoom shortcuts must not leak bytes to the PTY"
        );
    }

    #[test]
    fn tab_title_store_refreshes_cwd_titles_when_toggling_unix_paths() {
        let (session, _) = TerminalSession::for_test_capture(10, 40);
        session.with_terminal_mut(|t| t.feed(b"\x1b]9;9;D:\\Work\\saltty\\\x07"));

        let mut store = TabTitleStore {
            entries: vec![TabTitleEntry {
                id: 1,
                title: "~".to_string(),
                session,
                synced_title_version: 0,
                synced_signal_version: 0,
                closing: false,
                attention: false,
                progress: None,
            }],
            maximized: false,
            unix_paths: false,
        };

        assert!(store.sync_titles());
        assert_eq!(store.title_for(1), Some("D:\\Work\\saltty"));

        assert!(store.set_unix_paths(true));
        assert_eq!(store.title_for(1), Some("D:/Work/saltty"));

        assert!(store.set_unix_paths(false));
        assert_eq!(store.title_for(1), Some("D:\\Work\\saltty"));
    }

    #[test]
    fn os_close_request_shows_confirmation_dialog_instead_of_closing_immediately() {
        use aimer::quiver::windows::host::{Request, WindowCommand, drain};
        use aimer::quiver::winit::dpi::PhysicalPosition;
        use aimer::quiver::winit::event::{DeviceId, ElementState, MouseButton, WindowEvent};

        const CLOSE_WINDOW_BUTTON: (f64, f64) = (642.0, 447.0);

        let (session, _) = TerminalSession::for_test_capture(24, 80);
        let mut shell = SalttyShell::new(24, 80);
        shell.initial_tab = Some((session, "~".to_string()));
        let mut app = AimerApp::start_headless(shell);
        app.render_frame();
        drain();

        // Sending an OS CloseRequested (Alt+F4 / taskbar Close) must hold the window open
        // and present CloseConfirmModal rather than exiting or dispatching WindowCommand::Close.
        app.send_window_event(WindowEvent::CloseRequested);
        assert!(
            !app.is_exit_requested(),
            "CloseRequested must be held back while SalttyShell is subscribed"
        );
        app.render_frame();
        app.render_frame();
        assert_eq!(
            drain()
                .into_iter()
                .filter(|r| matches!(r, Request::Command(_, WindowCommand::Close)))
                .count(),
            0
        );

        // Confirming "Close Window" dispatches WindowCommand::Close.
        let device_id = DeviceId::dummy();
        app.send_window_event(WindowEvent::CursorMoved {
            device_id,
            position: PhysicalPosition::new(CLOSE_WINDOW_BUTTON.0, CLOSE_WINDOW_BUTTON.1),
        });
        for state in [ElementState::Pressed, ElementState::Released] {
            app.send_window_event(WindowEvent::MouseInput {
                device_id,
                state,
                button: MouseButton::Left,
            });
        }
        app.render_frame();
        app.render_frame();
        assert_eq!(
            drain()
                .into_iter()
                .filter(|r| matches!(r, Request::Command(_, WindowCommand::Close)))
                .count(),
            1
        );
    }
}
