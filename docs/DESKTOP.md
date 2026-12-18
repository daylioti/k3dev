# Desktop app

The `k3dev` binary carries two interfaces over the same cluster logic: the
terminal UI and a native desktop window built with [GPUI](https://gpui.rs).
Cluster behaviour — start/stop/restart/destroy, snapshots, hooks, ingress,
diagnostics — is identical; only the UI differs. Both read the same config
files in the same order and share the cluster registry, so a cluster opened
in one shows up in the other's cluster switcher.

## Starting it

| You want | Run |
|---|---|
| Terminal UI | `k3dev` in a terminal |
| Desktop window | `k3dev desktop` (alias `k3dev gui`) |
| An applications menu entry | `k3dev desktop --install` once |
| A specific config | `k3dev -c path/to/k3dev.yml desktop` (works with `--install` too) |

### In the applications menu

`k3dev desktop --install` points the launcher at the binary it was run from:

- **Linux**: two entries in `~/.local/share/applications` (`$XDG_DATA_HOME`) —
  *k3dev* opens the window, *k3dev (terminal)* opens the TUI in your terminal
  emulator — plus an icon. Re-run it after moving the binary.
- **macOS**: `~/Applications/k3dev.app`, which opens the window; it shows up
  among the applications and in Spotlight, and can be kept in the Dock.

`k3dev desktop --uninstall` removes them. The install script runs `--install`
for you when it finds a graphical session (set `K3DEV_NO_LAUNCHER=1` to skip).

A bare `k3dev` started without a terminal — double-clicked in a file manager,
or run from a launcher entry you wrote yourself — opens the window instead of
failing to set up the TUI.

### In the system tray

While it runs, the app has an icon in the system tray, or the menu bar on
macOS, that tells the cluster's state: on Linux by the colour of its dot (green
running, yellow busy, grey stopped, red when Docker is down), on macOS by a
filled centre while the cluster runs. Its menu names the cluster and its
status, opens the window, starts, stops and restarts the cluster, and quits.
On Linux a click on the icon opens the window straight away.

Closing the window leaves k3dev in the tray, and an operation that is running
carries on. The window comes back as it was: from the tray, or by starting
k3dev again. If an operation fails meanwhile, or a command asks for input, it
opens by itself.
*Quit k3dev* in the menu or `Ctrl/Cmd+Q` ends the app.

Starting k3dev again with the same config file brings up the window that is
already there. Another config file gets a window and an icon of its own.

On Linux the icon needs a panel that shows StatusNotifierItem icons: KDE
Plasma, Waybar, most other panels, or GNOME with the
[AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/),
which Ubuntu includes. Without one there is no icon, and closing the window
quits.

Hooks and host commands get a terminal of their own, shown in the Output
view. When one asks for input on it (an MFA code, a `sudo` or registry
password, an SSO login), its prompt appears in a row under the output: type
the answer there and press `Enter`. As in a terminal, a password prompt does
not show what is typed. Updating `/etc/hosts` uses the desktop's own
elevation prompt instead (polkit `pkexec` on Linux, the administrator dialog
on macOS).

## What it covers

- Cluster lifecycle: Start, Stop, Restart, Destroy (confirmed), Delete
  snapshots, Cluster info — progress streams into the Output view and can be
  cancelled
- Pods: live table across all namespaces with status, readiness, restarts,
  CPU and memory (same agent/cgroup stats as the TUI), filter box
- Pod detail: Logs (per container), Describe, startup Timeline; copy to
  clipboard, copy a `k3dev exec` command, delete pod
- Ingress: hosts and paths with health dots, open in browser, warning and a
  fix button when hosts are missing from `/etc/hosts`
- Service map: workloads as cards in one box per namespace, curves between
  the pairs that talk (labelled with connections per second and median
  response time) and dots running along the busy ones; pan, zoom (with a
  minimap), drag cards and boxes, collapse or hide namespaces, find a
  workload; a side panel with throughput, response and connect time
  percentiles and errors
- Commands: the custom commands from the config's `commands:` section and the
  cluster's ConfigMaps (see [configuration](CONFIGURATION.md#commands-from-the-cluster-configmaps)), grouped
  as in the TUI menu, with their `input:` prompts and `visible:` checks; output
  streams into the Output view and can be cancelled. Host and docker commands
  run as in the TUI. A kubernetes command runs in its pod without a terminal
  attached — the TUI types it into a shell tab instead — so one-shot and
  streaming commands (`drush cr`, `tail -f`) work, interactive ones (a shell,
  a REPL) need the TUI
- Recordings: name and start a recording, stop it from the view or the
  header's `REC` badge; the report shows summary tiles, CPU and memory charts
  and a per-workload table; *Compare with…* puts two runs side by side with
  the change in percent (see [recordings](features/recordings.md))
- Diagnostics and preflight checks with live per-check results
- Cluster switcher: every cluster recorded by k3dev, plus *Open config…*

Use the TUI for the interactive pod shell, the command palette and custom
command keybindings, info blocks and packet capture.

### Keyboard

