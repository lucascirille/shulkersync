//! Configuración global, constantes de identidad, rutas del SO y preferencias locales de ShulkerSync.

use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::fs_util::write_atomic_sync;
use crate::launcher::LauncherMode;
use crate::manifest::{FileCategory, OptionalSelection};
use crate::memory::{JvmArgsPreset, RamAllocation};

pub const APP_NAME: &str = "ShulkerSync";
pub const APP_ORGANIZATION: &str = "shulkersync";
pub const LOCKFILE_NAME: &str = ".shulkersync.lock.json";
pub const PREFERENCES_FILE_NAME: &str = "preferences.json";
pub const SUPPORTED_SCHEMA_VERSION: u32 = 1;

/// URL por defecto del manifiesto del servidor (fácil de modificar aquí o vía `SHULKERSYNC_MANIFEST_URL` en build-time).
pub const DEFAULT_MANIFEST_URL: &str = "https://losdolobu.duckdns.org/manifest.json";

/// URL fija y confiable de `update.json` para auto-actualizaciones (nunca sobrescribible por `manifest.json`).
pub const DEFAULT_UPDATE_URL: &str =
    "https://github.com/lucascirille/shulkersync/releases/latest/download/update.json";

/// Intervalo en segundos para comprobar automáticamente si el servidor publicó cambios en `manifest.json` (60 segundos).
pub const MANIFEST_POLL_INTERVAL_SECS: u64 = 60;

/// Intervalo en segundos para refrescar el estado en vivo del servidor (jugadores online y latencia).
pub const SERVER_PING_INTERVAL_SECS: u64 = 30;

/// Optional fallback manifest URL used when `SHULKERSYNC_MANIFEST_URL` is not set at build time.
/// Fork/white-label builds can set a default URL here or pass `SHULKERSYNC_MANIFEST_URL` at compile time.
pub const FALLBACK_MANIFEST_URL: Option<&str> = Some(DEFAULT_MANIFEST_URL);

/// Optional fallback self-update URL used when `SHULKERSYNC_UPDATE_URL` is not set at build time.
/// For security, this value is never overridden by a remote server `manifest.json`.
pub const FALLBACK_UPDATE_URL: Option<&str> = Some(DEFAULT_UPDATE_URL);

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("unable to determine platform application directories for ShulkerSync")]
    ProjectDirsUnavailable,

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
}

/// Resolves a compile-time URL override with fallback, ignoring blank strings.
fn resolve_compile_time_url(env_value: Option<&'static str>, fallback: Option<&'static str>) -> Option<&'static str> {
    env_value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| fallback.map(str::trim).filter(|value| !value.is_empty()))
}

/// Returns the build-time configured server manifest URL, or the static fallback if present.
#[must_use]
pub fn default_manifest_url() -> Option<&'static str> {
    resolve_compile_time_url(option_env!("SHULKERSYNC_MANIFEST_URL"), FALLBACK_MANIFEST_URL)
}

/// Returns the trusted build-time configured self-update URL, or the static fallback if present.
#[must_use]
pub fn update_url() -> Option<&'static str> {
    resolve_compile_time_url(option_env!("SHULKERSYNC_UPDATE_URL"), FALLBACK_UPDATE_URL)
}

/// Standard OS directories used by ShulkerSync for configuration, cache, and persistent data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl AppPaths {
    /// Resolves OS-appropriate directories using `ProjectDirs::from("", "shulkersync", "ShulkerSync")`.
    pub fn resolve() -> Result<Self, ConfigError> {
        let project_dirs = ProjectDirs::from("", APP_ORGANIZATION, APP_NAME)
            .ok_or(ConfigError::ProjectDirsUnavailable)?;

        Ok(Self {
            config_dir: project_dirs.config_dir().to_path_buf(),
            cache_dir: project_dirs.cache_dir().to_path_buf(),
            data_dir: project_dirs.data_dir().to_path_buf(),
        })
    }

    /// Creates an isolated `AppPaths` layout rooted at `base_dir` (useful for tests).
    #[must_use]
    pub fn from_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        let base = base_dir.into();
        Self {
            config_dir: base.join("config"),
            cache_dir: base.join("cache"),
            data_dir: base.join("data"),
        }
    }

    #[must_use]
    pub fn preferences_path(&self) -> PathBuf {
        self.config_dir.join(PREFERENCES_FILE_NAME)
    }

    #[must_use]
    pub fn jre_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("jre")
    }

    #[must_use]
    pub fn update_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("updates")
    }
}

const fn default_manage_launcher_ram() -> bool {
    true
}

const fn default_manage_launcher_jvm_args() -> bool {
    true
}

