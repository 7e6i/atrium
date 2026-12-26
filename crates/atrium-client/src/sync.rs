use crate::config::{cache_dir, expand_tilde, ClientConfig, VolumeConfig};
use anyhow::{Context, Result};
use atrium_backend::{BackupSpec, Entry, FleetConfig, Repo, SnapshotInfo};
use atrium_crypto::{open, repo_password, seal, KEY_LEN};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const CACHE_AAD: &[u8] = b"atrium-client-tree-cache-v1";
const FINGERPRINT_VERSION: &[u8] = b"atrium-client-fingerprint-v1";

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct VolumeSyncStatus {
    pub name: String,
    pub path: String,
    pub state: String,
    pub last_sync_ms: u64,
    pub last_error: Option<String>,
    pub file_count: u64,
    pub snapshot_id: Option<String>,
    #[serde(default)]
    pub restored_count: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct CachedTree {
    pub updated_at_ms: u64,
    pub entries: Vec<Entry>,
}

/// Stateless operations shared by the CLI and the local client API. All
/// encryption and decryption happens here with the client-held data key.
#[derive(Clone, Debug)]
pub struct ClientCore {
    pub config: ClientConfig,
    pub key_id: String,
    pub key: [u8; KEY_LEN],
}

impl ClientCore {
    pub fn new(config: ClientConfig, key_id: String, key: [u8; KEY_LEN]) -> Self {
        Self {
            config,
            key_id,
            key,
        }
    }

    pub fn fleet_config(&self) -> FleetConfig {
        FleetConfig::new(
            atrium_core::repo_id(&self.config.owner),
            self.config.coordinator(),
            self.config.owner.clone(),
        )
    }

    pub fn repo_password(&self) -> String {
        repo_password(&self.key, &self.config.owner)
    }

    pub fn open_repo(&self) -> Result<Repo> {
        Repo::open_fleet(self.fleet_config(), &self.repo_password())
    }

    pub fn open_or_init_repo(&self) -> Result<Repo> {
        Repo::open_or_init_fleet(self.fleet_config(), &self.repo_password())
    }

    pub fn backup_volume(&self, volume: &VolumeConfig) -> Result<SnapshotInfo> {
        let root = ensure_volume_directory(volume)?;
        let repo = self.open_or_init_repo()?;
        let mut spec = BackupSpec::root(&root, self.config.device_id.clone());
        spec.label = format!("root:{}", volume.name);
        spec.tags = vec!["atrium-client".into(), format!("root:{}", volume.name)];
        let mut excludes = volume.ignore.clone();
        excludes.extend(volume.local_only.iter().cloned());
        spec.excludes = excludes;
        repo.backup(&spec)
    }

    pub fn sync_volume_if_changed(
        &self,
        volume: &VolumeConfig,
        previous_fingerprint: Option<&str>,
    ) -> Result<(String, Option<SnapshotInfo>, u64, u64)> {
        let root = ensure_volume_directory(volume)?;
        let restored = match self.restore_missing_volume(volume) {
            Ok(count) => count,
            Err(err) if is_storage_unavailable(&err) => 0,
            Err(err) => {
                eprintln!("warning: restore missing for {}: {err:#}", volume.path);
                0
            }
        };
        let files = collect_files(&root, &volume.ignore, &volume.local_only)?;
        let fingerprint = root_fingerprint(&files);
        let file_count = files.len() as u64;
        if previous_fingerprint == Some(fingerprint.as_str()) && restored == 0 {
            return Ok((fingerprint, None, file_count, restored));
        }
        // Avoid writing an empty first snapshot for a brand-new empty folder.
        if file_count == 0 && previous_fingerprint.is_none() {
            return Ok((fingerprint, None, 0, restored));
        }
        let snapshot = self.backup_volume(volume)?;
        Ok((fingerprint, Some(snapshot), file_count, restored))
    }

    /// Pull files that exist in the pool's newest snapshots into this volume
    /// without overwriting any local file. Returns the number restored.
    pub fn restore_missing_volume(&self, volume: &VolumeConfig) -> Result<u64> {
        let root = expand_tilde(&volume.path);
        if !root.is_dir() {
            return Ok(0);
        }
        let repo = self.open_repo()?;
        restore_missing_from_repo(
            &repo,
            &root,
            &volume.ignore,
            &volume.local_only,
            RESTORE_MISSING_LIMIT,
        )
    }

    pub fn run_retention(&self) -> Result<atrium_backend::ForgetReport> {
        let repo = self.open_repo()?;
        let policy = atrium_backend::KeepPolicy {
            last: Some(30),
            daily: Some(7),
            weekly: Some(4),
            monthly: Some(12),
            yearly: None,
        };
        repo.forget_and_prune(&policy)
    }

    pub fn snapshots(&self) -> Result<Vec<SnapshotInfo>> {
        self.open_repo()?.snapshots()
    }

    pub fn tree(&self, path: &str) -> Result<Vec<Entry>> {
        self.open_repo()?.logical_ls(path)
    }

    pub fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        self.open_repo()?.logical_read(path)
    }

    pub fn upload_file(&self, path: &str, bytes: &[u8]) -> Result<atrium_backend::UploadOutcome> {
        let normalized = atrium_backend::normalize_upload_path(path)?;
        let repo = self.open_or_init_repo()?;
        repo.upload_portal_file(&normalized, bytes)
            .map_err(|err| anyhow::anyhow!("{err}"))
    }

    pub fn snapshot_ls(&self, snapshot: &str, path: &str) -> Result<Vec<Entry>> {
        self.open_repo()?.ls_snapshot(snapshot, path)
    }

    pub fn snapshot_file(&self, snapshot: &str, path: &str) -> Result<Vec<u8>> {
        let target = if path.trim().trim_matches('/').is_empty() {
            snapshot.to_string()
        } else {
            format!("{snapshot}:{}", path.trim().trim_matches('/'))
        };
        self.open_repo()?.read(&target)
    }

    pub fn restore(&self, snapshot: &str, target: &Path) -> Result<atrium_backend::RestoreReport> {
        self.open_repo()?.restore(snapshot, target)
    }

    pub fn write_tree_cache(&self, entries: &[Entry]) -> Result<()> {
        let dir = cache_dir();
        std::fs::create_dir_all(&dir)?;
        let cached = CachedTree {
            updated_at_ms: atrium_core::now_ms(),
            entries: entries.to_vec(),
        };
        let plain = serde_json::to_vec(&cached)?;
        let sealed = seal(&self.key, &plain, CACHE_AAD)?;
        let path = dir.join("tree-cache.enc");
        std::fs::write(&path, sealed).with_context(|| format!("write {}", path.display()))?;
        Ok(())
    }

    pub fn read_tree_cache(&self) -> Result<Option<CachedTree>> {
        let path = cache_dir().join("tree-cache.enc");
        if !path.is_file() {
            return Ok(None);
        }
        let sealed = std::fs::read(&path)?;
        let plain = open(&self.key, &sealed, CACHE_AAD)?;
        let cached: CachedTree = serde_json::from_slice(&plain)?;
        Ok(Some(cached))
    }
}

