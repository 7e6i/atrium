//! Atrium's storage engine.
//!
//! This crate is the **only** place that talks to `rustic_core`. Everything
//! else in Atrium sees the small, boring API defined here: snapshot, list,
//! read, restore, forget, prune. Two reasons for the hard boundary:
//!
//! 1. `rustic_core` is pre-1.0 and changes shape between minor releases. The
//!    pinned version is an implementation detail; an upgrade is a diff in one
//!    file.
//! 2. Atrium does not use rustic's filesystem backends in production. The
//!    `fleet` module implements the repository backend on top of storage nodes,
//!    and `rustic_core` never learns about that.
//!
//! The repository format is restic's, so `restic`/`rustic` binaries can always
//! open an Atrium repository as an escape hatch.

pub mod fleet;

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use rustic_backend::BackendOptions;
use rustic_core::{
    BackupOptions, Credentials, ForgetGroups, Grouped, IndexedFullStatus, KeepOptions, LsOptions,
    PathList, PruneOptions, Repository, RepositoryBackends, RepositoryOptions, RestoreOptions,
    SnapshotGroupCriterion, SnapshotOptions, StringList, WriteBackend,
};

pub use fleet::{FleetBackend, FleetConfig};

/// One snapshot in a repository, in a shape the rest of Atrium can serialise.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SnapshotInfo {
    pub id: String,
    /// RFC 3339 timestamp.
    pub time: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    /// Total files in the snapshot (not just changed ones).
    #[serde(default)]
    pub files: u64,
    /// Total plaintext bytes in the snapshot.
    #[serde(default)]
    pub bytes: u64,
    /// Bytes this snapshot actually added to the repository (deduplicated).
    #[serde(default)]
    pub added_bytes: u64,
}

/// One entry inside a snapshot.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    /// Path relative to the node that was listed.
    pub path: String,
    /// `file`, `dir`, `symlink` or `other`.
    pub kind: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime: Option<String>,
    /// Modification time as Unix milliseconds, when the snapshot recorded one.
    #[serde(default)]
    pub mtime_ms: Option<i64>,
    /// How many storage nodes hold this entry's data (the minimum across its
    /// packs). `0` means the count could not be determined.
    #[serde(default)]
    pub copies: u32,
}

/// What a restore actually wrote.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RestoreReport {
    pub files: u64,
    pub bytes: u64,
}

/// What a forget + prune actually removed.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ForgetReport {
    pub removed: Vec<String>,
}

/// Snapshot host/label used for files uploaded from the portal. All portal
/// uploads live in one accumulating root so the newest portal snapshot keeps
/// earlier cloud-only files visible.
pub const PORTAL_HOST: &str = "atrium-portal";
pub const PORTAL_LABEL: &str = "portal";

/// Result of storing one uploaded file in the owner's repository.
#[derive(Debug, Clone)]
pub struct UploadOutcome {
    pub snapshot: SnapshotInfo,
    /// True when an existing file at the same path was replaced.
    pub replaced: bool,
}

