import { apiGet } from '../../api'

export type UpdateChannel = 'stable' | 'beta'

export type BinSyncState = {
  present: boolean
  matches_manifest: boolean
}

export type DiskGateResult = {
  ok: boolean
  required_bytes: number
  free_bytes: number
  snapshot_mode: 'cold_cow' | 'cold_copy'
  reason: string
}

export type RestorePointSummary = {
  id: string
  created_at: string
  trigger: string
  channel: UpdateChannel
  state: string
  snapshot_mode: 'cold_cow' | 'cold_copy'
  from_version: string
  from_build_id?: string | null
  from_schema_version: number
  to_version: string
  to_build_id?: string | null
  to_schema_version: number
  data_logical_bytes: number
  bin_count: number
  data_file_count: number
  protected: boolean
  protected_reason?: string | null
}

export type BackupTaskSnapshot = {
  run_id: number
  running: boolean
  kind?: string | null
  started_at_unix?: number | null
  finished_at_unix?: number | null
  stage: 'idle' | 'starting' | 'daily' | 'kernel' | 'finishing' | 'done' | 'skipped' | 'failed'
  percent: number
  latest_line: string
  ok?: boolean | null
  skipped: boolean
  exit_code?: number | null
  error?: string | null
}

export type BackupRunStartResult = {
  ok: boolean
  started?: boolean
  already_running?: boolean
  skipped?: boolean
  exit_code?: number | null
  stdout?: string
  stderr?: string
  task?: BackupTaskSnapshot
}

export type UpgradeStatusPayload = {
  app_version?: string
  kernel_version?: string | null
  build_id?: string | null
  api_version?: number
  kernel_schema_version: number | null
  memory_schema_version: number | null
  manifest_sync: {
    status: 'ok' | 'missing' | 'mismatch'
    bins_consistent: boolean
    manifest_version?: string | null
    manifest_build_id?: string | null
    bins?: Record<string, BinSyncState>
  }
  storage: {
    st_home_free_bytes: number
    kernel_db_bytes: number
    memory_db_bytes: number
    cow_supported: boolean
    restore_points_bytes?: number
    disk_gate?: DiskGateResult
  }
  channel_config?: {
    channel: UpdateChannel
    custom_feed_url?: string | null
  }
  lock?: {
    status: 'free' | 'active' | 'stale'
    info?: { pid?: number; operation?: string; expires_at?: number }
  }
  restore_points?: RestorePointSummary[]
  backup_summary?: {
    last_daily_at?: string | null
    last_kernel_at?: string | null
    latest_daily?: string | null
    latest_kernel?: string | null
    last_run?: string | null
    last_result?: string
    cross_db_skew_secs?: number | null
    archive_bytes?: number
  }
  backup_task?: BackupTaskSnapshot
}

export type CheckItem = {
  key: string
  severity: 'ok' | 'warn' | 'error'
  message: string
}

export type PreflightReport = {
  ok: boolean
  snapshot_mode: 'cold_cow' | 'cold_copy'
  free_bytes: number
  required_bytes: number
  current_version?: string | null
  current_build_id?: string | null
  current_schema_version: number
  target_version?: string | null
  target_build_id?: string | null
  target_schema_version: number
  checks: CheckItem[]
}

export type UpgradeProgressEvent = {
  run_id: string
  state: string
  step_index: number
  step_total: number
  percent: number
  message_key: string
  elapsed_ms: number
  log_line: string
}

export type ChannelCheckResult = {
  ok: boolean
  configured: boolean
  source?: 'github_releases' | 'custom'
  feed_url?: string | null
  release_url?: string | null
  updater_manifest_url?: string | null
  channel?: UpdateChannel
  current_channel?: UpdateChannel
  current_version?: string
  current_schema?: number
  message?: string
  feed?: {
    version: string
    channel: UpdateChannel
    target_schema_version: number
    min_schema_version: number
  } | null
  decision?: {
    allowed: boolean
    requires_confirmation: boolean
    requires_data_rollback: boolean
    kind: string
    reason: string
  } | null
}

export type ApplyOutcomePayload = {
  outcome: 'preflight_blocked' | 'aborted_no_change' | 'verified' | 'rolled_back' | 'needs_intervention'
  reason?: string
  version?: string
  restore_point_id?: string | null
  data_restored?: boolean
  restored_build_id?: string | null
  preserved_failed_files?: string[]
  report?: PreflightReport
}

type TauriInvoke = <T = unknown>(cmd: string, args?: Record<string, unknown>) => Promise<T>
type TauriListen = <T = unknown>(
  event: string,
  handler: (ev: { payload: T }) => void,
) => Promise<() => void>

function getTauriInvoke(): TauriInvoke | null {
  const fn = (window as unknown as { __TAURI__?: { core?: { invoke?: TauriInvoke } } })
    .__TAURI__?.core?.invoke
  return typeof fn === 'function' ? fn : null
}