/// Return the physical root for a configured volume and create it when it is
/// missing. Existing files are never touched.
pub fn ensure_volume_directory(volume: &VolumeConfig) -> Result<PathBuf> {
    let root = expand_tilde(&volume.path);
    if root.exists() {
        if !root.is_dir() {
            anyhow::bail!("{} is not a directory", root.display());
        }
        return Ok(root);
    }
    std::fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
    Ok(root)
}

/// True when an error means backups cannot currently reach storage, rather
/// than the local files being unreadable or corrupt. The client keeps showing
/// local files and simply retries when storage becomes available.
pub fn is_storage_unavailable(err: &anyhow::Error) -> bool {
    storage_unavailable_message(&format!("{err:#}"))
}

pub fn storage_unavailable_message(message: &str) -> bool {
    let text = message.to_lowercase();
    [
        "no storage node",
        "no storage volumes configured",
        "all storage volumes are full",
        "no repository config",
        "no snapshots yet",
        "could not store ",
        "not found on any node",
        "error sending request",
        "connection refused",
        "failed to connect",
        "dns error",
        "timed out",
        "no route to host",
        "connection reset",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Validate a logical relative path (inside the merged Atrium view) into a
/// safe slash-separated path. Empty string means the logical root.
pub fn normalize_logical_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Some(String::new());
    }
    if trimmed.contains('\0') || trimmed.contains('\\') || trimmed.contains(':') {
        return None;
    }
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.trim().is_empty()
        {
            return None;
        }
        parts.push(part);
    }
    Some(parts.join("/"))
}

