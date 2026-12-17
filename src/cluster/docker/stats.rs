//! Container resource statistics
//!
//! This module provides container resource monitoring:
//! - Aggregated cluster resource stats
//! - Per-pod stats using cgroups v2
//! - CPU delta calculation from cumulative usage counters

use anyhow::{Context, Result};
use bollard::query_parameters::InspectContainerOptions;
use once_cell::sync::Lazy;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::RwLock;

use super::DockerManager;

// === CPU Measurement Constants ===

/// Minimum time delta (in microseconds) between readings for reliable CPU measurement
/// Readings with smaller deltas are too noisy and will use the previous value
const MIN_CPU_SAMPLE_DELTA_USEC: f64 = 100_000.0; // 100ms

/// CPU baselines not refreshed for this long belong to containers that are
/// gone (or to a cluster no longer polled) and are dropped
const CPU_CACHE_TTL_USEC: u64 = 5 * 60 * 1_000_000;

/// Millicores per core for CPU limit calculations
const MILLICORES_PER_CORE: f64 = 1000.0;

/// Cached CPU stats for delta calculation between refreshes (cgroups v2)
#[derive(Debug, Clone, Default)]
struct CachedCpuStats {
    /// CPU usage in microseconds (from cgroups cpu.stat usage_usec)
    usage_usec: u64,
    /// Timestamp when this was recorded (for delta calculation)
    timestamp_usec: u64,
    /// CPU percentage computed at that sample, reported again when the next
    /// sample arrives too soon to measure on its own
    prev_cpu_percent: f64,
}

/// Global CPU cache that persists across DockerManager instances
static CPU_CACHE: Lazy<RwLock<HashMap<String, CachedCpuStats>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

/// Stats for a single container
#[derive(Debug, Clone, Default)]
pub struct ContainerStats {
    pub name: String,
    pub namespace: String,
    pub cpu_percent: f64,
    pub cpu_limit_millicores: f64,
    pub memory_used_mb: f64,
    pub memory_limit_mb: f64,
}

impl DockerManager {
    /// Get per-pod stats using cgroups v2 (much faster than Docker API).
    ///
    /// Reads directly from the cluster's own cgroup root. Containers belonging
    /// to another cluster on the same daemon resolve to no cgroup under that
    /// root and are skipped, which is what keeps the panel cluster-scoped.
    pub async fn get_pod_stats(
        &self,
        prefix: &str,
        cgroup_root: &str,
    ) -> Result<Vec<ContainerStats>> {
        use crate::cluster::platform::PlatformInfo;
        use std::time::{SystemTime, UNIX_EPOCH};

        // Remote Docker: local cgroups don't reflect remote containers — use agent instead
        if PlatformInfo::is_docker_remote() {
            anyhow::bail!("Host-side cgroup stats unavailable with remote Docker");
        }

        // Get container list from Docker (fast - just listing, no stats)
        let mut containers = self.list_containers_by_prefix(prefix).await?;
        let k8s_containers = self.list_containers_by_prefix("k8s_").await?;
        containers.extend(k8s_containers);

        // Deduplicate and filter
        let containers: Vec<String> = containers
            .into_iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .filter(|c| !c.starts_with("k8s_POD_"))
            .collect();

        if containers.is_empty() {
            return Ok(Vec::new());
        }

        // Get number of CPUs for percentage calculation
        let num_cpus = self.daemon_cpus().await;

        // Get full container IDs and their cgroup paths
        let mut pod_stats: HashMap<String, ContainerStats> = HashMap::new();

        for container_name in &containers {
            // Get full container ID from Docker
            let full_id = match self.get_container_id(container_name).await {
                Some(id) => id,
                None => continue,
            };

            // Find cgroup path for this container
            let cgroup_path = find_container_cgroup(&full_id, cgroup_root);
            let cgroup_path = match cgroup_path {
                Some(p) => p,
                None => continue,
            };

            // Timestamp each container's read itself: the Docker lookups above
            // take variable time, and a shared timestamp would put that jitter
            // into the CPU delta.
            let now_usec = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_micros() as u64)
                .unwrap_or(0);

            // Read stats from cgroups (very fast - just file reads)
            let (cpu_percent, cpu_limit_millicores, memory_used_mb, memory_limit_mb) =
                read_cgroup_stats(&cgroup_path, &full_id, now_usec, num_cpus);

            // Extract pod name and namespace from container name
            let (pod_name, namespace) = if container_name.starts_with("k8s_") {
                let parts: Vec<&str> = container_name.split('_').collect();
                if parts.len() >= 4 {
                    (parts[2].to_string(), parts[3].to_string())
                } else if parts.len() >= 3 {
                    (parts[2].to_string(), "default".to_string())
                } else {
                    (container_name.clone(), "default".to_string())
                }
            } else {
                (container_name.clone(), "system".to_string())
            };

            // Aggregate stats for this pod
            let key = format!("{}/{}", namespace, pod_name);
            pod_stats
                .entry(key)
                .and_modify(|stats| {
                    stats.cpu_percent += cpu_percent;
                    // CPU limit: if ANY container has no limit (0), pod is unlimited
                    // Otherwise sum the limits
                    if stats.cpu_limit_millicores > 0.0 && cpu_limit_millicores > 0.0 {
                        stats.cpu_limit_millicores += cpu_limit_millicores;
                    } else {
                        // One container has no limit = pod is effectively unlimited
                        stats.cpu_limit_millicores = 0.0;
                    }
                    stats.memory_used_mb += memory_used_mb;
                    // Memory limit: if ANY container has no limit (0), pod is unlimited
                    if stats.memory_limit_mb > 0.0 && memory_limit_mb > 0.0 {
                        stats.memory_limit_mb += memory_limit_mb;
                    } else {
                        stats.memory_limit_mb = 0.0;
                    }
                })
                .or_insert(ContainerStats {
                    name: pod_name,
                    namespace,
                    cpu_percent,
                    cpu_limit_millicores,
                    memory_used_mb,
                    memory_limit_mb,
                });
        }

