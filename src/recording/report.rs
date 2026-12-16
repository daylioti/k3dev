//! Intervals → a recording's report; two reports → a comparison; both as
//! text tables for the CLI and the TUI.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

use super::intervals::{Interval, Usage};
use super::store::{Collector, CommandInfo, Headline, Meta, Status};
use super::workloads::split_key;

/// Points kept per time series in a report
pub const SERIES_POINTS: usize = 60;

/// Usage over a whole window
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    /// CPU time, seconds (exact: a counter delta)
    pub cpu_seconds: f64,
    /// CPU time over the window's length, cores
    pub cpu_avg: f64,
    /// Interval rates, cores
    pub cpu_p50: f64,
    pub cpu_p95: f64,
    pub cpu_max: f64,
    pub throttled_seconds: f64,
    /// Share of CPU-limit periods that were throttled; None without a limit
    pub throttled_pct: Option<f64>,
    /// Time-weighted working set, bytes
    pub mem_avg: f64,
    /// Largest working set sampled, bytes
    pub mem_max: u64,
    /// Kernel high-water mark (page cache included), bytes; per pod for a
    /// workload. None where the kernel can't track it.
    pub mem_peak: Option<u64>,
    pub io_read: Option<u64>,
    pub io_write: Option<u64>,
    pub net_rx: Option<u64>,
    pub net_tx: Option<u64>,
    pub oom_kills: u64,
    pub restarts: u64,
    /// Most pods at once
    pub replicas: u32,
    /// CPU (cores) over time, at most `SERIES_POINTS`
    #[serde(default)]
    pub cpu_series: Vec<f64>,
    /// Working set (bytes) over time, at most `SERIES_POINTS`
    #[serde(default)]
    pub mem_series: Vec<f64>,
}

/// The usage of one part of the cluster in every interval; None where it
/// didn't exist (counts as no usage)
pub fn stats<'a>(
    intervals: &'a [Interval],
    pick: impl Fn(&'a Interval) -> Option<&'a Usage>,
) -> Stats {
    let window = intervals.iter().fold(0.0, |sum, i| sum + i.dt);
    let mut s = Stats::default();
    let mut rates = Vec::with_capacity(intervals.len());
    let mut cpu_us: u64 = 0;
    let mut thr_us: u64 = 0;
    let mut periods: u64 = 0;
    let mut throttled: u64 = 0;
    let mut ws_time = 0.0;
    let mut peak_exact = true;
    let mut present = false;

    for iv in intervals {
        let Some(u) = pick(iv) else {
            rates.push(0.0);
            continue;
        };
        present = true;
        cpu_us += u.cpu_us;
        thr_us += u.thr_us;
        periods += u.periods;
        throttled += u.throttled;
        if iv.dt > 0.0 {
            rates.push(u.cpu_us as f64 / 1e6 / iv.dt);
        }
        ws_time += u.ws as f64 * iv.dt;
        s.mem_max = s.mem_max.max(u.ws);
        match u.peak {
            Some(p) => s.mem_peak = Some(s.mem_peak.unwrap_or(0).max(p)),
            None => peak_exact = false,
        }
        s.io_read = add(s.io_read, u.rd);
        s.io_write = add(s.io_write, u.wr);
        s.net_rx = add(s.net_rx, u.rx);
        s.net_tx = add(s.net_tx, u.tx);
        s.oom_kills += u.oom;
        s.restarts += u64::from(u.restarts);
        s.replicas = s.replicas.max(u.pods);
    }
    if !peak_exact || !present {
        s.mem_peak = None;
    }

    s.cpu_seconds = cpu_us as f64 / 1e6;
    s.throttled_seconds = thr_us as f64 / 1e6;
    s.throttled_pct = (periods > 0).then(|| throttled as f64 / periods as f64 * 100.0);
    if window > 0.0 {
        s.cpu_avg = s.cpu_seconds / window;
        s.mem_avg = ws_time / window;
    }
    rates.sort_by(|a, b| a.total_cmp(b));
    s.cpu_p50 = percentile(&rates, 50.0);
    s.cpu_p95 = percentile(&rates, 95.0);
    s.cpu_max = rates.last().copied().unwrap_or(0.0);
    (s.cpu_series, s.mem_series) = series(intervals, &pick);
    s
}

fn add(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
    }
}

