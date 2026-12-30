# CLI Reference

Running `k3dev` with no arguments launches the interactive TUI (or, when started without a terminal, the desktop app). Passing any subcommand runs the action headlessly, prints colored output to stdout, and exits with a conventional status code (`0` on success, `1` on failure).

## Global Flags

| Flag | Description |
|------|-------------|
| `-c, --config <PATH>` | Override the config file location. Applies to every subcommand. `K3DEV_CONFIG` sets it too. |
| `-h, --help` | Print help |
| `-V, --version` | Print version |

Config resolution (when `--config` is not provided) follows the same order as the TUI: `./k3dev.yml` → `~/.config/k3dev/config.yml` → `/etc/k3dev/config.yml`. `k3dev start` also knows the global copies of cluster configs: see [Global cluster configs](CONFIGURATION.md#global-cluster-configs).

## Desktop App

| Command | Description |
|---------|-------------|
| `k3dev desktop` | Open the desktop app (alias `k3dev gui`), or the window of the one already running for this config. Not in the `-musl` builds. |
| `k3dev desktop --install` | Add applications menu entries for the desktop app and the TUI, pointing at this binary (and at `--config`, if given). |
| `k3dev desktop --uninstall` | Remove those launcher entries. |

See [DESKTOP.md](DESKTOP.md).

## Cluster Lifecycle

| Command | Description |
|---------|-------------|
| `k3dev start` | Start the cluster (uses a snapshot if available). Outside a project with no `--config`, pick it from the clusters with a global config. A project's config is copied to the global configs on start; when the copy differs, you are asked whether to update it. |
| `k3dev start <cluster>` | Start a cluster from its global config, from any directory. |
| `k3dev stop` | Stop the running cluster container. |
| `k3dev restart` | Stop then start the cluster. |
| `k3dev destroy` | Delete the cluster: k3s container, pod containers, volumes (all PV data), network and kubeconfig entries. Snapshot images are kept, so the next start restores cluster state from a matching snapshot. Exits `1` when a volume cannot be removed: left behind, it would bring the old cluster back on the next start. |
| `k3dev destroy --all` | Same, plus the snapshot images — the next start creates a fresh cluster. |
| `k3dev info` | Show cluster metadata (name, version, endpoints). |
| `k3dev delete-snapshots` | Remove this cluster's snapshot images. |

## Health Checks

| Command | Description |
|---------|-------------|
| `k3dev preflight` | Verify the host is ready to start a cluster (Docker, its cgroup driver, ports, etc.). Non-zero exit on failure, with the same fix `start` would suggest. |
| `k3dev diagnostics` | Run the full diagnostics suite against a running cluster. Non-zero exit if any check fails. |
| `k3dev bench` | Benchmark k3dev's own startup performance + data-path functionality. Non-zero exit if a phase is over budget. Add `--json` for machine-readable output. |

Output is streamed as each check runs, with a pass/fail summary at the end.

`k3dev bench` times the real code paths the TUI uses on launch — config load,
`App::new()`, cluster status check, K8s client init, pod listing, Docker pod
stats — and the end-to-end time until pods become visible after opening k3dev
(scheduler gating included). Per-phase budgets are overridable via
`K3DEV_BENCH_<PHASE>_MS` (e.g. `K3DEV_BENCH_TIME_TO_PODS_E2E_MS=4000`). With no
running cluster, cluster-dependent phases are skipped (exit 0); when Docker does
not answer, the status check fails (exit 1). The `perf` suite
of the local end-to-end tests (`test/run.sh perf`) runs it in a throwaway VM and
compares the phases with earlier runs.

## Networking

| Command | Description |
|---------|-------------|
| `k3dev update-hosts` | Sync `/etc/hosts` with ingress entries. Run it without `sudo`: it asks for sudo only to write the file, and prints the lines if that fails or the file is read-only. Exits `1` and leaves the file alone when the cluster cannot be asked. `K3DEV_HOSTS_FILE` names another file for k3dev to keep the entries in, for trying it out without touching the system's. |

## Pod Operations

| Command | Description |
|---------|-------------|
| `k3dev pods [-n, --namespace NS]` | List pods. Defaults to all namespaces. |
| `k3dev logs POD [-n NS] [--container C] [-t, --tail N] [-f, --follow]` | View pod logs. `--follow` delegates to `kubectl logs -f`. |
| `k3dev describe POD [-n NS]` | Describe a pod (equivalent to `kubectl describe pod`). |
| `k3dev exec POD [-n NS] [--container C] [--cmd /bin/sh]` | Interactive shell/command inside a pod. Uses `kubectl exec -it` for a real TTY. |
| `k3dev delete-pod POD [-n NS]` | Delete a pod. |
| `k3dev restart-pod POD [-n NS]` | Delete a pod and let its controller recreate it. |

Defaults: `--namespace default`, `--tail 100`, `--cmd /bin/sh`.

## Recordings

Measure the cluster's resource usage over a window, then compare two windows
(before and after a change, under the same load). See
[features/recordings.md](features/recordings.md) for what is measured and how.

| Command | Description |
|---------|-------------|
| `k3dev record start [opts]` | Start a recording in the background. Prints its id once the first sample is in. |
| `k3dev record stop [REC]` | Stop it (the running one when only one runs) and print the report. |
| `k3dev record run [opts] -- CMD...` | Record exactly while `CMD` runs; exit with its exit code. |
| `k3dev record status [REC]` | The report so far of a running recording. |
| `k3dev record list [--all]` | Recordings of this cluster (`--all`: of every cluster). |
| `k3dev record show REC` | A recording's report. |
| `k3dev record compare BASE OTHER` | Two reports side by side, with the change in percent. |
| `k3dev record delete REC...` | Delete recordings. |

`REC` is an id, or a name, meaning the latest recording with that name that
started. Every `record` command takes `--json`; with `record run` the JSON
report is the last line of output, after the command's own.

Options of `start` and `run`:

| Option | Default | Meaning |
|--------|---------|---------|
| `--name NAME` | none | Label, e.g. `before`, `after`, `cache-on` |
| `--duration DUR` | none | Stop on its own after `30s`, `5m`, `1h` |
| `--interval DUR` | `1s` | Sampling interval for percentiles and charts (100ms to 60s); totals don't depend on it |
| `--label KEY=VALUE` | none | Free-form metadata, repeatable (commit, branch, load profile) |
| `--collect LIST` | `resources` | What to collect, comma-separated |

```bash
k3dev record start --name before --label commit=$(git rev-parse --short HEAD)
hey -z 60s -c 50 http://api.myapp.dev/
k3dev record stop

# after the change, time the window to the load exactly
k3dev record run --name after -- hey -z 60s -c 50 http://api.myapp.dev/

k3dev record compare before after
```

Recordings live in `~/.k3dev/recordings/<cluster>/<id>/` and keep running when
the terminal, TUI or desktop app that started them closes.

## Packet Capture

Write a pod's or a container's network traffic to a `.pcap` file, for
Wireshark or `tcpdump -r`. The capture runs in a short-lived sidecar container
that shares the target's network, so nothing is installed in the pod.

| Command | Description |
|---------|-------------|
| `k3dev capture --pod POD [-n NS] [opts]` | Capture a pod's traffic. `--namespace` defaults to `default`. |
| `k3dev capture --container NAME [opts]` | Capture a Docker container's traffic. |

One of `--pod` and `--container` is required. `Ctrl+C` ends the capture and
keeps the file.

| Option | Default | Meaning |
|--------|---------|---------|
| `--iface IFACE` | `any` | Interface to capture on |
| `-f, --filter FILTER` | none | BPF filter, e.g. `"port 80 or icmp"` |
| `-d, --duration DUR` | none | Stop on its own after `30s`, `5m`, `1h` |
| `--max-bytes SIZE` | none | Stop at this size, e.g. `100M`, `1G` |
| `--out PATH` | generated | The file to write |
| `--out-dir DIR` | from the config | Directory for a generated file name |
| `--image IMAGE` | from the config | Sidecar image |
| `--open` | off | Open the file in Wireshark when the capture ends |

```bash
k3dev capture --pod api-7d9f -n shop -f "port 6379" -d 30s
```

## Docker Passthrough

| Command | Description |
|---------|-------------|
| `k3dev docker <args>...` | Run `docker` against the cluster's Docker daemon, bypassing any Docker Desktop proxy. All arguments are forwarded verbatim. |

Examples:

```bash
k3dev docker ps
k3dev docker images
k3dev docker logs -f <container>
```

Docker Desktop's socket hides the clusters' pod containers. When the daemon runs
in a VM (always on macOS; on Linux with Docker Desktop, Colima or Rancher
Desktop), `k3dev docker` therefore goes through a shared `k3dev-docker-relay`
container to the VM's raw Docker socket. The relay serves every cluster, listens
on a Docker-assigned port bound to `127.0.0.1` only, and is removed once no
cluster is running. With a daemon on the same Linux machine, or a TCP or remote
Docker endpoint, `docker` runs directly with your own environment, plus a
`DOCKER_HOST` when k3dev found the daemon at a socket `docker` would not look for.
`start`, `stop` and `destroy` use a relay of their own for the moment it takes to
remove the cluster's pod containers.

k3dev picks the daemon in the order the `docker` command does: `DOCKER_HOST`, the
context named by `DOCKER_CONTEXT`, the context selected with `docker context use`.
Contexts and registry logins are read from `~/.docker`, or from the directory in
`DOCKER_CONFIG`. Only when none of them selects a daemon does k3dev try the
well-known socket locations.

A selected daemon that k3dev cannot use is an error that names it, never replaced
by another one: a socket that does not exist, a context that does not exist, or an
address other than `unix://`, `tcp://` or `http://`. `ssh://` is not supported.
If a removed tool left its context selected, `docker context use default` goes
back to the default daemon.

## Examples

```bash
# Start the cluster and tail logs of a pod, in one shell session
k3dev start && k3dev logs my-app -f

# Use an alternate config file for a second cluster
k3dev -c ./ci.k3dev.yml start
k3dev -c ./ci.k3dev.yml diagnostics

# Start a cluster started once from its project, from anywhere
k3dev start projecta

# Shell into the first drupal pod in the `web` namespace
k3dev exec drupal-0 -n web --cmd /bin/bash

# Run a preflight check in CI, fail the job if anything is wrong
k3dev preflight || exit 1

# Measure a load test and compare it with the last run named "before"
k3dev record run --name after -- ./load-test.sh && k3dev record compare before after
```

## Exit Codes

| Code | Meaning |
|------|---------|
| `0` | Success |
| `1` | Operation failed, timed out, or a health check reported failures |

`start` and `restart` also exit `1` when the cluster came up but the shared
router, Traefik or a lifecycle hook failed. The last line names what failed, and
the cluster stays up. Hooks with `continue_on_error: true` and
`on_snapshot_created` hooks only print a warning. So does an `/etc/hosts` update
that needs root.

Every lifecycle command exits `1` when Docker is missing or not running,
including `stop` and `destroy`: k3dev cannot tell then whether there is anything
to stop.
