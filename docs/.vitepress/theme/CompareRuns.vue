<script setup lang="ts">
// Two `k3dev record show --json` reports, drawn the way the desktop app does:
// both runs on one time axis, with the totals under them.
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import before from '../../public/media/before.json'
import after from '../../public/media/after.json'

type Stats = (typeof before)['resources']['cluster']

defineProps<{ brief?: boolean }>()

const rows = [
  { key: 'cluster', label: 'Whole cluster' },
  ...before.resources.workloads
    .filter((w) => w.namespace === 'shop')
    .map((w) => ({ key: w.key, label: w.name })),
]
const metric = ref<'cpu' | 'mem'>('cpu')
const row = ref(rows.find((r) => r.label === 'api')?.key ?? 'cluster')

const stats = (report: typeof before, key: string): Stats | undefined =>
  key === 'cluster' ? report.resources.cluster : report.resources.workloads.find((w) => w.key === key)

const MIB = 1024 * 1024
const runs = computed(() =>
  [
    { id: 'before', report: before },
    { id: 'after', report: after as unknown as typeof before },
  ].map(({ id, report }) => {
    const s = stats(report, row.value)
    const series = (metric.value === 'cpu' ? s?.cpu_series : s?.mem_series?.map((b) => b / MIB)) ?? []
    return { id, series, stats: s, step: report.duration_secs / Math.max(1, series.length) }
  }),
)

// Drawn at its real size, so the text stays readable on a phone
const plot = ref<HTMLElement>()
const W = ref(640)
const H = 260
let resize: ResizeObserver | undefined
onMounted(() => {
  resize = new ResizeObserver(([e]) => (W.value = Math.max(240, e.contentRect.width)))
  resize.observe(plot.value!)
})
onBeforeUnmount(() => resize?.disconnect())
const PAD = { l: 48, r: 14, t: 30, b: 28 }
const count = computed(() => Math.max(2, ...runs.value.map((r) => r.series.length)))
const seconds = computed(() => (count.value - 1) * runs.value[0].step)

// A clean axis top: 1, 2, 2.5 or 5 times a power of ten, in four steps or fewer
const ticks = computed(() => {
  const max = Math.max(metric.value === 'cpu' ? 0.05 : 1, ...runs.value.flatMap((r) => r.series))
  const raw = max / 4
  const pow = 10 ** Math.floor(Math.log10(raw))
  const step = [1, 2, 2.5, 5, 10].map((m) => m * pow).find((s) => s >= raw)!
  return Array.from({ length: Math.ceil(max / step) + 1 }, (_, i) => i * step)
})
const top = computed(() => ticks.value[ticks.value.length - 1])
const x = (i: number) => PAD.l + (i / (count.value - 1)) * (W.value - PAD.l - PAD.r)
const y = (v: number) => H - PAD.b - (v / top.value) * (H - PAD.t - PAD.b)
const line = (s: number[]) => s.map((v, i) => `${i ? 'L' : 'M'}${x(i).toFixed(1)},${y(v).toFixed(1)}`).join('')
const area = (s: number[]) => (s.length ? `${line(s)}L${x(s.length - 1)},${y(0)}L${x(0)},${y(0)}Z` : '')

const fmt = (v: number | null | undefined) => {
  if (v == null) return '–'
  if (metric.value === 'mem') return `${v.toFixed(0)} MiB`
  return `${v.toFixed(2)} cores`
}
const tick = (v: number) => String(Number(v.toPrecision(3)))

const at = ref<number | null>(null)
function move(e: PointerEvent) {
  const box = (e.currentTarget as SVGElement).getBoundingClientRect()
  const px = ((e.clientX - box.left) / box.width) * W.value
  const i = Math.round(((px - PAD.l) / (W.value - PAD.l - PAD.r)) * (count.value - 1))
  at.value = Math.min(count.value - 1, Math.max(0, i))
}
function key(e: KeyboardEvent) {
  const step = { ArrowRight: 1, ArrowLeft: -1 }[e.key]
  if (!step) return
  e.preventDefault()
  at.value = Math.min(count.value - 1, Math.max(0, (at.value ?? 0) + step))
}

const bytes = (v: number | null | undefined) => {
  if (v == null) return '–'
  for (const [unit, size] of [['GiB', MIB * 1024], ['MiB', MIB], ['KiB', 1024]] as const)
    if (v >= size) return `${(v / size).toFixed(v / size < 10 ? 1 : 0)} ${unit}`
  return `${v} B`
}
// Cut off, not rounded: the way k3dev prints seconds
const secs = (v?: number | null) => (v == null ? '–' : `${(Math.floor(v * 10) / 10).toFixed(1)} s`)