fn mtime_ms(meta: Option<&std::fs::Metadata>) -> Option<i64> {
    meta.and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .filter(|v| *v > 0)
}

fn kind_from_file_type(file_type: &std::fs::FileType) -> &'static str {
    if file_type.is_dir() {
        "dir"
    } else if file_type.is_file() {
        "file"
    } else if file_type.is_symlink() {
        "symlink"
    } else {
        "other"
    }
}

fn entry_for_local(
    path: String,
    file_type: &std::fs::FileType,
    meta: Option<&std::fs::Metadata>,
) -> Entry {
    let kind = kind_from_file_type(file_type);
    Entry {
        path,
        kind: kind.to_string(),
        size: if kind == "file" {
            meta.map(|m| m.len()).unwrap_or(0)
        } else {
            0
        },
        mtime: None,
        mtime_ms: mtime_ms(meta),
        copies: 0,
    }
}

/// Direct children of `path` inside one local volume, filtered with the
/// volume's ignore rules. Entry paths are names relative to `path`, matching
/// the snapshot listing shape.
pub fn local_entries_direct(volume: &VolumeConfig, path: &str) -> Vec<Entry> {
    let Some(rel) = normalize_logical_path(path) else {
        return Vec::new();
    };
    let root = expand_tilde(&volume.path);
    if root.is_file() {
        if !rel.is_empty() {
            return Vec::new();
        }
        let name = root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if is_ignored_rel(&name, &volume.ignore) || is_local_only(&name, &volume.local_only) {
            return Vec::new();
        }
        let Ok(meta) = std::fs::metadata(&root) else {
            return Vec::new();
        };
        let ft = meta.file_type();
        return vec![entry_for_local(name, &ft, Some(&meta))];
    }
    let base = if rel.is_empty() {
        root
    } else {
        root.join(&rel)
    };
    let Ok(read_dir) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in read_dir.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        if name.is_empty() {
            continue;
        }
        let child_rel = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if is_ignored_rel(&child_rel, &volume.ignore)
            || is_local_only(&child_rel, &volume.local_only)
        {
            continue;
        }
        let Ok(file_type) = item.file_type() else {
            continue;
        };
        let meta = item.metadata().ok();
        out.push(entry_for_local(name, &file_type, meta.as_ref()));
    }
    out.sort_by(|a, b| {
        let a_dir = a.kind == "dir";
        let b_dir = b.kind == "dir";
        b_dir.cmp(&a_dir).then_with(|| a.path.cmp(&b.path))
    });
    out
}