        if let Ok(mut cache) = CPU_CACHE.write() {
            let now_usec = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_micros() as u64)
                .unwrap_or(0);
            prune_cpu_cache(&mut cache, now_usec);
        }

        // Final sanity check: cap each pod's CPU to system max
        let max_cpu_percent = num_cpus * 100.0;
        let mut stats_list: Vec<ContainerStats> = pod_stats
            .into_values()
            .map(|mut s| {
                s.cpu_percent = s.cpu_percent.min(max_cpu_percent);
                s
            })
            .collect();
        stats_list.sort_by(|a, b| a.name.cmp(&b.name));

        Ok(stats_list)
    }

    /// Get full container ID from container name
    pub(super) async fn get_container_id(&self, name: &str) -> Option<String> {
        let inspect = self
            .client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .ok()?;
        inspect.id
    }
}

/// Detected cgroup version for the system
#[derive(Debug, Clone, Copy, PartialEq)]
enum CgroupVersion {
    V1,
    V2,
}

/// Detect whether the system uses cgroup v1 or v2
fn detect_cgroup_version() -> CgroupVersion {
    use std::path::Path;
    // cgroup v2 unified hierarchy has cgroup.controllers at the root
    if Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        CgroupVersion::V2
    } else {
        CgroupVersion::V1
    }
}

/// Cached cgroup version detection (called frequently during stats reads)
static CGROUP_VERSION: Lazy<CgroupVersion> = Lazy::new(detect_cgroup_version);

/// Read stats from cgroup files (very fast)
/// Supports both cgroup v1 and v2
/// Returns (cpu_percent, cpu_limit_millicores, memory_used_mb, memory_limit_mb)
fn read_cgroup_stats(
    cgroup_path: &std::path::Path,
    container_id: &str,
    now_usec: u64,
    num_cpus: f64,
) -> (f64, f64, f64, f64) {
    match *CGROUP_VERSION {
        CgroupVersion::V2 => read_cgroup_v2_stats(cgroup_path, container_id, now_usec, num_cpus),
        CgroupVersion::V1 => read_cgroup_v1_stats(cgroup_path, container_id, now_usec, num_cpus),
    }
}

