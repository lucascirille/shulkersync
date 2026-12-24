//! Estrategia unificada de instalación headless de modloaders (**NeoForge**, **Fabric**,
//! **Forge** y **Vanilla**) según lo declarado por `manifest.json` (GoF: Strategy vía [`ModloaderSpec`]).
//!
//! Descarga el instalador oficial en caché atómicamente, garantiza `launcher_profiles.json`,
//! aplica `CREATE_NO_WINDOW` en Windows y transmite `stdout`/`stderr` sin bloqueos a la UI.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use serde_json::json;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::fs_util::{append_extension, write_atomic_async};
use crate::java::configure_background_command;
use crate::launcher::{LauncherMode, ResolvedLauncherTarget, STANDARD_PROFILES_FILE};
use crate::manifest::ModloaderSpec;
use crate::sync::Lockfile;

/// Versión estable fijada del instalador oficial de Fabric (`maven.fabricmc.net`).
pub const FABRIC_INSTALLER_VERSION: &str = "2.0.1";
const MAX_TAIL_LOG_LINES: usize = 20;

#[derive(Debug, Error)]
pub enum ModloaderError {
    #[error("versión de {loader} inválida: `{version}`")]
    InvalidVersion {
        loader: &'static str,
        version: String,
    },

    #[error("falta `mc_dir` requerido para instalar el modloader en modo {0}")]
    MissingMinecraftDir(LauncherMode),

    #[error("error de E/S en `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("error HTTP descargando el instalador desde `{url}`: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },

    #[error("no se pudo lanzar el instalador con `{java}`: {source}")]
    SpawnFailed {
        java: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("el instalador de {loader} {version} falló (código {exit_code:?}):\n{tail_logs}")]
    InstallerFailed {
        loader: &'static str,
        version: String,
        exit_code: Option<i32>,
        tail_logs: String,
    },
}

/// Resultado de la etapa de instalación del modloader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModloaderInstallOutcome {
    SkippedPrism,
    SkippedNotRequired,
    SkippedAlreadyInstalled,
    SkippedDisabled,
    Installed {
        version_id: String,
        installer_jar: PathBuf,
    },
}

/// Parámetros necesarios para verificar e instalar cualquier modloader soportado.
pub struct ModloaderInstallRequest<'a> {
    pub cache_dir: &'a Path,
    pub java_bin: &'a Path,
    pub target: &'a ResolvedLauncherTarget,
    pub minecraft_version: &'a str,
    pub modloader: &'a ModloaderSpec,
    pub previous_lockfile: Option<&'a Lockfile>,
    pub force_repair: bool,
}

fn validate_maven_segment(loader: &'static str, value: &str) -> Result<(), ModloaderError> {
    let trimmed = value.trim();
    let valid_chars = trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'));
    if trimmed.is_empty() || !valid_chars || trimmed.contains("..") {
        return Err(ModloaderError::InvalidVersion {
            loader,
            version: value.to_string(),
        });
    }
    Ok(())
}

/// Resuelve `(url_descarga, subcarpeta_cache, nombre_jar)` para el instalador oficial de cada modloader.
pub fn installer_artifact(
    mc_version: &str,
    spec: &ModloaderSpec,
) -> Result<Option<(String, &'static str, String)>, ModloaderError> {
    validate_maven_segment("Minecraft", mc_version)?;
    match spec {
        ModloaderSpec::Vanilla => Ok(None),
        ModloaderSpec::NeoForge(ver) => {
            validate_maven_segment("NeoForge", ver)?;
            Ok(Some((
                format!(
                    "https://maven.neoforged.net/releases/net/neoforged/neoforge/{ver}/neoforge-{ver}-installer.jar"
                ),
                "neoforge",
                format!("neoforge-{ver}-installer.jar"),
            )))
        }
        ModloaderSpec::Fabric(ver) => {
            validate_maven_segment("Fabric", ver)?;
            Ok(Some((
                format!(
                    "https://maven.fabricmc.net/net/fabricmc/fabric-installer/{FABRIC_INSTALLER_VERSION}/fabric-installer-{FABRIC_INSTALLER_VERSION}.jar"
                ),
                "fabric",
                format!("fabric-installer-{FABRIC_INSTALLER_VERSION}.jar"),
            )))
        }
        ModloaderSpec::Forge(ver) => {
            validate_maven_segment("Forge", ver)?;
            Ok(Some((
                format!(
                    "https://maven.minecraftforge.net/net/minecraftforge/forge/{mc_version}-{ver}/forge-{mc_version}-{ver}-installer.jar"
                ),
                "forge",
                format!("forge-{mc_version}-{ver}-installer.jar"),
            )))
        }
    }
}

