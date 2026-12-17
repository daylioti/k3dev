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
//! `--watch` keeps running and prints one sample a line every SECS seconds
//! (fractions allowed), so a host that wants a steady stream starts one exec
//! instead of one per sample. A line on stdin asks for a sample at once, so a
//! host can sample exactly when a measured window opens or closes. It asks
//! Docker for container names only when a container it hasn't seen listed
//! shows up, and exits when its stdin reaches EOF: Docker closes an exec's
//! stdin once the client that started it disconnects, so it can't outlive its
//! reader.
//!
//! `--version` prints `k3dev-agent {VERSION}` so the host side can detect an
//! outdated agent baked into a prebuilt image and reinstall a fresh one.
//!
//! Output format:
//! {"ts":<usec>,"rq":true,
//!  "containers":[{"id":"...","pod":"...","ns":"...","cpu":<usec>,"cq":<quota>,"cp":<period>,
//!                 "mem":<bytes>,"mif":<bytes>,"ml":<bytes>,"thr":<usec>,"nrp":<n>,"nrt":<n>,"pd":"<pod dir>",
//!                 "at":<n>},...],
//!  "root":{<group>},"kp":{<group>},
//!  "pods":[{"dir":"<pod dir>","pod":"...","ns":"...",<group>,"rx":<bytes>,"tx":<bytes>},...]}
//!
//! `ts` is the wall clock when the agent started, counted on from there, so
//! setting the clock doesn't move it. `rq` is there only on a sample a line on
//! stdin asked for, and `"nl":true` only while Docker hasn't answered yet, so
//! nothing has a name.
//!
//! Container fields: cpu=usage_usec, cq=cpu_quota(-1=no
//! limit), cp=cpu_period, mem=memory_current, mif=inactive_file (page cache
//! the kernel can reclaim), ml=memory_max(-1=no limit), thr=throttled_usec,
//! nrp=nr_periods, nrt=nr_throttled, pd=the pod cgroup it sits in, at=kubelet
//! restart attempt.
//!
//! `root` is the cluster's cgroup (every pod and the server container), `kp`
//! the pods' subtree under it, `pods` each pod's own cgroup (all its
//! containers, pause included). A group holds cumulative counters (cpu, thr,
//! nrp, nrt, rd/wr = io bytes read/written, oom = OOM kills) and gauges (mem,
//! mif, pk = memory peak since the previous sample, `--watch` only). rx/tx are
//! the pod's network namespace counters, every interface but lo. -1 marks a
//! value this kernel or cgroup version doesn't provide, one that couldn't be
//! read, or a pod sharing the node's network namespace.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Agent protocol version. Bump whenever the CLI contract or output format
/// changes so the host can replace an older agent shipped in a prebuilt image.
const VERSION: &str = "6";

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
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|&s| s > 0.0 && s.is_finite())
            else {
                eprintln!("usage: k3dev-agent --watch SECS [cgroup-root]");
                std::process::exit(2);
            };
            watch(Duration::from_secs_f64(secs), &cgroup_root(args.get(2)));
        }
        _ => {
            let ts = now_usec();
            let collected = collect(&cgroup_root(args.first()), None);
            let listing = query_docker_containers();
            let json = build_json(ts, false, &collected, listing.as_ref());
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

/// One sample a line every `period`, and one at once for each line on stdin,
/// until stdin reaches EOF or stdout fails.
fn watch(period: Duration, cgroup_root: &str) {
    let (requests, requested) = mpsc::channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        loop {
            line.clear();
            match stdin.lock().read_line(&mut line) {
                Ok(n) if n > 0 => {
                    if requests.send(()).is_err() {
                        return;
                    }
                }
                // EOF or error: dropping the sender ends the loop below
                _ => return,
            }
        }
    });

    // None until Docker answers for the first time
    let mut listing: Option<Listing> = None;
    let mut peaks = PeakTracker::default();
    let mut stdout = std::io::stdout();
    // Wall time once, then a clock that can't be set: a step of the wall
    // clock would otherwise stretch, shrink or drop intervals
    let (epoch, started) = (now_usec(), Instant::now());
    let mut asked = false;
    loop {
        let ts = epoch + started.elapsed().as_micros() as u64;
        let collected = collect(cgroup_root, Some(&mut peaks));
        // Container ids are never reused, so only a new one needs a new
        // listing. Without an answer the names known so far still hold.
        let complete = listing
            .as_ref()
            .is_some_and(|l| collected.containers.keys().all(|id| l.ids.contains(id)));
        if !complete {
            listing = query_docker_containers().or(listing);
        }
        let mut line = build_json(ts, asked, &collected, listing.as_ref());
        line.push('\n');
        if stdout
            .write_all(line.as_bytes())
            .and_then(|()| stdout.flush())
            .is_err()
        {
            return;
        }
        asked = match requested.recv_timeout(period) {
            Ok(()) => true,
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => return,
        };
    }
}

