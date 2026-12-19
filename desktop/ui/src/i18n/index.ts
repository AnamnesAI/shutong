import { useSyncExternalStore } from 'react'
import { en, type MessageKey } from './locales/en'
import { zhCN } from './locales/zh-CN'

export type Locale = 'en' | 'zh-CN'
export type { MessageKey }

export const LOCALE_STORAGE = 'shutong_locale'
export const LOCALE_CHANGE_EVENT = 'shutong:locale-change'

const DICT: Record<Locale, Record<MessageKey, string>> = {
  en,
  'zh-CN': zhCN,
}

export function detectLocale(): Locale {
  try {
    const saved = typeof localStorage !== 'undefined' ? localStorage.getItem(LOCALE_STORAGE) : null
    if (saved === 'en' || saved === 'zh-CN') return saved
  } catch { /* ignore storage errors */ }
  try {
    const navLang = typeof navigator !== 'undefined'
      ? (navigator.languages?.[0] || navigator.language || '')
      : ''
    if (/^zh\b/i.test(navLang)) return 'zh-CN'
  } catch { /* ignore navigator errors */ }
  return 'en'
}

let currentLocale: Locale = detectLocale()
const listeners = new Set<() => void>()

function formatMessage(template: string, params?: Record<string, string | number>): string {
  if (!params) return template
  return template.replace(/\{([a-zA-Z0-9_]+)\}/g, (match, name) =>
    Object.prototype.hasOwnProperty.call(params, name) ? String(params[name]) : match,
  )
}

export function t(key: MessageKey, params?: Record<string, string | number>): string {
  const table = DICT[currentLocale] ?? en
  const raw = table[key] ?? en[key] ?? key
  return formatMessage(raw, params)
}

function syncDomLocale(locale: Locale) {
  try {
    if (typeof document !== 'undefined') {
      document.documentElement.lang = locale
      document.title = formatMessage((DICT[locale] ?? en)['app.title'])
    }
  } catch { /* ignore DOM errors in non-browser tests */ }
}

syncDomLocale(currentLocale)

export function getLocale(): Locale {
  return currentLocale
}

export function intlLocale(): string {
  return currentLocale === 'zh-CN' ? 'zh-CN' : 'en-US'
}

export function setLocale(next: Locale) {
  if (next === currentLocale) return
  currentLocale = next
  try {
    if (typeof localStorage !== 'undefined') localStorage.setItem(LOCALE_STORAGE, next)
  } catch { /* ignore storage errors */ }
  syncDomLocale(next)
  listeners.forEach(fn => fn())
  try {
    if (typeof dispatchEvent === 'function' && typeof CustomEvent === 'function') {
      dispatchEvent(new CustomEvent(LOCALE_CHANGE_EVENT, { detail: next }))
    }
  } catch { /* ignore event dispatch errors */ }
}

export function toggleLocale() {
  setLocale(currentLocale === 'zh-CN' ? 'en' : 'zh-CN')
}

export function subscribeLocale(listener: () => void): () => void {
  listeners.add(listener)
  return () => { listeners.delete(listener) }
}

export function useI18n() {
  const locale = useSyncExternalStore(subscribeLocale, getLocale, () => 'en' as Locale)
  return {
    locale,
    setLocale,
    toggleLocale,
    t,
    isZh: locale === 'zh-CN',
  }
}