/// Every unignored entry below a local volume, using paths relative to the
/// volume root (the logical Atrium root).
pub fn local_entries_recursive(volume: &VolumeConfig) -> Vec<Entry> {
    let root = expand_tilde(&volume.path);
    if root.is_file() {
        let name = root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if name.is_empty()
            || is_ignored_rel(&name, &volume.ignore)
            || is_local_only(&name, &volume.local_only)
        {
            return Vec::new();
        }
        let Ok(meta) = std::fs::metadata(&root) else {
            return Vec::new();
        };
        let ft = meta.file_type();
        return vec![entry_for_local(name, &ft, Some(&meta))];
    }
    if !root.is_dir() {
        return Vec::new();
    }
    let ignores = volume.ignore.clone();
    let local_only = volume.local_only.clone();
    let walk_root = root.clone();
    let walker = walkdir::WalkDir::new(&root)
        .into_iter()
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let rel = e.path().strip_prefix(&walk_root).unwrap_or(e.path());
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            !is_ignored_rel(&rel_str, &ignores) && !is_local_only(&rel_str, &local_only)
        });
    let mut out = Vec::new();
    for item in walker.flatten() {
        if item.depth() == 0 {
            continue;
        }
        let Ok(rel) = item.path().strip_prefix(&root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty()
            || is_ignored_rel(&rel_str, &volume.ignore)
            || is_local_only(&rel_str, &volume.local_only)
        {
            continue;
        }
        let file_type = item.file_type();
        let meta = item.metadata().ok();
        out.push(entry_for_local(rel_str, &file_type, meta.as_ref()));
    }
    out
}

/// Read a logical file from any configured local volume. Used as a fallback
/// when storage is unavailable or for local-only entries.
pub fn read_local_file(volumes: &[VolumeConfig], path: &str) -> Option<Vec<u8>> {
    let rel = normalize_logical_path(path)?;
    if rel.is_empty() {
        return None;
    }
    for volume in volumes {
        let root = expand_tilde(&volume.path);
        if root.is_file() {
            if let (Some(name), Some(meta)) = (
                root.file_name().map(|n| n.to_string_lossy().to_string()),
                std::fs::metadata(&root).ok(),
            ) {
                if name == rel && meta.is_file() {
                    if let Ok(bytes) = std::fs::read(&root) {
                        return Some(bytes);
                    }
                }
            }
            continue;
        }
        let target = root.join(&rel);
        if !target.starts_with(&root) {
            continue;
        }
        if let Ok(meta) = std::fs::metadata(&target) {
            if meta.is_file() {
                if let Ok(bytes) = std::fs::read(&target) {
                    return Some(bytes);
                }
            }
        }
    }
    None
}

const RESTORE_MISSING_LIMIT: usize = 500;

fn safe_restore_rel(path: &str) -> Option<String> {
    let path = path.trim().trim_start_matches('/').replace('\\', "/");
    if path.is_empty() || path.contains('\0') || path.contains(':') {
        return None;
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
    }
    Some(path)
}

pub fn restore_missing_from_repo(
    repo: &Repo,
    root: &Path,
    ignores: &[String],
    local_only: &[String],
    limit: usize,
) -> Result<u64> {
    if !root.is_dir() {
        return Ok(0);
    }
    let snapshots = repo.snapshots()?;
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut restored = 0u64;
    'snaps: for snap in snapshots {
        let Ok(entries) = repo.ls_snapshot_recursive(&snap.id) else {
            continue;
        };
        for entry in entries {
            if entry.kind != "file" {
                continue;
            }
            let Some(rel) = safe_restore_rel(&entry.path) else {
                continue;
            };
            if !seen.insert(rel.clone()) {
                continue;
            }
            if is_ignored_rel(&rel, ignores) || is_local_only(&rel, local_only) {
                continue;
            }
            let target = root.join(&rel);
            if target.exists() {
                continue;
            }
            if restored as usize >= limit {
                break 'snaps;
            }
            let spec = format!("{}:{}", snap.id, rel);
            let Ok(bytes) = repo.read(&spec) else {
                continue;
            };
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp = target.with_extension(format!("atrium-restore-{}", std::process::id()));
            std::fs::write(&tmp, &bytes)?;
            std::fs::rename(&tmp, &target)?;
            restored += 1;
        }
    }
    Ok(restored)
}

