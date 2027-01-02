//! Detección multi-launcher, resolución de rutas y edición segura de configuraciones.
//!
//! Usa [`LauncherMode`] como estrategia estática (GoF: Strategy vía enum en Rust) para adaptar
//! el aislamiento de archivos, la instalación de NeoForge y las mutaciones JSON/properties
//! según el launcher (`PrismInstance`, `TLauncher`, `Standard`, `Generic`).

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sysinfo::{ProcessRefreshKind, RefreshKind, System, UpdateKind};
use thiserror::Error;

use crate::config::LOCKFILE_NAME;
use crate::fs_util::write_atomic_sync;
use crate::manifest::{Manifest, ModloaderSpec};
use crate::memory::{
    GENERATIONAL_ZGC_MIN_JAVA, RamAllocation, ResolvedJvmArgs,
    apply_java_args_with_gc, apply_java_args_with_tail, apply_prism_jvm_args_with_gc,
    apply_prism_jvm_args_with_tail,
};

pub const PRISM_PACK_FILE: &str = "mmc-pack.json";
pub const PRISM_INSTANCE_CFG_FILE: &str = "instance.cfg";
pub const PRISM_ROOT_CFG_FILE: &str = "prismlauncher.cfg";
pub const MULTIMC_ROOT_CFG_FILE: &str = "multimc.cfg";
pub const TLAUNCHER_PROFILES_FILE: &str = "TlauncherProfiles.json";
pub const TLAUNCHER_ADDITIONAL_FILE: &str = "TLauncherAdditional.json";
pub const TLAUNCHER_PROPERTIES_FILE: &str = "tlauncher-2.0.properties";
pub const STANDARD_PROFILES_FILE: &str = "launcher_profiles.json";
pub const DEFAULT_STANDARD_JAVA_ARGS: &str = "-Xmx4G -XX:+UnlockExperimentalVMOptions -XX:+UseG1GC -XX:G1NewSizePercent=20 -XX:G1ReservePercent=20 -XX:MaxGCPauseMillis=50 -XX:G1HeapRegionSize=32M";

#[derive(Debug, Error)]
pub enum LauncherError {
    #[error("I/O error accessing `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse or serialize JSON at `{path}`: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("unexpected JSON structure in `{path}`: {reason}")]
    InvalidJsonStructure { path: PathBuf, reason: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LauncherMode {
    PrismInstance,
    TLauncher,
    Standard,
    Generic,
}

impl LauncherMode {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::PrismInstance => "Prism / MultiMC",
            Self::TLauncher => "TLauncher",
            Self::Standard => "Launcher Oficial",
            Self::Generic => "Carpeta Genérica",
        }
    }

    #[must_use]
    pub const fn all() -> [Self; 4] {
        [
            Self::PrismInstance,
            Self::TLauncher,
            Self::Standard,
            Self::Generic,
        ]
    }
}

impl fmt::Display for LauncherMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Concrete paths and modloader installation policy resolved for a chosen launcher folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLauncherTarget {
    pub mode: LauncherMode,
    pub root_dir: PathBuf,
    pub mc_dir: Option<PathBuf>,
    pub game_dir: PathBuf,
    pub install_modloader: bool,
}

/// An installed launcher candidate discovered on this machine, ranked by activity and existing sync state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedLauncher {
    pub mode: LauncherMode,
    pub path: PathBuf,
    pub last_activity_secs: u64,
    pub has_existing_sync: bool,
}

/// Minimum mtime difference (seconds) required to consider one launcher clearly more active than
/// stale leftover marker files from another launcher in the same `.minecraft` directory.
const STALE_LAUNCHER_DIFF_SECS: u64 = 60;

/// Determina si una línea de comandos de proceso corresponde a una instancia activa del juego
/// Minecraft (Vanilla, NeoForge, Forge, Fabric, Prism, Launcher Oficial o TLauncher), sin falsos
/// positivos con launchers abiertos, IDEs ni instaladores de modloader (`--install-client`).
#[must_use]
pub fn is_minecraft_process_cmdline(process_name: &str, args: &[&str]) -> bool {
    let lower_name = process_name.trim().to_ascii_lowercase();
    let is_java = matches!(
        lower_name.as_str(),
        "java" | "javaw" | "java.exe" | "javaw.exe"
    );
    if !is_java {
        return false;
    }

    let mut has_game_dir = false;
    let mut has_access_token = false;
    let mut has_asset_index = false;
    let mut has_version = false;

    for &arg in args {
        if arg == "--install-client" || arg == "--installClient" {
            return false;
        }
        if arg.contains("net.minecraft.client.main.Main")
            || arg.contains("cpw.mods.bootstraplauncher.BootstrapLauncher")
            || arg.contains("net.fabricmc.loader.impl.launch.knot.KnotClient")
            || arg.contains("org.prismlauncher.EntryPoint")
            || arg.contains("org.multimc.EntryPoint")
        {
            return true;
        }
        if arg == "--gameDir" {
            has_game_dir = true;
        } else if arg == "--accessToken" {
            has_access_token = true;
        } else if arg == "--assetIndex" {
            has_asset_index = true;
        } else if arg == "--version" {
            has_version = true;
        }
    }

    (has_game_dir && has_access_token) || (has_asset_index && has_version)
}

/// Comprueba si hay alguna instancia de Minecraft ejecutándose actualmente en el sistema.
///
/// Evita errores de archivos bloqueados (`mods/*.jar` en Windows) y evita que Minecraft pise
/// `options.txt` al cerrarse si el jugador intenta actualizar mientras el juego está abierto.
#[must_use]
pub fn is_minecraft_running() -> bool {
    let refresh = RefreshKind::nothing()
        .with_processes(ProcessRefreshKind::nothing().with_cmd(UpdateKind::OnlyIfNotSet));
    let Ok(sys) = System::new_with_specifics(refresh) else {
        return false;
    };
    sys.processes().values().any(|proc_info| {
        let name = proc_info.name().to_string_lossy();
        let owned_args: Vec<String> = proc_info
            .cmd()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
        is_minecraft_process_cmdline(&name, &arg_refs)
    })
}

/// Returns `true` if `path` is a Prism/MultiMC instance directory (`mmc-pack.json` or `instance.cfg`).
#[must_use]
pub fn is_prism_instance_dir(path: &Path) -> bool {
    path.join(PRISM_PACK_FILE).is_file() || path.join(PRISM_INSTANCE_CFG_FILE).is_file()
}

/// Returns `true` if `path` is a Prism Launcher / MultiMC root data directory (`prismlauncher.cfg` / `multimc.cfg`).
#[must_use]
pub fn is_prism_root_dir(path: &Path) -> bool {
    !is_prism_instance_dir(path)
        && (path.join(PRISM_ROOT_CFG_FILE).is_file() || path.join(MULTIMC_ROOT_CFG_FILE).is_file())
}

/// If `path` is `<prism_instance>/minecraft` or `<prism_instance>/.minecraft`, returns `<prism_instance>`.
#[must_use]
pub fn prism_parent_instance_dir(path: &Path) -> Option<PathBuf> {
    let dir_name = path.file_name()?.to_str()?;
    if dir_name != "minecraft" && dir_name != ".minecraft" {
        return None;
    }
    let parent = path.parent()?;
    is_prism_instance_dir(parent).then(|| parent.to_path_buf())
}

/// Detects the launcher mode for a chosen directory:
/// 1. `PrismInstance` (`mmc-pack.json`, `instance.cfg`, child `minecraft/` of a Prism instance, or Prism root)
/// 2. `TLauncher` vs `Standard`:
///    - If both TLauncher markers and `launcher_profiles.json` coexist in the same `.minecraft` folder,
///      prefers `Standard` when Official Launcher activity is clearly more recent than leftover TLauncher files
///      (`> 60s` newer); otherwise prefers `TLauncher` (matching strict priority order on ties).
/// 3. `Generic` (any other directory)
#[must_use]
pub fn detect_launcher_mode(path: &Path) -> LauncherMode {
    if is_prism_instance_dir(path)
        || prism_parent_instance_dir(path).is_some()
        || is_prism_root_dir(path)
    {
        return LauncherMode::PrismInstance;
    }

    let tlauncher_activity = tlauncher_dir_activity_secs(path, None);
    let standard_activity = standard_launcher_activity_secs(path);

    match (tlauncher_activity, standard_activity) {
        (Some(tl_mtime), Some(std_mtime)) => {
            if std_mtime > tl_mtime.saturating_add(STALE_LAUNCHER_DIFF_SECS) {
                LauncherMode::Standard
            } else {
                LauncherMode::TLauncher
            }
        }
        (Some(_), None) => LauncherMode::TLauncher,
        (None, Some(_)) => LauncherMode::Standard,
        (None, None) => LauncherMode::Generic,
    }
}

fn file_mtime_secs(path: &Path) -> u64 {
    fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs())
}

fn tlauncher_dir_activity_secs(mc_dir: &Path, props_path: Option<&Path>) -> Option<u64> {
    let profiles = mc_dir.join(TLAUNCHER_PROFILES_FILE);
    let additional = mc_dir.join(TLAUNCHER_ADDITIONAL_FILE);
    let has_dir_markers = profiles.is_file() || additional.is_file();

    let props_targets_dir = props_path
        .filter(|p| p.is_file())
        .and_then(|p| read_tlauncher_property(p, "minecraft.gamedir"))
        .map(PathBuf::from)
        .is_some_and(|configured| configured == mc_dir);

    let has_props_backed_layout = props_targets_dir
        && mc_dir.is_dir()
        && (mc_dir.join("versions").is_dir() || mc_dir.join(STANDARD_PROFILES_FILE).is_file());

    if !has_dir_markers && !has_props_backed_layout {
        return None;
    }

    let mut latest = 0u64;
    for candidate in [profiles, additional] {
        if candidate.is_file() {
            latest = latest.max(file_mtime_secs(&candidate));
        }
    }
    if props_targets_dir
        && let Some(props) = props_path
        && props.is_file()
    {
        latest = latest.max(file_mtime_secs(props));
    }
    Some(latest)
}

