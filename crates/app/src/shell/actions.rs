//! The app's actions, their key bindings and the menu bar.
//!
//! Undo, redo and delete are bound by the node canvas itself while it has focus
//! (`ui-graph`), so they are menu items here without a global binding: binding them
//! twice would apply them twice.

use gpui_kit::component::GlobalState;
use gpui_kit::*;

use crate::settings::Theme;

actions!(
    mold,
    [
        NewRecipe,
        OpenRecipe,
        SaveRecipe,
        SaveRecipeAs,
        Quit,
        Undo,
        Redo,
        DeleteSelection,
        FitView,
        RunGraph,
        CancelRun,
        ThemeDark,
        ThemeLight,
        ThemeSystem,
    ]
);

/// Key bindings and the menu bar, once per app.
pub fn install(cx: &mut App, theme: Theme) {
    cx.bind_keys([
        KeyBinding::new("ctrl-n", NewRecipe, None),
        KeyBinding::new("ctrl-o", OpenRecipe, None),
        KeyBinding::new("ctrl-s", SaveRecipe, None),
        KeyBinding::new("ctrl-shift-s", SaveRecipeAs, None),
        KeyBinding::new("ctrl-q", Quit, None),
        KeyBinding::new("f5", RunGraph, None),
        KeyBinding::new("shift-f5", CancelRun, None),
    ]);
    set_menus(theme, cx);
}

/// (Re)build the menu bar, with a check on the current `theme`.
pub fn set_menus(theme: Theme, cx: &mut App) {
    // GPUI Kit's in-window menu bar (Windows has no app-level menu bar) reads the
    // menus from its global state; the platform gets its own copy.
    GlobalState::global_mut(cx).set_app_menus(menus(theme).into_iter().map(Menu::owned).collect());
    cx.set_menus(menus(theme));
}

fn menus(theme: Theme) -> Vec<Menu> {
    vec![
        Menu::new("File").items([
            MenuItem::action("New recipe", NewRecipe),
            MenuItem::action("Open recipe…", OpenRecipe),
            MenuItem::separator(),
            MenuItem::action("Save", SaveRecipe),
            MenuItem::action("Save as…", SaveRecipeAs),
            MenuItem::separator(),
            MenuItem::action("Quit", Quit),
        ]),
        Menu::new("Edit").items([
            MenuItem::action("Undo  (Ctrl+Z on the canvas)", Undo),
            MenuItem::action("Redo  (Ctrl+Y on the canvas)", Redo),
            MenuItem::separator(),
            MenuItem::action("Delete selected nodes", DeleteSelection),
        ]),
        Menu::new("Graph").items([
            MenuItem::action("Run", RunGraph),
            MenuItem::action("Cancel run", CancelRun),
        ]),
        Menu::new("View").items([
            MenuItem::action("Fit 3D view", FitView),
            MenuItem::separator(),
            MenuItem::submenu(
                Menu::new("Theme").items([
                    MenuItem::action(Theme::Dark.label(), ThemeDark).checked(theme == Theme::Dark),
                    MenuItem::action(Theme::Light.label(), ThemeLight)
                        .checked(theme == Theme::Light),
                    MenuItem::action(Theme::System.label(), ThemeSystem)
                        .checked(theme == Theme::System),
                ]),
            ),
        ]),
    ]
}