#[derive(Debug)]
pub enum UploadError {
    InvalidPath(String),
    Conflict(String),
    Other(anyhow::Error),
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UploadError::InvalidPath(message) | UploadError::Conflict(message) => {
                f.write_str(message)
            }
            UploadError::Other(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for UploadError {}

/// Validate a relative upload path such as `documents/notes.txt`.
///
/// Uploads are written below a temporary staging directory, so the path is
/// rejected unless every segment is a plain, non-empty filename: no absolute
/// paths, drive prefixes, backslashes, `.`, `..`, control characters or
/// trailing slash.
pub fn normalize_upload_path(raw: &str) -> Result<String> {
    let path = raw.trim();
    if path.is_empty() {
        bail!("Choose a file name to upload.");
    }
    if path.len() > 4096 {
        bail!("Upload path is too long.");
    }
    if path.chars().any(char::is_control) {
        bail!("Upload path contains invalid control characters.");
    }
    if path.starts_with('/') || path.starts_with('\\') {
        bail!("Upload path must be relative to your Atrium.");
    }
    if path.contains('\\') {
        bail!("Use '/' as the folder separator in upload paths.");
    }
    if path.contains(':') {
        bail!("Upload paths must not contain ':'.");
    }
    if path.ends_with('/') {
        bail!("Upload path must name a file, not a folder.");
    }
    let mut segments = Vec::new();
    for segment in path.split('/') {
        if segment.is_empty() {
            bail!("Upload path contains an empty folder name.");
        }
        if segment == "." || segment == ".." {
            bail!("Upload path must not contain '.' or '..'.");
        }
        if segment.trim().is_empty() {
            bail!("Upload path contains an empty name.");
        }
        if segment.len() > 255 {
            bail!("A file or folder name is too long.");
        }
        segments.push(segment);
    }
    Ok(segments.join("/"))
}

/// What to snapshot. Deliberately plain data so callers can build it from HTTP
/// requests or node state without touching rustic types.
#[derive(Debug, Clone)]
pub struct BackupSpec {
    /// Physical directory to read.
    pub source: PathBuf,
    /// Path this backup appears under inside the snapshot. Use `/` for an
    /// Atrium root so logical names never leak node paths.
    pub as_path: String,
    pub host: String,
    pub label: String,
    pub tags: Vec<String>,
    pub description: Option<String>,
    /// Glob patterns to skip (residency `local`, cache dirs, …).
    pub excludes: Vec<String>,
}

impl BackupSpec {
    pub fn root(source: impl Into<PathBuf>, host: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            as_path: "/".into(),
            host: host.into(),
            label: String::new(),
            tags: Vec::new(),
            description: None,
            excludes: Vec::new(),
        }
    }
}

/// Retention policy. Mirrors the small subset of `restic forget` Atrium uses.
#[derive(Debug, Clone, Default)]
pub struct KeepPolicy {
    pub last: Option<usize>,
    pub daily: Option<usize>,
    pub weekly: Option<usize>,
    pub monthly: Option<usize>,
    pub yearly: Option<usize>,
}

impl KeepPolicy {
    fn to_keep_options(&self) -> KeepOptions {
        let mut keep = KeepOptions::default();
        if let Some(n) = self.last {
            keep = keep.keep_last(n as i32);
        }
        if let Some(n) = self.daily {
            keep = keep.keep_daily(n as i32);
        }
        if let Some(n) = self.weekly {
            keep = keep.keep_weekly(n as i32);
        }
        if let Some(n) = self.monthly {
            keep = keep.keep_monthly(n as i32);
        }
        if let Some(n) = self.yearly {
            keep = keep.keep_yearly(n as i32);
        }
        keep
    }
}

/// An open repository.
///
/// Opening decrypts and loads the index, so hold one per user/session rather
/// than reopening for every request. `rustic_core` does not merge blobs written
/// by a backup into the index it already has in memory, so `Repo` refreshes the
/// handle after every write. Without that, a second backup in the same process
/// would store the same blobs again instead of deduplicating.
#[derive(Clone)]
struct CachedEntry {
    entry: Entry,
    /// Pack ids holding this entry's data (or its parent tree for entries
    /// without their own blobs). Kept separately so copy counts can be
    /// recomputed when replication changes without re-reading the tree.
    packs: Vec<String>,
}

pub struct Repo {
    password: String,
    backends: RepositoryBackends,
    fleet: Option<Arc<FleetBackend>>,
    repo: RwLock<Repository<IndexedFullStatus>>,
    /// Snapshot tree objects are content-addressed, so a directory listing
    /// taken from a specific snapshot id can never go stale. Keyed by
    /// `(snapshot_id, path)`; bounded and cleared when a handle refreshes.
    ls_cache: Mutex<HashMap<(String, String), Vec<CachedEntry>>>,
    /// Per-pack copy counts from the coordinator, refreshed every few seconds.
    copy_cache: Mutex<Option<(Instant, Arc<HashMap<String, u32>>)>>,
    /// Cached failures per `(snapshot_id, path)` so missing folders are not
    /// re-fetched over the fleet backend on every portal poll.
    ls_miss_cache: Mutex<HashMap<(String, String), (Instant, String)>>,
    /// Snapshot metadata is small but listing it touches every storage node.
    /// A short-lived cache keeps directory browsing cheap while still
    /// discovering new backups within a few seconds.
    snapshot_cache: Mutex<Option<(Instant, Vec<SnapshotInfo>)>>,
    /// Serializes portal uploads on this handle so two concurrent requests
    /// cannot both restore the previous portal snapshot and overwrite each
    /// other's new snapshot.
    upload_lock: Mutex<()>,
}

impl std::fmt::Debug for Repo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repo").finish()
    }
}