/// Read stats from cgroup v2 files
fn read_cgroup_v2_stats(
    cgroup_path: &std::path::Path,
    container_id: &str,
    now_usec: u64,
    num_cpus: f64,
) -> (f64, f64, f64, f64) {
    use std::fs;

    // Read CPU usage from cpu.stat (usage_usec field)
    let cpu_stat_path = cgroup_path.join("cpu.stat");
    let usage_usec = fs::read_to_string(&cpu_stat_path)
        .ok()
        .and_then(|content| {
            content
                .lines()
                .find(|line| line.starts_with("usage_usec"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0);

    // Read CPU limit from cpu.max
    // Format: "$MAX $PERIOD" e.g., "100000 100000" means 1 core
    // "max 100000" means no limit
    let cpu_max_path = cgroup_path.join("cpu.max");
    let cpu_limit_millicores = fs::read_to_string(&cpu_max_path)
        .ok()
        .and_then(|s| {
            let parts: Vec<&str> = s.split_whitespace().collect();
            if parts.len() >= 2 {
                let quota = parts[0];
                let period = parts[1].parse::<f64>().ok()?;
                if quota == "max" || period <= 0.0 {
                    None // No limit
                } else {
                    let quota_val = quota.parse::<f64>().ok()?;
                    Some((quota_val / period) * MILLICORES_PER_CORE)
                }
            } else {
                None
            }
        })
        .unwrap_or(0.0);

    let cpu_percent = calculate_cpu_percent(container_id, usage_usec, now_usec, num_cpus);

    // Read memory stats
    let memory_used_mb = fs::read_to_string(cgroup_path.join("memory.current"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|usage| working_set_bytes(usage, cgroup_path, "inactive_file"))
        .map(|b| b as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);

    let memory_limit_mb = fs::read_to_string(cgroup_path.join("memory.max"))
        .ok()
        .and_then(|s| {
            let trimmed = s.trim();
            if trimmed == "max" {
                None
            } else {
                trimmed.parse::<u64>().ok()
            }
        })
        .map(|b| b as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);

    (
        cpu_percent,
        cpu_limit_millicores,
        memory_used_mb,
        memory_limit_mb,
    )
}

/// Read stats from cgroup v1 files
/// v1 splits controllers: cpu/cpuacct and memory are in separate hierarchies
/// The `cgroup_path` here is the cpu controller path; memory path is derived
fn read_cgroup_v1_stats(
    cgroup_path: &std::path::Path,
    container_id: &str,
    now_usec: u64,
    num_cpus: f64,
) -> (f64, f64, f64, f64) {
    use std::fs;

    // CPU usage: cpuacct.usage is in nanoseconds (convert to microseconds)
    let usage_usec = fs::read_to_string(cgroup_path.join("cpuacct.usage"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|ns| ns / 1000) // nanoseconds → microseconds
        .unwrap_or(0);

    // CPU limit: cpu.cfs_quota_us / cpu.cfs_period_us
    // quota of -1 means no limit
    let cpu_quota = fs::read_to_string(cgroup_path.join("cpu.cfs_quota_us"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(-1);
    let cpu_period = fs::read_to_string(cgroup_path.join("cpu.cfs_period_us"))
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(100_000.0);

    let cpu_limit_millicores = if cpu_quota > 0 && cpu_period > 0.0 {
        (cpu_quota as f64 / cpu_period) * MILLICORES_PER_CORE
    } else {
        0.0
    };

    let cpu_percent = calculate_cpu_percent(container_id, usage_usec, now_usec, num_cpus);

    // Memory: derive memory cgroup path from cpu path
    // /sys/fs/cgroup/cpu,cpuacct/kubepods/... → /sys/fs/cgroup/memory/kubepods/...
    let memory_path = derive_v1_memory_path(cgroup_path);

    let memory_used_mb = memory_path
        .as_ref()
        .and_then(|p| {
            let usage = fs::read_to_string(p.join("memory.usage_in_bytes")).ok()?;
            let usage = usage.trim().parse::<u64>().ok()?;
            Some(working_set_bytes(usage, p, "total_inactive_file"))
        })
        .map(|b| b as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);

    let memory_limit_mb = memory_path
        .as_ref()
        .and_then(|p| fs::read_to_string(p.join("memory.limit_in_bytes")).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .and_then(|b| {
            // v1 uses a very large number instead of "max" for no-limit
            // Typically PAGE_COUNTER_MAX * PAGE_SIZE, ~= 2^63 on 64-bit
            if b > (1u64 << 60) {
                None // Effectively unlimited
            } else {
                Some(b as f64 / (1024.0 * 1024.0))
            }
        })
        .unwrap_or(0.0);

    (
        cpu_percent,
        cpu_limit_millicores,
        memory_used_mb,
        memory_limit_mb,
    )
}

/// Memory usage minus the inactive page cache: the working set that
/// `kubectl top`, `docker stats` and kubelet eviction go by. Raw usage also
/// counts file cache the kernel can drop at any time, so a pod that only
/// reads or writes files would look close to its limit.
/// `inactive_key` is `inactive_file` on cgroup v2, `total_inactive_file` on v1.
fn working_set_bytes(usage: u64, memory_cgroup: &std::path::Path, inactive_key: &str) -> u64 {
    let inactive_file = std::fs::read_to_string(memory_cgroup.join("memory.stat"))
        .ok()
        .and_then(|stat| {
            stat.lines()
                .filter_map(|line| line.split_once(' '))
                .find(|(key, _)| *key == inactive_key)
                .and_then(|(_, value)| value.trim().parse::<u64>().ok())
        })
        .unwrap_or(0);
    usage.saturating_sub(inactive_file)
}

/// Derive the memory cgroup path from a cpu cgroup path for cgroup v1
/// e.g., /sys/fs/cgroup/cpu,cpuacct/kubepods/.../container_id
///     → /sys/fs/cgroup/memory/kubepods/.../container_id
fn derive_v1_memory_path(cpu_path: &std::path::Path) -> Option<std::path::PathBuf> {
    let path_str = cpu_path.to_str()?;
    // Find the controller part and replace it with "memory"
    // Handles both /sys/fs/cgroup/cpu/... and /sys/fs/cgroup/cpu,cpuacct/...
    let memory_path = if path_str.contains("/cpu,cpuacct/") {
        path_str.replacen("/cpu,cpuacct/", "/memory/", 1)
    } else if path_str.contains("/cpu/") {
        path_str.replacen("/cpu/", "/memory/", 1)
    } else {
        return None;
    };
    let p = std::path::PathBuf::from(memory_path);
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

/// CPU percentage (100 = one core) since the container's previous sample,
/// from the cumulative usage counter. Shared by the cgroup and agent paths.
///
/// The counter is exact, so any jump between samples is real load and is
/// reported as is; only the host CPU count caps it.
fn calculate_cpu_percent(container_id: &str, usage_usec: u64, now_usec: u64, num_cpus: f64) -> f64 {
    let Ok(mut cache) = CPU_CACHE.write() else {
        return 0.0;
    };

    let percent = match cache.get(container_id) {
        Some(prev) => {
            let time_delta = now_usec.saturating_sub(prev.timestamp_usec) as f64;
            if time_delta < MIN_CPU_SAMPLE_DELTA_USEC {
                // Too short a window to measure. Keep the older baseline so
                // the next sample measures over a full window.
                return prev.prev_cpu_percent;
            }
            let usage_delta = usage_usec.saturating_sub(prev.usage_usec) as f64;
            ((usage_delta / time_delta) * 100.0).min(100.0 * num_cpus)
        }
        // First sample: no baseline yet
        None => 0.0,
    };

    cache.insert(
        container_id.to_string(),
        CachedCpuStats {
            usage_usec,
            timestamp_usec: now_usec,
            prev_cpu_percent: percent,
        },
    );

    percent
}

/// Drop baselines of containers that have not been sampled within the TTL,
/// so the cache does not grow with every container a session has seen.
/// Age-based rather than "not in this sample" so that clusters polled from
/// the same process keep each other's baselines.
fn prune_cpu_cache(cache: &mut HashMap<String, CachedCpuStats>, now_usec: u64) {
    cache.retain(|_, entry| now_usec.saturating_sub(entry.timestamp_usec) < CPU_CACHE_TTL_USEC);
}

/// Find cgroup path for a container ID
/// Supports both cgroup v2 (unified /sys/fs/cgroup/kubepods) and
/// cgroup v1 (split controllers like /sys/fs/cgroup/cpu,cpuacct/kubepods)
///
/// For rootless Docker, cgroups are nested under user slices instead of kubepods:
///   /sys/fs/cgroup/user.slice/user-<UID>.slice/user@<UID>.service/docker.service/...
/// When the standard kubepods path isn't found, this falls back to searching
/// rootless Docker cgroup paths using the current UID.
fn find_container_cgroup(container_id: &str, cgroup_root: &str) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;

    // `cgroup_root` is kubelet's --cgroup-root, e.g. "/kubepods-myproject"
    let root = cgroup_root.trim_start_matches('/');

    match *CGROUP_VERSION {
        CgroupVersion::V2 => {
            // Standard path: the cluster's cgroup root (rootful Docker with k3s)
            let kubepods_base = PathBuf::from(format!("/sys/fs/cgroup/{}", root));
            if kubepods_base.exists() {
                if let Some(found) = search_cgroup_dir(&kubepods_base, container_id) {
                    return Some(found);
                }
            }

            // Rootless Docker fallback: search under user slice cgroup paths
            if let Some(found) = find_rootless_cgroup_v2(container_id) {
                return Some(found);
            }

            None
        }
        CgroupVersion::V1 => {
            // v1: try cpu,cpuacct first (common combined mount), then cpu alone
            for controller in &["cpu,cpuacct", "cpu"] {
                let base = PathBuf::from(format!("/sys/fs/cgroup/{}/{}", controller, root));
                if base.exists() {
                    if let Some(found) = search_cgroup_dir(&base, container_id) {
                        return Some(found);
                    }
                }
            }

            // Rootless Docker fallback for v1: search under user slice
            if let Some(found) = find_rootless_cgroup_v1(container_id) {
                return Some(found);
            }

            None
        }
    }
}

/// Get current UID for rootless cgroup path construction
#[cfg(unix)]
fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .ok()
        .map(|m| m.uid())
        .or_else(|| std::fs::metadata(".").ok().map(|m| m.uid()))
}

#[cfg(not(unix))]
fn current_uid() -> Option<u32> {
    None
}

/// Find a container's cgroup under rootless Docker paths (cgroup v2)
/// Rootless Docker with systemd driver places containers under:
///   /sys/fs/cgroup/user.slice/user-<UID>.slice/user@<UID>.service/docker.service/<container_id>
/// or with cgroupfs driver:
///   /sys/fs/cgroup/user.slice/user-<UID>.slice/user@<UID>.service/docker/<container_id>
/// K3s inside rootless Docker may also create kubepods under the user slice.
fn find_rootless_cgroup_v2(container_id: &str) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;

    let uid = current_uid()?;
    let user_service = PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{}.slice/user@{}.service",
        uid, uid
    ));

    if !user_service.exists() {
        return None;
    }

    // Check docker.service/ (systemd cgroup driver)
    let docker_service = user_service.join("docker.service");
    if docker_service.exists() {
        // Direct container ID match
        let direct = docker_service.join(container_id);
        if direct.exists() {
            return Some(direct);
        }
        // Search recursively (kubepods may exist under docker.service)
        if let Some(found) = search_cgroup_dir_broad(&docker_service, container_id) {
            return Some(found);
        }
    }

    // Check docker/ (cgroupfs driver)
    let docker_dir = user_service.join("docker");
    if docker_dir.exists() {
        let direct = docker_dir.join(container_id);
        if direct.exists() {
            return Some(direct);
        }
        if let Some(found) = search_cgroup_dir_broad(&docker_dir, container_id) {
            return Some(found);
        }
    }

    None
}

/// Find a container's cgroup under rootless Docker paths (cgroup v1)
/// Rootless Docker v1 places containers under:
///   /sys/fs/cgroup/cpu,cpuacct/user.slice/user-<UID>.slice/docker/<container_id>
fn find_rootless_cgroup_v1(container_id: &str) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;

    let uid = current_uid()?;

    for controller in &["cpu,cpuacct", "cpu"] {
        // Rootless v1 with cgroupfs driver
        let base = PathBuf::from(format!(
            "/sys/fs/cgroup/{}/user.slice/user-{}.slice",
            controller, uid
        ));
        if base.exists() {
            // Search for container ID under docker/ or other subdirectories
            if let Some(found) = search_cgroup_dir_broad(&base, container_id) {
                return Some(found);
            }
        }
    }

    None
}

/// Broadly search for a container cgroup directory by container ID
/// Unlike `search_cgroup_dir`, this recurses into any subdirectory (not just kubepods-related ones)
/// to handle arbitrary rootless Docker cgroup hierarchies. Limited to 3 levels deep.
fn search_cgroup_dir_broad(
    dir: &std::path::Path,
    container_id: &str,
) -> Option<std::path::PathBuf> {
    search_cgroup_dir_broad_depth(dir, container_id, 0)
}

fn search_cgroup_dir_broad_depth(
    dir: &std::path::Path,
    container_id: &str,
    depth: u32,
) -> Option<std::path::PathBuf> {
    const MAX_DEPTH: u32 = 5;
    if depth >= MAX_DEPTH {
        return None;
    }

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name()?.to_str()?;

                if name == container_id {
                    return Some(path);
                }

                // Recurse into subdirectories
                if let Some(found) = search_cgroup_dir_broad_depth(&path, container_id, depth + 1) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// Recursively search for a container cgroup directory by container ID
fn search_cgroup_dir(dir: &std::path::Path, container_id: &str) -> Option<std::path::PathBuf> {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name()?.to_str()?;

                if name == container_id {
                    return Some(path);
                }

                // Recurse into pod directories and QoS class directories
                if name.starts_with("pod")
                    || name == "burstable"
                    || name == "besteffort"
                    || name == "guaranteed"
                    // v1 with systemd driver uses docker-<id>.scope inside slices
                    || name.starts_with("kubepods")
                {
                    if let Some(found) = search_cgroup_dir(&path, container_id) {
                        return Some(found);
                    }
                }
            }
        }
    }
    None
}

// === Agent-based stats collection ===
// Runs k3dev-agent inside the k3s container via exec, once per sample or as
// one long-running stream.
// One exec call replaces N Docker API calls + N cgroup reads.

/// Raw container stats from the agent JSON output
#[derive(Debug, Deserialize)]
struct AgentContainer {
    id: String,
    pod: String,
    ns: String,
    #[serde(rename = "cpu")]
    cpu_usec: u64,
    #[serde(rename = "cq")]
    cpu_quota: i64,
    #[serde(rename = "cp")]
    cpu_period: u64,
    #[serde(rename = "mem")]
    mem_current: u64,
    /// Inactive page cache. Absent from agents older than protocol 3, which
    /// leaves the working set equal to the raw usage.
    #[serde(rename = "mif", default)]
    mem_inactive_file: u64,
    #[serde(rename = "ml")]
    mem_max: i64,
}

#[derive(Debug, Deserialize)]
struct AgentOutput {
    ts: u64,
    containers: Vec<AgentContainer>,
}

impl DockerManager {
    /// Get per-pod stats via the injected k3dev-agent binary.
    /// Falls back to the direct cgroup method if agent is unavailable.
    pub async fn get_pod_stats_via_agent(
        &self,
        k3s_container: &str,
        cgroup_root: &str,
    ) -> Result<Vec<ContainerStats>> {
        // The agent walks only this cluster's cgroup subtree, so its output is
        // already scoped even though the container sees the host hierarchy.
        let root = cgroup_root.trim_start_matches('/');
        let json = self
            .exec_in_container(k3s_container, &["/usr/local/bin/k3dev-agent", root])
            .await?;

        let agent = parse_agent_output(&json)?;
        Ok(pod_stats_from_agent(&agent, self.daemon_cpus().await))
    }

    /// Per-pod stats every `period` from one agent left running (`--watch`):
    /// an exec per sample costs the Docker daemon and containerd far more
    /// than the sample itself. Sends each sample to `tx` until `cancel` fires,
    /// `tx` closes or the agent stops. Fails before the first sample when the
    /// container's agent isn't this build's (installed by an older k3dev);
    /// `get_pod_stats_via_agent` still works with it.
    ///
    /// Only the desktop app streams: the binary's own build of this module
    /// sees no caller.
    #[allow(dead_code)]
    pub async fn watch_pod_stats_via_agent(
        &self,
        k3s_container: &str,
        cgroup_root: &str,
        period: std::time::Duration,
        tx: tokio::sync::mpsc::Sender<Vec<ContainerStats>>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
        use futures_util::StreamExt;

        let expected = format!(
            "k3dev-agent {}",
            crate::cluster::k3s::K3sManager::AGENT_VERSION
        );
        let version = self
            .exec_in_container(k3s_container, &["/usr/local/bin/k3dev-agent", "--version"])
            .await?;
        anyhow::ensure!(
            version.trim() == expected,
            "Agent can't stream samples: {}",
            version.trim()
        );

        let secs = period.as_secs().max(1).to_string();
        let root = cgroup_root.trim_start_matches('/');
        let exec = self
            .client
            .create_exec(
                k3s_container,
                CreateExecOptions {
                    cmd: Some(vec!["/usr/local/bin/k3dev-agent", "--watch", &secs, root]),
                    attach_stdin: Some(true),
                    attach_stdout: Some(true),
                    ..Default::default()
                },
            )
            .await
            .context("Failed to create exec")?;
        let started = self
            .client
            .start_exec(&exec.id, Some(StartExecOptions::default()))
            .await
            .context("Failed to start exec")?;
        let StartExecResults::Attached { mut output, input } = started else {
            anyhow::bail!("Agent exec did not attach");
        };
        // Open for as long as this reads: the agent exits once its stdin closes
        let _input = input;

        let num_cpus = self.daemon_cpus().await;
        // Silence well past the period means the agent is stuck
        let stall = period * 3 + std::time::Duration::from_secs(5);
        let mut buf = Vec::new();
        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = tx.closed() => return Ok(()),
                next = tokio::time::timeout(stall, output.next()) => next,
            };
            let chunk = match next {
                Err(_) => anyhow::bail!("Agent stopped sending samples"),
                Ok(None) => return Ok(()),
                Ok(Some(chunk)) => chunk.context("Agent stream failed")?,
            };
            buf.extend_from_slice(&chunk.into_bytes());
            while let Some(end) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=end).collect();
                let agent = parse_agent_output(&String::from_utf8_lossy(&line))?;
                if tx
                    .send(pod_stats_from_agent(&agent, num_cpus))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
        }
    }

    /// CPUs of the machine the Docker daemon runs on, which is where the pods
    /// run: not this machine with remote Docker or a Docker Desktop VM, and
    /// more than this process sees when it is confined to fewer CPUs. Asked
    /// once; the local count stands in until the daemon answers.
    pub(crate) async fn daemon_cpus(&self) -> f64 {
        self.daemon_cpus
            .get_or_try_init(|| async {
                let info = self.client.info().await?;
                info.ncpu
                    .filter(|&n| n > 0)
                    .map(|n| n as f64)
                    .ok_or_else(|| anyhow::anyhow!("Docker daemon reported no CPU count"))
            })
            .await
            .copied()
            .unwrap_or_else(|_| num_cpus::get() as f64)
    }
}