/// Collect all unignored files under `root` for change fingerprinting.
pub fn collect_files(
    root: &Path,
    ignores: &[String],
    local_only: &[String],
) -> Result<Vec<(PathBuf, String)>> {
    let mut files = Vec::new();
    if root.is_file() {
        let name = root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if !is_ignored_rel(&name, ignores) && !is_local_only(&name, local_only) {
            files.push((root.to_path_buf(), name));
        }
        return Ok(files);
    }
    if !root.is_dir() {
        return Ok(files);
    }
    let ignore_patterns = ignores.to_vec();
    let local_patterns = local_only.to_vec();
    let walker = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let rel = e.path().strip_prefix(root).unwrap_or(e.path());
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            !is_ignored_rel(&rel_str, &ignore_patterns)
                && !is_local_only(&rel_str, &local_patterns)
        });
    for item in walker.flatten() {
        if item.depth() == 0 || !item.file_type().is_file() {
            continue;
        }
        let Ok(rel) = item.path().strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if is_ignored_rel(&rel_str, ignores) || is_local_only(&rel_str, local_only) {
            continue;
        }
        files.push((item.path().to_path_buf(), rel_str));
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(files)
}

pub fn root_fingerprint(files: &[(PathBuf, String)]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(FINGERPRINT_VERSION);
    for (abs, rel) in files {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        if let Ok(meta) = std::fs::metadata(abs) {
            hasher.update(meta.len().to_le_bytes());
            if let Ok(modified) = meta.modified() {
                if let Ok(age) = modified.duration_since(std::time::UNIX_EPOCH) {
                    hasher.update(age.as_millis().to_le_bytes());
                }
            }
        }
    }
    hex::encode(hasher.finalize())
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    fn go(p: &[char], t: &[char]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        if p[0] == '*' && p.get(1) == Some(&'*') {
            let rest = &p[2..];
            if rest.first() == Some(&'/') {
                let rest = &rest[1..];
                if go(rest, t) {
                    return true;
                }
                for (i, c) in t.iter().enumerate() {
                    if *c == '/' && go(rest, &t[i + 1..]) {
                        return true;
                    }
                }
                return false;
            }
            for i in 0..=t.len() {
                if go(rest, &t[i..]) {
                    return true;
                }
            }
            return false;
        }
        match p[0] {
            '*' => {
                for i in 0..=t.len() {
                    if i > 0 && t[i - 1] == '/' {
                        break;
                    }
                    if go(&p[1..], &t[i..]) {
                        return true;
                    }
                }
                false
            }
            '?' => !t.is_empty() && t[0] != '/' && go(&p[1..], &t[1..]),
            c => !t.is_empty() && t[0] == c && go(&p[1..], &t[1..]),
        }
    }
    go(&p, &t)
}

fn matches_path_pattern(pat: &str, rel: &str) -> bool {
    if glob_match(pat, rel) || glob_match(&format!("**/{pat}"), rel) {
        return true;
    }
    let mut prefix = String::new();
    for part in rel.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        if glob_match(pat, &prefix) || glob_match(&format!("**/{pat}"), &prefix) {
            return true;
        }
    }
    false
}

pub fn is_ignored_rel(rel: &str, patterns: &[String]) -> bool {
    let rel = rel.trim_start_matches('/').replace('\\', "/");
    let parts: Vec<&str> = rel.split('/').collect();
    patterns.iter().any(|raw| {
        let pat = raw.trim().trim_end_matches('/').replace('\\', "/");
        if pat.is_empty() {
            return false;
        }
        if pat.contains('/') {
            matches_path_pattern(&pat, &rel)
        } else {
            parts.iter().any(|part| glob_match(&pat, part))
        }
    })
}