fn standard_launcher_activity_secs(mc_dir: &Path) -> Option<u64> {
    let profiles = mc_dir.join(STANDARD_PROFILES_FILE);
    if !profiles.is_file() {
        return None;
    }

    let mut latest = file_mtime_secs(&profiles);
    for extra in [
        "launcher_settings.json",
        "launcher_accounts.json",
        "launcher_msa_credentials.bin",
        "launcher_log.txt",
    ] {
        let p = mc_dir.join(extra);
        if p.is_file() {
            latest = latest.max(file_mtime_secs(&p));
        }
    }
    Some(latest)
}

fn prism_root_activity_secs(prism_dir: &Path) -> Option<u64> {
    let has_root_cfg = is_prism_root_dir(prism_dir);
    let instances_dir = prism_dir.join("instances");
    let mut has_valid_instance = false;
    let mut latest = 0u64;

    for marker in [
        PRISM_ROOT_CFG_FILE,
        MULTIMC_ROOT_CFG_FILE,
        "accounts.json",
        "metacache",
    ] {
        let p = prism_dir.join(marker);
        if p.is_file() {
            latest = latest.max(file_mtime_secs(&p));
        }
    }

    if instances_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&instances_dir)
    {
        for entry in entries.flatten() {
            let child = entry.path();
            if child.is_dir() && is_prism_instance_dir(&child) {
                has_valid_instance = true;
                for file in [PRISM_INSTANCE_CFG_FILE, PRISM_PACK_FILE] {
                    let p = child.join(file);
                    if p.is_file() {
                        latest = latest.max(file_mtime_secs(&p));
                    }
                }
            }
        }
    }

    if !has_root_cfg && !has_valid_instance {
        return None;
    }

    Some(latest)
}

fn has_existing_shulkersync_install(mode: LauncherMode, root_dir: &Path) -> bool {
    match mode {
        LauncherMode::Standard => has_lockfile_in_subdirs(&root_dir.join("instances"), false),
        LauncherMode::PrismInstance => {
            root_dir.join("minecraft").join(LOCKFILE_NAME).is_file()
                || root_dir.join(".minecraft").join(LOCKFILE_NAME).is_file()
                || has_lockfile_in_subdirs(&root_dir.join("instances"), true)
        }
        LauncherMode::TLauncher => {
            root_dir.join(LOCKFILE_NAME).is_file()
                || has_lockfile_in_subdirs(&root_dir.join("versions"), false)
        }
        LauncherMode::Generic => root_dir.join(LOCKFILE_NAME).is_file(),
    }
}

fn has_lockfile_in_subdirs(parent: &Path, check_minecraft_child: bool) -> bool {
    let Ok(entries) = fs::read_dir(parent) else {
        return false;
    };
    for entry in entries.flatten() {
        let child = entry.path();
        if !child.is_dir() {
            continue;
        }
        if check_minecraft_child {
            if child.join("minecraft").join(LOCKFILE_NAME).is_file()
                || child.join(".minecraft").join(LOCKFILE_NAME).is_file()
            {
                return true;
            }
        } else if child.join(LOCKFILE_NAME).is_file() {
            return true;
        }
    }
    false
}

fn mode_tiebreak_rank(mode: LauncherMode) -> u8 {
    match mode {
        LauncherMode::TLauncher => 3,
        LauncherMode::Standard => 2,
        LauncherMode::PrismInstance => 1,
        LauncherMode::Generic => 0,
    }
}

/// Returns the default OS Minecraft directory:
/// - Windows: `%APPDATA%\.minecraft`
/// - macOS: `~/Library/Application Support/minecraft`
/// - Linux: `~/.minecraft`
#[must_use]
pub fn default_minecraft_dir() -> Option<PathBuf> {
    let base_dirs = BaseDirs::new()?;
    #[cfg(windows)]
    {
        Some(base_dirs.data_dir().join(".minecraft"))
    }
    #[cfg(target_os = "macos")]
    {
        Some(base_dirs.data_dir().join("minecraft"))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        Some(base_dirs.home_dir().join(".minecraft"))
    }
}

/// Returns candidate Prism Launcher / MultiMC root directories for the current OS.
#[must_use]
pub fn candidate_prism_root_dirs() -> Vec<PathBuf> {
    let Some(base_dirs) = BaseDirs::new() else {
        return Vec::new();
    };

    #[cfg(windows)]
    {
        vec![
            base_dirs.data_dir().join("PrismLauncher"),
            base_dirs.data_dir().join("MultiMC"),
        ]
    }
    #[cfg(target_os = "macos")]
    {
        vec![
            base_dirs.data_dir().join("PrismLauncher"),
            base_dirs.data_dir().join("MultiMC"),
        ]
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let home = base_dirs.home_dir();
        vec![
            base_dirs.data_dir().join("PrismLauncher"),
            home.join(".var/app/org.prismlauncher.PrismLauncher/data/PrismLauncher"),
            base_dirs.data_dir().join("multimc"),
        ]
    }
}

/// Returns the default OS TLauncher properties file:
/// - Windows: `%APPDATA%\.tlauncher\tlauncher-2.0.properties`
/// - macOS: `~/Library/Application Support/tlauncher/tlauncher-2.0.properties` (fallback `~/.tlauncher/`)
/// - Linux: `~/.tlauncher/tlauncher-2.0.properties`
#[must_use]
pub fn default_tlauncher_properties_path() -> Option<PathBuf> {
    let base_dirs = BaseDirs::new()?;
    #[cfg(windows)]
    {
        Some(
            base_dirs
                .data_dir()
                .join(".tlauncher")
                .join(TLAUNCHER_PROPERTIES_FILE),
        )
    }
    #[cfg(target_os = "macos")]
    {
        let app_support = base_dirs
            .data_dir()
            .join("tlauncher")
            .join(TLAUNCHER_PROPERTIES_FILE);
        if app_support.is_file() {
            Some(app_support)
        } else {
            Some(
                base_dirs
                    .home_dir()
                    .join(".tlauncher")
                    .join(TLAUNCHER_PROPERTIES_FILE),
            )
        }
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        Some(
            base_dirs
                .home_dir()
                .join(".tlauncher")
                .join(TLAUNCHER_PROPERTIES_FILE),
        )
    }
}

/// Reads and unescapes a key from a Java `.properties` file (`key=value` or `key:value`).
#[must_use]
pub fn read_tlauncher_property(props_path: &Path, target_key: &str) -> Option<String> {
    let raw = fs::read_to_string(props_path).ok()?;
    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == target_key {
            return Some(unescape_java_properties_value(value.trim()));
        }
    }
    None
}

fn unescape_java_properties_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                match next {
                    '\\' => out.push('\\'),
                    ':' => out.push(':'),
                    '=' => out.push('='),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => out.push(other),
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Returns `true` if `tlauncher-2.0.properties` explicitly enables separate version folders.
#[must_use]
pub fn tlauncher_separate_folder_enabled(props_path: Option<&Path>) -> bool {
    let Some(path) = props_path.filter(|p| p.is_file()) else {
        return false;
    };
    for key in [
        "minecraft.gamedir.separate",
        "minecraft.versions.sub.folder",
        "separate.game.folder",
    ] {
        if read_tlauncher_property(path, key)
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        {
            return true;
        }
    }
    false
}

/// Updates `login.version.game=<version_id>` inside an existing `tlauncher-2.0.properties` file
/// with a `.bak` backup and atomic `.tmp` + `rename`, preserving all other settings and line endings.
/// Returns `Ok(false)` if the properties file does not exist or already has the desired version.
pub fn select_tlauncher_version_in_properties(
    props_path: &Path,
    version_id: &str,
) -> Result<bool, LauncherError> {
    update_tlauncher_properties(props_path, version_id, None)
}

/// Updates `login.version.game` and, when `ram_allocation` is `Some`, `minecraft.memory.ram2`
/// inside `tlauncher-2.0.properties` atomically with `.bak` backup.
/// When `ram_allocation` is `None`, existing RAM settings in TLauncher are never modified.
pub fn update_tlauncher_properties(
    props_path: &Path,
    version_id: &str,
    ram_allocation: Option<RamAllocation>,
) -> Result<bool, LauncherError> {
    if !props_path.is_file() {
        return Ok(false);
    }

    let raw = fs::read_to_string(props_path).map_err(|source| LauncherError::Io {
        path: props_path.to_path_buf(),
        source,
    })?;
    let line_ending = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let had_trailing_newline = raw.ends_with('\n');

    let mut lines: Vec<String> = raw
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    if had_trailing_newline && lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }

    let mut changed = upsert_key_value_line(&mut lines, "login.version.game", version_id);
    if let Some(ram) = ram_allocation {
        let ram_str = ram.max_mb.to_string();
        if upsert_key_value_line(&mut lines, "minecraft.memory.ram2", &ram_str) {
            changed = true;
        }
    }

    if !changed {
        return Ok(false);
    }

    let mut rendered = lines.join(line_ending);
    if had_trailing_newline || !rendered.is_empty() {
        rendered.push_str(line_ending);
    }

    write_atomic_sync(props_path, rendered.as_bytes(), true)
        .map_err(|(path, source)| LauncherError::Io { path, source })?;

    Ok(true)
}

fn upsert_key_value_line(lines: &mut Vec<String>, key: &str, value: &str) -> bool {
    let prefix = format!("{key}=");
    let desired = format!("{key}={value}");
    if let Some(idx) = lines
        .iter()
        .position(|l| l.trim_start().starts_with(&prefix))
    {
        if lines[idx].trim() == desired {
            return false;
        }
        lines[idx] = desired;
        true
    } else {
        lines.push(desired);
        true
    }
}

/// Discovers all valid installed Minecraft launchers on this machine, ranked by:
/// 1. Existing ShulkerSync installation (`.shulkersync.lock.json`)
/// 2. Most recent launcher activity (`mtime` of launcher metadata/profile files)
/// 3. Deterministic tie-break (`TLauncher` > `Standard` > `PrismInstance`)
///
/// Empty/abandoned leftover directories without valid launcher files are ignored.
/// When Official Launcher and TLauncher coexist in the same `.minecraft` directory, BOTH are
/// returned as distinct candidates so the user can resolve any ambiguity in one click.
#[must_use]
pub fn discover_installed_launchers() -> Vec<DetectedLauncher> {
    let mc_dir = default_minecraft_dir();
    let tlauncher_props = default_tlauncher_properties_path();
    let prism_candidates = candidate_prism_root_dirs();

    discover_installed_launchers_from(
        mc_dir.as_deref(),
        tlauncher_props.as_deref(),
        &prism_candidates,
    )
}

