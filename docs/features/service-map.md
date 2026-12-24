# Service Map

## Overview

A live map of which workloads talk to which, and how well: request rates,
throughput, response and connect times, resets and unanswered connections. It
is read from the packets themselves as they cross the node (see
[pod networking](pod-networking.md)), so nothing is added to the apps: no
sidecars, no instrumentation. It opens with the connections the kernel still
remembers, so there is something to see before the next request.

- **TUI:** press `g` (or *Service Map* in the command palette). The top half
  draws workloads as boxes, callers left of what they call; the table below
  lists every pair with its numbers, and the selected pair's details sit at
  the bottom. `j`/`k` select, `n` shows or hides the node's own traffic,
  `Esc` closes.
- **Desktop:** *Service map* in the sidebar. Workload cards sit in one box
  per namespace; curves join the pairs that talk, labelled with requests
  per second and median response time (or the throughput, for pairs that only
  stream), and dots run along the busy ones from
  caller to callee. Click a card, a box's header or a curve for details in
  the side panel; hovering one lights up what it talks to. `↑`/`↓` step
  through pairs, `Esc` clears the selection.
  - **Moving around:** drag the background to pan; the mouse wheel (or
    Ctrl+scroll on a trackpad) zooms about the pointer, a two-finger scroll
    pans. `+`/`-` zoom, `0` fits the whole map (as it is when the map
    opens, following it as it grows), `1` is 100 %, `F` zooms to the
    selection; the same controls sit in the corner, with a minimap once the
    map no longer fits. Zoomed out, cards show only their names, then only
    their namespace's colour; hover one for its name.
  - **Arranging:** drag a card, or a box by its header, to move it;
    *Reset layout* puts everything back.
  - **Namespaces:** each has its own colour (Kubernetes' own are grey). The
    box's `▾` or a double-click collapses a namespace into a single card
    that carries all of its traffic (rates add up, timings keep the slowest
    pair's); the side panel lists every namespace with *Collapse* and
    *Hide*.
  - **Finding:** the search box (`Ctrl+F`) dims everything that doesn't
    match a name, namespace or kind; `Enter` steps through the matches.
  - *Show pods* in the side panel opens the pod list filtered to a
    workload or namespace.
  - **Flow dots:** *Pause flow* in the toolbar stops them, *Animate flow*
    starts them again. They start paused when the window is rendered in
    software (no GPU driver), where each frame costs CPU across the whole
    window, and step at half the rate there once started; they stop while
    the window is in the background.

The map needs a running cluster. Traffic is only watched while the map is open.

## What it shows

Each **node** is a workload: the Deployment, StatefulSet, DaemonSet or Job
that owns the pods, or the pod itself when nothing owns it. The others stand
for traffic that isn't between pods:

| Node | Meaning |
|---|---|
| outside | from or to outside the cluster, including requests coming in through the ingress |
| node | the node itself: kubelet probes, the API server, host-network pods. Hidden by default, because it ties into nearly every workload |
| a Service | a Service that was dialled but has no ready pods |
| gone pod | a pod address nobody holds any more |

Each **edge** joins the side that opened the connections to the side that
accepted them, with the server ports and, when the client dialled a Service,
the Service's name.

| Metric | Window | Measured as |
|---|---|---|
| Requests/s | 10 s | each time the client sent something and the server's turn came, on new and on reused connections alike |
| Throughput | 10 s | size of the packets that carry data, open or close a connection; both directions |
| Response time p50 / p95 / max | 60 s | first packet of a request to the first packet of its answer |
| Connect time | 60 s | TCP SYN to SYN-ACK |
| Resets | 60 s | connections cut off by a TCP RST before the answer was complete, refused ones included |
| Unanswered | 60 s | connection attempts that got no reply |

Edges are coloured by health: **errors** when an attempt went
unanswered or at least half of the new connections were reset, **slow** when the p95 response
time reaches 500 ms, **idle** when nothing moved for 10 s. A pair that stays
idle for 15 minutes leaves the map.

## Limits

- **Network-level.** Response time is time to the first answer packet: it
  includes the server's processing, not the transfer of a large body. There
  are no HTTP status codes or paths.
- **Requests are told apart by turns.** That is exact for HTTP/1 and for
  protocols that ask and answer. Requests multiplexed on one connection
  (HTTP/2, gRPC) overlap, so their count and timings are approximate.
- The numbers start fresh every time the map opens; what the kernel remembers
  gives the pairs, not their history.
- **IPv4 only**, single node.
- A cluster created by a k3dev that used another pod network can't be watched:
  the map says so. Delete the cluster and start it again.

## How it works

While the map is open, k3dev runs `k3dev-net watch` in the server container
through a Docker exec. It prints one JSON line a second with the pairs that
had news, already added up, so the stream stays small however busy the cluster
is. Two sources feed it:

1. **Packet headers**, from a memory-mapped packet socket on the node, where
   all pod traffic passes. A filter in the kernel drops bare acknowledgements
   and interfaces that don't lead to pods. Only headers are read, never
   contents. Everything is measured on the pod's own link, so a response time
   is the server's, not the path's.
2. **The connection table** (conntrack), which gives the connections already
   open when the map opens, and the Service address a client dialled before
   kube-proxy picked a pod.

The address leases name the pods. k3dev looks up which workload owns a pod and
what a Service address is called in the Kubernetes API, once per unknown name.

The layout puts each workload one column right of its furthest caller and
orders each column by its neighbours' rows to cut crossings, so the picture
holds still while the numbers change. The desktop app keeps those columns
and groups each namespace's workloads into one box: boxes that use
different columns share a row of the map, and the rest stack below. Cards
ease into their new places when the map changes.

Closing the map, switching cluster or stopping it ends the watcher. It also
exits by itself when its stdin closes, so none is left behind when k3dev is
killed.

The cost depends on traffic. Measured with a load generator calling one small
Service on a VM, the watcher itself used 4–6 % of one CPU core and under
15 MiB, counted every request the generator made, and lost no packets.
Throughput of that benchmark, which does nothing but exchange tiny packets,
dropped by about 7 % while the map was open. Nothing runs once it closes.

Code: `net/src/` (`watch.rs`, `packet.rs`, `conntrack.rs`, `flows.rs`),
`src/traffic/` (`watch.rs` parsing, `graph.rs` aggregation, `layout.rs`,
`source.rs` the exec stream), the TUI overlay in
`src/ui/components/service_map.rs`, the desktop view in
`src/desktop/service_map/` (state, namespace folding, layout) and
`src/desktop/ui/traffic/` (rendering).