pub fn is_local_only(rel: &str, local_only: &[String]) -> bool {
    local_only.iter().any(|prefix| {
        let prefix = prefix.trim().trim_matches('/');
        !prefix.is_empty() && (rel == prefix || rel.starts_with(&format!("{prefix}/")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_missing_pulls_files_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        std::fs::create_dir_all(source.join("docs")).unwrap();
        std::fs::write(source.join("docs/notes.txt"), b"from pool").unwrap();
        std::fs::write(source.join("readme.txt"), b"root").unwrap();
        let repo = Repo::init(tmp.path().join("repo"), "pw").unwrap();
        let mut spec = BackupSpec::root(&source, "test");
        spec.label = "root:Atrium".into();
        repo.backup(&spec).unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir_all(target.join("docs")).unwrap();
        std::fs::write(target.join("docs/notes.txt"), b"local edit").unwrap();
        let restored = restore_missing_from_repo(&repo, &target, &[], &[], 100).unwrap();
        assert_eq!(restored, 1);
        assert_eq!(std::fs::read_to_string(target.join("readme.txt")).unwrap(), "root");
        assert_eq!(
            std::fs::read_to_string(target.join("docs/notes.txt")).unwrap(),
            "local edit"
        );
        assert_eq!(restore_missing_from_repo(&repo, &target, &[], &[], 100).unwrap(), 0);
    }

    #[test]
    fn local_scan_lists_files_and_respects_ignores() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Atrium");
        std::fs::create_dir_all(root.join("Docs")).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::write(root.join("Docs/plan.md"), b"plan").unwrap();
        std::fs::write(root.join("debug.log"), b"log").unwrap();
        std::fs::write(root.join("node_modules/pkg.js"), b"js").unwrap();

        let volume = VolumeConfig::new(&root.to_string_lossy());
        let all = local_entries_recursive(&volume);
        let paths: Vec<&str> = all.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"Docs"), "{paths:?}");
        assert!(paths.contains(&"Docs/plan.md"), "{paths:?}");
        assert!(paths.contains(&"empty"), "{paths:?}");
        assert!(!paths.contains(&"debug.log"), "{paths:?}");
        assert!(!paths.iter().any(|p| p.contains("node_modules")), "{paths:?}");

        let top = local_entries_direct(&volume, "");
        let top_paths: Vec<&str> = top.iter().map(|e| e.path.as_str()).collect();
        assert!(top_paths.contains(&"Docs"), "{top_paths:?}");
        assert!(!top_paths.contains(&"Docs/plan.md"), "{top_paths:?}");
        let docs = local_entries_direct(&volume, "Docs");
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].path, "plan.md");
        assert_eq!(
            read_local_file(&[volume.clone()], "Docs/plan.md").unwrap(),
            b"plan"
        );
        assert!(read_local_file(&[volume], "../outside").is_none());
    }

    #[test]
    fn ensure_volume_directory_creates_missing_root_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("NewAtrium");
        let volume = VolumeConfig::new(&root.to_string_lossy());
        let ensured = ensure_volume_directory(&volume).unwrap();
        assert_eq!(ensured, root);
        assert!(root.is_dir());
        std::fs::write(root.join("keep.txt"), b"keep").unwrap();
        ensure_volume_directory(&volume).unwrap();
        assert_eq!(std::fs::read(root.join("keep.txt")).unwrap(), b"keep");

        let file = tmp.path().join("not-a-folder");
        std::fs::write(&file, b"x").unwrap();
        let file_volume = VolumeConfig::new(&file.to_string_lossy());
        assert!(ensure_volume_directory(&file_volume).is_err());
    }

    #[test]
    fn ignore_and_fingerprint_work() {
        let pats = vec!["*.log".to_string(), "node_modules".to_string()];
        assert!(is_ignored_rel("a/b.log", &pats));
        assert!(is_ignored_rel("node_modules/x.js", &pats));
        assert!(!is_ignored_rel("docs/a.txt", &pats));
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let files = collect_files(tmp.path(), &[], &[]).unwrap();
        let a = root_fingerprint(&files);
        std::fs::write(&file, "two!").unwrap();
        let files = collect_files(tmp.path(), &[], &[]).unwrap();
        assert_ne!(a, root_fingerprint(&files));
    }
}
