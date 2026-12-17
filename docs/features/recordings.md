# Recordings

## Overview

A **recording** is a time window during which k3dev collects data about a
cluster. You start one, do something (run a load test, replay traffic,
deploy), stop it, and get a report; two reports compare side by side, so a
change can be judged by numbers rather than by eye: *before* and *after* an
optimisation, one config against another.

What a recording collects is chosen by its **collectors**. Today there is one,
`resources`: CPU, memory, throttling, network and disk I/O for the whole
cluster, the k3s server and every workload. The way recordings are started,
stopped, listed, shown and compared does not depend on what they collect, so
new collectors (traffic between services, Kubernetes events, logs, a packet
capture…) slot in without changing the commands or the file layout.

- **CLI** (for scripts and agents; every command takes `--json`):

  ```sh
  k3dev record start --name before          # prints the recording's id
  hey -z 60s -c 50 http://api.dev/          # any load generator
  k3dev record stop                         # prints the report

  # or let k3dev time the window to a command exactly:
  k3dev record run --name after -- hey -z 60s -c 50 http://api.dev/

  k3dev record compare before after         # names resolve to the latest run
  ```

- **TUI:** `R` opens *Recordings*: start/stop with `s`, the selected
  recording's report below the list, `m` marks a base and `c` compares the
  selected recording with it. A red `● REC` in the footer shows while one is
  running.
- **Desktop:** *Recordings* in the sidebar: a name field and *Start
  recording*, the list of recordings, and the selected one's report (summary
  tiles, CPU and memory charts, a per-workload table). *Compare with…* puts two runs side
  by side. While a recording runs, the header shows `● REC 0:42` with *Stop*.

A recording runs in its own background process, so it keeps going when the
TUI or desktop app closes, and any frontend (or the CLI) can stop it.

## Commands

| Command | Does |
|---|---|
| `k3dev record start [opts]` | Start a recording in the background, print its id once the first sample is in |
| `k3dev record stop [REC]` | Stop it (the running one when only one runs) and print the report |
| `k3dev record run [opts] -- CMD…` | Record exactly while CMD runs; exit with CMD's exit code |
| `k3dev record status [REC]` | The report so far of a running recording |
| `k3dev record list [--all]` | Recordings of this cluster (`--all`: every cluster) |
| `k3dev record show REC` | A recording's report |
| `k3dev record compare BASE OTHER` | Two reports side by side, with the change |
| `k3dev record delete REC…` | Delete recordings |

`REC` is an id, or a name, which means the latest recording with that name
that started (a run that failed to start has nothing to show). With `record
run --json` the report is the last line of output, after the command's own.
A `record stop` on a `record run` ends the window early; the command goes on,
and Ctrl-C reaches the command, after which the window closes.
If the recording fails while the command runs (the cluster stops, say), the
command goes on too: its exit code still comes back, and the report covers the
window up to there.

Options of `start` and `run`:

