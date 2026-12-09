//! k3dev-agent: lightweight stats collector running inside the k3s container.
//!
//! Reads cgroup v2 stats and queries Docker socket for container-to-pod mapping.
//! Outputs JSON to stdout. Zero external dependencies (std only).
//!
//! Usage: k3dev-agent [cgroup-root]
//!        k3dev-agent --watch SECS [cgroup-root]
//!        k3dev-agent --version
//!
//! `cgroup-root` is the relative name of the kubelet `--cgroup-root` for this
//! cluster (e.g. `kubepods-alpha`), used to keep per-cluster kubelets in
//! separate cgroup subtrees. Defaults to `kubepods` when omitted. Kubelet
//! creates a `kubepods` directory underneath its cgroup root, so the walkers
//! descend through any `kubepods*` directory they encounter.
//!
//! `--watch` keeps running and prints one sample a line every SECS seconds,
//! so a host that wants a steady stream starts one exec instead of one per
//! sample. It asks Docker for container names only when a container it hasn't
//! seen listed shows up, and exits when its stdin reaches EOF: Docker closes
//! an exec's stdin once the client that started it disconnects, so it can't
//! outlive its reader.
//!
//! `--version` prints `k3dev-agent {VERSION}` so the host side can detect an
//! outdated agent baked into a prebuilt image and reinstall a fresh one.
//!
//! Output format:
//! {"ts":<usec>,"containers":[{"id":"...","pod":"...","ns":"...","cpu":<usec>,"cq":<quota>,"cp":<period>,"mem":<bytes>,"mif":<bytes>,"ml":<bytes>},...]}
//!
//! Fields: ts=timestamp_usec, cpu=usage_usec, cq=cpu_quota(-1=no limit),
//!         cp=cpu_period, mem=memory_current, mif=inactive_file (page cache
//!         the kernel can reclaim), ml=memory_max(-1=no limit)

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Agent protocol version. Bump whenever the CLI contract or output format
/// changes so the host can replace an older agent shipped in a prebuilt image.
const VERSION: &str = "4";

/// Default kubelet cgroup root, used when no argument is given (single-cluster
/// setups and older callers that predate the per-cluster cgroup root).
const DEFAULT_CGROUP_ROOT: &str = "kubepods";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        Some("--version") => {
            let _ = std::io::stdout().write_all(format!("k3dev-agent {}\n", VERSION).as_bytes());
        }
        Some("--watch") => {
            let Some(secs) = args
                .get(1)
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&s| s > 0)
            else {
                eprintln!("usage: k3dev-agent --watch SECS [cgroup-root]");
                std::process::exit(2);
            };
            watch(Duration::from_secs(secs), &cgroup_root(args.get(2)));
        }
        _ => {
            let ts = now_usec();
            let cgroups = collect_cgroups(&cgroup_root(args.first()));
            let (docker_names, _) = query_docker_containers();
            let json = build_json(ts, &cgroups, &docker_names);
            let _ = std::io::stdout().write_all(json.as_bytes());
        }
    }
}

fn cgroup_root(arg: Option<&String>) -> String {
    arg.filter(|a| is_safe_cgroup_root(a))
        .cloned()
        .unwrap_or_else(|| DEFAULT_CGROUP_ROOT.to_string())
}

fn now_usec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// One sample a line every `period` until stdin reaches EOF or stdout fails.
fn watch(period: Duration, cgroup_root: &str) {
    std::thread::spawn(|| {
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 256];
        while matches!(stdin.read(&mut buf), Ok(n) if n > 0) {}
        std::process::exit(0);
    });

    let mut names = HashMap::new();
    // Every container in the last listing, pause containers included:
    // container ids are never reused, so only a new one needs a new listing
    let mut listed = HashSet::new();
    let mut stdout = std::io::stdout();
    loop {
        let ts = now_usec();
        let cgroups = collect_cgroups(cgroup_root);
        if cgroups.keys().any(|id| !listed.contains(id)) {
            (names, listed) = query_docker_containers();
        }
        let mut line = build_json(ts, &cgroups, &names);
        line.push('\n');
        if stdout
            .write_all(line.as_bytes())
            .and_then(|()| stdout.flush())
            .is_err()
        {
            return;
        }
        std::thread::sleep(period);
    }
}

// --- Cgroup collection ---

