//! Motor de auto-actualización de ShulkerSync contra `update.json`.
//!
//! Evalúa versiones vía SemVer (incluyendo `min_required_version` obligatorio), valida SHA-256
//! antes de reemplazar el binario con `self-replace` y detecta ejecutables de solo lectura en `/nix/store`.

use std::path::{Path, PathBuf};

use futures::StreamExt;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::AsyncWriteExt;

use crate::config::SUPPORTED_SCHEMA_VERSION;
use crate::manifest::validate_http_url;
use crate::ui::UpdateInfo;

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("unsupported update manifest schema_version: expected {expected}, found {found}")]
    UnsupportedSchemaVersion { expected: u32, found: u32 },

    #[error("invalid SemVer version `{version}`: {reason}")]
    InvalidVersion { version: String, reason: String },

    #[error("invalid update URL `{url}`: {reason}")]
    InvalidUrl { url: String, reason: String },

    #[error("invalid SHA-256 digest in update manifest: `{0}`")]
    InvalidSha256(String),

    #[error("no release binary available in update manifest for platform `{os}/{arch}`")]
    UnsupportedPlatform { os: String, arch: String },

    #[error("HTTP request failed while checking/downloading update: {0}")]
    Http(#[from] reqwest::Error),

    #[error("failed to parse update.json: {0}")]
    Json(#[from] serde_json::Error),

    #[error("I/O error accessing `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("SHA-256 verification failed for downloaded update (expected {expected}, got {actual})")]
    HashMismatch { expected: String, actual: String },

    #[error("failed to replace current executable: {0}")]
    SelfReplace(std::io::Error),

    #[error("executable at `{path}` is managed externally (Nix store is read-only); update via Nix/flake")]
    ExternallyManagedPackage { path: PathBuf },

    #[error("failed to relaunch updated executable `{path}`: {source}")]
    Relaunch {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateDownloadAsset {
    pub url: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateDownloads {
    #[serde(default)]
    pub windows: Option<UpdateDownloadAsset>,
    #[serde(default)]
    pub linux: Option<UpdateDownloadAsset>,
    #[serde(default)]
    pub macos_arm64: Option<UpdateDownloadAsset>,
    #[serde(default)]
    pub macos_x64: Option<UpdateDownloadAsset>,
    #[serde(default)]
    pub macos: Option<UpdateDownloadAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub schema_version: u32,
    pub latest_version: String,
    #[serde(default)]
    pub min_required_version: Option<String>,
    #[serde(default)]
    pub notes: String,
    pub downloads: UpdateDownloads,
}

/// Downloads `update.json` from the trusted `update_url` and checks whether a newer release
/// is available for the current OS and architecture.
pub async fn check_for_update(
    client: &reqwest::Client,
    update_url: &str,
    current_version: &str,
) -> Result<Option<UpdateInfo>, UpdateError> {
    validate_http_url(update_url).map_err(|err| UpdateError::InvalidUrl {
        url: update_url.to_string(),
        reason: err.to_string(),
    })?;

    let response = client
        .get(update_url.trim())
        .send()
        .await?
        .error_for_status()?;
    let body = response.text().await?;
    let manifest: UpdateManifest = serde_json::from_str(&body)?;

    evaluate_update_manifest(
        &manifest,
        current_version,
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

/// Pure, testable evaluation of a parsed [`UpdateManifest`] against `current_version`, `os`, and `arch`.
pub fn evaluate_update_manifest(
    manifest: &UpdateManifest,
    current_version: &str,
    os: &str,
    arch: &str,
) -> Result<Option<UpdateInfo>, UpdateError> {
    if manifest.schema_version != SUPPORTED_SCHEMA_VERSION {
        return Err(UpdateError::UnsupportedSchemaVersion {
            expected: SUPPORTED_SCHEMA_VERSION,
            found: manifest.schema_version,
        });
    }

    let current = parse_semver(current_version)?;
    let latest = parse_semver(&manifest.latest_version)?;

    if latest <= current {
        return Ok(None);
    }

    let mandatory = match manifest
        .min_required_version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(min_raw) => {
            let min_required = parse_semver(min_raw)?;
            current < min_required
        }
        None => false,
    };

    let asset = select_download_for_platform(&manifest.downloads, os, arch)?;
    validate_http_url(&asset.url).map_err(|err| UpdateError::InvalidUrl {
        url: asset.url.clone(),
        reason: err.to_string(),
    })?;
    let sha256 = validate_sha256(&asset.sha256)?;

    Ok(Some(UpdateInfo {
        current_version: current.to_string(),
        latest_version: latest.to_string(),
        mandatory,
        notes: manifest.notes.trim().to_string(),
        download_url: asset.url.trim().to_string(),
        sha256,
    }))
}

pub fn select_download_for_platform<'a>(
    downloads: &'a UpdateDownloads,
    os: &str,
    arch: &str,
) -> Result<&'a UpdateDownloadAsset, UpdateError> {
    let selected = match (os, arch) {
        ("windows", "x86_64") => downloads.windows.as_ref(),
        ("linux", "x86_64") => downloads.linux.as_ref(),
        ("macos", "aarch64") => downloads.macos_arm64.as_ref().or(downloads.macos.as_ref()),
        ("macos", "x86_64") => downloads.macos_x64.as_ref().or(downloads.macos.as_ref()),
        _ => None,
    };

    selected.ok_or_else(|| UpdateError::UnsupportedPlatform {
        os: os.to_string(),
        arch: arch.to_string(),
    })
}

/// Downloads the update binary into `cache_dir`, verifies its exact SHA-256 digest while
/// streaming, and returns the verified staged path. Deletes the partial file on any error or mismatch.
pub async fn download_and_verify_update<F>(
    client: &reqwest::Client,
    cache_dir: &Path,
    update: &UpdateInfo,
    mut on_progress: F,
) -> Result<PathBuf, UpdateError>
where
    F: FnMut(f32),
{
    validate_http_url(&update.download_url).map_err(|err| UpdateError::InvalidUrl {
        url: update.download_url.clone(),
        reason: err.to_string(),
    })?;
    let expected_sha256 = validate_sha256(&update.sha256)?;

    tokio::fs::create_dir_all(cache_dir)
        .await
        .map_err(|source| UpdateError::Io {
            path: cache_dir.to_path_buf(),
            source,
        })?;

    let ext = if cfg!(windows) { ".exe" } else { "" };
    let staged_path = cache_dir.join(format!("shulkersync-v{}{ext}", update.latest_version));
    let part_path = cache_dir.join(format!(
        "shulkersync-v{}{ext}.part.{}",
        update.latest_version,
        std::process::id()
    ));

    let download_res = async {
        let response = client
            .get(&update.download_url)
            .send()
            .await?
            .error_for_status()?;
        let total_bytes = response.content_length();
        let mut downloaded_bytes: u64 = 0;

        let mut file =
            tokio::fs::File::create(&part_path)
                .await
                .map_err(|source| UpdateError::Io {
                    path: part_path.clone(),
                    source,
                })?;

        let mut hasher = Sha256::new();
        let mut stream = response.bytes_stream();

        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res?;
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|source| UpdateError::Io {
                    path: part_path.clone(),
                    source,
                })?;
            downloaded_bytes += chunk.len() as u64;
            if let Some(total) = total_bytes
                && total > 0
            {
                on_progress((downloaded_bytes as f32 / total as f32).clamp(0.0, 1.0));
            }
        }

        file.flush().await.map_err(|source| UpdateError::Io {
            path: part_path.clone(),
            source,
        })?;
        file.sync_all().await.map_err(|source| UpdateError::Io {
            path: part_path.clone(),
            source,
        })?;
        drop(file);

        let actual_sha256 = hex::encode(hasher.finalize());
        if actual_sha256 != expected_sha256 {
            return Err(UpdateError::HashMismatch {
                expected: expected_sha256,
                actual: actual_sha256,
            });
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o755);
            tokio::fs::set_permissions(&part_path, perms)
                .await
                .map_err(|source| UpdateError::Io {
                    path: part_path.clone(),
                    source,
                })?;
        }

        tokio::fs::rename(&part_path, &staged_path)
            .await
            .map_err(|source| UpdateError::Io {
                path: staged_path.clone(),
                source,
            })?;
        on_progress(1.0);
        Ok(())
    }
    .await;

    if let Err(err) = download_res {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(err);
    }

    Ok(staged_path)
}