/// Testable variant of [`discover_installed_launchers`] accepting explicit candidate paths.
#[must_use]
pub fn discover_installed_launchers_from(
    default_mc_dir: Option<&Path>,
    tlauncher_props: Option<&Path>,
    prism_candidates: &[PathBuf],
) -> Vec<DetectedLauncher> {
    let mut found: Vec<DetectedLauncher> = Vec::new();
    let mut push_unique = |mode: LauncherMode, path: PathBuf, last_activity_secs: u64| {
        if let Some(existing) = found.iter_mut().find(|c| c.mode == mode && c.path == path) {
            existing.last_activity_secs = existing.last_activity_secs.max(last_activity_secs);
            return;
        }
        let has_existing_sync = has_existing_shulkersync_install(mode, &path);
        found.push(DetectedLauncher {
            mode,
            path,
            last_activity_secs,
            has_existing_sync,
        });
    };

    // 1. Custom `minecraft.gamedir` from `tlauncher-2.0.properties` (only if valid on disk)
    if let Some(props_path) = tlauncher_props.filter(|p| p.is_file())
        && let Some(custom_dir) = read_tlauncher_property(props_path, "minecraft.gamedir")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
        && let Some(activity) = tlauncher_dir_activity_secs(&custom_dir, Some(props_path))
    {
        push_unique(LauncherMode::TLauncher, custom_dir, activity);
    }

    // 2. Default `.minecraft` directory: inspect TLauncher and Official Launcher independently
    if let Some(mc_dir) = default_mc_dir.filter(|p| p.is_dir()) {
        if let Some(tl_activity) = tlauncher_dir_activity_secs(mc_dir, tlauncher_props) {
            push_unique(LauncherMode::TLauncher, mc_dir.to_path_buf(), tl_activity);
        }
        if let Some(std_activity) = standard_launcher_activity_secs(mc_dir) {
            push_unique(LauncherMode::Standard, mc_dir.to_path_buf(), std_activity);
        }
    }

    // 3. Prism Launcher / MultiMC roots (ignoring empty leftover directories)
    for prism_dir in prism_candidates {
        if let Some(activity) = prism_root_activity_secs(prism_dir) {
            push_unique(LauncherMode::PrismInstance, prism_dir.clone(), activity);
        }
    }

    found.sort_by(|a, b| {
        b.has_existing_sync
            .cmp(&a.has_existing_sync)
            .then_with(|| b.last_activity_secs.cmp(&a.last_activity_secs))
            .then_with(|| mode_tiebreak_rank(b.mode).cmp(&mode_tiebreak_rank(a.mode)))
            .then_with(|| a.path.cmp(&b.path))
    });

    found
}

/// Automatically detects the best installed launcher candidate on this machine.
#[must_use]
pub fn detect_default_launcher() -> Option<DetectedLauncher> {
    discover_installed_launchers().into_iter().next()
}

/// Automatically detects the best installed launcher root directory on this machine,
/// falling back to the OS default `.minecraft` path when no launcher is installed yet.
#[must_use]
pub fn detect_default_launcher_dir() -> Option<PathBuf> {
    detect_default_launcher()
        .map(|launcher| launcher.path)
        .or_else(default_minecraft_dir)
}

/// Testable variant of [`detect_default_launcher_dir`] accepting explicit candidate paths.
#[must_use]
pub fn detect_default_launcher_dir_from(
    mc_dir: Option<PathBuf>,
    prism_candidates: &[PathBuf],
) -> Option<PathBuf> {
    discover_installed_launchers_from(mc_dir.as_deref(), None, prism_candidates)
        .into_iter()
        .next()
        .map(|launcher| launcher.path)
        .or(mc_dir)
}

/// Returns the NeoForge profile/version ID (`neoforge-<version>`).
#[must_use]
pub fn neoforge_version_id(neoforge_version: &str) -> String {
    format!("neoforge-{neoforge_version}")
}

/// Resolves `game_dir`, `mc_dir`, and whether the headless NeoForge installer should run.
/// This function is read-only and does not mutate the filesystem.
#[must_use]
pub fn resolve_launcher_target(
    root_dir: &Path,
    mode_override: Option<LauncherMode>,
    manifest: &Manifest,
) -> ResolvedLauncherTarget {
    resolve_launcher_target_with_default_mc(
        root_dir,
        mode_override,
        manifest,
        default_minecraft_dir(),
    )
}

/// Internal testable variant of [`resolve_launcher_target`] accepting an explicit default `.minecraft` path.
#[must_use]
pub fn resolve_launcher_target_with_default_mc(
    root_dir: &Path,
    mode_override: Option<LauncherMode>,
    manifest: &Manifest,
    os_default_mc_dir: Option<PathBuf>,
) -> ResolvedLauncherTarget {
    let mode = mode_override.unwrap_or_else(|| detect_launcher_mode(root_dir));
    let modloader = manifest.minecraft.modloader_spec();
    let manifest_requires_loader = modloader.requires_installer();
    let version_id = manifest.minecraft.launcher_version_id();

    match mode {
        LauncherMode::PrismInstance => {
            let instance_dir = if let Some(parent) = prism_parent_instance_dir(root_dir) {
                parent
            } else if is_prism_root_dir(root_dir) {
                root_dir.join("instances").join(&manifest.server.slug)
            } else {
                root_dir.to_path_buf()
            };
            let game_dir = resolve_prism_game_dir(&instance_dir);
            ResolvedLauncherTarget {
                mode,
                root_dir: instance_dir,
                mc_dir: None,
                game_dir,
                install_modloader: false,
            }
        }
        LauncherMode::TLauncher => {
            let game_dir = suggest_tlauncher_game_dir_for_version_id(root_dir, &version_id);
            ResolvedLauncherTarget {
                mode,
                root_dir: root_dir.to_path_buf(),
                mc_dir: Some(root_dir.to_path_buf()),
                game_dir,
                install_modloader: manifest_requires_loader,
            }
        }
        LauncherMode::Standard => {
            let game_dir = root_dir.join("instances").join(&manifest.server.slug);
            ResolvedLauncherTarget {
                mode,
                root_dir: root_dir.to_path_buf(),
                mc_dir: Some(root_dir.to_path_buf()),
                game_dir,
                install_modloader: manifest_requires_loader,
            }
        }
        LauncherMode::Generic => {
            let install_modloader = manifest_requires_loader && os_default_mc_dir.is_some();
            ResolvedLauncherTarget {
                mode,
                root_dir: root_dir.to_path_buf(),
                mc_dir: os_default_mc_dir,
                game_dir: root_dir.to_path_buf(),
                install_modloader,
            }
        }
    }
}

/// Resolves the Prism/MultiMC game directory (`<root>/minecraft` or `<root>/.minecraft`, defaulting to `<root>/minecraft`).
#[must_use]
pub fn resolve_prism_game_dir(instance_dir: &Path) -> PathBuf {
    let preferred = instance_dir.join("minecraft");
    if preferred.is_dir() {
        return preferred;
    }
    let dotted = instance_dir.join(".minecraft");
    if dotted.is_dir() {
        return dotted;
    }
    preferred
}

/// Resolves the active TLauncher game directory consistently across first install and updates:
///
/// - Never switches to `<mc_dir>/versions/neoforge-<ver>` solely because the version JSON folder
///   exists (the NeoForge installer always creates that folder even when separate-folder mode is off).
/// - If `<mc_dir>/.shulkersync.lock.json` already exists, stays in `<mc_dir>`.
/// - Uses `<mc_dir>/versions/neoforge-<ver>` only when `tlauncher-2.0.properties` explicitly enables
///   separate version folders OR that folder already contains game files (`mods/`, `options.txt`,
///   `servers.dat`, or `.shulkersync.lock.json`).
#[must_use]
pub fn suggest_tlauncher_game_dir(mc_dir: &Path, neoforge_version: &str) -> PathBuf {
    let props = default_tlauncher_properties_path();
    suggest_tlauncher_game_dir_for_version_id_with_props(
        mc_dir,
        &neoforge_version_id(neoforge_version),
        props.as_deref(),
    )
}

#[must_use]
pub fn suggest_tlauncher_game_dir_for_version_id(mc_dir: &Path, version_id: &str) -> PathBuf {
    let props = default_tlauncher_properties_path();
    suggest_tlauncher_game_dir_for_version_id_with_props(mc_dir, version_id, props.as_deref())
}

#[must_use]
pub fn suggest_tlauncher_game_dir_with_props(
    mc_dir: &Path,
    neoforge_version: &str,
    tlauncher_props: Option<&Path>,
) -> PathBuf {
    suggest_tlauncher_game_dir_for_version_id_with_props(
        mc_dir,
        &neoforge_version_id(neoforge_version),
        tlauncher_props,
    )
}

#[must_use]
pub fn suggest_tlauncher_game_dir_for_version_id_with_props(
    mc_dir: &Path,
    version_id: &str,
    tlauncher_props: Option<&Path>,
) -> PathBuf {
    if mc_dir.join(LOCKFILE_NAME).is_file() {
        return mc_dir.to_path_buf();
    }

    let separated_dir = mc_dir.join("versions").join(version_id);

    let has_separated_game_layout = separated_dir.is_dir()
        && (separated_dir.join(LOCKFILE_NAME).is_file()
            || separated_dir.join("mods").is_dir()
            || separated_dir.join("options.txt").is_file()
            || separated_dir.join("servers.dat").is_file());

    if has_separated_game_layout || tlauncher_separate_folder_enabled(tlauncher_props) {
        separated_dir
    } else {
        mc_dir.to_path_buf()
    }
}