impl Repo {
    fn from_backends(
        password: &str,
        backends: RepositoryBackends,
        fleet: Option<Arc<FleetBackend>>,
        repo: Repository<IndexedFullStatus>,
    ) -> Self {
        Self {
            password: password.to_string(),
            backends,
            fleet,
            repo: RwLock::new(repo),
            ls_cache: Mutex::new(HashMap::new()),
            ls_miss_cache: Mutex::new(HashMap::new()),
            copy_cache: Mutex::new(None),
            snapshot_cache: Mutex::new(None),
            upload_lock: Mutex::new(()),
        }
    }

    /// Create a repository on a local directory (tests and local-only use).
    pub fn init(path: impl Into<PathBuf>, password: &str) -> Result<Self> {
        let path = path.into();
        std::fs::create_dir_all(&path)
            .with_context(|| format!("creating repository dir {}", path.display()))?;
        let backends = local_backends(&path)?;
        let repo = Repository::new(&options(), &backends)?
            .init(
                &Credentials::password(password),
                &Default::default(),
                &Default::default(),
            )?
            .to_indexed()?;
        Ok(Self::from_backends(password, backends, None, repo))
    }

    /// Open a repository on a local directory.
    pub fn open(path: impl Into<PathBuf>, password: &str) -> Result<Self> {
        let path = path.into();
        let backends = local_backends(&path)?;
        let repo = open_indexed(&backends, password)?;
        Ok(Self::from_backends(password, backends, None, repo))
    }

    /// Create a repository spread across storage nodes.
    pub fn init_fleet(config: FleetConfig, password: &str) -> Result<Self> {
        let backend = Arc::new(FleetBackend::new(config));
        backend.create()?;
        let backends = RepositoryBackends::new(backend.clone(), None);
        let repo = Repository::new(&options(), &backends)?
            .init(
                &Credentials::password(password),
                &Default::default(),
                &Default::default(),
            )?
            .to_indexed()?;
        Ok(Self::from_backends(password, backends, Some(backend), repo))
    }

    /// Open a repository spread across storage nodes.
    pub fn open_fleet(config: FleetConfig, password: &str) -> Result<Self> {
        let backend = Arc::new(FleetBackend::new(config));
        let backends = RepositoryBackends::new(backend.clone(), None);
        let repo = open_indexed(&backends, password)?;
        Ok(Self::from_backends(password, backends, Some(backend), repo))
    }

    /// Discard a stale fleet repository (wrong/old encryption key) and create
    /// a fresh empty one under the current password. Only call this when the
    /// old password is known to be unusable; normal open errors must not wipe
    /// data.
    pub fn reset_fleet(config: FleetConfig, password: &str) -> Result<Self> {
        let backend = Arc::new(FleetBackend::new(config));
        backend
            .purge_repository()
            .map_err(|err| anyhow::anyhow!("clear stale repository: {err}"))?;
        backend.create()?;
        let backends = RepositoryBackends::new(backend.clone(), None);
        let repo = Repository::new(&options(), &backends)?
            .init(
                &Credentials::password(password),
                &Default::default(),
                &Default::default(),
            )?
            .to_indexed()?;
        Ok(Self::from_backends(password, backends, Some(backend), repo))
    }

    /// Open a fleet repo; create it if absent; reset it only when it is
    /// unreadable with this key (for example after the account's data key was
    /// replaced in an alpha reinstall). This keeps backups working without
    /// silently discarding data on transient transport errors.
    pub fn open_or_init_fleet(config: FleetConfig, password: &str) -> Result<Self> {
        match Self::open_fleet(config.clone(), password) {
            Ok(repo) => Ok(repo),
            Err(err) if is_wrong_password_error(&err) => {
                log::warn!(
                    "repository {} is encrypted with an old key; resetting it",
                    config.repo
                );
                Self::reset_fleet(config, password)
            }
            Err(_) => match Self::init_fleet(config.clone(), password) {
                Ok(repo) => Ok(repo),
                Err(init_err) => match Self::open_fleet(config.clone(), password) {
                    Ok(repo) => Ok(repo),
                    Err(err) if is_wrong_password_error(&err) => {
                        log::warn!(
                            "repository {} is encrypted with an old key; resetting it",
                            config.repo
                        );
                        Self::reset_fleet(config, password)
                    }
                    Err(_) => Err(init_err),
                },
            },
        }
    }

    pub fn backend(&self) -> Option<Arc<FleetBackend>> {
        self.fleet.clone()
    }

    fn reader(&self) -> std::sync::RwLockReadGuard<'_, Repository<IndexedFullStatus>> {
        self.repo.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Re-read the index after a write so subsequent operations see new blobs.
    fn refresh(&self) -> Result<()> {
        let fresh = open_indexed(&self.backends, &self.password)?;
        *self.repo.write().unwrap_or_else(|e| e.into_inner()) = fresh;
        self.ls_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.ls_miss_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self
            .copy_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .snapshot_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }

