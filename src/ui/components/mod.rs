mod action_bar;
mod cluster_switcher;
mod command_palette;
mod confirm_popup;
mod diagnostics_overlay;
mod help_overlay;
mod input_form;
mod menu;
mod output;
mod output_popup;
mod pod_detail_panel;
mod pod_stats;
mod recordings;
mod service_map;
pub mod shell_view;

pub use action_bar::{ActionBar, ClusterAction};
pub use cluster_switcher::{ClusterSwitcher, SwitcherEntry};
pub use command_palette::CommandPalette;
pub use confirm_popup::ConfirmPopup;
pub use diagnostics_overlay::DiagnosticsOverlay;
pub use help_overlay::HelpOverlay;
pub use input_form::InputForm;
// Read by the desktop app's input dialog, which the binary links from the library
#[allow(unused_imports)]
pub use input_form::{FieldKind, InputField};
pub use menu::{ActivePortForward, InfoBlockView, Menu};
pub use output::{Output, OutputLine, OutputType};
pub use output_popup::OutputPopup;
// Read by the desktop app's Output view, which the binary links from the library
#[allow(unused_imports)]
pub use output_popup::TtyLine;
pub use pod_detail_panel::{DetailTab, PodDetailPanel};
pub use pod_stats::{ContainerPullInfo, PodStat, PodState, PodStats};
pub use recordings::{RecordingsAction, RecordingsView};
pub use service_map::ServiceMapView;