/// Decide si corresponde ejecutar el instalador `.jar` headless para el modloader actual.
///
/// Se omite en Vanilla, en Prism/MultiMC (gestionado vía `mmc-pack.json`) o cuando el lockfile
/// coincide con la versión pedida Y la carpeta `versions/<version_id>` existe físicamente en disco.
#[must_use]
pub fn should_install_modloader(
    target: &ResolvedLauncherTarget,
    minecraft_version: &str,
    spec: &ModloaderSpec,
    previous_lockfile: Option<&Lockfile>,
    force_repair: bool,
) -> bool {
    if !spec.requires_installer() {
        return false;
    }

    if target.mode == LauncherMode::PrismInstance || !target.install_modloader {
        return false;
    }

    if force_repair {
        return true;
    }

    let lockfile_matches = previous_lockfile.is_some_and(|lock| {
        lock.minecraft_version == minecraft_version && lock.modloader_spec() == *spec
    });
    if !lockfile_matches {
        return true;
    }

    let version_id = spec.launcher_version_id(minecraft_version);
    let version_dir_exists = target
        .mc_dir
        .as_deref()
        .is_some_and(|mc_dir| mc_dir.join("versions").join(&version_id).is_dir());

    !version_dir_exists
}

/// Garantiza que `<mc_dir>/launcher_profiles.json` exista antes de correr instaladores NeoForge/Forge.
pub async fn ensure_launcher_profiles_exists(mc_dir: &Path) -> Result<bool, ModloaderError> {
    let profiles_path = mc_dir.join(STANDARD_PROFILES_FILE);
    if tokio::fs::try_exists(&profiles_path)
        .await
        .map_err(|source| ModloaderError::Io {
            path: profiles_path.clone(),
            source,
        })?
    {
        return Ok(false);
    }

    let minimal = json!({ "profiles": {} }).to_string();
    write_atomic_async(&profiles_path, minimal.as_bytes())
        .await
        .map_err(|(path, source)| ModloaderError::Io { path, source })?;

    Ok(true)
}

