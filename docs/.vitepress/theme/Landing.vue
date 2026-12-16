<script setup lang="ts">
import { ref } from 'vue'
import { withBase } from 'vitepress'

const INSTALL = 'curl -fsSL https://raw.githubusercontent.com/daylioti/k3dev/main/install.sh | bash'

const copied = ref(false)
async function copy() {
  await navigator.clipboard.writeText(INSTALL)
  copied.value = true
  setTimeout(() => (copied.value = false), 1600)
}

const views = [
  { id: 'desktop', label: 'Desktop app', command: 'k3dev desktop', src: '/media/desktop-pods.webp', alt: 'The desktop app listing the pods of a cluster with their CPU and memory' },
  { id: 'terminal', label: 'Terminal UI', command: 'k3dev', src: '/media/tui-main.webp', alt: 'The terminal UI with the command menu, ingress entries and pods of the same cluster' },
]
const view = ref(views[0])
</script>

<template>
  <div class="landing">
    <section class="hero">
      <h1>Run K3s clusters on your machine, and see what they use</h1>
      <p class="lead">
        k3dev runs K3s in Docker and gives you the cluster in a terminal UI, a desktop app and a
        CLI for scripts. It is one binary, for Linux and macOS.
      </p>
      <div class="install">
        <code>{{ INSTALL }}</code>
        <button type="button" @click="copy">{{ copied ? 'Copied' : 'Copy' }}</button>
      </div>
      <p class="hero-links">
        <a :href="withBase('/getting-started')">Get started</a>
        <a href="https://github.com/daylioti/k3dev">Source on GitHub</a>
      </p>
    </section>

    <section class="views" aria-label="The two interfaces">
      <div class="views-bar">
        <label v-for="v in views" :key="v.id">
          <input v-model="view" type="radio" name="view" :value="v" /><span>{{ v.label }}</span>
        </label>
        <code>$ {{ view.command }}</code>
      </div>
      <img :src="withBase(view.src)" :alt="view.alt" width="1600" height="1000" />
    </section>

    <section class="measure">
      <div class="measure-text">
        <h2>Measure a change, before and after</h2>
        <p>
          Record the cluster while a load test runs, change something, record again. k3dev reads
          the kernel's cumulative counters at both ends of the window, so the totals are exact and
          the two runs compare workload by workload.
        </p>
        <pre><code><span class="p">$</span> k3dev record run --name before -- ./load.sh
<span class="p">$</span> kubectl -n shop set env deploy/api CACHE=on
<span class="p">$</span> k3dev record run --name after -- ./load.sh
<span class="p">$</span> k3dev record compare before after</code></pre>
        <p><a :href="withBase('/demo')">Watch the whole demo</a></p>
      </div>
      <CompareRuns brief />
    </section>

    <section class="map">
      <div>
        <h2>See which services talk to each other</h2>
        <p>
          The service map draws live traffic between workloads, with connections per second,
          response times and errors for each pair. Your apps need no sidecars and no changes.
        </p>
      </div>
      <img
        :src="withBase('/media/desktop-servicemap.webp')"
        alt="The service map: the web, api and redis workloads with the traffic between them"
        width="1600"
        height="1000"
        loading="lazy"
      />
    </section>

    <section class="more">
      <h2>What else it does</h2>
      <div class="more-grid">
        <article>
          <h3>Several clusters, clean URLs</h3>
          <p>Clusters run side by side on one Docker daemon. A shared router sends each domain to its own cluster, with no port numbers to remember.</p>
          <pre><code>https://app.projecta.dev
https://app.projectb.dev</code></pre>
        </article>
        <article>
          <h3>A cap on the whole cluster</h3>
          <p>Set how much CPU and memory K3s and every pod may use together, and keep the rest for your editor and browser.</p>
          <pre><code>infrastructure:
  limits: { cpu: 4, memory: "8Gi" }</code></pre>
        </article>
        <article>
          <h3>Quick second start</h3>
          <p>The first start saves the ready cluster as an image. Creating it again restores that image and skips the setup. Measured in a virtual machine, with the K3s image already pulled:</p>
          <pre><code>first start       52 s
from the image     4 s</code></pre>
        </article>
        <article>
          <h3>Your commands in the menu</h3>
          <p>Put shells, migrations and cache clears in the config, or publish them from the cluster in a ConfigMap. They show up in both interfaces.</p>
          <pre><code>- name: "Clear cache"
  exec:
    target: { selector: "app=api" }
    cmd: "bin/cache clear"</code></pre>
        </article>
        <article>
          <h3>Checks that name the problem</h3>
          <p>Preflight looks at Docker, ports and disk before a start. Diagnostics goes through a running cluster.</p>
          <pre><code><span class="p">$</span> k3dev preflight
<span class="p">$</span> k3dev diagnostics</code></pre>
        </article>
        <article>
          <h3>Scriptable throughout</h3>
          <p>Every cluster and pod action has a command that exits with a meaningful code. Recordings also print JSON, for CI jobs and agents.</p>
          <pre><code><span class="p">$</span> k3dev record show after --json</code></pre>
        </article>
      </div>
    </section>

    <section class="last">
      <h2>Try it</h2>
      <p>You need Docker. The guide covers the one Docker setting Linux needs and your first app.</p>
      <p><a class="button" :href="withBase('/getting-started')">Get started</a></p>
    </section>
  </div>
</template>
