//! Contrato, descarga, validación estricta y selección granular del `manifest.json` remoto.
//!
//! Valida `schema_version`, `server.slug`, hashes hexadecimales, URLs `http(s)` y rutas
//! relativas anti-traversal; descarta entradas `side == "server"` y encapsula [`OptionalSelection`]
//! (GRASP: Information Expert) para categorías e ítems opcionales.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::config::{APP_NAME, SUPPORTED_SCHEMA_VERSION};

const MAX_SLUG_LEN: usize = 64;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("unsupported manifest schema_version: expected {expected}, found {found}")]
    UnsupportedSchemaVersion { expected: u32, found: u32 },

    #[error("manifest field `{field}` must not be empty")]
    EmptyField { field: &'static str },

    #[error("invalid required_java version: {0} (must be greater than 0)")]
    InvalidJavaVersion(u32),

    #[error("invalid server.slug `{0}`: must be 1..=64 characters matching [a-z0-9-_]")]
    InvalidSlug(String),

    #[error("invalid server.address `{0}`: must not contain whitespace or control characters")]
    InvalidServerAddress(String),

    #[error("invalid modloader configuration: {reason}")]
    InvalidModloader { reason: &'static str },

    #[error("duplicate optional_group id in manifest: `{0}`")]
    DuplicateOptionalGroup(String),

    #[error("invalid recommended_keybinds entry `{key}`: {reason}")]
    InvalidKeybind { key: String, reason: &'static str },

    #[error("duplicate recommended_keybinds entry in manifest: `{0}`")]
    DuplicateKeybind(String),

    #[error("invalid relative path `{path}`: {reason}")]
    InvalidPath { path: String, reason: &'static str },

    #[error("duplicate normalized file path in manifest: `{0}`")]
    DuplicatePath(String),

    #[error("invalid URL `{url}`: {reason}")]
    InvalidUrl { url: String, reason: String },

    #[error("invalid {format} hash for `{path}`: {reason}")]
    InvalidHash {
        path: String,
        format: HashFormat,
        reason: &'static str,
    },

    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("failed to parse manifest JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HashFormat {
    Sha256,
    Sha512,
}

impl HashFormat {
    #[must_use]
    pub const fn expected_hex_len(self) -> usize {
        match self {
            Self::Sha256 => 64,
            Self::Sha512 => 128,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
        }
    }
}

impl fmt::Display for HashFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileSide {
    #[default]
    Both,
    Client,
    Server,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileCategory {
    #[default]
    Required,
    ClientMod,
    ClientVisuals,
    ClientConfig,
}

impl FileCategory {
    pub const ALL_OPTIONAL: [Self; 3] = [
        Self::ClientMod,
        Self::ClientVisuals,
        Self::ClientConfig,
    ];

    #[must_use]
    pub const fn is_optional(self) -> bool {
        !matches!(self, Self::Required)
    }

    #[must_use]
    pub fn default_enabled_optional() -> Vec<Self> {
        Self::ALL_OPTIONAL.to_vec()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

/// Modloader soportado por ShulkerSync (determinado declarativamente por `manifest.json`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModloaderKind {
    #[default]
    Vanilla,
    NeoForge,
    Fabric,
    Forge,
}

impl ModloaderKind {
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Vanilla => "Vanilla",
            Self::NeoForge => "NeoForge",
            Self::Fabric => "Fabric",
            Self::Forge => "Forge",
        }
    }
}

/// Especificación resuelta del modloader y su versión exacta.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ModloaderSpec {
    Vanilla,
    NeoForge(String),
    Fabric(String),
    Forge(String),
}

impl ModloaderSpec {
    #[must_use]
    pub const fn kind(&self) -> ModloaderKind {
        match self {
            Self::Vanilla => ModloaderKind::Vanilla,
            Self::NeoForge(_) => ModloaderKind::NeoForge,
            Self::Fabric(_) => ModloaderKind::Fabric,
            Self::Forge(_) => ModloaderKind::Forge,
        }
    }

    #[must_use]
    pub fn version(&self) -> Option<&str> {
        match self {
            Self::Vanilla => None,
            Self::NeoForge(v) | Self::Fabric(v) | Self::Forge(v) => Some(v.as_str()),
        }
    }

    #[must_use]
    pub const fn display_name(&self) -> &'static str {
        self.kind().display_name()
    }

    #[must_use]
    pub const fn requires_installer(&self) -> bool {
        !matches!(self, Self::Vanilla)
    }

    /// Etiqueta visible de versión para el header y diagnósticos (ej. `"MC 1.21.1 · Fabric 0.16.10"`).
    #[must_use]
    pub fn display_badge(&self, mc_version: &str) -> String {
        match self.version() {
            Some(ver) => format!("MC {mc_version} · {} {ver}", self.display_name()),
            None => format!("MC {mc_version}"),
        }
    }

    /// ID de versión esperado por Launcher Oficial y TLauncher en `versions/<id>/<id>.json`.
    #[must_use]
    pub fn launcher_version_id(&self, mc_version: &str) -> String {
        match self {
            Self::Vanilla => mc_version.to_string(),
            Self::NeoForge(ver) => format!("neoforge-{ver}"),
            Self::Fabric(ver) => format!("fabric-loader-{ver}-{mc_version}"),
            Self::Forge(ver) => format!("{mc_version}-forge-{ver}"),
        }
    }

    /// UID oficial del componente en `mmc-pack.json` de Prism Launcher / MultiMC.
    #[must_use]
    pub const fn prism_component_uid(&self) -> Option<&'static str> {
        match self {
            Self::Vanilla => None,
            Self::NeoForge(_) => Some("net.neoforged"),
            Self::Fabric(_) => Some("net.fabricmc.fabric-loader"),
            Self::Forge(_) => Some("net.minecraftforge"),
        }
    }

    /// Todos los UIDs de modloaders conocidos en `mmc-pack.json` (para limpiar loaders previos al cambiar de loader).
    pub const ALL_PRISM_LOADER_UIDS: [&'static str; 3] = [
        "net.neoforged",
        "net.fabricmc.fabric-loader",
        "net.minecraftforge",
    ];
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinecraftInfo {
    pub version: String,
    pub required_java: u32,
    /// Campo moderno agnóstico del modloader (`vanilla` | `neoforge` | `fabric` | `forge`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modloader: Option<ModloaderKind>,
    /// Versión del modloader declarado en `modloader`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modloader_version: Option<String>,
    /// Alias retrocompatible para manifiestos schema v1 previos que solo definen `neoforge_version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neoforge_version: Option<String>,
}

impl MinecraftInfo {
    /// Resuelve el [`ModloaderSpec`] efectivo combinando los campos modernos y el alias `neoforge_version`.
    #[must_use]
    pub fn modloader_spec(&self) -> ModloaderSpec {
        let trimmed_ver = self
            .modloader_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned);
        let trimmed_nf = self
            .neoforge_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned);

        match self.modloader {
            Some(ModloaderKind::Vanilla) => ModloaderSpec::Vanilla,
            Some(ModloaderKind::NeoForge) => trimmed_ver
                .or(trimmed_nf)
                .map_or(ModloaderSpec::Vanilla, ModloaderSpec::NeoForge),
            Some(ModloaderKind::Fabric) => {
                trimmed_ver.map_or(ModloaderSpec::Vanilla, ModloaderSpec::Fabric)
            }
            Some(ModloaderKind::Forge) => {
                trimmed_ver.map_or(ModloaderSpec::Vanilla, ModloaderSpec::Forge)
            }
            None => trimmed_nf.map_or(ModloaderSpec::Vanilla, ModloaderSpec::NeoForge),
        }
    }

    #[must_use]
    pub fn launcher_version_id(&self) -> String {
        self.modloader_spec().launcher_version_id(&self.version)
    }
}

/// Preset rápido (ej. `"Más FPS"`, `"Más realismo"`) que selecciona en 1 clic categorías,
/// archivos etiquetados vía `groups` o patrones glob sin impedir ajustes manuales posteriores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionalGroup {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_categories: Vec<FileCategory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_files: Vec<String>,
}

