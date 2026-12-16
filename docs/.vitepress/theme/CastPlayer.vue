<script setup lang="ts">
import { onBeforeUnmount, onMounted, ref } from 'vue'
import { withBase } from 'vitepress'
import 'asciinema-player/dist/bundle/asciinema-player.css'

const props = defineProps<{ src: string; cols: number; rows: number; poster?: string; label: string }>()

const el = ref<HTMLElement>()
const failed = ref(false)
let player: { dispose(): void } | undefined

onMounted(async () => {
  try {
    const { create } = await import('asciinema-player')
    if (!el.value) return
    player = create(withBase(props.src), el.value, {
      cols: props.cols,
      rows: props.rows,
      poster: props.poster ?? 'npt:0:01',
      idleTimeLimit: 2,
      preload: true,
      fit: 'width',
      theme: 'k3dev',
      terminalFontFamily: "'JetBrains Mono Variable', ui-monospace, Menlo, Consolas, monospace",
    })
  } catch {
    failed.value = true
  }
})
onBeforeUnmount(() => player?.dispose())
</script>

<template>
  <figure class="cast" :aria-label="label">
    <div ref="el" class="cast-screen" :style="{ aspectRatio: `${cols * 0.6} / ${rows * 1.33}` }" />
    <figcaption v-if="failed">
      The player could not load. <a :href="withBase(src)">Download the terminal recording</a>.
    </figcaption>
  </figure>
</template>
