import { defineConfig } from 'vitepress'

const REPO = 'https://github.com/daylioti/k3dev'

// The reference pages are the same files GitHub shows, so their names stay as
// they are in the repository and only get a tidier address here.
const ROUTES: Record<string, string> = {
  'CLI.md': 'cli.md',
  'CONFIGURATION.md': 'configuration.md',
  'DESKTOP.md': 'desktop.md',
  'KEYBINDINGS.md': 'keybindings.md',
  'features/recordings.md': 'recordings.md',
}

export default defineConfig({
  title: 'k3dev',
  titleTemplate: ':title · k3dev',
  description:
    'Local K3s clusters in Docker, from a terminal UI, a desktop app or scripts. One binary for Linux and macOS.',
  base: '/k3dev/',
  lang: 'en',
  cleanUrls: true,
  lastUpdated: true,
  // Pages are opt-in: docs/ also holds working notes
  srcExclude: [
    '!(index|getting-started|demo|CLI|CONFIGURATION|DESKTOP|KEYBINDINGS).md',
    'features/!(recordings).md',
    'superpowers/**',
  ],
  rewrites: ROUTES,
  sitemap: { hostname: 'https://daylioti.github.io/k3dev/' },
  head: [
    ['link', { rel: 'icon', type: 'image/svg+xml', href: '/k3dev/icon.svg' }],
    ['meta', { property: 'og:type', content: 'website' }],
    ['meta', { property: 'og:site_name', content: 'k3dev' }],
    ['meta', { property: 'og:image', content: 'https://daylioti.github.io/k3dev/media/og.png' }],
    ['meta', { name: 'twitter:card', content: 'summary_large_image' }],
  ],
  transformPageData(page) {
    page.frontmatter.head ??= []
    page.frontmatter.head.push([
      'meta',
      { property: 'og:title', content: page.frontmatter.title || page.title || 'k3dev' },
    ])
  },
  markdown: {
    theme: { light: 'github-light', dark: 'github-dark' },
    config(md) {
      // Links between the files work on GitHub; point them at the pages, and
      // at GitHub for files that have none.
      md.core.ruler.push('repo-links', (state) => {
        const dir = state.env.relativePath?.includes('features/') ? 'features/' : ''
        for (const block of state.tokens) {
          for (const token of block.children ?? []) {
            const href = token.type === 'link_open' && token.attrGet('href')
            if (!href || /^([a-z]+:|#|\/)/i.test(href)) continue
            const [path, hash] = href.split('#')
            const file = new URL(dir + path, 'file:///docs/').pathname.slice(1)
            const page = ROUTES[file.replace(/^docs\//, '')]
            if (page) token.attrSet('href', `/${page}${hash ? `#${hash}` : ''}`)
            else if (!file.startsWith('docs/')) token.attrSet('href', `${REPO}/blob/main/${file}`)
          }
        }
      })
    },
  },
  themeConfig: {
    logo: '/icon.svg',
    nav: [
      { text: 'Get started', link: '/getting-started' },
      { text: 'Recordings demo', link: '/demo' },
      { text: 'Reference', link: '/cli', activeMatch: '^/(cli|configuration|keybindings|desktop|recordings)' },
      { text: 'Releases', link: `${REPO}/releases` },
    ],
    sidebar: [
      {
        text: 'Start',
        items: [
          { text: 'Get started', link: '/getting-started' },
          { text: 'Recordings demo', link: '/demo' },
        ],
      },
      {
        text: 'Reference',
        items: [
          { text: 'CLI', link: '/cli' },
          { text: 'Configuration', link: '/configuration' },
          { text: 'Keybindings', link: '/keybindings' },
          { text: 'Desktop app', link: '/desktop' },
          { text: 'Recordings', link: '/recordings' },
        ],
      },
    ],
    socialLinks: [{ icon: 'github', link: REPO }],
    search: { provider: 'local' },
    outline: [2, 3],
    editLink: { pattern: `${REPO}/edit/main/docs/:path`, text: 'Edit this page on GitHub' },
    footer: { message: 'MIT License', copyright: '' },
  },
})