/// Construye el comando headless específico del modloader (con `CREATE_NO_WINDOW` en Windows).
pub fn build_modloader_command(
    java_bin: &Path,
    installer_jar: &Path,
    mc_dir: &Path,
    mc_version: &str,
    spec: &ModloaderSpec,
) -> Command {
    let mut cmd = Command::new(java_bin);
    cmd.arg("-Djava.awt.headless=true")
        .arg("-jar")
        .arg(installer_jar);

    match spec {
        ModloaderSpec::NeoForge(_) => {
            cmd.arg("--install-client").arg(mc_dir);
        }
        ModloaderSpec::Fabric(loader_ver) => {
            cmd.arg("client")
                .arg("-dir")
                .arg(mc_dir)
                .arg("-mcversion")
                .arg(mc_version)
                .arg("-loader")
                .arg(loader_ver)
                .arg("-noprofile");
        }
        ModloaderSpec::Forge(_) => {
            cmd.arg("--installClient").arg(mc_dir);
        }
        ModloaderSpec::Vanilla => {}
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    configure_background_command(&mut cmd);
    cmd
}

/// Descarga (si no está en caché) y ejecuta el instalador del modloader declarado por el manifiesto.
pub async fn ensure_modloader_installed<F>(
    client: &reqwest::Client,
    request: &ModloaderInstallRequest<'_>,
    on_log: F,
) -> Result<ModloaderInstallOutcome, ModloaderError>
where
    F: Fn(String) + Send + Sync + 'static,
{
    if !request.modloader.requires_installer() {
        return Ok(ModloaderInstallOutcome::SkippedNotRequired);
    }

    if request.target.mode == LauncherMode::PrismInstance {
        return Ok(ModloaderInstallOutcome::SkippedPrism);
    }

    if !request.target.install_modloader {
        return Ok(ModloaderInstallOutcome::SkippedDisabled);
    }

    if !should_install_modloader(
        request.target,
        request.minecraft_version,
        request.modloader,
        request.previous_lockfile,
        request.force_repair,
    ) {
        return Ok(ModloaderInstallOutcome::SkippedAlreadyInstalled);
    }

    let Some((url, cache_subdir, jar_name)) =
        installer_artifact(request.minecraft_version, request.modloader)?
    else {
        return Ok(ModloaderInstallOutcome::SkippedNotRequired);
    };

    let mc_dir = request
        .target
        .mc_dir
        .as_deref()
        .ok_or(ModloaderError::MissingMinecraftDir(request.target.mode))?;

    tokio::fs::create_dir_all(mc_dir)
        .await
        .map_err(|source| ModloaderError::Io {
            path: mc_dir.to_path_buf(),
            source,
        })?;

    // NeoForge y Forge exigen que exista `launcher_profiles.json` antes de `--installClient`.
    if matches!(
        request.modloader,
        ModloaderSpec::NeoForge(_) | ModloaderSpec::Forge(_)
    ) && ensure_launcher_profiles_exists(mc_dir).await?
    {
        on_log(format!(
            "Creado {STANDARD_PROFILES_FILE} mínimo en {}",
            mc_dir.display()
        ));
    }

    let loader_name = request.modloader.display_name();
    let loader_ver = request.modloader.version().unwrap_or_default();

    on_log(format!(
        "Descargando instalador de {loader_name} {loader_ver}..."
    ));
    let installer_jar = download_installer_atomic(
        client,
        request.cache_dir,
        cache_subdir,
        &jar_name,
        &url,
        request.force_repair,
    )
    .await?;

    on_log(format!(
        "Ejecutando instalador de {loader_name} {loader_ver} en {}...",
        mc_dir.display()
    ));

    let mut cmd = build_modloader_command(
        request.java_bin,
        &installer_jar,
        mc_dir,
        request.minecraft_version,
        request.modloader,
    );

    let mut child = cmd.spawn().map_err(|source| ModloaderError::SpawnFailed {
        java: request.java_bin.to_path_buf(),
        source,
    })?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let on_log = Arc::new(on_log);
    let tail_lines = Arc::new(Mutex::new(VecDeque::<String>::with_capacity(
        MAX_TAIL_LOG_LINES,
    )));

    let stdout_task = stdout.map(|out| {
        let log_cb = Arc::clone(&on_log);
        let tail = Arc::clone(&tail_lines);
        tokio::spawn(async move {
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                record_tail(&tail, &line);
                log_cb(line);
            }
        })
    });

    let stderr_task = stderr.map(|err_stream| {
        let log_cb = Arc::clone(&on_log);
        let tail = Arc::clone(&tail_lines);
        tokio::spawn(async move {
            let mut lines = BufReader::new(err_stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let formatted = format!("[stderr] {line}");
                record_tail(&tail, &formatted);
                log_cb(formatted);
            }
        })
    });

    let status = child.wait().await.map_err(|source| ModloaderError::Io {
        path: request.java_bin.to_path_buf(),
        source,
    })?;

    if let Some(handle) = stdout_task {
        let _ = handle.await;
    }
    if let Some(handle) = stderr_task {
        let _ = handle.await;
    }

    if !status.success() {
        let collected = tail_lines
            .lock()
            .map(|guard| guard.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default();
        return Err(ModloaderError::InstallerFailed {
            loader: loader_name,
            version: loader_ver.to_string(),
            exit_code: status.code(),
            tail_logs: collected,
        });
    }

    Ok(ModloaderInstallOutcome::Installed {
        version_id: request
            .modloader
            .launcher_version_id(request.minecraft_version),
        installer_jar,
    })
}

async fn download_installer_atomic(
    client: &reqwest::Client,
    cache_dir: &Path,
    subdir: &str,
    jar_name: &str,
    url: &str,
    force_redownload: bool,
) -> Result<PathBuf, ModloaderError> {
    let dir = cache_dir.join(subdir);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|source| ModloaderError::Io {
            path: dir.clone(),
            source,
        })?;

    let dest_path = dir.join(jar_name);
    if !force_redownload
        && tokio::fs::try_exists(&dest_path)
            .await
            .map_err(|source| ModloaderError::Io {
                path: dest_path.clone(),
                source,
            })?
    {
        return Ok(dest_path);
    }

    let part_path = append_extension(&dest_path, ".part");
    let download_res = stream_download(client, url, &part_path).await;
    if let Err(err) = download_res {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(err);
    }

    tokio::fs::rename(&part_path, &dest_path)
        .await
        .map_err(|source| ModloaderError::Io {
            path: dest_path.clone(),
            source,
        })?;

    Ok(dest_path)
}

