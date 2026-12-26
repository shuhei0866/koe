mod chatgpt_settings;
pub mod history_page;
pub mod indicator;
mod model_settings;
pub mod settings_window;
pub mod tray;

use std::cell::Cell;
use std::rc::Rc;

use gtk4::prelude::*;

/// Launch the GTK4 settings window.
pub fn run_settings() {
    run(false);
}

/// Open the settings window because Koe cannot start without a speech model.
/// Returns true when the user asked to start Koe.
pub fn run_setup() -> bool {
    run(true)
}

/// Whether a window can be shown (not over SSH or in a bare systemd session).
pub fn has_display() -> bool {
    ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

fn run(setup: bool) -> bool {
    let app = libadwaita::Application::builder()
        .application_id("com.github.koe.settings")
        .build();
    let start_requested = Rc::new(Cell::new(false));

    let start = start_requested.clone();
    app.connect_activate(move |app| {
        // A second launch activates this process instead of opening its own window.
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        settings_window::build(app, setup.then(|| start.clone()));
    });

    app.run_with_args::<&str>(&[]);
    start_requested.get()
}
