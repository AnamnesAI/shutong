import { cn } from '@/lib/utils'
import { useI18n } from '@/i18n'

// GitHub 式活动热力图（Tailwind 语义令牌版：区分空白对齐格与 0 活动格，移动端横向可滚动）
export type ActDay = { date: string; queries: number; memories: number; ingested: number }
type Day = ActDay

const LEVEL_CLS = [
  'bg-card2 border-border/60',
  'bg-primary/25 border-primary/20',
  'bg-primary/50 border-primary/35',
  'bg-primary/75 border-primary/50',
  'bg-primary border-primary',
] as const

export function Heatmap({ days }: { days: Day[] }) {
  const { t } = useI18n()
  if (!days.length) return null
  const weekLabels = t('heatmap.weeks').split(',')
  const monthNames = t('heatmap.months').split(',')
  const total = (d: Day) => d.queries + d.memories + d.ingested
  const max = Math.max(1, ...days.map(total))
  const first = new Date(days[0].date + 'T00:00:00')
  const offset = (first.getDay() + 6) % 7
  const cells: (Day | null)[] = [...Array(offset).fill(null), ...days]
  while (cells.length % 7 !== 0) cells.push(null)
  const weeks: (Day | null)[][] = []
  for (let i = 0; i < cells.length; i += 7) weeks.push(cells.slice(i, i + 7))

  const level = (d: Day | null) => {
    if (!d) return -1
    const t = total(d)
    if (t === 0) return 0
    return 1 + Math.min(3, Math.floor((t / max) * 3.6))
  }

  const monthLabels = weeks.map(w => {
    const firstReal = w.find(c => c)
    return firstReal ? Number(firstReal.date.slice(5, 7)) : 0
  })

  return (
    <div>
      <div className="overflow-x-auto pb-1">
        <div className="inline-flex min-w-max gap-[3px]">
          <div className="mr-1 mt-4 grid grid-rows-[repeat(7,12px)] gap-[3px] text-[9px] text-subtle">
            {weekLabels.map((w, idx) => (
              <div key={idx} className="h-[12px] leading-[12px]">{w}</div>
            ))}
          </div>
          {weeks.map((w, wi) => (
            <div key={wi}>
              <div className="mb-0.5 h-3.5 whitespace-nowrap font-mono text-[9px] leading-[14px] text-subtle">
                {wi === 0 || monthLabels[wi] !== monthLabels[wi - 1] ? (monthNames[monthLabels[wi] - 1] ?? '') : ''}
              </div>
              <div className="grid grid-rows-[repeat(7,12px)] gap-[3px]">
                {w.map((d, di) => {
                  const lv = level(d)
                  return (
                    <div
                      key={di}
                      className={cn(
                        'size-3 rounded-[3px] border',
                        lv < 0 ? 'border-transparent bg-transparent' : LEVEL_CLS[lv],
                      )}
                      title={d ? t('heatmap.tooltip', { date: d.date, q: d.queries, m: d.memories, i: d.ingested }) : ''}
                    />
                  )
                })}
              </div>
            </div>
          ))}
        </div>
      </div>
      <div className="mt-1.5 flex items-center justify-end gap-1 font-mono text-[10px] text-subtle">
        <span>{t('heatmap.less')}</span>
        {LEVEL_CLS.map((cls, l) => (
          <div key={l} className={cn('size-2.5 rounded-[2px] border', cls)} />
        ))}
        <span>{t('heatmap.more')}</span>
      </div>
    </div>
  )
}
