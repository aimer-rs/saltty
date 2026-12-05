//! Aimer widgets for rendering and embedding Saltty.

pub mod app_shell;
pub mod close_confirm_modal;
pub(crate) mod notifications;
pub mod palette;
pub mod search_bar;
pub mod tab_bar;
pub mod terminal_view;

pub use app_shell::SalttyShell;
pub use close_confirm_modal::CloseConfirmModal;
pub use palette::TerminalTheme;
pub use search_bar::SearchBar;
pub use tab_bar::{TabBar, TabBarItem};
pub use terminal_view::TerminalView;
