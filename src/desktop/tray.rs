//! The tray icon (the menu bar on macOS): the cluster's status, its lifecycle
//! actions, and a way back to the window once that is closed.
//!
//! Linux speaks the StatusNotifierItem protocol over D-Bus, which needs a
//! panel that hosts such items; without one there is no icon and `available`
//! says so.

use tokio::sync::mpsc::UnboundedSender;

pub use platform::Tray;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayEvent {
    /// With the panel's activation token, if it gave one
    Open(Option<String>),
    Start,
    Stop,
    Restart,
    Quit,
}

/// What the tray shows of the workspace
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayState {
    pub cluster: String,
    /// The cluster's status, or the operation that is running
    pub status: String,
    /// The status colour, `0xrrggbb`
    pub color: u32,
    pub running: bool,
    pub can_start: bool,
    pub can_stop: bool,
    pub can_restart: bool,
}

impl TrayState {
    fn summary(&self) -> String {
        format!("{} — {}", self.cluster, self.status)
    }
}

enum Entry {
    /// Text that can't be clicked
    Label(String),
    Action(&'static str, TrayEvent, bool),
    Separator,
}

/// The menu; only texts and whether an action is enabled depend on `state`.
fn menu(state: &TrayState) -> [Entry; 8] {
    [
        Entry::Label(state.summary()),
        Entry::Action("Open k3dev", TrayEvent::Open(None), true),
        Entry::Separator,
        Entry::Action("Start cluster", TrayEvent::Start, state.can_start),
        Entry::Action("Stop cluster", TrayEvent::Stop, state.can_stop),
        Entry::Action("Restart cluster", TrayEvent::Restart, state.can_restart),
        Entry::Separator,
        Entry::Action("Quit k3dev", TrayEvent::Quit, true),
    ]
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};

    use ksni::blocking::TrayMethods;
    use ksni::menu::{MenuItem, StandardItem};
    use ksni::{Icon, OfflineReason, ToolTip};

    use super::*;
    use crate::desktop::icon;

    /// Panels pick the closest and scale it
    const SIZES: [u32; 4] = [22, 32, 48, 64];

    /// Whether a panel shows the icon
    #[derive(Default)]
    struct Host {
        registered: AtomicBool,
        offline: AtomicBool,
    }

    struct Item {
        state: TrayState,
        events: UnboundedSender<TrayEvent>,
        host: Arc<Host>,
    }

    impl Item {
        fn send(&self, event: TrayEvent) {
            let _ = self.events.send(match event {
                TrayEvent::Open(_) => TrayEvent::Open(ksni::current_xdg_activation_token()),
                event => event,
            });
        }
    }

    impl ksni::Tray for Item {
        fn id(&self) -> String {
            "k3dev".into()
        }

        fn title(&self) -> String {
            "k3dev".into()
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            SIZES
                .iter()
                .filter_map(|&size| icon::tray(self.state.color, size).ok())
                .map(|image| Icon {
                    width: image.size as i32,
                    height: image.size as i32,
                    data: argb(image.rgba),
                })
                .collect()
        }

        fn tool_tip(&self) -> ToolTip {
            ToolTip {
                title: "k3dev".into(),
                description: self.state.summary(),
                ..Default::default()
            }
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            self.send(TrayEvent::Open(None));
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            menu(&self.state)
                .into_iter()
                .map(|entry| match entry {
                    Entry::Label(text) => StandardItem {
                        label: literal(&text),
                        enabled: false,
                        ..Default::default()
                    }
                    .into(),
                    Entry::Action(text, event, enabled) => StandardItem {
                        label: text.into(),
                        enabled,
                        activate: Box::new(move |item: &mut Self| item.send(event.clone())),
                        ..Default::default()
                    }
                    .into(),
                    Entry::Separator => MenuItem::Separator,
                })
                .collect()
        }

        fn watcher_online(&self) {
            self.host.offline.store(false, Ordering::Relaxed);
        }

        /// Stay registered: the icon comes back with the panel
        fn watcher_offline(&self, _: OfflineReason) -> bool {
            self.host.offline.store(true, Ordering::Relaxed);
            true
        }
    }

    pub struct Tray {
        states: mpsc::Sender<TrayState>,
        host: Arc<Host>,
    }

