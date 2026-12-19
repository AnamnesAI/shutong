import { SectionBlock } from '@/components/layout/PageShell'
import { Button } from '@/components/ui/button'
import { useI18n } from '../../i18n'
import { Check, RefreshCw, Copy } from 'lucide-react'
import { Markdown } from '../../markdown'
import { useState } from 'react'
import { States, useApi } from '../../shared'

export function BriefingPage() {
  const { t } = useI18n()
  const { data, err, loading, reload } = useApi<{ briefing: string }>('/api/briefing')
  const [copied, setCopied] = useState(false)
  const copy = () => {
    if (!data?.briefing) return
    void navigator.clipboard?.writeText(data.briefing)
    setCopied(true)
    setTimeout(() => setCopied(false), 2000)
  }
  return (
    <div className="mx-auto max-w-4xl space-y-4">
      <SectionBlock
        title={t('brief.title')}
        description={t('brief.desc')}
        actions={
          <>
            {data?.briefing && (
              <Button size="sm" variant="outline" className="gap-1" onClick={copy}>
                {copied ? <Check size={12.5} /> : <Copy size={12.5} />}
                <span>{copied ? t('common.copied') : t('brief.copy')}</span>
              </Button>
            )}
            <Button size="sm" variant="outline" className="gap-1" onClick={reload}>
              <RefreshCw size={12.5} className={loading ? 'animate-spin' : ''} />
              <span>{t('common.refresh')}</span>
            </Button>
          </>
        }
        padded
      >
        <States loading={loading} err={err} empty={!data?.briefing}>
          <Markdown text={data?.briefing ?? ''} />
        </States>
      </SectionBlock>
    </div>
  )
}
