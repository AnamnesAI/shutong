import { MetricStrip, SectionBlock } from '@/components/layout/PageShell'
import { Button } from '@/components/ui/button'
import { useI18n } from '../../i18n'
import { Check, RefreshCw, Copy } from 'lucide-react'
import { Markdown } from '../../markdown'
import { useState } from 'react'
import { States, useApi } from '../../shared'

type TaskMetrics = {
  total_queries: number
  repeated_query_clusters: number
  drilldown_ratio: number
}

export function BriefingPage() {
  const { t } = useI18n()
  const { data, err, loading, reload } = useApi<{ briefing: string; task_metrics?: TaskMetrics }>('/api/briefing')
  const [copied, setCopied] = useState(false)
  const copy = () => {
    if (!data?.briefing) return
    void navigator.clipboard?.writeText(data.briefing)
    setCopied(true)
    setTimeout(() => setCopied(false), 2000)
  }
  const tm = data?.task_metrics
  return (
    <div className="mx-auto max-w-4xl space-y-4">
      {tm && (
        <MetricStrip
          items={[
            { label: t('brief.metricsQueries'), value: String(tm.total_queries ?? 0) },
            { label: t('brief.metricsRepeated'), value: String(tm.repeated_query_clusters ?? 0) },
            { label: t('brief.metricsDrilldown'), value: `${Math.round((tm.drilldown_ratio ?? 0) * 100)}%` },
          ]}
        />
      )}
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