// --- Cgroup collection ---

/// One container's cgroup
struct CgroupStats {
    usage_usec: u64,
    cpu_quota: i64, // -1 = no limit ("max")
    cpu_period: u64,
    mem_current: u64,
    mem_inactive_file: u64,
    mem_max: i64, // -1 = no limit ("max")
    nr_periods: u64,
    nr_throttled: u64,
    throttled_usec: u64,
    /// Name of the pod cgroup directory it sits in, empty outside a pod
    pod_dir: String,
}

/// Counters and gauges of a cgroup that holds others: the cluster root, the
/// pods' subtree, a pod. -1 = not available.
struct Group {
    cpu: u64,
    thr: u64,
    nrp: u64,
    nrt: u64,
    mem: u64,
    mif: u64,
    pk: i64,
    rd: i64,
    wr: i64,
    oom: i64,
}

impl Default for Group {
    fn default() -> Self {
        Self {
            cpu: 0,
            thr: 0,
            nrp: 0,
            nrt: 0,
            mem: 0,
            mif: 0,
            pk: -1,
            rd: -1,
            wr: -1,
            oom: -1,
        }
    }
}

struct PodStats {
    dir: String,
    group: Group,
    /// Network namespace bytes (rx, tx); None when shared with the node
    net: Option<(u64, u64)>,
}

#[derive(Default)]
struct Collected {
    containers: HashMap<String, CgroupStats>,
    pods: Vec<PodStats>,
    root: Group,
    kp: Group,
}

/// Fields of cpu.stat used here. v2 names; v1's throttled_time (ns) is
/// converted by the caller.
#[derive(Default)]
struct CpuStat {
    usage_usec: u64,
    nr_periods: u64,
    nr_throttled: u64,
    throttled_usec: u64,
}

fn parse_cpu_stat(text: &str) -> CpuStat {
    let mut cpu = CpuStat::default();
    for (key, value) in text.lines().filter_map(|l| l.split_once(' ')) {
        let Ok(value) = value.trim().parse::<u64>() else {
            continue;
        };
        match key {
            "usage_usec" => cpu.usage_usec = value,
            "nr_periods" => cpu.nr_periods = value,
            "nr_throttled" => cpu.nr_throttled = value,
            "throttled_usec" => cpu.throttled_usec = value,
            // cgroup v1, nanoseconds
            "throttled_time" => cpu.throttled_usec = value / 1000,
            _ => {}
        }
    }
    cpu
}

/// Bytes read and written, summed over devices
fn parse_io_stat(text: &str) -> (u64, u64) {
    let mut read = 0u64;
    let mut written = 0u64;
    for field in text.split_whitespace() {
        if let Some(v) = field.strip_prefix("rbytes=") {
            read = read.saturating_add(v.parse().unwrap_or(0));
        } else if let Some(v) = field.strip_prefix("wbytes=") {
            written = written.saturating_add(v.parse().unwrap_or(0));
        }
    }
    (read, written)
}

/// `oom_kill` from memory.events
fn parse_oom_kill(text: &str) -> Option<u64> {
    text.lines()
        .filter_map(|l| l.split_once(' '))
        .find(|(k, _)| *k == "oom_kill")
        .and_then(|(_, v)| v.trim().parse().ok())
}

/// Received and transmitted bytes of every interface but loopback, from
/// /proc/<pid>/net/dev
fn parse_net_dev(text: &str) -> (u64, u64) {
    let mut rx = 0u64;
    let mut tx = 0u64;
    for (iface, counters) in text.lines().filter_map(|l| l.split_once(':')) {
        if iface.trim() == "lo" {
            continue;
        }
        let fields: Vec<u64> = counters
            .split_whitespace()
            .filter_map(|f| f.parse().ok())
            .collect();
        if fields.len() >= 16 {
            rx = rx.saturating_add(fields[0]);
            tx = tx.saturating_add(fields[8]);
        }
    }
    (rx, tx)
}

/// memory.peak of each cgroup, opened once and reset after every read, so a
/// read is the highest usage since the previous one. Resetting through a file
/// descriptor (Linux 6.12+) affects only that descriptor: other readers still
/// see the cgroup's lifetime peak. Where it can't be reset, the peak is
/// reported unavailable rather than as the lifetime value.
#[derive(Default)]
struct PeakTracker {
    /// None: this cgroup's peak can't be tracked
    files: HashMap<PathBuf, Option<fs::File>>,
    seen: HashSet<PathBuf>,
    /// The first sample is done, so a cgroup not seen before is new
    started: bool,
}

