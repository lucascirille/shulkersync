//! Motor de sincronización diferencial, lockfile local y descargas concurrentes atómicas.
//!
//! Calcula diferencias contra `.shulkersync.lock.json` (con caché `(size, mtime_secs)` salvo
//! en modo `Reparar`), descarga en paralelo (`buffer_unordered(8)`) a `.part` verificando
//! SHA-256/SHA-512 en vuelo y jamás borra archivos no administrados ni `preserve_files`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::{LOCKFILE_NAME, SUPPORTED_SCHEMA_VERSION};
use crate::fs_util::{append_extension, write_atomic_async};
use crate::manifest::{
    FileCategory, HashFormat, Manifest, ManifestError, ManifestFile, ModloaderKind, ModloaderSpec,
    OptionalSelection, RecommendedKeybind, sanitize_relative_path,
};

pub const DEFAULT_CONCURRENCY: usize = 8;
pub const DEFAULT_MAX_RETRIES: usize = 3;
pub const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(300);
const HASH_READ_BUFFER_SIZE: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum SyncError {
    #[error("I/O error accessing `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse or serialize lockfile `{path}`: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("unsupported lockfile schema_version: expected {expected}, found {found}")]
    UnsupportedLockfileVersion { expected: u32, found: u32 },

    #[error("unsafe relative path `{path}`: {source}")]
    UnsafePath {
        path: String,
        #[source]
        source: ManifestError,
    },

    #[error("failed to download `{path}` from `{url}` after {attempts} attempt(s): {reason}")]
    DownloadFailed {
        path: String,
        url: String,
        attempts: usize,
        reason: String,
    },

    #[error("hash mismatch for `{path}` ({format}): expected `{expected}`, got `{actual}`")]
    HashMismatch {
        path: String,
        format: HashFormat,
        expected: String,
        actual: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lockfile {
    pub schema_version: u32,
    pub server_slug: String,
    pub minecraft_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modloader: Option<ModloaderKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modloader_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neoforge_version: Option<String>,
    #[serde(default)]
    pub enabled_categories: Vec<FileCategory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_optional_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_optional_files: Vec<String>,
    /// Historial de controles recomendados ya aplicados u omitidos por el jugador (vive dentro de `<game_dir>/.shulkersync.lock.json`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keybind_history: BTreeMap<String, String>,
    #[serde(default)]
    pub files: BTreeMap<String, LockedFile>,
}

impl Lockfile {
    /// Resuelve el [`ModloaderSpec`] instalado previamente, manteniendo compatibilidad con
    /// lockfiles anteriores que solo guardaban `neoforge_version`.
    #[must_use]
    pub fn modloader_spec(&self) -> ModloaderSpec {
        let ver = self
            .modloader_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned);
        let nf = self
            .neoforge_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned);
        match self.modloader {
            Some(ModloaderKind::Vanilla) => ModloaderSpec::Vanilla,
            Some(ModloaderKind::NeoForge) => ver
                .or(nf)
                .map_or(ModloaderSpec::Vanilla, ModloaderSpec::NeoForge),
            Some(ModloaderKind::Fabric) => ver.map_or(ModloaderSpec::Vanilla, ModloaderSpec::Fabric),
            Some(ModloaderKind::Forge) => ver.map_or(ModloaderSpec::Vanilla, ModloaderSpec::Forge),
            None => nf.map_or(ModloaderSpec::Vanilla, ModloaderSpec::NeoForge),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedFile {
    pub hash: String,
    pub hash_format: HashFormat,
    pub size: u64,
    pub mtime_secs: u64,
}

#[derive(Debug, Clone)]
pub struct SyncOptions {
    pub concurrency: usize,
    pub max_retries: usize,
    pub initial_backoff: Duration,
    pub force_repair: bool,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            concurrency: DEFAULT_CONCURRENCY,
            max_retries: DEFAULT_MAX_RETRIES,
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            force_repair: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPlan {
    pub to_download: Vec<ManifestFile>,
    pub to_delete: Vec<String>,
    pub skipped_preserved: Vec<String>,
    pub unchanged: BTreeMap<String, LockedFile>,
}

impl SyncPlan {
    #[must_use]
    pub fn total_changes(&self) -> usize {
        self.to_download.len() + self.to_delete.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncReport {
    pub downloaded: Vec<String>,
    pub deleted: Vec<String>,
    pub preserved: Vec<String>,
    pub unchanged: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum SyncProgress {
    Deleting {
        path: String,
    },
    Downloading {
        path: String,
        completed: usize,
        total: usize,
    },
    CompletedFile {
        path: String,
        completed: usize,
        total: usize,
    },
    Retrying {
        path: String,
        attempt: usize,
        reason: String,
    },
}

#[must_use]
pub fn lockfile_path(game_dir: &Path) -> PathBuf {
    game_dir.join(LOCKFILE_NAME)
}

/// Loads `<game_dir>/.shulkersync.lock.json` if it exists.
pub async fn load_lockfile(game_dir: &Path) -> Result<Option<Lockfile>, SyncError> {
    let path = lockfile_path(game_dir);
    let raw = match tokio::fs::read_to_string(&path).await {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(SyncError::Io { path, source }),
    };

    let lockfile: Lockfile =
        serde_json::from_str(&raw).map_err(|source| SyncError::Json { path, source })?;

    if lockfile.schema_version != SUPPORTED_SCHEMA_VERSION {
        return Err(SyncError::UnsupportedLockfileVersion {
            expected: SUPPORTED_SCHEMA_VERSION,
            found: lockfile.schema_version,
        });
    }

    Ok(Some(lockfile))
}

/// Atomically writes `<game_dir>/.shulkersync.lock.json` via `.tmp` + `rename`.
pub async fn save_lockfile_atomic(game_dir: &Path, lockfile: &Lockfile) -> Result<(), SyncError> {
    let path = lockfile_path(game_dir);
    let serialized = serde_json::to_vec_pretty(lockfile).map_err(|source| SyncError::Json {
        path: path.clone(),
        source,
    })?;

    write_atomic_async(&path, &serialized)
        .await
        .map_err(|(err_path, source)| SyncError::Io { path: err_path, source })
}

/// Computes the exact delta of `manifest.recommended_keybinds` that have never been applied
/// or acknowledged (or whose recommended value changed) relative to `<game_dir>/.shulkersync.lock.json`.
#[must_use]
pub fn compute_pending_keybinds(
    manifest: &Manifest,
    previous_lockfile: Option<&Lockfile>,
) -> Vec<RecommendedKeybind> {
    manifest
        .recommended_keybinds
        .iter()
        .filter(|kb| {
            previous_lockfile
                .and_then(|lock| lock.keybind_history.get(&kb.key))
                .map(String::as_str)
                != Some(kb.value.as_str())
        })
        .cloned()
        .collect()
}

/// Records `keybinds` into `<game_dir>/.shulkersync.lock.json` (`keybind_history`) so they are
/// not prompted again on future syncs (whether applied or dismissed by the player).
pub async fn record_keybinds_in_lockfile(
    game_dir: &Path,
    keybinds: &[RecommendedKeybind],
) -> Result<bool, SyncError> {
    if keybinds.is_empty() {
        return Ok(false);
    }
    let Some(mut lockfile) = load_lockfile(game_dir).await? else {
        return Ok(false);
    };
    let mut changed = false;
    for kb in keybinds {
        if lockfile.keybind_history.get(&kb.key).map(String::as_str) != Some(kb.value.as_str()) {
            lockfile
                .keybind_history
                .insert(kb.key.clone(), kb.value.clone());
            changed = true;
        }
    }
    if changed {
        save_lockfile_atomic(game_dir, &lockfile).await?;
    }
    Ok(changed)
}

/// Calculates the synchronization diff against the filesystem and previous lockfile.
///
/// - Always includes `required` files plus files matching `enabled_categories`.
/// - Marks previously tracked files not in targets (and not in `preserve_files`) for deletion.
/// - Preserves any file in `preserve_files` that already exists on disk.
/// - Uses lockfile `(hash, hash_format, size, mtime_secs)` fast-path cache unless `force_repair == true`.
pub async fn plan_sync(
    game_dir: &Path,
    manifest: &Manifest,
    enabled_categories: &[FileCategory],
    previous_lockfile: Option<&Lockfile>,
    force_repair: bool,
) -> Result<SyncPlan, SyncError> {
    let selection = OptionalSelection::from_categories(enabled_categories.to_vec());
    plan_sync_with_selection(game_dir, manifest, &selection, previous_lockfile, force_repair).await
}

/// Calculates the synchronization diff using granular category + per-file [`OptionalSelection`].
pub async fn plan_sync_with_selection(
    game_dir: &Path,
    manifest: &Manifest,
    selection: &OptionalSelection,
    previous_lockfile: Option<&Lockfile>,
    force_repair: bool,
) -> Result<SyncPlan, SyncError> {
    let target_files = manifest.files_for_selection(selection);

    let mut preserve_set = HashSet::with_capacity(manifest.preserve_files.len());
    for preserved in &manifest.preserve_files {
        let normalized = sanitize_relative_path(preserved).map_err(|source| SyncError::UnsafePath {
            path: preserved.clone(),
            source,
        })?;
        preserve_set.insert(normalized);
    }

    let mut target_paths = HashSet::with_capacity(target_files.len());
    for file in &target_files {
        let normalized = sanitize_relative_path(&file.path).map_err(|source| SyncError::UnsafePath {
            path: file.path.clone(),
            source,
        })?;
        target_paths.insert(normalized);
    }

    let mut to_delete = Vec::new();
    if let Some(prev) = previous_lockfile {
        for prev_path in prev.files.keys() {
            let normalized =
                sanitize_relative_path(prev_path).map_err(|source| SyncError::UnsafePath {
                    path: prev_path.clone(),
                    source,
                })?;

            if !target_paths.contains(&normalized) && !preserve_set.contains(&normalized) {
                let disk_path = join_safe_relative(game_dir, &normalized)?;
                if tokio::fs::try_exists(&disk_path)
                    .await
                    .map_err(|source| SyncError::Io {
                        path: disk_path.clone(),
                        source,
                    })?
                {
                    to_delete.push(normalized);
                }
            }
        }
    }

    let mut to_download = Vec::new();
    let mut skipped_preserved = Vec::new();
    let mut unchanged = BTreeMap::new();

    for file in target_files {
        let normalized_path =
            sanitize_relative_path(&file.path).map_err(|source| SyncError::UnsafePath {
                path: file.path.clone(),
                source,
            })?;
        let disk_path = join_safe_relative(game_dir, &normalized_path)?;

        match tokio::fs::metadata(&disk_path).await {
            Ok(meta) if meta.is_file() => {
                if preserve_set.contains(&normalized_path) {
                    skipped_preserved.push(normalized_path);
                    continue;
                }

                let size = meta.len();
                let mtime_secs = metadata_mtime_secs(&meta);

                let cache_hit = !force_repair
                    && previous_lockfile
                        .and_then(|lock| lock.files.get(&normalized_path))
                        .is_some_and(|locked| {
                            locked.hash == file.hash
                                && locked.hash_format == file.hash_format
                                && locked.size == size
                                && locked.mtime_secs == mtime_secs
                        });

                if cache_hit {
                    unchanged.insert(
                        normalized_path,
                        LockedFile {
                            hash: file.hash.clone(),
                            hash_format: file.hash_format,
                            size,
                            mtime_secs,
                        },
                    );
                    continue;
                }

                let actual_hash = compute_file_hash(&disk_path, file.hash_format).await?;
                if actual_hash == file.hash {
                    unchanged.insert(
                        normalized_path,
                        LockedFile {
                            hash: file.hash.clone(),
                            hash_format: file.hash_format,
                            size,
                            mtime_secs,
                        },
                    );
                } else {
                    to_download.push((*file).clone());
                }
            }
            Ok(_) => {
                // Non-file at target path (unlikely edge case): re-download will fail safely or replace.
                to_download.push((*file).clone());
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                to_download.push((*file).clone());
            }
            Err(source) => {
                return Err(SyncError::Io {
                    path: disk_path,
                    source,
                });
            }
        }
    }

    Ok(SyncPlan {
        to_download,
        to_delete,
        skipped_preserved,
        unchanged,
    })
}

/// Executes the full synchronization flow using category-level selection.
pub async fn sync_instance<F>(
    client: &reqwest::Client,
    game_dir: &Path,
    manifest: &Manifest,
    enabled_categories: &[FileCategory],
    options: &SyncOptions,
    on_progress: F,
) -> Result<SyncReport, SyncError>
where
    F: Fn(SyncProgress) + Send + Sync,
{
    let selection = OptionalSelection::from_categories(enabled_categories.to_vec());
    sync_instance_with_selection(client, game_dir, manifest, &selection, options, on_progress).await
}

/// Executes the full synchronization flow using granular category + per-file [`OptionalSelection`]:
/// 1. Loads previous lockfile and computes diff via [`plan_sync_with_selection`].
/// 2. Deletes tracked files that are no longer needed (never deleting untracked or preserved files).
/// 3. Concurrently downloads missing/changed files (`buffer_unordered(concurrency)`) to `.part`,
///    verifies hash in flight, retries with exponential backoff, and atomically renames on success.
/// 4. Atomically writes `.shulkersync.lock.json` ONLY if every operation succeeded.
pub async fn sync_instance_with_selection<F>(
    client: &reqwest::Client,
    game_dir: &Path,
    manifest: &Manifest,
    selection: &OptionalSelection,
    options: &SyncOptions,
    on_progress: F,
) -> Result<SyncReport, SyncError>
where
    F: Fn(SyncProgress) + Send + Sync,
{
    let previous_lockfile = load_lockfile(game_dir).await?;
    let plan = plan_sync_with_selection(
        game_dir,
        manifest,
        selection,
        previous_lockfile.as_ref(),
        options.force_repair,
    )
    .await?;

    let mut deleted = Vec::with_capacity(plan.to_delete.len());
    for rel_path in &plan.to_delete {
        on_progress(SyncProgress::Deleting {
            path: rel_path.clone(),
        });
        let disk_path = join_safe_relative(game_dir, rel_path)?;
        match tokio::fs::remove_file(&disk_path).await {
            Ok(()) => deleted.push(rel_path.clone()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(SyncError::Io {
                    path: disk_path,
                    source,
                });
            }
        }
    }

    let total_downloads = plan.to_download.len();
    let completed_counter = Arc::new(AtomicUsize::new(0));
    let on_progress_ref = &on_progress;
    let concurrency = options.concurrency.max(1);

    let download_results: Vec<Result<(String, LockedFile), SyncError>> =
        stream::iter(plan.to_download)
            .map(|file| {
                let counter = Arc::clone(&completed_counter);
                async move {
                    let current = counter.load(Ordering::Relaxed);
                    on_progress_ref(SyncProgress::Downloading {
                        path: file.path.clone(),
                        completed: current,
                        total: total_downloads,
                    });

                    let locked = download_file_atomic_with_retry(
                        client,
                        game_dir,
                        &file,
                        options.max_retries,
                        options.initial_backoff,
                        on_progress_ref,
                    )
                    .await?;

                    let finished = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    on_progress_ref(SyncProgress::CompletedFile {
                        path: file.path.clone(),
                        completed: finished,
                        total: total_downloads,
                    });

                    Ok((file.path, locked))
                }
            })
            .buffer_unordered(concurrency)
            .collect()
            .await;

    let mut new_files = plan.unchanged.clone();
    let mut downloaded = Vec::with_capacity(total_downloads);

    // Collect all results; abort before saving the lockfile if any download failed.
    let mut first_error: Option<SyncError> = None;
    for result in download_results {
        match result {
            Ok((path, locked)) => {
                downloaded.push(path.clone());
                new_files.insert(path, locked);
            }
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }

    if let Some(err) = first_error {
        return Err(err);
    }

    // Preserve deterministic ordering of enabled optional categories in the lockfile.
    let enabled_optional: Vec<FileCategory> = FileCategory::ALL_OPTIONAL
        .into_iter()
        .filter(|cat| selection.enabled_categories.contains(cat))
        .collect();

    // Never track user-preserved files that were skipped (only track files actually synced/verified).
    let preserve_map: HashMap<&str, ()> = manifest
        .preserve_files
        .iter()
        .map(|p| (p.as_str(), ()))
        .collect();
    new_files.retain(|path, _| !preserve_map.contains_key(path.as_str()));

    let preserved_keybind_history = previous_lockfile
        .as_ref()
        .map(|lock| lock.keybind_history.clone())
        .unwrap_or_default();

    let resolved_loader = manifest.minecraft.modloader_spec();
    let new_lockfile = Lockfile {
        schema_version: SUPPORTED_SCHEMA_VERSION,
        server_slug: manifest.server.slug.clone(),
        minecraft_version: manifest.minecraft.version.clone(),
        modloader: Some(resolved_loader.kind()),
        modloader_version: resolved_loader.version().map(ToOwned::to_owned),
        neoforge_version: manifest.minecraft.neoforge_version.clone(),
        enabled_categories: enabled_optional,
        disabled_optional_files: selection.disabled_files.clone(),
        enabled_optional_files: selection.enabled_files.clone(),
        keybind_history: preserved_keybind_history,
        files: new_files,
    };

    save_lockfile_atomic(game_dir, &new_lockfile).await?;

    downloaded.sort();
    deleted.sort();
    let mut preserved = plan.skipped_preserved;
    preserved.sort();
    let unchanged: Vec<String> = plan.unchanged.into_keys().collect();

    Ok(SyncReport {
        downloaded,
        deleted,
        preserved,
        unchanged,
    })
}

async fn download_file_atomic_with_retry<F>(
    client: &reqwest::Client,
    game_dir: &Path,
    file: &ManifestFile,
    max_retries: usize,
    initial_backoff: Duration,
    on_progress: &F,
) -> Result<LockedFile, SyncError>
where
    F: Fn(SyncProgress) + Send + Sync,
{
    let total_attempts = max_retries.saturating_add(1);
    let mut last_error: Option<SyncError> = None;

    for attempt in 1..=total_attempts {
        match download_file_atomic_once(client, game_dir, file).await {
            Ok(locked) => return Ok(locked),
            Err(err) => {
                let reason = err.to_string();
                last_error = Some(err);
                if attempt < total_attempts {
                    on_progress(SyncProgress::Retrying {
                        path: file.path.clone(),
                        attempt,
                        reason,
                    });
                    let multiplier = 1u32.checked_shl((attempt - 1) as u32).unwrap_or(u32::MAX);
                    let delay = initial_backoff.saturating_mul(multiplier);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
    }

    Err(match last_error {
        Some(err @ SyncError::HashMismatch { .. }) => err,
        Some(other) => SyncError::DownloadFailed {
            path: file.path.clone(),
            url: file.url.clone(),
            attempts: total_attempts,
            reason: other.to_string(),
        },
        None => SyncError::DownloadFailed {
            path: file.path.clone(),
            url: file.url.clone(),
            attempts: total_attempts,
            reason: "unknown download failure".to_string(),
        },
    })
}

async fn download_file_atomic_once(
    client: &reqwest::Client,
    game_dir: &Path,
    file: &ManifestFile,
) -> Result<LockedFile, SyncError> {
    let dest_path = join_safe_relative(game_dir, &file.path)?;
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| SyncError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
    }

    let part_path = append_extension(&dest_path, ".part");
    let result = stream_and_hash_to_part(client, file, &part_path).await;

    let actual_hash = match result {
        Ok(hash) => hash,
        Err(err) => {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(err);
        }
    };

    if actual_hash != file.hash {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(SyncError::HashMismatch {
            path: file.path.clone(),
            format: file.hash_format,
            expected: file.hash.clone(),
            actual: actual_hash,
        });
    }

    tokio::fs::rename(&part_path, &dest_path)
        .await
        .map_err(|source| SyncError::Io {
            path: dest_path.clone(),
            source,
        })?;

    let meta = tokio::fs::metadata(&dest_path)
        .await
        .map_err(|source| SyncError::Io {
            path: dest_path,
            source,
        })?;

    Ok(LockedFile {
        hash: actual_hash,
        hash_format: file.hash_format,
        size: meta.len(),
        mtime_secs: metadata_mtime_secs(&meta),
    })
}

async fn stream_and_hash_to_part(
    client: &reqwest::Client,
    file: &ManifestFile,
    part_path: &Path,
) -> Result<String, SyncError> {
    let mut response = client
        .get(&file.url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|err| SyncError::DownloadFailed {
            path: file.path.clone(),
            url: file.url.clone(),
            attempts: 1,
            reason: err.to_string(),
        })?;

    let mut part_file =
        tokio::fs::File::create(part_path)
            .await
            .map_err(|source| SyncError::Io {
                path: part_path.to_path_buf(),
                source,
            })?;

    let mut hasher = StreamHasher::new(file.hash_format);

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| SyncError::DownloadFailed {
            path: file.path.clone(),
            url: file.url.clone(),
            attempts: 1,
            reason: err.to_string(),
        })?
    {
        hasher.update(&chunk);
        part_file
            .write_all(&chunk)
            .await
            .map_err(|source| SyncError::Io {
                path: part_path.to_path_buf(),
                source,
            })?;
    }

    part_file.flush().await.map_err(|source| SyncError::Io {
        path: part_path.to_path_buf(),
        source,
    })?;
    part_file.sync_all().await.map_err(|source| SyncError::Io {
        path: part_path.to_path_buf(),
        source,
    })?;

    Ok(hasher.finalize_hex())
}

/// Computes the lowercase hexadecimal SHA-256 or SHA-512 hash of a file on disk.
pub async fn compute_file_hash(path: &Path, format: HashFormat) -> Result<String, SyncError> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|source| SyncError::Io {
            path: path.to_path_buf(),
            source,
        })?;

    let mut hasher = StreamHasher::new(format);
    let mut buf = vec![0u8; HASH_READ_BUFFER_SIZE];

    loop {
        let bytes_read = file.read(&mut buf).await.map_err(|source| SyncError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buf[..bytes_read]);
    }

    Ok(hasher.finalize_hex())
}

enum StreamHasher {
    Sha256(Sha256),
    Sha512(Box<Sha512>),
}

impl StreamHasher {
    fn new(format: HashFormat) -> Self {
        match format {
            HashFormat::Sha256 => Self::Sha256(Sha256::new()),
            HashFormat::Sha512 => Self::Sha512(Box::new(Sha512::new())),
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha256(h) => h.update(data),
            Self::Sha512(h) => h.update(data),
        }
    }

    fn finalize_hex(self) -> String {
        match self {
            Self::Sha256(h) => hex::encode(h.finalize()),
            Self::Sha512(h) => hex::encode(h.finalize()),
        }
    }
}

fn join_safe_relative(base_dir: &Path, rel_path: &str) -> Result<PathBuf, SyncError> {
    let clean = sanitize_relative_path(rel_path).map_err(|source| SyncError::UnsafePath {
        path: rel_path.to_string(),
        source,
    })?;
    let mut full = base_dir.to_path_buf();
    for segment in clean.split('/') {
        full.push(segment);
    }
    Ok(full)
}

fn metadata_mtime_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{FileSide, MinecraftInfo, ServerInfo, build_http_client};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Clone)]
    struct MockRoute {
        body: Vec<u8>,
        fail_times: usize,
    }

    /// Lightweight in-process HTTP/1.1 test server with optional transient failure injection.
    async fn start_mock_server(
        routes: HashMap<String, MockRoute>,
    ) -> Result<(String, Arc<Mutex<HashMap<String, usize>>>, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>>
    {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}");
        let hits = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let hits_clone = Arc::clone(&hits);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let routes = routes.clone();
                let hits = Arc::clone(&hits_clone);
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let Ok(n) = socket.read(&mut req_buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let request_text = String::from_utf8_lossy(&req_buf[..n]);
                    let path = request_text
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();

                    let attempt_num = {
                        let Ok(mut guard) = hits.lock() else {
                            return;
                        };
                        let entry = guard.entry(path.clone()).or_insert(0);
                        *entry += 1;
                        *entry
                    };

                    let (status, body) = match routes.get(&path) {
                        Some(route) if attempt_num <= route.fail_times => {
                            ("500 Internal Server Error", b"transient error".as_slice())
                        }
                        Some(route) => ("200 OK", route.body.as_slice()),
                        None => ("404 Not Found", b"not found".as_slice()),
                    };

                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        Ok((base_url, hits, handle))
    }

    fn sha256_hex(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    fn sha512_hex(data: &[u8]) -> String {
        hex::encode(Sha512::digest(data))
    }

    fn fast_options(force_repair: bool) -> SyncOptions {
        SyncOptions {
            concurrency: 8,
            max_retries: 3,
            initial_backoff: Duration::from_millis(5),
            force_repair,
        }
    }

    fn make_manifest(
        base_url: &str,
        preserve_files: Vec<String>,
        files: Vec<ManifestFile>,
    ) -> Manifest {
        let _ = base_url;
        Manifest {
            schema_version: 1,
            server: ServerInfo {
                name: "Test SMP".to_string(),
                slug: "test-smp".to_string(),
                address: None,
            },
            minecraft: MinecraftInfo {
                version: "1.21.1".to_string(),
                required_java: 21,
                modloader: Some(ModloaderKind::NeoForge),
                modloader_version: Some("21.1.268".to_string()),
                neoforge_version: Some("21.1.268".to_string()),
            },
            preserve_files,
            optional_groups: vec![],
            recommended_keybinds: vec![],
            keybind_contexts: std::collections::BTreeMap::new(),
            files,
        }
    }

    #[tokio::test]
    async fn sync_handles_recommended_toggle_preserve_files_and_safe_deletion()
    -> Result<(), Box<dyn std::error::Error>> {
        let required_bytes = b"required-mod-content".to_vec();
        let client_mod_bytes = b"optional-sodium-content".to_vec();
        let rp_bytes = b"optional-resourcepack-zip".to_vec();
        let cfg_bytes = b"default-voicechat-config".to_vec();

        let mut routes = HashMap::new();
        routes.insert(
            "/req.jar".to_string(),
            MockRoute {
                body: required_bytes.clone(),
                fail_times: 0,
            },
        );
        routes.insert(
            "/opt.jar".to_string(),
            MockRoute {
                body: client_mod_bytes.clone(),
                fail_times: 0,
            },
        );
        routes.insert(
            "/rp.zip".to_string(),
            MockRoute {
                body: rp_bytes.clone(),
                fail_times: 0,
            },
        );
        routes.insert(
            "/cfg.toml".to_string(),
            MockRoute {
                body: cfg_bytes.clone(),
                fail_times: 0,
            },
        );

        let (base_url, hits, server_handle) = start_mock_server(routes).await?;
        let client = build_http_client()?;
        let game_dir = tempdir()?;

        // Pre-existing user files: one preserved, one untracked third-party mod.
        tokio::fs::create_dir_all(game_dir.path().join("mods")).await?;
        tokio::fs::create_dir_all(game_dir.path().join("config")).await?;
        tokio::fs::write(game_dir.path().join("mods/my-untracked-mod.jar"), b"keep-me").await?;
        tokio::fs::write(
            game_dir.path().join("config/client-preserved.toml"),
            b"user-custom-settings",
        )
        .await?;

        let manifest = make_manifest(
            &base_url,
            vec!["config/client-preserved.toml".to_string()],
            vec![
                ManifestFile {
                    path: "mods/required.jar".to_string(),
                    url: format!("{base_url}/req.jar"),
                    hash: sha512_hex(&required_bytes),
                    hash_format: HashFormat::Sha512,
                    size: required_bytes.len() as u64,
                    side: FileSide::Both,
                    category: FileCategory::Required,
                    name: None,
                    description: None,
                    groups: vec![],
                },
                ManifestFile {
                    path: "mods/recommended-client.jar".to_string(),
                    url: format!("{base_url}/opt.jar"),
                    hash: sha256_hex(&client_mod_bytes),
                    hash_format: HashFormat::Sha256,
                    size: client_mod_bytes.len() as u64,
                    side: FileSide::Client,
                    category: FileCategory::ClientMod,
                    name: None,
                    description: None,
                    groups: vec![],
                },
                ManifestFile {
                    path: "resourcepacks/recommended.zip".to_string(),
                    url: format!("{base_url}/rp.zip"),
                    hash: sha256_hex(&rp_bytes),
                    hash_format: HashFormat::Sha256,
                    size: rp_bytes.len() as u64,
                    side: FileSide::Client,
                    category: FileCategory::ClientVisuals,
                    name: None,
                    description: None,
                    groups: vec![],
                },
                ManifestFile {
                    path: "config/client-preserved.toml".to_string(),
                    url: format!("{base_url}/cfg.toml"),
                    hash: sha256_hex(&cfg_bytes),
                    hash_format: HashFormat::Sha256,
                    size: cfg_bytes.len() as u64,
                    side: FileSide::Client,
                    category: FileCategory::ClientConfig,
                    name: None,
                    description: None,
                    groups: vec![],
                },
            ],
        );

        // 1) Initial sync with all optional categories enabled
        let all_categories = FileCategory::default_enabled_optional();
        let report1 = sync_instance(
            &client,
            game_dir.path(),
            &manifest,
            &all_categories,
            &fast_options(false),
            |_| {},
        )
        .await?;

        assert_eq!(
            report1.downloaded,
            vec![
                "mods/recommended-client.jar",
                "mods/required.jar",
                "resourcepacks/recommended.zip",
            ]
        );
        assert_eq!(report1.preserved, vec!["config/client-preserved.toml"]);
        assert!(report1.deleted.is_empty());

        // Preserved file kept user contents; untracked file untouched; no leftover .part/.tmp
        assert_eq!(
            tokio::fs::read(game_dir.path().join("config/client-preserved.toml")).await?,
            b"user-custom-settings"
        );
        assert!(game_dir.path().join("mods/my-untracked-mod.jar").exists());
        assert!(!game_dir.path().join("mods/required.jar.part").exists());
        assert!(lockfile_path(game_dir.path()).exists());

        // 2) Second sync with identical state hits lockfile cache (0 new HTTP hits)
        let report2 = sync_instance(
            &client,
            game_dir.path(),
            &manifest,
            &all_categories,
            &fast_options(false),
            |_| {},
        )
        .await?;
        assert!(report2.downloaded.is_empty());
        assert!(report2.deleted.is_empty());
        assert_eq!(report2.unchanged.len(), 3);
        assert_eq!(hits.lock().map_err(|_| "poisoned")?.get("/req.jar").copied(), Some(1));

        // 3) Disable ClientMod and ClientVisuals -> deletes ONLY those previously tracked files
        let report3 = sync_instance(
            &client,
            game_dir.path(),
            &manifest,
            &[FileCategory::ClientConfig],
            &fast_options(false),
            |_| {},
        )
        .await?;

        assert_eq!(
            report3.deleted,
            vec![
                "mods/recommended-client.jar",
                "resourcepacks/recommended.zip",
            ]
        );
        assert!(!game_dir.path().join("mods/recommended-client.jar").exists());
        assert!(!game_dir.path().join("resourcepacks/recommended.zip").exists());
        // Required, preserved, and untracked files remain intact!
        assert!(game_dir.path().join("mods/required.jar").exists());
        assert!(game_dir.path().join("mods/my-untracked-mod.jar").exists());
        assert_eq!(
            tokio::fs::read(game_dir.path().join("config/client-preserved.toml")).await?,
            b"user-custom-settings"
        );

        server_handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn atomic_download_rejects_hash_mismatch_without_corrupting_target_or_lockfile()
    -> Result<(), Box<dyn std::error::Error>> {
        let good_bytes = b"original-good-file".to_vec();
        let bad_bytes = b"corrupted-payload!".to_vec();

        let mut routes = HashMap::new();
        routes.insert(
            "/bad.jar".to_string(),
            MockRoute {
                body: bad_bytes,
                fail_times: 0,
            },
        );

        let (base_url, _, server_handle) = start_mock_server(routes).await?;
        let client = build_http_client()?;
        let game_dir = tempdir()?;

        tokio::fs::create_dir_all(game_dir.path().join("mods")).await?;
        tokio::fs::write(game_dir.path().join("mods/target.jar"), &good_bytes).await?;

        let manifest = make_manifest(
            &base_url,
            vec![],
            vec![ManifestFile {
                path: "mods/target.jar".to_string(),
                url: format!("{base_url}/bad.jar"),
                hash: sha256_hex(b"expected-different-bytes"),
                hash_format: HashFormat::Sha256,
                size: 24,
                side: FileSide::Both,
                category: FileCategory::Required,
                name: None,
                description: None,
                groups: vec![],
            }],
        );

        let err = sync_instance(
            &client,
            game_dir.path(),
            &manifest,
            &[],
            &fast_options(false),
            |_| {},
        )
        .await
        .expect_err("hash mismatch must fail sync");

        assert!(matches!(err, SyncError::HashMismatch { .. }));
        // Original target file must remain untouched, .part must be cleaned up, and lockfile must NOT be written.
        assert_eq!(
            tokio::fs::read(game_dir.path().join("mods/target.jar")).await?,
            good_bytes
        );
        assert!(!game_dir.path().join("mods/target.jar.part").exists());
        assert!(!lockfile_path(game_dir.path()).exists());

        server_handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn download_retries_transient_errors_and_force_repair_revalidates_hash()
    -> Result<(), Box<dyn std::error::Error>> {
        let payload = b"recovered-after-retries".to_vec();
        let mut routes = HashMap::new();
        routes.insert(
            "/flaky.jar".to_string(),
            MockRoute {
                body: payload.clone(),
                fail_times: 2, // fails twice with 500, succeeds on 3rd attempt
            },
        );

        let (base_url, hits, server_handle) = start_mock_server(routes).await?;
        let client = build_http_client()?;
        let game_dir = tempdir()?;

        let manifest = make_manifest(
            &base_url,
            vec![],
            vec![ManifestFile {
                path: "mods/flaky.jar".to_string(),
                url: format!("{base_url}/flaky.jar"),
                hash: sha256_hex(&payload),
                hash_format: HashFormat::Sha256,
                size: payload.len() as u64,
                side: FileSide::Both,
                category: FileCategory::Required,
                name: None,
                description: None,
                groups: vec![],
            }],
        );

        let report = sync_instance(
            &client,
            game_dir.path(),
            &manifest,
            &[],
            &fast_options(false),
            |_| {},
        )
        .await?;
        assert_eq!(report.downloaded, vec!["mods/flaky.jar"]);
        assert_eq!(hits.lock().map_err(|_| "poisoned")?.get("/flaky.jar").copied(), Some(3));

        // Corrupt the file on disk with SAME byte length so size matches, and forge lockfile mtime to match
        let corrupted = b"CORRUPTED-after-retries";
        assert_eq!(corrupted.len(), payload.len());
        let file_path = game_dir.path().join("mods/flaky.jar");
        tokio::fs::write(&file_path, corrupted).await?;

        let meta = tokio::fs::metadata(&file_path).await?;
        let mut lock = load_lockfile(game_dir.path())
            .await?
            .ok_or("lockfile missing")?;
        if let Some(entry) = lock.files.get_mut("mods/flaky.jar") {
            entry.mtime_secs = metadata_mtime_secs(&meta);
            entry.size = meta.len();
        }
        save_lockfile_atomic(game_dir.path(), &lock).await?;

        // Without force_repair, fast-path cache trusts (size, mtime_secs)
        let cached_plan = plan_sync(game_dir.path(), &manifest, &[], Some(&lock), false).await?;
        assert!(cached_plan.to_download.is_empty());

        // With force_repair == true, real hash is verified and corrupted file is re-downloaded!
        let repair_report = sync_instance(
            &client,
            game_dir.path(),
            &manifest,
            &[],
            &fast_options(true),
            |_| {},
        )
        .await?;
        assert_eq!(repair_report.downloaded, vec!["mods/flaky.jar"]);
        assert_eq!(tokio::fs::read(&file_path).await?, payload);

        server_handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn sync_handles_individual_optional_file_selection_within_category()
    -> Result<(), Box<dyn std::error::Error>> {
        let sodium = b"sodium-bytes".to_vec();
        let minimap = b"minimap-bytes".to_vec();
        let worldmap = b"worldmap-bytes".to_vec();

        let mut routes = HashMap::new();
        routes.insert(
            "/sodium.jar".to_string(),
            MockRoute {
                body: sodium.clone(),
                fail_times: 0,
            },
        );
        routes.insert(
            "/minimap.jar".to_string(),
            MockRoute {
                body: minimap.clone(),
                fail_times: 0,
            },
        );
        routes.insert(
            "/worldmap.jar".to_string(),
            MockRoute {
                body: worldmap.clone(),
                fail_times: 0,
            },
        );

        let (base_url, _, server_handle) = start_mock_server(routes).await?;
        let client = build_http_client()?;
        let game_dir = tempdir()?;

        let manifest = make_manifest(
            &base_url,
            vec![],
            vec![
                ManifestFile {
                    path: "mods/sodium.jar".to_string(),
                    url: format!("{base_url}/sodium.jar"),
                    hash: sha256_hex(&sodium),
                    hash_format: HashFormat::Sha256,
                    size: sodium.len() as u64,
                    side: FileSide::Client,
                    category: FileCategory::ClientMod,
                    name: Some("Sodium".to_string()),
                    description: None,
                    groups: vec![],
                },
                ManifestFile {
                    path: "mods/xaerominimap.jar".to_string(),
                    url: format!("{base_url}/minimap.jar"),
                    hash: sha256_hex(&minimap),
                    hash_format: HashFormat::Sha256,
                    size: minimap.len() as u64,
                    side: FileSide::Client,
                    category: FileCategory::ClientMod,
                    name: None,
                    description: None,
                    groups: vec![],
                },
                ManifestFile {
                    path: "mods/xaeroworldmap.jar".to_string(),
                    url: format!("{base_url}/worldmap.jar"),
                    hash: sha256_hex(&worldmap),
                    hash_format: HashFormat::Sha256,
                    size: worldmap.len() as u64,
                    side: FileSide::Client,
                    category: FileCategory::ClientMod,
                    name: None,
                    description: None,
                    groups: vec![],
                },
            ],
        );

        // First sync installs all 3 ClientMod items
        let mut selection = OptionalSelection::default();
        let report1 = sync_instance_with_selection(
            &client,
            game_dir.path(),
            &manifest,
            &selection,
            &fast_options(false),
            |_| {},
        )
        .await?;
        assert_eq!(report1.downloaded.len(), 3);

        // User unchecks ONLY xaeroworldmap.jar inside ClientMod
        let paths = [
            "mods/sodium.jar",
            "mods/xaerominimap.jar",
            "mods/xaeroworldmap.jar",
        ];
        selection.set_file_enabled(
            FileCategory::ClientMod,
            "mods/xaeroworldmap.jar",
            false,
            &paths,
        );

        let report2 = sync_instance_with_selection(
            &client,
            game_dir.path(),
            &manifest,
            &selection,
            &fast_options(false),
            |_| {},
        )
        .await?;
        assert_eq!(report2.deleted, vec!["mods/xaeroworldmap.jar"]);
        assert!(game_dir.path().join("mods/sodium.jar").exists());
        assert!(game_dir.path().join("mods/xaerominimap.jar").exists());
        assert!(!game_dir.path().join("mods/xaeroworldmap.jar").exists());

        server_handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn tracks_keybind_history_in_game_dir_lockfile_and_computes_incremental_delta()
    -> Result<(), Box<dyn std::error::Error>> {
        let game_dir = tempdir()?;
        let kb_waypoint = RecommendedKeybind {
            key: "key_gui.xaero_new_waypoint".to_string(),
            value: "key.keyboard.i".to_string(),
            label: "Nuevo Waypoint".to_string(),
            group: "Xaero's Minimap".to_string(),
            context: String::new(),
        };
        let kb_mute = RecommendedKeybind {
            key: "key_key.mute_microphone".to_string(),
            value: "key.keyboard.caps.lock".to_string(),
            label: "Mutear micrófono".to_string(),
            group: "Simple Voice Chat".to_string(),
            context: String::new(),
        };
        let kb_new_mod = RecommendedKeybind {
            key: "key_key.curios.open.desc".to_string(),
            value: "key.keyboard.k".to_string(),
            label: "Abrir Curios".to_string(),
            group: "Curios".to_string(),
            context: String::new(),
        };

        let mut manifest = make_manifest("https://example.invalid", vec![], vec![]);
        manifest.recommended_keybinds = vec![kb_waypoint.clone(), kb_mute.clone()];

        // Fresh install: all recommended keybinds are pending
        assert_eq!(compute_pending_keybinds(&manifest, None).len(), 2);

        // Save initial lockfile inside game_dir and record first batch of keybinds
        save_lockfile_atomic(
            game_dir.path(),
            &Lockfile {
                schema_version: SUPPORTED_SCHEMA_VERSION,
                server_slug: manifest.server.slug.clone(),
                minecraft_version: manifest.minecraft.version.clone(),
                modloader: Some(ModloaderKind::NeoForge),
                modloader_version: Some("21.1.268".to_string()),
                neoforge_version: Some("21.1.268".to_string()),
                enabled_categories: vec![],
                disabled_optional_files: vec![],
                enabled_optional_files: vec![],
                keybind_history: BTreeMap::new(),
                files: BTreeMap::new(),
            },
        )
        .await?;
        assert!(record_keybinds_in_lockfile(game_dir.path(), &manifest.recommended_keybinds).await?);

        let lock_after = load_lockfile(game_dir.path()).await?.expect("lockfile");
        assert!(game_dir.path().join(LOCKFILE_NAME).is_file());
        // Same manifest -> 0 pending keybinds (player customizations never overwritten)
        assert!(compute_pending_keybinds(&manifest, Some(&lock_after)).is_empty());

        // Server later adds a new mod keybind -> ONLY that 1 new keybind is pending
        manifest.recommended_keybinds.push(kb_new_mod.clone());
        let delta = compute_pending_keybinds(&manifest, Some(&lock_after));
        assert_eq!(delta, vec![kb_new_mod]);

        Ok(())
    }
}