const table = computed(() => {
  const [a, b] = runs.value.map((r) => r.stats)
  const rows: [string, number | null | undefined, number | null | undefined, (v?: number | null) => string][] = [
    ['CPU time', a?.cpu_seconds, b?.cpu_seconds, secs],
    ['CPU average, cores', a?.cpu_avg, b?.cpu_avg, (v) => (v == null ? '–' : v.toFixed(2))],
    ['CPU p95, cores', a?.cpu_p95, b?.cpu_p95, (v) => (v == null ? '–' : v.toFixed(2))],
    ['Throttled', a?.throttled_seconds, b?.throttled_seconds, secs],
    ['Memory average', a?.mem_avg, b?.mem_avg, bytes],
    ['Memory max', a?.mem_max, b?.mem_max, bytes],
    ['Network received', a?.net_rx, b?.net_rx, bytes],
    ['Network sent', a?.net_tx, b?.net_tx, bytes],
  ]
  return rows
    .filter(([, x, y]) => x != null || y != null)
    .map(([name, x, y, f]) => {
      const [left, right] = [f(x), f(y)]
      const pct = x && y != null && left !== right ? ((y - x) / x) * 100 : null
      return { name, left, right, change: pct == null ? '' : `${pct > 0 ? '+' : '−'}${Math.abs(pct).toFixed(0)}%` }
    })
})
</script>

<template>
  <div class="runs">
    <div class="runs-bar">
      <fieldset>
        <legend>Workload</legend>
        <label v-for="r in rows" :key="r.key">
          <input v-model="row" type="radio" name="runs-row" :value="r.key" /><span>{{ r.label }}</span>
        </label>
      </fieldset>
      <fieldset>
        <legend>Measure</legend>
        <label><input v-model="metric" type="radio" name="runs-metric" value="cpu" /><span>CPU</span></label>
        <label><input v-model="metric" type="radio" name="runs-metric" value="mem" /><span>Memory</span></label>
      </fieldset>
      <ul class="runs-legend">
        <li v-for="r in runs" :key="r.id"><i :class="r.id" />{{ r.id }}</li>
      </ul>
    </div>

    <div ref="plot" class="runs-plot">
      <svg
        :viewBox="`0 0 ${W} ${H}`"
        role="img"
        tabindex="0"
        :aria-label="`${metric === 'cpu' ? 'CPU in cores' : 'Memory in MiB'} over the recording, before and after. The table below has the totals.`"
        @pointermove="move"
        @pointerleave="at = null"
        @blur="at = null"
        @keydown="key"
      >
        <g class="grid">
          <line v-for="t in ticks" :key="t" :x1="PAD.l" :x2="W - PAD.r" :y1="y(t)" :y2="y(t)" />
        </g>
        <g class="axis">
          <text v-for="t in ticks" :key="t" :x="PAD.l - 8" :y="y(t) + 4" text-anchor="end">{{ tick(t) }}</text>
          <text :x="0" :y="12">{{ metric === 'cpu' ? 'CPU cores' : 'Memory, MiB' }}</text>
          <text :x="PAD.l" :y="H - 8">0 s</text>
          <text :x="W - PAD.r" :y="H - 8" text-anchor="end">{{ Math.round(seconds) }} s</text>
        </g>
        <template v-for="r in runs" :key="r.id">
          <path :class="['area', r.id]" :d="area(r.series)" />
          <path :class="['line', r.id]" :d="line(r.series)" />
        </template>
        <g v-if="at != null">
          <line class="cross" :x1="x(at)" :x2="x(at)" :y1="PAD.t" :y2="H - PAD.b" />
          <template v-for="r in runs" :key="r.id">
            <circle v-if="r.series[at] != null" :class="['dot', r.id]" :cx="x(at)" :cy="y(r.series[at])" r="4.5" />
          </template>
        </g>
      </svg>
      <div
        v-if="at != null"
        class="runs-tip"
        :class="{ flip: x(at) > W * 0.62 }"
        :style="{ left: `${(x(at) / W) * 100}%` }"
      >
        <span>{{ Math.round(at * runs[0].step) }} s</span>
        <div v-for="r in runs" :key="r.id"><i :class="r.id" /><b>{{ fmt(r.series[at]) }}</b> {{ r.id }}</div>
      </div>
    </div>

    <div v-if="!brief" class="runs-table">
      <table>
        <thead>
          <tr><th /><th>before</th><th>after</th><th>change</th></tr>
        </thead>
        <tbody>
          <tr v-for="t in table" :key="t.name">
            <th scope="row">{{ t.name }}</th><td>{{ t.left }}</td><td>{{ t.right }}</td><td>{{ t.change }}</td>
          </tr>
        </tbody>
      </table>
    </div>
  </div>
</template>
