# Pod Networking

**Status:** ✅ Done

## Overview

One node on one developer machine needs little from a pod network: every pod
gets an address and reaches everything else. k3dev brings a small one of its
own, `k3dev-net`, a single static binary in the k3s server container. There is
no agent pod, no overlay, no bridge and no eBPF, and nothing to configure.

There are no rules either. Every pod reaches every other pod, Service and the
internet; `NetworkPolicy` objects are accepted by the API server and ignored.
Test policies on a cluster whose CNI enforces them.

A cluster created by an older k3dev keeps the network it was created with
until it is destroyed and created again.

## How it works

k3s runs with `--docker`, so pods are containers on the host's Docker daemon
while kubelet, cri-dockerd and the CNI plugin run in the server container.
`k3dev-net` does three jobs there:

- **`setup`**, from the server container's start script on every start: puts
  the gateway address on `lo`, turns on IP forwarding, adds one masquerade rule
  for traffic leaving the pod range, makes unused pod addresses fail at once
  (an `unreachable` route), and writes the CNI config.
- **the CNI plugin**, once per pod: leases an address and joins the pod to the
  node with a veth pair and a `/32` route. Pods are routed, not bridged, so the
  host needs no `br_netfilter`.
- **`watch`**, only while a [service map](service-map.md) is open: reports who
  talks to whom.

Leases are files in `/run/k3dev-net/leases`, one per address, naming the pod
that holds it. Addresses are handed out in turn, so a deleted pod's address
isn't reused right away.

The rest is stock k3s: kube-proxy serves Services and NodePorts, and the
`portmap` and `loopback` plugins from the k3s image serve `hostPort` and the
pod's `lo`.

`hostNetwork` pods join the server container's network namespace instead of
the machine's: the CRI proxy (`k3dev-criproxy --node`) creates their sandboxes
there, because to Kubernetes that container is the node. With a TCP
`DOCKER_HOST` there is no CRI proxy, and they land in the Docker host's
namespace.

The binary is part of the k3dev k3s image and is copied in at start when the
image has none or another version. The start script is part of the snapshot
hash, so a change to the network invalidates older snapshots.

`k3dev diagnostics` shows the network under "Pod network (CNI) ready".

## Footprint

Nothing runs between pod starts, so the network costs no memory or CPU of its
own while the service map is closed. Against Cilium, which k3dev used before,
with the same workload on the same small VM:

| | Cilium | `k3dev-net` |
|---|---|---|
| Fresh cluster, until the ingress serves | 52 s | 32 s |
| Stop + start, until the ingress serves | 16–17 s | 10 s |
| Start from a snapshot, until the ingress serves | 18–27 s | 14 s |
| Idle memory of the whole cluster (heap + kernel, page cache excluded) | 778 MiB | 529 MiB |

## Limits

- **IPv4 only**, one node, up to 253 pod addresses (kubelet itself stops at
  110 pods by default).
- **No NetworkPolicy**, by design.
- **inotify instances.** Every pod container's shim, each kubelet and k3s hold
  inotify instances as root on the Docker host, and many distributions allow
  128. Past the limit the next kubelet dies with "too many open files" and the
  cluster never answers. `k3dev start` and `k3dev preflight` warn before that
  happens. To raise it:

  ```bash
  sudo sysctl fs.inotify.max_user_instances=512
  echo fs.inotify.max_user_instances=512 | sudo tee /etc/sysctl.d/99-k3dev-inotify.conf
  ```

Code: `net/` (the binary), `src/cluster/network.rs` (the start script's part).
