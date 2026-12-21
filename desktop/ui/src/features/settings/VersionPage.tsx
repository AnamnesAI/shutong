import { MetricStrip, SectionBlock, SegmentedTabs, SettingRow } from '@/components/layout/PageShell'
import { InlineAlert } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Dialog } from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Progress } from '@/components/ui/progress'
import { Switch } from '@/components/ui/switch'
import { CheckCircle2, AlertTriangle, XCircle, Copy, RefreshCw, ShieldCheck, Trash2, RotateCcw, Download, ChevronDown, ChevronRight } from 'lucide-react'
import { useCallback, useEffect, useRef, useState } from 'react'
import { useI18n, type MessageKey } from '../../i18n'
import {
  checkChannelUpdates,
  fetchUpgradeStatus,
  formatBytes,
  hasDesktopUpgradeBridge,
  listenBackupProgress,
  listenUpgradeProgress,
  openReleaseUrl,
  removeRestorePoint,
  runBackupNow,
  runDownloadAndInstall,
  runManualRollback,
  runUpgradeApply,
  runUpgradePreflight,
  saveChannelConfig,
  shortBuildId,
  verifyLatestBackup,
  type ApplyOutcomePayload,
  type BackupTaskSnapshot,
  type ChannelCheckResult,
  type PreflightReport,
  type RestorePointSummary,
  type UpdateChannel,
  type UpgradeProgressEvent,
  type UpgradeStatusPayload,
} from './versionApi'

const BIN_LIST = ['st-kernel', 'st-cli', 'st-mcp'] as const

const LOCK_LABEL_KEYS: Record<string, MessageKey> = {
  free: 'upgrade.lockFree',
  active: 'upgrade.lockActive',
  stale: 'upgrade.lockStale',
}

const MODE_LABEL_KEYS: Record<string, MessageKey> = {
  cold_cow: 'upgrade.modeCow',
  cold_copy: 'upgrade.modeCopy',
}

const STATE_LABEL_KEYS: Record<string, MessageKey> = {
  preparing: 'upgrade.statePreparing',
  snapshotted: 'upgrade.stateSnapshotted',
  swapped: 'upgrade.stateSwapped',
  verified: 'upgrade.stateVerified',
  rolling_back: 'upgrade.stateRollingBack',
  rolled_back: 'upgrade.stateRolledBack',
  needs_intervention: 'upgrade.stateNeedsIntervention',
}

const RESULT_LABEL_KEYS: Record<string, MessageKey> = {
  ok: 'upgrade.resultOk',
  failed: 'upgrade.resultFailed',
  unknown: 'upgrade.resultUnknown',
}

const BACKUP_STAGE_KEYS: Record<string, MessageKey> = {
  starting: 'upgrade.backupStageStarting',
  daily: 'upgrade.backupStageDaily',
  kernel: 'upgrade.backupStageKernel',
  finishing: 'upgrade.backupStageFinishing',
}

function mergeBackupTask(prev: BackupTaskSnapshot | null, next: BackupTaskSnapshot): BackupTaskSnapshot {
  if (!prev) return next
  if (next.run_id < prev.run_id) return prev
  if (next.run_id === prev.run_id && !prev.running && next.running) return prev
  return next
}

