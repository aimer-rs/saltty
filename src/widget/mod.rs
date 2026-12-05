//! Aimer widgets for rendering and embedding Saltty.

pub mod app_shell;
pub mod close_confirm_modal;
pub(crate) mod notifications;
pub mod palette;
pub mod scroll;
pub mod search_bar;
pub mod settings_modal;
pub mod tab_bar;
pub mod terminal_view;
pub(crate) mod tui_scroll;
pub(crate) mod tui_shift;

pub use app_shell::SalttyShell;
pub use close_confirm_modal::CloseConfirmModal;
pub use palette::TerminalTheme;
pub use scroll::{ScrollMode, ScrollSettings};
pub use search_bar::SearchBar;
pub use settings_modal::SettingsModal;
pub use tab_bar::{TabBar, TabBarItem};
pub use terminal_view::TerminalView;
