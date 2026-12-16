import type { Plugin } from 'vite'
import vue from '@vitejs/plugin-vue'
import { defineConfig } from 'vite'

/**
 * CPR 宿主插件 iframe 安全加载器（frame.ts）禁止 <script type="module"> 与 modulepreload。
 * 构建产物必须以经典 IIFE 脚本与固定文件名输出，以匹配 plugin.json 的 resources 声明。
 */
function cprClassicHtmlPlugin(): Plugin {
  return {
    name: 'cpr-classic-html',
    apply: 'build',
    enforce: 'post',
    transformIndexHtml(html) {
      let scriptTag = ''
      let out = html
        .replace(/<link[^>]*rel=["']modulepreload["'][^>]*>\s*/gi, '')
        .replace(
          /<script\b([^>]*?)type=["']module["']([^>]*?)><\/script>\s*/gi,
          (_match, before: string, after: string) => {
            const cleaned = `${before} ${after}`
              .replace(/\bcrossorigin(?:=["'][^"']*["'])?/gi, '')
              .replace(/\bsrc=["']\.\/(assets\/[^"']+)["']/i, 'src="$1"')
              .replace(/\s+/g, ' ')
              .trim()
            scriptTag = `<script ${cleaned}></script>`
            return ''
          },
        )
        .replace(
          /<link\b([^>]*?)rel=["']stylesheet["']([^>]*?)>/gi,
          (_match, before: string, after: string) => {
            const cleaned = `${before} ${after}`
              .replace(/\bcrossorigin(?:=["'][^"']*["'])?/gi, '')
              .replace(/\bhref=["']\.\/(assets\/[^"']+)["']/i, 'href="$1"')
              .replace(/\s+/g, ' ')
              .trim()
            return `<link rel="stylesheet" ${cleaned}>`
          },
        )
      if (scriptTag) {
        out = out.replace('</body>', `    ${scriptTag}\n  </body>`)
      }
      return out
    },
  }
}

export default defineConfig({
  base: './',
  plugins: [vue(), cprClassicHtmlPlugin()],
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    cssCodeSplit: false,
    sourcemap: false,
    rollupOptions: {
      output: {
        format: 'iife',
        name: 'CprApiAccountQuotaApp',
        inlineDynamicImports: true,
        entryFileNames: 'assets/app.js',
        assetFileNames: (assetInfo) => {
          const name = assetInfo.names?.[0] ?? assetInfo.name ?? ''
          if (name.endsWith('.css'))
            return 'assets/app.css'
          return 'assets/[name][extname]'
        },
      },
    },
  },
})