impl PeakTracker {
    fn read(&mut self, dir: &Path) -> i64 {
        self.seen.insert(dir.to_path_buf());
        // A new cgroup's lifetime peak is its peak since the last sample
        let is_new = self.started;
        let entry = self
            .files
            .entry(dir.to_path_buf())
            .or_insert_with(|| open_peak(&dir.join("memory.peak"), !is_new));
        let Some(file) = entry else {
            return -1;
        };
        match read_and_reset(file) {
            Some(peak) => peak as i64,
            None => {
                *entry = None;
                -1
            }
        }
    }

    /// Close the files of cgroups not read since the last prune (gone)
    fn prune(&mut self) {
        let seen = std::mem::take(&mut self.seen);
        self.files.retain(|path, _| seen.contains(path));
        self.started = true;
    }
}

fn open_peak(path: &Path, reset: bool) -> Option<fs::File> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .ok()?;
    if reset {
        file.write_all(b"reset\n").ok()?;
    }
    Some(file)
}

fn read_and_reset(file: &mut fs::File) -> Option<u64> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    let peak = text.trim().parse().ok()?;
    file.write_all(b"reset\n").ok()?;
    Some(peak)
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

fn collect(cgroup_root: &str, peaks: Option<&mut PeakTracker>) -> Collected {
    if is_cgroup_v2() {
        let base = format!("/sys/fs/cgroup/{}", cgroup_root);
        return collect_at(Path::new(&base), true, peaks);
    }
    // cgroup v1: cpu stats under cpu,cpuacct (or cpu), memory under memory
    let cpuacct_base = format!("/sys/fs/cgroup/cpu,cpuacct/{}", cgroup_root);
    let cpu_only_base = format!("/sys/fs/cgroup/cpu/{}", cgroup_root);
    if Path::new(&cpuacct_base).exists() {
        collect_at(Path::new(&cpuacct_base), false, peaks)
    } else {
        collect_at(Path::new(&cpu_only_base), false, peaks)
    }
}

/// Everything under the cluster's cgroup `base`; on v1, `base` is in the cpu
/// hierarchy and memory is read from the matching memory directory.
fn collect_at(base: &Path, v2: bool, mut peaks: Option<&mut PeakTracker>) -> Collected {
    let mut out = Collected::default();
    if !base.exists() {
        return out;
    }
    let shared = shared_netns();
    out.root = read_group(base, v2, peaks.as_deref_mut());

    let mut subtrees = Vec::new();
    if let Ok(entries) = fs::read_dir(base) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("kubepods"))
            {
                subtrees.push(path);
            }
        }
    }
    let groups: Vec<Group> = subtrees
        .iter()
        .map(|path| read_group(path, v2, peaks.as_deref_mut()))
        .collect();
    out.kp = sum_groups(&groups);

    walk(base, v2, None, &shared, &mut out, &mut peaks);
    if let Some(peaks) = peaks {
        peaks.prune();
    }
    out
}

/// Kubelet normally makes one pods' subtree; any others add up
fn sum_groups(groups: &[Group]) -> Group {
    let optional = |field: fn(&Group) -> i64| {
        if groups.is_empty() || groups.iter().any(|g| field(g) < 0) {
            -1
        } else {
            groups.iter().map(field).sum()
        }
    };
    Group {
        cpu: groups.iter().map(|g| g.cpu).sum(),
        thr: groups.iter().map(|g| g.thr).sum(),
        nrp: groups.iter().map(|g| g.nrp).sum(),
        nrt: groups.iter().map(|g| g.nrt).sum(),
        mem: groups.iter().map(|g| g.mem).sum(),
        mif: groups.iter().map(|g| g.mif).sum(),
        // Peaks of separate subtrees don't add up
        pk: match groups {
            [g] => g.pk,
            _ => -1,
        },
        rd: optional(|g| g.rd),
        wr: optional(|g| g.wr),
        oom: optional(|g| g.oom),
    }
}

fn is_pod_dir(name: &str) -> bool {
    // cgroupfs: pod<uid>; systemd: kubepods-burstable-pod<uid>.slice
    name.starts_with("pod") || name.contains("-pod")
}

