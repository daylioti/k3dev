import type { Theme } from 'vitepress'
import DefaultTheme from 'vitepress/theme-without-fonts'
import '@fontsource-variable/archivo/wdth.css'
import '@fontsource-variable/jetbrains-mono/wght.css'
import './style.css'
import Landing from './Landing.vue'
import CastPlayer from './CastPlayer.vue'
import CompareRuns from './CompareRuns.vue'

export default {
  extends: DefaultTheme,
  enhanceApp({ app }) {
    app.component('Landing', Landing)
    app.component('CastPlayer', CastPlayer)
    app.component('CompareRuns', CompareRuns)
  },
} satisfies Theme
