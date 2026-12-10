//! Hard CPU and memory limits for a whole cluster (`infrastructure.limits`).
//!
//! Every pod's cgroup sits under the cluster's kubelet cgroup root, and the
//! server container is created inside it as well, so a limit written on that
//! cgroup caps everything the cluster runs. kubelet is given the same numbers
//! through a config drop-in: the host's capacity beyond the limit is reserved
//! for "the system", so the node's allocatable equals the limit and the
//! scheduler leaves pods Pending rather than overfilling the cluster.
//!
//! Both are written on every start, so changing or removing a limit needs no
//! new container; an unset limit writes "no limit", lifting an earlier one.

use anyhow::{Context, Result};
use tokio::sync::mpsc;

use super::K3sManager;
use crate::config::ResourceLimits;
use crate::ui::components::OutputLine;

/// Period of the CFS bandwidth limit written to `cpu.max`, kernel default
const CPU_PERIOD_USEC: u64 = 100_000;

/// Shortest quota the kernel accepts in `cpu.max`
const MIN_CPU_QUOTA_USEC: u64 = 1_000;

/// Below this, k3s and the system pods (Cilium, CoreDNS, Traefik) may not fit
const LOW_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;

impl K3sManager {
    /// The kubelet drop-in, relative to `RANCHER_DATA_PATH`. k3s loads every
    /// file in this directory; it is in the rancher volume, so a stopped
    /// container can be given a new one before it starts.
    pub(crate) const KUBELET_LIMITS_DROPIN: &'static str =
        "agent/etc/kubelet.conf.d/50-k3dev-limits.conf";

    /// Size the node to the limits for kubelet, which reads the drop-in when
    /// it starts. Works on a stopped container.
    pub(super) async fn write_kubelet_limits(&self) -> Result<()> {
        let dropin = self.kubelet_limits().await?;
        self.docker
            .copy_to_container(
                &self.config.container_name,
                Self::KUBELET_LIMITS_DROPIN,
                dropin.as_bytes(),
                Self::RANCHER_DATA_PATH,
            )
            .await
    }

    async fn kubelet_limits(&self) -> Result<String> {
        let (host_cpus, host_memory) = self.docker.host_capacity().await?;
        Ok(kubelet_limits_dropin(
            &self.config.limits,
            host_cpus,
            host_memory,
        ))
    }

    /// Write the limits on the cluster's cgroup; takes effect at once. Runs
    /// in the server container, which sees the host's (or the Docker VM's)
    /// cgroup tree, so it needs no root on the host.
    pub(super) async fn write_cgroup_limits(&self) -> Result<()> {
        let script = cgroup_limits_script(&self.config.cgroup_root_path(), &self.config.limits);
        self.docker
            .exec_in_container(&self.config.container_name, &["sh", "-c", &script])
            .await
            .map(|_| ())
    }

