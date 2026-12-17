//! Recordings on disk: one directory per recording under
//! `~/.k3dev/recordings/<cluster>/<id>/`, holding `meta.json` (what was asked
//! and the recorder's status), `samples.jsonl` (one interval a line) and
//! `report.json` (the report, rewritten while recording).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::intervals::Interval;
use super::report::{self, Report};
use crate::cluster::ClusterConfig;

/// Version of the files' format, written into meta.json and report.json
pub const FORMAT_VERSION: u32 = 1;

/// What a recording collects. Each adds its own section to the report;
/// starting, stopping and listing recordings don't depend on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Collector {
    /// CPU, memory, throttling, network and disk I/O per workload
    Resources,
}

impl Collector {
    pub const ALL: [Collector; 1] = [Collector::Resources];

    pub fn name(&self) -> &'static str {
        match self {
            Collector::Resources => "resources",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == name.trim())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// The recorder is getting ready (agent, first sample)
    Starting,
    Recording,
    Done,
    Failed,
    /// The recorder died while recording; what it wrote still reports
    Interrupted,
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Starting => "starting",
            Status::Recording => "recording",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Interrupted => "interrupted",
        }
    }

    /// Starting or recording
    pub fn is_active(&self) -> bool {
        matches!(self, Status::Starting | Status::Recording)
    }
}

/// Where the numbers come from, fixed when the recording is created so the
/// recorder needs no config file
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Target {
    /// The k3s server container the agent runs in
    pub container: String,
    /// Kubelet cgroup root of the cluster, e.g. `/kubepods-dev`
    pub cgroup_root: String,
    pub kubeconfig: Option<String>,
    pub context: Option<String>,
    pub cpu_limit_millicores: Option<u64>,
    pub memory_limit_bytes: Option<u64>,
}

/// The command a recording was timed to (`k3dev record run`)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandInfo {
    pub argv: Vec<String>,
    pub exit_code: Option<i32>,
}