/// Emits a warning if TLauncher is syncing directly into `mc_dir` and untracked `.jar` files exist in `mods/`.
pub fn check_tlauncher_untracked_mods_warning(
    target: &ResolvedLauncherTarget,
    tracked_relative_paths: &HashSet<String>,
) -> Result<Option<String>, LauncherError> {
    if target.mode != LauncherMode::TLauncher {
        return Ok(None);
    }

    if target.mc_dir.as_deref() != Some(target.game_dir.as_path()) {
        return Ok(None);
    }

    let mods_dir = target.game_dir.join("mods");
    if !mods_dir.is_dir() {
        return Ok(None);
    }

    let entries = fs::read_dir(&mods_dir).map_err(|source| LauncherError::Io {
        path: mods_dir.clone(),
        source,
    })?;

    let mut untracked_count = 0usize;
    for entry_result in entries {
        let entry = entry_result.map_err(|source| LauncherError::Io {
            path: mods_dir.clone(),
            source,
        })?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_jar = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"));
        if !is_jar {
            continue;
        }

        if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
            let rel = format!("mods/{file_name}");
            if !tracked_relative_paths.contains(&rel) {
                untracked_count += 1;
            }
        }
    }

    if untracked_count > 0 {
        Ok(Some(format!(
            "Se detectaron {untracked_count} archivo(s) .jar no administrados por ShulkerSync en `mods/`. \
             Se recomienda activar \"Versión en carpeta separada\" en TLauncher para evitar conflictos con otros modpacks."
        )))
    } else {
        Ok(None)
    }
}

/// Creates required directories and applies launcher-specific mutations (`mmc-pack.json`,
/// `instance.cfg`, `launcher_profiles.json`, or `tlauncher-2.0.properties`).
///
/// When `ram_allocation` is `Some`, updates the launcher's memory allocation; when `None`,
/// leaves existing launcher memory settings completely untouched.
pub fn prepare_launcher_target(
    target: &ResolvedLauncherTarget,
    manifest: &Manifest,
    ram_allocation: Option<RamAllocation>,
) -> Result<(), LauncherError> {
    let use_zgc = manifest.minecraft.required_java >= GENERATIONAL_ZGC_MIN_JAVA;
    prepare_launcher_target_with_gc(target, manifest, ram_allocation, use_zgc)
}

/// Variante de [`prepare_launcher_target`] con control explícito de argumentos JVM resueltos:
/// - `jvm_args = Some(resolved)`: aplica los flags del preset (`Auto`/`G1Gc`/`GenerationalZgc`/`Custom`)
///   tanto en Launcher Oficial (`launcher_profiles.json`) como en Prism/MultiMC (`instance.cfg`).
/// - `jvm_args = None`: deja completamente intactos los argumentos JVM del launcher del usuario.
pub fn prepare_launcher_target_with_jvm_args(
    target: &ResolvedLauncherTarget,
    manifest: &Manifest,
    ram_allocation: Option<RamAllocation>,
    jvm_args: Option<&ResolvedJvmArgs>,
) -> Result<(), LauncherError> {
    fs::create_dir_all(&target.game_dir).map_err(|source| LauncherError::Io {
        path: target.game_dir.clone(),
        source,
    })?;

    let modloader = manifest.minecraft.modloader_spec();
    let version_id = manifest.minecraft.launcher_version_id();

    match target.mode {
        LauncherMode::PrismInstance => {
            ensure_prism_instance_cfg_with_jvm_args(
                &target.root_dir,
                &manifest.server.name,
                ram_allocation,
                jvm_args,
            )?;
            update_prism_mmc_pack_for_modloader(
                &target.root_dir,
                &manifest.minecraft.version,
                &modloader,
            )?;
        }
        LauncherMode::Standard => {
            let mc_dir = target.mc_dir.as_deref().unwrap_or(&target.root_dir);
            update_standard_launcher_profile_with_jvm_args(
                mc_dir,
                &manifest.server.slug,
                &manifest.server.name,
                &version_id,
                &target.game_dir,
                ram_allocation,
                jvm_args,
            )?;
        }
        LauncherMode::TLauncher => {
            if let Some(props_path) = default_tlauncher_properties_path()
                && props_path.is_file()
            {
                let _ = update_tlauncher_properties(&props_path, &version_id, ram_allocation);
            }
        }
        LauncherMode::Generic => {}
    }

    Ok(())
}

/// Variante de [`prepare_launcher_target`] con control explícito de Garbage Collector:
/// - `use_generational_zgc = true`: activa Generational ZGC (ideal para Java 21+ con DH y >= 4 hilos).
/// - `use_generational_zgc = false`: usa G1GC liviano (ideal para CPUs <= 2 hilos como Celeron N4020 o sin DH)
///   y revierte flags ZGC previos si existían.
pub fn prepare_launcher_target_with_gc(
    target: &ResolvedLauncherTarget,
    manifest: &Manifest,
    ram_allocation: Option<RamAllocation>,
    use_generational_zgc: bool,
) -> Result<(), LauncherError> {
    fs::create_dir_all(&target.game_dir).map_err(|source| LauncherError::Io {
        path: target.game_dir.clone(),
        source,
    })?;

    let modloader = manifest.minecraft.modloader_spec();
    let version_id = manifest.minecraft.launcher_version_id();

    match target.mode {
        LauncherMode::PrismInstance => {
            ensure_prism_instance_cfg_with_gc(
                &target.root_dir,
                &manifest.server.name,
                ram_allocation,
                use_generational_zgc,
            )?;
            update_prism_mmc_pack_for_modloader(
                &target.root_dir,
                &manifest.minecraft.version,
                &modloader,
            )?;
        }
        LauncherMode::Standard => {
            let mc_dir = target.mc_dir.as_deref().unwrap_or(&target.root_dir);
            update_standard_launcher_profile_with_gc(
                mc_dir,
                &manifest.server.slug,
                &manifest.server.name,
                &version_id,
                &target.game_dir,
                ram_allocation,
                use_generational_zgc,
            )?;
        }
        LauncherMode::TLauncher => {
            if let Some(props_path) = default_tlauncher_properties_path()
                && props_path.is_file()
            {
                let _ = update_tlauncher_properties(&props_path, &version_id, ram_allocation);
            }
        }
        LauncherMode::Generic => {}
    }

    Ok(())
}

/// Creates a minimal `instance.cfg` if missing, and updates memory (`OverrideMemory`,
/// `MinMemAlloc`, `MaxMemAlloc`) when `ram_allocation` is `Some`, as well as Java 21+
/// Generational ZGC arguments (`OverrideJavaArgs=true`, `JvmArgs`) under `[General]` atomically
/// (with `.bak` backup when mutating an existing file).
#[cfg(test)]
fn ensure_prism_instance_cfg(
    instance_dir: &Path,
    server_name: &str,
    ram_allocation: Option<RamAllocation>,
    required_java: u32,
) -> Result<(), LauncherError> {
    ensure_prism_instance_cfg_with_gc(
        instance_dir,
        server_name,
        ram_allocation,
        required_java >= GENERATIONAL_ZGC_MIN_JAVA,
    )
}

fn ensure_prism_instance_cfg_with_jvm_args(
    instance_dir: &Path,
    server_name: &str,
    ram_allocation: Option<RamAllocation>,
    jvm_args: Option<&ResolvedJvmArgs>,
) -> Result<(), LauncherError> {
    let jvm_spec = jvm_args.map(|r| (r.tail_args.as_str(), r.replace_all));
    let strip_heap_flags = ram_allocation.is_some();
    ensure_prism_instance_cfg_inner(instance_dir, server_name, ram_allocation, |existing| {
        apply_prism_jvm_args_with_tail(existing, jvm_spec, strip_heap_flags)
    })
}

fn ensure_prism_instance_cfg_with_gc(
    instance_dir: &Path,
    server_name: &str,
    ram_allocation: Option<RamAllocation>,
    use_generational_zgc: bool,
) -> Result<(), LauncherError> {
    ensure_prism_instance_cfg_inner(instance_dir, server_name, ram_allocation, |existing| {
        apply_prism_jvm_args_with_gc(existing, use_generational_zgc)
    })
}

fn ensure_prism_instance_cfg_inner(
    instance_dir: &Path,
    server_name: &str,
    ram_allocation: Option<RamAllocation>,
    compute_jvm_args: impl Fn(Option<&str>) -> Option<String>,
) -> Result<(), LauncherError> {
    let cfg_path = instance_dir.join(PRISM_INSTANCE_CFG_FILE);
    if !cfg_path.exists() {
        let mut content = format!(
            "[General]\nConfigVersion=1.2\nInstanceType=OneSix\nname={server_name}\n"
        );
        if let Some(ram) = ram_allocation {
            content.push_str(&format!(
                "OverrideMemory=true\nMinMemAlloc={}\nMaxMemAlloc={}\n",
                ram.min_mb, ram.max_mb
            ));
        }
        if let Some(jvm_args) = compute_jvm_args(None)
            && !jvm_args.is_empty()
        {
            content.push_str(&format!("OverrideJavaArgs=true\nJvmArgs={jvm_args}\n"));
        }
        return write_atomic_sync(&cfg_path, content.as_bytes(), false)
            .map_err(|(path, source)| LauncherError::Io { path, source });
    }

    let raw = fs::read_to_string(&cfg_path).map_err(|source| LauncherError::Io {
        path: cfg_path.clone(),
        source,
    })?;
    let line_ending = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let had_trailing_newline = raw.ends_with('\n');

    let mut lines: Vec<String> = raw
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    if had_trailing_newline && lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }

    let mut changed = false;
    if let Some(ram) = ram_allocation {
        let min_str = ram.min_mb.to_string();
        let max_str = ram.max_mb.to_string();
        changed |= upsert_ini_general_key(&mut lines, "OverrideMemory", "true");
        changed |= upsert_ini_general_key(&mut lines, "MinMemAlloc", &min_str);
        changed |= upsert_ini_general_key(&mut lines, "MaxMemAlloc", &max_str);
    }

    let existing_jvm_args = read_ini_general_key(&lines, "JvmArgs");
    if let Some(updated_jvm_args) = compute_jvm_args(existing_jvm_args.as_deref()) {
        if updated_jvm_args.is_empty() {
            changed |= upsert_ini_general_key(&mut lines, "OverrideJavaArgs", "false");
            changed |= upsert_ini_general_key(&mut lines, "JvmArgs", "");
        } else {
            changed |= upsert_ini_general_key(&mut lines, "OverrideJavaArgs", "true");
            changed |= upsert_ini_general_key(&mut lines, "JvmArgs", &updated_jvm_args);
        }
    }

    if !changed {
        return Ok(());
    }

    let mut rendered = lines.join(line_ending);
    if had_trailing_newline || !rendered.is_empty() {
        rendered.push_str(line_ending);
    }

    write_atomic_sync(&cfg_path, rendered.as_bytes(), true)
        .map_err(|(path, source)| LauncherError::Io { path, source })
}

