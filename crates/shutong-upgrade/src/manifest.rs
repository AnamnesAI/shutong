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

pub const DEFAULT_GITHUB_RELEASES_API_URL: &str =
    "https://api.github.com/repos/AnamnesAI/shutong/releases?per_page=20";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedGitHubFeed {
    pub feed: ChannelFeed,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updater_manifest_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseItem {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubReleaseAsset>,
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", s[..end].trim_end())
}

/// Parse GitHub Releases API JSON array into a `ChannelFeed` matching the selected channel.
///
/// `Stable` selects the highest-precedence non-prerelease, non-draft SemVer release.
/// `Beta` selects the highest-precedence non-draft SemVer release (prerelease or stable).
pub fn parse_github_releases_feed(
    body: &[u8],
    channel: Channel,
    current_schema: i32,
) -> Result<Option<ParsedGitHubFeed>, String> {
    let releases: Vec<GitHubReleaseItem> = serde_json::from_slice(body)
        .map_err(|e| format!("Failed to parse GitHub Releases JSON: {e}"))?;

    let mut best: Option<(Version, GitHubReleaseItem)> = None;
    for rel in releases {
        if rel.draft {
            continue;
        }
        if channel == Channel::Stable && rel.prerelease {
            continue;
        }
        let raw_ver = rel.tag_name.trim();
        let stripped = raw_ver.strip_prefix('v').unwrap_or(raw_ver);
        let Ok(ver) = Version::parse(stripped) else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((best_ver, _)) => ver.cmp_precedence(best_ver) == Ordering::Greater,
        };
        if replace {
            best = Some((ver, rel));
        }
    }

    let Some((best_ver, rel)) = best else {
        return Ok(None);
    };

    let schema = if current_schema > 0 {
        current_schema
    } else {
        crate::CURRENT_KNOWN_SCHEMA_VERSION
    };
    let mut release_notes = BTreeMap::new();
    if let Some(note) = rel.body.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let capped = truncate_utf8_bytes(note, 2000);
        release_notes.insert("en".to_string(), capped.clone());
        release_notes.insert("zh".to_string(), capped);
    }

    let mut artifacts: BTreeMap<String, FeedArtifact> = BTreeMap::new();
    let mut updater_manifest_url: Option<String> = None;
    for asset in rel.assets {
        let name = asset.name.as_str();
        if name == "latest.json" {
            updater_manifest_url = Some(asset.browser_download_url);
        } else if name.starts_with("Shutong_") && name.ends_with("_aarch64.dmg") {
            let entry = artifacts.entry("darwin-arm64".to_string()).or_insert(FeedArtifact {
                desktop_url: None,
                bundle_url: None,
                sha256: String::new(),
                signature: None,
            });
            entry.desktop_url = Some(asset.browser_download_url);
        } else if name.starts_with("shutong-macos-arm64-") && name.ends_with(".tar.gz") {
            let entry = artifacts.entry("darwin-arm64".to_string()).or_insert(FeedArtifact {
                desktop_url: None,
                bundle_url: None,
                sha256: String::new(),
                signature: None,
            });
            entry.bundle_url = Some(asset.browser_download_url);
        } else if name.starts_with("shutong-linux-x86_64-") && name.ends_with(".tar.gz") {
            let entry = artifacts.entry("linux-x86_64".to_string()).or_insert(FeedArtifact {
                desktop_url: None,
                bundle_url: None,
                sha256: String::new(),
                signature: None,
            });
            entry.bundle_url = Some(asset.browser_download_url);
        }
    }

    let feed = ChannelFeed {
        manifest_version: 1,
        channel: if rel.prerelease {
            Channel::Beta
        } else {
            Channel::Stable
        },
        version: best_ver.to_string(),
        build_id: String::new(),
        published_at: rel.published_at.unwrap_or_default(),
        min_schema_version: schema,
        target_schema_version: schema,
        release_notes,
        artifacts,
    };

    Ok(Some(ParsedGitHubFeed {
        feed,
        release_url: rel.html_url,
        updater_manifest_url,
    }))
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
        let feed_bid = feed.build_id.trim();
        if feed_bid.is_empty() {
            return TransitionDecision {
                allowed: true,
                requires_confirmation: false,
                requires_data_rollback: false,
                kind: TransitionKind::UpToDate,
                reason: "Already running this version".to_string(),
            };
        }
        let same_build = current_build_id
            .map(|bid| bid.trim() == feed_bid)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::is_excluded_secret_name;

    const BID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn sample_feed(channel: Channel, version: &str, build_id: &str, min_s: i32, tgt_s: i32) -> ChannelFeed {
        ChannelFeed {
            manifest_version: 1,
            channel,
            version: version.to_string(),
            build_id: build_id.to_string(),
            published_at: "2026-12-20T00:00:00Z".to_string(),
            min_schema_version: min_s,
            target_schema_version: tgt_s,
            release_notes: BTreeMap::new(),
            artifacts: BTreeMap::new(),
        }
    }

    #[test]
    fn compare_semver_handles_prerelease_and_invalid() {
        assert_eq!(compare_semver("0.6.238", "0.6.237"), Some(Ordering::Greater));
        assert_eq!(compare_semver("v0.6.238-beta.10", "0.6.238-beta.2"), Some(Ordering::Greater));
        assert_eq!(compare_semver("0.6.238+build1", "0.6.238+build2"), Some(Ordering::Equal));
        assert_eq!(compare_semver("0.6.238", "0.6.238-beta.4"), Some(Ordering::Greater));
        assert_eq!(compare_semver("bad-ver", "0.6.238"), None);
    }

    #[test]
    fn channel_transition_covers_upgrade_switch_rebuild_downgrade_and_schema() {
        let up = evaluate_channel_transition(
            Channel::Stable,
            "0.6.237",
            Some(BID_A),
            12,
            &sample_feed(Channel::Stable, "0.6.238", BID_B, 12, 12),
        );
        assert!(up.allowed && !up.requires_confirmation && up.kind == TransitionKind::Upgrade);

        let sw = evaluate_channel_transition(
            Channel::Stable,
            "0.6.237",
            Some(BID_A),
            12,
            &sample_feed(Channel::Beta, "0.6.238-beta.1", BID_B, 12, 12),
        );
        assert!(sw.allowed && sw.requires_confirmation && sw.kind == TransitionKind::ChannelSwitchUpgrade);

        let same = evaluate_channel_transition(
            Channel::Stable,
            "0.6.238",
            Some(BID_A),
            12,
            &sample_feed(Channel::Stable, "0.6.238", BID_A, 12, 12),
        );
        assert!(same.allowed && same.kind == TransitionKind::UpToDate);

        let rebuild = evaluate_channel_transition(
            Channel::Stable,
            "0.6.238",
            Some(BID_A),
            12,
            &sample_feed(Channel::Stable, "0.6.238", BID_B, 12, 12),
        );
        assert!(rebuild.allowed && rebuild.kind == TransitionKind::SameVersionRebuild);

        let down = evaluate_channel_transition(
            Channel::Beta,
            "0.6.238-beta.4",
            Some(BID_A),
            13,
            &sample_feed(Channel::Stable, "0.6.237", BID_B, 12, 12),
        );
        assert!(!down.allowed && down.requires_confirmation && down.requires_data_rollback);
        assert_eq!(down.kind, TransitionKind::ControlledDowngrade);

        let incompat = evaluate_channel_transition(
            Channel::Stable,
            "0.6.237",
            Some(BID_A),
            12,
            &sample_feed(Channel::Stable, "0.7.0", BID_B, 13, 13),
        );
        assert!(!incompat.allowed && incompat.kind == TransitionKind::SchemaIncompatible);
    }

    #[test]
    fn excluded_secret_name_matches_basename_case_insensitively() {
        assert!(is_excluded_secret_name("auth.json"));
        assert!(is_excluded_secret_name("sub/CLIENT.JSON"));
        assert!(is_excluded_secret_name("nested\\.CLI_TOKEN.MIRROR"));
        assert!(is_excluded_secret_name(".cli_token"));
        assert!(is_excluded_secret_name("signing.KEY"));
        assert!(is_excluded_secret_name("tls.pem"));
        assert!(!is_excluded_secret_name("kernel.db"));
        assert!(!is_excluded_secret_name("config.json"));
    }

    #[test]
    fn bundle_manifest_roundtrip_and_tamper_detection() {
        let dir = std::env::temp_dir().join(format!("st-manifest-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for name in BIN_NAMES {
            fs::write(dir.join(name), format!("bin-{name}")).unwrap();
        }
        let mf = BundleManifest::from_dir(&dir, "0.6.238", Some(BID_A.to_string()))
            .unwrap()
            .unwrap();
        mf.write(&dir).unwrap();
        let read_back = BundleManifest::read(&dir).unwrap();
        assert_eq!(read_back.build_id.as_deref(), Some(BID_A));
        assert!(read_back.verify_dir(&dir).is_ok());
        fs::write(dir.join("st-cli"), b"tampered").unwrap();
        assert!(read_back.verify_dir(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_github_releases_filters_channels_drafts_and_maps_assets() {
        let payload = br#"[
            {
                "tag_name": "v0.6.239-beta.1",
                "draft": true,
                "prerelease": true,
                "published_at": "2026-12-21T00:00:00Z",
                "html_url": "https://github.com/AnamnesAI/shutong/releases/tag/v0.6.239-beta.1",
                "body": "Draft notes",
                "assets": []
            },
            {
                "tag_name": "not-a-semver",
                "draft": false,
                "prerelease": false,
                "assets": []
            },
            {
                "tag_name": "v0.6.238-beta.6",
                "draft": false,
                "prerelease": true,
                "published_at": "2026-12-20T18:01:37Z",
                "html_url": "https://github.com/AnamnesAI/shutong/releases/tag/v0.6.238-beta.6",
                "body": "Beta 6 notes",
                "assets": [
                    {
                        "name": "Shutong_0.6.238-beta.6_aarch64.dmg",
                        "browser_download_url": "https://example.com/Shutong_0.6.238-beta.6_aarch64.dmg"
                    },
                    {
                        "name": "shutong-macos-arm64-v0.6.238-beta.6.tar.gz",
                        "browser_download_url": "https://example.com/shutong-macos-arm64-v0.6.238-beta.6.tar.gz"
                    },
                    {
                        "name": "shutong-linux-x86_64-v0.6.238-beta.6.tar.gz",
                        "browser_download_url": "https://example.com/shutong-linux-x86_64-v0.6.238-beta.6.tar.gz"
                    },
                    {
                        "name": "latest.json",
                        "browser_download_url": "https://github.com/AnamnesAI/shutong/releases/download/v0.6.238-beta.6/latest.json"
                    }
                ]
            },
            {
                "tag_name": "v0.6.238-beta.5",
                "draft": false,
                "prerelease": true,
                "published_at": "2026-12-20T16:53:23Z",
                "html_url": "https://github.com/AnamnesAI/shutong/releases/tag/v0.6.238-beta.5",
                "body": "Beta 5 notes",
                "assets": []
            }
        ]"#;

        let stable = parse_github_releases_feed(payload, Channel::Stable, 12).unwrap();
        assert!(stable.is_none());

        let beta = parse_github_releases_feed(payload, Channel::Beta, 12)
            .unwrap()
            .expect("should pick beta.6");
        assert_eq!(beta.feed.version, "0.6.238-beta.6");
        assert_eq!(beta.feed.channel, Channel::Beta);
        assert!(beta.feed.build_id.is_empty());
        assert_eq!(
            beta.release_url.as_deref(),
            Some("https://github.com/AnamnesAI/shutong/releases/tag/v0.6.238-beta.6")
        );
        assert_eq!(beta.feed.min_schema_version, 12);
        assert_eq!(beta.feed.release_notes.get("en").map(String::as_str), Some("Beta 6 notes"));
        assert_eq!(
            beta.feed.artifacts["darwin-arm64"].desktop_url.as_deref(),
            Some("https://example.com/Shutong_0.6.238-beta.6_aarch64.dmg")
        );
        assert_eq!(
            beta.feed.artifacts["darwin-arm64"].bundle_url.as_deref(),
            Some("https://example.com/shutong-macos-arm64-v0.6.238-beta.6.tar.gz")
        );
        assert_eq!(
            beta.feed.artifacts["linux-x86_64"].bundle_url.as_deref(),
            Some("https://example.com/shutong-linux-x86_64-v0.6.238-beta.6.tar.gz")
        );
        assert_eq!(
            beta.updater_manifest_url.as_deref(),
            Some("https://github.com/AnamnesAI/shutong/releases/download/v0.6.238-beta.6/latest.json")
        );

        let no_latest = br#"[
            {
                "tag_name": "v0.6.238-beta.4",
                "draft": false,
                "prerelease": true,
                "assets": []
            }
        ]"#;
        let parsed_old = parse_github_releases_feed(no_latest, Channel::Beta, 12)
            .unwrap()
            .expect("should parse older release without latest.json");
        assert!(parsed_old.updater_manifest_url.is_none());

        let same_empty_bid = evaluate_channel_transition(
            Channel::Beta,
            "0.6.238-beta.6",
            Some(BID_A),
            12,
            &beta.feed,
        );
        assert!(same_empty_bid.allowed);
        assert_eq!(same_empty_bid.kind, TransitionKind::UpToDate);
        assert_eq!(same_empty_bid.reason, "Already running this version");
    }
}