/// A few numbers for lists, kept in meta.json so listing reads no reports
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Headline {
    pub duration_secs: f64,
    /// Cluster CPU, cores
    pub cpu_avg: f64,
    /// Cluster working set, bytes
    pub mem_max: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub version: u32,
    pub id: String,
    pub name: Option<String>,
    pub cluster: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    pub collectors: Vec<Collector>,
    pub interval_ms: u64,
    pub duration_ms: Option<u64>,
    pub created_at: DateTime<Utc>,
    /// Time of the sample that opened the window
    pub started_at: Option<DateTime<Utc>>,
    /// Time of the sample that closed it
    pub ended_at: Option<DateTime<Utc>>,
    /// CPUs of the machine the cluster runs on
    pub host_cpus: Option<f64>,
    pub target: Target,
    pub status: Status,
    /// The recorder's process, while it runs
    pub pid: Option<u32>,
    pub error: Option<String>,
    pub command: Option<CommandInfo>,
    pub summary: Option<Headline>,
    /// What to know when reading the numbers, for the report
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// `~/.k3dev/recordings`
pub fn root_dir() -> PathBuf {
    ClusterConfig::state_dir().join("recordings")
}

/// A recording on disk
#[derive(Debug, Clone)]
pub struct Recording {
    pub dir: PathBuf,
    pub meta: Meta,
}

impl Recording {
    /// Allocate an id and directory for `meta` under `root`, and save it.
    /// Ids are the creation time plus the name, so they sort by time.
    pub fn create_in(root: &Path, mut meta: Meta) -> Result<Recording> {
        let cluster_dir = root.join(safe_name(&meta.cluster));
        std::fs::create_dir_all(&cluster_dir)
            .with_context(|| format!("Failed to create {}", cluster_dir.display()))?;
        let stamp = meta
            .created_at
            .with_timezone(&chrono::Local)
            .format("%Y%m%d-%H%M%S");
        let base = match meta.name.as_deref().map(safe_name) {
            Some(name) if !name.is_empty() => format!("{}-{}", stamp, name),
            _ => stamp.to_string(),
        };
        for n in 1..1000 {
            let id = if n == 1 {
                base.clone()
            } else {
                format!("{}-{}", base, n)
            };
            let dir = cluster_dir.join(&id);
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    meta.id = id;
                    let recording = Recording { dir, meta };
                    recording.save_meta()?;
                    return Ok(recording);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("Failed to create {}", dir.display()))
                }
            }
        }
        anyhow::bail!("Too many recordings named {}", base)
    }

    pub fn create(meta: Meta) -> Result<Recording> {
        Self::create_in(&root_dir(), meta)
    }

    pub fn load(dir: &Path) -> Result<Recording> {
        let path = dir.join("meta.json");
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        let meta = serde_json::from_str(&text)
            .with_context(|| format!("Failed to parse {}", path.display()))?;
        Ok(Recording {
            dir: dir.to_path_buf(),
            meta,
        })
    }

    /// Re-read meta.json
    pub fn reload(&mut self) -> Result<()> {
        *self = Self::load(&self.dir)?;
        Ok(())
    }

    pub fn meta_path(&self) -> PathBuf {
        self.dir.join("meta.json")
    }

    pub fn samples_path(&self) -> PathBuf {
        self.dir.join("samples.jsonl")
    }

    pub fn report_path(&self) -> PathBuf {
        self.dir.join("report.json")
    }

    /// Held by the recorder for as long as it runs
    pub fn lock_path(&self) -> PathBuf {
        self.dir.join("recorder.lock")
    }

    /// Take the recorder's lock, kept until the returned file is dropped.
    /// On a filesystem without locks, readers go by the pid instead.
    pub fn hold_lock(&self) -> Result<std::fs::File> {
        let path = self.lock_path();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("Failed to open {}", path.display()))?;
        locked(&self.meta.id, file.try_lock())?;
        Ok(file)
    }

    /// The recorder holds its lock for its whole life, which tells it apart
    /// from another process that got its pid later
    fn recorder_alive(&self, pid: u32) -> bool {
        let Ok(file) = std::fs::File::open(self.lock_path()) else {
            return false;
        };
        match file.try_lock_shared() {
            Ok(()) => false,
            Err(std::fs::TryLockError::WouldBlock) => true,
            // A filesystem without flock: the pid is all there is
            Err(std::fs::TryLockError::Error(_)) => process_alive(pid),
        }
    }

    pub fn log_path(&self) -> PathBuf {
        self.dir.join("recorder.log")
    }

    pub fn save_meta(&self) -> Result<()> {
        write_atomic(&self.meta_path(), &serde_json::to_vec_pretty(&self.meta)?)
    }

    /// The status, `Interrupted` when it says the recorder runs but its
    /// process is gone
    pub fn status(&self) -> Status {
        let status = self.meta.status;
        if !status.is_active() {
            return status;
        }
        let alive = match self.meta.pid {
            Some(pid) => self.recorder_alive(pid),
            // A recorder records its pid as it starts; one that hasn't for
            // this long never started
            None => Utc::now() - self.meta.created_at < chrono::Duration::minutes(2),
        };
        if alive {
            status
        } else {
            Status::Interrupted
        }
    }

    /// Name, else id
    pub fn label(&self) -> &str {
        self.meta.name.as_deref().unwrap_or(&self.meta.id)
    }

    /// Intervals recorded so far. A last line cut short (the recorder died
    /// mid-write) is skipped.
    pub fn intervals(&self) -> Result<Vec<Interval>> {
        let text = match std::fs::read_to_string(self.samples_path()) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).context("Failed to read samples"),
        };
        Ok(text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect())
    }

    pub fn save_report(&self, report: &Report) -> Result<()> {
        write_atomic(&self.report_path(), &serde_json::to_vec_pretty(report)?)
    }

    /// The report: report.json, or rebuilt from the samples when there is
    /// none or its recorder died before writing the last one
    pub fn report(&self) -> Result<Report> {
        let status = self.status();
        if status != Status::Interrupted {
            if let Ok(text) = std::fs::read_to_string(self.report_path()) {
                if let Ok(report) = serde_json::from_str(&text) {
                    return Ok(report);
                }
            }
        }
        let mut meta = self.meta.clone();
        meta.status = status;
        Ok(report::build(&meta, &self.intervals()?))
    }
}

/// Recordings of `cluster` (every cluster when None), oldest first
pub fn list_in(root: &Path, cluster: Option<&str>) -> Vec<Recording> {
    let cluster_dirs: Vec<PathBuf> = match cluster {
        Some(c) => vec![root.join(safe_name(c))],
        None => std::fs::read_dir(root)
            .map(|entries| entries.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_default(),
    };
    let mut recordings: Vec<Recording> = cluster_dirs
        .iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.filter_map(|e| e.ok()))
        .filter_map(|entry| Recording::load(&entry.path()).ok())
        .collect();
    recordings
        .sort_by(|a, b| (a.meta.created_at, &a.meta.id).cmp(&(b.meta.created_at, &b.meta.id)));
    recordings
}