fn walk(
    dir: &Path,
    v2: bool,
    pod: Option<&str>,
    shared: &[PathBuf],
    out: &mut Collected,
    peaks: &mut Option<&mut PeakTracker>,
) {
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

        // Pod, QoS class, and the inner `kubepods` directory kubelet creates
        // under its --cgroup-root — recurse. Nothing else, so we never walk
        // unrelated parts of the host hierarchy.
        if is_pod_dir(name) {
            out.pods.push(PodStats {
                dir: name.to_string(),
                group: read_group(&path, v2, peaks.as_deref_mut()),
                net: pod_net(&path, shared),
            });
            walk(&path, v2, Some(name), shared, out, peaks);
        } else if name == "burstable"
            || name == "besteffort"
            || name == "guaranteed"
            || name.starts_with("kubepods")
        {
            walk(&path, v2, pod, shared, out, peaks);
        } else if let Some(cg) = read_container(&path, v2, pod.unwrap_or_default()) {
            // Container cgroup directory — read stats
            out.containers.insert(name.to_string(), cg);
        }
    }
}

fn read_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The memory hierarchy's directory for a v1 cpu-hierarchy directory
/// (/sys/fs/cgroup/cpu,cpuacct/kubepods/... → /sys/fs/cgroup/memory/kubepods/...)
fn v1_memory_dir(cpu_dir: &Path) -> Option<PathBuf> {
    let path = cpu_dir.to_str()?;
    let mem = if path.contains("/cpu,cpuacct/") {
        path.replacen("/cpu,cpuacct/", "/memory/", 1)
    } else if path.contains("/cpu/") {
        path.replacen("/cpu/", "/memory/", 1)
    } else {
        return None;
    };
    Some(PathBuf::from(mem))
}

fn read_group(dir: &Path, v2: bool, peaks: Option<&mut PeakTracker>) -> Group {
    if v2 {
        let cpu = parse_cpu_stat(&fs::read_to_string(dir.join("cpu.stat")).unwrap_or_default());
        let (rd, wr) = match fs::read_to_string(dir.join("io.stat")) {
            Ok(text) => {
                let (r, w) = parse_io_stat(&text);
                (r as i64, w as i64)
            }
            Err(_) => (-1, -1),
        };
        Group {
            cpu: cpu.usage_usec,
            thr: cpu.throttled_usec,
            nrp: cpu.nr_periods,
            nrt: cpu.nr_throttled,
            mem: read_u64(&dir.join("memory.current")).unwrap_or(0),
            mif: read_memory_stat(dir, "inactive_file"),
            pk: peaks.map_or(-1, |p| p.read(dir)),
            rd,
            wr,
            oom: fs::read_to_string(dir.join("memory.events"))
                .ok()
                .and_then(|t| parse_oom_kill(&t))
                .map_or(-1, |n| n as i64),
        }
    } else {
        let cpu = parse_cpu_stat(&fs::read_to_string(dir.join("cpu.stat")).unwrap_or_default());
        let mem = v1_memory_dir(dir);
        Group {
            cpu: read_u64(&dir.join("cpuacct.usage")).unwrap_or(0) / 1000,
            thr: cpu.throttled_usec,
            nrp: cpu.nr_periods,
            nrt: cpu.nr_throttled,
            mem: mem
                .as_deref()
                .and_then(|m| read_u64(&m.join("memory.usage_in_bytes")))
                .unwrap_or(0),
            mif: mem
                .as_deref()
                .map_or(0, |m| read_memory_stat(m, "total_inactive_file")),
            pk: -1,
            rd: -1,
            wr: -1,
            oom: -1,
        }
    }
}

/// The network namespace of the cgroups' processes that pods without their
/// own share: the agent's (the server container's, which host-network pods
/// join) and PID 1's
fn shared_netns() -> Vec<PathBuf> {
    ["/proc/self/ns/net", "/proc/1/ns/net"]
        .iter()
        .filter_map(|p| fs::read_link(p).ok())
        .collect()
}

/// A pod's network counters, from the namespace of a process in one of its
/// containers. Zero before its first process starts. None when it shares the
/// node's namespace (its counters would be the node's) or can't be read.
fn pod_net(pod_dir: &Path, shared: &[PathBuf]) -> Option<(u64, u64)> {
    let Some(pid) = first_pid(pod_dir) else {
        return Some((0, 0));
    };
    let netns = fs::read_link(format!("/proc/{}/ns/net", pid)).ok()?;
    if shared.contains(&netns) {
        return None;
    }
    let dev = fs::read_to_string(format!("/proc/{}/net/dev", pid)).ok()?;
    Some(parse_net_dev(&dev))
}

