//! Bundled terminal fonts declared under `[fonts]` in `Aimer.toml`.

use aimer::{BundleFont, FontFamily, FontStyle, FontWeight};

/// Typed handles for the entries under `[fonts]` in `Aimer.toml`.
#[aimer::assets]
struct Assets;

const TERMINAL_FONT: &str = "FiraCode Nerd Font Mono";

fn faces() -> [BundleFont; 2] {
    [
        Assets::MONO_FONT
            .family(TERMINAL_FONT)
            .weight(FontWeight::Normal)
            .style(FontStyle::Normal),
        Assets::MONO_FONT_BOLD
            .family(TERMINAL_FONT)
            .weight(FontWeight::Bold)
            .style(FontStyle::Normal),
    ]
}

/// Registers Saltty's bundled FiraCode Nerd Font Mono faces.
///
/// Safe to call more than once; subsequent calls are no-ops once registered.
pub fn register() {
    for face in faces() {
        if let Err(error) = face.register() {
            aimer::console::warn!(
                "Could not register {TERMINAL_FONT} ({}): {error:?}",
                face.path()
            );
        }
    }
}

/// Returns the registered FiraCode Nerd Font Mono family, or the generic monospace fallback.
pub fn terminal_family() -> FontFamily {
    aimer::FontRegistry::family(TERMINAL_FONT).unwrap_or(FontFamily::MONOSPACE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aimer::FontRegistry;

    #[test]
    fn registers_firacode_regular_and_bold_faces() {
        register();
        // Calling register again must be idempotent.
        register();

        let family = terminal_family();
        assert_eq!(FontRegistry::family(TERMINAL_FONT), Some(family));

        let regular = FontRegistry::resolve(family, FontWeight::Normal, FontStyle::Normal)
            .expect("regular FiraCode face should be registered");
        let bold = FontRegistry::resolve(family, FontWeight::Bold, FontStyle::Normal)
            .expect("bold FiraCode face should be registered");
        assert_ne!(
            regular.face_id, bold.face_id,
            "bold should resolve to its own static weight face"
        );
    }
}
