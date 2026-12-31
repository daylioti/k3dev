# Configuration Reference

A complete, annotated example of every config section. Every field below is optional — omit anything you don't need and defaults apply.

## File lookup

k3dev loads the first file it finds, in order:

1. `--config <path>` (CLI flag, if given)
2. `./k3dev.yml`
3. `~/.config/k3dev/config.yml`
4. `/etc/k3dev/config.yml`

If none exist, built-in defaults are used. Format is YAML.

A file given with `--config`, or found by this lookup, that cannot be used (it is
missing, unreadable or invalid) is an error: k3dev names the file and the reason,
and does nothing. It never goes on to the next location or to the defaults, which
would act on another cluster.

`k3dev start` can also start any cluster from its global copy; see
[Global cluster configs](#global-cluster-configs).

## Full example

```yaml
# ---- Kubernetes client -----------------------------------------------------
cluster:
  kubeconfig: ""               # path to kubeconfig; empty = ~/.kube/config.
                               # The cluster's context is written there on
                               # start and removed from there on destroy
  context: ""                  # context name;       empty = current-context

# ---- K3s infrastructure (the cluster this tool manages) --------------------
infrastructure:
  cluster_name: "k3dev"        # namespaces everything: container ({name}-server),
                               # network ({name}-net), volumes, kubelet root, cgroup
                               # root, snapshots, /etc/hosts marker, kube context
  cluster_index: null          # optional; pins the index used to derive pod/service
                               # CIDRs. Omit and k3dev allocates + persists one in
                               # ~/.k3dev/clusters.json
  domain: "local.k8s.dev"      # default domain for ingresses; must be unique per cluster
  k3s_version: "latest"        # k3s image tag; pin e.g. "v1.35.2-k3s1" for a fixed version
  k3s_image_repo: "ghcr.io/daylioti/k3dev-k3s"  # image repo; tag is k3s_version. See note below.
  # api_port: 6443             # optional; omit and it is 6443 + the cluster index,
                               # so unique per cluster. A pinned port must be unique
                               # too. Published on 127.0.0.1 only; with a remote
                               # Docker host, on all its interfaces
  http_port: 80                # host port the shared router listens on
  https_port: 443
  additional_ports:            # extra "host:container" TCP port mappings; none by
    - "2345:2345"              # default. Anything else in an entry is an error
    - "8080:8080"

  router:                      # shared front router (see "Running several clusters")
    enabled: true
    image: "traefik:v3.3"

  speedup:                     # snapshot-based fast startup (see note below)
    use_snapshot: true         # false = build every new cluster from scratch
    snapshot_auto_cleanup: true  # delete old snapshots when config changes

  limits:                      # hard caps for the whole cluster; omit = no limit
    cpu: 4                     # cores (4, 2.5) or millicores ("1500m")
    memory: "8Gi"              # "8Gi" / "8G" / "512Mi" or bytes; units are binary

# ---- UI --------------------------------------------------------------------
ui:
  menu_width: "auto"           # "auto" | percentage e.g. "30%" | fixed int e.g. 40

theme: fallout                 # fallout | cyberpunk | nord

# ---- Logging ---------------------------------------------------------------
logging:
  enabled: true
  file: "/tmp/k3dev-{cluster_name}.log"   # {cluster_name} is substituted at runtime
  level: "info"                # trace | debug | info | warn | error

# ---- Placeholders ----------------------------------------------------------
# Reusable @name values — expanded at load time inside commands/info_blocks.
placeholders:
  ns: "default"
  app_selector: "app.kubernetes.io/name=myapp"

# ---- Custom commands (menu tree) -------------------------------------------
commands:
  - name: "App"
    icon: "web"                # free-form string; no enum
    commands:

      # Kubernetes target (default when `type:` is omitted)
      - name: "Shell"
        description: "Open /bin/sh in the app pod"  # shown in command palette
        exec:
          target:
            type: kubernetes   # optional — kubernetes is the implicit default
            namespace: "@ns"
            selector: "@app_selector"
            container: ""      # optional; empty = first container
            pod_name: ""       # optional; overrides selector if set
          cmd: "/bin/sh"

      # Host target — runs on your machine
      - name: "Git Status"
        exec:
          target: { type: host }
          workdir: "."
          cmd: "git status"

      # Docker target — `docker exec` into a container on the host daemon
      - name: "K3s Processes"
        exec:
          target: { type: docker, container: "k3dev-server" }
          cmd: "ps -ef"

      # Interactive input — @name tokens in `cmd` get filled by user prompts
      - name: "Run drush"
        exec:
          target: { type: kubernetes, namespace: "@ns", selector: "@app_selector" }
          cmd: "drush @command"
          input:
            command: "Enter drush command:"      # bare string = text prompt

      # Richer input forms: text / select / multi-select
      - name: "Deploy with options"
        exec:
          target: { type: kubernetes, namespace: "@ns", selector: "@app_selector" }
          cmd: "deploy.sh --env @env --features @features --note @msg"
          input:
            env:
              type: select
              prompt: "Pick environment:"
              options: [dev, staging, prod]
              default: staging                   # must match one option
            features:
              type: multi-select
              prompt: "Pick features (Space to toggle):"
              options: [auth, logging, metrics]
              default: [auth]                    # values pre-checked
              required: true                     # must select ≥1
            msg:
              type: text
              prompt: "Note:"
              default: "manual"                  # pre-fills the field
              required: true                     # must be non-empty

      # Hide entry unless a check passes (see "Visibility" below)
      - name: "Mailhog UI"
        visible: { type: pod, namespace: "@ns", selector: "app=mailhog" }
        exec:
          target: { type: host }
          cmd: "xdg-open http://mailhog.local"

# ---- Commands published by the cluster ------------------------------------
# Merged into `commands:` from labelled ConfigMaps (see "Commands from the
# cluster" below). All keys are optional; these are the defaults.
cluster_commands:
  enabled: true
  selector: "k3dev/commands=true"   # label selector the ConfigMaps must match
  namespace: ""                     # empty = every namespace
  allow_host: false                 # accept host/docker targets from ConfigMaps
  share_placeholders: []            # config placeholders ConfigMap commands may use

# ---- Info blocks (sidebar widgets) -----------------------------------------
# Each block runs its `exec` on its own interval and shows the output.
info_blocks:
  - name: "Pods"
    icon: "box"
    exec:
      target: { type: host }
      cmd: "kubectl get pods -A --no-headers | wc -l"
    interval: "10s"            # duration; min 1s; formats: Nms | Ns | Nm | Nh
    max_lines: 5               # keep only last N lines of output (applied first)
    max_length: 200            # UTF-8 safe char cap (applied after max_lines)
    visible: "test -f ~/.kube/config"   # shorthand string → host shell check

# ---- Keybindings -----------------------------------------------------------
# Full list of remappable actions + key-format rules: docs/KEYBINDINGS.md
keybindings:
  quit: "Ctrl+q"
  refresh: "F5"
  command_palette: "Ctrl+p"
  custom:
    "Ctrl+d": "App/Shell"      # value = "Group Name/Command Name"

# ---- Lifecycle hooks -------------------------------------------------------
hooks:
  env:                         # env vars exported to every hook command
    MY_VAR: "value"

  on_cluster_available:        # after k3s API responds
    - name: "Wait for nodes"
      command: "kubectl wait --for=condition=ready node --all --timeout=60s"
      workdir: "~"             # supports ~ expansion; default ~
      timeout: 120             # seconds; default 300
      continue_on_error: false # default false
      env:                     # per-hook overrides; merged on top of hooks.env
        EXTRA: "1"

  on_services_deployed:        # after Traefik is deployed
    - name: "Install app chart"
      command: "helm upgrade --install myapp ./charts/myapp"
      workdir: "~/projects/myapp"
      continue_on_error: true

  on_snapshot_created:         # after a snapshot image is committed
    - name: "Notify"
      command: "notify-send 'k3dev snapshot ready'"
      continue_on_error: true
```

Every hook is run with `KUBECONFIG` pointing at a standalone kubeconfig pinned
to the cluster the hook fired for, and `K3DEV_CONTEXT` set to that cluster's
context name. A bare `kubectl` in a hook therefore talks to the right cluster
without depending on your global `current-context` — which k3dev deliberately
never changes, and which may still point at a context left behind by a deleted
cluster. Setting `KUBECONFIG` yourself in `hooks.env` overrides this and gives
up that guarantee. If the pinned kubeconfig is missing, hooks fail without
being run; `k3dev start` writes it again, also for a running cluster.

`on_cluster_available` hooks run on every start that brings the cluster up. If
one of them fails, the cluster is left running and the start fails; the next
`k3dev start` runs them again before it goes on, and a start of a cluster
whose hooks went through does not.

k3dev stops a start that takes longer than five minutes plus the timeouts of
all configured hooks, so a hook is never cut short of the time it was given.

A hook is over when its command ends, and its timeout counts until then. A
process the command leaves running in the background (`kubectl port-forward ... &`)
is not waited for, and k3dev stops reading its output a moment after the hook
ends. Send that output somewhere, for example `>/tmp/forward.log 2>&1 &`: a
process that goes on writing to the hook's output is ended by the system on its
next write.

`on_snapshot_created` fires only when a snapshot is actually written — after the
shallow snapshot taken right after a fresh cluster comes up, and after the deep
snapshot taken once Traefik and the `on_services_deployed` hooks have finished.
Starting from an existing snapshot does not fire it. A failing hook here is
reported but never fails cluster startup, since the cluster is already running.

## Resource limits (`limits`)

`infrastructure.limits` caps how much CPU and memory the whole cluster can use:
k3s itself and every pod together. Either limit can be set alone. Leave one
out and that resource has no limit.

```yaml
infrastructure:
  limits:
    cpu: 4          # or 2.5, or "1500m"
    memory: "8Gi"   # or "8G", "512Mi", or bytes
```

- **Strict.** The limits are written on the cluster's cgroup
  (`/sys/fs/cgroup/kubepods-<cluster_name>`). Every pod's cgroup is under it,
  and the cluster container is created inside it too. CPU over the limit is
  throttled. Memory over the limit is reclaimed, then the kernel's OOM killer
  ends a process inside the cluster, a pod before k3s (kubelet protects its
  own process). A memory limit also rules out swap.
- **The scheduler knows.** kubelet is told the same numbers, so the node's
  allocatable CPU and memory equal the limits (`kubectl describe node`). Pods
  whose requests don't fit stay `Pending` instead of overfilling the cluster.
- **Applied on every start.** Edit the limits and run `k3dev start`, or
  `k3dev restart` if the cluster is running. A running cluster gets new limits
  at once, and the node's allocatable follows on the next restart. Removing a
  limit lifts it on the next start. Limits don't affect snapshots.
- **Shown.** The TUI's Pods panel title and the desktop app's pod toolbar show
  how much of each limit the pods use, and every pod's CPU and memory become a
  share of the cluster's limit. Without a limit, usage is shown as before,
  against the pod's own limit. The desktop sidebar and `k3dev info` list the
  limits.

Needs cgroup v2. With memory below about 1 GiB, k3s and the system pods
(CoreDNS, Traefik) may not come up, and start warns about it.

A cluster container created before limits existed runs k3s outside the
cluster's cgroup. Its pods are still limited, and start warns that k3s isn't.
`k3dev destroy`, then `k3dev start`, recreates the container inside it.

## K3s image (`k3s_image_repo`)

The cluster image is `{k3s_image_repo}:{k3s_version}`. The default repo,
`ghcr.io/daylioti/k3dev-k3s`, is a k3dev-published rebuild of `rancher/k3s` with the
`socat` and `k3dev-agent` helpers baked in, so a fresh cluster comes up without
runtime binary injection. Tags mirror the upstream `rancher/k3s` tags exactly
(e.g. `v1.36.4-k3s1`), and images are published for `linux/amd64` and `linux/arm64`.

`k3s_version` defaults to `latest`, which tracks the newest k3s release published to
the repo. Note that Docker only resolves a tag when the image is missing locally, so
an already-pulled `latest` keeps being reused until you `docker rmi` it. Snapshots stay
valid too, since the snapshot hash is over the tag string, not the resolved digest — a
kept snapshot restores the old k3s build even after the image is gone. Moving to a newer
`latest` therefore needs both: remove the cached image *and* drop the snapshots
(`k3dev delete-snapshots`, or `k3dev destroy --all`). Pin a version tag when you need a
specific k3s release.

The image also has a base snapshot: the state of a cluster with Traefik already
installed, without any keys, tokens or addresses. A new cluster starts from it
instead of installing Traefik with Helm again. `speedup.use_snapshot: false` turns
this off along with the cluster's own snapshots.

Set `k3s_image_repo: "rancher/k3s"` to use the upstream image instead; k3dev then
injects the helpers into the running container at startup (the previous behavior).
Only the tags published to the chosen repo are available — the k3dev image is built
for the latest patch of the newest four k3s minor lines.

## What the cluster leaves out

A k3dev cluster is one local node whose pods run through Docker. It runs without
the parts of k3s that such a node can't use or rarely needs:

| Left out | When a workload needs it |
| --- | --- |
| metrics-server | There is no metrics API. Install metrics-server for `kubectl top` and for HorizontalPodAutoscalers on CPU or memory. k3dev's own stats don't need it. |
| ServiceLB | A `LoadBalancer` Service gets no address. Use an Ingress, or a NodePort published with `additional_ports`. |
| Cloud controller manager | There is no cloud to manage; nothing to install. |
| Network policy controller | NetworkPolicy objects are accepted but not enforced. |
| RuntimeClasses for containerd runtimes | Pods run through Docker, not containerd. Leave `runtimeClassName` out of the pod. |
| Gateway API | Nothing in the cluster implements it: Traefik's provider for it is off. Install a controller that does, and the CRDs if the cluster doesn't have them (see below). |

Whether the Gateway API CRDs are there depends on the k3s version. Where k3s packages
them as a component of their own, k3dev turns that off, and applying an `HTTPRoute`
fails with `no matches for kind`. Where they are part of the Traefik CRD chart that
k3s bundles, they are still installed, and an `HTTPRoute` is accepted but does nothing
without a controller.

What is left out is set when a cluster is created. An existing cluster keeps what it
was created with until you run `k3dev destroy`, then `k3dev start`.

The in-cluster Traefik and the shared router don't check for new Traefik versions.

## Command target types

- **`host`** — runs in your local shell; use `workdir` to set the directory. Like hooks, it gets `KUBECONFIG` (the cluster's pinned kubeconfig) and `K3DEV_CONTEXT`, so a bare `kubectl` reaches this cluster whatever your `current-context` is. The same applies to host-target info blocks and `visible:` checks.
- **`docker`** — `docker exec` into a running container on the host daemon; requires `container`.
- **`kubernetes`** — `kubectl exec` style; pod is located by `selector` OR `pod_name` (one required). Optional `namespace` (defaults to current) and `container` (defaults to first). This is the implicit default when `type:` is omitted. The TUI runs it in the pod's interactive shell tab; the [desktop app](DESKTOP.md) runs it without a terminal and streams its output, so interactive commands need the TUI.

## Placeholders and @name

Any `@name` token inside a command's `name`, `workdir`, `cmd`, or `target.*` string is replaced at load time with the value from the top-level `placeholders:` map. Tokens from `input:` prompts are filled at execution time instead, and use the same `@name` form inside `cmd`.

## Input prompts (`input:`)

Each entry under `input:` defines one prompt, keyed by the `@name` placeholder it fills. Two YAML shapes are accepted:

- **Shorthand** — bare string is a plain text prompt: `command: "Enter command:"`.
- **Detailed** — map with `type:` of `text`, `select`, or `multi-select`.

| `type:`        | Fields                                            | Substituted value                                        |
| -------------- | ------------------------------------------------- | -------------------------------------------------------- |
| `text`         | `prompt`, `default?`, `required?` (default false) | The text the user typed                                  |
| `select`       | `prompt`, `options`, `default?`                   | The selected option (always exactly one)                 |
| `multi-select` | `prompt`, `options`, `default?`, `required?`      | Selected options joined by a single space (e.g. `a c`)   |

Form keys: `Tab`/`Shift+Tab` move between fields, `Up`/`Down` move within a select / multi-select, `Space` toggles in a multi-select, `Enter` on **Submit** confirms (with required-field validation), `Esc` cancels. In the desktop app `Enter` runs the command from any field, and options can be clicked.

## Visibility (`visible:`)

Hides a command or info block until a check returns true, re-evaluated on `interval` (default `5s`). Supported shapes:

```yaml
visible: "test -f /etc/hosts"                               # shorthand — host shell, exit 0 = visible
visible: { type: pod, namespace: default, selector: app=x } # ≥1 matching pod exists
visible: { type: container, container: k3dev-server }       # docker container exists
visible: { type: exec, target: {...}, cmd: "..." }          # full ExecConfig; exit 0 = visible
visible: { type: pod, ..., interval: "10s" }                # override re-check cadence
```

## Commands from the cluster (ConfigMaps)

Besides the config file, commands can live in the cluster itself, e.g. shipped
in an app's Helm chart next to the workloads they act on. k3dev reads every
ConfigMap matching `cluster_commands.selector` (default `k3dev/commands=true`)
in `cluster_commands.namespace` (default: every namespace). Each data key ending
in `.yaml` or `.yml` holds a `commands:` section, and optionally a
`placeholders:` section, in exactly the config file's form; other keys are
ignored. A document with any other top-level section is rejected and reported,
so a typo like `command:` doesn't silently load nothing.

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: shop-commands
  namespace: shop
  labels:
    k3dev/commands: "true"
data:
  commands.yaml: |
    placeholders:
      app: "app.kubernetes.io/name=shop"
    commands:
      - name: "Shop"
        commands:
          - name: "Shell"
            exec:
              target: { selector: "@app" }   # no namespace: runs in `shop`
              cmd: "/bin/sh"
          - name: "Clear cache"
            visible: { type: pod, selector: "@app" }
            exec:
              target: { selector: "@app" }
              cmd: "bin/console cache:clear"
```

- **Watched, not just read.** While the cluster runs, the ConfigMaps are
  watched: creating, editing, relabelling or deleting one updates the menu,
  command palette and keybindings within a moment, in the TUI and the desktop
  app alike. When the cluster stops, its commands leave the menu until it is
  back.
- **Merging.** Groups with the same name are combined into one, as are
  submenus (entries without `exec`); names compare ignoring case. When a
  command name clashes, the first definition wins: the config file's, then the
  ConfigMaps' in namespace/name order (keys in name order within one). So your
  own `k3dev.yml` can override a command the cluster publishes. New groups and
  commands are added after the existing ones.
- **Placeholders.** A document's `placeholders:` apply to its own commands.
  The config file's placeholders reach them only for the names listed in
  `cluster_commands.share_placeholders` (none by default), and a listed name
  takes the config file's value over the document's. That way a ConfigMap can
  ship defaults that each developer overrides locally (e.g. the `@ns` an app
  was installed into, with `share_placeholders: [ns]`), but it can't pull a
  token or path from your config file into a command just by naming it. An
  `@name` that gets no value either way is left as an input prompt, as in the
  config file.
- **Namespace.** A `kubernetes` target or a `type: pod` visibility check without
  a `namespace` defaults to the ConfigMap's own namespace, so commands shipped
  with an app find it wherever the app is installed.
- **Errors.** A document that fails to parse or validate is skipped and reported
  as a warning naming the ConfigMap and key, in the log file (and as a notice
  in the desktop app); the other documents still load.
- **Trust.** Anything that may write a ConfigMap in the cluster (a chart you
  installed, a controller with ConfigMap access) can publish commands, so they
  are held to a narrower set than the config file's. A ConfigMap's `visible:`
  checks must be `type: pod` or `type: container`: checks that run a command
  run on a timer without anyone choosing them, and are refused even in a pod (a
  privileged one reaches the host). Commands must use a `kubernetes` target
  unless the config file sets `allow_host: true`; `host` and `docker` targets
  run on your machine. A document breaking either rule is refused whole and
  reported like any other error. Of the config file's placeholders they only
  see those in `share_placeholders`. ConfigMap commands still run with your
  kubeconfig's rights when you pick them, so narrow the selector or
  `namespace` to sources you trust, or set `enabled: false` to read commands
  from the config file only.

## Links

- Keybindings reference & key-format rules — [docs/KEYBINDINGS.md](KEYBINDINGS.md)
- CLI flags and headless subcommands — [docs/CLI.md](CLI.md)
- Starter example config — [configs/k3dev.example.yml](../configs/k3dev.example.yml)

## Running several clusters at once

Several k3dev clusters can be up and serving simultaneously on the same host
Docker daemon, so pods keep running images built with plain `docker build`.

Give each cluster its own config file and start them with `-c`:

```bash
k3dev -c ./projecta.yml start
k3dev -c ./projectb.yml start
```

Each config must differ in:

| Field | Why |
|---|---|
| `cluster_name` | Namespaces the container, network, volumes, kubelet root-dir, cgroup root, snapshot images, `/etc/hosts` marker and kubeconfig context. |
| `domain` | Host header / SNI is the only thing the shared router can route on, so two clusters must never claim the same domain. |
| `api_port` | Only when pinned: left unset it is `6443 + index` and differs automatically. Published directly on the host (loopback only unless Docker is remote); it can be neither Host- nor SNI-routed. |
| `additional_ports` | Raw host publishes — they collide like any other port. |

`http_port` / `https_port` are the **host** ports the shared `k3dev-router`
container listens on, and are normally 80/443 for every cluster. The in-cluster
Traefik NodePorts stay 80/443 regardless.

### The shared router

With `infrastructure.router.enabled: true` (the default) a single
`k3dev-router` container owns host `:80`/`:443`, attaches to every cluster's
Docker network, and forwards by Host header (HTTP) or SNI (HTTPS, with TLS
passthrough so each cluster's own Traefik still terminates TLS against the
`~/.k3dev/ca` chain). Cluster containers publish no HTTP ports of their own.
This is what lets every cluster keep clean URLs — `https://app.projecta.dev`
with no port suffix.

Set `router.enabled: false` to go back to publishing `http_port`/`https_port`
straight from the cluster container. Only one cluster can then own 80/443, and
the rest need distinct ports and lose clean URLs.

### Networking

Each cluster gets a persisted index (`~/.k3dev/clusters.json`, or pin it with
`cluster_index`) that derives `--cluster-cidr=10.{42+2i}.0.0/16`,
`--service-cidr=10.{43+2i}.0.0/16` and a matching `--cluster-dns`. Index 0
reproduces the k3s defaults exactly. Pod networking is namespaced inside each
container, so overlapping ranges would not break anything, but distinct ones
keep diagnostics honest and leave room for host routes.

`k3dev destroy` keeps the index reserved for as long as it keeps the cluster's
snapshot: the snapshot holds these addresses, and only a cluster with the same
index can start from it. `k3dev destroy --all` and `k3dev delete-snapshots` (for
a destroyed cluster) give the index back.

An unset `api_port` follows from the index too, so k3dev never guesses one: when
`~/.k3dev/clusters.json` exists but cannot be read, commands fail, leave the
file as it is and say how to restore it.

### Switching cluster in the TUI

Press `c` (or click the `[name ▾]` badge at the top left, or pick
"Switch Cluster" from the command palette) to switch the running TUI to another
cluster. The overlay lists every cluster, its domain, its API port and whether
it is currently up, filtered as you type.

A cluster is defined by its whole config file — menu, hooks, info blocks,
keybindings, theme — not just a kube context, so switching reopens the TUI
against the target's config rather than repointing the current one. The
cluster → config-file map is built automatically: every config the TUI opens,
or that `k3dev -c <file> start` / `restart` runs against, is remembered in
`~/.k3dev/configs.json`. A running cluster with no recorded config (for example
one started without a config file) is listed as `no config` and cannot be
switched to until you open or start it once with `k3dev -c <file>`.

Deleting `~/.k3dev/configs.json` only empties the switcher list; it has no
effect on the clusters themselves. When the file cannot be read, k3dev warns and
leaves it as it is.

### Global cluster configs

`k3dev start` keeps a global copy of the config it starts from, one file per
cluster name, in `~/.config/k3dev/clusters/<cluster_name>.yml`
(`~/Library/Application Support/k3dev/clusters/` on macOS). A cluster started
once from its project can then be started from any directory:

```bash
cd ~/src/projecta && k3dev start   # copies ./k3dev.yml as "projecta"
cd ~ && k3dev start projecta       # starts it from the copy
cd ~ && k3dev start                # no k3dev.yml here: pick a cluster
```

- **Copies merge by cluster name.** A config whose cluster has no copy yet is
  copied without asking. The copies of other clusters are left alone.
- **A changed config asks first.** When a cluster already has a copy and the
  config you start from differs, because you edited it or because it is
  another file that uses the same `cluster_name`, `k3dev start` lists the
  sections that changed and asks before replacing the copy (Enter means yes).
  The start itself always uses the config you started from. Without a terminal
  to ask on, the copy is left as it is.
- **A refused start copies nothing.** Without a Docker daemon that k3dev can
  use, there is no cluster for a copy to start again.
- **Only project configs are copied.** Configs already in `~/.config/k3dev/`
  or `/etc/k3dev/` are global already.
- **A copy runs from its project.** A copy's first line records the file it
  came from. Hooks and host commands resolve relative paths against the
  working directory, so a start from the copy runs from that file's
  directory, as a start in the project would.
- **Picking.** `k3dev start` with no `k3dev.yml` in the directory and no
  `--config` lists the copies and `~/.config/k3dev/config.yml` to pick from
  (by number or name). If there is only one, it starts without asking. With
  several and no terminal, it fails and asks you to name one:
  `k3dev start <cluster>`.

Only `start` reads the copies. `stop`, `restart` and the other subcommands
still use the normal file lookup, so outside the project use
`k3dev -c ~/.config/k3dev/clusters/<cluster_name>.yml stop`. Delete a copy to
drop a cluster from the list.

### Kubeconfig

`~/.kube/config` is **merged**, never overwritten: each cluster contributes a
cluster/user/context all named after `cluster_name`, and any unrelated contexts
are left alone. `kubectl config get-contexts` lists them all;
`kubectl --context projecta ...` targets one.

### How clusters stay out of each other's way

Every cluster runs k3s with `--docker`, so its kubelet drives its own embedded
cri-dockerd against the **shared host Docker daemon** — which is what lets pods
run images built with a plain `docker build`. Left alone, each kubelet would
enumerate the other cluster's pod containers, find their pod UIDs unknown, and
garbage-collect them, including running sandboxes.

k3dev inserts `k3dev-criproxy` between cri-dockerd and dockerd. It stamps a
`k3dev.cluster` label on every container the cluster creates and filters
container listings by that label, so each kubelet only ever sees its own pods.
The binary is baked into the `ghcr.io/daylioti/k3dev-k3s` image and uploaded at
startup otherwise; nothing needs configuring.

The proxy also sets pod containers to Docker's `json-file` log driver, rotated
at 10 MiB × 5 files (kubelet's own defaults). `kubectl logs` reads the log file
Docker records for a container, and Docker records one only for `json-file`:
under any other default, such as Docker Desktop's `local`, every `kubectl logs`
would fail.

Beyond the CRI, each cluster gets its own Docker volumes, kubelet root-dir
(kubelet's manager-state files are flat and unkeyed), and kubelet cgroup root
(`/kubepods-{cluster_name}` — kubelets reconcile away pod cgroups they don't
recognize).

### Known limitations

- A TCP `DOCKER_HOST` (Colima/OrbStack in TCP mode) bypasses the unix-socket
  proxy, so that setup supports one cluster at a time, and `kubectl logs` works
  only if the daemon's default log driver is `json-file`.
- Whichever cluster starts second retunes host-wide `nf_conntrack_max`. k3dev
  sets no conntrack values, so all clusters use identical defaults and this is a
  non-event unless you override them per cluster.
- Image garbage collection is disabled (`image-gc-high-threshold=100`): one
  kubelet must not remove an image another cluster is using. Image lifecycle is
  the host's job — use `docker rmi`.
- There is no cross-cluster pod-to-pod routing.

### Migration from a single-cluster install

Volume and kubelet-root names are now per-cluster, which orphans state written
by older versions. Once, before upgrading:

```bash
k3dev destroy                      # or: docker volume rm k3s-rancher-data k3s-local-pv-data
docker rmi $(docker images -q --filter 'reference=k3dev-snapshot-*')
```

The first start after upgrading rebuilds the snapshot. Snapshot images written
by older versions carry no `k3dev.cluster` label, so the now per-cluster
snapshot cleanup (including `destroy --all`) never matches them — hence the
one-off `docker rmi`. Stale unbracketed `# k3dev-ingress` lines in
`/etc/hosts` are cleaned up automatically on the next hosts update.