fn first_pid(pod_dir: &Path) -> Option<u32> {
    let pid_in = |dir: &Path| -> Option<u32> {
        fs::read_to_string(dir.join("cgroup.procs"))
            .ok()?
            .lines()
            .find_map(|l| l.trim().parse().ok())
    };
    if let Some(pid) = pid_in(pod_dir) {
        return Some(pid);
    }
    fs::read_dir(pod_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .find_map(|p| pid_in(&p))
}

/// A container's cgroup, or None for a directory that isn't one
fn read_container(path: &Path, v2: bool, pod_dir: &str) -> Option<CgroupStats> {
    if v2 {
        read_cgroup_v2_files(path, pod_dir)
    } else if path.join("cpuacct.usage").exists() {
        read_cgroup_v1_files(path, pod_dir)
    } else {
        None
    }
}

fn read_cgroup_v2_files(path: &Path, pod_dir: &str) -> Option<CgroupStats> {
    // cpu.stat → usage and throttling
    let cpu = parse_cpu_stat(&fs::read_to_string(path.join("cpu.stat")).ok()?);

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
    let mem_current = read_u64(&path.join("memory.current")).unwrap_or(0);

    let mem_inactive_file = read_memory_stat(path, "inactive_file");

    // memory.max → number or "max"
    let mem_max_str = fs::read_to_string(path.join("memory.max")).unwrap_or_default();
    let mem_max = match mem_max_str.trim() {
        "max" => -1i64,
        s => s.parse::<i64>().unwrap_or(-1),
    };

    Some(CgroupStats {
        usage_usec: cpu.usage_usec,
        cpu_quota,
        cpu_period,
        mem_current,
        mem_inactive_file,
        mem_max,
        nr_periods: cpu.nr_periods,
        nr_throttled: cpu.nr_throttled,
        throttled_usec: cpu.throttled_usec,
        pod_dir: pod_dir.to_string(),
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

fn read_cgroup_v1_files(path: &Path, pod_dir: &str) -> Option<CgroupStats> {
    // cpuacct.usage is in nanoseconds → convert to microseconds
    let usage_usec = read_u64(&path.join("cpuacct.usage"))
        .map(|ns| ns / 1000)
        .unwrap_or(0);

    // cpu.cfs_quota_us (-1 = no limit), cpu.cfs_period_us
    let cpu_quota = fs::read_to_string(path.join("cpu.cfs_quota_us"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(-1);
    let cpu_period = read_u64(&path.join("cpu.cfs_period_us")).unwrap_or(100000);
    let cpu = parse_cpu_stat(&fs::read_to_string(path.join("cpu.stat")).unwrap_or_default());

    let (mem_current, mem_inactive_file, mem_max) = if let Some(mp) = v1_memory_dir(path) {
        let current = read_u64(&mp.join("memory.usage_in_bytes")).unwrap_or(0);
        let max = read_u64(&mp.join("memory.limit_in_bytes"))
            .map(|v| {
                // v1 uses a very large number for "no limit" (typically >= 2^60)
                if v > (1u64 << 60) {
                    -1i64
                } else {
                    v as i64
                }
            })
            .unwrap_or(-1);
        (current, read_memory_stat(&mp, "total_inactive_file"), max)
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
        nr_periods: cpu.nr_periods,
        nr_throttled: cpu.nr_throttled,
        throttled_usec: cpu.throttled_usec,
        pod_dir: pod_dir.to_string(),
    })
}

// --- Docker socket query ---

/// What Docker says about the running containers
#[derive(Default)]
struct Listing {
    /// Pod containers by id: (pod, namespace, restart attempt)
    names: HashMap<String, (String, String, u32)>,
    /// Pause containers by id: (pod, namespace)
    sandboxes: HashMap<String, (String, String)>,
    /// Every container
    ids: HashSet<String>,
}

/// Query Docker daemon for running containers and what pod each belongs to;
/// None when it didn't answer.
/// Uses raw HTTP over Unix socket — no external dependencies.
/// Tries the default socket first, falls back to the VM's raw socket on Docker Desktop
/// where the proxy socket filters container visibility.
fn query_docker_containers() -> Option<Listing> {
    // Try default socket first
    let result = query_docker_socket("/var/run/docker.sock");
    if result.as_ref().is_some_and(|l| !l.names.is_empty()) {
        return result;
    }

    // Fallback: Docker Desktop's raw VM socket (bypasses proxy filtering)
    // Accessible because k3s container runs with --pid=host
    let raw_socket = Path::new("/proc/1/root/run/docker.sock");
    if raw_socket.exists() {
        return query_docker_socket(raw_socket.to_str().unwrap_or_default()).or(result);
    }

    result
}

fn query_docker_socket(socket_path: &str) -> Option<Listing> {
    let mut stream = UnixStream::connect(socket_path).ok()?;

    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));

    let request = b"GET /containers/json HTTP/1.0\r\nHost: localhost\r\n\r\n";
    stream.write_all(request).ok()?;

    let mut response = Vec::new();
    stream.read_to_end(&mut response).ok()?;
    parse_response(&String::from_utf8_lossy(&response))
}

/// The listing in an HTTP response, None when it is an error or cut short
fn parse_response(response: &str) -> Option<Listing> {
    let (head, body) = response.split_once("\r\n\r\n")?;
    let ok = head.split_whitespace().nth(1) == Some("200");
    (ok && body.trim_end().ends_with(']')).then(|| parse_container_list(body))
}

/// Extract container Id and Names from Docker API JSON response.
/// Minimal parser — no serde, handles the specific Docker list format.
fn parse_container_list(body: &str) -> Listing {
    let mut out = Listing::default();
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
        out.ids.insert(container_id.to_string());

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
                if container_name.starts_with("k8s_") {
                    let parts: Vec<&str> = container_name.splitn(5, '_').collect();
                    if parts.len() >= 4 && parts[1] == "POD" {
                        out.sandboxes.insert(
                            container_id.to_string(),
                            (parts[2].to_string(), parts[3].to_string()),
                        );
                    } else if parts.len() >= 4 {
                        // The last field is the attempt; k8s names have no '_'
                        let attempt = parts
                            .get(4)
                            .and_then(|rest| rest.rsplit('_').next())
                            .and_then(|a| a.parse().ok())
                            .unwrap_or(0);
                        out.names.insert(
                            container_id.to_string(),
                            (parts[2].to_string(), parts[3].to_string(), attempt),
                        );
                    }
                }
            }
        }

        pos = id_end + 1;
    }

    out
}