/// Returns `true` if `exe_path` resides inside a read-only Nix store (`/nix/store/...`),
/// where in-place binary replacement via `self-replace` cannot succeed.
#[must_use]
pub fn is_nix_store_executable(exe_path: &Path) -> bool {
    if exe_path.starts_with("/nix/store") {
        return true;
    }
    std::fs::canonicalize(exe_path)
        .ok()
        .is_some_and(|canonical| canonical.starts_with("/nix/store"))
}

/// Returns `true` if the currently running ShulkerSync executable is managed externally
/// (e.g., installed via Nix / NixOS in `/nix/store`).
#[must_use]
pub fn is_self_update_managed_externally() -> bool {
    std::env::current_exe()
        .ok()
        .is_some_and(|path| is_nix_store_executable(&path))
}

/// Replaces the currently running executable with `staged_binary`, cleans up the staged file,
/// and spawns a fresh instance of the updated executable.
pub fn apply_self_update_and_relaunch(staged_binary: &Path) -> Result<(), UpdateError> {
    let current_exe = std::env::current_exe().map_err(|source| UpdateError::Io {
        path: PathBuf::from("<current_exe>"),
        source,
    })?;

    if is_nix_store_executable(&current_exe) {
        return Err(UpdateError::ExternallyManagedPackage { path: current_exe });
    }

    self_replace::self_replace(staged_binary).map_err(UpdateError::SelfReplace)?;
    let _ = std::fs::remove_file(staged_binary);

    std::process::Command::new(&current_exe)
        .spawn()
        .map_err(|source| UpdateError::Relaunch {
            path: current_exe,
            source,
        })?;

    Ok(())
}