    /// Snapshot a directory. Returns the new snapshot.
    pub fn backup(&self, spec: &BackupSpec) -> Result<SnapshotInfo> {
        let mut opts = BackupOptions::default().as_path(PathBuf::from(&spec.as_path));
        // rustic hands these globs to `ignore::OverrideBuilder`, where a plain
        // pattern is an *include* whitelist: the first pattern would exclude
        // every file that does not match it. Prefixing `!` makes them real
        // exclusions, which is what an ignore list means.
        opts.excludes.globs = spec
            .excludes
            .iter()
            .map(|pattern| {
                let pattern = pattern.trim().trim_end_matches('/');
                format!("!{pattern}")
            })
            .collect();

        let source = PathList::from_string(&spec.source.to_string_lossy())?.sanitize()?;
        let snapshot_options = self.snapshot_options(spec)?;
        let snap = self.reader().backup(&opts, &source, snapshot_options)?;
        let info = snapshot_info(&snap);
        self.refresh()?;
        Ok(info)
    }

    /// Store one portal-uploaded file as cloud-only content in the owner's
    /// repository.
    ///
    /// Restic snapshots are complete trees, so the upload is staged in a
    /// temporary directory: the previous portal snapshot (if any) is restored
    /// into it, the new file is overlaid, and the result is backed up under
    /// host [`PORTAL_HOST`] / label [`PORTAL_LABEL`]. An existing file at the
    /// same path is replaced (the new snapshot is newer); an existing folder,
    /// or a parent that is a file, is a conflict. Nothing is written unencrypted
    /// to storage: `backup` encrypts through the repository key as usual.
    pub fn upload_portal_file(
        &self,
        raw_path: &str,
        bytes: &[u8],
    ) -> std::result::Result<UploadOutcome, UploadError> {
        let path = normalize_upload_path(raw_path)
            .map_err(|err| UploadError::InvalidPath(format!("{err:#}")))?;
        let parts: Vec<&str> = path.split('/').collect();

        // Hold the write lock across restore/overlay/backup so a concurrent
        // upload cannot interleave and lose files.
        let _guard = self.upload_lock.lock().unwrap_or_else(|e| e.into_inner());

        // Reject paths that collide with a folder or a file-parent anywhere in
        // the logical tree, not just in the portal snapshot.
        let mut replaced = false;
        let mut prefix = String::new();
        for (index, part) in parts.iter().enumerate() {
            let is_leaf = index + 1 == parts.len();
            if let Ok(entries) = self.logical_ls(&prefix) {
                if let Some(existing) = entries.into_iter().find(|entry| entry.path == *part) {
                    if !is_leaf && existing.kind != "dir" {
                        let parent = if prefix.is_empty() {
                            (*part).to_string()
                        } else {
                            format!("{prefix}/{part}")
                        };
                        return Err(UploadError::Conflict(format!(
                            "{parent} is a file, not a folder."
                        )));
                    }
                    if is_leaf {
                        if existing.kind == "dir" {
                            return Err(UploadError::Conflict(format!(
                                "A folder already exists at {path}."
                            )));
                        }
                        replaced = true;
                    }
                }
            }
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
        }

        let tmp = tempfile::tempdir().map_err(|err| {
            UploadError::Other(anyhow::Error::new(err).context("creating upload staging directory"))
        })?;
        let staging = tmp.path();

        if let Some(previous) = self
            .snapshots()
            .map_err(UploadError::Other)?
            .into_iter()
            .find(|snap| snap.host == PORTAL_HOST && snap.label == PORTAL_LABEL)
        {
            self.restore(&previous.id, staging)
                .with_context(|| format!("restoring previous portal snapshot {}", previous.id))
                .map_err(UploadError::Other)?;
        }

        let mut dest = staging.to_path_buf();
        for part in &parts {
            dest.push(part);
        }
        if let Ok(meta) = std::fs::symlink_metadata(&dest) {
            if meta.is_dir() {
                return Err(UploadError::Conflict(format!(
                    "A folder already exists at {path}."
                )));
            }
            std::fs::remove_file(&dest)
                .with_context(|| format!("replacing {}", dest.display()))
                .map_err(UploadError::Other)?;
            replaced = true;
        }
        if let Some(parent) = dest.parent() {
            if let Ok(meta) = std::fs::symlink_metadata(parent) {
                if !meta.is_dir() {
                    return Err(UploadError::Conflict(format!(
                        "The parent folder for {path} is a file."
                    )));
                }
            }
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))
                .map_err(UploadError::Other)?;
        }
        std::fs::write(&dest, bytes)
            .with_context(|| format!("writing staged upload {}", dest.display()))
            .map_err(UploadError::Other)?;

        let mut spec = BackupSpec::root(staging, PORTAL_HOST);
        spec.label = PORTAL_LABEL.into();
        spec.tags = vec!["atrium".into(), "portal".into()];
        spec.description = Some("Files uploaded from the Atrium portal".into());
        let snapshot = self.backup(&spec).map_err(UploadError::Other)?;
        Ok(UploadOutcome { snapshot, replaced })
    }

    fn snapshot_options(&self, spec: &BackupSpec) -> Result<rustic_core::repofile::SnapshotFile> {
        let mut opts = SnapshotOptions::default();
        opts.host = Some(spec.host.clone());
        opts.label = Some(spec.label.clone());
        opts.description.clone_from(&spec.description);
        for tag in &spec.tags {
            opts.tags.push(StringList::from_str(tag)?);
        }
        Ok(opts.to_snapshot()?)
    }

    /// All snapshots, newest first. Held briefly so browsing a folder does
    /// not re-read every snapshot object from the storage nodes each click.
    pub fn snapshots(&self) -> Result<Vec<SnapshotInfo>> {
        if let Some((at, list)) = &*self
            .snapshot_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            if at.elapsed() < Duration::from_secs(15) {
                return Ok(list.clone());
            }
        }
        // Sort by the actual instant, not the local-time string: two nodes in
        // different time zones would otherwise order by their wall clocks and
        // "latest" could pick an older snapshot.
        let mut files = self.reader().get_all_snapshots()?;
        files.sort_by(|a, b| b.time.timestamp().cmp(&a.time.timestamp()));
        let list: Vec<SnapshotInfo> = files.iter().map(snapshot_info).collect();
        *self
            .snapshot_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), list.clone()));
        Ok(list)
    }

    /// One snapshot per (host, label) — the newest one — so the same node's
    /// older snapshots do not take part in the logical view.
    fn newest_per_root(&self) -> Result<Vec<SnapshotInfo>> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for snap in self.snapshots()? {
            let key = format!("{}|{}", snap.host, snap.label);
            if seen.insert(key) {
                out.push(snap);
            }
        }
        Ok(out)
    }

    fn snapshot_target(snapshot: &str, path: &str) -> String {
        let path = path.trim().trim_matches('/');
        if path.is_empty() {
            snapshot.to_string()
        } else {
            format!("{snapshot}:{path}")
        }
    }

    /// Logical Atrium: merge the newest snapshot of every node/root at `path`.
    /// A newer snapshot from one node (for example an empty root) must not hide
    /// files that still exist on another node.
    pub fn logical_ls(&self, path: &str) -> Result<Vec<Entry>> {
        let mut merged: std::collections::BTreeMap<String, Entry> = std::collections::BTreeMap::new();
        let mut any = false;
        for snap in self.newest_per_root()? {
            let Ok(listing) = self.ls_snapshot(&snap.id, path) else {
                continue;
            };
            any = true;
            for entry in listing {
                if entry.path.contains(['/', '\\']) {
                    continue;
                }
                match merged.get(&entry.path) {
                    Some(existing) if existing.kind == "dir" || entry.kind != "dir" => {}
                    _ => {
                        merged.insert(entry.path.clone(), entry);
                    }
                }
            }
        }
        if !any {
            return Err(anyhow::anyhow!("no snapshots yet"));
        }
        let mut entries: Vec<Entry> = merged.into_values().collect();
        entries.sort_by(|a, b| {
            let a_dir = a.kind == "dir";
            let b_dir = b.kind == "dir";
            b_dir.cmp(&a_dir).then_with(|| a.path.cmp(&b.path))
        });
        Ok(entries)
    }

    /// Read a file from the logical Atrium (newest snapshot that has it).
    pub fn logical_read(&self, path: &str) -> Result<Vec<u8>> {
        let mut last_err = None;
        for snap in self.newest_per_root()? {
            let target = Self::snapshot_target(&snap.id, path);
            match self.read(&target) {
                Ok(bytes) => return Ok(bytes),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no snapshots yet")))
    }

    /// List a snapshot recursively, or one path inside it: `"latest"`,
    /// `"<id>"`, `"latest:docs"`. Used by restore, which needs every
    /// descendant.
    pub fn ls(&self, snapshot: &str) -> Result<Vec<Entry>> {
        self.ls_impl(snapshot, true, false)
    }

    /// List one folder: only its direct children, never the subtree. What
    /// the browser needs; a recursive listing of a large folder is expensive
    /// and the UI throws the descendants away anyway.
    pub fn ls_direct(&self, snapshot: &str) -> Result<Vec<Entry>> {
        let (snap_ref, _) = snapshot.split_once(':').unwrap_or((snapshot, ""));
        self.ls_impl(snapshot, false, snap_ref != "latest")
    }

    /// List one folder of a specific snapshot id, reusing the per-snapshot
    /// tree cache in `ls_cache`.
    pub fn ls_snapshot(&self, snapshot_id: &str, path: &str) -> Result<Vec<Entry>> {
        let target = Self::snapshot_target(snapshot_id, path);
        self.ls_impl(&target, false, true)
    }

    /// List every entry below the root of a specific snapshot id. Used by the
    /// whole-tree explorer endpoint; immutable snapshot trees are cached just
    /// like direct listings.
    pub fn ls_snapshot_recursive(&self, snapshot_id: &str) -> Result<Vec<Entry>> {
        self.ls_impl(snapshot_id, true, true)
    }

    fn data_copy_counts(&self) -> Option<Arc<HashMap<String, u32>>> {
        let fleet = self.fleet.as_ref()?;
        {
            let cache = self.copy_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, counts)) = &*cache {
                if at.elapsed() < Duration::from_secs(30) {
                    return Some(Arc::clone(counts));
                }
            }
        }
        let counts = Arc::new(fleet.pack_copy_counts().ok()?);
        *self.copy_cache.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), Arc::clone(&counts)));
        Some(counts)
    }

    fn with_copies(entry: &CachedEntry, counts: Option<&HashMap<String, u32>>) -> Entry {
        let mut out = entry.entry.clone();
        out.copies = match counts {
            None => 0,
            Some(_) if entry.packs.is_empty() => 0,
            Some(counts) => entry
                .packs
                .iter()
                .map(|pack| counts.get(pack).copied().unwrap_or(1))
                .min()
                .unwrap_or(0),
        };
        out
    }

    fn ls_impl(&self, snapshot: &str, recursive: bool, cacheable: bool) -> Result<Vec<Entry>> {
        let mut key = snapshot
            .split_once(':')
            .map(|(snap, path)| (snap.trim().to_string(), path.trim_matches('/').to_string()))
            .unwrap_or_else(|| (snapshot.trim().to_string(), String::new()));
        // A recursive root listing and a direct root listing share the same
        // snapshot id and path; keep their cache keys apart.
        if recursive && cacheable {
            key.1.push_str("\u{0}recursive");
        }
        if cacheable {
            if let Some(hit) = self
                .ls_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
            {
                let counts = self.data_copy_counts();
                return Ok(hit
                    .iter()
                    .map(|entry| Self::with_copies(entry, counts.as_deref()))
                    .collect());
            }
            if let Some((at, message)) = self
                .ls_miss_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
            {
                // Snapshot trees are immutable: a missing path stays missing
                // for this snapshot id until the cache is cleared/evicted.
                if at.elapsed() < Duration::from_secs(3600) {
                    anyhow::bail!("{message}");
                }
            }
        }
        let result = (|| -> Result<Vec<CachedEntry>> {
            let repo = self.reader();
            let node = repo.node_from_snapshot_path(snapshot, |_| true)?;
            let parent_pack: Option<String> = node.subtree.as_ref().and_then(|tree| {
                repo.get_index_entry(tree)
                    .ok()
                    .map(|entry| entry.pack.to_hex().as_str().to_string())
            });
            let mut opts = LsOptions::default();
            opts.recursive = recursive;
            let mut cached_entries = Vec::new();
            for item in repo.ls(&node, &opts)? {
                let (path, child) = item?;
                let mut packs: Vec<String> = Vec::new();
                if let Some(tree) = &child.subtree {
                    if let Ok(entry) = repo.get_index_entry(tree) {
                        packs.push(entry.pack.to_hex().as_str().to_string());
                    }
                }
                if let Some(content) = &child.content {
                    for chunk in content {
                        if let Ok(entry) = repo.get_index_entry(chunk) {
                            packs.push(entry.pack.to_hex().as_str().to_string());
                        }
                    }
                }
                if packs.is_empty() {
                    if let Some(parent) = &parent_pack {
                        packs.push(parent.clone());
                    }
                }
                cached_entries.push(CachedEntry {
                    entry: Entry {
                        path: path.to_string_lossy().into_owned(),
                        kind: node_kind(&child.node_type),
                        size: child.meta.size,
                        mtime: child.meta.mtime.map(|t| t.to_string()),
                        mtime_ms: child.meta.mtime.map(|t| t.as_millisecond()),
                        copies: 0,
                    },
                    packs,
                });
            }
            Ok(cached_entries)
        })();
        let cached_entries = match result {
            Ok(entries) => entries,
            Err(err) => {
                if cacheable {
                    let mut misses = self
                        .ls_miss_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if misses.len() >= 4096 {
                        misses.clear();
                    }
                    misses.insert(key, (Instant::now(), format!("{err:#}")));
                }
                return Err(err);
            }
        };
        if cacheable {
            let mut cache = self.ls_cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= 4096 {
                cache.clear();
            }
            cache.insert(key, cached_entries.clone());
        }
        let counts = self.data_copy_counts();
        Ok(cached_entries
            .iter()
            .map(|entry| Self::with_copies(entry, counts.as_deref()))
            .collect())
    }

    /// Read one file out of a snapshot: `"latest"`, `"latest:docs/notes.txt"`.
    pub fn read(&self, snapshot_path: &str) -> Result<Vec<u8>> {
        let repo = self.reader();
        let node = repo.node_from_snapshot_path(snapshot_path, |_| true)?;
        if node.is_dir() {
            anyhow::bail!("{snapshot_path} is a directory");
        }
        let mut out = Vec::new();
        repo.dump(&node, &mut out)?;
        Ok(out)
    }

    /// Restore `snapshot[:path]` into `target`.
    ///
    /// If the node is a directory, `target` is a directory and is created. If
    /// it is a file, `target` is the output file path.
    pub fn restore(&self, snapshot: &str, target: &Path) -> Result<RestoreReport> {
        let repo = self.reader();
        let node = repo.node_from_snapshot_path(snapshot, |_| true)?;
        let ls = repo.ls(&node, &LsOptions::default())?;
        let target = target.to_string_lossy().into_owned();
        let dest = rustic_core::LocalDestination::new(&target, true, !node.is_dir())?;
        let opts = RestoreOptions::default();
        let plan = repo.prepare_restore(&opts, ls.clone(), &dest, false)?;
        let report = RestoreReport {
            files: plan.stats.files.restore,
            bytes: plan.restore_size,
        };
        repo.restore(plan, &opts, ls, &dest)?;
        Ok(report)
    }

    /// Apply retention, then reclaim space.
    ///
    /// On a fleet repository this takes the coordinator's prune lease first, so
    /// two processes cannot rewrite the repository at once.
    pub fn forget_and_prune(&self, keep: &KeepPolicy) -> Result<ForgetReport> {
        let holder = format!("prune:{}", std::process::id());
        if let Some(fleet) = &self.fleet {
            fleet
                .acquire_lease(&holder, Duration::from_secs(900))
                .map_err(|e| anyhow::anyhow!("repository is busy: {e}"))?;
        }
        let result = self.forget_and_prune_inner(keep);
        if let Some(fleet) = &self.fleet {
            let _ = fleet.release_lease(&holder);
        }
        result
    }

    fn forget_and_prune_inner(&self, keep: &KeepPolicy) -> Result<ForgetReport> {
        let grouped = Grouped::from_items(
            self.reader().get_all_snapshots()?,
            SnapshotGroupCriterion::default(),
        );
        let forget = ForgetGroups::from_grouped_snapshots_with_retention(
            grouped,
            &keep.to_keep_options(),
            &rustic_core::jiff::Zoned::now(),
        )?;
        let ids = forget.into_forget_ids();
        let removed = ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        if !removed.is_empty() {
            self.reader().delete_snapshots(&ids)?;
        }
        let opts = PruneOptions::default();
        let plan = self.reader().prune_plan(&opts)?;
        self.reader().prune(&opts, plan)?;
        self.refresh()?;
        Ok(ForgetReport { removed })
    }
}