struct CgroupStats {
    usage_usec: u64,
    cpu_quota: i64, // -1 = no limit ("max")
    cpu_period: u64,
    mem_current: u64,
    mem_inactive_file: u64,
    mem_max: i64, // -1 = no limit ("max")
}

/// Detect cgroup version: v2 has cgroup.controllers at root
fn is_cgroup_v2() -> bool {
    Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
}

/// The cgroup root is interpolated into a filesystem path, so reject anything
/// that could escape /sys/fs/cgroup or break the path.
fn is_safe_cgroup_root(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains("..")
        && !name.contains('\0')
        && !name.starts_with('-')
}

fn collect_cgroups(cgroup_root: &str) -> HashMap<String, CgroupStats> {
    let mut stats = HashMap::new();

    if is_cgroup_v2() {
        let base = format!("/sys/fs/cgroup/{}", cgroup_root);
        let base = Path::new(&base);
        if base.exists() {
            walk_cgroup_dir_v2(base, &mut stats);
        }
    } else {
        // cgroup v1: cpu stats under cpu,cpuacct (or cpu), memory under memory
        let cpuacct_base = format!("/sys/fs/cgroup/cpu,cpuacct/{}", cgroup_root);
        let cpu_only_base = format!("/sys/fs/cgroup/cpu/{}", cgroup_root);
        let cpu_base = if Path::new(&cpuacct_base).exists() {
            Some(cpuacct_base)
        } else if Path::new(&cpu_only_base).exists() {
            Some(cpu_only_base)
        } else {
            None
        };
        if let Some(base) = cpu_base {
            walk_cgroup_dir_v1(Path::new(&base), &mut stats);
        }
    }

    stats
}

fn walk_cgroup_dir_v2(dir: &Path, stats: &mut HashMap<String, CgroupStats>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };

        // QoS class, pod, and the inner `kubepods` directory kubelet creates
        // under its --cgroup-root — recurse. Nothing else, so we never walk
        // unrelated parts of the host hierarchy.
        if name == "burstable"
            || name == "besteffort"
            || name == "guaranteed"
            || name.starts_with("pod")
            || name.starts_with("kubepods")
        {
            walk_cgroup_dir_v2(&path, stats);
        } else if path.join("cpu.stat").exists() {
            // Container cgroup directory — read stats
            if let Some(cg) = read_cgroup_v2_files(&path) {
                stats.insert(name.to_string(), cg);
            }
        }
    }
}

fn walk_cgroup_dir_v1(dir: &Path, stats: &mut HashMap<String, CgroupStats>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };

        if name == "burstable"
            || name == "besteffort"
            || name == "guaranteed"
            || name.starts_with("pod")
            || name.starts_with("kubepods")
        {
            walk_cgroup_dir_v1(&path, stats);
        } else if path.join("cpuacct.usage").exists() {
            if let Some(cg) = read_cgroup_v1_files(&path) {
                stats.insert(name.to_string(), cg);
            }
        }
    }
}