pub fn list(cluster: Option<&str>) -> Vec<Recording> {
    list_in(&root_dir(), cluster)
}

/// A recording of `cluster` by id, or the latest one with that name that
/// started
pub fn resolve_in(root: &Path, cluster: &str, reference: &str) -> Result<Recording> {
    let recordings = list_in(root, Some(cluster));
    if let Some(r) = recordings.iter().find(|r| r.meta.id == reference) {
        return Ok(r.clone());
    }
    // The latest that recorded anything: a run that failed to start has
    // nothing to show or compare
    let named: Vec<Recording> = recordings
        .into_iter()
        .filter(|r| r.meta.name.as_deref() == Some(reference))
        .collect();
    let started = named.iter().rposition(|r| r.meta.started_at.is_some());
    started
        .or_else(|| named.len().checked_sub(1))
        .map(|i| named[i].clone())
        .with_context(|| {
            format!(
                "No recording '{}' in cluster {} (see `k3dev record list`)",
                reference, cluster
            )
        })
}

pub fn resolve(cluster: &str, reference: &str) -> Result<Recording> {
    resolve_in(&root_dir(), cluster, reference)
}

/// Delete a recording that isn't running
pub fn delete(recording: &Recording) -> Result<()> {
    anyhow::ensure!(
        !recording.status().is_active(),
        "Recording {} is still running; stop it first",
        recording.meta.id
    );
    std::fs::remove_dir_all(&recording.dir)
        .with_context(|| format!("Failed to delete {}", recording.dir.display()))
}

/// Whether a recorder got its lock: false where the filesystem has none,
/// an error when another recorder has it
fn locked(id: &str, result: Result<(), std::fs::TryLockError>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => {
            anyhow::bail!("Recording {} already has a recorder", id)
        }
        Err(std::fs::TryLockError::Error(e)) => {
            tracing::warn!("Can't lock recording {}: {}", id, e);
            Ok(false)
        }
    }
}

/// Letters, digits, `-`, `_` and `.` kept; anything else becomes `-`
fn safe_name(name: &str) -> String {
    let safe: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    // No `..` or leading dot: the result names a directory
    safe.replace("..", "-").trim_start_matches('.').to_string()
}

/// A process with this pid exists (possibly another user's)
pub fn process_alive(pid: u32) -> bool {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    matches!(kill(Pid::from_raw(pid), None), Ok(()) | Err(Errno::EPERM))
}

