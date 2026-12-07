//! Embeddable terminal emulator library built with the Aimer framework.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
pub mod fonts;
pub mod pty;
pub mod settings;
pub mod terminal;
pub mod widget;




use aimer::native::macos_windowing::MacosWindowing;
use aimer::*;

use crate::widget::SalttyShell;


const DEFAULT_ROWS: usize = 25;
const DEFAULT_COLS: usize = 100;
const DEFAULT_WINDOW_WIDTH: u32 = 890;
const DEFAULT_WINDOW_HEIGHT: u32 = 508;

// Entry point for standalone Saltty.
#[cfg(not(feature = "lib"))]
#[aimer::main]
fn main() {
    fonts::register();
    widget::app_shell::install_menu(&["~"]);

    AimerApp::new()
        .window(
            WindowAttr::new()
                .title("Saltty")
                .inner_size(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT)
                .extend_into_titlebar(cfg!(target_os = "windows"))
                .titlebar_drag_height(40.0),
        )
        .setup(|| {
            MacosWindowing::new()
                .titlebar_transparent(true)
                .fullscreen_titlebar_transparent(true)
                .title_hidden(true)
                .fullsize_content_view(true)
                .traffic_light_position(14.0, 14.0)
                .titlebar_drag_height(120.0)
                .has_shadow(true)
                .accepts_first_mouse(true)
                .install();
        })
        .child(SalttyShell::new(DEFAULT_ROWS, DEFAULT_COLS))
        .run();
}