fn local_backends(path: &Path) -> Result<RepositoryBackends> {
    Ok(BackendOptions::default()
        .repository(path.to_string_lossy().to_string())
        .to_backends()?)
}

/// Rustic reports a missing/old repository key through its credentials
/// handling error. Match that narrowly so transport failures never trigger a
/// destructive repository reset.
pub fn is_wrong_password_error(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_lowercase();
    text.contains("no suitable key")
        || text.contains("incorrect password")
        || text.contains("wrong password")
        || text.contains("credentials handling")
}

fn open_indexed(
    backends: &RepositoryBackends,
    password: &str,
) -> Result<Repository<IndexedFullStatus>> {
    Ok(Repository::new(&options(), backends)?
        .open(&Credentials::password(password))
        .context("opening repository")?
        .to_indexed()?)
}

fn options() -> RepositoryOptions {
    let mut opts = RepositoryOptions::default();
    // Atrium nodes and the control plane decide where caches live; the engine
    // must not silently write to $HOME during a request.
    opts.no_cache = true;
    opts
}

/// `Node` is not a nameable public type in `rustic_core` 0.14 (the `backend`
/// module is private), so classify via the node's own display form.
fn node_kind(node_type: &impl std::fmt::Display) -> String {
    let rendered = node_type.to_string();
    match rendered.split(':').next().unwrap_or("other") {
        "file" => "file".into(),
        "dir" => "dir".into(),
        "symlink" => "symlink".into(),
        _ => "other".into(),
    }
}