/// Write `content` to `path` through a temp file, so readers never see half
fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = std::fs::File::create(&tmp)
        .with_context(|| format!("Failed to write {}", tmp.display()))?;
    file.write_all(content)?;
    drop(file);
    std::fs::rename(&tmp, path).with_context(|| format!("Failed to write {}", path.display()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::recording::intervals::Usage;

    pub fn temp_root(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("k3dev-recordings-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    pub fn meta(name: Option<&str>) -> Meta {
        Meta {
            version: FORMAT_VERSION,
            id: String::new(),
            name: name.map(str::to_string),
            cluster: "dev".into(),
            labels: BTreeMap::new(),
            collectors: vec![Collector::Resources],
            interval_ms: 1000,
            duration_ms: None,
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
            host_cpus: None,
            target: Target {
                container: "k3dev-dev-server".into(),
                cgroup_root: "/kubepods-dev".into(),
                kubeconfig: None,
                context: Some("dev".into()),
                cpu_limit_millicores: None,
                memory_limit_bytes: None,
            },
            status: Status::Done,
            pid: None,
            error: None,
            command: None,
            summary: None,
            notes: Vec::new(),
        }
    }

    #[test]
    fn ids_sort_by_time_and_avoid_collisions() {
        let root = temp_root("ids");
        let a = Recording::create_in(&root, meta(Some("before"))).unwrap();
        let b = Recording::create_in(&root, meta(Some("before"))).unwrap();
        assert_ne!(a.meta.id, b.meta.id);
        assert!(a.meta.id.ends_with("-before"), "{}", a.meta.id);
        let listed: Vec<String> = list_in(&root, Some("dev"))
            .into_iter()
            .map(|r| r.meta.id)
            .collect();
        assert_eq!(listed, vec![a.meta.id.clone(), b.meta.id.clone()]);
        assert!(list_in(&root, Some("other")).is_empty());
        assert_eq!(list_in(&root, None).len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn names_are_made_safe_for_ids() {
        let root = temp_root("safe");
        let r = Recording::create_in(&root, meta(Some("cache on/../x"))).unwrap();
        assert!(!r.meta.id.contains('/'), "{}", r.meta.id);
        assert!(r.dir.starts_with(root.join("dev")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_by_id_then_latest_name() {
        let root = temp_root("resolve");
        let first = Recording::create_in(&root, meta(Some("before"))).unwrap();
        let second = Recording::create_in(&root, meta(Some("before"))).unwrap();
        assert_eq!(
            resolve_in(&root, "dev", "before").unwrap().meta.id,
            second.meta.id
        );
        assert_eq!(
            resolve_in(&root, "dev", &first.meta.id).unwrap().meta.id,
            first.meta.id
        );
        assert!(resolve_in(&root, "dev", "nope").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn names_skip_recordings_that_never_started() {
        let root = temp_root("never");
        let mut good = meta(Some("before"));
        good.started_at = Some(Utc::now());
        let good = Recording::create_in(&root, good).unwrap();
        let mut failed = meta(Some("before"));
        failed.status = Status::Failed;
        Recording::create_in(&root, failed.clone()).unwrap();
        assert_eq!(
            resolve_in(&root, "dev", "before").unwrap().meta.id,
            good.meta.id
        );
        // With nothing better, the latest still resolves
        Recording::create_in(&root, meta(Some("other"))).unwrap();
        failed.name = Some("other".into());
        failed.created_at = Utc::now();
        let latest = Recording::create_in(&root, failed).unwrap();
        assert_eq!(
            resolve_in(&root, "dev", "other").unwrap().meta.id,
            latest.meta.id
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dead_pid_reads_as_interrupted() {
        let root = temp_root("pid");
        let mut m = meta(None);
        m.status = Status::Recording;
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        m.pid = Some(dead);
        let r = Recording::create_in(&root, m.clone()).unwrap();
        assert_eq!(r.status(), Status::Interrupted);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_filesystem_without_locks_does_not_stop_the_recorder() {
        use std::fs::TryLockError;
        let unsupported = std::io::Error::from(std::io::ErrorKind::Unsupported);
        assert!(!locked("a", Err(TryLockError::Error(unsupported))).unwrap());
        assert!(locked("a", Ok(())).unwrap());
        assert!(locked("a", Err(TryLockError::WouldBlock)).is_err());
    }

    #[test]
    fn a_reused_pid_without_the_recorder_lock_reads_as_interrupted() {
        let root = temp_root("lock");
        let mut m = meta(None);
        m.status = Status::Recording;
        // A live process that is not the recorder: the pid was reused
        m.pid = Some(std::process::id());
        let r = Recording::create_in(&root, m).unwrap();
        assert_eq!(r.status(), Status::Interrupted);

        let lock = r.hold_lock().unwrap();
        assert_eq!(r.status(), Status::Recording);
        // One recorder per recording
        assert!(r.hold_lock().is_err());
        drop(lock);
        // A process another test is starting holds the lock too, until its
        // exec closes the file
        let released = (0..500).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            r.status() == Status::Interrupted
        });
        assert!(released);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn report_rebuilds_from_samples_when_missing() {
        let root = temp_root("rebuild");
        let r = Recording::create_in(&root, meta(Some("x"))).unwrap();
        let line = |t: f64| {
            serde_json::to_string(&Interval {
                t,
                dt: 1.0,
                cluster: Usage {
                    cpu_us: 1_000_000,
                    ..Usage::default()
                },
                system: Usage::default(),
                workloads: BTreeMap::new(),
            })
            .unwrap()
        };
        // A last line cut short is skipped
        std::fs::write(
            r.samples_path(),
            format!("{}\n{}\n{{\"t\":3", line(1.0), line(2.0)),
        )
        .unwrap();
        let report = r.report().unwrap();
        assert_eq!(report.intervals, 2);
        assert!((report.resources.unwrap().cluster.cpu_avg - 1.0).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn running_recording_cannot_be_deleted() {
        let root = temp_root("delete");
        let mut m = meta(None);
        m.status = Status::Recording;
        m.pid = Some(std::process::id());
        let running = Recording::create_in(&root, m).unwrap();
        let _lock = running.hold_lock().unwrap();
        assert!(delete(&running).is_err());
        let done = Recording::create_in(&root, meta(None)).unwrap();
        delete(&done).unwrap();
        assert!(!done.dir.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
