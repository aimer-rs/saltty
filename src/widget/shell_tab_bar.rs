//! The shell's tab bar: the live titles of every tab, selected or not, and the
//! delivery of what their programs signal.

use std::cell::{Cell as StdCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use aimer::animation::{AnimatedPaint, AnimationController};
use aimer::decoration::{BorderSlice, BorderStyle, BoxBorder, BoxDecoration};
use aimer::provider::{ProviderContext, ProviderHandle};
use aimer::style::*;
use aimer::time::Instant;
use aimer::*;

use crate::pty::TerminalSession;
use crate::terminal::{Progress, TerminalSignal};

use super::notifications::{NotificationTarget, shared_notifier};
use super::palette::TerminalTheme;
use super::tab_badge::TabBadge;
use super::tab_bar::{TabBar, TabBarItem, tab_bar_entrance_presentation, tab_pulse_presentation};
use super::tab_signals::SignalTab;
#[cfg(target_os = "windows")]
use super::window_controls::WindowCaptionButtons;

#[derive(Clone)]
pub(super) struct TabTitleEntry {
    pub(super) id: u64,
    pub(super) title: String,
    pub(super) session: Arc<TerminalSession>,
    pub(super) synced_title_version: u64,
    pub(super) synced_signal_version: u64,
    pub(super) closing: bool,
    /// Something happened here that the user has not looked at.
    pub(super) attention: bool,
    pub(super) progress: Option<Progress>,
}

/// What one tab's program signalled since the last look.
struct Drained {
    tab_id: u64,
    title: String,
    session: Arc<TerminalSession>,
    signals: Vec<TerminalSignal>,
    attention: bool,
}

/// Window-scoped provider state storing live titles and notification sync state for all tabs
/// (selected and background).
///
/// Updating this store rebuilds only the subscribed [`ShellTabBar`] and notifies the native menu
/// observer without rebuilding `SalttyShell` or the active `TerminalView`.
#[derive(Clone, Default)]
pub(super) struct TabTitleStore {
    pub(super) entries: Vec<TabTitleEntry>,
    pub(super) maximized: bool,
    pub(super) unix_paths: bool,
}

impl TabTitleStore {
    pub(super) fn title_for(&self, tab_id: u64) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.id == tab_id)
            .map(|e| e.title.as_str())
    }

    /// Lock-free check for whether any open tab has a newer OSC title or pending notification.
    pub(super) fn has_pending_updates(&self) -> bool {
        self.entries.iter().any(|e| {
            !e.closing
                && (e.session.title_version() != e.synced_title_version
                    || e.session.signal_version() != e.synced_signal_version)
        })
    }

    /// Synchronizes cached titles from every open tab's terminal session.
    pub(super) fn sync_titles(&mut self) -> bool {
        let mut changed = false;
        let unix_paths = self.unix_paths;
        for entry in &mut self.entries {
            if entry.closing {
                continue;
            }
            let ver = entry.session.title_version();
            if ver != entry.synced_title_version {
                let title = entry
                    .session
                    .with_terminal(|t| t.tab_title_with_unix_paths(unix_paths));
                entry.synced_title_version = ver;
                if entry.title != title {
                    entry.title = title;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Updates Unix-style path rendering and immediately refreshes every open tab's cached title.
    pub(super) fn set_unix_paths(&mut self, unix_paths: bool) -> bool {
        if self.unix_paths == unix_paths {
            return false;
        }
        self.unix_paths = unix_paths;
        let mut changed = false;
        for entry in &mut self.entries {
            if entry.closing {
                continue;
            }
            let ver = entry.session.title_version();
            if ver > 0 {
                let title = entry
                    .session
                    .with_terminal(|t| t.tab_title_with_unix_paths(unix_paths));
                entry.synced_title_version = ver;
                if entry.title != title {
                    entry.title = title;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Drains what any open tab (active or background) signalled, and reads the
    /// progress it reports.
    fn drain_signals(&mut self) -> Vec<Drained> {
        let mut out = Vec::new();
        for entry in &mut self.entries {
            if entry.closing {
                continue;
            }
            let ver = entry.session.signal_version();
            if ver != entry.synced_signal_version {
                entry.synced_signal_version = ver;
                entry.progress = entry.session.with_terminal(|t| t.progress());
                let signals = entry.session.take_signals();
                if !signals.is_empty() {
                    out.push(Drained {
                        tab_id: entry.id,
                        title: entry.title.clone(),
                        session: Arc::clone(&entry.session),
                        signals,
                        attention: entry.attention,
                    });
                }
            }
        }
        out
    }

    fn badge_for(&self, tab_id: u64) -> TabBadge {
        self.entries
            .iter()
            .find(|e| e.id == tab_id)
            .map(|e| TabBadge { attention: e.attention, progress: e.progress })
            .unwrap_or_default()
    }

    fn has_attention(&self, tab_id: u64) -> bool {
        self.entries.iter().any(|e| e.id == tab_id && e.attention)
    }

    fn set_attention(&mut self, tab_id: u64, attention: bool) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == tab_id) {
            entry.attention = attention;
        }
    }

    pub(super) fn open_titles(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|e| !e.closing)
            .take(9)
            .map(|e| e.title.clone())
            .collect()
    }
}

/// Stateless consumer widget that watches [`TabTitleStore`] so background tab title updates
/// rebuild only the tab bar rather than the entire shell and active terminal viewport.
#[derive(Clone, StatelessWidget)]
pub(super) struct ShellTabBar {
    pub(super) window_id: Rc<StdCell<Option<WindowId>>>,
    pub(super) items: Vec<TabBarItem>,
    pub(super) theme: TerminalTheme,
    pub(super) bar_entrance_controller: AnimationController,
    pub(super) pulse_controller: AnimationController,
    pub(super) pulse_tab_id: Rc<StdCell<Option<u64>>>,
    pub(super) tab_layout_rects: Rc<RefCell<Vec<(u64, f32, f32)>>>,
    pub(super) on_select: Rc<dyn Fn(u64)>,
    pub(super) on_notification_select: Rc<dyn Fn(u64)>,
    pub(super) on_reorder: Rc<dyn Fn(usize, usize)>,
    pub(super) on_close_finished: Rc<dyn Fn(u64)>,
    #[cfg(target_os = "windows")]
    pub(super) on_close_window: Rc<dyn Fn()>,
}

impl ShellTabBar {
    fn build(&self, ctx: &BuildContext) -> impl Widget {
        let store = ctx.watch::<TabTitleStore>();
        let handle = ProviderHandle::<TabTitleStore>::of(ctx);
        let notifier = shared_notifier();
        let items: Vec<TabBarItem> = self
            .items
            .iter()
            .cloned()
            .map(|mut item| {
                if let Some(title) = store.title_for(item.id) {
                    item.title = title.to_string();
                }
                item
            })
            .collect();
        let badges: Vec<(u64, TabBadge)> = items
            .iter()
            .map(|item| (item.id, store.badge_for(item.id)))
            .collect();
        let active_id = items.iter().find(|item| item.active).map(|item| item.id);

        let on_select = Rc::clone(&self.on_select);
        let on_notification_select = Rc::clone(&self.on_notification_select);
        let on_reorder = Rc::clone(&self.on_reorder);
        let on_close_finished = Rc::clone(&self.on_close_finished);
        let window_id = Rc::clone(&self.window_id);
        let needs_handle = handle.clone();
        let needs_window = Rc::clone(&self.window_id);
        let update_handle = handle;
        let needs_notifier = Rc::clone(&notifier);
        let update_notifier = notifier;

        let tab_bar = TabBar::new(
            items,
            move |tab_id| on_select(tab_id),
            move |from, to| on_reorder(from, to),
            move |tab_id| on_close_finished(tab_id),
        )
        .theme(self.theme.clone())
        .layout_rects(Rc::clone(&self.tab_layout_rects))
        .badges(badges)
        .needs_update(move || {
            let store = needs_handle.read();
            let desk = needs_notifier.borrow();
            let window = needs_window.get().unwrap_or(WindowId::MAIN);
            store.has_pending_updates()
                || store.maximized != window.is_maximized()
                || desk.has_pending_clicks()
                || (desk.has_expired(Instant::now()))
                || (window.is_focused() && active_id.is_some_and(|id| store.has_attention(id)))
        })
        .on_update(move || {
            let current_window = window_id.get().unwrap_or(WindowId::MAIN);
            // Watched: the selected tab of the window that has the keyboard.
            let watched_id = active_id.filter(|_| current_window.is_focused());
            let target = |tab_id| NotificationTarget { window_id: current_window, tab_id };

            let now_maximized = current_window.is_maximized();
            if update_handle.read().maximized != now_maximized {
                update_handle.update(|store| {
                    store.maximized = now_maximized;
                });
            }

            if update_handle.read().has_pending_updates() {
                let mut drained = Vec::new();
                update_handle.update(|store| {
                    store.sync_titles();
                    drained = store.drain_signals();
                });
                let mut changed = Vec::new();
                for tab in drained {
                    let mut attention = tab.attention;
                    SignalTab { target: target(tab.tab_id), title: &tab.title, session: &tab.session }
                        .apply(
                            &mut update_notifier.borrow_mut(),
                            tab.signals,
                            watched_id == Some(tab.tab_id),
                            &mut attention,
                        );
                    if attention != tab.attention {
                        changed.push((tab.tab_id, attention));
                    }
                }
                if !changed.is_empty() {
                    update_handle.update(|store| {
                        for (tab_id, attention) in changed {
                            store.set_attention(tab_id, attention);
                        }
                    });
                }
            }

            // Looking at a tab answers whatever it wanted.
            if let Some(seen) = watched_id.filter(|id| update_handle.read().has_attention(*id)) {
                update_handle.update(|store| store.set_attention(seen, false));
                update_notifier.borrow_mut().close_alert(target(seen));
                current_window.request_attention(None);
            }

            let now = Instant::now();
            if update_notifier.borrow().has_expired(now) {
                update_notifier.borrow_mut().expire(now);
            }
            if update_notifier.borrow().has_pending_clicks() {
                let clicked = update_notifier
                    .borrow_mut()
                    .claim_clicked_tab_for(current_window);
                if let Some(tab_id) = clicked {
                    on_notification_select(tab_id);
                }
            }
        });

        let animated_bar = AnimatedPaint::new(self.bar_entrance_controller.clone(), tab_bar)
            .effect(tab_bar_entrance_presentation);

        let pulse_pill = Container::new()
            .width(120)
            .height(24)
            .decoration(
                BoxDecoration::new()
                    .background_color(Color::Rgba(244, 114, 182, 85))
                    .border_radius(BorderRadius::all(12.px()))
                    .border(BoxBorder::all(
                        BorderSlice::new()
                            .stroke(2.px())
                            .color(Color::Rgba(244, 114, 182, 255))
                            .style(BorderStyle::Solid),
                    )),
            )
            .child(ZeroSizedBox);

        let pulse_tab = Rc::clone(&self.pulse_tab_id);
        let layout_rects = Rc::clone(&self.tab_layout_rects);
        let animated_pulse = AnimatedPaint::new(self.pulse_controller.clone(), pulse_pill)
            .inert()
            .geometry_effect(move |progress, child_size, _| {
                let tab_rect = pulse_tab.get().and_then(|id| {
                    layout_rects
                        .borrow()
                        .iter()
                        .find(|(tid, _, _)| *tid == id)
                        .map(|&(_, x, w)| (x, w))
                });
                tab_pulse_presentation(progress, tab_rect, child_size)
            });

        #[cfg(target_os = "windows")]
        let on_close_window = Rc::clone(&self.on_close_window);
        #[cfg(target_os = "windows")]
        let stack_children = [
            animated_bar.boxed(),
            animated_pulse.boxed(),
            Positioned::new()
                .top(0.0)
                .right(0.0)
                .child(
                    WindowCaptionButtons::new(Rc::clone(&self.window_id))
                        .on_close(move || on_close_window()),
                )
                .boxed(),
        ];
        #[cfg(not(target_os = "windows"))]
        let stack_children = [animated_bar.boxed(), animated_pulse.boxed()];

        SizedBox::new()
            .height(40.0)
            .child(Stack::new().children(stack_children))
    }
}
