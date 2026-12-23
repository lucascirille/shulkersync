use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use serde_json::json;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::java::configure_background_command;
use crate::launcher::{
    LauncherMode, ResolvedLauncherTarget, STANDARD_PROFILES_FILE, neoforge_version_id,
};
use crate::sync::Lockfile;

const MAX_TAIL_LOG_LINES: usize = 20;

#[derive(Debug, Error)]
pub enum NeoForgeError {
    #[error("invalid NeoForge version `{0}`")]
    InvalidVersion(String),

    #[error("missing `mc_dir` required to run NeoForge installer for mode {0}")]
    MissingMinecraftDir(LauncherMode),

    #[error("I/O error accessing `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("HTTP error downloading NeoForge installer from `{url}`: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },

    #[error("failed to spawn NeoForge installer with `{java}`: {source}")]
    SpawnFailed {
        java: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("NeoForge {version} installer exited with code {exit_code:?}:\n{tail_logs}")]
    InstallerFailed {
        version: String,
        exit_code: Option<i32>,
        tail_logs: String,
    },
}

/// Outcome of the NeoForge installation step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NeoForgeInstallOutcome {
    SkippedPrism,
    SkippedNotRequired,
    SkippedAlreadyInstalled,
    SkippedDisabled,
    Installed { installer_jar: PathBuf },
}

/// Builds the official NeoForged Maven installer URL for `version`.
pub fn neoforge_installer_url(version: &str) -> Result<String, NeoForgeError> {
    validate_neoforge_version(version)?;
    Ok(format!(
        "https://maven.neoforged.net/releases/net/neoforged/neoforge/{version}/neoforge-{version}-installer.jar"
    ))
}

fn validate_neoforge_version(version: &str) -> Result<(), NeoForgeError> {
    let trimmed = version.trim();
    let valid_chars = trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'));

    if trimmed.is_empty() || !valid_chars || trimmed.contains("..") {
        return Err(NeoForgeError::InvalidVersion(version.to_string()));
    }
    Ok(())
}

/// Decides whether the headless NeoForge `.jar` installer needs to run.
///
/// Always skipped when the manifest does not request NeoForge (`None`),
/// for [`LauncherMode::PrismInstance`] (Prism manages NeoForge via `mmc-pack.json`),
/// or when `target.install_neoforge == false`.
/// Otherwise skipped only when `force_repair == false`, `previous_lockfile` records the exact
/// `desired_neoforge_version`, AND `<mc_dir>/versions/neoforge-<ver>` physically exists on disk.
#[must_use]
pub fn should_install_neoforge(
    target: &ResolvedLauncherTarget,
    desired_neoforge_version: Option<&str>,
    previous_lockfile: Option<&Lockfile>,
    force_repair: bool,
) -> bool {
    let Some(version) = desired_neoforge_version else {
        return false;
    };

    if target.mode == LauncherMode::PrismInstance || !target.install_neoforge {
        return false;
    }

    if force_repair {
        return true;
    }

    let lockfile_matches = previous_lockfile
        .is_some_and(|lock| lock.neoforge_version.as_deref() == Some(version));
    if !lockfile_matches {
        return true;
    }

    let version_dir_exists = target.mc_dir.as_deref().is_some_and(|mc_dir| {
        mc_dir
            .join("versions")
            .join(neoforge_version_id(version))
            .is_dir()
    });

    !version_dir_exists
}