/// Nearest-rank percentile of sorted values
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (p / 100.0 * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// CPU (cores, over each bucket) and working set (largest in each bucket),
/// in at most `SERIES_POINTS` buckets
fn series<'a>(
    intervals: &'a [Interval],
    pick: &impl Fn(&'a Interval) -> Option<&'a Usage>,
) -> (Vec<f64>, Vec<f64>) {
    let n = intervals.len();
    let buckets = n.min(SERIES_POINTS);
    let mut cpu = Vec::with_capacity(buckets);
    let mut mem = Vec::with_capacity(buckets);
    for b in 0..buckets {
        let slice = &intervals[b * n / buckets..(b + 1) * n / buckets];
        let dt = slice.iter().fold(0.0, |sum, i| sum + i.dt);
        let used: u64 = slice.iter().filter_map(pick).map(|u| u.cpu_us).sum();
        let ws = slice
            .iter()
            .filter_map(pick)
            .map(|u| u.ws)
            .max()
            .unwrap_or(0);
        cpu.push(if dt > 0.0 {
            used as f64 / 1e6 / dt
        } else {
            0.0
        });
        mem.push(ws as f64);
    }
    (cpu, mem)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadReport {
    pub key: String,
    pub namespace: String,
    pub kind: String,
    pub name: String,
    #[serde(flatten)]
    pub stats: Stats,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourcesReport {
    /// CPUs of the machine the cluster runs on
    pub cpus: Option<f64>,
    pub cpu_limit_millicores: Option<u64>,
    pub memory_limit_bytes: Option<u64>,
    /// Everything under the cluster's cgroup
    pub cluster: Stats,
    /// The k3s server and the agent: the cluster minus its pods
    pub system: Stats,
    /// Busiest first
    pub workloads: Vec<WorkloadReport>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub version: u32,
    pub id: String,
    pub name: Option<String>,
    pub cluster: String,
    pub status: Status,
    pub labels: BTreeMap<String, String>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub duration_secs: f64,
    pub interval_secs: f64,
    /// Intervals recorded
    pub intervals: usize,
    pub command: Option<CommandInfo>,
    pub collectors: Vec<Collector>,
    pub resources: Option<ResourcesReport>,
    pub error: Option<String>,
}

impl Report {
    /// What lists show
    pub fn headline(&self) -> Option<Headline> {
        let r = self.resources.as_ref()?;
        Some(Headline {
            duration_secs: self.duration_secs,
            cpu_avg: r.cluster.cpu_avg,
            mem_max: r.cluster.mem_max,
        })
    }

    /// Name, else id
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
}

/// The report of a recording from its intervals
pub fn build(meta: &Meta, intervals: &[Interval]) -> Report {
    let resources = meta
        .collectors
        .contains(&Collector::Resources)
        .then(|| resources(meta, intervals));
    Report {
        version: super::store::FORMAT_VERSION,
        id: meta.id.clone(),
        name: meta.name.clone(),
        cluster: meta.cluster.clone(),
        status: meta.status,
        labels: meta.labels.clone(),
        started_at: meta.started_at,
        ended_at: meta.ended_at,
        duration_secs: intervals.iter().fold(0.0, |sum, i| sum + i.dt),
        interval_secs: meta.interval_ms as f64 / 1000.0,
        intervals: intervals.len(),
        command: meta.command.clone(),
        collectors: meta.collectors.clone(),
        resources,
        error: meta.error.clone(),
    }
}

fn resources(meta: &Meta, intervals: &[Interval]) -> ResourcesReport {
    let keys: BTreeSet<&str> = intervals
        .iter()
        .flat_map(|i| i.workloads.keys().map(String::as_str))
        .collect();
    let mut workloads: Vec<WorkloadReport> = keys
        .into_iter()
        .map(|key| {
            let (namespace, kind, name) = split_key(key);
            WorkloadReport {
                key: key.to_string(),
                namespace: namespace.to_string(),
                kind: kind.to_string(),
                name: name.to_string(),
                stats: stats(intervals, |i| i.workloads.get(key)),
            }
        })
        .collect();
    workloads.sort_by(|a, b| {
        b.stats
            .cpu_seconds
            .total_cmp(&a.stats.cpu_seconds)
            .then_with(|| a.key.cmp(&b.key))
    });

    let cluster = stats(intervals, |i| Some(&i.cluster));
    let mut notes = meta.notes.clone();
    if intervals.is_empty() {
        notes.push("No samples yet.".to_string());
    } else if cluster.mem_peak.is_none() {
        notes.push(
            "Memory peaks need Linux 6.12 or newer (resettable memory.peak) and cgroup v2; \
             only the sampled working set is shown."
                .to_string(),
        );
    }
    if meta.status == Status::Interrupted {
        notes.push(
            "The recorder stopped unexpectedly; this covers the window it recorded.".to_string(),
        );
    }

    ResourcesReport {
        cpus: meta.host_cpus,
        cpu_limit_millicores: meta.target.cpu_limit_millicores,
        memory_limit_bytes: meta.target.memory_limit_bytes,
        system: stats(intervals, |i| Some(&i.system)),
        cluster,
        workloads,
        notes,
    }
}

/// One metric of two recordings
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Delta {
    pub base: Option<f64>,
    pub other: Option<f64>,
    /// (other − base) / base, percent; None when either is missing or base is 0
    pub change_pct: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CompareRow {
    pub key: String,
    /// Metric name (see `METRICS`) → values
    pub metrics: BTreeMap<String, Delta>,
}

impl CompareRow {
    /// A metric's label in this row: a workload's memory peak is its largest
    /// pod's, while its other values add up its pods
    pub fn label(&self, metric: &str, label: &'static str) -> &'static str {
        let workload = !split_key(&self.key).0.is_empty();
        if metric == "mem_peak" && workload {
            "Memory peak/pod"
        } else {
            label
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Side {
    pub id: String,
    pub name: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub duration_secs: f64,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Comparison {
    pub base: Side,
    pub other: Side,
    pub cluster: CompareRow,
    pub system: CompareRow,
    /// Workloads of either recording, busiest first
    pub workloads: Vec<CompareRow>,
}

/// How a metric reads
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Unit {
    Cores,
    Seconds,
    Bytes,
    Count,
}

/// Compared metrics: name, label, unit, value
pub type Metric = (&'static str, &'static str, Unit, fn(&Stats) -> Option<f64>);

pub const METRICS: &[Metric] = &[
    ("cpu_avg", "CPU avg", Unit::Cores, |s| Some(s.cpu_avg)),
    ("cpu_p95", "CPU p95", Unit::Cores, |s| Some(s.cpu_p95)),
    ("cpu_max", "CPU max", Unit::Cores, |s| Some(s.cpu_max)),
    ("cpu_seconds", "CPU time", Unit::Seconds, |s| {
        Some(s.cpu_seconds)
    }),
    ("throttled_seconds", "Throttled", Unit::Seconds, |s| {
        Some(s.throttled_seconds)
    }),
    ("mem_avg", "Memory avg", Unit::Bytes, |s| Some(s.mem_avg)),
    ("mem_max", "Memory max", Unit::Bytes, |s| {
        Some(s.mem_max as f64)
    }),
    ("mem_peak", "Memory peak", Unit::Bytes, |s| {
        s.mem_peak.map(|v| v as f64)
    }),
    ("net_rx", "Net in", Unit::Bytes, |s| {
        s.net_rx.map(|v| v as f64)
    }),
    ("net_tx", "Net out", Unit::Bytes, |s| {
        s.net_tx.map(|v| v as f64)
    }),
    ("io_read", "Disk read", Unit::Bytes, |s| {
        s.io_read.map(|v| v as f64)
    }),
    ("io_write", "Disk write", Unit::Bytes, |s| {
        s.io_write.map(|v| v as f64)
    }),
    ("restarts", "Restarts", Unit::Count, |s| {
        Some(s.restarts as f64)
    }),
    ("oom_kills", "OOM kills", Unit::Count, |s| {
        Some(s.oom_kills as f64)
    }),
];

/// Values below this read as zero in the tables, so changes there aren't
/// computed and rows with nothing above it aren't shown
pub fn noise_floor(unit: Unit) -> f64 {
    match unit {
        Unit::Cores => 0.005,
        Unit::Seconds => 0.1,
        Unit::Bytes => 1024.0,
        Unit::Count => 0.5,
    }
}

/// A comparison row has a value worth a line
pub fn worth_showing(unit: Unit, delta: &Delta) -> bool {
    let floor = noise_floor(unit);
    [delta.base, delta.other]
        .into_iter()
        .flatten()
        .any(|v| v >= floor)
}

/// Whether a drop in this metric is an improvement. Traffic and disk I/O
/// follow the load rather than the efficiency, so they aren't judged.
pub fn lower_is_better(metric: &str) -> bool {
    !matches!(metric, "net_rx" | "net_tx" | "io_read" | "io_write")
}

pub fn compare(base: &Report, other: &Report) -> Comparison {
    let empty = ResourcesReport {
        cpus: None,
        cpu_limit_millicores: None,
        memory_limit_bytes: None,
        cluster: Stats::default(),
        system: Stats::default(),
        workloads: Vec::new(),
        notes: Vec::new(),
    };
    let a = base.resources.as_ref().unwrap_or(&empty);
    let b = other.resources.as_ref().unwrap_or(&empty);

    let find = |r: &'_ ResourcesReport, key: &str| -> Option<Stats> {
        r.workloads
            .iter()
            .find(|w| w.key == key)
            .map(|w| w.stats.clone())
    };
    let mut keys: Vec<&str> = a.workloads.iter().map(|w| w.key.as_str()).collect();
    for w in &b.workloads {
        if !keys.contains(&w.key.as_str()) {
            keys.push(&w.key);
        }
    }
    let busy = |key: &str| {
        let cpu = |r: &ResourcesReport| find(r, key).map_or(0.0, |s| s.cpu_seconds);
        cpu(a).max(cpu(b))
    };
    keys.sort_by(|x, y| busy(y).total_cmp(&busy(x)).then_with(|| x.cmp(y)));

    Comparison {
        base: side(base),
        other: side(other),
        cluster: row("Cluster", Some(&a.cluster), Some(&b.cluster)),
        system: row("System", Some(&a.system), Some(&b.system)),
        workloads: keys
            .into_iter()
            .map(|key| row(key, find(a, key).as_ref(), find(b, key).as_ref()))
            .collect(),
    }
}

fn side(r: &Report) -> Side {
    Side {
        id: r.id.clone(),
        name: r.name.clone(),
        started_at: r.started_at,
        duration_secs: r.duration_secs,
        labels: r.labels.clone(),
    }
}

fn row(key: &str, a: Option<&Stats>, b: Option<&Stats>) -> CompareRow {
    let metrics = METRICS
        .iter()
        .map(|(name, _, unit, value)| {
            let base = a.and_then(value);
            let other = b.and_then(value);
            let change_pct = match (base, other) {
                (Some(x), Some(y)) if x >= noise_floor(*unit) => Some((y - x) / x * 100.0),
                _ => None,
            };
            (
                name.to_string(),
                Delta {
                    base,
                    other,
                    change_pct,
                },
            )
        })
        .collect();
    CompareRow {
        key: key.to_string(),
        metrics,
    }
}

/// "1.23" cores
pub fn fmt_cores(cores: f64) -> String {
    format!("{:.2}", cores)
}

/// "812Mi", "1.4Gi", "640Ki", "12B"
pub fn fmt_bytes(bytes: f64) -> String {
    const KI: f64 = 1024.0;
    const MI: f64 = KI * 1024.0;
    const GI: f64 = MI * 1024.0;
    match bytes {
        b if b >= GI => format!("{:.2}Gi", b / GI),
        b if b >= 100.0 * MI => format!("{:.0}Mi", b / MI),
        b if b >= MI => format!("{:.1}Mi", b / MI),
        b if b >= KI => format!("{:.1}Ki", b / KI),
        b => format!("{:.0}B", b),
    }
}

/// "45.2s", "3m 05s", "1h 02m"
pub fn fmt_duration(secs: f64) -> String {
    if secs < 60.0 {
        // Truncated, so it never rounds up to "60.0s"
        return format!("{:.1}s", (secs * 10.0).floor() / 10.0);
    }
    let total = secs.round() as u64;
    if total < 3600 {
        format!("{}m {:02}s", total / 60, total % 60)
    } else {
        format!("{}h {:02}m", total / 3600, total % 3600 / 60)
    }
}

pub fn fmt_value(unit: Unit, value: f64) -> String {
    match unit {
        Unit::Cores => fmt_cores(value),
        Unit::Seconds => fmt_duration(value),
        Unit::Bytes => fmt_bytes(value),
        Unit::Count => format!("{}", value.round() as i64),
    }
}

/// "+12.3%", "-4.0%"
pub fn fmt_change(pct: Option<f64>) -> String {
    match pct {
        Some(p) => format!("{:+.1}%", p),
        None => "—".to_string(),
    }
}

/// The report as text lines
pub fn render_report(report: &Report) -> Vec<String> {
    let mut out = Vec::new();
    let title = match &report.name {
        Some(name) => format!("{}  ({})", name, report.id),
        None => report.id.clone(),
    };
    out.push(format!(
        "Recording {}   cluster {}   {}",
        title,
        report.cluster,
        report.status.as_str()
    ));
    out.push(format!(
        "Window    {}   {} in {} intervals of {}",
        window_text(report.started_at, report.ended_at),
        fmt_duration(report.duration_secs),
        report.intervals,
        fmt_duration(report.interval_secs)
    ));
    if !report.labels.is_empty() {
        let labels: Vec<String> = report
            .labels
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect();
        out.push(format!("Labels    {}", labels.join("  ")));
    }
    if let Some(cmd) = &report.command {
        let exit = match cmd.exit_code {
            Some(code) => format!("exit {}", code),
            None if report.status.is_active() => "running".to_string(),
            None => "no exit code".to_string(),
        };
        out.push(format!("Command   {}   ({})", cmd.argv.join(" "), exit));
    }
    if let Some(err) = &report.error {
        out.push(format!("Error     {}", err));
    }

    let Some(r) = &report.resources else {
        return out;
    };
    if report.intervals == 0 {
        for note in &r.notes {
            out.push(format!("Note: {}", note));
        }
        return out;
    }
    let mut context = Vec::new();
    if let Some(cpus) = r.cpus {
        context.push(format!("{} CPUs", cpus));
    }
    if let Some(m) = r.cpu_limit_millicores {
        context.push(format!("CPU limit {}", fmt_cores(m as f64 / 1000.0)));
    }
    if let Some(b) = r.memory_limit_bytes {
        context.push(format!("memory limit {}", fmt_bytes(b as f64)));
    }
    if !context.is_empty() {
        out.push(format!("Host      {}", context.join(", ")));
    }

    out.push(String::new());
    // One first-column width, so the two tables line up
    let width = r
        .workloads
        .iter()
        .map(|w| w.key.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(20, 48);
    out.push(table_header("", width));
    out.push(table_row("Cluster", &r.cluster, width));
    out.push(table_row("System (k3s server)", &r.system, width));
    out.push(String::new());
    out.push(table_header("WORKLOAD", width));
    for w in &r.workloads {
        out.push(table_row(&w.key, &w.stats, width));
    }
    if r.workloads.is_empty() {
        out.push("  (no pods)".to_string());
    }
    for note in &r.notes {
        out.push(String::new());
        out.push(format!("Note: {}", note));
    }
    out
}

fn window_text(start: Option<DateTime<Utc>>, end: Option<DateTime<Utc>>) -> String {
    let at = |t: DateTime<Utc>| {
        t.with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    };
    match (start, end) {
        (Some(s), Some(e)) => format!("{} → {}", at(s), e.with_timezone(&Local).format("%H:%M:%S")),
        (Some(s), None) => format!("{} →", at(s)),
        _ => "not started".to_string(),
    }
}

/// Columns of the usage tables
const COLUMNS: [&str; 12] = [
    "PODS",
    "CPU AVG",
    "P95",
    "MAX",
    "CPU TIME",
    "THROTTLED",
    "MEM AVG",
    "MEM MAX",
    "PEAK",
    "NET IN",
    "NET OUT",
    "RST/OOM",
];

fn table_header(first: &str, width: usize) -> String {
    let mut line = format!("{:<width$}", first, width = width);
    for c in COLUMNS {
        // A workload's peak is its largest pod's, the rest adds its pods up
        let c = if c == "PEAK" && first == "WORKLOAD" {
            "PEAK/POD"
        } else {
            c
        };
        line.push_str(&format!(" {:>9}", c));
    }
    line
}

fn table_row(name: &str, s: &Stats, width: usize) -> String {
    let opt = |v: Option<u64>| v.map_or("—".to_string(), |b| fmt_bytes(b as f64));
    let throttled = match s.throttled_pct {
        Some(p) if s.throttled_seconds > 0.0 => format!("{:.0}%", p),
        _ => "—".to_string(),
    };
    let cells = [
        if s.replicas > 0 {
            s.replicas.to_string()
        } else {
            "—".to_string()
        },
        fmt_cores(s.cpu_avg),
        fmt_cores(s.cpu_p95),
        fmt_cores(s.cpu_max),
        fmt_duration(s.cpu_seconds),
        throttled,
        fmt_bytes(s.mem_avg),
        fmt_bytes(s.mem_max as f64),
        opt(s.mem_peak),
        opt(s.net_rx),
        opt(s.net_tx),
        format!("{}/{}", s.restarts, s.oom_kills),
    ];
    let mut line = format!("{:<width$}", truncate(name, width), width = width);
    for c in cells {
        line.push_str(&format!(" {:>9}", c));
    }
    line
}

fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let kept: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{}…", kept)
}

/// The comparison as text lines
pub fn render_comparison(comparison: &Comparison) -> Vec<String> {
    let side = |s: &Side| {
        let name = s.name.as_deref().unwrap_or(&s.id);
        format!("{} ({}, {})", name, s.id, fmt_duration(s.duration_secs))
    };
    let mut out = vec![
        format!("Base   {}", side(&comparison.base)),
        format!("Other  {}", side(&comparison.other)),
        String::new(),
        format!("{:<34} {:>11} {:>11} {:>9}", "", "BASE", "OTHER", "CHANGE"),
    ];
    let rows = [&comparison.cluster, &comparison.system]
        .into_iter()
        .chain(comparison.workloads.iter());
    for row in rows {
        out.push(row.key.clone());
        for (name, label, unit, _) in METRICS {
            let Some(d) = row.metrics.get(*name) else {
                continue;
            };
            // Leave out what neither side has, and counts that stayed zero
            if !worth_showing(*unit, d) {
                continue;
            }
            let value = |v: Option<f64>| v.map_or("—".to_string(), |v| fmt_value(*unit, v));
            out.push(format!(
                "  {:<32} {:>11} {:>11} {:>9}",
                row.label(name, label),
                value(d.base),
                value(d.other),
                fmt_change(d.change_pct)
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::store::{Target, FORMAT_VERSION};

    fn usage(cpu_us: u64, ws: u64) -> Usage {
        Usage {
            cpu_us,
            ws,
            pods: 1,
            ..Usage::default()
        }
    }

    fn iv(t: f64, dt: f64, cluster: Usage, workloads: &[(&str, Usage)]) -> Interval {
        Interval {
            t,
            dt,
            cluster,
            system: Usage::default(),
            workloads: workloads
                .iter()
                .map(|(k, u)| (k.to_string(), u.clone()))
                .collect(),
        }
    }

    pub fn meta() -> Meta {
        Meta {
            version: FORMAT_VERSION,
            id: "20261211-120000-before".into(),
            name: Some("before".into()),
            cluster: "dev".into(),
            labels: BTreeMap::new(),
            collectors: vec![Collector::Resources],
            interval_ms: 1000,
            duration_ms: None,
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
            host_cpus: Some(8.0),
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
    fn cpu_avg_is_total_over_window_not_mean_of_rates() {
        // 1 s at 2 cores, then 3 s at 0 cores: 2 core-seconds over 4 s
        let ivs = [
            iv(1.0, 1.0, usage(2_000_000, 0), &[]),
            iv(4.0, 3.0, usage(0, 0), &[]),
        ];
        let s = stats(&ivs, |i| Some(&i.cluster));
        assert!((s.cpu_seconds - 2.0).abs() < 1e-9);
        assert!((s.cpu_avg - 0.5).abs() < 1e-9);
        assert!((s.cpu_max - 2.0).abs() < 1e-9);
    }

    #[test]
    fn percentiles_nearest_rank() {
        // Rates 1..=20 cores
        let ivs: Vec<Interval> = (1..=20)
            .map(|c| iv(c as f64, 1.0, usage(c * 1_000_000, 0), &[]))
            .collect();
        let s = stats(&ivs, |i| Some(&i.cluster));
        assert!((s.cpu_p50 - 10.0).abs() < 1e-9);
        assert!((s.cpu_p95 - 19.0).abs() < 1e-9);
        assert!((s.cpu_max - 20.0).abs() < 1e-9);
    }

    #[test]
    fn mem_avg_is_time_weighted() {
        let ivs = [
            iv(1.0, 1.0, usage(0, 100), &[]),
            iv(4.0, 3.0, usage(0, 500), &[]),
        ];
        let s = stats(&ivs, |i| Some(&i.cluster));
        assert!((s.mem_avg - 400.0).abs() < 1e-9);
        assert_eq!(s.mem_max, 500);
    }

    #[test]
    fn throttled_pct_none_without_limit() {
        let ivs = [iv(1.0, 1.0, usage(0, 0), &[])];
        assert_eq!(stats(&ivs, |i| Some(&i.cluster)).throttled_pct, None);

        let mut u = usage(0, 0);
        u.periods = 10;
        u.throttled = 4;
        u.thr_us = 1_500_000;
        let ivs = [iv(1.0, 1.0, u, &[])];
        let s = stats(&ivs, |i| Some(&i.cluster));
        assert_eq!(s.throttled_pct, Some(40.0));
        assert!((s.throttled_seconds - 1.5).abs() < 1e-9);
    }

    #[test]
    fn peak_is_exact_only_when_every_interval_has_one() {
        let mut a = usage(0, 0);
        a.peak = Some(700);
        let mut b = usage(0, 0);
        b.peak = Some(900);
        let ivs = [iv(1.0, 1.0, a.clone(), &[]), iv(2.0, 1.0, b, &[])];
        assert_eq!(stats(&ivs, |i| Some(&i.cluster)).mem_peak, Some(900));
        let ivs = [iv(1.0, 1.0, a, &[]), iv(2.0, 1.0, usage(0, 0), &[])];
        assert_eq!(stats(&ivs, |i| Some(&i.cluster)).mem_peak, None);
    }

    #[test]
    fn missing_workload_counts_as_idle() {
        let ivs = [
            iv(
                1.0,
                1.0,
                usage(0, 0),
                &[("shop/Job/load", usage(1_000_000, 50))],
            ),
            iv(2.0, 1.0, usage(0, 0), &[]),
        ];
        let s = stats(&ivs, |i| i.workloads.get("shop/Job/load"));
        assert!((s.cpu_avg - 0.5).abs() < 1e-9);
        assert_eq!(s.replicas, 1);
    }

    #[test]
    fn series_downsampled_to_at_most_60_points() {
        let ivs: Vec<Interval> = (0..600)
            .map(|i| iv(i as f64 + 1.0, 1.0, usage(1_000_000, i), &[]))
            .collect();
        let s = stats(&ivs, |i| Some(&i.cluster));
        assert_eq!(s.cpu_series.len(), SERIES_POINTS);
        assert!(s.cpu_series.iter().all(|c| (c - 1.0).abs() < 1e-9));
        assert_eq!(s.mem_series.len(), SERIES_POINTS);
        // Each bucket keeps its largest value
        assert_eq!(*s.mem_series.last().unwrap(), 599.0);
    }

    #[test]
    fn build_sorts_workloads_busiest_first() {
        let ivs = [iv(
            1.0,
            1.0,
            usage(3_000_000, 0),
            &[
                ("shop/Deployment/quiet", usage(100_000, 0)),
                ("shop/Deployment/busy", usage(2_000_000, 0)),
            ],
        )];
        let r = build(&meta(), &ivs);
        let res = r.resources.unwrap();
        assert_eq!(res.workloads[0].name, "busy");
        assert_eq!(res.workloads[0].kind, "Deployment");
        assert_eq!(res.workloads[1].name, "quiet");
        assert_eq!(r.intervals, 1);
        assert!((r.duration_secs - 1.0).abs() < 1e-9);
    }

    #[test]
    fn empty_recording_reads_as_zero_length() {
        let r = build(&meta(), &[]);
        assert_eq!(fmt_duration(r.duration_secs), "0.0s");
        let text = render_report(&r).join("\n");
        assert!(text.contains("No samples yet"), "{text}");
        assert!(!text.contains("WORKLOAD"), "{text}");
    }

    #[test]
    fn build_notes_missing_peak() {
        let ivs = [iv(1.0, 1.0, usage(0, 0), &[])];
        let r = build(&meta(), &ivs);
        assert!(r
            .resources
            .unwrap()
            .notes
            .iter()
            .any(|n| n.contains("6.12")));
    }

    #[test]
    fn a_workloads_peak_is_labelled_as_one_pods() {
        // Two pods: the memory adds up, the peak is the larger pod's
        let mut api = usage(1_000_000, 36 << 20);
        (api.pods, api.peak) = (2, Some(22 << 20));
        let mut all = usage(2_000_000, 2 << 30);
        all.peak = Some(3 << 30);
        let report = build(
            &meta(),
            &[iv(1.0, 1.0, all, &[("shop/Deployment/api", api)])],
        );
        let text = render_report(&report).join("\n");
        assert_eq!(text.matches(" PEAK ").count(), 1, "{text}");
        assert_eq!(text.matches(" PEAK/POD ").count(), 1, "{text}");
        let text = render_comparison(&compare(&report, &report)).join("\n");
        assert_eq!(text.matches("Memory peak  ").count(), 1, "{text}");
        assert_eq!(text.matches("Memory peak/pod  ").count(), 1, "{text}");
    }

    #[test]
    fn notes_taken_while_recording_are_in_the_report() {
        let mut m = meta();
        m.notes = vec!["k3s itself is not counted".to_string()];
        let notes = build(&m, &[]).resources.unwrap().notes;
        assert_eq!(notes[0], "k3s itself is not counted");
    }

    #[test]
    fn compare_matches_workloads_by_key_and_computes_change() {
        let before = build(
            &meta(),
            &[iv(
                1.0,
                1.0,
                usage(2_000_000, 0),
                &[("shop/Deployment/api", usage(1_000_000, 100))],
            )],
        );
        let after = build(
            &meta(),
            &[iv(
                1.0,
                1.0,
                usage(1_000_000, 0),
                &[("shop/Deployment/api", usage(750_000, 100))],
            )],
        );
        let c = compare(&before, &after);
        assert_eq!(c.workloads.len(), 1);
        let cpu = &c.workloads[0].metrics["cpu_avg"];
        assert_eq!(cpu.base, Some(1.0));
        assert_eq!(cpu.other, Some(0.75));
        assert!((cpu.change_pct.unwrap() + 25.0).abs() < 1e-9);
        assert!((c.cluster.metrics["cpu_avg"].change_pct.unwrap() + 50.0).abs() < 1e-9);
    }

    #[test]
    fn compare_marks_missing_side() {
        let before = build(
            &meta(),
            &[iv(
                1.0,
                1.0,
                usage(0, 0),
                &[("shop/Deployment/old", usage(1_000_000, 0))],
            )],
        );
        let after = build(
            &meta(),
            &[iv(
                1.0,
                1.0,
                usage(0, 0),
                &[("shop/Deployment/new", usage(1_000_000, 0))],
            )],
        );
        let c = compare(&before, &after);
        let old = c
            .workloads
            .iter()
            .find(|w| w.key == "shop/Deployment/old")
            .unwrap();
        assert_eq!(old.metrics["cpu_avg"].other, None);
        assert_eq!(old.metrics["cpu_avg"].change_pct, None);
        let new = c
            .workloads
            .iter()
            .find(|w| w.key == "shop/Deployment/new")
            .unwrap();
        assert_eq!(new.metrics["cpu_avg"].base, None);
    }

    #[test]
    fn changes_below_what_the_table_shows_are_not_computed() {
        let before = build(
            &meta(),
            &[iv(
                1.0,
                1.0,
                usage(2_000_000, 0),
                &[("shop/Deployment/api", usage(1_000, 100))],
            )],
        );
        let after = build(
            &meta(),
            &[iv(
                1.0,
                1.0,
                usage(1_000_000, 0),
                &[("shop/Deployment/api", usage(3_000, 100))],
            )],
        );
        let c = compare(&before, &after);
        // 0.001 → 0.003 cores both read 0.00: no percentage
        assert_eq!(c.workloads[0].metrics["cpu_avg"].change_pct, None);
        assert!(c.cluster.metrics["cpu_avg"].change_pct.is_some());

        let delta = |base, other| Delta {
            base,
            other,
            change_pct: None,
        };
        assert!(!worth_showing(Unit::Bytes, &delta(Some(0.0), Some(500.0))));
        assert!(!worth_showing(Unit::Seconds, &delta(None, Some(0.01))));
        // Both print as "0.0s"
        assert!(!worth_showing(
            Unit::Seconds,
            &delta(Some(0.06), Some(0.08))
        ));
        assert!(worth_showing(Unit::Seconds, &delta(Some(0.0), Some(5.1))));
        assert!(worth_showing(Unit::Cores, &delta(Some(0.5), Some(0.2))));
        assert!(!worth_showing(Unit::Count, &delta(Some(0.0), Some(0.0))));
    }

    #[test]
    fn traffic_and_disk_changes_are_not_judged() {
        assert!(lower_is_better("cpu_avg"));
        assert!(lower_is_better("mem_peak"));
        assert!(lower_is_better("restarts"));
        assert!(!lower_is_better("net_rx"));
        assert!(!lower_is_better("io_write"));
    }

    #[test]
    fn formats_values() {
        assert_eq!(fmt_bytes(812.0 * 1024.0 * 1024.0), "812Mi");
        assert_eq!(fmt_bytes(1.5 * 1024.0 * 1024.0 * 1024.0), "1.50Gi");
        assert_eq!(fmt_bytes(2048.0), "2.0Ki");
        assert_eq!(fmt_bytes(12.0), "12B");
        assert_eq!(fmt_duration(45.25), "45.2s");
        assert_eq!(fmt_duration(185.0), "3m 05s");
        assert_eq!(fmt_duration(3720.0), "1h 02m");
        assert_eq!(fmt_change(Some(-25.0)), "-25.0%");
    }

    #[test]
    fn rendered_report_names_every_workload() {
        let r = build(
            &meta(),
            &[iv(
                1.0,
                1.0,
                usage(0, 0),
                &[("shop/Deployment/api", usage(1_000_000, 0))],
            )],
        );
        let text = render_report(&r).join("\n");
        assert!(text.contains("shop/Deployment/api"), "{text}");
        assert!(text.contains("before"), "{text}");
    }

    #[test]
    fn rendered_comparison_shows_change() {
        let before = build(&meta(), &[iv(1.0, 1.0, usage(2_000_000, 0), &[])]);
        let after = build(&meta(), &[iv(1.0, 1.0, usage(1_000_000, 0), &[])]);
        let text = render_comparison(&compare(&before, &after)).join("\n");
        assert!(text.contains("-50.0%"), "{text}");
    }
}