// --- JSON output ---

/// `requested`: this sample was asked for, rather than due. `listing` is None
/// when Docker never answered.
fn build_json(
    ts: u64,
    requested: bool,
    collected: &Collected,
    listing: Option<&Listing>,
) -> String {
    let cgroups = &collected.containers;
    // Pre-allocate reasonable capacity
    let mut out = String::with_capacity(512 + cgroups.len() * 220 + collected.pods.len() * 220);
    out.push_str("{\"ts\":");
    push_u64(&mut out, ts);
    if requested {
        out.push_str(",\"rq\":true");
    }
    if listing.is_none() {
        out.push_str(",\"nl\":true");
    }
    out.push_str(",\"containers\":[");

    // A pod cgroup takes its name from the containers in it. The pause
    // container is there for the pod's whole life, while its others come and
    // go (a crashed one waits to be restarted).
    let mut pod_names: HashMap<&str, (&str, &str)> = HashMap::new();

    let mut first = true;
    for (cid, stats) in cgroups {
        let name = listing.and_then(|l| l.names.get(cid.as_str()));
        let (pod, ns, attempt) = name
            .map(|(p, n, a)| (p.as_str(), n.as_str(), *a))
            .unwrap_or(("_unknown", "_unknown", 0));
        let in_pod = name.map(|(p, n, _)| (p, n)).or_else(|| {
            let sandbox = listing?.sandboxes.get(cid.as_str())?;
            Some((&sandbox.0, &sandbox.1))
        });
        if let Some((p, n)) = in_pod.filter(|_| !stats.pod_dir.is_empty()) {
            pod_names.insert(stats.pod_dir.as_str(), (p, n));
        }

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
        out.push_str(",\"thr\":");
        push_u64(&mut out, stats.throttled_usec);
        out.push_str(",\"nrp\":");
        push_u64(&mut out, stats.nr_periods);
        out.push_str(",\"nrt\":");
        push_u64(&mut out, stats.nr_throttled);
        out.push_str(",\"pd\":\"");
        push_json_escaped(&mut out, &stats.pod_dir);
        out.push_str("\",\"at\":");
        push_u64(&mut out, u64::from(attempt));
        out.push('}');
    }

    out.push_str("],\"root\":{");
    push_group(&mut out, &collected.root);
    out.push_str("},\"kp\":{");
    push_group(&mut out, &collected.kp);
    out.push_str("},\"pods\":[");

    for (i, pod) in collected.pods.iter().enumerate() {
        let (name, ns) = pod_names
            .get(pod.dir.as_str())
            .copied()
            .unwrap_or(("_unknown", "_unknown"));
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"dir\":\"");
        push_json_escaped(&mut out, &pod.dir);
        out.push_str("\",\"pod\":\"");
        push_json_escaped(&mut out, name);
        out.push_str("\",\"ns\":\"");
        push_json_escaped(&mut out, ns);
        out.push_str("\",");
        push_group(&mut out, &pod.group);
        let (rx, tx) = pod.net.map_or((-1, -1), |(r, t)| (r as i64, t as i64));
        out.push_str(",\"rx\":");
        push_i64(&mut out, rx);
        out.push_str(",\"tx\":");
        push_i64(&mut out, tx);
        out.push('}');
    }

    out.push_str("]}");
    out
}

