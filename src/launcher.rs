use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::config::LOCKFILE_NAME;
use crate::manifest::Manifest;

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

/// Concrete paths and NeoForge installation policy resolved for a chosen launcher folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLauncherTarget {
    pub mode: LauncherMode,
    pub root_dir: PathBuf,
    pub mc_dir: Option<PathBuf>,
    pub game_dir: PathBuf,
    pub install_neoforge: bool,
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

/// Detects the launcher mode in strict priority order:
/// 1. `PrismInstance` (`mmc-pack.json`, `instance.cfg`, child `minecraft/` of a Prism instance, or Prism root)
/// 2. `TLauncher` (`TlauncherProfiles.json` — strictly before `launcher_profiles.json`)
/// 3. `Standard` (`launcher_profiles.json`)
/// 4. `Generic` (any other directory)
#[must_use]
pub fn detect_launcher_mode(path: &Path) -> LauncherMode {
    if is_prism_instance_dir(path)
        || prism_parent_instance_dir(path).is_some()
        || is_prism_root_dir(path)
    {
        return LauncherMode::PrismInstance;
    }
    if path.join(TLAUNCHER_PROFILES_FILE).is_file()
        || path.join(TLAUNCHER_ADDITIONAL_FILE).is_file()
    {
        return LauncherMode::TLauncher;
    }
    if path.join(STANDARD_PROFILES_FILE).is_file() {
        return LauncherMode::Standard;
    }
    LauncherMode::Generic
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

    let desired_line = format!("login.version.game={version_id}");
    if let Some(idx) = lines
        .iter()
        .position(|l| l.trim_start().starts_with("login.version.game="))
    {
        if lines[idx].trim() == desired_line {
            return Ok(false);
        }
        lines[idx] = desired_line;
    } else {
        lines.push(desired_line);
    }

    let mut rendered = lines.join(line_ending);
    if had_trailing_newline || !rendered.is_empty() {
        rendered.push_str(line_ending);
    }

    let backup_path = append_extension(props_path, ".bak");
    fs::copy(props_path, &backup_path).map_err(|source| LauncherError::Io {
        path: backup_path,
        source,
    })?;

    let tmp_path = append_extension(props_path, ".tmp");
    {
        let mut file = fs::File::create(&tmp_path).map_err(|source| LauncherError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        file.write_all(rendered.as_bytes())
            .map_err(|source| LauncherError::Io {
                path: tmp_path.clone(),
                source,
            })?;
        file.sync_all().map_err(|source| LauncherError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }

    fs::rename(&tmp_path, props_path).map_err(|source| LauncherError::Io {
        path: props_path.to_path_buf(),
        source,
    })?;

    Ok(true)
}

/// Automatically detects the best installed launcher root directory on this machine.
///
/// Priority:
/// 1. Custom `minecraft.gamedir` from `tlauncher-2.0.properties` if present on disk.
/// 2. `.minecraft` if `TlauncherProfiles.json`, `TLauncherAdditional.json`, or `launcher_profiles.json` exists there.
/// 3. Installed Prism Launcher / MultiMC root directory (`prismlauncher.cfg` / `multimc.cfg`).
/// 4. Fallback to default `.minecraft` directory.
#[must_use]
pub fn detect_default_launcher_dir() -> Option<PathBuf> {
    let tlauncher_mc_dir = default_tlauncher_properties_path()
        .as_deref()
        .and_then(|p| read_tlauncher_property(p, "minecraft.gamedir"))
        .map(PathBuf::from)
        .filter(|p| p.is_dir());

    detect_default_launcher_dir_from(
        tlauncher_mc_dir.or_else(default_minecraft_dir),
        &candidate_prism_root_dirs(),
    )
}

/// Testable variant of [`detect_default_launcher_dir`] accepting explicit candidate paths.
#[must_use]
pub fn detect_default_launcher_dir_from(
    mc_dir: Option<PathBuf>,
    prism_candidates: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(mc) = &mc_dir
        && matches!(
            detect_launcher_mode(mc),
            LauncherMode::TLauncher | LauncherMode::Standard
        )
    {
        return Some(mc.clone());
    }

    for prism_dir in prism_candidates {
        if is_prism_root_dir(prism_dir) || prism_dir.join("instances").is_dir() {
            return Some(prism_dir.clone());
        }
    }

    mc_dir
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
    let manifest_requires_neoforge = manifest.minecraft.neoforge_version.is_some();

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
                install_neoforge: false,
            }
        }
        LauncherMode::TLauncher => {
            let game_dir = manifest
                .minecraft
                .neoforge_version
                .as_deref()
                .map_or_else(
                    || root_dir.to_path_buf(),
                    |nf| suggest_tlauncher_game_dir(root_dir, nf),
                );
            ResolvedLauncherTarget {
                mode,
                root_dir: root_dir.to_path_buf(),
                mc_dir: Some(root_dir.to_path_buf()),
                game_dir,
                install_neoforge: manifest_requires_neoforge,
            }
        }
        LauncherMode::Standard => {
            let game_dir = root_dir.join("instances").join(&manifest.server.slug);
            ResolvedLauncherTarget {
                mode,
                root_dir: root_dir.to_path_buf(),
                mc_dir: Some(root_dir.to_path_buf()),
                game_dir,
                install_neoforge: manifest_requires_neoforge,
            }
        }
        LauncherMode::Generic => {
            let install_neoforge = manifest_requires_neoforge && os_default_mc_dir.is_some();
            ResolvedLauncherTarget {
                mode,
                root_dir: root_dir.to_path_buf(),
                mc_dir: os_default_mc_dir,
                game_dir: root_dir.to_path_buf(),
                install_neoforge,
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
    suggest_tlauncher_game_dir_with_props(mc_dir, neoforge_version, props.as_deref())
}

#[must_use]
pub fn suggest_tlauncher_game_dir_with_props(
    mc_dir: &Path,
    neoforge_version: &str,
    tlauncher_props: Option<&Path>,
) -> PathBuf {
    if mc_dir.join(LOCKFILE_NAME).is_file() {
        return mc_dir.to_path_buf();
    }

    let separated_dir = mc_dir
        .join("versions")
        .join(neoforge_version_id(neoforge_version));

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

/// Creates required directories and applies launcher-specific JSON mutations (`mmc-pack.json` or `launcher_profiles.json`).
pub fn prepare_launcher_target(
    target: &ResolvedLauncherTarget,
    manifest: &Manifest,
) -> Result<(), LauncherError> {
    fs::create_dir_all(&target.game_dir).map_err(|source| LauncherError::Io {
        path: target.game_dir.clone(),
        source,
    })?;

    match target.mode {
        LauncherMode::PrismInstance => {
            ensure_prism_instance_cfg(&target.root_dir, &manifest.server.name)?;
            update_prism_mmc_pack(
                &target.root_dir,
                &manifest.minecraft.version,
                manifest.minecraft.neoforge_version.as_deref(),
            )?;
        }
        LauncherMode::Standard => {
            let mc_dir = target.mc_dir.as_deref().unwrap_or(&target.root_dir);
            let version_id = manifest
                .minecraft
                .neoforge_version
                .as_deref()
                .map_or_else(
                    || manifest.minecraft.version.clone(),
                    neoforge_version_id,
                );
            update_standard_launcher_profile(
                mc_dir,
                &manifest.server.slug,
                &manifest.server.name,
                &version_id,
                &target.game_dir,
            )?;
        }
        LauncherMode::TLauncher => {
            if let Some(props_path) = default_tlauncher_properties_path()
                && props_path.is_file()
            {
                let version_id = manifest
                    .minecraft
                    .neoforge_version
                    .as_deref()
                    .map_or_else(
                        || manifest.minecraft.version.clone(),
                        neoforge_version_id,
                    );
                let _ = select_tlauncher_version_in_properties(&props_path, &version_id);
            }
        }
        LauncherMode::Generic => {}
    }

    Ok(())
}

/// Creates a minimal `instance.cfg` if missing so Prism Launcher recognizes newly created instances.
fn ensure_prism_instance_cfg(instance_dir: &Path, server_name: &str) -> Result<(), LauncherError> {
    let cfg_path = instance_dir.join(PRISM_INSTANCE_CFG_FILE);
    if cfg_path.exists() {
        return Ok(());
    }

    fs::create_dir_all(instance_dir).map_err(|source| LauncherError::Io {
        path: instance_dir.to_path_buf(),
        source,
    })?;

    let content = format!(
        "[General]\nConfigVersion=1.2\nInstanceType=OneSix\nname={server_name}\n"
    );
    let tmp_path = append_extension(&cfg_path, ".tmp");
    {
        let mut tmp = fs::File::create(&tmp_path).map_err(|source| LauncherError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        tmp.write_all(content.as_bytes())
            .map_err(|source| LauncherError::Io {
                path: tmp_path.clone(),
                source,
            })?;
        tmp.sync_all().map_err(|source| LauncherError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }
    fs::rename(&tmp_path, &cfg_path).map_err(|source| LauncherError::Io {
        path: cfg_path,
        source,
    })?;

    Ok(())
}

/// Safely updates or inserts `net.minecraft` (and `net.neoforged` when requested by the manifest)
/// in `mmc-pack.json` using `serde_json::Value`, preserving all other keys/components,
/// with `.bak` backup and atomic write.
pub fn update_prism_mmc_pack(
    instance_dir: &Path,
    minecraft_version: &str,
    neoforge_version: Option<&str>,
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
    if let Some(nf_ver) = neoforge_version {
        upsert_prism_component(components, "net.neoforged", nf_ver, false)?;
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
/// sensible defaults (`"created"`, `"icon"`, `"javaArgs"` with `-Xmx4G`) when creating a new profile,
/// while preserving all unrelated profiles and user-customized keys, with `.bak` backup and atomic write.
pub fn update_standard_launcher_profile(
    mc_dir: &Path,
    server_slug: &str,
    server_name: &str,
    last_version_id: &str,
    game_dir: &Path,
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
    profile_obj
        .entry("javaArgs".to_string())
        .or_insert_with(|| Value::String(DEFAULT_STANDARD_JAVA_ARGS.to_string()));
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
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| LauncherError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    if path.exists() {
        let bak_path = append_extension(path, ".bak");
        fs::copy(path, &bak_path).map_err(|source| LauncherError::Io {
            path: bak_path,
            source,
        })?;
    }

    let serialized = serde_json::to_vec_pretty(value).map_err(|source| LauncherError::Json {
        path: path.to_path_buf(),
        source,
    })?;

    let tmp_path = append_extension(path, ".tmp");
    {
        let mut tmp_file = fs::File::create(&tmp_path).map_err(|source| LauncherError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        tmp_file
            .write_all(&serialized)
            .map_err(|source| LauncherError::Io {
                path: tmp_path.clone(),
                source,
            })?;
        tmp_file.sync_all().map_err(|source| LauncherError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }

    fs::rename(&tmp_path, path).map_err(|source| LauncherError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    Ok(())
}

fn append_extension(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use super::*;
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
                neoforge_version: Some("21.1.268".to_string()),
            },
            preserve_files: vec![],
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
        assert!(!target.install_neoforge);
        assert_eq!(target.game_dir, root.join("minecraft"));

        prepare_launcher_target(&target, &manifest)?;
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

        prepare_launcher_target(&target, &manifest)?;
        assert!(target.root_dir.join(PRISM_INSTANCE_CFG_FILE).is_file());
        assert!(target.root_dir.join(PRISM_PACK_FILE).is_file());
        assert!(target.game_dir.is_dir());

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
        assert!(target.install_neoforge);
        assert_eq!(target.game_dir, mc_dir.join("instances").join("end-realms"));

        prepare_launcher_target(&target, &manifest)?;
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
        assert_eq!(srv["javaArgs"], "-Xmx6G");
        assert_eq!(srv["lastVersionId"], "neoforge-21.1.268");
        assert_eq!(srv["gameDir"], target.game_dir.to_string_lossy().as_ref());
        assert!(srv["created"].as_str().is_some_and(|s| s.ends_with('Z')));
        assert!(srv["lastUsed"].as_str().is_some_and(|s| s.ends_with('Z')));

        // Fresh profile gets sensible defaults (-Xmx4G, icon, created, lastUsed)
        let fresh_dir = tempdir()?;
        fs::write(
            fresh_dir.path().join(STANDARD_PROFILES_FILE),
            serde_json::to_vec(&json!({ "profiles": {} }))?,
        )?;
        let fresh_target = resolve_launcher_target(fresh_dir.path(), None, &manifest);
        prepare_launcher_target(&fresh_target, &manifest)?;
        let fresh_json: Value = serde_json::from_str(&fs::read_to_string(
            fresh_dir.path().join(STANDARD_PROFILES_FILE),
        )?)?;
        let fresh_srv = &fresh_json["profiles"]["end-realms"];
        assert_eq!(fresh_srv["name"], "End Realms SMP");
        assert_eq!(fresh_srv["type"], "custom");
        assert_eq!(fresh_srv["icon"], "Furnace");
        assert_eq!(fresh_srv["javaArgs"], DEFAULT_STANDARD_JAVA_ARGS);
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
        assert!(target_with_nf.install_neoforge);
        assert_eq!(target_with_nf.mc_dir.as_deref(), Some(default_mc.path()));

        // Manual override forces Generic even if launcher_profiles.json exists
        fs::write(dir.path().join(STANDARD_PROFILES_FILE), "{}")?;
        let forced = resolve_launcher_target(dir.path(), Some(LauncherMode::Generic), &manifest);
        assert_eq!(forced.mode, LauncherMode::Generic);
        assert_eq!(forced.game_dir, dir.path());

        Ok(())
    }
}