impl OptionalGroup {
    /// Evalúa si un archivo opcional queda activado bajo este preset:
    /// 1. `exclude_files` (exacto o glob `*`/`?`) siempre desactiva.
    /// 2. `include_files` (exacto o glob `*`/`?`) siempre activa.
    /// 3. Si el archivo declara etiquetas explícitas `groups`, se activa si contiene `self.id`.
    /// 4. Si no declara `groups`, hereda automáticamente de `include_categories` (escala solo al agregar mods/packs).
    #[must_use]
    pub fn includes_file(&self, path: &str, category: FileCategory, file_groups: &[String]) -> bool {
        if !category.is_optional() {
            return true;
        }
        if self
            .exclude_files
            .iter()
            .any(|pattern| simple_glob_match(pattern, path))
        {
            return false;
        }
        if self
            .include_files
            .iter()
            .any(|pattern| simple_glob_match(pattern, path))
        {
            return true;
        }
        if !file_groups.is_empty() {
            return file_groups.iter().any(|g| g == &self.id);
        }
        self.include_categories.contains(&category)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    pub path: String,
    pub url: String,
    pub hash: String,
    pub hash_format: HashFormat,
    pub size: u64,
    #[serde(default)]
    pub side: FileSide,
    #[serde(default)]
    pub category: FileCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// IDs de `optional_groups` a los que pertenece explícitamente este archivo (opcional).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
}

impl ManifestFile {
    /// Returns a human-friendly display name: uses `name` from the manifest if present,
    /// otherwise checks known common client mods/packs, and finally derives a clean title from `path`.
    #[must_use]
    pub fn display_name(&self) -> String {
        if let Some(custom) = self.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return custom.to_string();
        }
        if let Some((known_name, _)) = known_optional_metadata(&self.path) {
            return known_name.to_string();
        }
        prettify_filename(&self.path)
    }

    /// Returns a short, user-friendly description of what this item does:
    /// 1. Explicit `description` from `manifest.json` if provided.
    /// 2. Built-in short description for common Minecraft client mods/visual packs.
    /// 3. Clean category/file-type fallback so future unknown items always show a concise explanation.
    #[must_use]
    pub fn display_description(&self) -> String {
        if let Some(custom) = self
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return custom.to_string();
        }
        if let Some((_, known_desc)) = known_optional_metadata(&self.path) {
            return known_desc.to_string();
        }
        default_item_description(&self.path, self.category).to_string()
    }

    /// Returns a short UI tag describing what kind of asset this file is.
    #[must_use]
    pub fn file_kind_label(&self) -> &'static str {
        if self.path.starts_with("mods/") {
            "Mod"
        } else if self.path.starts_with("resourcepacks/") {
            "Resourcepack"
        } else if self.path.starts_with("shaderpacks/") {
            if self.path.to_ascii_lowercase().ends_with(".txt") {
                "Config"
            } else {
                "Shader"
            }
        } else if self.path.starts_with("config/") {
            "Config"
        } else {
            "Archivo"
        }
    }
}

fn known_optional_metadata(rel_path: &str) -> Option<(&'static str, &'static str)> {
    let file_name = rel_path
        .rsplit('/')
        .next()
        .unwrap_or(rel_path)
        .to_ascii_lowercase();
    let compact: String = file_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();

    if file_name.starts_with("complementaryreimagined") && file_name.ends_with(".txt") {
        return Some((
            "Preset optimizado de Complementary",
            "Configuración equilibrada (sombras/nubes/reflejos en Baja-Media, sin FXAA) para jugar fluido con shaders.",
        ));
    }

    const CATALOG: &[(&str, &str, &str)] = &[
        (
            "sodiumdynamiclightsclienttoml",
            "Configuración de luces dinámicas",
            "Activa Sodium Dynamic Lights en modo Fast (antorchas en mano y tiradas, jugadores, TNT y creepers).",
        ),
        (
            "sodiumdynamiclights",
            "Sodium Dynamic Lights",
            "Iluminación dinámica en tiempo real al llevar antorchas u objetos luminosos en la mano.",
        ),
        (
            "sodiumoptionsapi",
            "Sodium Options API",
            "API de opciones de Sodium requerida por Sodium Dynamic Lights.",
        ),
        (
            "sodiumextra",
            "Sodium Extra",
            "Agrega controles granulares de partículas, niebla y animaciones para ganar FPS en PCs gama baja.",
        ),
        (
            "reesessodiumoptions",
            "Reese's Sodium Options",
            "Reorganiza el menú de video de Sodium para que sea más claro y cómodo de navegar.",
        ),
        (
            "txnilib",
            "TxniLib",
            "Librería base requerida por Sodium Dynamic Lights.",
        ),
        (
            "sodium",
            "Sodium",
            "Optimiza el motor gráfico de Minecraft y aumenta notablemente los FPS.",
        ),
        (
            "entityculling",
            "Entity Culling",
            "Evita renderizar entidades y cofres ocultos detrás de paredes; gran mejora de FPS en bases.",
        ),
        (
            "xaerominimap",
            "Xaero's Minimap",
            "Agrega un minimapa en pantalla con puntos de referencia (waypoints).",
        ),
        (
            "xaerosminimap",
            "Xaero's Minimap",
            "Agrega un minimapa en pantalla con puntos de referencia (waypoints).",
        ),
        (
            "xaeroworldmap",
            "Xaero's World Map",
            "Mapa completo del mundo explorado con zoom y marcadores.",
        ),
        (
            "xaerosworldmap",
            "Xaero's World Map",
            "Mapa completo del mundo explorado con zoom y marcadores.",
        ),
        (
            "entitymodelfeatures",
            "Entity Model Features (EMF)",
            "Habilita modelos animados personalizados de mobs (necesario para Fresh Animations).",
        ),
        (
            "entitytexturefeatures",
            "Entity Texture Features (ETF)",
            "Agrega texturas emisivas, aleatorias y parpadeo a mobs (necesario para Fresh Animations).",
        ),
        (
            "freshanimations",
            "Fresh Animations",
            "Paquete de recursos que añade animaciones fluidas y expresivas a los mobs.",
        ),
        (
            "faallextensions",
            "Fresh Animations: Extensiones",
            "Pack oficial con detalles, ojos emisivos, objetos, carcaj, arañas y creepers para Fresh Animations.",
        ),
        (
            "betterlanterns",
            "Better Lanterns",
            "Convierte los faroles y cadenas en modelos 3D detallados manteniendo el estilo vanilla.",
        ),
        (
            "betterleaves",
            "Motschen's Better Leaves",
            "Hace las copas de los árboles más frondosas y naturales manteniendo el estilo vanilla.",
        ),
        (
            "vanillaexperience",
            "Vanilla Experience+",
            "Refina texturas, ítems y detalles del juego conservando la estética original de Minecraft.",
        ),
        (
            "explosiveenhancement",
            "Explosive Enhancement",
            "Mejora visualmente las explosiones con partículas y ondas más realistas.",
        ),
        (
            "complementaryreimagined",
            "Complementary Shaders - Reimagined",
            "Shader estilo Vanilla+ con iluminación, agua y nubes mejoradas (compatible con Distant Horizons).",
        ),
        (
            "xaeroswaystonescompatibility",
            "Xaero's Map x Waystones",
            "Crea waypoints automáticamente en el minimapa y mapa del mundo al activar un Waystone.",
        ),
        (
            "xaerowaystonescompatibility",
            "Xaero's Map x Waystones",
            "Crea waypoints automáticamente en el mapa al descubrir o activar un Waystone.",
        ),
        (
            "mousetweaks",
            "Mouse Tweaks",
            "Mejora la gestión del inventario permitiendo arrastrar ítems con clic sostenido.",
        ),
        (
            "betteradvancements",
            "Better Advancements",
            "Amplía y ordena la pantalla de logros para explorarla cómodamente.",
        ),
        (
            "betterf3toml",
            "Configuración limpia de BetterF3",
            "Deja F3 compacto y colorido (solo FPS, coordenadas, bioma/dimensión y RAM/GPU).",
        ),
        (
            "betterf3",
            "BetterF3",
            "Reemplaza la pantalla de depuración F3 por una vista limpia y con colores.",
        ),
        (
            "okzoomer",
            "OK Zoomer",
            "Agrega zoom suave estilo OptiFine (tecla X sin conflictos).",
        ),
        (
            "betterthirdperson",
            "Better Third Person",
            "Cámara libre 360° en tercera persona (ideal al montar caballos o dragones).",
        ),
        (
            "creativecore",
            "CreativeCore",
            "Librería base requerida por AmbientSounds 6.",
        ),
        (
            "presencefootsteps",
            "Presence Footsteps",
            "Sonidos de pisadas realistas que cambian según el material del suelo.",
        ),
        (
            "fallingleaves",
            "Falling Leaves",
            "Agrega hojas cayendo suavemente de los árboles (se nota incluso sin shaders).",
        ),
        (
            "subtleeffects",
            "Subtle Effects",
            "Partículas ambientales sutiles en antorchas, agua, fuego y golpes.",
        ),
        (
            "notenoughanimations",
            "Not Enough Animations",
            "Añade animaciones en tercera persona al comer, remar, usar mapas y escaleras.",
        ),
        (
            "skinlayers3d",
            "3D Skin Layers",
            "Convierte la segunda capa de las skins de jugadores en relieve 3D real.",
        ),
        (
            "makeupultrafast",
            "MakeUp - Ultra Fast",
            "Shader ultraliviano pensado como alternativa de alto rendimiento para PCs de gama baja.",
        ),
        (
            "enhancedcelestials2shaders",
            "Enhanced Celestials 2: Shaders",
            "Puente de compatibilidad para ver los colores de las lunas especiales con Iris y shaders.",
        ),
        (
            "distanthorizons",
            "Distant Horizons",
            "Extiende drásticamente la distancia de visión generando terreno simplificado (LODs) en el horizonte.",
        ),
        (
            "irisproperties",
            "Configuración inicial de Iris",
            "Preselecciona el shader activo al iniciar el juego.",
        ),
        (
            "iris",
            "Iris Shaders",
            "Permite cargar shaders modernos con alto rendimiento junto a Sodium.",
        ),
        (
            "oculus",
            "Oculus Shaders",
            "Permite cargar shaders modernos con alto rendimiento.",
        ),
        (
            "immediatelyfast",
            "ImmediatelyFast",
            "Acelera el renderizado de entidades, carteles, cofres e interfaz.",
        ),
        (
            "soundphysics",
            "Sound Physics Remastered",
            "Agrega eco realista en cuevas y acústica integrada con Simple Voice Chat.",
        ),
        (
            "ambientsounds",
            "AmbientSounds 6",
            "Añade sonidos ambientales inmersivos según el bioma, clima y dimensión.",
        ),
        (
            "zoomify",
            "Zoomify",
            "Agrega una tecla de zoom suave para ver a distancia.",
        ),
        (
            "appleskin",
            "AppleSkin",
            "Muestra saturación y valores de comida directamente en la barra de hambre.",
        ),
        (
            "jade",
            "Jade",
            "Muestra información útil del bloque o mob al que estás apuntando.",
        ),
        (
            "jei",
            "Just Enough Items (JEI)",
            "Visor de recetas e ítems dentro del inventario.",
        ),
    ];

    for &(needle, name, desc) in CATALOG {
        if compact.starts_with(needle) {
            return Some((name, desc));
        }
    }
    None
}

