import { useEffect, useState } from 'react'
import { apiGet, apiPost } from './api'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { InlineAlert } from '@/components/ui/alert'
import { Progress } from '@/components/ui/progress'
import { SectionBlock } from '@/components/layout/PageShell'
import { useI18n } from './i18n'

export function ModelSetup() {
  const { t } = useI18n()
  const [status, setStatus] = useState<{ installed: boolean; downloading: boolean; downloaded: number; total: number } | null>(null)
  const [error, setError] = useState('')

  useEffect(() => {
    let alive = true
    let timer: ReturnType<typeof setInterval> | null = null
    const stop = () => { if (timer) { clearInterval(timer); timer = null } }
    const poll = () =>
      apiGet<any>('/api/model_status')
        .then(s => {
          if (!alive) return
          setStatus(s)
          setError('')
          if (s?.installed) stop()
        })
        .catch(e => {
          if (alive) {
            setError(String(e))
            setStatus(s => (s ? { ...s, downloading: false } : s))
          }
        })
    void poll()
    timer = setInterval(poll, 2000)
    return () => { alive = false; stop() }
  }, [])

  if (status?.installed) return null
  const pct = status && status.total > 0 ? Math.round((status.downloaded * 100) / status.total) : 0

  return (
    <SectionBlock
      title={t('model.title')}
      description={t('model.desc')}
      actions={
        <Badge variant={status?.downloading ? 'default' : 'secondary'}>
          {status?.downloading ? t('model.downloading') : t('model.pending')}
        </Badge>
      }
      className="mb-4"
      padded
    >
      <div className="space-y-3 text-xs">
        {status?.downloading ? (
          <div role="status" className="space-y-1.5">
            <div className="flex items-center justify-between font-mono text-[11.5px] tabular-nums text-ink2">
              <span>
                {t('model.downloaded', { done: Math.round(status.downloaded / 1048576) })}
                {status.total > 0 ? t('model.total', { total: Math.round(status.total / 1048576), pct }) : '…'}
              </span>
              <span className="text-subtle">{t('model.verifySha')}</span>
            </div>
            <Progress value={pct} indeterminate={status.total <= 0} />
          </div>
        ) : (
          <Button
            size="sm"
            onClick={async () => {
              try {
                await apiPost('/api/model_download', {})
                setError('')
                setStatus({ installed: false, downloading: true, downloaded: 0, total: 0 })
              } catch (e) {
                setError(String(e))
              }
            }}
          >
            {t('model.downloadBtn')}
          </Button>
        )}
        {error && <InlineAlert variant="error">{error}</InlineAlert>}
        <div className="border-t border-border pt-2.5 text-[11.5px] text-subtle">
          <a href="#/settings" className="text-primary hover:underline">{t('model.restoreLink')}</a>
          <span className="mx-1.5">·</span>
          <span>{t('model.blankTip')}</span>
        </div>
      </div>
    </SectionBlock>
  )
}