/// Lee el valor de `key=` dentro de la sección `[General]` de un INI de Prism/MultiMC.
fn unquote_ini_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        inner.replace("\\\"", "\"").replace("\\\\", "\\")
    } else {
        trimmed.to_string()
    }
}

fn read_ini_general_key(lines: &[String], key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    let (section_start, section_end) = ini_general_section_bounds(lines);
    lines[section_start..section_end].iter().find_map(|line| {
        line.trim_start()
            .strip_prefix(&prefix)
            .map(unquote_ini_value)
    })
}

fn ini_general_section_bounds(lines: &[String]) -> (usize, usize) {
    let general_header = lines
        .iter()
        .position(|l| l.trim().eq_ignore_ascii_case("[General]"));

    if let Some(start) = general_header {
        let next_section = lines[start + 1..]
            .iter()
            .position(|l| {
                let t = l.trim();
                t.starts_with('[') && t.ends_with(']')
            })
            .map_or(lines.len(), |rel| start + 1 + rel);
        (start + 1, next_section)
    } else {
        // Algunos `instance.cfg` antiguos no tienen encabezado `[General]` (claves en raíz)
        let first_section = lines
            .iter()
            .position(|l| {
                let t = l.trim();
                t.starts_with('[') && t.ends_with(']')
            })
            .unwrap_or(lines.len());
        (0, first_section)
    }
}

/// Actualiza o inserta `key=value` dentro de la sección `[General]` de un INI de Prism/MultiMC,
/// preservando cualquier otra sección (`[Section]`) y comentario del archivo.
fn upsert_ini_general_key(lines: &mut Vec<String>, key: &str, value: &str) -> bool {
    let prefix = format!("{key}=");
    let desired = format!("{key}={value}");
    let (section_start, section_end) = ini_general_section_bounds(lines);

    if let Some(rel_idx) = lines[section_start..section_end]
        .iter()
        .position(|l| l.trim_start().starts_with(&prefix))
    {
        let idx = section_start + rel_idx;
        if lines[idx].trim() == desired {
            return false;
        }
        lines[idx] = desired;
        true
    } else {
        lines.insert(section_end, desired);
        true
    }
}

/// Safely updates or inserts `net.minecraft` and NeoForge in `mmc-pack.json` (backwards-compatible wrapper).
pub fn update_prism_mmc_pack(
    instance_dir: &Path,
    minecraft_version: &str,
    neoforge_version: Option<&str>,
) -> Result<PathBuf, LauncherError> {
    let spec = neoforge_version.map_or(ModloaderSpec::Vanilla, |v| {
        ModloaderSpec::NeoForge(v.to_string())
    });
    update_prism_mmc_pack_for_modloader(instance_dir, minecraft_version, &spec)
}

/// Actualiza `net.minecraft` y el componente del modloader activo (`net.neoforged`,
/// `net.fabricmc.fabric-loader` o `net.minecraftforge`) en `mmc-pack.json`, eliminando
/// loaders previos incompatibles si el servidor cambió de modloader.
pub fn update_prism_mmc_pack_for_modloader(
    instance_dir: &Path,
    minecraft_version: &str,
    modloader: &ModloaderSpec,
) -> Result<PathBuf, LauncherError> {
    let pack_path = instance_dir.join(PRISM_PACK_FILE);
    let mut root = if pack_path.exists() {
        read_json_value(&pack_path)?
    } else {
        json!({
            "formatVersion": 1,
            "components": []
        })
    };

    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| LauncherError::InvalidJsonStructure {
            path: pack_path.clone(),
            reason: "root must be a JSON object",
        })?;

    root_obj
        .entry("formatVersion".to_string())
        .or_insert_with(|| json!(1));

    let components_value = root_obj
        .entry("components".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));

    let components =
        components_value
            .as_array_mut()
            .ok_or_else(|| LauncherError::InvalidJsonStructure {
                path: pack_path.clone(),
                reason: "`components` must be a JSON array",
            })?;

    upsert_prism_component(components, "net.minecraft", minecraft_version, true)?;

    // Limpia cualquier otro modloader previo para evitar conflictos si el servidor cambió de loader.
    let active_uid = modloader.prism_component_uid();
    components.retain(|item| {
        let uid = item.get("uid").and_then(Value::as_str);
        match uid {
            Some(u) if ModloaderSpec::ALL_PRISM_LOADER_UIDS.contains(&u) => Some(u) == active_uid,
            _ => true,
        }
    });

    if let (Some(uid), Some(ver)) = (active_uid, modloader.version()) {
        upsert_prism_component(components, uid, ver, false)?;
    }

    backup_and_write_json_atomic(&pack_path, &root)?;
    Ok(pack_path)
}

fn upsert_prism_component(
    components: &mut Vec<Value>,
    uid: &str,
    version: &str,
    mark_important_on_insert: bool,
) -> Result<(), LauncherError> {
    for item in components.iter_mut() {
        if let Some(obj) = item.as_object_mut()
            && obj.get("uid").and_then(Value::as_str) == Some(uid)
        {
            obj.insert("version".to_string(), Value::String(version.to_string()));
            return Ok(());
        }
    }

    let mut new_component = Map::new();
    new_component.insert("uid".to_string(), Value::String(uid.to_string()));
    new_component.insert("version".to_string(), Value::String(version.to_string()));
    if mark_important_on_insert {
        new_component.insert("important".to_string(), Value::Bool(true));
    }
    components.push(Value::Object(new_component));
    Ok(())
}

/// Formats a UTC `SystemTime` as `YYYY-MM-DDTHH:MM:SS.mmmZ` (ISO-8601 format expected by the Official Launcher).
fn format_iso8601_utc(time: SystemTime) -> String {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = duration.as_secs();
    let millis = duration.subsec_millis();

    let secs_of_day = total_secs % 86_400;
    let days = (total_secs / 86_400) as i64;

    // Howard Hinnant's civil_from_days algorithm (proleptic Gregorian calendar)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Safely inserts or updates profile `<server_slug>` in `launcher_profiles.json` using `serde_json::Value`,
/// setting `"lastVersionId"` (`neoforge-<ver>` or Minecraft version), `"gameDir"`, `"lastUsed"`, and
/// sensible defaults (`"created"`, `"icon"`) when creating a new profile, while preserving all unrelated
/// profiles and user-customized keys, with `.bak` backup and atomic write.
pub fn update_standard_launcher_profile(
    mc_dir: &Path,
    server_slug: &str,
    server_name: &str,
    last_version_id: &str,
    game_dir: &Path,
    ram_allocation: Option<RamAllocation>,
) -> Result<PathBuf, LauncherError> {
    update_standard_launcher_profile_for_java(
        mc_dir,
        server_slug,
        server_name,
        last_version_id,
        game_dir,
        ram_allocation,
        GENERATIONAL_ZGC_MIN_JAVA,
    )
}

/// Variante de [`update_standard_launcher_profile`] que recibe la versión mínima de Java requerida:
/// para Java 21+ configura Generational ZGC (`-XX:+UseZGC -XX:+ZGenerational`), limpiando flags
/// G1GC previos; para Java < 21 conserva G1GC y solo modifica `javaArgs` si `ram_allocation` es `Some`.
pub fn update_standard_launcher_profile_for_java(
    mc_dir: &Path,
    server_slug: &str,
    server_name: &str,
    last_version_id: &str,
    game_dir: &Path,
    ram_allocation: Option<RamAllocation>,
    required_java: u32,
) -> Result<PathBuf, LauncherError> {
    update_standard_launcher_profile_with_gc(
        mc_dir,
        server_slug,
        server_name,
        last_version_id,
        game_dir,
        ram_allocation,
        required_java >= GENERATIONAL_ZGC_MIN_JAVA,
    )
}

/// Variante de [`update_standard_launcher_profile`] con argumentos JVM resueltos explícitos.
pub fn update_standard_launcher_profile_with_jvm_args(
    mc_dir: &Path,
    server_slug: &str,
    server_name: &str,
    last_version_id: &str,
    game_dir: &Path,
    ram_allocation: Option<RamAllocation>,
    jvm_args: Option<&ResolvedJvmArgs>,
) -> Result<PathBuf, LauncherError> {
    let jvm_spec = jvm_args.map(|r| (r.tail_args.as_str(), r.replace_all));
    update_standard_launcher_profile_inner(
        mc_dir,
        server_slug,
        server_name,
        last_version_id,
        game_dir,
        |existing| apply_java_args_with_tail(existing, ram_allocation, jvm_spec),
    )
}

/// Variante de [`update_standard_launcher_profile`] con control explícito de política de GC.
pub fn update_standard_launcher_profile_with_gc(
    mc_dir: &Path,
    server_slug: &str,
    server_name: &str,
    last_version_id: &str,
    game_dir: &Path,
    ram_allocation: Option<RamAllocation>,
    use_generational_zgc: bool,
) -> Result<PathBuf, LauncherError> {
    update_standard_launcher_profile_inner(
        mc_dir,
        server_slug,
        server_name,
        last_version_id,
        game_dir,
        |existing| apply_java_args_with_gc(existing, ram_allocation, use_generational_zgc),
    )
}

fn update_standard_launcher_profile_inner(
    mc_dir: &Path,
    server_slug: &str,
    server_name: &str,
    last_version_id: &str,
    game_dir: &Path,
    compute_java_args: impl Fn(Option<&str>) -> Option<String>,
) -> Result<PathBuf, LauncherError> {
    let profiles_path = mc_dir.join(STANDARD_PROFILES_FILE);
    let mut root = if profiles_path.exists() {
        read_json_value(&profiles_path)?
    } else {
        json!({ "profiles": {} })
    };

    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| LauncherError::InvalidJsonStructure {
            path: profiles_path.clone(),
            reason: "root must be a JSON object",
        })?;

    let profiles_value = root_obj
        .entry("profiles".to_string())
        .or_insert_with(|| Value::Object(Map::new()));

    let profiles =
        profiles_value
            .as_object_mut()
            .ok_or_else(|| LauncherError::InvalidJsonStructure {
                path: profiles_path.clone(),
                reason: "`profiles` must be a JSON object",
            })?;

    let profile_entry = profiles
        .entry(server_slug.to_string())
        .or_insert_with(|| Value::Object(Map::new()));

    let profile_obj =
        profile_entry
            .as_object_mut()
            .ok_or_else(|| LauncherError::InvalidJsonStructure {
                path: profiles_path.clone(),
                reason: "target profile entry must be a JSON object",
            })?;

    let now_iso = format_iso8601_utc(SystemTime::now());

    profile_obj
        .entry("name".to_string())
        .or_insert_with(|| Value::String(server_name.to_string()));
    profile_obj
        .entry("type".to_string())
        .or_insert_with(|| Value::String("custom".to_string()));
    profile_obj
        .entry("icon".to_string())
        .or_insert_with(|| Value::String("Furnace".to_string()));
    let existing_args = profile_obj.get("javaArgs").and_then(Value::as_str);
    if let Some(updated_args) = compute_java_args(existing_args) {
        profile_obj.insert("javaArgs".to_string(), Value::String(updated_args));
    }
    profile_obj
        .entry("created".to_string())
        .or_insert_with(|| Value::String(now_iso.clone()));
    profile_obj.insert("lastUsed".to_string(), Value::String(now_iso));
    profile_obj.insert(
        "lastVersionId".to_string(),
        Value::String(last_version_id.to_string()),
    );
    profile_obj.insert(
        "gameDir".to_string(),
        Value::String(game_dir.to_string_lossy().into_owned()),
    );

    backup_and_write_json_atomic(&profiles_path, &root)?;
    Ok(profiles_path)
}

