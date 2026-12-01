//! The theme: GPUI Kit's light or dark, chosen in View → Theme and kept in the user's
//! settings ([`crate::settings`]).
//!
//! Every panel follows GPUI Kit's theme: the panels and the table through its colour
//! tokens, the node canvas through `ui-graph`'s matching palette, the 3D view's
//! background through `Msg::SetLook` (the viewport panel sends it when the theme's
//! background changes). `Theme::change` refreshes every window, so nothing else needs
//! telling.

use gpui_kit::App;
use gpui_kit::Window;
use gpui_kit::component::{Theme as KitTheme, ThemeMode};

use crate::settings::{Settings, Theme};

/// Make `theme` GPUI Kit's. `System` reads the window's appearance (the app's when
/// there is no window yet).
pub fn apply(theme: Theme, window: Option<&mut Window>, cx: &mut App) {
    match theme {
        Theme::Dark => KitTheme::change(ThemeMode::Dark, window, cx),
        Theme::Light => KitTheme::change(ThemeMode::Light, window, cx),
        Theme::System => KitTheme::sync_system_appearance(window, cx),
    }
}

/// The user's settings and where they came from. The self-test uses neither: it
/// runs on the defaults and never writes the user's file.
pub fn load(self_test: bool) -> (Settings, Option<std::path::PathBuf>) {
    if self_test {
        return (Settings::default(), None);
    }
    let Some(path) = Settings::path() else {
        eprintln!("mold-app: warning: no settings directory; settings will not be kept");
        return (Settings::default(), None);
    };
    let (settings, warning) = Settings::load(&path);
    if let Some(warning) = warning {
        eprintln!("mold-app: warning: {warning}");
    }
    (settings, Some(path))
}
