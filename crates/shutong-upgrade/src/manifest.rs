//! Manifest, channel policy, and restore-point metadata schemas.

use crate::{
    atomic_write_bytes, ensure_dir_private, is_valid_build_id, safe_join_under, BIN_NAMES,
    BUNDLE_MANIFEST_FILE, RESTORE_POINT_FILE,
};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDigest {
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleManifest {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    pub bins: BTreeMap<String, FileDigest>,
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_lower(&hasher.finalize())
}

pub fn sha256_file(path: &Path) -> Result<FileDigest, String> {
    let mut file =
        File::open(path).map_err(|e| format!("Failed to open {} for hashing: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut size: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Failed to read {} for hashing: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok(FileDigest {
        size,
        sha256: hex_lower(&hasher.finalize()),
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn compare_semver(a: &str, b: &str) -> Option<Ordering> {
    fn parse(raw: &str) -> Option<Version> {
        let s = raw.trim();
        Version::parse(s.strip_prefix('v').unwrap_or(s)).ok()
    }
    Some(parse(a)?.cmp_precedence(&parse(b)?))
}

impl BundleManifest {
    pub fn read(bin_dir: &Path) -> Option<Self> {
        let path = bin_dir.join(BUNDLE_MANIFEST_FILE);
        let text = fs::read_to_string(path).ok()?;
        let parsed: Self = serde_json::from_str(&text).ok()?;
        Some(parsed)
    }

    pub fn write(&self, bin_dir: &Path) -> Result<(), String> {
        let path = bin_dir.join(BUNDLE_MANIFEST_FILE);
        let mut bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("Failed to serialize bundle manifest: {e}"))?;
        bytes.push(b'\n');
        atomic_write_bytes(&path, &bytes, false)
    }

    pub fn from_dir(
        dir: &Path,
        version: &str,
        build_id: Option<String>,
    ) -> Result<Option<Self>, String> {
        let mut bins = BTreeMap::new();
        for name in BIN_NAMES {
            let p = dir.join(name);
            if !p.is_file() {
                return Ok(None);
            }
            bins.insert(name.to_string(), sha256_file(&p)?);
        }
        let build_id = build_id.filter(|b| is_valid_build_id(b));
        Ok(Some(Self {
            version: version.trim().to_string(),
            build_id,
            bins,
        }))
    }

    pub fn verify_dir(&self, dir: &Path) -> Result<(), String> {
        for name in BIN_NAMES {
            let expected = self
                .bins
                .get(name)
                .ok_or_else(|| format!("Manifest missing binary digest for {name}"))?;
            let p = safe_join_under(dir, Path::new(name))?;
            let actual = sha256_file(&p)?;
            if actual != *expected {
                return Err(format!(
                    "Binary checksum mismatch for {name}: expected {} ({} bytes), got {} ({} bytes)",
                    expected.sha256, expected.size, actual.sha256, actual.size
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Beta,
}

impl Default for Channel {
    fn default() -> Self {
        Self::Stable
    }
}

impl Channel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stable" => Ok(Self::Stable),
            "beta" => Ok(Self::Beta),
            other => Err(format!("Unsupported channel '{other}' (expected stable or beta)")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ChannelConfig {
    #[serde(default)]
    pub channel: Channel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_feed_url: Option<String>,
}

impl ChannelConfig {
    pub fn read(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn write(&self, path: &Path) -> Result<(), String> {
        let mut bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("Failed to serialize channel config: {e}"))?;
        bytes.push(b'\n');
        atomic_write_bytes(path, &bytes, true)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedArtifact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_url: Option<String>,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelFeed {
    pub manifest_version: u32,
    pub channel: Channel,
    pub version: String,
    pub build_id: String,
    pub published_at: String,
    pub min_schema_version: i32,
    pub target_schema_version: i32,
    #[serde(default)]
    pub release_notes: BTreeMap<String, String>,
    #[serde(default)]
    pub artifacts: BTreeMap<String, FeedArtifact>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionKind {
    Upgrade,
    ChannelSwitchUpgrade,
    ControlledDowngrade,
    SameVersionRebuild,
    UpToDate,
    SchemaIncompatible,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionDecision {
    pub allowed: bool,
    pub requires_confirmation: bool,
    pub requires_data_rollback: bool,
    pub kind: TransitionKind,
    pub reason: String,
}

/// Evaluate channel/version/schema transition policy (spec section 4.2).
pub fn evaluate_channel_transition(
    current_channel: Channel,
    current_version: &str,
    current_build_id: Option<&str>,
    current_schema: i32,
    feed: &ChannelFeed,
) -> TransitionDecision {
    if feed.min_schema_version > current_schema && feed.target_schema_version < feed.min_schema_version {
        return TransitionDecision {
            allowed: false,
            requires_confirmation: false,
            requires_data_rollback: false,
            kind: TransitionKind::SchemaIncompatible,
            reason: format!(
                "Invalid feed schema range: min={}, target={}",
                feed.min_schema_version, feed.target_schema_version
            ),
        };
    }
    if feed.min_schema_version > current_schema {
        return TransitionDecision {
            allowed: false,
            requires_confirmation: false,
            requires_data_rollback: false,
            kind: TransitionKind::SchemaIncompatible,
            reason: format!(
                "Target requires minimum schema v{}, current database is v{}",
                feed.min_schema_version, current_schema
            ),
        };
    }
    let Some(ord) = compare_semver(&feed.version, current_version) else {
        return TransitionDecision {
            allowed: false,
            requires_confirmation: false,
            requires_data_rollback: false,
            kind: TransitionKind::SchemaIncompatible,
            reason: format!(
                "Invalid semantic version comparison: current='{}', target='{}'",
                current_version, feed.version
            ),
        };
    };

    if ord == Ordering::Less {
        let needs_data_rb = feed.target_schema_version < current_schema;
        return TransitionDecision {
            allowed: false,
            requires_confirmation: true,
            requires_data_rollback: needs_data_rb,
            kind: TransitionKind::ControlledDowngrade,
            reason: if needs_data_rb {
                format!(
                    "Downgrade from {current_version} (v{current_schema}) to {} (v{}) requires explicit confirmation and database rollback",
                    feed.version, feed.target_schema_version
                )
            } else {
                format!(
                    "Downgrade from {current_version} to {} requires explicit confirmation",
                    feed.version
                )
            },
        };
    }

    if ord == Ordering::Equal {
        let same_build = current_build_id
            .map(|bid| bid.trim() == feed.build_id.trim())
            .unwrap_or(false);
        if same_build {
            return TransitionDecision {
                allowed: true,
                requires_confirmation: false,
                requires_data_rollback: false,
                kind: TransitionKind::UpToDate,
                reason: "Already running this exact version and build_id".to_string(),
            };
        }
        return TransitionDecision {
            allowed: true,
            requires_confirmation: false,
            requires_data_rollback: false,
            kind: TransitionKind::SameVersionRebuild,
            reason: format!(
                "Same version ({}) with different build_id; restore point and swap required",
                feed.version
            ),
        };
    }

    if current_channel == Channel::Stable && feed.channel == Channel::Beta {
        return TransitionDecision {
            allowed: true,
            requires_confirmation: true,
            requires_data_rollback: false,
            kind: TransitionKind::ChannelSwitchUpgrade,
            reason: format!(
                "Switching from Stable ({current_version}) to Beta ({}) requires restore point",
                feed.version
            ),
        };
    }

    TransitionDecision {
        allowed: true,
        requires_confirmation: false,
        requires_data_rollback: false,
        kind: TransitionKind::Upgrade,
        reason: format!("Upgrade available: {current_version} -> {}", feed.version),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestorePointState {
    Preparing,
    Snapshotted,
    Swapped,
    Verified,
    RollingBack,
    RolledBack,
    NeedsIntervention,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotMode {
    ColdCow,
    ColdCopy,
}

impl SnapshotMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ColdCow => "cold_cow",
            Self::ColdCopy => "cold_copy",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointMeta {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id_source: Option<String>,
    pub kernel_schema_version: i32,
    pub memory_schema_version: i32,
    pub bins: BTreeMap<String, FileDigest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetMeta {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    pub target_schema_version: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataSnapshotMeta {
    pub files: BTreeMap<String, FileDigest>,
    pub total_logical_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub step: String,
    pub at: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestorePoint {
    pub schema_version: u32,
    pub id: String,
    pub created_at: String,
    pub trigger: String,
    pub channel: Channel,
    pub state: RestorePointState,
    pub snapshot_mode: SnapshotMode,
    pub from: EndpointMeta,
    pub to: TargetMeta,
    pub data: DataSnapshotMeta,
    #[serde(default)]
    pub audit: Vec<AuditEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestorePointSummary {
    pub id: String,
    pub created_at: String,
    pub trigger: String,
    pub channel: Channel,
    pub state: RestorePointState,
    pub snapshot_mode: SnapshotMode,
    pub from_version: String,
    pub from_build_id: Option<String>,
    pub from_schema_version: i32,
    pub to_version: String,
    pub to_build_id: Option<String>,
    pub to_schema_version: i32,
    pub data_logical_bytes: u64,
    pub bin_count: usize,
    pub data_file_count: usize,
    pub protected: bool,
    pub protected_reason: Option<String>,
}

pub fn read_restore_point(rp_dir: &Path) -> Result<RestorePoint, String> {
    let path = safe_join_under(rp_dir, Path::new(RESTORE_POINT_FILE))?;
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|e| format!("Failed to parse {}: {e}", path.display()))
}

pub fn write_restore_point(rp_dir: &Path, rp: &RestorePoint) -> Result<(), String> {
    ensure_dir_private(rp_dir)?;
    let path = safe_join_under(rp_dir, Path::new(RESTORE_POINT_FILE))?;
    let mut bytes = serde_json::to_vec_pretty(rp)
        .map_err(|e| format!("Failed to serialize restore point: {e}"))?;
    bytes.push(b'\n');
    atomic_write_bytes(&path, &bytes, true)
}