| Option | Default | Meaning |
|---|---|---|
| `--name NAME` | none | Label, e.g. `before`, `after`, `cache-on` |
| `--duration DUR` | none | Stop on its own after `30s`, `5m`… |
| `--interval DUR` | `1s` | Sampling interval for the time series (totals don't depend on it) |
| `--label KEY=VALUE` | none | Free-form metadata, repeatable (commit, branch, load profile…) |
| `--collect LIST` | `resources` | Collectors, comma-separated |
| `--json` | off | Machine-readable output |

## What `resources` measures, and how

| Metric | Source | Accuracy |
|---|---|---|
| CPU time, average cores | Δ of the cgroup's cumulative `cpu.stat usage_usec` between the window's first and last sample | Exact: a counter, not a sampled rate |
| p50 / p95 / max cores | Per-interval rates of the same counter | Resolution = `--interval` |
| CPU throttling | Δ `nr_periods`, `nr_throttled`, `throttled_usec` | Exact; shows a CPU limit capping the load. Throttled time adds up over CPUs, so a cgroup throttled on several CPUs at once can exceed the window |
| Working-set memory (avg, max) | `memory.current − inactive_file` (what kubelet and `kubectl top` use), sampled | Sampled at `--interval` |
| Peak memory | `memory.peak`, reset per interval through the agent's own file descriptor | Exact high-water mark (includes page cache); Linux ≥ 6.12, else left out |
| Disk I/O | Δ `io.stat` `rbytes` / `wbytes` | Exact |
| Network | Δ of the pod's network-namespace counters (`/proc/<pid>/net/dev`, every interface but `lo`) | Exact; host-network pods share the node's namespace and are left out |
| OOM kills, restarts | Δ `memory.events oom_kill`; a new container whose kubelet attempt (the last field of its `k8s_…` name) is above 0 | Exact; a pod starting its init and app containers is not a restart |

Why these numbers can be trusted:

- **Counters, not rates.** CPU, I/O, network and throttling come from
  cumulative kernel counters read at the window's two edges, so totals and
  averages are exact whatever the sampling interval. `docker stats`,
  `kubectl top` and metrics-server report rates averaged over windows you
  don't control (metrics-server: 15 s or more).
- **Exact window edges.** The agent samples on demand: the first sample opens
  the window, and stop asks for one more the moment it is called, through the
  already-open stream (no exec start-up in between). `record run` starts the
  command only after the opening sample, and closes the window as soon as it
  exits.
- **The whole cluster, exactly.** Every pod and the k3s server sit under the
  cluster's own cgroup (`/sys/fs/cgroup/kubepods-<cluster>`); its counters
  include containers that start or exit mid-window. *System* (k3s server, the
  agent itself) is that total minus the pods' subtree.
- **Pods, not containers.** Each pod's cgroup counts all its containers, pause
  included. Workload rows add up their pods; per-pod values (peak memory per
  pod) take the largest pod, which is the number to size a limit by.
- **Grouped by workload.** Pods are grouped by owner (Deployment,
  StatefulSet, DaemonSet, Job; or the pod itself), so a redeploy that renames
  every pod still compares workload to workload.
- **Little overhead.** One agent process streams every sample over a single
  Docker exec for the whole recording. The recorder itself runs on the host,
  outside the cluster's cgroup.

Limits of the method:

- A container that exits mid-window loses at most one interval of its usage
  from its workload's row (the cluster total keeps it).
- Memory between samples is caught only by the kernel peak (Linux ≥ 6.12).
- On a cluster whose container an older k3dev created, k3s itself runs outside
  the cluster's cgroup and isn't counted. The report says so; `k3dev destroy`,
  then `k3dev start`, recreates the container inside it.
- One run per side has no error bars. For a small difference, record each side
  more than once, after a warm-up, with the same load.

## Files

Each recording is a directory under `~/.k3dev/recordings/<cluster>/<id>/`:

| File | Content |
|---|---|
| `meta.json` | What was asked (name, labels, collectors, interval), what to measure (container, cgroup root, context), status (`starting`, `recording`, `done`, `failed`, `interrupted`), the recorder's pid |
| `samples.jsonl` | One line per interval: deltas and gauges for the cluster, the system part and each workload |
| `report.json` | The report: rewritten every couple of seconds while recording, final once stopped |
| `recorder.log` | The background recorder's errors |
| `recorder.lock` | Locked (`flock`) by the recorder for as long as it runs |

A recording is running while its recorder holds `recorder.lock`; the pid
alone can't tell, since a dead recorder's pid can be reused by another
process. The report is a pure function of `samples.jsonl`, so a recording
whose recorder died (killed, machine rebooted) still reports the window it
got; it is marked `interrupted`.

## Design

### Approaches considered

**How recordings run and are triggered**

1. *A detached recorder process per recording, with the CLI as the API
   (chosen).* `record start` spawns `k3dev record daemon <id>` in its own
   session and returns once the first sample is in; `stop` signals it and
   waits for the final report. State lives on disk, so the TUI, the desktop
   app, scripts and agents all see and control the same recordings, and none
   of them has to stay open.
2. *A long-running k3dev daemon with an HTTP or socket API.* A second process
   lifecycle to manage, and a listener to secure, for no gain over a
   single-user CLI today. If an MCP server or webhook trigger comes later, it
   can drive the same store and recorder.
3. *In-process only.* Simplest, but a script can't start a recording in one
   command and stop it in another, and closing the window loses the
   recording.

**Where the numbers come from**

1. *The k3dev agent's stream, extended (chosen).* It already runs inside the
   k3s container with the host's cgroup and PID views, on Linux, under Docker
   Desktop's VM and with remote Docker alike. Protocol 6 adds pod-level and
   cluster-level counters, throttling, I/O, network, OOM kills, a per-fd
   memory peak and on-demand samples.
2. *Reading cgroups from the host.* Linux with local Docker only, and mapping
   containers to pods needs Docker API calls.
3. *`docker stats` / metrics-server.* Averaged rates over windows k3dev
   doesn't control; not exact enough to compare runs.

### Agent protocol 6

`k3dev-agent --watch SECS [root]` (SECS may be fractional) prints one JSON
sample per line, as before, plus:

- `root`: the cluster cgroup's counters; `kp`: the pods' subtree (`kubepods*`
  children of the root).
- `pods`: one entry per pod cgroup, named from its containers, with its
  network-namespace counters.
- per container: throttling counters and the pod cgroup it sits in.
- A line on stdin asks for a sample now, marked `rq` so the reader can tell it
  from one already on its way; EOF still ends the agent.
- A sample has `nl` while Docker hasn't told the agent the containers' names
  yet; a recording's window doesn't open on one.
- `ts` starts from the wall clock and counts on from there, so setting the
  clock mid-recording doesn't move the window.
- In `--watch`, `memory.peak` is opened once per cgroup and reset after each
  read, so each sample carries the peak since the previous one (`-1` where the
  kernel can't reset it). A cgroup created after the first sample is read
  before its first reset, which keeps a new pod's startup peak.
- A pod cgroup is named from its pause container too, so a pod waiting for a
  crashed container to restart keeps its name.

Older fields are unchanged, so the pods views read protocol 6 as before.
Starting a recording reinstalls the agent when the cluster's is older.

### Code

| Path | Role |
|---|---|
| `agent/src/main.rs` | Protocol 6 |
| `src/recording/store.rs` | Directories, `meta.json`, samples, listing, resolving names |
| `src/recording/sampler.rs` | The agent stream: start, on-demand samples, parsing |
| `src/recording/intervals.rs` | Two samples → one interval of per-workload deltas (pure) |
| `src/recording/workloads.rs` | Pod → owning workload, from the Kubernetes API |
| `src/recording/report.rs` | Intervals → report; two reports → comparison; text tables |
| `src/recording/recorder.rs` | The recorder loop (daemon and `record run`) |
| `src/recording/mod.rs` | `start`, `stop`, `list`, `show`, `delete` for every frontend |
| `src/recording/cli.rs` | `k3dev record …` |
| `src/ui/components/recordings.rs`, `src/app/…` | TUI overlay, footer indicator |
| `src/desktop/recordings.rs`, `src/desktop/ui/recordings.rs`, `src/desktop/app.rs` | Desktop view state and rendering, header indicator |

### Not in this version

- Normalising by work done (CPU per request) — attach the request count as a
  `--label` for now.
- Marks inside a recording (warm-up vs steady state).
- Collectors beyond `resources`.