fn default_item_description(rel_path: &str, category: FileCategory) -> &'static str {
    if rel_path.starts_with("resourcepacks/") {
        return "Paquete de recursos visuales recomendado por el servidor.";
    }
    if rel_path.starts_with("shaderpacks/") {
        return "Paquete de shaders opcional para iluminación y efectos visuales.";
    }
    if rel_path.starts_with("config/") {
        return "Archivo de configuración recomendado para el cliente.";
    }
    match category {
        FileCategory::ClientMod => "Mod opcional del cliente recomendado por el servidor.",
        FileCategory::ClientVisuals => {
            "Mejora visual opcional para gráficos, texturas o animaciones."
        }
        FileCategory::ClientConfig => "Configuración opcional recomendada para el cliente.",
        FileCategory::Required => "Archivo obligatorio requerido por el servidor.",
    }
}

/// Granular user selection for optional manifest categories and individual optional files.
///
/// Backwards-compatible with category-only preferences:
/// - `enabled_categories` defines the default state for each optional category.
/// - `disabled_files` records explicit per-file opt-outs when a category is enabled.
/// - `enabled_files` records explicit per-file opt-ins when a category is disabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionalSelection {
    #[serde(default = "FileCategory::default_enabled_optional")]
    pub enabled_categories: Vec<FileCategory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_files: Vec<String>,
}

impl Default for OptionalSelection {
    fn default() -> Self {
        Self {
            enabled_categories: FileCategory::default_enabled_optional(),
            disabled_files: Vec::new(),
            enabled_files: Vec::new(),
        }
    }
}

impl OptionalSelection {
    #[must_use]
    pub fn from_categories(enabled_categories: Vec<FileCategory>) -> Self {
        Self {
            enabled_categories,
            disabled_files: Vec::new(),
            enabled_files: Vec::new(),
        }
    }

    /// Returns whether a file with `(file_path, category)` should be synchronized.
    #[must_use]
    pub fn is_file_enabled(&self, file_path: &str, category: FileCategory) -> bool {
        if !category.is_optional() {
            return true;
        }
        if self.enabled_files.iter().any(|p| p == file_path) {
            return true;
        }
        if self.disabled_files.iter().any(|p| p == file_path) {
            return false;
        }
        self.enabled_categories.contains(&category)
    }

    /// Counts `(selected, total)` items in `category` given all manifest paths belonging to it.
    #[must_use]
    pub fn category_counts(&self, category: FileCategory, category_paths: &[&str]) -> (usize, usize) {
        let selected = category_paths
            .iter()
            .filter(|path| self.is_file_enabled(path, category))
            .count();
        (selected, category_paths.len())
    }

    /// Selects or deselects every item in `category`, clearing per-file overrides for that category.
    pub fn set_category_all(
        &mut self,
        category: FileCategory,
        enabled: bool,
        category_paths: &[&str],
    ) {
        if enabled {
            if !self.enabled_categories.contains(&category) {
                self.enabled_categories.push(category);
            }
        } else {
            self.enabled_categories.retain(|c| *c != category);
        }

        self.disabled_files
            .retain(|p| !category_paths.contains(&p.as_str()));
        self.enabled_files
            .retain(|p| !category_paths.contains(&p.as_str()));
    }

    /// Toggles a single optional file inside `category` and normalizes full/empty selections back
    /// to clean category-level defaults.
    pub fn set_file_enabled(
        &mut self,
        category: FileCategory,
        file_path: &str,
        enabled: bool,
        category_paths: &[&str],
    ) {
        if !category.is_optional() {
            return;
        }

        let category_default = self.enabled_categories.contains(&category);
        self.disabled_files.retain(|p| p != file_path);
        self.enabled_files.retain(|p| p != file_path);

        if enabled != category_default {
            if enabled {
                self.enabled_files.push(file_path.to_string());
            } else {
                self.disabled_files.push(file_path.to_string());
            }
        }

        if !category_paths.is_empty() {
            let (selected, total) = self.category_counts(category, category_paths);
            if selected == total {
                self.set_category_all(category, true, category_paths);
            } else if selected == 0 {
                self.set_category_all(category, false, category_paths);
            }
        }
    }

    /// Aplica un preset [`OptionalGroup`] sobre todos los archivos opcionales conocidos,
    /// actualizando categorías y overrides individuales en 1 clic sin bloquear cambios posteriores.
    pub fn apply_group<'a, I>(&mut self, group: &OptionalGroup, optional_files: I)
    where
        I: IntoIterator<Item = (&'a str, FileCategory, &'a [String])>,
    {
        let items: Vec<(&str, FileCategory, &[String])> = optional_files.into_iter().collect();
        for category in FileCategory::ALL_OPTIONAL {
            let cat_items: Vec<(&str, &[String])> = items
                .iter()
                .filter(|(_, c, _)| *c == category)
                .map(|(p, _, g)| (*p, *g))
                .collect();
            if cat_items.is_empty() {
                let default_on = group.include_categories.contains(&category);
                self.set_category_all(category, default_on, &[]);
                continue;
            }
            let cat_paths: Vec<&str> = cat_items.iter().map(|(p, _)| *p).collect();
            let default_on = group.include_categories.contains(&category);
            self.set_category_all(category, default_on, &cat_paths);
            for (path, file_groups) in cat_items {
                let enabled = group.includes_file(path, category, file_groups);
                self.set_file_enabled(category, path, enabled, &cat_paths);
            }
        }
    }