/// Turn one agent sample into per-pod stats.
fn pod_stats_from_agent(agent: &AgentOutput, num_cpus: f64) -> Vec<ContainerStats> {
    let mut pod_stats: HashMap<String, ContainerStats> = HashMap::new();

    for c in &agent.containers {
        // Skip unknown containers (no Docker name mapping)
        if c.pod == "_unknown" {
            continue;
        }

        // CPU limit in millicores
        let cpu_limit_millicores = if c.cpu_quota > 0 && c.cpu_period > 0 {
            (c.cpu_quota as f64 / c.cpu_period as f64) * MILLICORES_PER_CORE
        } else {
            0.0
        };

        // Memory: working set, as in the cgroup path
        let memory_used_mb =
            c.mem_current.saturating_sub(c.mem_inactive_file) as f64 / (1024.0 * 1024.0);
        let memory_limit_mb = if c.mem_max > 0 {
            c.mem_max as f64 / (1024.0 * 1024.0)
        } else {
            0.0
        };

        // CPU delta against the agent's own timestamp, through the shared cache
        let cpu_percent = calculate_cpu_percent(&c.id, c.cpu_usec, agent.ts, num_cpus);

        // Aggregate per pod (same logic as existing method)
        let key = format!("{}/{}", c.ns, c.pod);
        pod_stats
            .entry(key)
            .and_modify(|stats| {
                stats.cpu_percent += cpu_percent;
                if stats.cpu_limit_millicores > 0.0 && cpu_limit_millicores > 0.0 {
                    stats.cpu_limit_millicores += cpu_limit_millicores;
                } else {
                    stats.cpu_limit_millicores = 0.0;
                }
                stats.memory_used_mb += memory_used_mb;
                if stats.memory_limit_mb > 0.0 && memory_limit_mb > 0.0 {
                    stats.memory_limit_mb += memory_limit_mb;
                } else {
                    stats.memory_limit_mb = 0.0;
                }
            })
            .or_insert(ContainerStats {
                name: c.pod.clone(),
                namespace: c.ns.clone(),
                cpu_percent,
                cpu_limit_millicores,
                memory_used_mb,
                memory_limit_mb,
            });
    }

    if let Ok(mut cache) = CPU_CACHE.write() {
        prune_cpu_cache(&mut cache, agent.ts);
    }

    let max_cpu_percent = num_cpus * 100.0;
    let mut stats_list: Vec<ContainerStats> = pod_stats
        .into_values()
        .map(|mut s| {
            s.cpu_percent = s.cpu_percent.min(max_cpu_percent);
            s
        })
        .collect();
    stats_list.sort_by(|a, b| a.name.cmp(&b.name));

    stats_list
}