function getTauriListen(): TauriListen | null {
  const fn = (window as unknown as { __TAURI__?: { event?: { listen?: TauriListen } } })
    .__TAURI__?.event?.listen
  return typeof fn === 'function' ? fn : null
}

export function hasDesktopUpgradeBridge(): boolean {
  return getTauriInvoke() !== null
}

export async function fetchUpgradeStatus(): Promise<UpgradeStatusPayload> {
  const inv = getTauriInvoke()
  if (inv) {
    return inv<UpgradeStatusPayload>('upgrade_get_status')
  }
  return apiGet<UpgradeStatusPayload>('/api/v2/upgrade/status')
}

export async function saveChannelConfig(
  channel: UpdateChannel,
  customFeedUrl: string,
): Promise<void> {
  const inv = getTauriInvoke()
  if (!inv) throw new Error('Desktop IPC unavailable')
  await inv('upgrade_set_channel', {
    channel,
    customFeedUrl: customFeedUrl.trim() || null,
  })
}

export async function checkChannelUpdates(channel: UpdateChannel): Promise<ChannelCheckResult> {
  const inv = getTauriInvoke()
  if (!inv) throw new Error('Desktop IPC unavailable')
  return inv<ChannelCheckResult>('upgrade_check', { channel })
}

export async function runUpgradePreflight(
  targetSource: string,
  allowDowngrade: boolean,
): Promise<PreflightReport> {
  const inv = getTauriInvoke()
  if (!inv) throw new Error('Desktop IPC unavailable')
  return inv<PreflightReport>('upgrade_preflight', { targetSource, allowDowngrade })
}

export async function runUpgradeApply(
  targetSource: string,
  createRestorePoint: boolean,
  allowDowngrade: boolean,
): Promise<ApplyOutcomePayload> {
  const inv = getTauriInvoke()
  if (!inv) throw new Error('Desktop IPC unavailable')
  return inv<ApplyOutcomePayload>('upgrade_apply', {
    targetSource,
    createRestorePoint,
    allowDowngrade,
  })
}

export async function runDownloadAndInstall(
  channel: UpdateChannel,
  updaterManifestUrl: string | null,
  createRestorePoint: boolean,
): Promise<ApplyOutcomePayload> {
  const inv = getTauriInvoke()
  if (!inv) throw new Error('Desktop IPC unavailable')
  return inv<ApplyOutcomePayload>('upgrade_download_and_install', {
    channel,
    updaterManifestUrl,
    createRestorePoint,
  })
}

export async function runManualRollback(
  id: string,
  mode: 'bin_only' | 'bin_and_data',
  confirmDataLoss: boolean,
): Promise<ApplyOutcomePayload> {
  const inv = getTauriInvoke()
  if (!inv) throw new Error('Desktop IPC unavailable')
  return inv<ApplyOutcomePayload>('upgrade_rollback', {
    id,
    mode,
    confirmDataLoss,
  })
}

export async function removeRestorePoint(id: string): Promise<void> {
  const inv = getTauriInvoke()
  if (!inv) throw new Error('Desktop IPC unavailable')
  await inv('upgrade_delete_restore_point', { id })
}

export async function runBackupNow(
  kind: 'daily' | 'kernel' | 'all',
): Promise<BackupRunStartResult> {
  const inv = getTauriInvoke()
  if (!inv) throw new Error('Desktop IPC unavailable')
  return inv<BackupRunStartResult>('backup_run_now', { kind })
}

export async function verifyLatestBackup(): Promise<{ ok: boolean; message?: string; stdout?: string; stderr?: string }> {
  const inv = getTauriInvoke()
  if (!inv) throw new Error('Desktop IPC unavailable')
  return inv('backup_verify_latest')
}

export async function listenUpgradeProgress(
  handler: (ev: UpgradeProgressEvent) => void,
): Promise<() => void> {
  const listen = getTauriListen()
  if (!listen) return () => {}
  return listen<UpgradeProgressEvent>('upgrade://progress', e => handler(e.payload))
}

export async function openReleaseUrl(url: string): Promise<void> {
  const inv = getTauriInvoke()
  if (inv) {
    await inv('upgrade_open_release_url', { url })
    return
  }
  window.open(url, '_blank', 'noopener,noreferrer')
}

export async function listenBackupProgress(
  handler: (ev: BackupTaskSnapshot) => void,
): Promise<() => void> {
  const listen = getTauriListen()
  if (!listen) return () => {}
  return listen<BackupTaskSnapshot>('backup://progress', e => handler(e.payload))
}

export function formatBytes(bytes?: number | null): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes <= 0) return '0 B'
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB']
  let val = bytes
  let idx = 0
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024
    idx++
  }
  return `${val >= 10 || idx === 0 ? val.toFixed(0) : val.toFixed(1)} ${units[idx]}`
}

export function shortBuildId(bid?: string | null): string {
  if (!bid) return '—'
  return bid.length > 12 ? bid.slice(0, 12) : bid
}