    impl Tray {
        /// Updates wait on D-Bus, so the icon has a thread of its own.
        pub fn new(state: TrayState, events: UnboundedSender<TrayEvent>) -> Self {
            let (states, updates) = mpsc::channel::<TrayState>();
            let host = Arc::new(Host::default());
            let item = Item {
                state,
                events,
                host: Arc::clone(&host),
            };
            let thread_host = Arc::clone(&host);
            let spawned = std::thread::Builder::new()
                .name("k3dev-tray".into())
                .spawn(move || {
                    // Also when no panel hosts it yet: one may start later
                    let handle = match item.assume_sni_available(true).spawn() {
                        Ok(handle) => handle,
                        Err(e) => {
                            tracing::info!("No tray icon: {}", e);
                            return;
                        }
                    };
                    thread_host.registered.store(true, Ordering::Relaxed);
                    while let Ok(mut state) = updates.recv() {
                        // Only the newest state matters
                        while let Ok(newer) = updates.try_recv() {
                            state = newer;
                        }
                        handle.update(|item| item.state = state);
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!("No tray icon: {}", e);
            }
            Self { states, host }
        }

        pub fn available(&self) -> bool {
            self.host.registered.load(Ordering::Relaxed)
                && !self.host.offline.load(Ordering::Relaxed)
        }

        pub fn set(&self, state: TrayState) {
            let _ = self.states.send(state);
        }
    }

    /// A single `_` in a menu label marks the next letter as its access key
    pub(super) fn literal(text: &str) -> String {
        text.replace('_', "__")
    }

    pub(super) fn argb(mut rgba: Vec<u8>) -> Vec<u8> {
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.rotate_right(1);
        }
        rgba
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::sync::Arc;

    use anyhow::Result;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

    use super::*;
    use crate::desktop::icon;

    /// 18 points, the usual height of a menu bar icon, at Retina scale
    const SIZE: u32 = 36;

    struct Shown {
        icon: TrayIcon,
        /// One per menu entry; None for a separator
        items: Vec<Option<MenuItem>>,
    }

    pub struct Tray(Option<Shown>);

    impl Tray {
        /// Call on the main thread, once the app has finished launching.
        pub fn new(state: TrayState, events: UnboundedSender<TrayEvent>) -> Self {
            Self(
                show(&state, events)
                    .inspect_err(|e| tracing::warn!("No menu bar icon: {:#}", e))
                    .ok(),
            )
        }

        pub fn available(&self) -> bool {
            self.0.is_some()
        }

        pub fn set(&self, state: TrayState) {
            let Some(shown) = &self.0 else {
                return;
            };
            // Changed in place: the menu may be open
            for (item, entry) in shown.items.iter().zip(menu(&state)) {
                match (item, entry) {
                    (Some(item), Entry::Label(text)) => item.set_text(text),
                    (Some(item), Entry::Action(_, _, enabled)) => item.set_enabled(enabled),
                    _ => {}
                }
            }
            let _ = shown.icon.set_tooltip(Some(state.summary()));
            match image(state.running) {
                Ok(image) => {
                    let _ = shown.icon.set_icon_templated(Some(image));
                }
                Err(e) => tracing::warn!("Menu bar icon not updated: {:#}", e),
            }
        }
    }

    fn show(state: &TrayState, events: UnboundedSender<TrayEvent>) -> Result<Shown> {
        let tray_menu = Menu::new();
        let mut items = Vec::new();
        let mut actions = Vec::new();
        for entry in menu(state) {
            let item = match entry {
                Entry::Label(text) => Some(MenuItem::new(text, false, None)),
                Entry::Action(text, event, enabled) => {
                    let item = MenuItem::new(text, enabled, None);
                    actions.push((item.id().clone(), event));
                    Some(item)
                }
                Entry::Separator => None,
            };
            match &item {
                Some(item) => tray_menu.append(item)?,
                None => tray_menu.append(&PredefinedMenuItem::separator())?,
            }
            items.push(item);
        }
        MenuEvent::set_event_handler(Some(Arc::new(move |clicked: MenuEvent| {
            if let Some((_, event)) = actions.iter().find(|(id, _)| id == clicked.id()) {
                let _ = events.send(event.clone());
            }
        })));
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(tray_menu))
            .with_icon_templated(image(state.running)?)
            .with_tooltip(state.summary())
            .build()?;
        Ok(Shown { icon, items })
    }

    fn image(running: bool) -> Result<Icon> {
        let image = icon::template(running, SIZE)?;
        Ok(Icon::from_rgba_with_scale(
            image.rgba, image.size, image.size, 2.0,
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> TrayState {
        TrayState {
            cluster: "my_app".into(),
            status: "Stopped".into(),
            color: 0x8a91a3,
            running: false,
            can_start: true,
            can_stop: false,
            can_restart: false,
        }
    }

    #[test]
    fn the_menu_leads_with_the_status_and_enables_what_applies() {
        let entries = menu(&state());
        assert!(matches!(&entries[0], Entry::Label(text) if text == "my_app — Stopped"));
        let enabled: Vec<TrayEvent> = entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Action(_, event, true) => Some(event.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            enabled,
            [TrayEvent::Open(None), TrayEvent::Start, TrayEvent::Quit]
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn labels_and_pixels_are_in_the_panels_format() {
        assert_eq!(platform::literal("my_app"), "my__app");
        assert_eq!(
            platform::argb(vec![1, 2, 3, 4, 5, 6, 7, 8]),
            [4, 1, 2, 3, 8, 5, 6, 7]
        );
    }
}