export function VersionPage({ onOpenBackup }: { onOpenBackup: () => void }) {
  const { t } = useI18n()
  const isDesktop = hasDesktopUpgradeBridge()

  const [status, setStatus] = useState<UpgradeStatusPayload | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [notice, setNotice] = useState('')
  const [preservedFiles, setPreservedFiles] = useState<string[]>([])

  const [channel, setChannel] = useState<UpdateChannel>('stable')
  const [feedUrl, setFeedUrl] = useState('')
  const [checkResult, setCheckResult] = useState<ChannelCheckResult | null>(null)

  const [bundleDir, setBundleDir] = useState('')
  const [preflight, setPreflight] = useState<PreflightReport | null>(null)
  const [autoSnapshot, setAutoSnapshot] = useState(true)
  const [allowDowngrade, setAllowDowngrade] = useState(false)

  const [busy, setBusy] = useState(false)
  const [progress, setProgress] = useState<UpgradeProgressEvent | null>(null)
  const [logs, setLogs] = useState<string[]>([])
  const [showLogs, setShowLogs] = useState(false)
  const [expandedRp, setExpandedRp] = useState<string | null>(null)

  const [applyConfirmOpen, setApplyConfirmOpen] = useState(false)
  const [downloadConfirmOpen, setDownloadConfirmOpen] = useState(false)
  const [showAdvancedLocal, setShowAdvancedLocal] = useState(false)
  const [deleteTarget, setDeleteTarget] = useState<RestorePointSummary | null>(null)

  const [rollbackTarget, setRollbackTarget] = useState<RestorePointSummary | null>(null)
  const [rollbackMode, setRollbackMode] = useState<'bin_only' | 'bin_and_data'>('bin_only')
  const [confirmRollback, setConfirmRollback] = useState(false)

  const [backupTask, setBackupTask] = useState<BackupTaskSnapshot | null>(null)
  const [backupNowUnix, setBackupNowUnix] = useState(() => Math.floor(Date.now() / 1000))
  const backupTaskRef = useRef<BackupTaskSnapshot | null>(null)

  const formatOutcomeError = (out: ApplyOutcomePayload, fallback: string) => {
    if (out.outcome === 'preflight_blocked' && out.report) {
      const errs = out.report.checks.filter(c => c.severity === 'error').map(c => c.message)
      return errs.length > 0 ? errs.join(' · ') : fallback
    }
    return out.reason || fallback
  }

  const reload = useCallback(async (opts?: { preserveFeedback?: boolean }) => {
    setLoading(true)
    if (!opts?.preserveFeedback) {
      setError('')
    }
    try {
      const data = await fetchUpgradeStatus()
      setStatus(data)
      if (data.channel_config) {
        setChannel(data.channel_config.channel)
        setFeedUrl(data.channel_config.custom_feed_url || '')
      }
      if (data.backup_task) {
        const merged = mergeBackupTask(backupTaskRef.current, data.backup_task)
        backupTaskRef.current = merged
        setBackupTask(merged)
      }
    } catch (e) {
      if (!opts?.preserveFeedback) {
        setError(e instanceof Error ? e.message : String(e))
      }
    } finally {
      setLoading(false)
    }
  }, [])

  const applyBackupTaskUpdate = useCallback((
    next: BackupTaskSnapshot,
    opts?: { suppressFinishFeedback?: boolean },
  ) => {
    const prev = backupTaskRef.current
    const merged = mergeBackupTask(prev, next)
    if (merged === prev) return
    const wasRunning = Boolean(prev?.running)
    backupTaskRef.current = merged
    setBackupTask(merged)
    setBackupNowUnix(Math.floor(Date.now() / 1000))
    if (!opts?.suppressFinishFeedback && wasRunning && !merged.running) {
      if (merged.skipped) {
        setNotice(t('upgrade.backupRunSkipped'))
      } else if (merged.ok) {
        setNotice(t('upgrade.backupRunOk'))
      } else {
        setError(merged.error || merged.latest_line || t('upgrade.backupRunFail'))
      }
      void reload({ preserveFeedback: true })
    }
  }, [reload, t])

  useEffect(() => {
    let cancelled = false
    void (async () => {
      try {
        const data = await fetchUpgradeStatus()
        if (cancelled) return
        setStatus(data)
        if (data.channel_config) {
          setChannel(data.channel_config.channel)
          setFeedUrl(data.channel_config.custom_feed_url || '')
        }
        if (data.backup_task) {
          const merged = mergeBackupTask(backupTaskRef.current, data.backup_task)
          backupTaskRef.current = merged
          setBackupTask(merged)
        }
      } catch (e) {
        if (!cancelled) setError(e instanceof Error ? e.message : String(e))
      } finally {
        if (!cancelled) setLoading(false)
      }
    })()
    return () => {
      cancelled = true
    }
  }, [])

  useEffect(() => {
    if (!isDesktop) return
    let cancelled = false
    let unlisten: (() => void) | undefined
    void listenUpgradeProgress(ev => {
      if (cancelled) return
      setProgress(ev)
      if (ev.log_line) {
        setLogs(prev => [...prev.slice(-49), ev.log_line])
      }
    }).then(fn => {
      if (cancelled) {
        fn()
      } else {
        unlisten = fn
      }
    })
    return () => {
      cancelled = true
      unlisten?.()
    }
  }, [isDesktop])

  useEffect(() => {
    if (!isDesktop) return
    let cancelled = false
    let unlisten: (() => void) | undefined
    void listenBackupProgress(ev => {
      if (cancelled) return
      applyBackupTaskUpdate(ev)
    }).then(fn => {
      if (cancelled) {
        fn()
      } else {
        unlisten = fn
      }
    })
    return () => {
      cancelled = true
      unlisten?.()
    }
  }, [isDesktop, applyBackupTaskUpdate])

  useEffect(() => {
    if (!isDesktop || !backupTask?.running) return
    const tick = window.setInterval(() => {
      setBackupNowUnix(Math.floor(Date.now() / 1000))
    }, 1000)
    const poll = window.setInterval(() => {
      void fetchUpgradeStatus()
        .then(data => {
          if (data.backup_task) {
            applyBackupTaskUpdate(data.backup_task)
          }
        })
        .catch(() => {})
    }, 3000)
    return () => {
      window.clearInterval(tick)
      window.clearInterval(poll)
    }
  }, [isDesktop, backupTask?.running, applyBackupTaskUpdate])

  const handleCopyBuildId = async () => {
    const bid = status?.build_id || status?.manifest_sync.manifest_build_id
    if (!bid) return
    try {
      await navigator.clipboard.writeText(bid)
      setNotice(t('upgrade.copiedBuildId'))
    } catch {
      setError(t('upgrade.copyFailed'))
    }
  }

  const handleSaveChannel = async (nextChannel: UpdateChannel) => {
    if (!isDesktop || busy) return
    setChannel(nextChannel)
    setError('')
    try {
      await saveChannelConfig(nextChannel, feedUrl)
      setNotice(t('upgrade.channelSaved'))
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    }
  }

  const handleSaveFeedUrl = async () => {
    if (!isDesktop) return
    setError('')
    try {
      await saveChannelConfig(channel, feedUrl)
      setNotice(t('upgrade.channelSaved'))
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    }
  }

  const handleCheck = async () => {
    setBusy(true)
    setError('')
    setNotice('')
    try {
      const res = await checkChannelUpdates(channel)
      setCheckResult(res)
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  const handleConfirmDownloadInstall = async () => {
    setDownloadConfirmOpen(false)
    if (!checkResult?.updater_manifest_url) return
    setBusy(true)
    setError('')
    setNotice('')
    setPreservedFiles([])
    setLogs([])
    setProgress(null)
    try {
      const out = await runDownloadAndInstall(
        channel,
        checkResult.updater_manifest_url,
        autoSnapshot,
      )
      if (out.report) {
        setPreflight(out.report)
      }
      if (out.preserved_failed_files && out.preserved_failed_files.length > 0) {
        setPreservedFiles(out.preserved_failed_files)
      }
      if (out.outcome === 'verified') {
        setNotice(t('upgrade.installRestarting', { version: out.version || checkResult.feed?.version || '' }))
      } else if (out.outcome === 'rolled_back') {
        setError(t('upgrade.applyRolledBack', { reason: out.reason || '' }))
      } else if (out.outcome === 'needs_intervention') {
        setError(t('upgrade.applyIntervention', { reason: out.reason || '' }))
      } else {
        setError(formatOutcomeError(out, t('upgrade.applyAborted')))
      }
      await reload({ preserveFeedback: true })
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  const handlePreflight = async () => {
    if (!bundleDir.trim()) {
      setError(t('upgrade.bundleDirRequired'))
      return
    }
    setBusy(true)
    setError('')
    setNotice('')
    setPreservedFiles([])
    try {
      const rep = await runUpgradePreflight(bundleDir.trim(), allowDowngrade)
      setPreflight(rep)
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  const handleRequestApply = () => {
    if (!bundleDir.trim()) {
      setError(t('upgrade.bundleDirRequired'))
      return
    }
    setApplyConfirmOpen(true)
  }

  const handleConfirmApply = async () => {
    setApplyConfirmOpen(false)
    if (!bundleDir.trim()) {
      setError(t('upgrade.bundleDirRequired'))
      return
    }
    setBusy(true)
    setError('')
    setNotice('')
    setPreservedFiles([])
    setLogs([])
    setProgress(null)
    try {
      const out = await runUpgradeApply(bundleDir.trim(), autoSnapshot, allowDowngrade)
      if (out.report) {
        setPreflight(out.report)
      }
      if (out.preserved_failed_files && out.preserved_failed_files.length > 0) {
        setPreservedFiles(out.preserved_failed_files)
      }
      if (out.outcome === 'verified') {
        setNotice(t('upgrade.applyVerified', { version: out.version || '' }))
      } else if (out.outcome === 'rolled_back') {
        setError(t('upgrade.applyRolledBack', { reason: out.reason || '' }))
      } else if (out.outcome === 'needs_intervention') {
        setError(t('upgrade.applyIntervention', { reason: out.reason || '' }))
      } else {
        setError(formatOutcomeError(out, t('upgrade.applyAborted')))
      }
      await reload({ preserveFeedback: true })
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  const openRollbackDialog = (rp: RestorePointSummary) => {
    const currentSchema = status?.kernel_schema_version ?? null
    const mustRestoreData = currentSchema === null || rp.from_schema_version < currentSchema
    setRollbackTarget(rp)
    setRollbackMode(mustRestoreData ? 'bin_and_data' : 'bin_only')
    setConfirmRollback(false)
  }

  const handleConfirmRollback = async () => {
    if (!rollbackTarget || !confirmRollback) return
    setBusy(true)
    setError('')
    setNotice('')
    setPreservedFiles([])
    setLogs([])
    setProgress(null)
    try {
      const out = await runManualRollback(
        rollbackTarget.id,
        rollbackMode,
        rollbackMode === 'bin_and_data',
      )
      if (out.preserved_failed_files && out.preserved_failed_files.length > 0) {
        setPreservedFiles(out.preserved_failed_files)
      }
      if (out.outcome === 'verified') {
        setNotice(t('upgrade.rollbackSuccess', { version: out.version || rollbackTarget.from_version }))
      } else {
        setError(formatOutcomeError(out, t('upgrade.rollbackFailed')))
      }
      setRollbackTarget(null)
      await reload({ preserveFeedback: true })
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  const handleConfirmDeleteRp = async () => {
    if (!deleteTarget) return
    const id = deleteTarget.id
    setDeleteTarget(null)
    setBusy(true)
    setError('')
    setNotice('')
    try {
      await removeRestorePoint(id)
      setNotice(t('upgrade.deletedRp', { id }))
      await reload({ preserveFeedback: true })
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  const handleBackupRun = async () => {
    setError('')
    setNotice('')
    try {
      const res = await runBackupNow('all')
      if (res.task) {
        applyBackupTaskUpdate(res.task, { suppressFinishFeedback: true })
      }
      if (res.already_running) {
        setNotice(t('upgrade.backupAlreadyRunning'))
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    }
  }

  const handleBackupVerify = async () => {
    setBusy(true)
    setError('')
    setNotice('')
    try {
      const res = await verifyLatestBackup()
      if (res.ok) setNotice(t('upgrade.backupVerifyOk'))
      else setError(res.message || res.stderr || res.stdout || t('upgrade.backupVerifyFail'))
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  if (loading && !status) {
    return <div className="py-10 text-center text-xs text-subtle">{t('common.loading')}</div>
  }

  const restorePoints = status?.restore_points ?? []
  const currentSchema = status?.kernel_schema_version ?? null
  const currentSchemaLabel = currentSchema !== null ? `v${currentSchema}` : '—'
  const targetSchemaBlocked = rollbackTarget
    ? currentSchema === null || rollbackTarget.from_schema_version < currentSchema
    : false
  const syncStatus = status?.manifest_sync.status ?? 'missing'
  const backup = status?.backup_summary
  const lockKey = LOCK_LABEL_KEYS[status?.lock?.status || 'free']
  const resultKey = RESULT_LABEL_KEYS[(backup?.last_result || 'unknown').toLowerCase()]
  const canDownloadInstall = Boolean(
    isDesktop
    && checkResult?.decision?.allowed
    && checkResult.decision.kind !== 'up_to_date'
    && checkResult.updater_manifest_url,
  )

  return (
    <div className="space-y-6">
      {!isDesktop && (
        <InlineAlert variant="info">{t('upgrade.browserReadOnly')}</InlineAlert>
      )}
      {error && (
        <InlineAlert variant="error">
          <div>{error}</div>
          {preservedFiles.length > 0 && (
            <div className="mt-1 font-mono text-[11px]">
              {t('upgrade.preservedFilesLabel', { files: preservedFiles.join(', ') })}
            </div>
          )}
        </InlineAlert>
      )}
      {notice && <InlineAlert variant="success">{notice}</InlineAlert>}

      {/* Card 1: Current Runtime & Component Consistency */}
      <SectionBlock
        title={t('upgrade.cardRuntimeTitle')}
        description={t('upgrade.cardRuntimeDesc')}
        actions={
          <Button size="xs" variant="outline" disabled={busy || loading} onClick={() => void reload()}>
            <RefreshCw className={loading ? 'size-3 animate-spin' : 'size-3'} />
            <span>{t('upgrade.refresh')}</span>
          </Button>
        }
      >
        <div className="space-y-3 px-4 py-3">
          <MetricStrip
            items={[
              { label: t('upgrade.appVersion'), value: status?.app_version || '—' },
              { label: t('upgrade.kernelVersion'), value: status?.kernel_version || '—' },
              { label: t('upgrade.schemaVersion'), value: currentSchemaLabel },
              { label: t('upgrade.lockState'), value: lockKey ? t(lockKey) : (status?.lock?.status || '—') },
            ]}
          />
          <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
            <div className="flex items-center gap-2 font-mono text-ink2">
              <span className="text-subtle">{t('upgrade.buildId')}:</span>
              <span>{shortBuildId(status?.build_id || status?.manifest_sync.manifest_build_id)}</span>
              <Button size="xs" variant="ghost" onClick={() => void handleCopyBuildId()} aria-label={t('upgrade.copyBuildId')}>
                <Copy className="size-3" />
              </Button>
            </div>
            <Badge variant={syncStatus === 'ok' ? 'secondary' : syncStatus === 'mismatch' ? 'destructive' : 'outline'}>
              {syncStatus === 'ok'
                ? t('upgrade.syncOk')
                : syncStatus === 'mismatch'
                  ? t('upgrade.syncMismatch')
                  : t('upgrade.syncMissing')}
            </Badge>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            {BIN_LIST.map(name => {
              const b = status?.manifest_sync.bins?.[name]
              const ok = b?.present && b?.matches_manifest
              return (
                <Badge key={name} variant={ok ? 'secondary' : 'outline'} className="gap-1 font-mono text-[11px]">
                  {ok ? <CheckCircle2 className="size-3 text-success" /> : <AlertTriangle className="size-3 text-warning" />}
                  {name}
                </Badge>
              )
            })}
          </div>
        </div>
        <SettingRow title={t('upgrade.channelLabel')} description={t('upgrade.channelDesc')}>
          <SegmentedTabs<UpdateChannel>
            size="xs"
            value={channel}
            onChange={ch => void handleSaveChannel(ch)}
            options={[
              { value: 'stable', label: t('upgrade.channelStable'), disabled: !isDesktop || busy },
              { value: 'beta', label: t('upgrade.channelBeta'), disabled: !isDesktop || busy },
            ]}
          />
        </SettingRow>
        <div className="flex flex-wrap items-center gap-2 px-4 py-3">
          <Input
            uiSize="sm"
            className="min-w-0 flex-1 font-mono text-xs"
            placeholder={t('upgrade.feedPlaceholder')}
            value={feedUrl}
            disabled={!isDesktop || busy}
            onChange={e => setFeedUrl(e.target.value)}
          />
          <Button size="xs" variant="outline" disabled={!isDesktop || busy} onClick={() => void handleSaveFeedUrl()}>
            {t('upgrade.saveFeed')}
          </Button>
        </div>
      </SectionBlock>

      {/* Card 2: Check Updates & Preflight / Apply */}
      <SectionBlock
        title={t('upgrade.cardPreflightTitle')}
        description={t('upgrade.cardPreflightDesc')}
        actions={
          <Button size="xs" variant="outline" disabled={!isDesktop || busy} onClick={() => void handleCheck()}>
            {t('upgrade.checkUpdates')}
          </Button>
        }
      >
        <div className="space-y-3 px-4 py-3">
          {checkResult && (
            <InlineAlert variant={checkResult.decision && !checkResult.decision.allowed ? 'error' : 'info'}>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span>
                  {!checkResult.configured
                    ? t('upgrade.feedNotConfigured')
                    : checkResult.source === 'github_releases' && !checkResult.feed
                      ? t('upgrade.noStableRelease')
                      : checkResult.decision?.reason || checkResult.message || ''}
                </span>
                <div className="flex shrink-0 flex-wrap items-center gap-2">
                  {canDownloadInstall && (
                    <Button
                      size="xs"
                      disabled={busy}
                      onClick={() => setDownloadConfirmOpen(true)}
                    >
                      <Download className="size-3" />
                      <span>{t('upgrade.downloadAndInstall', { version: checkResult.feed?.version || '' })}</span>
                    </Button>
                  )}
                  {checkResult.release_url && checkResult.release_url.startsWith('https://') && (
                    <button
                      type="button"
                      onClick={() => {
                        void openReleaseUrl(checkResult.release_url!).catch(e => {
                          setError(e instanceof Error ? e.message : String(e))
                        })
                      }}
                      className="shrink-0 cursor-pointer font-medium underline underline-offset-2"
                    >
                      {t('upgrade.openReleasePage')}
                    </button>
                  )}
                </div>
              </div>
            </InlineAlert>
          )}
          {(progress || busy) && (
            <div className="space-y-2 rounded-[6px] border border-border bg-card2/30 p-3">
              <div className="flex items-center justify-between text-xs text-ink2">
                <span>
                  {progress
                    ? `${progress.step_index}/${progress.step_total} · ${t(progress.message_key as MessageKey)}`
                    : t('upgrade.working')}
                </span>
                <span className="font-mono tabular-nums">
                  {progress ? `${progress.percent}% · ${progress.elapsed_ms}ms` : ''}
                </span>
              </div>
              <Progress value={progress?.percent ?? 0} indeterminate={!progress && busy} />
              {logs.length > 0 && (
                <div>
                  <Button size="xs" variant="ghost" onClick={() => setShowLogs(v => !v)}>
                    {showLogs ? t('upgrade.hideLogs') : t('upgrade.showLogs')}
                  </Button>
                  {showLogs && (
                    <pre className="mt-1.5 max-h-36 overflow-y-auto rounded bg-background p-2 font-mono text-[11px] text-ink2">
                      {logs.join('\n')}
                    </pre>
                  )}
                </div>
              )}
            </div>
          )}
          <div className="pt-1">
            <button
              type="button"
              onClick={() => setShowAdvancedLocal(v => !v)}
              className="inline-flex cursor-pointer items-center gap-1 text-xs font-medium text-subtle hover:text-ink"
            >
              {showAdvancedLocal ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
              <span>{t('upgrade.advancedLocalToggle')}</span>
            </button>
          </div>
          {showAdvancedLocal && (
            <div className="space-y-3 rounded-[6px] border border-border/70 bg-card2/20 p-3">
              <div className="flex flex-wrap items-center gap-2">
                <Input
                  uiSize="sm"
                  className="min-w-0 flex-1 font-mono text-xs"
                  placeholder={t('upgrade.bundleDirPlaceholder')}
                  value={bundleDir}
                  disabled={!isDesktop || busy}
                  onChange={e => {
                    setBundleDir(e.target.value)
                    setPreflight(null)
                  }}
                />
                <Button size="xs" variant="outline" disabled={!isDesktop || busy} onClick={() => void handlePreflight()}>
                  {t('upgrade.runPreflight')}
                </Button>
                <Button size="xs" disabled={!isDesktop || busy || (preflight !== null && !preflight.ok)} onClick={handleRequestApply}>
                  {t('upgrade.startUpgrade')}
                </Button>
              </div>
              {preflight && (
                <div className="space-y-1.5 rounded-[6px] border border-border bg-card2/30 p-3 text-xs">
                  <div className="flex flex-wrap items-center justify-between gap-2 font-medium text-ink">
                    <span>
                      {preflight.ok ? t('upgrade.preflightPass') : t('upgrade.preflightFail')}
                    </span>
                    <span className="font-mono text-[11px] text-subtle">
                      {t(MODE_LABEL_KEYS[preflight.snapshot_mode] || 'upgrade.modeCopy')} · {formatBytes(preflight.free_bytes)} / {formatBytes(preflight.required_bytes)}
                    </span>
                  </div>
                  {preflight.checks.map(c => (
                    <div key={c.key} className="flex items-start gap-2 text-ink2">
                      {c.severity === 'ok' ? (
                        <CheckCircle2 className="mt-0.5 size-3.5 shrink-0 text-success" />
                      ) : c.severity === 'warn' ? (
                        <AlertTriangle className="mt-0.5 size-3.5 shrink-0 text-warning" />
                      ) : (
                        <XCircle className="mt-0.5 size-3.5 shrink-0 text-destructive" />
                      )}
                      <span>{c.message}</span>
                    </div>
                  ))}
                </div>
              )}
            </div>
          )}
        </div>
        <SettingRow title={t('upgrade.autoSnapshotTitle')} description={t('upgrade.autoSnapshotDesc')}>
          <Switch checked={autoSnapshot} onCheckedChange={setAutoSnapshot} disabled={!isDesktop || busy} aria-label={t('upgrade.autoSnapshotTitle')} />
        </SettingRow>
        <SettingRow title={t('upgrade.allowDowngradeTitle')} description={t('upgrade.allowDowngradeDesc')}>
          <Switch
            checked={allowDowngrade}
            onCheckedChange={checked => {
              setAllowDowngrade(checked)
              setPreflight(null)
            }}
            disabled={!isDesktop || busy}
            aria-label={t('upgrade.allowDowngradeTitle')}
          />
        </SettingRow>
      </SectionBlock>

      {/* Card 3: Upgrade Restore Points Timeline */}
      <SectionBlock
        title={t('upgrade.cardTimelineTitle')}
        description={t('upgrade.cardTimelineDesc')}
      >
        <div className="divide-y divide-border">
          {restorePoints.length === 0 ? (
            <div className="px-4 py-6 text-center text-xs text-subtle">
              {t('upgrade.timelineEmpty')}
            </div>
          ) : (
            restorePoints.map(rp => {
              const modeKey = MODE_LABEL_KEYS[rp.snapshot_mode] || 'upgrade.modeCopy'
              const stateKey = STATE_LABEL_KEYS[rp.state]
              return (
                <div key={rp.id} className="space-y-2 px-4 py-3 text-xs">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex min-w-0 flex-wrap items-center gap-2">
                      <span className="font-mono font-medium text-ink">
                        {rp.from_version} ({shortBuildId(rp.from_build_id)})
                      </span>
                      <Badge variant="outline">{t(modeKey)}</Badge>
                      <Badge variant="outline">v{rp.from_schema_version}</Badge>
                      <Badge variant={rp.protected ? 'secondary' : 'outline'}>
                        {rp.protected ? t('upgrade.rpProtected') : stateKey ? t(stateKey) : rp.state}
                      </Badge>
                      <span className="text-subtle">{rp.created_at}</span>
                    </div>
                    <div className="flex flex-wrap items-center gap-1.5">
                      <Button size="xs" variant="ghost" onClick={() => setExpandedRp(expandedRp === rp.id ? null : rp.id)}>
                        {t('upgrade.viewDigest')}
                      </Button>
                      <Button size="xs" variant="outline" disabled={!isDesktop || busy} onClick={() => openRollbackDialog(rp)}>
                        <RotateCcw className="size-3" />
                        <span>{t('upgrade.restoreHere')}</span>
                      </Button>
                      <Button
                        size="xs"
                        variant="ghost"
                        disabled={!isDesktop || busy || rp.protected}
                        onClick={() => setDeleteTarget(rp)}
                        aria-label={t('upgrade.deleteRp')}
                      >
                        <Trash2 className="size-3" />
                      </Button>
                    </div>
                  </div>
                  {expandedRp === rp.id && (
                    <div className="rounded bg-card2/40 px-3 py-2 font-mono text-[11px] text-ink2">
                      <div>{t('upgrade.digestId')}: {rp.id}</div>
                      <div>{t('upgrade.digestTrigger')}: {rp.trigger} · {t('upgrade.digestChannel')}: {rp.channel}</div>
                      <div>{t('upgrade.digestTransition')}: {rp.from_version} (v{rp.from_schema_version}) {'->'} {rp.to_version} (v{rp.to_schema_version})</div>
                      <div>
                        {t('upgrade.digestCounts', {
                          bins: rp.bin_count,
                          files: rp.data_file_count,
                          bytes: formatBytes(rp.data_logical_bytes),
                        })}
                      </div>
                    </div>
                  )}
                </div>
              )
            })
          )}
        </div>
      </SectionBlock>

      {/* Card 4: Scheduled Backup & Storage Overview */}
      <SectionBlock
        title={t('upgrade.cardBackupTitle')}
        description={t('upgrade.cardBackupDesc')}
      >
        <div className="space-y-3 px-4 py-3">
          <MetricStrip
            items={[
              { label: t('upgrade.lastResult'), value: resultKey ? t(resultKey) : (backup?.last_result || t('upgrade.resultUnknown')) },
              { label: t('upgrade.diskFree'), value: formatBytes(status?.storage.st_home_free_bytes) },
              { label: t('upgrade.rpUsage'), value: formatBytes(status?.storage.restore_points_bytes) },
              { label: t('upgrade.archiveUsage'), value: formatBytes(backup?.archive_bytes) },
            ]}
          />
          <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-ink2">
            <span>
              {t('upgrade.backupTimestamps', {
                daily: backup?.last_daily_at || backup?.latest_daily || '—',
                kernel: backup?.last_kernel_at || backup?.latest_kernel || '—',
                skew: backup?.cross_db_skew_secs != null ? `${backup.cross_db_skew_secs}s` : '—',
              })}
            </span>
            <div className="flex flex-wrap items-center gap-2">
              <Button size="xs" variant="outline" disabled={!isDesktop || busy || Boolean(backupTask?.running)} onClick={() => void handleBackupRun()}>
                {t('upgrade.backupNow')}
              </Button>
              <Button size="xs" variant="outline" disabled={!isDesktop || busy || Boolean(backupTask?.running)} onClick={() => void handleBackupVerify()}>
                <ShieldCheck className="size-3" />
                <span>{t('upgrade.verifyLatest')}</span>
              </Button>
              <Button size="xs" variant="ghost" onClick={onOpenBackup}>
                {t('upgrade.openBackupWizard')}
              </Button>
            </div>
          </div>
          {backupTask?.running && (
            <div className="space-y-2 rounded-[6px] border border-border bg-card2/30 p-3">
              <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-ink2">
                <span>
                  {t(BACKUP_STAGE_KEYS[backupTask.stage] || 'upgrade.backupStageStarting')}
                  {' · '}
                  <span className="text-subtle">{t('upgrade.backupRunningHint')}</span>
                </span>
                <span className="font-mono tabular-nums">
                  {backupTask.percent}%
                  {backupTask.started_at_unix
                    ? ` · ${Math.max(0, backupNowUnix - backupTask.started_at_unix)}s`
                    : ''}
                </span>
              </div>
              <Progress value={backupTask.percent} />
              {backupTask.latest_line && (
                <div className="truncate font-mono text-[11px] text-subtle">
                  {backupTask.latest_line}
                </div>
              )}
            </div>
          )}
          {!backupTask?.running && backupTask?.stage === 'failed' && backupTask.error && (
            <InlineAlert variant="error">{backupTask.error}</InlineAlert>
          )}
        </div>
      </SectionBlock>

      {/* Signed Download & Install Confirmation Dialog */}
      <Dialog
        open={downloadConfirmOpen}
        onClose={busy ? undefined : () => setDownloadConfirmOpen(false)}
        ariaLabel={t('upgrade.downloadConfirmTitle')}
        maxWidth="md"
      >
        <div className="space-y-4">
          <div>
            <h3 className="m-0 text-sm font-semibold text-ink">{t('upgrade.downloadConfirmTitle')}</h3>
            <p className="m-0 mt-1 text-xs text-subtle">
              {t('upgrade.downloadConfirmDesc', { version: checkResult?.feed?.version || '' })}
            </p>
          </div>
          {!autoSnapshot && (
            <InlineAlert variant="warning">{t('upgrade.applyConfirmNoSnapshot')}</InlineAlert>
          )}
          <div className="flex justify-end gap-2">
            <Button size="xs" variant="outline" disabled={busy} onClick={() => setDownloadConfirmOpen(false)}>
              {t('common.cancel')}
            </Button>
            <Button size="xs" variant={autoSnapshot ? 'default' : 'destructive'} disabled={busy} onClick={() => void handleConfirmDownloadInstall()}>
              {t('upgrade.downloadConfirmBtn')}
            </Button>
          </div>
        </div>
      </Dialog>

      {/* Upgrade Confirmation Dialog */}
      <Dialog
        open={applyConfirmOpen}
        onClose={busy ? undefined : () => setApplyConfirmOpen(false)}
        ariaLabel={t('upgrade.applyConfirmTitle')}
        maxWidth="md"
      >
        <div className="space-y-4">
          <div>
            <h3 className="m-0 text-sm font-semibold text-ink">{t('upgrade.applyConfirmTitle')}</h3>
            <p className="m-0 mt-1 text-xs text-subtle">
              {t('upgrade.applyConfirmDesc', { dir: bundleDir.trim() })}
            </p>
          </div>
          {!autoSnapshot && (
            <InlineAlert variant="warning">{t('upgrade.applyConfirmNoSnapshot')}</InlineAlert>
          )}
          <div className="flex justify-end gap-2">
            <Button size="xs" variant="outline" disabled={busy} onClick={() => setApplyConfirmOpen(false)}>
              {t('common.cancel')}
            </Button>
            <Button size="xs" variant={autoSnapshot ? 'default' : 'destructive'} disabled={busy} onClick={() => void handleConfirmApply()}>
              {t('upgrade.applyConfirmBtn')}
            </Button>
          </div>
        </div>
      </Dialog>

      {/* Delete Restore Point Confirmation Dialog */}
      <Dialog
        open={deleteTarget !== null}
        onClose={busy ? undefined : () => setDeleteTarget(null)}
        ariaLabel={t('upgrade.deleteDialogTitle')}
        maxWidth="md"
      >
        {deleteTarget && (
          <div className="space-y-4">
            <div>
              <h3 className="m-0 text-sm font-semibold text-ink">{t('upgrade.deleteDialogTitle')}</h3>
              <p className="m-0 mt-1 text-xs text-subtle">
                {t('upgrade.deleteDialogDesc', { id: deleteTarget.id })}
              </p>
            </div>
            <div className="flex justify-end gap-2">
              <Button size="xs" variant="outline" disabled={busy} onClick={() => setDeleteTarget(null)}>
                {t('common.cancel')}
              </Button>
              <Button size="xs" variant="destructive" disabled={busy} onClick={() => void handleConfirmDeleteRp()}>
                {t('upgrade.deleteConfirmBtn')}
              </Button>
            </div>
          </div>
        )}
      </Dialog>

      {/* Rollback Confirmation Dialog */}
      <Dialog
        open={rollbackTarget !== null}
        onClose={busy ? undefined : () => setRollbackTarget(null)}
        ariaLabel={t('upgrade.rollbackDialogTitle')}
        maxWidth="md"
      >
        {rollbackTarget && (
          <div className="space-y-4">
            <div>
              <h3 className="m-0 text-sm font-semibold text-ink">{t('upgrade.rollbackDialogTitle')}</h3>
              <p className="m-0 mt-1 text-xs text-subtle">
                {t('upgrade.rollbackTransition', {
                  fromVer: status?.kernel_version || status?.manifest_sync.manifest_version || '—',
                  fromSchema: currentSchema !== null ? currentSchema : '?',
                  toVer: rollbackTarget.from_version,
                  toSchema: rollbackTarget.from_schema_version,
                })}
              </p>
            </div>
            <div className="space-y-2 text-xs">
              <label className="flex cursor-pointer items-start gap-2 rounded-[6px] border border-border p-2.5">
                <input
                  type="radio"
                  name="rb-mode"
                  disabled={targetSchemaBlocked || busy}
                  checked={rollbackMode === 'bin_only'}
                  onChange={() => setRollbackMode('bin_only')}
                />
                <span>
                  <span className="font-medium text-ink">{t('upgrade.modeBinOnlyTitle')}</span>
                  <span className="block text-subtle">
                    {currentSchema === null
                      ? t('upgrade.rollbackUnknownSchema')
                      : targetSchemaBlocked
                        ? t('upgrade.modeBinOnlyBlocked')
                        : t('upgrade.modeBinOnlyDesc')}
                  </span>
                </span>
              </label>
              <label className="flex cursor-pointer items-start gap-2 rounded-[6px] border border-border p-2.5">
                <input
                  type="radio"
                  name="rb-mode"
                  disabled={busy}
                  checked={rollbackMode === 'bin_and_data'}
                  onChange={() => setRollbackMode('bin_and_data')}
                />
                <span>
                  <span className="font-medium text-ink">{t('upgrade.modeBinDataTitle')}</span>
                  <span className="block text-subtle">{t('upgrade.modeBinDataDesc')}</span>
                </span>
              </label>
            </div>
            <label className="flex cursor-pointer items-center gap-2 text-xs text-ink2">
              <input
                type="checkbox"
                checked={confirmRollback}
                disabled={busy}
                onChange={e => setConfirmRollback(e.target.checked)}
              />
              <span>{t('upgrade.rollbackConfirmCheck')}</span>
            </label>
            <div className="flex justify-end gap-2">
              <Button size="xs" variant="outline" disabled={busy} onClick={() => setRollbackTarget(null)}>
                {t('common.cancel')}
              </Button>
              <Button
                size="xs"
                variant="destructive"
                disabled={busy || !confirmRollback}
                onClick={() => void handleConfirmRollback()}
              >
                {t('upgrade.confirmRollback')}
              </Button>
            </div>
          </div>
        )}
      </Dialog>
    </div>
  )
}