    /// Devuelve `true` si la selección actual coincide exactamente con el preset `group`.
    #[must_use]
    pub fn matches_group<'a, I>(&self, group: &OptionalGroup, optional_files: I) -> bool
    where
        I: IntoIterator<Item = (&'a str, FileCategory, &'a [String])>,
    {
        let mut saw_any = false;
        for (path, category, file_groups) in optional_files {
            if !category.is_optional() {
                continue;
            }
            saw_any = true;
            if self.is_file_enabled(path, category)
                != group.includes_file(path, category, file_groups)
            {
                return false;
            }
        }
        saw_any
    }
}

/// Coincidencia simple con comodines `*` y `?` (sin dependencias extra) para `include_files`/`exclude_files`.
#[must_use]
pub fn simple_glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

/// Derives a readable mod/pack name from a manifest relative path when no explicit `name` is set.
#[must_use]
pub fn prettify_filename(rel_path: &str) -> String {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let stem = file_name
        .strip_suffix(".jar")
        .or_else(|| file_name.strip_suffix(".zip"))
        .or_else(|| file_name.strip_suffix(".toml"))
        .or_else(|| file_name.strip_suffix(".json"))
        .or_else(|| file_name.strip_suffix(".yml"))
        .or_else(|| file_name.strip_suffix(".yaml"))
        .unwrap_or(file_name);

    // Strip `+mc...` metadata first, then split on `-` / `_` and stop at loader or version tokens.
    let before_plus = stem.split('+').next().unwrap_or(stem);
    let mut name_tokens: Vec<String> = Vec::new();

    for raw_token in before_plus.split(['-', '_']).filter(|t| !t.is_empty()) {
        let lower = raw_token.to_ascii_lowercase();
        let is_loader = matches!(
            lower.as_str(),
            "neoforge" | "forge" | "fabric" | "quilt" | "standalone" | "all"
        );
        let is_version = is_version_like_token(&lower);

        if !name_tokens.is_empty() && (is_loader || is_version) {
            break;
        }
        if name_tokens.is_empty() && is_loader {
            continue;
        }

        // Split CamelCase words like `FreshAnimations` -> `Fresh Animations`
        for word in split_camel_case(raw_token) {
            name_tokens.push(capitalize_word(&word));
        }
    }

    if name_tokens.is_empty() {
        stem.to_string()
    } else {
        name_tokens.join(" ")
    }
}

fn is_version_like_token(lower: &str) -> bool {
    if lower.starts_with("mc")
        && lower
            .get(2..)
            .is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()))
    {
        return true;
    }
    if lower.starts_with('v')
        && lower
            .get(1..)
            .is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()))
    {
        return true;
    }
    lower.chars().next().is_some_and(|c| c.is_ascii_digit())
}

