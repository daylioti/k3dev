//! Desktop app: a GPUI window over the same cluster logic as the TUI.
//!
//! GPUI owns the main thread and its own executor; a tokio runtime (created by
//! `main`, shared with the rest of the binary) runs everything that talks to
//! Docker or the Kubernetes API.

mod app;
mod backend;
mod icon;
mod instance;
mod launcher;
mod recordings;
mod service_map;
mod shell_env;
mod tray;
mod ui;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Result;
use gpui::{
    px, size, App, AppContext, Application, Bounds, Entity, KeyBinding, Menu, MenuItem,
    TitlebarOptions, WindowBounds, WindowOptions,
};
use tokio::sync::mpsc;

use crate::config::{InfrastructureConfig, LoggingConfig};
use crate::ui::components::ClusterAction;
use app::{NeedsWindow, Workspace};
use instance::{Launch, Request};
use tray::{Tray, TrayEvent};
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

/// Open the desktop window and block until the app quits: from its tray icon
/// or with the Quit key, or by closing the window where there is no tray. If
/// the app already runs for this config, bring its window up and return.
pub fn run(runtime: tokio::runtime::Handle, config: Option<&Path>) -> Result<()> {
    anyhow::ensure!(
        has_display(),
        "No graphical session (neither WAYLAND_DISPLAY nor DISPLAY is set). \
         Run `k3dev` without arguments for the terminal UI."
    );

    // A launcher (app menu, Dock, autostart) hands over the session's
    // environment, without what the shell rc files export; hooks and commands
    // expect it as under the TUI. From a terminal it is already there.
    let shell_env = if std::io::stdin().is_terminal() {
        Ok(())
    } else {
        shell_env::import()
    };
    // GUI launches (app launcher, Dock) start with a minimal PATH; the cluster
    // code shells out to docker/kubectl, so add the usual install locations.
    extend_path();

    let loaded = backend::load_config(config).inspect_err(|e| {
        // A launcher shows nobody what is printed. Where to log is part of the
        // config that did not load, so this goes to the default log file.
        let cluster = InfrastructureConfig::default().cluster_name;
        let _ = crate::logging::init_logging(&LoggingConfig::default(), &cluster);
        tracing::error!("Failed to open the desktop app: {:#}", e);
    })?;
    let request = Request::new(loaded.path.as_deref().map(absolute));
    let (tx, mut launches) = mpsc::unbounded_channel();
    match instance::claim(&request) {
        // From here on, so that a start made while this one is still opening
        // its window gets an answer
        Ok(Launch::First(instance)) => instance.listen(tx),
        Ok(Launch::Raised) => {
            println!("k3dev is already running: opened its window.");
            return Ok(());
        }
        Err(e) => {
            tracing::warn!("Can't tell whether k3dev is already running: {:#}", e);
        }
    }

    let app = Application::new();
    let reopened = Rc::new(std::cell::OnceCell::<Entity<Workspace>>::new());
    let workspace_slot = Rc::clone(&reopened);
    // macOS: the Dock icon, or the app started again
    app.on_reopen(move |cx| {
        if let Some(workspace) = reopened.get() {
            show_window(workspace, None, cx);
        }
    });
    app.run(move |cx: &mut App| {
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

        let workspace = cx.new(|cx| Workspace::new(runtime, loaded, cx));
        // Only now: the workspace sets up logging
        if let Err(e) = shell_env {
            tracing::warn!("Hooks and commands may miss shell variables: {:#}", e);
        }
        let _ = workspace_slot.set(workspace.clone());
        if let Err(e) = open_window(&workspace, cx) {
            eprintln!("Failed to open window: {:#}", e);
            tracing::error!("Failed to open window: {:#}", e);
            // Not `quit`: that ends the process as if all went well
            std::process::exit(1);
        }
        cx.activate(true);

        let tray = start_tray(&workspace, cx);
        let tray_workspace = workspace.clone();
        cx.on_window_closed(move |cx| {
            if !cx.windows().is_empty() {
                return;
            }
            if tray.available() {
                tray_workspace.update(cx, |workspace, cx| workspace.detach(cx));
            } else {
                // After the close, not within it: GPUI's X11 client holds its
                // state while it closes a window, and quitting needs it
                cx.spawn(async move |cx| {
                    let _ = cx.update(|cx| cx.quit());
                })
                .detach();
            }
        })
        .detach();
        cx.subscribe(&workspace, |workspace, _: &NeedsWindow, cx| {
            show_window(&workspace, None, cx)
        })
        .detach();

        cx.spawn(async move |cx| {
            while let Some(request) = launches.recv().await {
                let _ = cx.update(|cx| launched_again(&workspace, request, cx));
            }
        })
        .detach();
    });

    Ok(())
}

fn open_window(workspace: &Entity<Workspace>, cx: &mut App) -> Result<()> {
    let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
    cx.open_window(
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
            workspace.update(cx, |workspace, cx| workspace.attach(window, cx));
            cx.new(|cx| Shell::new(workspace.clone(), window, cx))
        },
    )?;
    Ok(())
}

/// Bring the window up, opening it again if it was closed. `token` is the
/// Wayland activation token of the launcher or panel that asked for it.
fn show_window(workspace: &Entity<Workspace>, token: Option<String>, cx: &mut App) {
    let opened = if cx.windows().is_empty() {
        open_window(workspace, cx)
    } else {
        Ok(())
    };
    let shown = opened.and_then(|()| match cx.windows().first() {
        Some(window) => window.update(cx, |_, window, _| match token {
            Some(token) => window.activate_window_with_token(token),
            None => window.activate_window(),
        }),
        None => Ok(()),
    });
    if let Err(e) = shown {
        tracing::error!("Failed to show the window: {:#}", e);
    }
    cx.activate(true);
}

/// Put the icon in the tray, keep it up to date and act on its menu.
fn start_tray(workspace: &Entity<Workspace>, cx: &mut App) -> Rc<Tray> {
    let (tx, mut events) = mpsc::unbounded_channel();
    let mut shown = workspace.read(cx).tray_state();
    let tray = Rc::new(Tray::new(shown.clone(), tx));

    let updated = Rc::clone(&tray);
    cx.observe(workspace, move |workspace, cx| {
        let state = workspace.read(cx).tray_state();
        if state != shown {
            shown = state.clone();
            updated.set(state);
        }
    })
    .detach();

    let workspace = workspace.clone();
    cx.spawn(async move |cx| {
        while let Some(event) = events.recv().await {
            let _ = cx.update(|cx| {
                let action = match event {
                    TrayEvent::Open(token) => return show_window(&workspace, token, cx),
                    TrayEvent::Quit => return cx.quit(),
                    TrayEvent::Start => ClusterAction::Start,
                    TrayEvent::Stop => ClusterAction::Stop,
                    TrayEvent::Restart => ClusterAction::Restart,
                };
                workspace.update(cx, |workspace, cx| {
                    // The menu may have been open since before a change
                    if workspace.allows(action) {
                        workspace.request_action(action, cx);
                    }
                });
            });
        }
    })
    .detach();
    tray
}

/// k3dev was started again for this app's config: show the window, on the
/// cluster that start asked for if it has been switched to another since.
fn launched_again(workspace: &Entity<Workspace>, request: Request, cx: &mut App) {
    show_window(workspace, request.activation_token, cx);
    workspace.update(cx, |workspace, cx| {
        if let Some(config) = request.config {
            if workspace.config_path.as_deref().map(absolute).as_ref() != Some(&config) {
                workspace.switch_config(config, cx);
            }
        }
    });
}

fn absolute(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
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