fn parse_semver(raw: &str) -> Result<Version, UpdateError> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
    Version::parse(stripped).map_err(|err| UpdateError::InvalidVersion {
        version: raw.to_string(),
        reason: err.to_string(),
    })
}

fn validate_sha256(raw: &str) -> Result<String, UpdateError> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UpdateError::InvalidSha256(raw.to_string()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sample_manifest(latest: &str, min_required: Option<&str>) -> UpdateManifest {
        UpdateManifest {
            schema_version: 1,
            latest_version: latest.to_string(),
            min_required_version: min_required.map(ToOwned::to_owned),
            notes: "Mejoras generales".to_string(),
            downloads: UpdateDownloads {
                windows: Some(UpdateDownloadAsset {
                    url: "https://github.com/lucascirille/shulkersync/releases/download/v0.2.0/shulkersync-windows-x86_64.exe".to_string(),
                    sha256: "A".repeat(64),
                }),
                linux: Some(UpdateDownloadAsset {
                    url: "https://github.com/lucascirille/shulkersync/releases/download/v0.2.0/shulkersync-linux-x86_64".to_string(),
                    sha256: "b".repeat(64),
                }),
                macos_arm64: Some(UpdateDownloadAsset {
                    url: "https://github.com/lucascirille/shulkersync/releases/download/v0.2.0/shulkersync-macos-aarch64".to_string(),
                    sha256: "c".repeat(64),
                }),
                macos_x64: Some(UpdateDownloadAsset {
                    url: "https://github.com/lucascirille/shulkersync/releases/download/v0.2.0/shulkersync-macos-x86_64".to_string(),
                    sha256: "d".repeat(64),
                }),
                macos: None,
            },
        }
    }

    #[test]
    fn evaluates_semver_optional_and_mandatory_updates() -> Result<(), UpdateError> {
        // Same or older version -> None
        let same = sample_manifest("0.1.0", None);
        assert_eq!(evaluate_update_manifest(&same, "0.1.0", "linux", "x86_64")?, None);
        assert_eq!(evaluate_update_manifest(&same, "0.2.0", "linux", "x86_64")?, None);

        // Optional update (no min_required_version, or current >= min_required)
        let optional = sample_manifest("v0.2.0", Some("0.1.0"));
        let info = evaluate_update_manifest(&optional, "0.1.0", "windows", "x86_64")?
            .expect("update expected");
        assert_eq!(info.current_version, "0.1.0");
        assert_eq!(info.latest_version, "0.2.0");
        assert!(!info.mandatory);
        assert_eq!(info.sha256, "a".repeat(64));
        assert!(info.download_url.ends_with(".exe"));

        // Mandatory update (current < min_required_version)
        let mandatory = sample_manifest("0.3.0", Some("0.2.0"));
        let info_req = evaluate_update_manifest(&mandatory, "0.1.5", "macos", "aarch64")?
            .expect("mandatory update expected");
        assert!(info_req.mandatory);
        assert!(info_req.download_url.ends_with("macos-aarch64"));

        let info_mac_x64 = evaluate_update_manifest(&mandatory, "0.2.0", "macos", "x86_64")?
            .expect("optional update expected");
        assert!(!info_mac_x64.mandatory);
        assert!(info_mac_x64.download_url.ends_with("macos-x86_64"));

        Ok(())
    }

    #[test]
    fn rejects_unsupported_platform_schema_and_bad_sha256() {
        let manifest = sample_manifest("0.2.0", None);
        assert!(matches!(
            evaluate_update_manifest(&manifest, "0.1.0", "freebsd", "x86_64"),
            Err(UpdateError::UnsupportedPlatform { .. })
        ));

        let mut bad_schema = sample_manifest("0.2.0", None);
        bad_schema.schema_version = 99;
        assert!(matches!(
            evaluate_update_manifest(&bad_schema, "0.1.0", "linux", "x86_64"),
            Err(UpdateError::UnsupportedSchemaVersion { expected: 1, found: 99 })
        ));

        let mut bad_hash = sample_manifest("0.2.0", None);
        bad_hash.downloads.linux.as_mut().unwrap().sha256 = "not-a-sha256".to_string();
        assert!(matches!(
            evaluate_update_manifest(&bad_hash, "0.1.0", "linux", "x86_64"),
            Err(UpdateError::InvalidSha256(_))
        ));
    }

    async fn spawn_single_response_server(payload: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut req_buf = [0u8; 1024];
                let _ = socket.read(&mut req_buf).await;
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&payload).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}/shulkersync-bin")
    }

    #[tokio::test]
    async fn verifies_sha256_on_download_and_deletes_temp_on_mismatch()
    -> Result<(), Box<dyn std::error::Error>> {
        let payload = b"fake-shulkersync-release-binary-v0.2.0".to_vec();
        let good_sha256 = hex::encode(Sha256::digest(&payload));

        let client = reqwest::Client::new();
        let dir = tempdir()?;

        // 1. Valid SHA-256 succeeds
        let ok_url = spawn_single_response_server(payload.clone()).await;
        let ok_info = UpdateInfo {
            current_version: "0.1.0".to_string(),
            latest_version: "0.2.0".to_string(),
            mandatory: false,
            notes: String::new(),
            download_url: ok_url,
            sha256: good_sha256,
        };
        let mut last_progress = 0.0f32;
        let staged = download_and_verify_update(&client, dir.path(), &ok_info, |p| {
            last_progress = p;
        })
        .await?;
        assert!(staged.is_file());
        assert_eq!(std::fs::read(&staged)?, payload);
        assert!((last_progress - 1.0).abs() < f32::EPSILON);

        // 2. Mismatched SHA-256 fails and leaves no .part files behind
        let bad_dir = tempdir()?;
        let bad_url = spawn_single_response_server(payload).await;
        let bad_info = UpdateInfo {
            current_version: "0.1.0".to_string(),
            latest_version: "0.2.0".to_string(),
            mandatory: true,
            notes: String::new(),
            download_url: bad_url,
            sha256: "0".repeat(64),
        };
        let err = download_and_verify_update(&client, bad_dir.path(), &bad_info, |_| {})
            .await
            .expect_err("hash mismatch must abort");
        assert!(matches!(err, UpdateError::HashMismatch { .. }));
        assert_eq!(std::fs::read_dir(bad_dir.path())?.count(), 0);

        Ok(())
    }

    #[test]
    fn detects_read_only_nix_store_executable_paths() {
        assert!(is_nix_store_executable(Path::new(
            "/nix/store/abc123-shulkersync-0.1.4/bin/shulkersync"
        )));
        assert!(!is_nix_store_executable(Path::new(
            "/usr/local/bin/shulkersync"
        )));
        assert!(!is_nix_store_executable(Path::new(
            r"C:\Users\player\Downloads\shulkersync.exe"
        )));
    }
}
