//! Service map: who talks to whom in the cluster, how often, how fast.
//!
//! Built from Cilium's eBPF datapath: Hubble flow events give connections,
//! TCP handshake and first-response timings and drops; the conntrack table's
//! byte counters give throughput. Shared by the TUI and the desktop app.

pub mod conntrack;
pub mod graph;
pub mod hubble;
pub mod layout;
pub mod source;

pub use graph::{BytesState, EdgeHealth, Latency, MapEdge, MapNode, NodeKind, ServiceMap};
pub use layout::{layout, Layout};
pub use source::{spawn, SourceStatus, Update};

use std::time::Duration;

/// "1.2 ms", "85 µs", "2.4 s"
pub fn format_duration(d: Duration) -> String {
    let us = d.as_secs_f64() * 1e6;
    if us < 1000.0 {
        format!("{:.0} µs", us)
    } else if us < 10_000.0 {
        format!("{:.1} ms", us / 1000.0)
    } else if us < 1_000_000.0 {
        format!("{:.0} ms", us / 1000.0)
    } else {
        format!("{:.1} s", us / 1e6)
    }
}

/// "12 KB/s", "1.5 MB/s"
pub fn format_rate(bytes_per_sec: f64) -> String {
    format!("{}/s", format_bytes(bytes_per_sec))
}

/// "980 B", "12 KB", "1.5 MB"
pub fn format_bytes(bytes: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes.max(0.0);
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 || value >= 100.0 {
        format!("{:.0} {}", value, UNITS[unit])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

/// "3.2/s", "0.4/s", "120/s"
pub fn format_per_sec(rate: f64) -> String {
    if rate >= 100.0 {
        format!("{:.0}/s", rate)
    } else {
        format!("{:.1}/s", rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_for_people() {
        assert_eq!(format_duration(Duration::from_nanos(95_267)), "95 µs");
        assert_eq!(format_duration(Duration::from_micros(1_250)), "1.2 ms");
        assert_eq!(format_duration(Duration::from_millis(320)), "320 ms");
        assert_eq!(format_duration(Duration::from_millis(2_400)), "2.4 s");
        assert_eq!(format_bytes(980.0), "980 B");
        assert_eq!(format_bytes(1536.0), "1.5 KB");
        assert_eq!(format_rate(5.0 * 1024.0 * 1024.0), "5.0 MB/s");
        assert_eq!(format_per_sec(0.43), "0.4/s");
        assert_eq!(format_per_sec(250.0), "250/s");
    }
}
