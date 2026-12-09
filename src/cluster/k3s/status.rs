//! Cluster status types

/// Cluster status
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ClusterStatus {
    Running,
    Stopped,
    Starting,
    Paused,
    NotCreated,
    RuntimeNotRunning,
    Unknown,
}

impl ClusterStatus {
    /// What the cluster container's Docker state (`State.Status`) means
    pub fn from_container_state(state: &str) -> Self {
        match state {
            "running" => ClusterStatus::Running,
            "exited" | "dead" => ClusterStatus::Stopped,
            "restarting" => ClusterStatus::Starting,
            "paused" => ClusterStatus::Paused,
            _ => ClusterStatus::Unknown,
        }
    }
}