fn read_cgroup_v2_files(path: &Path) -> Option<CgroupStats> {
    // cpu.stat → usage_usec
    let cpu_stat = fs::read_to_string(path.join("cpu.stat")).ok()?;
    let usage_usec = cpu_stat
        .lines()
        .find(|l| l.starts_with("usage_usec"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);

    // cpu.max → "quota period" or "max period"
    let cpu_max = fs::read_to_string(path.join("cpu.max")).unwrap_or_default();
    let parts: Vec<&str> = cpu_max.split_whitespace().collect();
    let (cpu_quota, cpu_period) = if parts.len() >= 2 {
        let period = parts[1].parse::<u64>().unwrap_or(100000);
        if parts[0] == "max" {
            (-1i64, period)
        } else {
            let q = parts[0].parse::<i64>().unwrap_or(-1);
            (q, period)
        }
    } else {
        (-1, 100000)
    };

    // memory.current
    let mem_current = fs::read_to_string(path.join("memory.current"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);

    let mem_inactive_file = read_memory_stat(path, "inactive_file");

    // memory.max → number or "max"
    let mem_max_str = fs::read_to_string(path.join("memory.max")).unwrap_or_default();
    let mem_max = match mem_max_str.trim() {
        "max" => -1i64,
        s => s.parse::<i64>().unwrap_or(-1),
    };

    Some(CgroupStats {
        usage_usec,
        cpu_quota,
        cpu_period,
        mem_current,
        mem_inactive_file,
        mem_max,
    })
}

/// One `<key> <value>` field of a cgroup's memory.stat, 0 when absent.
fn read_memory_stat(path: &Path, key: &str) -> u64 {
    fs::read_to_string(path.join("memory.stat"))
        .ok()
        .and_then(|stat| {
            stat.lines()
                .filter_map(|line| line.split_once(' '))
                .find(|(k, _)| *k == key)
                .and_then(|(_, v)| v.trim().parse::<u64>().ok())
        })
        .unwrap_or(0)
}

fn read_cgroup_v1_files(path: &Path) -> Option<CgroupStats> {
    // cpuacct.usage is in nanoseconds → convert to microseconds
    let usage_usec = fs::read_to_string(path.join("cpuacct.usage"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|ns| ns / 1000)
        .unwrap_or(0);

    // cpu.cfs_quota_us (-1 = no limit), cpu.cfs_period_us
    let cpu_quota = fs::read_to_string(path.join("cpu.cfs_quota_us"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(-1);
    let cpu_period = fs::read_to_string(path.join("cpu.cfs_period_us"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(100000);

    // Memory: derive memory path from cpu path
    // /sys/fs/cgroup/cpu,cpuacct/kubepods/... → /sys/fs/cgroup/memory/kubepods/...
    let path_str = path.to_str().unwrap_or("");
    let mem_path = if path_str.contains("/cpu,cpuacct/") {
        Some(path_str.replacen("/cpu,cpuacct/", "/memory/", 1))
    } else if path_str.contains("/cpu/") {
        Some(path_str.replacen("/cpu/", "/memory/", 1))
    } else {
        None
    };

    let (mem_current, mem_inactive_file, mem_max) = if let Some(ref mp) = mem_path {
        let mp = Path::new(mp);
        let current = fs::read_to_string(mp.join("memory.usage_in_bytes"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let max = fs::read_to_string(mp.join("memory.limit_in_bytes"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|v| {
                // v1 uses a very large number for "no limit" (typically >= 2^60)
                if v > (1u64 << 60) {
                    -1i64
                } else {
                    v as i64
                }
            })
            .unwrap_or(-1);
        (current, read_memory_stat(mp, "total_inactive_file"), max)
    } else {
        (0, 0, -1)
    };

    Some(CgroupStats {
        usage_usec,
        cpu_quota,
        cpu_period,
        mem_current,
        mem_inactive_file,
        mem_max,
    })
}

// --- Docker socket query ---

/// Container ids of k8s containers → (pod_name, namespace), and the ids of
/// every running container listed.
type Listing = (HashMap<String, (String, String)>, HashSet<String>);

/// Query Docker daemon for running containers and extract container_id → (pod_name, namespace).
/// Uses raw HTTP over Unix socket — no external dependencies.
/// Tries the default socket first, falls back to the VM's raw socket on Docker Desktop
/// where the proxy socket filters container visibility.
fn query_docker_containers() -> Listing {
    // Try default socket first
    let result = query_docker_socket("/var/run/docker.sock");
    if !result.0.is_empty() {
        return result;
    }

    // Fallback: Docker Desktop's raw VM socket (bypasses proxy filtering)
    // Accessible because k3s container runs with --pid=host
    let raw_socket = Path::new("/proc/1/root/run/docker.sock");
    if raw_socket.exists() {
        return query_docker_socket(raw_socket.to_str().unwrap_or_default());
    }

    Listing::default()
}

fn query_docker_socket(socket_path: &str) -> Listing {
    let mut stream = match UnixStream::connect(socket_path) {
        Ok(s) => s,
        Err(_) => return Listing::default(),
    };

    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));

    let request = b"GET /containers/json HTTP/1.0\r\nHost: localhost\r\n\r\n";
    if stream.write_all(request).is_err() {
        return Listing::default();
    }

    let mut response = Vec::new();
    if stream.read_to_end(&mut response).is_err() {
        return Listing::default();
    }

    let response_str = String::from_utf8_lossy(&response);

    let body = match response_str.find("\r\n\r\n") {
        Some(pos) => &response_str[pos + 4..],
        None => return Listing::default(),
    };

    parse_container_list(body)
}

/// Extract container Id and Names from Docker API JSON response.
/// Minimal parser — no serde, handles the specific Docker list format.
fn parse_container_list(body: &str) -> Listing {
    let mut map = HashMap::new();
    let mut ids = HashSet::new();
    let mut pos = 0;

    while pos < body.len() {
        // Find next "Id":"
        let id_marker = match body[pos..].find("\"Id\":\"") {
            Some(p) => pos + p,
            None => break,
        };
        let id_start = id_marker + 6;
        let id_end = match body[id_start..].find('"') {
            Some(p) => id_start + p,
            None => break,
        };
        let container_id = &body[id_start..id_end];
        ids.insert(container_id.to_string());

        // Find "Names":[" after this Id (within the same object)
        let search_end = body[id_end..]
            .find("\"Id\":\"")
            .map_or(body.len(), |p| id_end + p);
        let search_region = &body[id_end..search_end];

        if let Some(names_offset) = search_region.find("\"Names\":[\"") {
            let name_start = id_end + names_offset + 10;
            if let Some(name_end_offset) = body[name_start..].find('"') {
                let name_end = name_start + name_end_offset;
                let container_name = body[name_start..name_end].trim_start_matches('/');

                // Parse k8s container name: k8s_{container}_{pod}_{ns}_{uid}_{attempt}
                // Skip pause containers (k8s_POD_)
                if container_name.starts_with("k8s_") && !container_name.starts_with("k8s_POD_") {
                    let parts: Vec<&str> = container_name.splitn(5, '_').collect();
                    if parts.len() >= 4 {
                        map.insert(
                            container_id.to_string(),
                            (parts[2].to_string(), parts[3].to_string()),
                        );
                    }
                }
            }
        }

        pos = id_end + 1;
    }

    (map, ids)
}

// --- JSON output ---

fn build_json(
    ts: u64,
    cgroups: &HashMap<String, CgroupStats>,
    docker_names: &HashMap<String, (String, String)>,
) -> String {
    // Pre-allocate reasonable capacity
    let mut out = String::with_capacity(256 + cgroups.len() * 180);
    out.push_str("{\"ts\":");
    push_u64(&mut out, ts);
    out.push_str(",\"containers\":[");

    let mut first = true;
    for (cid, stats) in cgroups {
        let (pod, ns) = docker_names
            .get(cid.as_str())
            .map(|(p, n)| (p.as_str(), n.as_str()))
            .unwrap_or(("_unknown", "_unknown"));

        if !first {
            out.push(',');
        }
        first = false;

        out.push_str("{\"id\":\"");
        out.push_str(cid);
        out.push_str("\",\"pod\":\"");
        push_json_escaped(&mut out, pod);
        out.push_str("\",\"ns\":\"");
        push_json_escaped(&mut out, ns);
        out.push_str("\",\"cpu\":");
        push_u64(&mut out, stats.usage_usec);
        out.push_str(",\"cq\":");
        push_i64(&mut out, stats.cpu_quota);
        out.push_str(",\"cp\":");
        push_u64(&mut out, stats.cpu_period);
        out.push_str(",\"mem\":");
        push_u64(&mut out, stats.mem_current);
        out.push_str(",\"mif\":");
        push_u64(&mut out, stats.mem_inactive_file);
        out.push_str(",\"ml\":");
        push_i64(&mut out, stats.mem_max);
        out.push('}');
    }

    out.push_str("]}");
    out
}

fn push_u64(s: &mut String, v: u64) {
    use std::fmt::Write;
    let _ = write!(s, "{}", v);
}

fn push_i64(s: &mut String, v: i64) {
    use std::fmt::Write;
    let _ = write!(s, "{}", v);
}

/// Escape minimal JSON special characters in pod/namespace names.
fn push_json_escaped(s: &mut String, v: &str) {
    for ch in v.chars() {
        match ch {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            '\n' => s.push_str("\\n"),
            _ => s.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_names_pod_containers_and_keeps_every_id() {
        let body = r#"[{"Id":"aaa","Names":["/k8s_app_web-1_shop_uid_0"],"ImageID":"sha"},
            {"Id":"bbb","Names":["/k8s_POD_web-1_shop_uid_0"]},
            {"Id":"ccc","Names":["/registry"]}]"#;
        let (names, ids) = parse_container_list(body);
        assert_eq!(
            names.get("aaa"),
            Some(&("web-1".to_string(), "shop".to_string()))
        );
        assert_eq!(names.len(), 1);
        // Pause and non-k8s containers are listed too, so they don't count
        // as new on the next sample
        assert_eq!(ids, HashSet::from(["aaa", "bbb", "ccc"].map(String::from)));
    }
}