/// Parse the JSON output from k3dev-agent.
fn parse_agent_output(json: &str) -> Result<AgentOutput> {
    let json = json.trim();
    if json.is_empty() || json.starts_with("{\"error\"") {
        return Err(anyhow::anyhow!(
            "Agent returned error: {}",
            json.chars().take(200).collect::<String>()
        ));
    }
    serde_json::from_str(json).context("Failed to parse agent JSON output")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    const SEC: u64 = 1_000_000;
    const MIB: u64 = 1024 * 1024;

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 0.01,
            "expected {expected}, got {actual}"
        );
    }

    fn fake_cgroup(name: &str, files: &[(&str, String)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("k3dev-stats-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, content) in files {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cpu_percent_first_sample_has_no_baseline() {
        assert_close(
            calculate_cpu_percent("cpu-first", 5 * SEC, 10 * SEC, 8.0),
            0.0,
        );
    }

    #[test]
    fn cpu_percent_is_usage_over_wall_time() {
        let id = "cpu-steady";
        calculate_cpu_percent(id, 0, 10 * SEC, 8.0);
        // 3 s of CPU in 2 s of wall time = 1.5 cores
        assert_close(calculate_cpu_percent(id, 3 * SEC, 12 * SEC, 8.0), 150.0);
    }

    #[test]
    fn cpu_percent_follows_a_sustained_jump_in_load() {
        let id = "cpu-step";
        calculate_cpu_percent(id, 0, 10 * SEC, 8.0);
        // One core busy...
        assert_close(calculate_cpu_percent(id, 2 * SEC, 12 * SEC, 8.0), 100.0);
        // ...then six. The counter is exact, so the jump is real and must show.
        assert_close(calculate_cpu_percent(id, 14 * SEC, 14 * SEC, 8.0), 600.0);
        assert_close(calculate_cpu_percent(id, 26 * SEC, 16 * SEC, 8.0), 600.0);
    }

    #[test]
    fn cpu_percent_reports_last_value_for_samples_too_close_together() {
        let id = "cpu-close";
        calculate_cpu_percent(id, 0, 10 * SEC, 8.0);
        assert_close(calculate_cpu_percent(id, SEC, 12 * SEC, 8.0), 50.0);
        assert_close(
            calculate_cpu_percent(id, SEC + 10_000, 12 * SEC + 10_000, 8.0),
            50.0,
        );
    }

    #[test]
    fn cpu_percent_is_capped_at_host_cpus() {
        let id = "cpu-cap";
        calculate_cpu_percent(id, 0, 10 * SEC, 4.0);
        assert_close(calculate_cpu_percent(id, 20 * SEC, 12 * SEC, 4.0), 400.0);
    }

    #[test]
    fn cpu_cache_prune_drops_containers_not_sampled_recently() {
        let entry = |timestamp_usec| CachedCpuStats {
            usage_usec: 0,
            timestamp_usec,
            prev_cpu_percent: 0.0,
        };
        let mut cache = HashMap::new();
        cache.insert("gone".to_string(), entry(0));
        cache.insert("live".to_string(), entry(600 * SEC));
        prune_cpu_cache(&mut cache, 601 * SEC);
        assert!(cache.contains_key("live"));
        assert!(!cache.contains_key("gone"));
    }

    #[test]
    fn cgroup_v2_memory_is_working_set() {
        let dir = fake_cgroup(
            "v2",
            &[
                ("cpu.stat", "usage_usec 0\nuser_usec 0\nsystem_usec 0\n".into()),
                ("cpu.max", "50000 100000\n".into()),
                ("memory.current", format!("{}\n", 700 * MIB)),
                ("memory.max", format!("{}\n", 1024 * MIB)),
                (
                    "memory.stat",
                    format!(
                        "anon {}\nfile {}\ninactive_anon 0\nactive_anon {}\ninactive_file {}\nactive_file {}\n",
                        100 * MIB,
                        600 * MIB,
                        100 * MIB,
                        500 * MIB,
                        100 * MIB
                    ),
                ),
            ],
        );
        let (_, cpu_limit, mem_used, mem_limit) =
            read_cgroup_v2_stats(&dir, "v2-mem", 10 * SEC, 8.0);
        cleanup(&dir);
        assert_close(cpu_limit, 500.0);
        assert_close(mem_used, 200.0);
        assert_close(mem_limit, 1024.0);
    }

    #[test]
    fn cgroup_v1_memory_is_working_set() {
        let base = fake_cgroup(
            "v1",
            &[
                ("cpu,cpuacct/kubepods/c1/cpuacct.usage", "0\n".into()),
                ("cpu,cpuacct/kubepods/c1/cpu.cfs_quota_us", "-1\n".into()),
                (
                    "cpu,cpuacct/kubepods/c1/cpu.cfs_period_us",
                    "100000\n".into(),
                ),
                (
                    "memory/kubepods/c1/memory.usage_in_bytes",
                    format!("{}\n", 300 * MIB),
                ),
                (
                    "memory/kubepods/c1/memory.limit_in_bytes",
                    "9223372036854771712\n".into(),
                ),
                (
                    "memory/kubepods/c1/memory.stat",
                    format!(
                        "cache {}\ninactive_file {}\ntotal_cache {}\ntotal_inactive_file {}\n",
                        200 * MIB,
                        150 * MIB,
                        200 * MIB,
                        150 * MIB
                    ),
                ),
            ],
        );
        let (_, cpu_limit, mem_used, mem_limit) = read_cgroup_v1_stats(
            &base.join("cpu,cpuacct/kubepods/c1"),
            "v1-mem",
            10 * SEC,
            8.0,
        );
        cleanup(&base);
        assert_close(cpu_limit, 0.0);
        assert_close(mem_used, 150.0);
        assert_close(mem_limit, 0.0);
    }

    #[test]
    fn agent_stats_aggregate_per_pod_with_working_set() {
        let json = format!(
            r#"{{"ts":10000000,"containers":[
                {{"id":"a1","pod":"web","ns":"default","cpu":0,"cq":50000,"cp":100000,"mem":{},"mif":{},"ml":{}}},
                {{"id":"a2","pod":"web","ns":"default","cpu":0,"cq":25000,"cp":100000,"mem":{},"mif":0,"ml":{}}},
                {{"id":"a3","pod":"_unknown","ns":"_unknown","cpu":0,"cq":-1,"cp":100000,"mem":1,"mif":0,"ml":-1}}
            ]}}"#,
            400 * MIB,
            300 * MIB,
            512 * MIB,
            50 * MIB,
            256 * MIB
        );
        let stats = pod_stats_from_agent(&parse_agent_output(&json).unwrap(), 8.0);
        assert_eq!(stats.len(), 1);
        let web = &stats[0];
        assert_eq!(
            (web.namespace.as_str(), web.name.as_str()),
            ("default", "web")
        );
        assert_close(web.cpu_limit_millicores, 750.0);
        assert_close(web.memory_used_mb, 150.0);
        assert_close(web.memory_limit_mb, 768.0);
    }

    #[test]
    fn agent_stats_one_unlimited_container_makes_pod_unlimited() {
        let json = r#"{"ts":10000000,"containers":[
            {"id":"b1","pod":"p","ns":"n","cpu":0,"cq":50000,"cp":100000,"mem":0,"mif":0,"ml":1048576},
            {"id":"b2","pod":"p","ns":"n","cpu":0,"cq":-1,"cp":100000,"mem":0,"mif":0,"ml":-1}
        ]}"#;
        let stats = pod_stats_from_agent(&parse_agent_output(json).unwrap(), 8.0);
        assert_close(stats[0].cpu_limit_millicores, 0.0);
        assert_close(stats[0].memory_limit_mb, 0.0);
    }

    #[test]
    fn agent_stats_cpu_uses_agent_timestamps() {
        let sample = |ts: u64, cpu: u64| {
            format!(
                r#"{{"ts":{ts},"containers":[{{"id":"c-ts","pod":"p","ns":"n","cpu":{cpu},"cq":-1,"cp":100000,"mem":0,"mif":0,"ml":-1}}]}}"#
            )
        };
        pod_stats_from_agent(&parse_agent_output(&sample(10 * SEC, 0)).unwrap(), 8.0);
        let stats = pod_stats_from_agent(&parse_agent_output(&sample(12 * SEC, SEC)).unwrap(), 8.0);
        assert_close(stats[0].cpu_percent, 50.0);
    }

    #[test]
    fn agent_output_without_inactive_file_falls_back_to_usage() {
        // An agent from an older prebuilt image does not report `mif`.
        let json = format!(
            r#"{{"ts":1,"containers":[{{"id":"d1","pod":"p","ns":"n","cpu":0,"cq":-1,"cp":100000,"mem":{},"ml":-1}}]}}"#,
            64 * MIB
        );
        let stats = pod_stats_from_agent(&parse_agent_output(&json).unwrap(), 8.0);
        assert_close(stats[0].memory_used_mb, 64.0);
    }
}