fn split_camel_case(token: &str) -> Vec<String> {
    let chars: Vec<char> = token.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let mut words = Vec::new();
    let mut current = String::new();
    for (idx, &ch) in chars.iter().enumerate() {
        if idx > 0
            && ch.is_uppercase()
            && (chars[idx - 1].is_lowercase()
                || (chars[idx - 1].is_uppercase()
                    && chars.get(idx + 1).is_some_and(|next| next.is_lowercase())))
        {
            words.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn capitalize_word(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if word.chars().all(|c| !c.is_lowercase()) && word.len() <= 4 {
        return word.to_string();
    }
    let mut out = String::with_capacity(word.len());
    for up in first.to_uppercase() {
        out.push(up);
    }
    out.push_str(chars.as_str());
    out
}

/// Tecla recomendada sin conflictos para `options.txt` (aplicada solo una vez o como delta opcional).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecommendedKeybind {
    pub key: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
}

impl RecommendedKeybind {
    /// Etiqueta corta de ámbito de activación para contextos no globales (`gui`, `mount:*`),
    /// para que el jugador entienda por qué dos acciones pueden compartir tecla sin chocar.
    #[must_use]
    pub fn display_context_label(&self) -> Option<String> {
        let ctx = self.context.trim().to_ascii_lowercase();
        if ctx.is_empty() || ctx == "world" || ctx == "universal" {
            return None;
        }
        if ctx == "gui" {
            return Some("Menú / Inventario".to_string());
        }
        if let Some(mount) = ctx.strip_prefix("mount:") {
            let label = match mount {
                "horse" => "Montado: Caballo".to_string(),
                "dragon" => "Montado: Dragón".to_string(),
                "ship" => "En barco".to_string(),
                other if !other.is_empty() => {
                    let mut chars = other.chars();
                    match chars.next() {
                        Some(first) => {
                            format!("Montado: {}{}", first.to_uppercase(), chars.as_str())
                        }
                        None => return None,
                    }
                }
                _ => return None,
            };
            return Some(label);
        }
        None
    }

    /// Etiqueta legible para la UI (usa `label` del manifiesto o deriva un nombre limpio desde `key`).
    #[must_use]
    pub fn display_label(&self) -> String {
        let trimmed = self.label.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
        let stripped = self
            .key
            .strip_prefix("key_key.")
            .or_else(|| self.key.strip_prefix("key_gui."))
            .or_else(|| self.key.strip_prefix("key_"))
            .unwrap_or(&self.key);
        stripped.replace(['.', '_'], " ")
    }

    /// Formatea un código de tecla de Minecraft (ej. `key.keyboard.caps.lock`) en texto legible.
    #[must_use]
    pub fn display_key_name(&self) -> String {
        format_minecraft_key_code(&self.value)
    }
}

/// Formatea cualquier código de tecla de `options.txt` (ej. `key.keyboard.caps.lock`) en texto legible.
#[must_use]
pub fn format_minecraft_key_code(raw_code: &str) -> String {
    let raw = raw_code.trim();
    let (base, modifier) = match raw.split_once(':') {
        Some((b, m)) => (b, Some(m)),
        None => (raw, None),
    };
    let key_part = if let Some(kbd) = base.strip_prefix("key.keyboard.") {
        match kbd {
            "unknown" => "Sin asignar".to_string(),
            "caps.lock" => "Bloq Mayús".to_string(),
            "minus" => "-".to_string(),
            "equal" => "=".to_string(),
            "semicolon" => ";".to_string(),
            "apostrophe" => "'".to_string(),
            "comma" => ",".to_string(),
            "period" => ".".to_string(),
            "slash" => "/".to_string(),
            "backslash" => "\\".to_string(),
            "left.bracket" => "[".to_string(),
            "right.bracket" => "]".to_string(),
            "grave.accent" => "`".to_string(),
            "space" => "Espacio".to_string(),
            "left.shift" => "Shift Izq.".to_string(),
            "right.shift" => "Shift Der.".to_string(),
            "left.control" => "Ctrl Izq.".to_string(),
            "right.control" => "Ctrl Der.".to_string(),
            "left.alt" => "Alt Izq.".to_string(),
            "right.alt" => "Alt Der.".to_string(),
            other => other.replace('.', " ").to_uppercase(),
        }
    } else if let Some(mouse) = base.strip_prefix("key.mouse.") {
        match mouse {
            "left" => "Clic Izq.".to_string(),
            "right" => "Clic Der.".to_string(),
            "middle" => "Clic Medio".to_string(),
            other => format!("Mouse {other}"),
        }
    } else {
        base.to_string()
    };

    match modifier {
        Some(m) if !m.is_empty() && key_part != "Sin asignar" => {
            format!("{} + {key_part}", m.to_uppercase())
        }
        _ => key_part,
    }
}

/// Validated, client-safe manifest representation (with `side == "server"` entries stripped).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub server: ServerInfo,
    pub minecraft: MinecraftInfo,
    #[serde(default)]
    pub preserve_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_groups: Vec<OptionalGroup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommended_keybinds: Vec<RecommendedKeybind>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keybind_contexts: BTreeMap<String, String>,
    pub files: Vec<ManifestFile>,
}

impl Manifest {
    /// Returns optional client categories present in this manifest in stable UI order.
    #[must_use]
    pub fn available_optional_categories(&self) -> Vec<FileCategory> {
        FileCategory::ALL_OPTIONAL
            .into_iter()
            .filter(|category| self.files.iter().any(|file| file.category == *category))
            .collect()
    }

    /// Returns all manifest files belonging to a specific optional category.
    #[must_use]
    pub fn optional_files_in_category(&self, category: FileCategory) -> Vec<&ManifestFile> {
        self.files
            .iter()
            .filter(|file| file.category == category)
            .collect()
    }

    /// Resolves all target files for synchronization using granular category + per-file selection.
    /// Always includes [`FileCategory::Required`].
    #[must_use]
    pub fn files_for_selection(&self, selection: &OptionalSelection) -> Vec<&ManifestFile> {
        self.files
            .iter()
            .filter(|file| selection.is_file_enabled(&file.path, file.category))
            .collect()
    }

    /// Resolves all target files for synchronization: always includes [`FileCategory::Required`]
    /// plus any file belonging to one of `enabled_optional`.
    #[must_use]
    pub fn files_for_categories(&self, enabled_optional: &[FileCategory]) -> Vec<&ManifestFile> {
        let selection = OptionalSelection::from_categories(enabled_optional.to_vec());
        self.files_for_selection(&selection)
    }
}

#[derive(Debug, Deserialize)]
struct RawManifest {
    schema_version: u32,
    server: ServerInfo,
    minecraft: MinecraftInfo,
    #[serde(default)]
    preserve_files: Vec<String>,
    #[serde(default)]
    optional_groups: Vec<OptionalGroup>,
    #[serde(default)]
    recommended_keybinds: Vec<RecommendedKeybind>,
    #[serde(default)]
    keybind_contexts: BTreeMap<String, String>,
    files: Vec<ManifestFile>,
}

/// Builds a shared `reqwest::Client` configured with rustls, user-agent, and timeouts.
pub fn build_http_client() -> Result<reqwest::Client, ManifestError> {
    let user_agent = format!("{APP_NAME}/{}", env!("CARGO_PKG_VERSION"));
    reqwest::Client::builder()
        .user_agent(user_agent)
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(HTTP_REQUEST_TIMEOUT)
        .build()
        .map_err(ManifestError::from)
}

/// Downloads, parses, sanitizes, and validates a remote `manifest.json`.
pub async fn fetch_manifest(
    client: &reqwest::Client,
    manifest_url: &str,
) -> Result<Manifest, ManifestError> {
    validate_http_url(manifest_url)?;

    let response = client
        .get(manifest_url)
        .send()
        .await?
        .error_for_status()?;
    let body = response.text().await?;

    parse_and_validate_manifest(&body)
}

/// Parses and validates a raw `manifest.json` string.
///
/// - Enforces `schema_version == 1`.
/// - Validates `server.slug` (`[a-z0-9-_]`) and required metadata fields.
/// - Normalizes and validates `preserve_files` against path traversal.
/// - Discards all entries where `side == "server"`.
/// - Normalizes and validates every remaining file's relative path, URL, hash, and uniqueness.
pub fn parse_and_validate_manifest(raw_json: &str) -> Result<Manifest, ManifestError> {
    let raw: RawManifest = serde_json::from_str(raw_json)?;

    if raw.schema_version != SUPPORTED_SCHEMA_VERSION {
        return Err(ManifestError::UnsupportedSchemaVersion {
            expected: SUPPORTED_SCHEMA_VERSION,
            found: raw.schema_version,
        });
    }

    let server_name = raw.server.name.trim().to_string();
    if server_name.is_empty() {
        return Err(ManifestError::EmptyField {
            field: "server.name",
        });
    }
    validate_slug(&raw.server.slug)?;
    let server_address = match raw.server.address {
        Some(raw_addr) => {
            let trimmed = raw_addr.trim().to_string();
            if trimmed.is_empty() {
                None
            } else if trimmed
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(ManifestError::InvalidServerAddress(trimmed));
            } else {
                Some(trimmed)
            }
        }
        None => None,
    };

    let mc_version = raw.minecraft.version.trim().to_string();
    if mc_version.is_empty() {
        return Err(ManifestError::EmptyField {
            field: "minecraft.version",
        });
    }
    if raw.minecraft.required_java == 0 {
        return Err(ManifestError::InvalidJavaVersion(
            raw.minecraft.required_java,
        ));
    }
    let neoforge_version = raw
        .minecraft
        .neoforge_version
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let raw_modloader_version = raw
        .minecraft
        .modloader_version
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    let (modloader, modloader_version, normalized_neoforge) = match raw.minecraft.modloader {
        Some(ModloaderKind::Vanilla) => (Some(ModloaderKind::Vanilla), None, None),
        Some(ModloaderKind::NeoForge) => {
            let ver = raw_modloader_version.or(neoforge_version).ok_or(
                ManifestError::InvalidModloader {
                    reason: "`modloader = \"neoforge\"` requires a non-empty `modloader_version`",
                },
            )?;
            validate_loader_version(&ver)?;
            (Some(ModloaderKind::NeoForge), Some(ver.clone()), Some(ver))
        }
        Some(kind @ (ModloaderKind::Fabric | ModloaderKind::Forge)) => {
            let ver = raw_modloader_version.ok_or(ManifestError::InvalidModloader {
                reason: "`modloader` requires a non-empty `modloader_version`",
            })?;
            validate_loader_version(&ver)?;
            (Some(kind), Some(ver), None)
        }
        None => {
            if let Some(ver) = neoforge_version {
                validate_loader_version(&ver)?;
                (Some(ModloaderKind::NeoForge), Some(ver.clone()), Some(ver))
            } else {
                (None, None, None)
            }
        }
    };

    let mut preserve_files = Vec::with_capacity(raw.preserve_files.len());
    let mut seen_preserve = HashSet::with_capacity(raw.preserve_files.len());
    for entry in raw.preserve_files {
        let normalized = sanitize_relative_path(&entry)?;
        if seen_preserve.insert(normalized.clone()) {
            preserve_files.push(normalized);
        }
    }

    let mut optional_groups = Vec::with_capacity(raw.optional_groups.len());
    let mut seen_groups = HashSet::with_capacity(raw.optional_groups.len());
    for group in raw.optional_groups {
        validate_slug(&group.id)?;
        if !seen_groups.insert(group.id.clone()) {
            return Err(ManifestError::DuplicateOptionalGroup(group.id));
        }
        let name = group.name.trim().to_string();
        if name.is_empty() {
            return Err(ManifestError::EmptyField {
                field: "optional_groups[].name",
            });
        }
        let include_categories: Vec<FileCategory> = group
            .include_categories
            .into_iter()
            .filter(|c| c.is_optional())
            .collect();
        let include_files: Vec<String> = group
            .include_files
            .into_iter()
            .map(|p| p.trim().replace('\\', "/"))
            .filter(|p| !p.is_empty())
            .collect();
        let exclude_files: Vec<String> = group
            .exclude_files
            .into_iter()
            .map(|p| p.trim().replace('\\', "/"))
            .filter(|p| !p.is_empty())
            .collect();
        optional_groups.push(OptionalGroup {
            id: group.id,
            name,
            description: group.description.trim().to_string(),
            include_categories,
            include_files,
            exclude_files,
        });
    }

    let mut recommended_keybinds = Vec::with_capacity(raw.recommended_keybinds.len());
    let mut seen_keybinds = HashSet::with_capacity(raw.recommended_keybinds.len());
    for mut kb in raw.recommended_keybinds {
        kb.key = kb.key.trim().to_string();
        kb.value = kb.value.trim().to_string();
        kb.label = kb.label.trim().to_string();
        kb.group = kb.group.trim().to_string();
        validate_recommended_keybind(&kb)?;
        if !seen_keybinds.insert(kb.key.clone()) {
            return Err(ManifestError::DuplicateKeybind(kb.key));
        }
        recommended_keybinds.push(kb);
    }

    let mut keybind_contexts = BTreeMap::new();
    for (raw_key, raw_ctx) in raw.keybind_contexts {
        let key = raw_key.trim().to_string();
        let ctx = raw_ctx.trim().to_ascii_lowercase();
        if key.starts_with("key_") && key.len() > "key_".len() && !ctx.is_empty() {
            keybind_contexts.insert(key, ctx);
        }
    }
    for kb in &recommended_keybinds {
        if !kb.context.is_empty() {
            keybind_contexts
                .entry(kb.key.clone())
                .or_insert_with(|| kb.context.clone());
        }
    }

    let mut files = Vec::with_capacity(raw.files.len());
    let mut seen_paths = HashSet::with_capacity(raw.files.len());

    for file in raw.files {
        if file.side == FileSide::Server {
            continue;
        }

        let normalized_path = sanitize_relative_path(&file.path)?;
        if !seen_paths.insert(normalized_path.clone()) {
            return Err(ManifestError::DuplicatePath(normalized_path));
        }

        validate_http_url(&file.url)?;
        let normalized_hash =
            normalize_and_validate_hash(&normalized_path, &file.hash, file.hash_format)?;

        let mut clean_file_groups = Vec::with_capacity(file.groups.len());
        for g in file.groups {
            let trimmed = g.trim();
            if !trimmed.is_empty() {
                validate_slug(trimmed)?;
                if !clean_file_groups.iter().any(|x| x == trimmed) {
                    clean_file_groups.push(trimmed.to_string());
                }
            }
        }

        files.push(ManifestFile {
            path: normalized_path,
            url: file.url.trim().to_string(),
            hash: normalized_hash,
            hash_format: file.hash_format,
            size: file.size,
            side: file.side,
            category: file.category,
            name: file.name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()),
            description: file
                .description
                .map(|d| d.trim().to_string())
                .filter(|d| !d.is_empty()),
            groups: clean_file_groups,
        });
    }

    Ok(Manifest {
        schema_version: raw.schema_version,
        server: ServerInfo {
            name: server_name,
            slug: raw.server.slug,
            address: server_address,
        },
        minecraft: MinecraftInfo {
            version: mc_version,
            required_java: raw.minecraft.required_java,
            modloader,
            modloader_version,
            neoforge_version: normalized_neoforge,
        },
        preserve_files,
        optional_groups,
        recommended_keybinds,
        keybind_contexts,
        files,
    })
}