/// A group's fields, without the braces
fn push_group(out: &mut String, g: &Group) {
    out.push_str("\"cpu\":");
    push_u64(out, g.cpu);
    out.push_str(",\"thr\":");
    push_u64(out, g.thr);
    out.push_str(",\"nrp\":");
    push_u64(out, g.nrp);
    out.push_str(",\"nrt\":");
    push_u64(out, g.nrt);
    out.push_str(",\"mem\":");
    push_u64(out, g.mem);
    out.push_str(",\"mif\":");
    push_u64(out, g.mif);
    out.push_str(",\"pk\":");
    push_i64(out, g.pk);
    out.push_str(",\"rd\":");
    push_i64(out, g.rd);
    out.push_str(",\"wr\":");
    push_i64(out, g.wr);
    out.push_str(",\"oom\":");
    push_i64(out, g.oom);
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
            {"Id":"ccc","Names":["/registry"]},
            {"Id":"ddd","Names":["/k8s_app_web-2_shop_uid2_3"]}]"#;
        let Listing {
            names,
            sandboxes,
            ids,
        } = parse_container_list(body);
        assert_eq!(
            names.get("aaa"),
            Some(&("web-1".to_string(), "shop".to_string(), 0))
        );
        // The kubelet's attempt: the container restarted three times
        assert_eq!(
            names.get("ddd"),
            Some(&("web-2".to_string(), "shop".to_string(), 3))
        );
        assert_eq!(names.len(), 2);
        assert_eq!(
            sandboxes,
            HashMap::from([("bbb".to_string(), ("web-1".to_string(), "shop".to_string()))])
        );
        // Pause and non-k8s containers are listed too, so they don't count
        // as new on the next sample
        assert_eq!(
            ids,
            HashSet::from(["aaa", "bbb", "ccc", "ddd"].map(String::from))
        );
    }

    #[test]
    fn a_failed_listing_is_not_an_empty_one() {
        assert!(parse_response("").is_none());
        assert!(parse_response("HTTP/1.0 500 Internal Server Error\r\n\r\n{}").is_none());
        // Cut short
        assert!(parse_response("HTTP/1.0 200 OK\r\n\r\n[{\"Id\":\"a\"").is_none());
        let empty = parse_response("HTTP/1.0 200 OK\r\nServer: x\r\n\r\n[]\n").unwrap();
        assert!(empty.ids.is_empty());
    }

    #[test]
    fn a_pod_keeps_its_name_while_only_its_pause_container_runs() {
        let root = std::env::temp_dir().join(format!("k3dev-agent-pause-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fake_group(&root.join("kubepods/burstable/pod1"), 6000, 600);
        fake_group(&root.join("kubepods/burstable/pod1/pause"), 10, 10);
        let collected = collect_at(&root, true, None);
        let _ = fs::remove_dir_all(&root);
        let listing = Listing {
            sandboxes: HashMap::from([(
                "pause".to_string(),
                ("web".to_string(), "shop".to_string()),
            )]),
            ..Listing::default()
        };
        let json = build_json(42, false, &collected, Some(&listing));
        assert!(
            json.contains(r#""pods":[{"dir":"pod1","pod":"web","ns":"shop""#),
            "{json}"
        );
        // Not an app container, so the container itself stays unnamed
        assert!(json.contains(r#""id":"pause","pod":"_unknown""#), "{json}");
    }

    #[test]
    fn parses_cpu_stat_throttling() {
        let stat = "usage_usec 5000\nuser_usec 4000\nsystem_usec 1000\n\
                    nr_periods 40\nnr_throttled 10\nthrottled_usec 250000\n";
        let cpu = parse_cpu_stat(stat);
        assert_eq!(cpu.usage_usec, 5000);
        assert_eq!(cpu.nr_periods, 40);
        assert_eq!(cpu.nr_throttled, 10);
        assert_eq!(cpu.throttled_usec, 250000);
    }

    #[test]
    fn sums_io_stat_bytes() {
        let stat = "8:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0\n\
                    259:0 rbytes=30 wbytes=40 rios=3 wios=4 dbytes=0 dios=0\n";
        assert_eq!(parse_io_stat(stat), (130, 240));
    }

    #[test]
    fn parses_oom_kill() {
        let events = "low 0\nhigh 0\nmax 3\noom 2\noom_kill 2\noom_group_kill 0\n";
        assert_eq!(parse_oom_kill(events), Some(2));
        assert_eq!(parse_oom_kill("low 0\n"), None);
    }

    #[test]
    fn sums_net_dev_without_lo() {
        let dev = "Inter-|   Receive                                                |  Transmit\n \
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    \
lo:    5000      50    0    0    0     0          0         0     5000      50    0    0    0     0       0          0\n  \
eth0: 1000000    800    0    0    0     0          0         0   250000     600    0    0    0     0       0          0\n";
        assert_eq!(parse_net_dev(dev), (1_000_000, 250_000));
    }

    /// A cgroup directory with the files a v2 cgroup has
    fn fake_group(dir: &Path, cpu: u64, mem: u64) {
        fs::create_dir_all(dir).unwrap();
        let files = [
            (
                "cpu.stat",
                format!("usage_usec {cpu}\nnr_periods 0\nnr_throttled 0\nthrottled_usec 0\n"),
            ),
            ("cpu.max", "max 100000\n".to_string()),
            ("memory.current", format!("{mem}\n")),
            ("memory.max", "max\n".to_string()),
            ("memory.stat", "inactive_file 10\n".to_string()),
            (
                "io.stat",
                "8:0 rbytes=7 wbytes=9 rios=1 wios=1\n".to_string(),
            ),
            ("memory.events", "oom_kill 0\n".to_string()),
        ];
        for (name, content) in files {
            fs::write(dir.join(name), content).unwrap();
        }
    }

    #[test]
    fn json_has_root_kp_and_pods() {
        let root = std::env::temp_dir().join(format!("k3dev-agent-tree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fake_group(&root, 9000, 900);
        fake_group(&root.join("kubepods"), 6000, 600);
        fake_group(&root.join("kubepods/burstable"), 6000, 600);
        fake_group(&root.join("kubepods/burstable/pod123"), 6000, 600);
        fake_group(&root.join("kubepods/burstable/pod123/c1"), 5000, 500);
        fake_group(&root.join("serverid"), 3000, 300);

        let collected = collect_at(&root, true, None);
        let listing = Listing {
            names: HashMap::from([("c1".to_string(), ("web".to_string(), "shop".to_string(), 2))]),
            ..Listing::default()
        };
        let json = build_json(42, false, &collected, Some(&listing));
        assert!(!json.contains("rq"), "{json}");
        assert!(!json.contains("nl"), "{json}");
        assert!(build_json(42, true, &collected, Some(&listing))
            .starts_with(r#"{"ts":42,"rq":true,"containers""#));
        // Docker never answered
        let unnamed = build_json(42, false, &collected, None);
        assert!(unnamed.starts_with(r#"{"ts":42,"nl":true,"containers""#));
        assert!(
            unnamed.contains(r#""dir":"pod123","pod":"_unknown""#),
            "{unnamed}"
        );
        let _ = fs::remove_dir_all(&root);

        assert!(json.contains(r#""root":{"cpu":9000,"#), "{json}");
        assert!(json.contains(r#""kp":{"cpu":6000,"#), "{json}");
        assert!(
            json.contains(r#""pods":[{"dir":"pod123","pod":"web","ns":"shop","cpu":6000,"#),
            "{json}"
        );
        // No process in the pod yet, so it has sent and received nothing
        assert!(json.contains(r#""rx":0,"tx":0"#), "{json}");
        assert!(json.contains(r#""pd":"pod123","at":2"#), "{json}");
        assert!(json.contains(r#""rd":7,"wr":9,"oom":0"#), "{json}");
        // Not a resettable kernel file here, and no tracker in one-shot mode
        assert!(json.contains(r#""pk":-1"#), "{json}");
    }

    #[test]
    fn peak_tracker_reports_unavailable_for_a_plain_file() {
        let dir = std::env::temp_dir().join(format!("k3dev-agent-peak-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("memory.peak"), "123\n").unwrap();
        let mut peaks = PeakTracker::default();
        let first = peaks.read(&dir);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(first, -1);
    }

    #[test]
    fn a_cgroup_created_while_watching_keeps_its_startup_peak() {
        let root = std::env::temp_dir().join(format!("k3dev-agent-new-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut peaks = PeakTracker::default();
        // The first sample has been taken
        peaks.prune();
        fs::write(root.join("memory.peak"), "900\n").unwrap();
        let first = peaks.read(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(first, 900);
    }
}
