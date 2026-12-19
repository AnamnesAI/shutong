// Verify UI i18n dictionary parity and guard against unextracted CJK in runtime UI code.
const { createRequire } = require('node:module')
const fs = require('node:fs')
const path = require('node:path')
const assert = require('node:assert/strict')

const root = path.resolve(__dirname, '../desktop/ui')
const ui = createRequire(path.join(root, 'package.json'))
const ts = ui('typescript')

const CJK_RE = /[\u4e00-\u9fff\u3400-\u4dbf\uf900-\ufaff]/
const PLACEHOLDER_RE = /\{([a-zA-Z0-9_]+)\}/g

function placeholders(str) {
  const out = new Set()
  for (const m of String(str).matchAll(PLACEHOLDER_RE)) out.add(m[1])
  return [...out].sort()
}

function collectSourceFiles(dir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) collectSourceFiles(full, out)
    else if (/\.(ts|tsx)$/.test(entry.name) && !entry.name.endsWith('.d.ts')) out.push(full)
  }
  return out
}

function findUnextractedCjk(filePath) {
  const src = fs.readFileSync(filePath, 'utf8')
  const sf = ts.createSourceFile(
    filePath,
    src,
    ts.ScriptTarget.Latest,
    true,
    filePath.endsWith('.tsx') ? ts.ScriptKind.TSX : ts.ScriptKind.TS,
  )
  const hits = []
  const textKinds = new Set([
    ts.SyntaxKind.StringLiteral,
    ts.SyntaxKind.NoSubstitutionTemplateLiteral,
    ts.SyntaxKind.TemplateHead,
    ts.SyntaxKind.TemplateMiddle,
    ts.SyntaxKind.TemplateTail,
    ts.SyntaxKind.JsxText,
    ts.SyntaxKind.RegularExpressionLiteral,
  ])
  function visit(node) {
    if (textKinds.has(node.kind)) {
      const raw = src.slice(node.getStart(sf), node.getEnd())
      if (CJK_RE.test(raw)) {
        const { line } = sf.getLineAndCharacterOfPosition(node.getStart(sf))
        hits.push({ line: line + 1, sample: raw.trim().slice(0, 80) })
      }
    }
    ts.forEachChild(node, visit)
  }
  visit(sf)
  return hits
}

async function main() {
  const server = await ui('vite').createServer({
    root,
    configFile: false,
    appType: 'custom',
    logLevel: 'error',
    server: { middlewareMode: true, hmr: false, watch: null },
    optimizeDeps: { noDiscovery: true },
  })
  try {
    const { en } = await server.ssrLoadModule('/src/i18n/locales/en.ts')
    const { zhCN } = await server.ssrLoadModule('/src/i18n/locales/zh-CN.ts')
    const enKeys = Object.keys(en).sort()
    const zhKeys = Object.keys(zhCN).sort()
    assert.deepEqual(zhKeys, enKeys, 'en.ts and zh-CN.ts key sets differ')

    for (const k of enKeys) {
      assert.equal(typeof en[k], 'string', `en[${k}] must be string`)
      assert.equal(typeof zhCN[k], 'string', `zhCN[${k}] must be string`)
      assert.ok(en[k].trim().length > 0, `en[${k}] must not be empty`)
      assert.ok(zhCN[k].trim().length > 0, `zhCN[${k}] must not be empty`)
      assert.deepEqual(
        placeholders(zhCN[k]),
        placeholders(en[k]),
        `placeholder mismatch for key "${k}": en=${en[k]} | zh-CN=${zhCN[k]}`,
      )
    }

    const srcRoot = path.join(root, 'src')
    const zhFile = path.resolve(srcRoot, 'i18n/locales/zh-CN.ts')
    const files = collectSourceFiles(srcRoot).filter(f => path.resolve(f) !== zhFile)
    const violations = []
    for (const file of files) {
      const hits = findUnextractedCjk(file)
      for (const h of hits) {
        violations.push(`${path.relative(root, file)}:${h.line}: ${h.sample}`)
      }
    }
    assert.equal(
      violations.length,
      0,
      `Found unextracted CJK in UI runtime code:\n${violations.join('\n')}`,
    )

    console.log(`i18n checks passed: ${enKeys.length} keys verified across ${files.length} source files`)
  } finally {
    await server.close()
  }
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