    /// The outcome of writing limits. With a limit set, a failure stops the
    /// start: the cluster would otherwise run without the limit it was given.
    /// Without one, the write only lifts an earlier limit, so failing to is
    /// logged and the start goes on.
    pub(super) fn check_limits(&self, result: Result<()>) -> Result<()> {
        match result {
            Err(e) if self.config.limits.is_set() => {
                Err(e).context("Failed to apply the cluster's resource limits")
            }
            Err(e) => {
                tracing::debug!(error = %e, "Could not clear resource limits");
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    /// Apply the limits to a container just created. Its entrypoint waits for
    /// the CRI proxy before starting k3s, so both land before kubelet starts.
    pub(super) async fn apply_new_container_limits(&self) -> Result<()> {
        self.check_limits(self.write_kubelet_limits().await)?;
        self.check_limits(self.write_cgroup_limits().await)
    }

    /// Apply the limits to a running cluster: the cgroup at once, kubelet's
    /// view on its next start, as it reads its config only then.
    pub(super) async fn update_running_limits(
        &self,
        output_tx: &mpsc::Sender<OutputLine>,
    ) -> Result<()> {
        self.check_limits(self.write_cgroup_limits().await)?;

        let path = format!(
            "{}/{}",
            Self::RANCHER_DATA_PATH,
            Self::KUBELET_LIMITS_DROPIN
        );
        let current = self
            .docker
            .exec_in_container(&self.config.container_name, &["cat", &path])
            .await
            .ok();
        let wanted = match self.kubelet_limits().await {
            Ok(wanted) => wanted,
            Err(e) => return self.check_limits(Err(e)),
        };
        if current.as_deref() == Some(wanted.as_str()) {
            return Ok(());
        }
        self.check_limits(self.write_kubelet_limits().await)?;
        let message = if self.config.limits.is_set() {
            "The new limits apply now; the scheduler counts with them after `k3dev restart`"
        } else if current.is_some_and(|c| c.contains("systemReserved")) {
            "The limits are lifted now; the scheduler uses the whole machine after `k3dev restart`"
        } else {
            // Without limits now or before, the drop-in written is a no-op
            return Ok(());
        };
        let _ = output_tx.send(OutputLine::info(message)).await;
        Ok(())
    }

    /// Say what the cluster is limited to, and what that does not cover
    pub(super) async fn report_limits(&self, output_tx: &mpsc::Sender<OutputLine>) {
        let Some(limits) = self.config.limits.describe() else {
            return;
        };
        let _ = output_tx
            .send(OutputLine::info(format!("Cluster limited to {}", limits)))
            .await;

        if self
            .config
            .limits
            .memory_bytes
            .is_some_and(|bytes| bytes < LOW_MEMORY_BYTES)
        {
            let _ = output_tx
                .send(OutputLine::warning(
                    "k3s and the system pods need about 1 GiB of memory; with less the cluster may not come up",
                ))
                .await;
        }

        // A container created before k3s joined the cluster's cgroup
        if !self
            .docker
            .container_in_cgroup_root(&self.config.container_name, &self.config.cgroup_root())
            .await
        {
            let _ = output_tx
                .send(OutputLine::warning(
                    "Only the pods are limited: this cluster's container predates the limits, so k3s itself \
                     runs outside them until the container is recreated (`k3dev destroy`, then `k3dev start`)",
                ))
                .await;
        }
    }
}

/// kubelet config drop-in that shrinks the node to the limits. The host's
/// capacity minus a limit is reserved for "the system", leaving allocatable,
/// what the scheduler hands out, equal to the limit. kubelet also caps the
/// pods' own cgroup at capacity minus that reservation, inside the cluster's.
fn kubelet_limits_dropin(limits: &ResourceLimits, host_cpus: u64, host_memory: u64) -> String {
    let mut out = String::from(
        "# Written by k3dev on every start, from infrastructure.limits\n\
         apiVersion: kubelet.config.k8s.io/v1beta1\n\
         kind: KubeletConfiguration\n",
    );
    let cpu = limits
        .cpu_millicores
        .map(|limit| (host_cpus * 1000).saturating_sub(limit))
        .filter(|reserved| *reserved > 0);
    let memory = limits
        .memory_bytes
        .map(|limit| host_memory.saturating_sub(limit))
        .filter(|reserved| *reserved > 0);
    if cpu.is_some() || memory.is_some() {
        out.push_str("systemReserved:\n");
        if let Some(millicores) = cpu {
            out.push_str(&format!("  cpu: \"{}m\"\n", millicores));
        }
        if let Some(bytes) = memory {
            out.push_str(&format!("  memory: \"{}\"\n", bytes));
        }
    }
    out
}

/// Shell script writing the limits on the cgroup at `cgroup_path`, "max" for
/// an unset one. A memory limit also rules out swap, so it bounds all the
/// memory the cluster can hold, not just RAM.
fn cgroup_limits_script(cgroup_path: &str, limits: &ResourceLimits) -> String {
    let memory = limits
        .memory_bytes
        .map_or_else(|| "max".to_string(), |bytes| bytes.to_string());
    let swap = if limits.memory_bytes.is_some() {
        "0"
    } else {
        "max"
    };
    let cpu = limits.cpu_millicores.map_or_else(
        || "max".to_string(),
        |millicores| {
            (millicores * CPU_PERIOD_USEC / 1000)
                .max(MIN_CPU_QUOTA_USEC)
                .to_string()
        },
    );
    // On cgroup v1 the path is a plain directory, where writing these files
    // would succeed and limit nothing
    format!(
        "set -e; \
         [ -f /sys/fs/cgroup/cgroup.controllers ] || {{ echo 'cluster resource limits need cgroup v2' >&2; exit 1; }}; \
         d='{path}'; mkdir -p \"$d\"; \
         echo {memory} > \"$d/memory.max\"; \
         if [ -f \"$d/memory.swap.max\" ]; then echo {swap} > \"$d/memory.swap.max\"; fi; \
         echo '{cpu} {period}' > \"$d/cpu.max\"",
        path = cgroup_path,
        period = CPU_PERIOD_USEC,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn limits(cpu: Option<u64>, memory: Option<u64>) -> ResourceLimits {
        ResourceLimits {
            cpu_millicores: cpu,
            memory_bytes: memory,
        }
    }

    #[test]
    fn dropin_reserves_what_is_beyond_the_limit() {
        let dropin = kubelet_limits_dropin(&limits(Some(2500), Some(8 * GIB)), 16, 64 * GIB);
        assert!(dropin.contains("kind: KubeletConfiguration\n"));
        assert!(dropin.contains("systemReserved:\n"));
        assert!(dropin.contains("  cpu: \"13500m\"\n"));
        assert!(dropin.contains(&format!("  memory: \"{}\"\n", 56 * GIB)));
    }

    #[test]
    fn dropin_without_limits_reserves_nothing() {
        let dropin = kubelet_limits_dropin(&ResourceLimits::default(), 16, 64 * GIB);
        assert!(!dropin.contains("systemReserved"));
        assert!(dropin.contains("kind: KubeletConfiguration\n"));
    }

    #[test]
    fn a_limit_above_the_host_reserves_nothing_for_it() {
        let dropin = kubelet_limits_dropin(&limits(Some(32_000), Some(4 * GIB)), 16, 64 * GIB);
        assert!(!dropin.contains("cpu:"));
        assert!(dropin.contains(&format!("  memory: \"{}\"\n", 60 * GIB)));
    }

    #[test]
    fn script_writes_the_limits() {
        let script = cgroup_limits_script(
            "/sys/fs/cgroup/kubepods-shop",
            &limits(Some(1500), Some(2 * GIB)),
        );
        assert!(script.contains("d='/sys/fs/cgroup/kubepods-shop'"));
        assert!(script.contains(&format!("echo {} > \"$d/memory.max\"", 2 * GIB)));
        assert!(script.contains("echo 0 > \"$d/memory.swap.max\""));
        assert!(script.contains("echo '150000 100000' > \"$d/cpu.max\""));
    }

    #[test]
    fn script_without_limits_lifts_them() {
        let script =
            cgroup_limits_script("/sys/fs/cgroup/kubepods-shop", &ResourceLimits::default());
        assert!(script.contains("echo max > \"$d/memory.max\""));
        assert!(script.contains("echo max > \"$d/memory.swap.max\""));
        assert!(script.contains("echo 'max 100000' > \"$d/cpu.max\""));
    }

    #[test]
    fn a_tiny_cpu_limit_still_gets_a_valid_quota() {
        let script = cgroup_limits_script("/sys/fs/cgroup/kubepods-shop", &limits(Some(1), None));
        assert!(script.contains("echo '1000 100000' > \"$d/cpu.max\""));
    }
}