async fn stream_download(
    client: &reqwest::Client,
    url: &str,
    part_path: &Path,
) -> Result<(), ModloaderError> {
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|source| ModloaderError::Http {
            url: url.to_string(),
            source,
        })?;

    let mut file = tokio::fs::File::create(part_path)
        .await
        .map_err(|source| ModloaderError::Io {
            path: part_path.to_path_buf(),
            source,
        })?;

    while let Some(chunk) = response.chunk().await.map_err(|source| ModloaderError::Http {
        url: url.to_string(),
        source,
    })? {
        file.write_all(&chunk)
            .await
            .map_err(|source| ModloaderError::Io {
                path: part_path.to_path_buf(),
                source,
            })?;
    }

    file.flush().await.map_err(|source| ModloaderError::Io {
        path: part_path.to_path_buf(),
        source,
    })?;
    file.sync_all().await.map_err(|source| ModloaderError::Io {
        path: part_path.to_path_buf(),
        source,
    })?;

    Ok(())
}

fn record_tail(buffer: &Arc<Mutex<VecDeque<String>>>, line: &str) {
    if let Ok(mut guard) = buffer.lock() {
        if guard.len() >= MAX_TAIL_LOG_LINES {
            guard.pop_front();
        }
        guard.push_back(line.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    #[test]
    fn builds_official_urls_for_all_modloaders_and_rejects_unsafe_versions()
    -> Result<(), ModloaderError> {
        assert!(installer_artifact("1.21.1", &ModloaderSpec::Vanilla)?.is_none());

        let (nf_url, nf_dir, nf_jar) =
            installer_artifact("1.21.1", &ModloaderSpec::NeoForge("21.1.268".to_string()))?
                .expect("neoforge artifact");
        assert_eq!(
            nf_url,
            "https://maven.neoforged.net/releases/net/neoforged/neoforge/21.1.268/neoforge-21.1.268-installer.jar"
        );
        assert_eq!(nf_dir, "neoforge");
        assert_eq!(nf_jar, "neoforge-21.1.268-installer.jar");

        let (fab_url, fab_dir, _) =
            installer_artifact("1.21.1", &ModloaderSpec::Fabric("0.16.10".to_string()))?
                .expect("fabric artifact");
        assert!(fab_url.contains("maven.fabricmc.net/net/fabricmc/fabric-installer/"));
        assert_eq!(fab_dir, "fabric");

        let (forge_url, forge_dir, forge_jar) =
            installer_artifact("1.21.1", &ModloaderSpec::Forge("52.0.18".to_string()))?
                .expect("forge artifact");
        assert_eq!(
            forge_url,
            "https://maven.minecraftforge.net/net/minecraftforge/forge/1.21.1-52.0.18/forge-1.21.1-52.0.18-installer.jar"
        );
        assert_eq!(forge_dir, "forge");
        assert_eq!(forge_jar, "forge-1.21.1-52.0.18-installer.jar");

        assert!(
            installer_artifact("1.21.1", &ModloaderSpec::Fabric("../evil".to_string())).is_err()
        );
        Ok(())
    }

    #[test]
    fn builds_headless_commands_for_neoforge_fabric_and_forge() {
        let java = Path::new("/opt/jdk/bin/java");
        let jar = Path::new("/tmp/installer.jar");
        let mc_dir = Path::new("/tmp/.minecraft");

        let fab_cmd = build_modloader_command(
            java,
            jar,
            mc_dir,
            "1.21.1",
            &ModloaderSpec::Fabric("0.16.10".to_string()),
        );
        let fab_args: Vec<String> = fab_cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            fab_args,
            vec![
                "-Djava.awt.headless=true",
                "-jar",
                "/tmp/installer.jar",
                "client",
                "-dir",
                "/tmp/.minecraft",
                "-mcversion",
                "1.21.1",
                "-loader",
                "0.16.10",
                "-noprofile"
            ]
        );

        let forge_cmd = build_modloader_command(
            java,
            jar,
            mc_dir,
            "1.21.1",
            &ModloaderSpec::Forge("52.0.18".to_string()),
        );
        let forge_args: Vec<String> = forge_cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            forge_args,
            vec![
                "-Djava.awt.headless=true",
                "-jar",
                "/tmp/installer.jar",
                "--installClient",
                "/tmp/.minecraft"
            ]
        );
    }

    #[test]
    fn should_install_checks_loader_version_and_physical_version_dir()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let mc_dir = dir.path().to_path_buf();
        let target = ResolvedLauncherTarget {
            mode: LauncherMode::Standard,
            root_dir: mc_dir.clone(),
            mc_dir: Some(mc_dir.clone()),
            game_dir: mc_dir.join("instances/test"),
            install_modloader: true,
        };
        let fabric = ModloaderSpec::Fabric("0.16.10".to_string());
        let lock = Lockfile {
            schema_version: 1,
            server_slug: "test".to_string(),
            minecraft_version: "1.21.1".to_string(),
            modloader: Some(crate::manifest::ModloaderKind::Fabric),
            modloader_version: Some("0.16.10".to_string()),
            neoforge_version: None,
            enabled_categories: vec![],
            disabled_optional_files: vec![],
            enabled_optional_files: vec![],
            keybind_history: BTreeMap::new(),
            files: BTreeMap::new(),
        };

        // Vanilla never installs
        assert!(!should_install_modloader(
            &target,
            "1.21.1",
            &ModloaderSpec::Vanilla,
            None,
            false
        ));

        // Lockfile matches, but physical folder missing -> must install
        assert!(should_install_modloader(
            &target,
            "1.21.1",
            &fabric,
            Some(&lock),
            false
        ));

        // Create physical version dir -> skips unless force_repair
        std::fs::create_dir_all(mc_dir.join("versions/fabric-loader-0.16.10-1.21.1"))?;
        assert!(!should_install_modloader(
            &target,
            "1.21.1",
            &fabric,
            Some(&lock),
            false
        ));
        assert!(should_install_modloader(
            &target,
            "1.21.1",
            &fabric,
            Some(&lock),
            true
        ));
        Ok(())
    }
}