/// Ensures `<mc_dir>/launcher_profiles.json` exists before invoking the NeoForge installer.
///
/// Creates a minimal `{"profiles":{}}` file atomically if missing. Returns `Ok(true)` if created,
/// or `Ok(false)` if it already existed untouched.
pub async fn ensure_launcher_profiles_exists(mc_dir: &Path) -> Result<bool, NeoForgeError> {
    let profiles_path = mc_dir.join(STANDARD_PROFILES_FILE);
    if tokio::fs::try_exists(&profiles_path)
        .await
        .map_err(|source| NeoForgeError::Io {
            path: profiles_path.clone(),
            source,
        })?
    {
        return Ok(false);
    }

    tokio::fs::create_dir_all(mc_dir)
        .await
        .map_err(|source| NeoForgeError::Io {
            path: mc_dir.to_path_buf(),
            source,
        })?;

    let tmp_path = append_extension(&profiles_path, ".tmp");
    let minimal = json!({ "profiles": {} }).to_string();
    {
        let mut file =
            tokio::fs::File::create(&tmp_path)
                .await
                .map_err(|source| NeoForgeError::Io {
                    path: tmp_path.clone(),
                    source,
                })?;
        file.write_all(minimal.as_bytes())
            .await
            .map_err(|source| NeoForgeError::Io {
                path: tmp_path.clone(),
                source,
            })?;
        file.flush().await.map_err(|source| NeoForgeError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        file.sync_all().await.map_err(|source| NeoForgeError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }

    tokio::fs::rename(&tmp_path, &profiles_path)
        .await
        .map_err(|source| NeoForgeError::Io {
            path: profiles_path,
            source,
        })?;

    Ok(true)
}

/// Downloads the NeoForge installer `.jar` atomically into `<cache_dir>/neoforge/`.
/// Reuses an existing cached installer unless `force_redownload == true`.
pub async fn download_neoforge_installer(
    client: &reqwest::Client,
    cache_dir: &Path,
    version: &str,
    force_redownload: bool,
) -> Result<PathBuf, NeoForgeError> {
    let url = neoforge_installer_url(version)?;
    let neoforge_cache = cache_dir.join("neoforge");
    tokio::fs::create_dir_all(&neoforge_cache)
        .await
        .map_err(|source| NeoForgeError::Io {
            path: neoforge_cache.clone(),
            source,
        })?;

    let dest_path = neoforge_cache.join(format!("neoforge-{version}-installer.jar"));
    if !force_redownload
        && tokio::fs::try_exists(&dest_path)
            .await
            .map_err(|source| NeoForgeError::Io {
                path: dest_path.clone(),
                source,
            })?
    {
        return Ok(dest_path);
    }

    let part_path = append_extension(&dest_path, ".part");
    let download_res = stream_download(client, &url, &part_path).await;
    if let Err(err) = download_res {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(err);
    }

    tokio::fs::rename(&part_path, &dest_path)
        .await
        .map_err(|source| NeoForgeError::Io {
            path: dest_path.clone(),
            source,
        })?;

    Ok(dest_path)
}

async fn stream_download(
    client: &reqwest::Client,
    url: &str,
    part_path: &Path,
) -> Result<(), NeoForgeError> {
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|source| NeoForgeError::Http {
            url: url.to_string(),
            source,
        })?;

    let mut file = tokio::fs::File::create(part_path)
        .await
        .map_err(|source| NeoForgeError::Io {
            path: part_path.to_path_buf(),
            source,
        })?;

    while let Some(chunk) = response.chunk().await.map_err(|source| NeoForgeError::Http {
        url: url.to_string(),
        source,
    })? {
        file.write_all(&chunk)
            .await
            .map_err(|source| NeoForgeError::Io {
                path: part_path.to_path_buf(),
                source,
            })?;
    }

    file.flush().await.map_err(|source| NeoForgeError::Io {
        path: part_path.to_path_buf(),
        source,
    })?;
    file.sync_all().await.map_err(|source| NeoForgeError::Io {
        path: part_path.to_path_buf(),
        source,
    })?;

    Ok(())
}

/// Builds the headless NeoForge installer [`Command`] (`java -jar <installer> --install-client <mc_dir>`)
/// with `CREATE_NO_WINDOW` applied on Windows.
pub fn build_neoforge_command(java_bin: &Path, installer_jar: &Path, mc_dir: &Path) -> Command {
    let mut cmd = Command::new(java_bin);
    cmd.arg("-jar")
        .arg(installer_jar)
        .arg("--install-client")
        .arg(mc_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_background_command(&mut cmd);
    cmd
}

/// Executes `<java_bin> -jar <installer_jar> --install-client <mc_dir>`, streaming both `stdout`
/// and `stderr` lines to `on_log`.
pub async fn run_neoforge_installer<F>(
    java_bin: &Path,
    installer_jar: &Path,
    mc_dir: &Path,
    version: &str,
    on_log: &F,
) -> Result<(), NeoForgeError>
where
    F: Fn(String) + Send + Sync,
{
    let mut cmd = build_neoforge_command(java_bin, installer_jar, mc_dir);
    let mut child = cmd.spawn().map_err(|source| NeoForgeError::SpawnFailed {
        java: java_bin.to_path_buf(),
        source,
    })?;

    let tail = Arc::new(Mutex::new(VecDeque::<String>::with_capacity(
        MAX_TAIL_LOG_LINES,
    )));

    let stdout_task = async {
        if let Some(stdout) = child.stdout.take() {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                push_tail(&tail, &line);
                on_log(line);
            }
        }
    };

    let stderr_task = async {
        if let Some(stderr) = child.stderr.take() {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                push_tail(&tail, &line);
                on_log(line);
            }
        }
    };

    tokio::join!(stdout_task, stderr_task);

    let status = child.wait().await.map_err(|source| NeoForgeError::Io {
        path: java_bin.to_path_buf(),
        source,
    })?;

    if !status.success() {
        let tail_logs = tail
            .lock()
            .map(|guard| guard.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default();
        return Err(NeoForgeError::InstallerFailed {
            version: version.to_string(),
            exit_code: status.code(),
            tail_logs,
        });
    }

    Ok(())
}

/// Parameters for [`ensure_neoforge_installed`].
#[derive(Debug, Clone, Copy)]
pub struct NeoForgeInstallRequest<'a> {
    pub cache_dir: &'a Path,
    pub java_bin: &'a Path,
    pub target: &'a ResolvedLauncherTarget,
    pub neoforge_version: Option<&'a str>,
    pub previous_lockfile: Option<&'a Lockfile>,
    pub force_repair: bool,
}