fn snapshot_info(snap: &rustic_core::repofile::SnapshotFile) -> SnapshotInfo {
    SnapshotInfo {
        id: snap.id.to_string(),
        // Always UTC (RFC 3339 `Z`), so sorting, display and the browser's
        // Date parsing do not depend on the node's local offset.
        time: snap.time.timestamp().to_string(),
        host: snap.hostname.clone(),
        label: snap.label.clone(),
        description: snap.description.clone(),
        tags: snap.tags.iter().cloned().collect(),
        paths: snap.paths.iter().map(|p| p.to_string()).collect(),
        files: snap.summary.as_ref().map_or(0, |s| s.total_files_processed),
        bytes: snap.summary.as_ref().map_or(0, |s| s.total_bytes_processed),
        added_bytes: snap.summary.as_ref().map_or(0, |s| s.data_added_packed),
    }
}

#[cfg(test)]
mod tests {
    /// The control plane keeps one `Repo` per session, so Axum requires it to
    /// be `Send + Sync`. This fails at compile time if an upstream change
    /// breaks that.
    #[test]
    fn repo_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<super::Repo>();
    }

    /// Excludes must drop the matching paths, not every path that fails to
    /// match them (rustic's `Excludes` are include whitelists unless prefixed).
    #[test]
    fn excludes_remove_matches_and_keep_the_rest() {
        let work = tempfile::tempdir().unwrap();
        let src = work.path().join("Atrium");
        std::fs::create_dir_all(src.join("documents")).unwrap();
        std::fs::create_dir_all(src.join("sub/node_modules")).unwrap();
        std::fs::write(src.join("Document.txt"), b"").unwrap();
        std::fs::write(src.join("hello.txt"), b"hello\n").unwrap();
        std::fs::write(src.join("sub/nested.txt"), b"nested\n").unwrap();
        std::fs::write(src.join("sub/node_modules/index.js"), b"js\n").unwrap();
        std::fs::write(src.join("debug.log"), b"log\n").unwrap();

        let repo = super::Repo::init(work.path().join("repo"), "password").unwrap();
        let mut spec = super::BackupSpec::root(&src, "test");
        spec.label = "root:Atrium".into();
        spec.excludes = vec!["*.log".into(), "node_modules".into()];
        let snap = repo.backup(&spec).unwrap();

        let paths: Vec<String> = repo
            .ls(&snap.id)
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert!(paths.contains(&"Document.txt".to_string()), "{paths:?}");
        assert!(paths.contains(&"hello.txt".to_string()), "{paths:?}");
        assert!(paths.contains(&"sub/nested.txt".to_string()), "{paths:?}");
        assert!(!paths.contains(&"debug.log".to_string()), "{paths:?}");
        assert!(
            !paths.iter().any(|path| path.contains("node_modules")),
            "{paths:?}"
        );
        assert!(snap.files >= 3, "snapshot kept only {} files", snap.files);

        // Browsing lists one folder at a time: top level has the dir itself,
        // not its descendants; drilling in shows the nested file.
        let top: Vec<String> = repo
            .ls_direct("latest")
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert!(top.contains(&"sub".to_string()), "{top:?}");
        assert!(!top.contains(&"sub/nested.txt".to_string()), "{top:?}");
        let sub: Vec<String> = repo
            .ls_snapshot(&snap.id, "sub")
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert!(sub.contains(&"nested.txt".to_string()), "{sub:?}");
    }
}
