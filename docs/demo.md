---
title: Recordings demo
description: A load test recorded before and after adding a cache, from the command line, the terminal UI and the desktop app.
outline: [2, 2]
---

<script setup>
import before from './public/media/before.json'
import after from './public/media/after.json'

const of = (report, name) => report.resources.workloads.find((w) => w.name === name)
const secs = (report, name) => (Math.floor(of(report, name).cpu_seconds * 10) / 10).toFixed(1)
const mib = (bytes) => (bytes / 1024 / 1024).toFixed(bytes < 10 * 1024 * 1024 ? 1 : 0)
const saved = Math.round((1 - of(after, 'api').cpu_seconds / of(before, 'api').cpu_seconds) * 100)
</script>

# Recordings demo

A small shop runs in a k3dev cluster: nginx in front, an `api` that ranks 2,500
products on every request, and Redis. Would it pay to keep the finished answer
in Redis? Record a load test, turn the cache on, record the same load again.

Both sides get the same load: 6,000 requests at 200 a second. Everything on
this page was recorded on a real cluster, and the chart draws the two
recordings as k3dev saved them.

## The answer

For the same 6,000 requests, `api` used **{{ secs(before, 'api') }} s** of CPU
time before and **{{ secs(after, 'api') }} s** after, {{ saved }}% less. The
cache has its price, and the recording shows that too: Redis sent
{{ mib(of(before, 'redis').net_tx) }} MiB before and
{{ mib(of(after, 'redis').net_tx) }} MiB after. Pick another workload to see
what it did.

<CompareRuns />

## From the command line

`k3dev record run` starts the recording, runs the command after `--`, and stops
the recording when the command exits. `compare` puts two recordings side by
side.

<CastPlayer src="/media/cli.cast" :cols="100" :rows="34" poster="npt:9:59" label="Terminal recording: the load test recorded before and after the cache is turned on, then compared" />

For a test you drive by hand, use `k3dev record start` and `k3dev record stop`
instead. Close the terminal in between if you like; the recording runs on its
own.

## In the terminal UI

`R` opens Recordings. `s` starts and stops, `m` marks the recording to compare
with, and `c` compares.

<CastPlayer src="/media/tui.cast" :cols="150" :rows="42" poster="npt:0:40" label="Terminal recording: a recording started, stopped and compared in the terminal UI" />

## In the desktop app

Name the recording, press *Start recording*, and watch the charts while it
runs. *Compare with…* picks the other side from the list.

<figure>
<video controls muted playsinline preload="metadata" poster="/media/desktop-recordings.webp" aria-label="Screen recording: a recording started, stopped and compared in the desktop app">
<source src="/media/desktop-recordings.mp4" type="video/mp4">
</video>
</figure>

## In scripts and for agents

Every `record` command takes `--json`. This fails a CI job when the change makes
`api` use over 10% more CPU time for the same load:

```bash
k3dev record compare before after --json |
  jq -e '.workloads[]
    | select(.key == "shop/Deployment/api")
    | .metrics.cpu_seconds.change_pct < 10'
```

`k3dev record run` exits with the exit code of the command it ran, so a failing
load test still fails the job.

## Try it on your machine

The shop is in the repository, in
[examples/shop](https://github.com/daylioti/k3dev/tree/main/examples/shop), with
the commands to build it and run this demo. Your numbers will differ with your
CPU. These come from a virtual machine with
{{ before.resources.cpus }} CPUs, with the cluster limited to
{{ before.resources.cpu_limit_millicores / 1000 }} CPUs and
{{ before.resources.memory_limit_bytes / 1024 ** 3 }} GiB of memory. The load
generator ran next to the cluster, outside of what is measured.

The raw reports: <a href="/k3dev/media/before.json" download>before.json</a> and
<a href="/k3dev/media/after.json" download>after.json</a>.

What each number means and how exact it is: [Recordings](features/recordings.md).
For one load test per side, small differences can be chance. Record each side a
few times before you trust a change of a few percent.