fn read_json_value(path: &Path) -> Result<Value, LauncherError> {
    let content = fs::read_to_string(path).map_err(|source| LauncherError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_str(&content).map_err(|source| LauncherError::Json {
        path: path.to_path_buf(),
        source,
    })
}

/// Creates a `<path>.bak` backup if `path` exists, then atomically writes `value` via `<path>.tmp` + `rename`.
pub fn backup_and_write_json_atomic(path: &Path, value: &Value) -> Result<(), LauncherError> {
    let serialized = serde_json::to_vec_pretty(value).map_err(|source| LauncherError::Json {
        path: path.to_path_buf(),
        source,
    })?;

    write_atomic_sync(path, &serialized, true)
        .map_err(|(err_path, source)| LauncherError::Io { path: err_path, source })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::JAVA21_ZGC_TAIL_ARGS;
    use crate::manifest::{MinecraftInfo, ServerInfo};
    use tempfile::tempdir;

    fn sample_manifest() -> Manifest {
        Manifest {
            schema_version: 1,
            server: ServerInfo {
                name: "End Realms SMP".to_string(),
                slug: "end-realms".to_string(),
                address: None,
            },
            minecraft: MinecraftInfo {
                version: "1.21.1".to_string(),
                required_java: 21,
                modloader: Some(crate::manifest::ModloaderKind::NeoForge),
                modloader_version: Some("21.1.268".to_string()),
                neoforge_version: Some("21.1.268".to_string()),
            },
            preserve_files: vec![],
            optional_groups: vec![],
            recommended_keybinds: vec![],
            keybind_contexts: std::collections::BTreeMap::new(),
            files: vec![],
        }
    }

    #[test]
    fn detects_launcher_mode_in_strict_priority_order() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let root = dir.path();

        // 4. Generic when empty
        assert_eq!(detect_launcher_mode(root), LauncherMode::Generic);

        // 3. Standard when only launcher_profiles.json exists
        fs::write(root.join(STANDARD_PROFILES_FILE), "{}")?;
        assert_eq!(detect_launcher_mode(root), LauncherMode::Standard);

        // 2. TLauncher MUST win over Standard when both exist
        fs::write(root.join(TLAUNCHER_PROFILES_FILE), "{}")?;
        assert_eq!(detect_launcher_mode(root), LauncherMode::TLauncher);

        // 1. PrismInstance MUST win over TLauncher and Standard
        fs::write(root.join(PRISM_INSTANCE_CFG_FILE), "InstanceType=OneSix\n")?;
        assert_eq!(detect_launcher_mode(root), LauncherMode::PrismInstance);

        // Also detects PrismInstance via mmc-pack.json alone
        let prism_dir = tempdir()?;
        fs::write(prism_dir.path().join(PRISM_PACK_FILE), "{}")?;
        assert_eq!(
            detect_launcher_mode(prism_dir.path()),
            LauncherMode::PrismInstance
        );

        Ok(())
    }

    #[test]
    fn resolves_prism_game_dir_and_updates_mmc_pack_with_backup()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let root = dir.path();
        let manifest = sample_manifest();

        let original_pack = json!({
            "formatVersion": 1,
            "extraTopLevel": "keep-me",
            "components": [
                {
                    "uid": "org.lwjgl3",
                    "version": "3.3.3",
                    "cachedName": "LWJGL 3"
                },
                {
                    "uid": "net.minecraft",
                    "version": "1.20.4",
                    "cachedName": "Minecraft",
                    "important": true
                }
            ]
        });
        let original_bytes = serde_json::to_vec_pretty(&original_pack)?;
        fs::write(root.join(PRISM_PACK_FILE), &original_bytes)?;

        // Neither minecraft/ nor .minecraft/ exists yet -> resolves to <root>/minecraft and creates it on prepare
        let target = resolve_launcher_target(root, None, &manifest);
        assert_eq!(target.mode, LauncherMode::PrismInstance);
        assert!(!target.install_modloader);
        assert_eq!(target.game_dir, root.join("minecraft"));

        prepare_launcher_target(&target, &manifest, None)?;
        assert!(root.join("minecraft").is_dir());

        // Backup matches exact original content and no .tmp remains
        let bak_path = root.join("mmc-pack.json.bak");
        assert!(bak_path.is_file());
        assert_eq!(fs::read(&bak_path)?, original_bytes);
        assert!(!root.join("mmc-pack.json.tmp").exists());

        // Updated mmc-pack.json preserves unknown fields/components and sets net.minecraft + net.neoforged
        let updated: Value = serde_json::from_str(&fs::read_to_string(root.join(PRISM_PACK_FILE))?)?;
        assert_eq!(updated["extraTopLevel"], "keep-me");
        let components = updated["components"]
            .as_array()
            .ok_or("components missing")?;
        assert_eq!(components.len(), 3);
        assert_eq!(components[0]["uid"], "org.lwjgl3");
        assert_eq!(components[0]["version"], "3.3.3");
        assert_eq!(components[1]["uid"], "net.minecraft");
        assert_eq!(components[1]["version"], "1.21.1");
        assert_eq!(components[1]["cachedName"], "Minecraft");
        assert_eq!(components[2]["uid"], "net.neoforged");
        assert_eq!(components[2]["version"], "21.1.268");

        // Selecting `<instance>/minecraft` directly auto-normalizes up to `<instance>`
        let child_target = resolve_launcher_target(&root.join("minecraft"), None, &manifest);
        assert_eq!(child_target.mode, LauncherMode::PrismInstance);
        assert_eq!(child_target.root_dir, root);
        assert_eq!(child_target.game_dir, root.join("minecraft"));

        // Also check `.minecraft` fallback when only `.minecraft/` exists
        let dotted_dir = tempdir()?;
        fs::write(dotted_dir.path().join(PRISM_INSTANCE_CFG_FILE), "")?;
        fs::create_dir(dotted_dir.path().join(".minecraft"))?;
        let dotted_target = resolve_launcher_target(dotted_dir.path(), None, &manifest);
        assert_eq!(dotted_target.game_dir, dotted_dir.path().join(".minecraft"));

        Ok(())
    }

    #[test]
    fn prism_root_dir_isolates_new_instance_and_autodetects_default_launcher()
    -> Result<(), Box<dyn std::error::Error>> {
        let mc_dir = tempdir()?;
        let prism_root = tempdir()?;
        let manifest = sample_manifest();

        fs::write(prism_root.path().join(PRISM_ROOT_CFG_FILE), "[General]\n")?;
        assert_eq!(detect_launcher_mode(prism_root.path()), LauncherMode::PrismInstance);

        // When .minecraft has no profiles, auto-detect picks PrismLauncher root
        let detected = detect_default_launcher_dir_from(
            Some(mc_dir.path().to_path_buf()),
            &[prism_root.path().to_path_buf()],
        );
        assert_eq!(detected.as_deref(), Some(prism_root.path()));

        let target = resolve_launcher_target(prism_root.path(), None, &manifest);
        assert_eq!(target.mode, LauncherMode::PrismInstance);
        assert_eq!(
            target.root_dir,
            prism_root.path().join("instances").join("end-realms")
        );
        assert_eq!(target.game_dir, target.root_dir.join("minecraft"));

        prepare_launcher_target(&target, &manifest, Some(RamAllocation::new(4096, 6144)))?;
        assert!(target.root_dir.join(PRISM_INSTANCE_CFG_FILE).is_file());
        assert!(target.root_dir.join(PRISM_PACK_FILE).is_file());
        assert!(target.game_dir.is_dir());
        let cfg_text = fs::read_to_string(target.root_dir.join(PRISM_INSTANCE_CFG_FILE))?;
        assert!(cfg_text.contains("OverrideMemory=true\n"));
        assert!(cfg_text.contains("MinMemAlloc=4096\n"));
        assert!(cfg_text.contains("MaxMemAlloc=6144\n"));

        Ok(())
    }

    #[test]
    fn updates_standard_launcher_profiles_preserving_unrelated_keys_and_creating_backup()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let mc_dir = dir.path();
        let manifest = sample_manifest();

        let original_profiles = json!({
            "version": 3,
            "settings": { "keepLauncherOpen": true },
            "profiles": {
                "vanilla-latest": {
                    "name": "Latest release",
                    "lastVersionId": "latest-release"
                },
                "end-realms": {
                    "name": "Mi Perfil Personalizado",
                    "javaArgs": "-Xmx6G",
                    "lastVersionId": "neoforge-21.1.100",
                    "gameDir": "/old/path"
                }
            }
        });
        let original_bytes = serde_json::to_vec_pretty(&original_profiles)?;
        fs::write(mc_dir.join(STANDARD_PROFILES_FILE), &original_bytes)?;

        let target = resolve_launcher_target(mc_dir, None, &manifest);
        assert_eq!(target.mode, LauncherMode::Standard);
        assert!(target.install_modloader);
        assert_eq!(target.game_dir, mc_dir.join("instances").join("end-realms"));

        // When ram_allocation is None on Java 21+, preserves user's -Xmx6G and adds Generational ZGC
        prepare_launcher_target(&target, &manifest, None)?;
        assert!(target.game_dir.is_dir());

        let bak_path = mc_dir.join("launcher_profiles.json.bak");
        assert!(bak_path.is_file());
        assert_eq!(fs::read(&bak_path)?, original_bytes);
        assert!(!mc_dir.join("launcher_profiles.json.tmp").exists());

        let updated: Value =
            serde_json::from_str(&fs::read_to_string(mc_dir.join(STANDARD_PROFILES_FILE))?)?;
        assert_eq!(updated["version"], 3);
        assert_eq!(updated["settings"]["keepLauncherOpen"], true);
        assert_eq!(
            updated["profiles"]["vanilla-latest"]["lastVersionId"],
            "latest-release"
        );
        // Existing custom fields preserved; lastVersionId, gameDir, and lastUsed updated
        let srv = &updated["profiles"]["end-realms"];
        assert_eq!(srv["name"], "Mi Perfil Personalizado");
        assert_eq!(srv["javaArgs"], format!("-Xmx6G {JAVA21_ZGC_TAIL_ARGS}"));
        assert_eq!(srv["lastVersionId"], "neoforge-21.1.268");
        assert_eq!(srv["gameDir"], target.game_dir.to_string_lossy().as_ref());
        assert!(srv["created"].as_str().is_some_and(|s| s.ends_with('Z')));
        assert!(srv["lastUsed"].as_str().is_some_and(|s| s.ends_with('Z')));

        // Fresh profile with RAM allocation on Java 21 applies -Xms/-Xmx + Generational ZGC flags
        let fresh_dir = tempdir()?;
        fs::write(
            fresh_dir.path().join(STANDARD_PROFILES_FILE),
            serde_json::to_vec(&json!({ "profiles": {} }))?,
        )?;
        let fresh_target = resolve_launcher_target(fresh_dir.path(), None, &manifest);
        prepare_launcher_target(
            &fresh_target,
            &manifest,
            Some(RamAllocation::new(4096, 6144)),
        )?;
        let fresh_json: Value = serde_json::from_str(&fs::read_to_string(
            fresh_dir.path().join(STANDARD_PROFILES_FILE),
        )?)?;
        let fresh_srv = &fresh_json["profiles"]["end-realms"];
        assert_eq!(fresh_srv["name"], "End Realms SMP");
        assert_eq!(fresh_srv["type"], "custom");
        assert_eq!(fresh_srv["icon"], "Furnace");
        assert_eq!(
            fresh_srv["javaArgs"],
            format!("-Xms4G -Xmx6G {JAVA21_ZGC_TAIL_ARGS}")
        );
        assert_eq!(fresh_srv["lastVersionId"], "neoforge-21.1.268");
        assert_eq!(
            fresh_srv["gameDir"],
            fresh_target.game_dir.to_string_lossy().as_ref()
        );
        assert!(fresh_srv["created"].as_str().is_some_and(|s| s.len() == 24 && s.ends_with('Z')));
        assert_eq!(fresh_srv["created"], fresh_srv["lastUsed"]);

        // Verify ISO-8601 UTC formatting helper on known timestamps
        assert_eq!(format_iso8601_utc(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_iso8601_utc(UNIX_EPOCH + std::time::Duration::from_millis(1_735_689_599_123)),
            "2024-12-31T23:59:59.123Z"
        );

        Ok(())
    }

    #[test]
    fn tlauncher_keeps_consistent_game_dir_across_runs_and_handles_separate_folder_and_props()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let mc_dir = dir.path();
        let manifest = sample_manifest();
        fs::write(mc_dir.join(TLAUNCHER_PROFILES_FILE), "{}")?;
        fs::write(mc_dir.join(STANDARD_PROFILES_FILE), "{}")?;

        // Run #1 (before NeoForge install): game_dir == mc_dir
        let target_shared = resolve_launcher_target(mc_dir, None, &manifest);
        assert_eq!(target_shared.mode, LauncherMode::TLauncher);
        assert_eq!(target_shared.game_dir, mc_dir);

        // Creating versions/neoforge-21.1.268/neoforge-21.1.268.json (as NeoForge installer does)
        // must NOT switch game_dir away from mc_dir on Run #2 when separate folder is off!
        let separated = mc_dir.join("versions").join("neoforge-21.1.268");
        fs::create_dir_all(&separated)?;
        fs::write(separated.join("neoforge-21.1.268.json"), "{}")?;
        assert_eq!(
            suggest_tlauncher_game_dir_with_props(mc_dir, "21.1.268", None),
            mc_dir
        );

        // Add tracked and untracked jars in mods/ -> emits warning when shared
        fs::create_dir_all(mc_dir.join("mods"))?;
        fs::write(mc_dir.join("mods/managed.jar"), b"ok")?;
        fs::write(mc_dir.join("mods/foreign.jar"), b"other")?;

        let tracked: HashSet<String> = ["mods/managed.jar".to_string()].into_iter().collect();
        let warning = check_tlauncher_untracked_mods_warning(&target_shared, &tracked)?;
        assert!(warning.is_some());
        assert!(
            warning
                .as_deref()
                .is_some_and(|msg| msg.contains("Versión en carpeta separada"))
        );

        // When tlauncher-2.0.properties explicitly enables separate folders -> resolves to versions/neoforge-21.1.268
        let props_dir = tempdir()?;
        let props_path = props_dir.path().join(TLAUNCHER_PROPERTIES_FILE);
        let original_props = "minecraft.gamedir=D\\:\\\\Games\\\\.minecraft\r\nminecraft.gamedir.separate=true\r\nlogin.version.game=1.20.4\r\n";
        fs::write(&props_path, original_props)?;

        assert_eq!(
            read_tlauncher_property(&props_path, "minecraft.gamedir").as_deref(),
            Some(r"D:\Games\.minecraft")
        );
        assert_eq!(
            suggest_tlauncher_game_dir_with_props(mc_dir, "21.1.268", Some(&props_path)),
            separated
        );

        // Pre-selecting version updates login.version.game preserving CRLF and creating .bak
        assert!(select_tlauncher_version_in_properties(&props_path, "neoforge-21.1.268")?);
        assert_eq!(fs::read_to_string(props_dir.path().join("tlauncher-2.0.properties.bak"))?, original_props);
        let updated_props = fs::read_to_string(&props_path)?;
        assert!(updated_props.contains("login.version.game=neoforge-21.1.268\r\n"));
        assert!(updated_props.contains("minecraft.gamedir=D\\:\\\\Games\\\\.minecraft\r\n"));
        // Idempotent second call
        assert!(!select_tlauncher_version_in_properties(&props_path, "neoforge-21.1.268")?);
        assert!(!updated_props.contains("minecraft.memory.ram2="));

        // Passing RAM allocation updates minecraft.memory.ram2 while preserving CRLF and other keys
        assert!(update_tlauncher_properties(
            &props_path,
            "neoforge-21.1.268",
            Some(RamAllocation::new(4096, 6144)),
        )?);
        let with_ram = fs::read_to_string(&props_path)?;
        assert!(with_ram.contains("minecraft.memory.ram2=6144\r\n"));
        assert!(with_ram.contains("login.version.game=neoforge-21.1.268\r\n"));
        // Subsequent call with None leaves user's/previous minecraft.memory.ram2 untouched
        assert!(!update_tlauncher_properties(&props_path, "neoforge-21.1.268", None)?);
        assert!(fs::read_to_string(&props_path)?.contains("minecraft.memory.ram2=6144\r\n"));

        // Also if separate game layout already exists (versions/neoforge-21.1.268/mods/) -> resolves to separated dir
        fs::create_dir_all(separated.join("mods"))?;
        let target_separated = resolve_launcher_target(mc_dir, None, &manifest);
        assert_eq!(target_separated.game_dir, separated);
        assert!(check_tlauncher_untracked_mods_warning(&target_separated, &tracked)?.is_none());

        Ok(())
    }

    #[test]
    fn generic_mode_installs_neoforge_in_default_mc_and_supports_manual_override()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let default_mc = tempdir()?;
        let manifest = sample_manifest();

        let target_with_nf = resolve_launcher_target_with_default_mc(
            dir.path(),
            None,
            &manifest,
            Some(default_mc.path().to_path_buf()),
        );
        assert_eq!(target_with_nf.mode, LauncherMode::Generic);
        assert!(target_with_nf.install_modloader);
        assert_eq!(target_with_nf.mc_dir.as_deref(), Some(default_mc.path()));

        // Manual override forces Generic even if launcher_profiles.json exists
        fs::write(dir.path().join(STANDARD_PROFILES_FILE), "{}")?;
        let forced = resolve_launcher_target(dir.path(), Some(LauncherMode::Generic), &manifest);
        assert_eq!(forced.mode, LauncherMode::Generic);
        assert_eq!(forced.game_dir, dir.path());

        Ok(())
    }

    #[test]
    fn multi_launcher_discovery_prefers_recently_active_and_ignores_empty_leftovers()
    -> Result<(), Box<dyn std::error::Error>> {
        let mc_dir = tempdir()?;
        let prism_root = tempdir()?;
        let empty_leftover_prism = tempdir()?;

        // Empty leftover Prism folder with empty `instances/` must be ignored
        fs::create_dir_all(empty_leftover_prism.path().join("instances"))?;

        let old_time = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let mid_time = UNIX_EPOCH + std::time::Duration::from_secs(1_730_000_000);
        let recent_time = UNIX_EPOCH + std::time::Duration::from_secs(1_760_000_000);

        // Stale TLauncher leftover inside .minecraft + newer Official Launcher
        let tl_file = mc_dir.path().join(TLAUNCHER_PROFILES_FILE);
        fs::write(&tl_file, "{}")?;
        fs::File::options().write(true).open(&tl_file)?.set_modified(old_time)?;

        let std_file = mc_dir.path().join(STANDARD_PROFILES_FILE);
        fs::write(&std_file, r#"{"profiles":{}}"#)?;
        fs::File::options().write(true).open(&std_file)?.set_modified(mid_time)?;

        // Because Official Launcher is much newer than stale TLauncher file, detect_launcher_mode picks Standard
        assert_eq!(detect_launcher_mode(mc_dir.path()), LauncherMode::Standard);

        // Even more recently used Prism Launcher
        let prism_cfg = prism_root.path().join(PRISM_ROOT_CFG_FILE);
        fs::write(&prism_cfg, "[General]\n")?;
        fs::File::options().write(true).open(&prism_cfg)?.set_modified(recent_time)?;

        let discovered = discover_installed_launchers_from(
            Some(mc_dir.path()),
            None,
            &[
                empty_leftover_prism.path().to_path_buf(),
                prism_root.path().to_path_buf(),
            ],
        );

        // Empty leftover Prism dir ignored; 3 real candidates discovered in recency order:
        // Prism (recent) > Standard (mid) > TLauncher (old)
        assert_eq!(discovered.len(), 3);
        assert_eq!(discovered[0].mode, LauncherMode::PrismInstance);
        assert_eq!(discovered[0].path, prism_root.path());
        assert_eq!(discovered[1].mode, LauncherMode::Standard);
        assert_eq!(discovered[1].path, mc_dir.path());
        assert_eq!(discovered[2].mode, LauncherMode::TLauncher);
        assert_eq!(discovered[2].path, mc_dir.path());

        // If Standard already has a ShulkerSync lockfile, it takes top priority over a newer Prism install
        let existing_inst = mc_dir.path().join("instances/survival");
        fs::create_dir_all(&existing_inst)?;
        fs::write(existing_inst.join(LOCKFILE_NAME), "{}")?;

        let discovered_with_lock = discover_installed_launchers_from(
            Some(mc_dir.path()),
            None,
            &[prism_root.path().to_path_buf()],
        );
        assert_eq!(discovered_with_lock[0].mode, LauncherMode::Standard);
        assert!(discovered_with_lock[0].has_existing_sync);

        Ok(())
    }

    #[test]
    fn updates_existing_prism_instance_cfg_ram_and_preserves_other_sections()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let cfg_path = dir.path().join(PRISM_INSTANCE_CFG_FILE);
        let original = "[General]\nConfigVersion=1.2\nname=MyPack\nMaxMemAlloc=2048\n[Custom]\nFoo=Bar\n";
        fs::write(&cfg_path, original)?;

        // With None and Java 17, existing instance.cfg must remain untouched (no .bak written)
        ensure_prism_instance_cfg(dir.path(), "MyPack", None, 17)?;
        assert_eq!(fs::read_to_string(&cfg_path)?, original);
        assert!(!dir.path().join("instance.cfg.bak").exists());

        // With Some(ram) on Java 21, updates [General] memory + Generational ZGC keys with .bak backup and keeps [Custom] intact
        ensure_prism_instance_cfg(dir.path(), "MyPack", Some(RamAllocation::new(3072, 6144)), 21)?;
        assert_eq!(fs::read_to_string(dir.path().join("instance.cfg.bak"))?, original);
        let updated = fs::read_to_string(&cfg_path)?;
        assert!(updated.contains("OverrideMemory=true\n"));
        assert!(updated.contains("MinMemAlloc=3072\n"));
        assert!(updated.contains("MaxMemAlloc=6144\n"));
        assert!(updated.contains("OverrideJavaArgs=true\n"));
        assert!(updated.contains(&format!("JvmArgs={JAVA21_ZGC_TAIL_ARGS}\n")));
        assert!(updated.contains("[Custom]\nFoo=Bar\n"));
        // Verify memory and JVM keys stayed inside [General], before [Custom]
        let custom_pos = updated.find("[Custom]").ok_or("missing [Custom]")?;
        let min_pos = updated.find("MinMemAlloc=3072").ok_or("missing MinMemAlloc")?;
        let jvm_pos = updated
            .find(&format!("JvmArgs={JAVA21_ZGC_TAIL_ARGS}"))
            .ok_or("missing JvmArgs")?;
        assert!(min_pos < custom_pos);
        assert!(jvm_pos < custom_pos);

        // When jvm_args is None, leaves user's JvmArgs completely untouched even if RAM changes
        let manual_cfg = "[General]\nConfigVersion=1.2\nname=MyPack\nOverrideJavaArgs=true\nJvmArgs=-XX:+UseShenandoahGC\n";
        fs::write(&cfg_path, manual_cfg)?;
        ensure_prism_instance_cfg_with_jvm_args(
            dir.path(),
            "MyPack",
            Some(RamAllocation::new(4096, 8192)),
            None,
        )?;
        let manual_updated = fs::read_to_string(&cfg_path)?;
        assert!(manual_updated.contains("MaxMemAlloc=8192\n"));
        assert!(manual_updated.contains("JvmArgs=-XX:+UseShenandoahGC\n"));

        // Applying resolved G1GC preset on Prism writes tuned G1GC flags cleanly
        let g1_resolved = crate::memory::resolve_jvm_args(
            &crate::memory::JvmArgsConfig {
                preset: crate::memory::JvmArgsPreset::G1Gc,
                custom_args: None,
            },
            21,
            8,
            8192,
            false,
        );
        ensure_prism_instance_cfg_with_jvm_args(
            dir.path(),
            "MyPack",
            Some(RamAllocation::new(4096, 8192)),
            Some(&g1_resolved),
        )?;
        let g1_updated = fs::read_to_string(&cfg_path)?;
        assert!(g1_updated.contains("OverrideJavaArgs=true\n"));
        assert!(g1_updated.contains("-XX:+UseG1GC"));
        assert!(g1_updated.contains("-XX:InitiatingHeapOccupancyPercent=15"));
        assert!(!g1_updated.contains("Shenandoah"));

        // Regression test: Qt/Prism double-quoted JvmArgs AND corrupted glued -XX: flags self-heal cleanly
        let qt_quoted_corrupted = "[General]\nConfigVersion=1.3\nname=MyPack\nOverrideJavaArgs=true\nJvmArgs=\"-Duser.language=es -XX:+UseG1GC -XX:+UseStringDeduplication-XX:+UseG1GC -XX:+UseStringDeduplication-XX:+UseG1GC -XX:+ParallelRefProcEnabled -XX:+UseStringDeduplication\"\n";
        fs::write(&cfg_path, qt_quoted_corrupted)?;
        ensure_prism_instance_cfg_with_jvm_args(
            dir.path(),
            "MyPack",
            Some(RamAllocation::new(4096, 6144)),
            Some(&g1_resolved),
        )?;
        let healed = fs::read_to_string(&cfg_path)?;
        assert!(healed.contains(&format!(
            "JvmArgs=-Duser.language=es {}\n",
            g1_resolved.tail_args
        )));
        assert!(!healed.contains("UseStringDeduplication-XX:"));
        assert_eq!(healed.matches("-XX:+UseG1GC").count(), 1);
        assert_eq!(healed.matches("-XX:+UseStringDeduplication").count(), 1);

        // Re-running after Prism re-quotes JvmArgs must remain idempotent without duplicating flags
        let re_quoted = healed.replace(
            &format!("JvmArgs=-Duser.language=es {}", g1_resolved.tail_args),
            &format!("JvmArgs=\"-Duser.language=es {}\"", g1_resolved.tail_args),
        );
        fs::write(&cfg_path, re_quoted)?;
        ensure_prism_instance_cfg_with_jvm_args(
            dir.path(),
            "MyPack",
            Some(RamAllocation::new(4096, 6144)),
            Some(&g1_resolved),
        )?;
        let second_pass = fs::read_to_string(&cfg_path)?;
        assert_eq!(second_pass.matches("-XX:+UseG1GC").count(), 1);
        assert_eq!(second_pass.matches("-XX:+UseStringDeduplication").count(), 1);
        assert!(!second_pass.contains('"'));

        Ok(())
    }

    #[test]
    fn prism_mmc_pack_switches_modloader_removing_old_loader_uid()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        update_prism_mmc_pack_for_modloader(
            dir.path(),
            "1.21.1",
            &ModloaderSpec::NeoForge("21.1.268".to_string()),
        )?;
        update_prism_mmc_pack_for_modloader(
            dir.path(),
            "1.21.1",
            &ModloaderSpec::Fabric("0.16.10".to_string()),
        )?;

        let updated: Value =
            serde_json::from_str(&fs::read_to_string(dir.path().join(PRISM_PACK_FILE))?)?;
        let comps = updated["components"].as_array().ok_or("components")?;
        assert!(!comps.iter().any(|c| c["uid"] == "net.neoforged"));
        assert!(
            comps
                .iter()
                .any(|c| c["uid"] == "net.fabricmc.fabric-loader" && c["version"] == "0.16.10")
        );
        Ok(())
    }

    #[test]
    fn detects_running_minecraft_jvm_without_false_positives() {
        // Real NeoForge / Prism / Official / Fabric game processes -> true
        assert!(is_minecraft_process_cmdline(
            "javaw.exe",
            &[
                "javaw.exe",
                "-Xmx4G",
                "cpw.mods.bootstraplauncher.BootstrapLauncher",
                "--launchTarget",
                "forgeclient"
            ]
        ));
        assert!(is_minecraft_process_cmdline(
            "java",
            &[
                "/usr/bin/java",
                "-Djava.library.path=/tmp",
                "org.prismlauncher.EntryPoint"
            ]
        ));
        assert!(is_minecraft_process_cmdline(
            "java",
            &[
                "java",
                "net.minecraft.client.main.Main",
                "--version",
                "1.21.1",
                "--gameDir",
                "/home/user/.minecraft"
            ]
        ));
        assert!(is_minecraft_process_cmdline(
            "java",
            &[
                "java",
                "-Xmx4G",
                "--gameDir",
                "/tmp/mc",
                "--accessToken",
                "abc"
            ]
        ));

        // Launchers, NeoForge installer, and unrelated Java apps -> false
        assert!(!is_minecraft_process_cmdline(
            "prismlauncher",
            &["prismlauncher"]
        ));
        assert!(!is_minecraft_process_cmdline(
            "java",
            &[
                "java",
                "-jar",
                "neoforge-installer.jar",
                "--install-client",
                "/tmp/.minecraft"
            ]
        ));
        assert!(!is_minecraft_process_cmdline(
            "java",
            &["java", "-jar", "idea.jar", "--version", "2025"]
        ));
    }
}
