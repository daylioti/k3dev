//! Desktop app: a GPUI window over the same cluster logic as the TUI.
//!
//! GPUI owns the main thread and its own executor; a tokio runtime (created by
//! `main`, shared with the rest of the binary) runs everything that talks to
//! Docker or the Kubernetes API.

mod app;
mod backend;
mod launcher;
mod recordings;
mod service_map;
mod ui;

use std::io::IsTerminal;
use std::path::Path;

use anyhow::Result;
use gpui::{
    px, size, App, AppContext, Application, Bounds, KeyBinding, Menu, MenuItem, TitlebarOptions,
    WindowBounds, WindowOptions,
};

use app::Workspace;
use ui::{Dismiss, FocusFilter, Quit, Refresh, SelectNext, SelectPrev, Shell};

pub use launcher::{install as install_launcher, uninstall as uninstall_launcher};

/// Window class / app id; the launcher entry's `StartupWMClass` matches it so
/// the window groups under that entry in docks and task switchers.
const APP_ID: &str = "k3dev";

/// True when k3dev was started with no terminal attached (an app launcher,
/// a file manager, the Dock) but inside a graphical session, so a bare
/// `k3dev` should open the window rather than fail to set up the TUI.
pub fn started_outside_terminal() -> bool {
    !std::io::stdin().is_terminal() && !std::io::stdout().is_terminal() && has_display()
}

fn has_display() -> bool {
    if cfg!(target_os = "macos") {
        return true;
    }
    ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()))
}

/// Open the desktop window and block until it is closed.
pub fn run(runtime: tokio::runtime::Handle, config: Option<&Path>) -> Result<()> {
    anyhow::ensure!(
        has_display(),
        "No graphical session (neither WAYLAND_DISPLAY nor DISPLAY is set). \
         Run `k3dev` without arguments for the terminal UI."
    );

    // GUI launches (app launcher, Dock) start with a minimal PATH; the cluster
    // code shells out to docker/kubectl, so add the usual install locations.
    extend_path();

    let loaded = backend::load_config(config);

    Application::new().run(move |cx: &mut App| {
        ui::theme::init_fonts(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-q", Quit, None),
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("ctrl-r", Refresh, Some("Workspace")),
            KeyBinding::new("cmd-r", Refresh, Some("Workspace")),
            KeyBinding::new("f5", Refresh, Some("Workspace")),
            KeyBinding::new("escape", Dismiss, Some("Workspace")),
            KeyBinding::new("down", SelectNext, Some("Workspace")),
            KeyBinding::new("up", SelectPrev, Some("Workspace")),
            KeyBinding::new("ctrl-f", FocusFilter, Some("Workspace")),
            KeyBinding::new("cmd-f", FocusFilter, Some("Workspace")),
        ]);
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        cx.set_menus(vec![Menu {
            name: "k3dev".into(),
            items: vec![
                MenuItem::action("Refresh", Refresh),
                MenuItem::separator(),
                MenuItem::action("Quit", Quit),
            ],
        }]);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("k3dev".into()),
                    ..Default::default()
                }),
                app_id: Some(APP_ID.into()),
                window_min_size: Some(size(px(820.), px(520.))),
                ..Default::default()
            },
            |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(runtime, loaded, window, cx));
                cx.new(|cx| Shell::new(workspace, window, cx))
            },
        );
        if let Err(e) = opened {
            eprintln!("Failed to open window: {:#}", e);
            cx.quit();
            return;
        }
        cx.activate(true);
    });

    Ok(())
}

fn extend_path() {
    let candidates: &[&str] = if cfg!(target_os = "macos") {
        &["/opt/homebrew/bin", "/usr/local/bin"]
    } else {
        &["/usr/local/bin"]
    };
    let current = std::env::var("PATH").unwrap_or_default();
    let mut parts: Vec<String> = current
        .split(':')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    let mut changed = false;
    for dir in candidates {
        if Path::new(dir).is_dir() && !parts.iter().any(|p| p == dir) {
            parts.insert(0, dir.to_string());
            changed = true;
        }
    }
    if changed {
        std::env::set_var("PATH", parts.join(":"));
    }
}