/// Orchestrates the full NeoForge step: skip checks, pre-condition `launcher_profiles.json`,
/// installer download, and headless execution.
pub async fn ensure_neoforge_installed<F>(
    client: &reqwest::Client,
    request: &NeoForgeInstallRequest<'_>,
    on_log: F,
) -> Result<NeoForgeInstallOutcome, NeoForgeError>
where
    F: Fn(String) + Send + Sync,
{
    let Some(neoforge_version) = request.neoforge_version else {
        return Ok(NeoForgeInstallOutcome::SkippedNotRequired);
    };
    if request.target.mode == LauncherMode::PrismInstance {
        return Ok(NeoForgeInstallOutcome::SkippedPrism);
    }
    if !request.target.install_neoforge {
        return Ok(NeoForgeInstallOutcome::SkippedDisabled);
    }
    if !should_install_neoforge(
        request.target,
        Some(neoforge_version),
        request.previous_lockfile,
        request.force_repair,
    ) {
        on_log(format!(
            "NeoForge {neoforge_version} ya instalado y registrado en el lockfile; omitiendo reinstalación."
        ));
        return Ok(NeoForgeInstallOutcome::SkippedAlreadyInstalled);
    }

    let mc_dir = request
        .target
        .mc_dir
        .as_deref()
        .ok_or(NeoForgeError::MissingMinecraftDir(request.target.mode))?;

    if ensure_launcher_profiles_exists(mc_dir).await? {
        on_log(format!(
            "Creado launcher_profiles.json mínimo en {}",
            mc_dir.display()
        ));
    }

    on_log(format!(
        "Descargando instalador de NeoForge {neoforge_version}..."
    ));
    let installer_jar = download_neoforge_installer(
        client,
        request.cache_dir,
        neoforge_version,
        request.force_repair,
    )
    .await?;

    on_log(format!(
        "Instalando NeoForge {neoforge_version} en {}...",
        mc_dir.display()
    ));
    run_neoforge_installer(
        request.java_bin,
        &installer_jar,
        mc_dir,
        neoforge_version,
        &on_log,
    )
    .await?;

    Ok(NeoForgeInstallOutcome::Installed { installer_jar })
}

fn push_tail(tail: &Arc<Mutex<VecDeque<String>>>, line: &str) {
    if let Ok(mut guard) = tail.lock() {
        if guard.len() >= MAX_TAIL_LOG_LINES {
            guard.pop_front();
        }
        guard.push_back(line.to_string());
    }
}