| Key | Action |
|---|---|
| `Ctrl/Cmd+R`, `F5` | Refresh everything |
| `Ctrl/Cmd+F` | Focus the pod filter (on the service map: its search box) |
| `↑` / `↓` | Select previous / next pod (on the service map: pair; in recordings: recording) |
| `+` / `-`, `0`, `1`, `F` | Service map: zoom in / out, fit, 100 %, zoom to the selection |
| `Esc` | Close dialog or menu, clear filter, close pod detail, clear the map selection or search |
| `Ctrl/Cmd+Q` | Quit, the tray icon included |

In a command's input dialog, `Tab` / `Shift+Tab` move between fields, `↑` /
`↓` move within a select or multi-select (between fields otherwise), `Space`
toggles a multi-select option, `Enter` runs the command and `Esc` cancels.
Options can also be clicked.

While a command asks for input, its row under the Output view takes the
keys: `Enter` sends the answer, `Ctrl/Cmd+V` or `Shift+Insert` pastes,
`Ctrl+C` interrupts the command, and `Esc` leaves the row (click it to go
back).

## Which binaries include it

| Release asset | Desktop app |
|---|---|
| `k3dev-macos-*` | yes |
| `k3dev-linux-x86_64`, `k3dev-linux-aarch64` (glibc) | yes |
| `k3dev-linux-*-musl` (static) | no — terminal UI and CLI only |

The glibc builds link `libxcb`, `libxkbcommon` and `libxkbcommon-x11` (and
`libfreetype` on aarch64; Wayland, fontconfig and Vulkan are loaded at
runtime), so they need those libraries installed even to run the TUI — on
Debian/Ubuntu, `libxkbcommon-x11-0` and `libfreetype6`. They are present on
any desktop install; on a headless server use the musl build. They also need
glibc 2.39 or newer (Ubuntu 24.04, Debian 13, Fedora 40). The install script
picks the musl build when either is missing.

At runtime the window needs Wayland or X11 and a Vulkan driver on Linux.

## Building from source

`cargo build --release` builds both interfaces. Linux needs the development
packages GPUI builds against — on Debian/Ubuntu:

```bash
sudo apt-get install -y pkg-config libfreetype-dev libxkbcommon-x11-dev
```

macOS needs only the Xcode command line tools (shaders are compiled at
runtime, so the Metal toolchain is not required).

GPUI builds from `vendor/gpui`: the crates.io release with four changes for
Linux. Its Wayland client no longer aborts at startup when a compositor sends
modifiers or keys before a usable keymap, windows no longer run frames while
nothing changes (see below), the app outlives its last window, and a window
can take the focus with a launcher's or panel's activation token.
`[patch.crates-io]` in `Cargo.toml` says what changed; drop it once a release
covers them.

For a terminal-only binary, without those packages:

```bash
cargo build --release --no-default-features
```

## How it is put together

```
src/desktop/
  mod.rs       entry point: window, key bindings, menus, life in the tray
  launcher.rs  `desktop --install/--uninstall`
  tray.rs      tray icon and its menu (D-Bus on Linux, the menu bar on macOS)
  instance.rs  one app per config file: a later start reaches the first
  icon.rs      the icon as the tray and the macOS bundle need it
  app.rs       Workspace: all window state and the actions on it
  backend.rs   async work run on tokio, built on the cluster modules
  recordings.rs  Recordings view state: list, selection, report, comparison
  service_map/ service map state: namespace folding (fold.rs), layout,
               curves and camera (scene.rs), pointer and easing (mod.rs)
  ui/          rendering: header/sidebar/dialogs (mod.rs), pods.rs, panels.rs,
               commands.rs (custom commands, input dialog), recordings.rs,
               traffic/ (service map and its side panel)
```

GPUI owns the main thread and its own executor; the cluster code needs tokio
(bollard, kube-rs). `main` builds the tokio runtime itself and, for the
desktop app, runs GPUI on the main thread instead of entering `block_on`.
`Workspace` keeps a tokio `Handle`, spawns each piece of work there and awaits
the `JoinHandle` (or a tokio channel, for streamed output) from a GPUI task,
then applies the result on the UI thread. A 2-second ticker checks the
cluster's status, and ingress every 10s (endpoint health checks only while
Ingress is open). Pods come from a watch on the API rather than a periodic
listing. While Pods is open, CPU and memory stream from the stats agent in
the cluster container (`k3dev-agent --watch`): one exec for as long as the
view is open, instead of one every 2 seconds, which costs the Docker daemon
and containerd more than the window does. The agent ends when the view
closes or the app quits. With the window closed only the cluster's status
is still polled, for the tray; `Workspace` outlives the window and the next one
shows it again. With an agent installed by an older k3dev, stats are
sampled one exec at a time until the cluster is next started, which replaces
it. Results from a previous cluster are dropped after a switch.

The window repaints only when what it shows changes. The root view holds the
workspace as a cached view, with the service map's flow dots in a layer over
it, so a frame that only moves the dots replays the rest as it was. Stock GPUI
also runs a frame on every display refresh, and for a second after any input
(pointer motion too) presents the unchanged scene again on each one. The
vendored copy skips that re-presenting on Linux, and on Wayland asks the
compositor for frames only while something changes: an idle window wakes
neither itself nor the compositor.

The `desktop` cargo feature (on by default) gates all of this; the musl
release builds turn it off.
