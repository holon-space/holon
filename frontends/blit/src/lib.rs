//! @c4 container
//! @c4 layer UI
//! Pattern: MVVM View
//!
//! blit terminal and desktop frontend — the MVVM **View** layer; its render
//! functions build blit widgets from holon-frontend's `ReactiveViewModel`.
//! It runs beside the holon-tui terminal frontend and reuses that crate's
//! renderer-free modules (DI, geometry, keybindings, hang-up, stderr).
#![recursion_limit = "256"]

pub mod app_main;
pub mod boot_tty;
#[cfg(feature = "desktop")]
pub mod desktop;
pub mod gfx;
pub mod input_pump;
pub mod keyboard;
pub mod kitty_keys;
pub mod render;
pub mod shell;
pub mod user_driver;

#[cfg(test)]
mod keyboard_pbt;
#[cfg(test)]
mod kindle_theme_rules;

/// Return the set of widget names this frontend supports.
pub fn render_supported_widgets() -> std::collections::HashSet<String> {
    render::supported_widget_names()
        .iter()
        .map(|s| s.to_string())
        .collect()
}