pub fn validate_recommended_keybind(kb: &RecommendedKeybind) -> Result<(), ManifestError> {
    let key = kb.key.trim();
    if !key.starts_with("key_") || key.len() <= "key_".len() {
        return Err(ManifestError::InvalidKeybind {
            key: key.to_string(),
            reason: "key must start with `key_` followed by a non-empty Minecraft keybind id",
        });
    }
    if key.contains(':') || key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ManifestError::InvalidKeybind {
            key: key.to_string(),
            reason: "key must not contain `:`, whitespace, or control characters",
        });
    }
    let val = kb.value.trim();
    if val.is_empty() || val.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ManifestError::InvalidKeybind {
            key: key.to_string(),
            reason: "value must be a non-empty key code without whitespace or control characters",
        });
    }
    Ok(())
}

fn validate_loader_version(version: &str) -> Result<(), ManifestError> {
    let valid = !version.is_empty()
        && !version.contains("..")
        && version
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_' | b'+'));
    if !valid {
        return Err(ManifestError::InvalidModloader {
            reason: "modloader version contains unsafe characters",
        });
    }
    Ok(())
}

/// Validates that `slug` is non-empty, within length limits, and only contains `[a-z0-9-_]`.
pub fn validate_slug(slug: &str) -> Result<(), ManifestError> {
    let valid_chars = slug
        .bytes()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'));

    if slug.is_empty() || slug.len() > MAX_SLUG_LEN || !valid_chars {
        return Err(ManifestError::InvalidSlug(slug.to_string()));
    }

    Ok(())
}

/// Normalizes path separators (`\` -> `/`) and strictly rejects traversal, absolute paths,
/// Windows drive/UNC prefixes, empty segments, and control characters.
pub fn sanitize_relative_path(raw: &str) -> Result<String, ManifestError> {
    if raw.is_empty() || raw.trim().is_empty() {
        return Err(ManifestError::InvalidPath {
            path: raw.to_string(),
            reason: "path is empty",
        });
    }

    if raw.chars().any(char::is_control) {
        return Err(ManifestError::InvalidPath {
            path: raw.to_string(),
            reason: "path contains control characters",
        });
    }

    let normalized = raw.replace('\\', "/");

    if normalized.starts_with('/') {
        return Err(ManifestError::InvalidPath {
            path: raw.to_string(),
            reason: "absolute or UNC paths are not allowed",
        });
    }

    if normalized.ends_with('/') {
        return Err(ManifestError::InvalidPath {
            path: raw.to_string(),
            reason: "path must refer to a file, not a directory",
        });
    }

    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(ManifestError::InvalidPath {
            path: raw.to_string(),
            reason: "drive prefixes are not allowed",
        });
    }

    let mut clean_segments = Vec::new();
    for segment in normalized.split('/') {
        if segment.is_empty() {
            return Err(ManifestError::InvalidPath {
                path: raw.to_string(),
                reason: "path contains empty segment",
            });
        }
        if segment == "." {
            return Err(ManifestError::InvalidPath {
                path: raw.to_string(),
                reason: "current-directory segment `.` is not allowed",
            });
        }
        if segment == ".." {
            return Err(ManifestError::InvalidPath {
                path: raw.to_string(),
                reason: "path traversal segment `..` is not allowed",
            });
        }
        if segment.contains(':') {
            return Err(ManifestError::InvalidPath {
                path: raw.to_string(),
                reason: "forbidden character `:` in path segment",
            });
        }
        clean_segments.push(segment);
    }

    Ok(clean_segments.join("/"))
}

/// Validates that a URL is a well-formed `http://` or `https://` URL with a host.
pub fn validate_http_url(raw_url: &str) -> Result<Url, ManifestError> {
    let trimmed = raw_url.trim();
    let parsed = Url::parse(trimmed).map_err(|err| ManifestError::InvalidUrl {
        url: raw_url.to_string(),
        reason: err.to_string(),
    })?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(ManifestError::InvalidUrl {
                url: raw_url.to_string(),
                reason: format!("unsupported URL scheme `{other}` (expected http or https)"),
            });
        }
    }

    if parsed.host_str().is_none() {
        return Err(ManifestError::InvalidUrl {
            url: raw_url.to_string(),
            reason: "URL is missing a host".to_string(),
        });
    }

    Ok(parsed)
}

