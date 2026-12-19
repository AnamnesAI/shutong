// Exercise the actual UI component with an isolated DOM and no dev server.
const { createRequire } = require('node:module')
const path = require('node:path')
const assert = require('node:assert/strict')
const root = path.resolve(__dirname, '../desktop/ui')
const ui = createRequire(path.join(root, 'package.json'))
const { JSDOM } = ui('jsdom')
const dom = new JSDOM()
global.window = dom.window
global.DOMParser = window.DOMParser
const { createElement } = ui('react')
const { renderToStaticMarkup } = ui('react-dom/server')

async function main() {
  const server = await ui('vite').createServer({
    root, configFile: false, appType: 'custom',
    server: { middlewareMode: true, hmr: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  })
  try {
    const { Markdown } = await server.ssrLoadModule('/src/markdown.tsx')
    const render = text => JSDOM.fragment(renderToStaticMarkup(createElement(Markdown, { text })))
    const unsafe = render('正文\n<script>alert(1)</script>\n\n**加粗**\n\n<img src=x onerror=alert(1)>')
    assert.equal(unsafe.querySelector('script, [onerror]'), null)
    assert.equal(unsafe.querySelector('strong').textContent, '加粗')
    assert.ok(unsafe.querySelector('img'))
    const links = render('[x](javascript:alert(1)) [y](https://example.com/)')
    assert.deepEqual([...links.querySelectorAll('a[href]')].map(a => a.href), ['https://example.com/'])
    const cases = [
      ['# 一级\n### 三级', 'h1#h-0 + h3#h-1', '三级'],
      ['**a** *b* `c`', 'strong + em + code', 'c'],
      ['- x\n- y', 'ul li + li', 'y'],
      ['1. x\n2. y', 'ol li + li', 'y'],
      ['> 引文', 'blockquote p', '引文'],
      ['---', 'hr', ''],
      ['~~~\n<b>raw</b>\n~~~', 'pre code', '<b>raw</b>'],
      ['| a | b |\n|---|---|\n| 1 | 2 |', 'table tbody td + td', '2'],
      ['~~~\n# 原文\n~~~', 'pre code', '# 原文'],
      ['- a\n\n段落', 'ul + p', '段落'],
    ]
    for (const [text, selector, expected] of cases) {
      assert.equal(render(text).querySelector(selector)?.textContent.trim(), expected, selector)
    }
    console.log('Markdown checks passed:', cases.length + 4)
  } finally {
    await server.close()
    window.close()
  }
}
main().catch(error => { console.error(error); process.exitCode = 1 })