fn append_extension(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    fn sample_lockfile(neoforge_version: Option<&str>) -> Lockfile {
        Lockfile {
            schema_version: 1,
            server_slug: "test-server".to_string(),
            minecraft_version: "1.21.1".to_string(),
            neoforge_version: neoforge_version.map(ToOwned::to_owned),
            enabled_categories: vec![],
            disabled_optional_files: vec![],
            enabled_optional_files: vec![],
            files: BTreeMap::new(),
        }
    }

    fn sample_target(mode: LauncherMode, install_neoforge: bool) -> ResolvedLauncherTarget {
        ResolvedLauncherTarget {
            mode,
            root_dir: PathBuf::from("/tmp/mc"),
            mc_dir: install_neoforge.then(|| PathBuf::from("/tmp/mc")),
            game_dir: PathBuf::from("/tmp/mc/instances/test-server"),
            install_neoforge,
        }
    }

    #[test]
    fn builds_and_validates_neoforge_maven_url() -> Result<(), NeoForgeError> {
        assert_eq!(
            neoforge_installer_url("21.1.268")?,
            "https://maven.neoforged.net/releases/net/neoforged/neoforge/21.1.268/neoforge-21.1.268-installer.jar"
        );

        assert!(matches!(
            neoforge_installer_url("../evil"),
            Err(NeoForgeError::InvalidVersion(_))
        ));
        assert!(matches!(
            neoforge_installer_url(""),
            Err(NeoForgeError::InvalidVersion(_))
        ));

        Ok(())
    }

    #[test]
    fn should_install_respects_prism_lockfile_disk_presence_and_force_repair()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let prism = sample_target(LauncherMode::PrismInstance, false);
        assert!(!should_install_neoforge(&prism, Some("21.1.268"), None, false));
        assert!(!should_install_neoforge(&prism, Some("21.1.268"), None, true));

        let standard = ResolvedLauncherTarget {
            mode: LauncherMode::Standard,
            root_dir: dir.path().to_path_buf(),
            mc_dir: Some(dir.path().to_path_buf()),
            game_dir: dir.path().join("instances/test-server"),
            install_neoforge: true,
        };
        // Manifest without NeoForge -> never installs NeoForge
        assert!(!should_install_neoforge(&standard, None, None, false));
        assert!(!should_install_neoforge(&standard, None, None, true));

        // No previous lockfile -> must install
        assert!(should_install_neoforge(&standard, Some("21.1.268"), None, false));

        // Same version in lockfile, but versions/neoforge-21.1.268 missing on disk -> must install
        let same_lock = sample_lockfile(Some("21.1.268"));
        assert!(should_install_neoforge(
            &standard,
            Some("21.1.268"),
            Some(&same_lock),
            false
        ));

        // Once versions/neoforge-21.1.268 exists on disk -> skip unless force_repair == true
        std::fs::create_dir_all(dir.path().join("versions/neoforge-21.1.268"))?;
        assert!(!should_install_neoforge(
            &standard,
            Some("21.1.268"),
            Some(&same_lock),
            false
        ));
        assert!(should_install_neoforge(
            &standard,
            Some("21.1.268"),
            Some(&same_lock),
            true
        ));

        // Different version in lockfile -> must install
        let old_lock = sample_lockfile(Some("21.1.200"));
        assert!(should_install_neoforge(
            &standard,
            Some("21.1.268"),
            Some(&old_lock),
            false
        ));

        Ok(())
    }

    #[tokio::test]
    async fn creates_minimal_launcher_profiles_only_when_missing()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let mc_dir = dir.path();
        let profiles_path = mc_dir.join(STANDARD_PROFILES_FILE);

        assert!(!profiles_path.exists());
        let created = ensure_launcher_profiles_exists(mc_dir).await?;
        assert!(created);
        assert!(profiles_path.is_file());
        assert!(!mc_dir.join("launcher_profiles.json.tmp").exists());

        let parsed: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(&profiles_path).await?)?;
        assert_eq!(parsed, json!({ "profiles": {} }));

        // Overwrite with custom content and verify subsequent call does NOT overwrite it.
        let custom = r#"{"profiles":{"keep":{"name":"Keep"}}}"#;
        tokio::fs::write(&profiles_path, custom).await?;
        let created_again = ensure_launcher_profiles_exists(mc_dir).await?;
        assert!(!created_again);
        assert_eq!(tokio::fs::read_to_string(&profiles_path).await?, custom);

        Ok(())
    }

    #[test]
    fn builds_headless_neoforge_command_with_expected_args() {
        let cmd = build_neoforge_command(
            Path::new("/opt/java/bin/java"),
            Path::new("/cache/neoforge-21.1.268-installer.jar"),
            Path::new("/home/player/.minecraft"),
        );
        let std_cmd = cmd.as_std();
        assert_eq!(std_cmd.get_program(), "/opt/java/bin/java");
        let args: Vec<&std::ffi::OsStr> = std_cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                "-jar",
                "/cache/neoforge-21.1.268-installer.jar",
                "--install-client",
                "/home/player/.minecraft",
            ]
        );
    }
}