/// Local user preferences persisted across ShulkerSync launches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserPreferences {
    #[serde(default)]
    pub manifest_url_override: Option<String>,
    #[serde(default)]
    pub last_target_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher_mode_override: Option<LauncherMode>,
    #[serde(default = "FileCategory::default_enabled_optional")]
    pub enabled_categories: Vec<FileCategory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_optional_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_optional_files: Vec<String>,
    /// Si es `true`, ShulkerSync escribe la RAM asignada (recomendada o personalizada) en el launcher.
    /// Si es `false`, no toca ninguna configuración de RAM del launcher.
    #[serde(default = "default_manage_launcher_ram")]
    pub manage_launcher_ram: bool,
    /// Override manual del usuario sobre los sliders de RAM (`None` = seguir valor recomendado por `sysinfo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_ram_mb: Option<RamAllocation>,
    /// Si es `true`, ShulkerSync gestiona los argumentos de Java (GC/flags) en el launcher.
    /// Si es `false`, deja intactos los argumentos JVM que el usuario tenga configurados.
    #[serde(default = "default_manage_launcher_jvm_args")]
    pub manage_launcher_jvm_args: bool,
    /// Preset elegido para argumentos de Java (`Auto` por defecto según hardware/mods).
    #[serde(default)]
    pub jvm_args_preset: JvmArgsPreset,
    /// Argumentos personalizados de Java cuando `jvm_args_preset == Custom` (o borrador guardado).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_jvm_args: Option<String>,
    /// Shader elegido por el usuario en el desplegable de Iris (`None` = automático, `Some("")` = desactivado).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_shader_pack: Option<String>,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            manifest_url_override: None,
            last_target_dir: None,
            launcher_mode_override: None,
            enabled_categories: FileCategory::default_enabled_optional(),
            disabled_optional_files: Vec::new(),
            enabled_optional_files: Vec::new(),
            manage_launcher_ram: true,
            custom_ram_mb: None,
            manage_launcher_jvm_args: true,
            jvm_args_preset: JvmArgsPreset::Auto,
            custom_jvm_args: None,
            active_shader_pack: None,
        }
    }
}

impl UserPreferences {
    /// Returns the effective manifest URL, preferring a non-empty user override over the build default.
    #[must_use]
    pub fn effective_manifest_url(&self) -> Option<&str> {
        if let Some(override_url) = self
            .manifest_url_override
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(override_url);
        }

        default_manifest_url()
    }

    /// Builds an [`OptionalSelection`] from the persisted category and per-file preferences.
    #[must_use]
    pub fn optional_selection(&self) -> OptionalSelection {
        OptionalSelection {
            enabled_categories: self.enabled_categories.clone(),
            disabled_files: self.disabled_optional_files.clone(),
            enabled_files: self.enabled_optional_files.clone(),
        }
    }
}

/// Loads user preferences from disk, returning [`UserPreferences::default`] if the file does not exist.
pub fn load_preferences(path: &Path) -> Result<UserPreferences, ConfigError> {
    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(UserPreferences::default());
        }
        Err(source) => {
            return Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    serde_json::from_str(&raw).map_err(|source| ConfigError::Json {
        path: path.to_path_buf(),
        source,
    })
}

/// Atomically persists user preferences using a sibling `.tmp` file and rename.
pub fn save_preferences(path: &Path, prefs: &UserPreferences) -> Result<(), ConfigError> {
    let serialized = serde_json::to_vec_pretty(prefs).map_err(|source| ConfigError::Json {
        path: path.to_path_buf(),
        source,
    })?;

    write_atomic_sync(path, &serialized, false)
        .map_err(|(err_path, source)| ConfigError::Io { path: err_path, source })
}

#[cfg(test)]
fn temp_path_for(path: &Path) -> PathBuf {
    crate::fs_util::append_extension(path, ".tmp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn resolve_compile_time_url_ignores_empty_and_whitespace() {
        assert_eq!(resolve_compile_time_url(Some("   "), Some("https://fallback.test")), Some("https://fallback.test"));
        assert_eq!(resolve_compile_time_url(Some("https://env.test/m.json"), Some("https://fallback.test")), Some("https://env.test/m.json"));
        assert_eq!(resolve_compile_time_url(None, Some("  ")), None);
        assert_eq!(resolve_compile_time_url(None, None), None);
    }

    #[test]
    fn load_preferences_returns_defaults_when_missing() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let paths = AppPaths::from_base_dir(dir.path());
        let prefs = load_preferences(&paths.preferences_path())?;

        assert_eq!(prefs, UserPreferences::default());
        assert_eq!(
            prefs.enabled_categories,
            vec![
                FileCategory::ClientMod,
                FileCategory::ClientVisuals,
                FileCategory::ClientConfig,
            ]
        );
        Ok(())
    }

    #[test]
    fn save_and_load_preferences_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let paths = AppPaths::from_base_dir(dir.path());
        let pref_path = paths.preferences_path();

        let original = UserPreferences {
            manifest_url_override: Some("https://cdn.example.com/manifest.json".to_string()),
            last_target_dir: Some(PathBuf::from("/tmp/minecraft-instance")),
            launcher_mode_override: Some(LauncherMode::Standard),
            enabled_categories: vec![FileCategory::ClientMod, FileCategory::ClientConfig],
            disabled_optional_files: vec!["mods/xaeroworldmap.jar".to_string()],
            enabled_optional_files: vec!["resourcepacks/FreshAnimations.zip".to_string()],
            manage_launcher_ram: false,
            custom_ram_mb: Some(RamAllocation::new(3072, 6144)),
            manage_launcher_jvm_args: true,
            jvm_args_preset: JvmArgsPreset::G1Gc,
            custom_jvm_args: Some("-XX:+UseG1GC -XX:MaxGCPauseMillis=40".to_string()),
            active_shader_pack: Some("ComplementaryReimagined_r5.10.1.zip".to_string()),
        };

        save_preferences(&pref_path, &original)?;
        assert!(pref_path.exists());
        assert!(!temp_path_for(&pref_path).exists());

        let loaded = load_preferences(&pref_path)?;
        assert_eq!(loaded, original);
        assert_eq!(
            loaded.effective_manifest_url(),
            Some("https://cdn.example.com/manifest.json")
        );
        Ok(())
    }

    #[test]
    fn effective_manifest_url_ignores_blank_override() {
        let prefs = UserPreferences {
            manifest_url_override: Some("   ".to_string()),
            ..UserPreferences::default()
        };
        assert_eq!(prefs.effective_manifest_url(), default_manifest_url());
    }
}
