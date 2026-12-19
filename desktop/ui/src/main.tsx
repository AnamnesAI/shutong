import { Component, StrictMode } from 'react'
import type { ErrorInfo, ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import './tailwind.css'
import { t } from './i18n'
import App from './App'

// LOG-AUDIT L3：前端错误上报 → POST /api/v2/client_log（scope='ui'）。
// 30 秒限频（模块级时间戳，与端点成败无关——洪峰只放行一条）；上报全程吞错，绝不递归反噬 UI。
let lastClientLogAt = 0
function reportClientError(msg: string) {
  try {
    const now = Date.now()
    if (now - lastClientLogAt < 30_000) return
    lastClientLogAt = now
    void fetch('/api/v2/client_log', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ scope: 'ui', msg: String(msg).slice(0, 500) }),
    }).catch(() => { /* 端点未就绪/失败静默 */ })
  } catch { /* 上报自身异常全吞 */ }
}
addEventListener('error', e => {
  reportClientError(`${e.message} @ ${e.filename}:${e.lineno}:${e.colno}`)
})
addEventListener('unhandledrejection', e => {
  const r = e.reason
  reportClientError(r instanceof Error ? `${r.message}\n${r.stack ?? ''}` : String(r))
})

// PWA 壳缓存（仅 https/浏览器形态注册；Tauri WebView 内跳过）
if ('serviceWorker' in navigator && location.protocol === 'https:') {
  addEventListener('load', () => navigator.serviceWorker.register('/ui/sw.js').catch(() => {}))
}

// F-：React ErrorBoundary——子树 render 期抛错不经过 window 'error' 事件兜底链，
// 不接住就是整页白屏且无上报。接住后走现有 reportClientError 上报（scope='ui'，自带限频），
// 并渲染降级 UI：「页面崩溃了 · 点击重载」整页刷新。
class ErrorBoundary extends Component<{ children: ReactNode }, { err: Error | null }> {
  state = { err: null as Error | null }
  // 同步切降级态：避免 componentDidCatch 里 setState 的延迟空帧
  static getDerivedStateFromError(err: Error) { return { err } }
  componentDidCatch(err: Error, info: ErrorInfo) {
    reportClientError(`React render crash: ${err.message}\n${info.componentStack ?? ''}`)
  }
  render() {
    const err = this.state.err
    if (!err) return this.props.children
    // 降级 UI 全内联样式：崩溃可能与样式注入相关，不依赖任何构建期 CSS
    return (
      <div style={{ minHeight: '100vh', display: 'flex', alignItems: 'center', justifyContent: 'center',
        margin: 0, background: '#f6f7f8', color: '#222', fontFamily: '-apple-system, sans-serif' }}>
        <div style={{ textAlign: 'center', maxWidth: 420, padding: 16 }}>
          <h3 style={{ margin: '0 0 8px', fontSize: 16 }}>{t('app.crashTitle')}</h3>
          <p style={{ color: '#666', fontSize: 13, margin: '0 0 16px', wordBreak: 'break-all' }}>
            {String(err.message || err)}
          </p>
          <button onClick={() => location.reload()}
            style={{ padding: '8px 22px', border: '1px solid #ccc', borderRadius: 8, background: '#fff', cursor: 'pointer' }}>
            {t('app.crashReload')}
          </button>
        </div>
      </div>
    )
  }
}

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <ErrorBoundary>
      <App />
    </ErrorBoundary>
  </StrictMode>,
)