fn normalize_and_validate_hash(
    path: &str,
    raw_hash: &str,
    format: HashFormat,
) -> Result<String, ManifestError> {
    let trimmed = raw_hash.trim();
    let expected_len = format.expected_hex_len();

    if trimmed.len() != expected_len {
        return Err(ManifestError::InvalidHash {
            path: path.to_string(),
            format,
            reason: "unexpected hex digest length",
        });
    }

    if !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ManifestError::InvalidHash {
            path: path.to_string(),
            format,
            reason: "digest contains non-hexadecimal characters",
        });
    }

    Ok(trimmed.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sha256(ch: char) -> String {
        std::iter::repeat_n(ch, 64).collect()
    }

    fn sample_sha512(ch: char) -> String {
        std::iter::repeat_n(ch, 128).collect()
    }

    fn valid_manifest_json() -> String {
        let sha512_a = sample_sha512('a');
        let sha512_b = sample_sha512('B');
        let sha256_c = sample_sha256('c');
        let sha256_d = sample_sha256('d');
        let sha256_e = sample_sha256('e');

        format!(
            r#"{{
              "schema_version": 1,
              "server": {{
                "name": "End Realms SMP",
                "slug": "end-realms_2026"
              }},
              "minecraft": {{
                "version": "1.21.1",
                "required_java": 21,
                "neoforge_version": "21.1.268"
              }},
              "preserve_files": [
                "options.txt",
                "config\\voicechat\\voicechat-client.properties",
                "options.txt"
              ],
              "files": [
                {{
                  "path": "mods/lithium-neoforge.jar",
                  "url": "https://cdn.modrinth.com/data/abc/lithium.jar",
                  "hash": "{sha512_a}",
                  "hash_format": "sha512",
                  "size": 540123
                }},
                {{
                  "path": "mods\\sodium-neoforge.jar",
                  "url": "https://cdn.modrinth.com/data/def/sodium.jar",
                  "hash": "{sha512_b}",
                  "hash_format": "sha512",
                  "size": 910200,
                  "side": "client",
                  "category": "client_mod"
                }},
                {{
                  "path": "resourcepacks/recommended-pack.zip",
                  "url": "https://static.example.com/resourcepacks/recommended-pack.zip",
                  "hash": "{sha256_c}",
                  "hash_format": "sha256",
                  "size": 2048000,
                  "side": "client",
                  "category": "client_visuals"
                }},
                {{
                  "path": "config/recommended-client.toml",
                  "url": "https://static.example.com/config/recommended-client.toml",
                  "hash": "{sha256_d}",
                  "hash_format": "sha256",
                  "size": 1024,
                  "side": "client",
                  "category": "client_config"
                }},
                {{
                  "path": "mods/server-only-anti-cheat.jar",
                  "url": "https://static.example.com/server-only.jar",
                  "hash": "{sha256_e}",
                  "hash_format": "sha256",
                  "size": 99999,
                  "side": "server",
                  "category": "required"
                }}
              ]
            }}"#
        )
    }

    #[test]
    fn parses_valid_manifest_filters_server_side_and_applies_defaults()
    -> Result<(), ManifestError> {
        let manifest = parse_and_validate_manifest(&valid_manifest_json())?;

        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.server.name, "End Realms SMP");
        assert_eq!(manifest.server.slug, "end-realms_2026");
        assert_eq!(manifest.minecraft.version, "1.21.1");
        assert_eq!(manifest.minecraft.required_java, 21);
        assert_eq!(
            manifest.minecraft.neoforge_version.as_deref(),
            Some("21.1.268")
        );

        assert_eq!(
            manifest.preserve_files,
            vec![
                "options.txt".to_string(),
                "config/voicechat/voicechat-client.properties".to_string(),
            ]
        );

        // Server-only entry must be discarded.
        assert_eq!(manifest.files.len(), 4);
        assert!(manifest.files.iter().all(|f| f.side != FileSide::Server));

        // Omitted side/category default to Both / Required.
        assert_eq!(manifest.files[0].side, FileSide::Both);
        assert_eq!(manifest.files[0].category, FileCategory::Required);

        // Backslashes normalized and hash lowercased.
        assert_eq!(manifest.files[1].path, "mods/sodium-neoforge.jar");
        assert_eq!(manifest.files[1].hash, sample_sha512('b'));
        assert_eq!(manifest.files[1].category, FileCategory::ClientMod);

        assert_eq!(
            manifest.available_optional_categories(),
            vec![
                FileCategory::ClientMod,
                FileCategory::ClientVisuals,
                FileCategory::ClientConfig,
            ]
        );

        // Required files are always included regardless of enabled optional categories.
        let required_only = manifest.files_for_categories(&[]);
        assert_eq!(required_only.len(), 1);
        assert_eq!(required_only[0].path, "mods/lithium-neoforge.jar");

        let with_mods = manifest.files_for_categories(&[FileCategory::ClientMod]);
        assert_eq!(with_mods.len(), 2);

        Ok(())
    }

    #[test]
    fn rejects_unsupported_schema_version() {
        let json = valid_manifest_json().replace("\"schema_version\": 1", "\"schema_version\": 2");
        let err = parse_and_validate_manifest(&json).expect_err("schema v2 must fail");
        assert!(matches!(
            err,
            ManifestError::UnsupportedSchemaVersion {
                expected: 1,
                found: 2
            }
        ));
    }

    #[test]
    fn rejects_invalid_hash_format() {
        let json = valid_manifest_json().replace("\"sha256\"", "\"md5\"");
        let err = parse_and_validate_manifest(&json).expect_err("md5 must fail");
        assert!(matches!(err, ManifestError::Json(_)));
    }

    #[test]
    fn rejects_invalid_hash_length_or_non_hex() {
        let short = valid_manifest_json().replace(&sample_sha256('c'), "deadbeef");
        let err = parse_and_validate_manifest(&short).expect_err("short hash must fail");
        assert!(matches!(err, ManifestError::InvalidHash { .. }));

        let bad_hex: String = std::iter::repeat_n('g', 64).collect();
        let non_hex = valid_manifest_json().replace(&sample_sha256('c'), &bad_hex);
        let err = parse_and_validate_manifest(&non_hex).expect_err("non-hex hash must fail");
        assert!(matches!(err, ManifestError::InvalidHash { .. }));
    }

    #[test]
    fn validates_server_slug_strictly() {
        assert!(validate_slug("my-server_01").is_ok());
        assert!(validate_slug("a").is_ok());

        for invalid in ["", "MyServer", "my server", "my/server", "../evil", "srv.1"] {
            let err = validate_slug(invalid).expect_err("invalid slug must fail");
            assert!(
                matches!(err, ManifestError::InvalidSlug(_)),
                "unexpected error for `{invalid}`: {err:?}"
            );
        }

        let too_long = "a".repeat(MAX_SLUG_LEN + 1);
        assert!(matches!(
            validate_slug(&too_long),
            Err(ManifestError::InvalidSlug(_))
        ));
    }

    #[test]
    fn sanitizes_paths_and_rejects_traversal_and_unsafe_paths() -> Result<(), ManifestError> {
        assert_eq!(
            sanitize_relative_path(r"mods\sub\example.jar")?,
            "mods/sub/example.jar"
        );
        assert_eq!(sanitize_relative_path("options.txt")?, "options.txt");

        let bad_paths = [
            "",
            "   ",
            "../secret.txt",
            "mods/../../evil.jar",
            r"mods\..\evil.jar",
            "/etc/passwd",
            r"\Windows\System32\cmd.exe",
            r"\\server\share\mod.jar",
            r"C:\Users\player\mod.jar",
            "C:evil.jar",
            "mods/./sodium.jar",
            "mods//sodium.jar",
            "mods/",
            "mods/bad\0name.jar",
            "mods/stream:data.jar",
        ];

        for bad in bad_paths {
            let err = sanitize_relative_path(bad).expect_err("unsafe path must be rejected");
            assert!(
                matches!(err, ManifestError::InvalidPath { .. }),
                "unexpected error for `{bad}`: {err:?}"
            );
        }

        Ok(())
    }

    #[test]
    fn rejects_traversal_in_preserve_files() {
        let json = valid_manifest_json().replace("\"options.txt\"", "\"../outside.txt\"");
        let err = parse_and_validate_manifest(&json).expect_err("traversal in preserve_files must fail");
        assert!(matches!(err, ManifestError::InvalidPath { .. }));
    }

    #[test]
    fn rejects_duplicate_normalized_paths() {
        let sha256 = sample_sha256('a');
        let json = format!(
            r#"{{
              "schema_version": 1,
              "server": {{ "name": "Test", "slug": "test" }},
              "minecraft": {{ "version": "1.21.1", "required_java": 21, "neoforge_version": "21.1.268" }},
              "files": [
                {{
                  "path": "mods/dup.jar",
                  "url": "https://example.com/1.jar",
                  "hash": "{sha256}",
                  "hash_format": "sha256",
                  "size": 10
                }},
                {{
                  "path": "mods\\dup.jar",
                  "url": "https://example.com/2.jar",
                  "hash": "{sha256}",
                  "hash_format": "sha256",
                  "size": 10
                }}
              ]
            }}"#
        );

        let err = parse_and_validate_manifest(&json).expect_err("duplicate paths must fail");
        assert!(matches!(err, ManifestError::DuplicatePath(p) if p == "mods/dup.jar"));
    }

    #[test]
    fn rejects_non_http_urls() {
        let json = valid_manifest_json().replace(
            "https://static.example.com/config/recommended-client.toml",
            "file:///etc/passwd",
        );
        let err = parse_and_validate_manifest(&json).expect_err("file:// URL must fail");
        assert!(matches!(err, ManifestError::InvalidUrl { .. }));
    }

    #[test]
    fn allows_manifest_without_neoforge_version() -> Result<(), ManifestError> {
        let json = r#"{
          "schema_version": 1,
          "server": { "name": "Vanilla Plus", "slug": "vanilla-plus" },
          "minecraft": { "version": "1.21.1", "required_java": 21 },
          "files": []
        }"#;
        let manifest = parse_and_validate_manifest(json)?;
        assert_eq!(manifest.minecraft.neoforge_version, None);
        Ok(())
    }

    #[test]
    fn prettifies_mod_and_resourcepack_filenames() {
        assert_eq!(
            prettify_filename("mods/sodium-neoforge-0.8.15+mc1.21.1.jar"),
            "Sodium"
        );
        assert_eq!(
            prettify_filename("mods/entity_model_features-3.3.17-1.21-neoforge.jar"),
            "Entity Model Features"
        );
        assert_eq!(
            prettify_filename("resourcepacks/FreshAnimations_v1.11.2_1.20+.zip"),
            "Fresh Animations"
        );

        let sample = ManifestFile {
            path: "mods/xaerominimap-neoforge-1.21.1-26.6.0.jar".to_string(),
            url: "https://example.com/x.jar".to_string(),
            hash: sample_sha256('a'),
            hash_format: HashFormat::Sha256,
            size: 100,
            side: FileSide::Client,
            category: FileCategory::ClientMod,
            name: None,
            description: None,
            groups: vec![],
        };
        assert_eq!(sample.display_name(), "Xaero's Minimap");
        assert!(sample.display_description().contains("minimapa"));

        // Explicit manifest metadata overrides built-in catalog
        let custom = ManifestFile {
            name: Some("Mi Mod Custom".to_string()),
            description: Some("Descripción personalizada desde el servidor.".to_string()),
            ..sample.clone()
        };
        assert_eq!(custom.display_name(), "Mi Mod Custom");
        assert_eq!(
            custom.display_description(),
            "Descripción personalizada desde el servidor."
        );

        // Unknown future mod still gets a clean fallback description
        let unknown = ManifestFile {
            path: "mods/future_cool_mod-1.0.0.jar".to_string(),
            name: None,
            description: None,
            ..sample
        };
        assert_eq!(unknown.display_name(), "Future Cool Mod");
        assert!(!unknown.display_description().is_empty());
    }

    #[test]
    fn parses_multi_modloader_and_scalable_optional_groups() -> Result<(), ManifestError> {
        let sha = sample_sha256('a');
        let raw = format!(
            r#"{{
              "schema_version": 1,
              "server": {{ "name": "Fabric Pack", "slug": "fabric-pack" }},
              "minecraft": {{
                "version": "1.21.1",
                "required_java": 21,
                "modloader": "fabric",
                "modloader_version": "0.16.10"
              }},
              "optional_groups": [
                {{
                  "id": "mas-fps",
                  "name": "Más FPS",
                  "description": "Prioriza rendimiento y fluidez",
                  "include_categories": ["client_mod", "client_config"],
                  "exclude_files": ["mods/*iris*"]
                }},
                {{
                  "id": "mas-realismo",
                  "name": "Más realismo",
                  "description": "Incluye visuales, shaders y animaciones",
                  "include_categories": ["client_mod", "client_visuals", "client_config"]
                }}
              ],
              "files": [
                {{
                  "path": "mods/sodium.jar",
                  "url": "https://cdn.example.com/sodium.jar",
                  "hash": "{sha}",
                  "hash_format": "sha256",
                  "size": 100,
                  "side": "client",
                  "category": "client_mod"
                }},
                {{
                  "path": "mods/iris-shaders.jar",
                  "url": "https://cdn.example.com/iris.jar",
                  "hash": "{sha}",
                  "hash_format": "sha256",
                  "size": 200,
                  "side": "client",
                  "category": "client_mod"
                }},
                {{
                  "path": "resourcepacks/FreshAnimations.zip",
                  "url": "https://cdn.example.com/fresh.zip",
                  "hash": "{sha}",
                  "hash_format": "sha256",
                  "size": 300,
                  "side": "client",
                  "category": "client_visuals"
                }},
                {{
                  "path": "mods/distant-horizons.jar",
                  "url": "https://cdn.example.com/dh.jar",
                  "hash": "{sha}",
                  "hash_format": "sha256",
                  "size": 400,
                  "side": "client",
                  "category": "client_mod",
                  "groups": ["mas-realismo"]
                }}
              ]
            }}"#
        );

        let manifest = parse_and_validate_manifest(&raw)?;
        let spec = manifest.minecraft.modloader_spec();
        assert_eq!(spec, ModloaderSpec::Fabric("0.16.10".to_string()));
        assert_eq!(spec.display_badge("1.21.1"), "MC 1.21.1 · Fabric 0.16.10");
        assert_eq!(
            spec.launcher_version_id("1.21.1"),
            "fabric-loader-0.16.10-1.21.1"
        );
        assert_eq!(
            spec.prism_component_uid(),
            Some("net.fabricmc.fabric-loader")
        );
        assert_eq!(manifest.optional_groups.len(), 2);

        let mut sel = OptionalSelection::default();
        let fps_group = &manifest.optional_groups[0];
        let realism_group = &manifest.optional_groups[1];
        let opt_items: Vec<(&str, FileCategory, &[String])> = manifest
            .files
            .iter()
            .filter(|f| f.category.is_optional())
            .map(|f| (f.path.as_str(), f.category, f.groups.as_slice()))
            .collect();

        // "Más FPS": includes sodium, excludes iris (glob), excludes FreshAnimations (category) and distant-horizons (explicit group)
        sel.apply_group(fps_group, opt_items.iter().copied());
        assert!(sel.matches_group(fps_group, opt_items.iter().copied()));
        assert!(!sel.matches_group(realism_group, opt_items.iter().copied()));
        assert!(sel.is_file_enabled("mods/sodium.jar", FileCategory::ClientMod));
        assert!(!sel.is_file_enabled("mods/iris-shaders.jar", FileCategory::ClientMod));
        assert!(!sel.is_file_enabled("resourcepacks/FreshAnimations.zip", FileCategory::ClientVisuals));
        assert!(!sel.is_file_enabled("mods/distant-horizons.jar", FileCategory::ClientMod));

        // "Más realismo": includes all 4 (sodium + iris + FreshAnimations + distant-horizons)
        sel.apply_group(realism_group, opt_items.iter().copied());
        assert!(sel.matches_group(realism_group, opt_items.iter().copied()));
        assert!(sel.is_file_enabled("mods/iris-shaders.jar", FileCategory::ClientMod));
        assert!(sel.is_file_enabled("resourcepacks/FreshAnimations.zip", FileCategory::ClientVisuals));
        assert!(sel.is_file_enabled("mods/distant-horizons.jar", FileCategory::ClientMod));

        Ok(())
    }

    #[test]
    fn optional_selection_handles_per_file_and_category_toggles() {
        let paths = [
            "mods/sodium.jar",
            "mods/xaerominimap.jar",
            "mods/xaeroworldmap.jar",
        ];
        let mut selection = OptionalSelection::default();
        assert_eq!(selection.category_counts(FileCategory::ClientMod, &paths), (3, 3));

        // Disable one item -> partial selection (2/3)
        selection.set_file_enabled(FileCategory::ClientMod, "mods/xaeroworldmap.jar", false, &paths);
        assert_eq!(selection.category_counts(FileCategory::ClientMod, &paths), (2, 3));
        assert!(selection.is_file_enabled("mods/sodium.jar", FileCategory::ClientMod));
        assert!(!selection.is_file_enabled("mods/xaeroworldmap.jar", FileCategory::ClientMod));

        // Re-enabling the disabled item normalizes back to clean category-all (no overrides)
        selection.set_file_enabled(FileCategory::ClientMod, "mods/xaeroworldmap.jar", true, &paths);
        assert_eq!(selection.category_counts(FileCategory::ClientMod, &paths), (3, 3));
        assert!(selection.disabled_files.is_empty());
        assert!(selection.enabled_files.is_empty());

        // Deselect all -> 0/3; then enable only 1 item -> 1/3 via enabled_files
        selection.set_category_all(FileCategory::ClientMod, false, &paths);
        assert_eq!(selection.category_counts(FileCategory::ClientMod, &paths), (0, 3));

        selection.set_file_enabled(FileCategory::ClientMod, "mods/sodium.jar", true, &paths);
        assert_eq!(selection.category_counts(FileCategory::ClientMod, &paths), (1, 3));
        assert!(selection.is_file_enabled("mods/sodium.jar", FileCategory::ClientMod));
        assert!(!selection.is_file_enabled("mods/xaerominimap.jar", FileCategory::ClientMod));
    }

    #[test]
    fn formats_keybind_context_labels_cleanly() {
        let make = |context: &str| RecommendedKeybind {
            key: "key_key.test".to_string(),
            value: "key.keyboard.x".to_string(),
            label: "Test".to_string(),
            group: "Mod".to_string(),
            context: context.to_string(),
        };
        assert_eq!(make("").display_context_label(), None);
        assert_eq!(make("world").display_context_label(), None);
        assert_eq!(make("universal").display_context_label(), None);
        assert_eq!(
            make("gui").display_context_label().as_deref(),
            Some("Menú / Inventario")
        );
        assert_eq!(
            make("mount:horse").display_context_label().as_deref(),
            Some("Montado: Caballo")
        );
        assert_eq!(
            make("mount:dragon").display_context_label().as_deref(),
            Some("Montado: Dragón")
        );
        assert_eq!(
            make("mount:ship").display_context_label().as_deref(),
            Some("En barco")
        );
        assert_eq!(
            make("mount:mech").display_context_label().as_deref(),
            Some("Montado: Mech")
        );
    }

    #[test]
    fn builds_shared_http_client() -> Result<(), ManifestError> {
        let _client = build_http_client()?;
        Ok(())
    }
}
