//! Sincronización segura de la clave `resourcePacks:` dentro de `options.txt`.
//!
//! Activa los resourcepacks gestionados por ShulkerSync y retira los desactivados sin modificar
//! ninguna otra preferencia del jugador ni packs propios, creando backup `.bak` antes de escribir.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::fs_util::write_atomic_sync;
use crate::manifest::{RecommendedKeybind, format_minecraft_key_code};

pub const OPTIONS_TXT_FILE_NAME: &str = "options.txt";
const RESOURCE_PACKS_PREFIX: &str = "resourcePacks:";
const VERSION_PREFIX: &str = "version:";

/// Returns the Mojang `options.txt` `version:` DataVersion for a given Minecraft release.
///
/// Including `version:<N>` when creating/updating a minimal `options.txt` is CRITICAL on modern
/// Minecraft (1.13+): without it, `DataFixerUpper` assumes version `0` (pre-1.13 LWJGL 2),
/// invokes `OptionsKeyLwjgl3Fix`, fails with `NumberFormatException` on `key.keyboard.*` values,
/// and discards the entire `options.txt` (resetting both `resourcePacks` and keybinds).
#[must_use]
pub fn minecraft_options_data_version(mc_version: &str) -> u32 {
    match mc_version.trim() {
        "1.21.5" => 4325,
        "1.21.4" => 4189,
        "1.21.3" => 4082,
        "1.21.2" => 4080,
        "1.21.1" => 3955,
        "1.21" | "1.21.0" => 3953,
        "1.20.6" => 3839,
        "1.20.5" => 3837,
        "1.20.4" => 3700,
        "1.20.3" => 3698,
        "1.20.2" => 3578,
        "1.20.1" => 3465,
        "1.20" | "1.20.0" => 3463,
        "1.19.4" => 3337,
        "1.19.3" => 3218,
        "1.19.2" => 3120,
        "1.18.2" => 2975,
        // Safe modern default (>= 1519 so LWJGL 2->3 fixer never runs on `key.keyboard.*`).
        _ => 3955,
    }
}

fn ensure_version_line(lines: &mut Vec<String>, data_version: u32) -> bool {
    if lines.iter().any(|l| l.starts_with(VERSION_PREFIX)) {
        return false;
    }
    lines.insert(0, format!("{VERSION_PREFIX}{data_version}"));
    true
}

#[derive(Debug, Error)]
pub enum OptionsTxtError {
    #[error("I/O error accessing `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid `resourcePacks` JSON array in `{path}`: {source}")]
    InvalidResourcePacks {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionsTxtOutcome {
    Created { added: Vec<String> },
    Updated { added: Vec<String>, removed: Vec<String> },
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeybindsSyncOutcome {
    Created { applied: Vec<String> },
    Updated { applied: Vec<String> },
    Unchanged,
}

/// Converts a manifest relative path like `resourcepacks/FreshAnimations_v1.11.2_1.20+.zip`
/// into the Minecraft `options.txt` pack ID `file/FreshAnimations_v1.11.2_1.20+.zip`.
/// Returns `None` for paths outside `resourcepacks/` or nested subdirectories.
#[must_use]
pub fn resource_pack_id_from_path(rel_path: &str) -> Option<String> {
    let normalized = rel_path.replace('\\', "/");
    let file_name = normalized.strip_prefix("resourcepacks/")?;
    if file_name.is_empty() || file_name.contains('/') {
        return None;
    }
    Some(format!("file/{file_name}"))
}

/// Automatically enables synced resource packs (and removes previously-managed disabled ones)
/// inside `<game_dir>/options.txt` without touching any other game option or user-owned pack:
///
/// - If `options.txt` does not exist and `enabled_paths` has at least one resource pack, creates
///   a minimal `options.txt` containing `resourcePacks:["vanilla",...]` (Minecraft fills in all
///   remaining defaults on first launch while keeping the packs enabled).
/// - If `options.txt` exists, creates `options.txt.bak`, updates only the `resourcePacks:` line
///   (appending newly enabled packs at the end for higher priority, removing disabled ShulkerSync
///   packs), preserves line endings and all other settings, and writes atomically via `.tmp` + `rename`.
/// - If the existing `resourcePacks:` value is invalid JSON, returns an error without modifying the file.
fn is_base_texture_overhaul_pack(pack_id: &str) -> bool {
    let lower = pack_id.to_ascii_lowercase();
    lower.contains("vanilla experience") || lower.contains("vanillaexperience")
}

fn is_focused_visual_addon_pack(pack_id: &str) -> bool {
    let lower = pack_id.to_ascii_lowercase();
    lower.contains("freshanimations")
        || lower.starts_with("file/fa+")
        || lower.contains("better+lanterns")
        || lower.contains("betterlanterns")
        || lower.contains("better-leaves")
        || lower.contains("betterleaves")
}

fn is_fresh_animations_extension_pack(pack_id: &str) -> bool {
    let lower = pack_id.to_ascii_lowercase();
    lower.starts_with("file/fa+") || lower.contains("freshanimations") && lower.contains("extension")
}

/// Ensures resource packs sit in proper layering order inside Minecraft's `resourcePacks:[...]`
/// array (where later entries have HIGHER priority):
/// 1. Base texture overhauls (e.g. `Vanilla Experience+`) sit BEFORE focused add-ons (`Better Lanterns`,
///    `Better Leaves`, `FreshAnimations`, `FA+All_Extensions`) so 3D models & mob animations win.
/// 2. FreshAnimations extensions (`FA+...`) sit AFTER base `FreshAnimations`.
fn ensure_extension_pack_order(packs: &mut Vec<String>) {
    // 1. Place base texture overhauls before the first focused add-on pack if they appear after one.
    if let Some(first_addon_idx) = packs.iter().position(|p| is_focused_visual_addon_pack(p)) {
        let mut misplaced_bases = Vec::new();
        let mut idx = first_addon_idx + 1;
        while idx < packs.len() {
            if is_base_texture_overhaul_pack(&packs[idx]) {
                misplaced_bases.push(packs.remove(idx));
            } else {
                idx += 1;
            }
        }
        if !misplaced_bases.is_empty() {
            packs.splice(first_addon_idx..first_addon_idx, misplaced_bases);
        }
    }

    // 2. Place FreshAnimations extension packs after base FreshAnimations.
    let last_base_fa = packs.iter().rposition(|pack| {
        let lower = pack.to_ascii_lowercase();
        lower.contains("freshanimations") && !is_fresh_animations_extension_pack(pack)
    });
    let Some(base_idx) = last_base_fa else {
        return;
    };

    let mut misplaced = Vec::new();
    let mut idx = 0;
    while idx < base_idx - misplaced.len() {
        if is_fresh_animations_extension_pack(&packs[idx]) {
            misplaced.push(packs.remove(idx));
        } else {
            idx += 1;
        }
    }
    if !misplaced.is_empty() {
        let insert_at = packs
            .iter()
            .rposition(|pack| {
                let lower = pack.to_ascii_lowercase();
                lower.contains("freshanimations") && !is_fresh_animations_extension_pack(pack)
            })
            .map(|pos| pos + 1)
            .unwrap_or(packs.len());
        packs.splice(insert_at..insert_at, misplaced);
    }
}

pub fn sync_resource_packs_in_options_txt(
    game_dir: &Path,
    minecraft_version: &str,
    enabled_paths: &[String],
    removed_paths: &[String],
) -> Result<OptionsTxtOutcome, OptionsTxtError> {
    let data_version = minecraft_options_data_version(minecraft_version);
    let mut enabled_ids: Vec<String> = dedup_ordered(
        enabled_paths
            .iter()
            .filter_map(|p| resource_pack_id_from_path(p)),
    );
    ensure_extension_pack_order(&mut enabled_ids);
    let enabled_set: HashSet<&str> = enabled_ids.iter().map(String::as_str).collect();
    let removed_set: HashSet<String> = removed_paths
        .iter()
        .filter_map(|p| resource_pack_id_from_path(p))
        .filter(|id| !enabled_set.contains(id.as_str()))
        .collect();

    if enabled_ids.is_empty() && removed_set.is_empty() {
        return Ok(OptionsTxtOutcome::Unchanged);
    }

    let path = game_dir.join(OPTIONS_TXT_FILE_NAME);
    if !path.exists() {
        if enabled_ids.is_empty() {
            return Ok(OptionsTxtOutcome::Unchanged);
        }

        let mut packs = Vec::with_capacity(enabled_ids.len() + 1);
        packs.push("vanilla".to_string());
        packs.extend(enabled_ids.iter().cloned());

        let serialized_list =
            serde_json::to_string(&packs).map_err(|source| OptionsTxtError::InvalidResourcePacks {
                path: path.clone(),
                source,
            })?;
        let content =
            format!("{VERSION_PREFIX}{data_version}\n{RESOURCE_PACKS_PREFIX}{serialized_list}\n");

        write_atomic(&path, content.as_bytes(), false)?;
        return Ok(OptionsTxtOutcome::Created { added: enabled_ids });
    }

    let raw = fs::read_to_string(&path).map_err(|source| OptionsTxtError::Io {
        path: path.clone(),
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

    let added_version = ensure_version_line(&mut lines, data_version);
    let mut added = Vec::new();
    let mut removed = Vec::new();

    if let Some(line_idx) = lines
        .iter()
        .position(|line| line.starts_with(RESOURCE_PACKS_PREFIX))
    {
        let json_part = lines[line_idx][RESOURCE_PACKS_PREFIX.len()..].trim();
        let mut packs: Vec<String> = serde_json::from_str(json_part).map_err(|source| {
            OptionsTxtError::InvalidResourcePacks {
                path: path.clone(),
                source,
            }
        })?;

        let original_packs = packs.clone();

        packs.retain(|pack| {
            if removed_set.contains(pack) {
                removed.push(pack.clone());
                false
            } else {
                true
            }
        });

        for id in &enabled_ids {
            if !packs.iter().any(|existing| existing == id) {
                packs.push(id.clone());
                added.push(id.clone());
            }
        }
        ensure_extension_pack_order(&mut packs);

        if packs == original_packs && !added_version {
            return Ok(OptionsTxtOutcome::Unchanged);
        }

        let serialized_list =
            serde_json::to_string(&packs).map_err(|source| OptionsTxtError::InvalidResourcePacks {
                path: path.clone(),
                source,
            })?;
        lines[line_idx] = format!("{RESOURCE_PACKS_PREFIX}{serialized_list}");
    } else {
        if enabled_ids.is_empty() && !added_version {
            return Ok(OptionsTxtOutcome::Unchanged);
        }

        if !enabled_ids.is_empty() {
            let mut packs = Vec::with_capacity(enabled_ids.len() + 1);
            packs.push("vanilla".to_string());
            for id in &enabled_ids {
                packs.push(id.clone());
                added.push(id.clone());
            }
            let serialized_list = serde_json::to_string(&packs).map_err(|source| {
                OptionsTxtError::InvalidResourcePacks {
                    path: path.clone(),
                    source,
                }
            })?;
            lines.push(format!("{RESOURCE_PACKS_PREFIX}{serialized_list}"));
        }
    }

    let mut output = lines.join(line_ending);
    if had_trailing_newline || !output.is_empty() {
        output.push_str(line_ending);
    }

    write_atomic(&path, output.as_bytes(), true)?;
    Ok(OptionsTxtOutcome::Updated { added, removed })
}

/// Applies only the given `keybinds` inside `<game_dir>/options.txt` without touching any other
/// game option, resource pack, or unrelated player keybind:
///
/// - If `options.txt` does not exist, creates a minimal `options.txt` containing only these
///   `key_...:<value>` lines (Minecraft populates all remaining defaults on first launch).
/// - If `options.txt` already exists, creates `options.txt.bak`, replaces only matching `key_...:`
///   lines in place (or appends missing ones), preserves CRLF/LF endings and all other lines, and
///   writes atomically via `.tmp` + `rename`.
pub fn apply_keybinds_in_options_txt(
    game_dir: &Path,
    minecraft_version: &str,
    keybinds: &[RecommendedKeybind],
) -> Result<KeybindsSyncOutcome, OptionsTxtError> {
    if keybinds.is_empty() {
        return Ok(KeybindsSyncOutcome::Unchanged);
    }

    let data_version = minecraft_options_data_version(minecraft_version);
    let path = game_dir.join(OPTIONS_TXT_FILE_NAME);
    if !path.exists() {
        let mut applied = Vec::with_capacity(keybinds.len());
        let mut content = format!("{VERSION_PREFIX}{data_version}\n");
        for kb in keybinds {
            content.push_str(&kb.key);
            content.push(':');
            content.push_str(&kb.value);
            content.push('\n');
            applied.push(kb.key.clone());
        }
        write_atomic(&path, content.as_bytes(), false)?;
        return Ok(KeybindsSyncOutcome::Created { applied });
    }

    let raw = fs::read_to_string(&path).map_err(|source| OptionsTxtError::Io {
        path: path.clone(),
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

    let added_version = ensure_version_line(&mut lines, data_version);

    let mut existing_index: HashMap<String, usize> = HashMap::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some((k, _)) = line.split_once(':')
            && k.starts_with("key_")
        {
            existing_index.insert(k.to_string(), idx);
        }
    }

    let mut applied = Vec::new();
    for kb in keybinds {
        let desired_line = format!("{}:{}", kb.key, kb.value);
        if let Some(&idx) = existing_index.get(&kb.key) {
            if lines[idx] != desired_line {
                lines[idx] = desired_line;
                applied.push(kb.key.clone());
            }
        } else {
            existing_index.insert(kb.key.clone(), lines.len());
            lines.push(desired_line);
            applied.push(kb.key.clone());
        }
    }

    if applied.is_empty() && !added_version {
        return Ok(KeybindsSyncOutcome::Unchanged);
    }

    let mut output = lines.join(line_ending);
    if had_trailing_newline || !output.is_empty() {
        output.push_str(line_ending);
    }

    write_atomic(&path, output.as_bytes(), true)?;
    Ok(KeybindsSyncOutcome::Updated { applied })
}

/// Detalle de una tecla existente en `options.txt` que se sobrescribirá o chocará al aplicar
/// las teclas recomendadas del servidor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindConflict {
    pub key: String,
    pub action_label: String,
    pub action_group: String,
    /// Tecla que tenía asignada esta misma función en `options.txt` (si era diferente).
    pub current_key: Option<String>,
    /// Nueva tecla recomendada que se va a escribir.
    pub new_key: String,
    /// Otras funciones del usuario (fuera del pack recomendado) que ya usaban esa misma tecla física.
    pub colliding_actions: Vec<String>,
}

/// Contexto de activación de una tecla dentro de Minecraft (espeja el modelo de `shulkersync-manifest-gen`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum KeyContext {
    World,
    Gui,
    Mount(String),
    Universal,
}

impl KeyContext {
    fn parse(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        if lower == "gui" || lower == "inventory" {
            Self::Gui
        } else if lower == "universal" {
            Self::Universal
        } else if let Some(kind) = lower.strip_prefix("mount:") {
            let clean = kind.trim();
            if clean.is_empty() {
                Self::Mount("generic".to_string())
            } else {
                Self::Mount(clean.to_string())
            }
        } else {
            Self::World
        }
    }
}

/// Determina si dos contextos de teclas colisionan en juego real:
/// - `Universal` colisiona con todo.
/// - `Gui` solo colisiona con `Gui` y `Universal` (no con `World` ni `Mount`).
/// - `Mount(a)` y `Mount(b)` NO colisionan si `a != b` (no podés montar caballo y dragón a la vez),
///   pero sí colisionan con `World` (salvo acciones vanilla de movimiento/mano reutilizadas al montar).
fn contexts_conflict(a: &KeyContext, b: &KeyContext) -> bool {
    match (a, b) {
        (KeyContext::Universal, _) | (_, KeyContext::Universal) => true,
        (KeyContext::Gui, KeyContext::Gui) => true,
        (KeyContext::Gui, _) | (_, KeyContext::Gui) => false,
        (KeyContext::Mount(x), KeyContext::Mount(y)) => x == y,
        (KeyContext::World, _) | (_, KeyContext::World) => true,
    }
}

/// Acciones vanilla de movimiento/uso a pie que las monturas reutilizan legítimamente
/// (ej. `Space` para volar hacia arriba o `Shift` para descender).
fn is_vanilla_reusable_by_mount(options_key: &str) -> bool {
    matches!(
        options_key,
        "key_key.forward"
            | "key_key.back"
            | "key_key.left"
            | "key_key.right"
            | "key_key.jump"
            | "key_key.sneak"
            | "key_key.sprint"
            | "key_key.swapOffhand"
            | "key_key.attack"
            | "key_key.use"
            | "key_key.pickItem"
    )
}

/// Fallback determinista cuando `manifest.keybind_contexts` no trae una tecla (ej. manifiestos viejos
/// o mods instalados manualmente por el jugador).
fn infer_keybind_context(options_key: &str, label: &str, group: &str) -> KeyContext {
    if matches!(
        options_key,
        "key_key.screenshot" | "key_key.fullscreen" | "key_key.hideGui"
    ) {
        return KeyContext::Universal;
    }

    let combined = format!(
        "{} {} {}",
        options_key.to_ascii_lowercase(),
        label.to_ascii_lowercase(),
        group.to_ascii_lowercase()
    );

    if combined.contains("jei")
        || combined.contains("tooltip")
        || combined.contains("sophisticatedcore")
        || combined.contains("transfer_to_")
        || combined.contains("trashslot")
        || combined.contains("mousetweaks")
        || combined.contains(".sort")
        || combined.contains("recipe")
        || combined.contains("bookmark")
        || combined.contains("cheat")
    {
        return KeyContext::Gui;
    }

    if combined.contains("horse") || combined.contains("swem") {
        return KeyContext::Mount("horse".to_string());
    }
    if combined.contains("dragon") || combined.contains("iceandfire") {
        return KeyContext::Mount("dragon".to_string());
    }
    if combined.contains("smallships")
        || combined.contains("ship_sail")
        || combined.contains("cannon_barrel")
    {
        return KeyContext::Mount("ship".to_string());
    }

    KeyContext::World
}

fn resolve_key_context(
    options_key: &str,
    explicit_ctx: &str,
    label: &str,
    group: &str,
    known_contexts: &BTreeMap<String, String>,
) -> KeyContext {
    let trimmed = explicit_ctx.trim();
    if !trimmed.is_empty() {
        return KeyContext::parse(trimmed);
    }
    if let Some(ctx) = known_contexts.get(options_key) {
        return KeyContext::parse(ctx);
    }
    infer_keybind_context(options_key, label, group)
}

/// Analiza `<game_dir>/options.txt` (solo lectura) para informar al jugador qué teclas
/// personalizadas se sobrescribirían o chocarían en un contexto incompatible antes de aplicar.
#[must_use]
pub fn preview_keybind_conflicts(
    game_dir: &Path,
    keybinds: &[RecommendedKeybind],
) -> Vec<KeybindConflict> {
    preview_keybind_conflicts_with_contexts(game_dir, keybinds, &BTreeMap::new())
}

/// Variante sensible al contexto de [`preview_keybind_conflicts`]: usa `known_contexts` publicado
/// en `manifest.json` (con fallback a heurísticas deterministas) para no reportar falsos positivos
/// entre ámbitos incompatibles (ej. `world` vs `gui` o `mount:horse` vs `mount:dragon`).
#[must_use]
pub fn preview_keybind_conflicts_with_contexts(
    game_dir: &Path,
    keybinds: &[RecommendedKeybind],
    known_contexts: &BTreeMap<String, String>,
) -> Vec<KeybindConflict> {
    if keybinds.is_empty() {
        return Vec::new();
    }
    let path = game_dir.join(OPTIONS_TXT_FILE_NAME);
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };

    let mut existing: HashMap<String, String> = HashMap::new();
    for raw_line in raw.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((k, v)) = line.split_once(':')
            && k.starts_with("key_")
        {
            existing.insert(k.to_string(), v.trim().to_string());
        }
    }

    let recommended_keys: HashSet<&str> = keybinds.iter().map(|kb| kb.key.as_str()).collect();
    let mut conflicts = Vec::new();

    for kb in keybinds {
        let target_val = kb.value.trim();
        // Si esta tecla ya tiene exactamente el valor recomendado en `options.txt`, aplicarla no
        // realiza ningún cambio ni introduce un nuevo choque (evita falsos positivos tras confirmar).
        if existing
            .get(&kb.key)
            .is_some_and(|cur| cur.as_str() == target_val)
        {
            continue;
        }
        let current_key = existing
            .get(&kb.key)
            .map(|cur| format_minecraft_key_code(cur));

        let kb_ctx = resolve_key_context(
            &kb.key,
            &kb.context,
            &kb.label,
            &kb.group,
            known_contexts,
        );

        let mut colliding_actions: Vec<String> = Vec::new();
        if target_val != "key.keyboard.unknown" && !target_val.is_empty() {
            for (other_key, other_val) in &existing {
                if other_key == &kb.key
                    || recommended_keys.contains(other_key.as_str())
                    || other_val != target_val
                {
                    continue;
                }
                if matches!(kb_ctx, KeyContext::Mount(_)) && is_vanilla_reusable_by_mount(other_key)
                {
                    continue;
                }
                let other_ctx = resolve_key_context(other_key, "", "", "", known_contexts);
                if matches!(other_ctx, KeyContext::Mount(_)) && is_vanilla_reusable_by_mount(&kb.key)
                {
                    continue;
                }
                if contexts_conflict(&kb_ctx, &other_ctx) {
                    colliding_actions.push(friendly_key_action_name(other_key));
                }
            }
            colliding_actions.sort();
            colliding_actions.dedup();
        }

        if current_key.is_some() || !colliding_actions.is_empty() {
            conflicts.push(KeybindConflict {
                key: kb.key.clone(),
                action_label: kb.display_label(),
                action_group: kb.group.clone(),
                current_key,
                new_key: kb.display_key_name(),
                colliding_actions,
            });
        }
    }

    conflicts
}

/// Traduce IDs estándar de controles de Minecraft en `options.txt` a nombres entendibles en español.
fn friendly_key_action_name(raw_key: &str) -> String {
    match raw_key {
        "key_key.forward" => "Avanzar".to_string(),
        "key_key.back" => "Retroceder".to_string(),
        "key_key.left" => "Izquierda".to_string(),
        "key_key.right" => "Derecha".to_string(),
        "key_key.jump" => "Saltar".to_string(),
        "key_key.sneak" => "Agacharse".to_string(),
        "key_key.sprint" => "Correr".to_string(),
        "key_key.inventory" => "Inventario".to_string(),
        "key_key.swapOffhand" => "Cambiar de mano".to_string(),
        "key_key.drop" => "Soltar ítem".to_string(),
        "key_key.use" => "Usar ítem / Colocar bloque".to_string(),
        "key_key.attack" => "Atacar / Romper".to_string(),
        "key_key.pickItem" => "Elegir bloque".to_string(),
        "key_key.chat" => "Abrir chat".to_string(),
        "key_key.command" => "Abrir comando".to_string(),
        "key_key.playerlist" => "Lista de jugadores".to_string(),
        "key_key.togglePerspective" => "Cambiar cámara".to_string(),
        "key_key.screenshot" => "Captura de pantalla".to_string(),
        "key_key.fullscreen" => "Pantalla completa".to_string(),
        "key_key.advancements" => "Logros / Avances".to_string(),
        "key_key.socialInteractions" => "Interacciones sociales".to_string(),
        other => {
            let stripped = other
                .strip_prefix("key_key.")
                .or_else(|| other.strip_prefix("key_gui."))
                .or_else(|| other.strip_prefix("key_"))
                .unwrap_or(other);
            stripped.replace(['.', '_'], " ")
        }
    }
}

fn dedup_ordered(iter: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in iter {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn write_atomic(path: &Path, content: &[u8], backup_existing: bool) -> Result<(), OptionsTxtError> {
    write_atomic_sync(path, content, backup_existing)
        .map_err(|(err_path, source)| OptionsTxtError::Io { path: err_path, source })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn maps_only_top_level_resourcepack_paths() {
        assert_eq!(
            resource_pack_id_from_path("resourcepacks/FreshAnimations_v1.11.2_1.20+.zip"),
            Some("file/FreshAnimations_v1.11.2_1.20+.zip".to_string())
        );
        assert_eq!(resource_pack_id_from_path("mods/entity_model_features.jar"), None);
        assert_eq!(resource_pack_id_from_path("shaderpacks/Complementary.zip"), None);
        assert_eq!(resource_pack_id_from_path("resourcepacks/nested/pack.zip"), None);
    }

    #[test]
    fn creates_minimal_options_txt_on_fresh_install_and_is_idempotent()
    -> Result<(), OptionsTxtError> {
        let dir = tempdir().expect("tempdir");
        let enabled = vec![
            "mods/entity_model_features.jar".to_string(),
            "resourcepacks/FreshAnimations_v1.11.2_1.20+.zip".to_string(),
        ];

        let outcome = sync_resource_packs_in_options_txt(dir.path(), "1.21.1", &enabled, &[])?;
        assert_eq!(
            outcome,
            OptionsTxtOutcome::Created {
                added: vec!["file/FreshAnimations_v1.11.2_1.20+.zip".to_string()]
            }
        );

        let content = fs::read_to_string(dir.path().join(OPTIONS_TXT_FILE_NAME)).expect("read");
        assert_eq!(
            content,
            "version:3955\nresourcePacks:[\"vanilla\",\"file/FreshAnimations_v1.11.2_1.20+.zip\"]\n"
        );

        // Second sync is a no-op
        assert_eq!(
            sync_resource_packs_in_options_txt(dir.path(), "1.21.1", &enabled, &[])?,
            OptionsTxtOutcome::Unchanged
        );
        Ok(())
    }

    #[test]
    fn orders_fresh_animations_extensions_after_base_pack_for_higher_priority()
    -> Result<(), OptionsTxtError> {
        let dir = tempdir().expect("tempdir");
        // Alphabetical order from manifest.json puts Better Lanterns & FA+All_Extensions BEFORE
        // FreshAnimations, and `§6§lVanilla Experience+§0.zip` LAST (because `§` > `Z`).
        let enabled = vec![
            "resourcepacks/Better+Lanterns+v1.2(mc-1.21).zip".to_string(),
            "resourcepacks/Better-Leaves-9.6.zip".to_string(),
            "resourcepacks/FA+All_Extensions-v1.10.3.zip".to_string(),
            "resourcepacks/FreshAnimations_v1.11.3_1.20+.zip".to_string(),
            "resourcepacks/§6§lVanilla Experience+§0.zip".to_string(),
        ];

        sync_resource_packs_in_options_txt(dir.path(), "1.21.1", &enabled, &[])?;

        let content = fs::read_to_string(dir.path().join(OPTIONS_TXT_FILE_NAME)).expect("read");
        assert_eq!(
            content,
            "version:3955\nresourcePacks:[\"vanilla\",\"file/§6§lVanilla Experience+§0.zip\",\"file/Better+Lanterns+v1.2(mc-1.21).zip\",\"file/Better-Leaves-9.6.zip\",\"file/FreshAnimations_v1.11.3_1.20+.zip\",\"file/FA+All_Extensions-v1.10.3.zip\"]\n"
        );
        Ok(())
    }

    #[test]
    fn updates_existing_options_txt_preserving_other_settings_and_user_packs()
    -> Result<(), OptionsTxtError> {
        let dir = tempdir().expect("tempdir");
        let original = "version:3955\r\nfov:1.0\r\nresourcePacks:[\"vanilla\",\"mod_resources\",\"file/MyCustomPack.zip\"]\r\nrenderDistance:12\r\n";
        fs::write(dir.path().join(OPTIONS_TXT_FILE_NAME), original).expect("write");

        let enabled = vec!["resourcepacks/FreshAnimations_v1.11.2_1.20+.zip".to_string()];
        let outcome = sync_resource_packs_in_options_txt(dir.path(), "1.21.1", &enabled, &[])?;
        assert_eq!(
            outcome,
            OptionsTxtOutcome::Updated {
                added: vec!["file/FreshAnimations_v1.11.2_1.20+.zip".to_string()],
                removed: vec![],
            }
        );

        // Backup matches original
        assert_eq!(
            fs::read_to_string(dir.path().join("options.txt.bak")).expect("bak"),
            original
        );

        // Other lines and CRLF endings preserved; FreshAnimations appended at end
        let updated = fs::read_to_string(dir.path().join(OPTIONS_TXT_FILE_NAME)).expect("read");
        assert_eq!(
            updated,
            "version:3955\r\nfov:1.0\r\nresourcePacks:[\"vanilla\",\"mod_resources\",\"file/MyCustomPack.zip\",\"file/FreshAnimations_v1.11.2_1.20+.zip\"]\r\nrenderDistance:12\r\n"
        );

        // Unchecking removes only FreshAnimations, preserving MyCustomPack
        let removed_outcome =
            sync_resource_packs_in_options_txt(dir.path(), "1.21.1", &[], &enabled)?;
        assert_eq!(
            removed_outcome,
            OptionsTxtOutcome::Updated {
                added: vec![],
                removed: vec!["file/FreshAnimations_v1.11.2_1.20+.zip".to_string()],
            }
        );
        let after_remove = fs::read_to_string(dir.path().join(OPTIONS_TXT_FILE_NAME)).expect("read");
        assert_eq!(after_remove, original);
        Ok(())
    }

    #[test]
    fn rejects_corrupt_resource_packs_line_without_modifying_file() {
        let dir = tempdir().expect("tempdir");
        let broken = "version:3955\nfov:0.5\nresourcePacks:[broken json\n";
        fs::write(dir.path().join(OPTIONS_TXT_FILE_NAME), broken).expect("write");

        let enabled = vec!["resourcepacks/FreshAnimations_v1.11.2_1.20+.zip".to_string()];
        let err = sync_resource_packs_in_options_txt(dir.path(), "1.21.1", &enabled, &[])
            .expect_err("corrupt JSON must fail");
        assert!(matches!(err, OptionsTxtError::InvalidResourcePacks { .. }));
        assert_eq!(
            fs::read_to_string(dir.path().join(OPTIONS_TXT_FILE_NAME)).expect("read"),
            broken
        );
    }

    #[test]
    fn applies_keybinds_surgically_preserving_user_settings_and_other_keys()
    -> Result<(), OptionsTxtError> {
        let dir = tempdir().expect("tempdir");
        let initial = vec![
            RecommendedKeybind {
                key: "key_gui.xaero_new_waypoint".to_string(),
                value: "key.keyboard.i".to_string(),
                label: "Nuevo Waypoint".to_string(),
                group: "Xaero's Minimap".to_string(),
                context: String::new(),
            },
            RecommendedKeybind {
                key: "key_key.mute_microphone".to_string(),
                value: "key.keyboard.n".to_string(),
                label: "Mutear micrófono".to_string(),
                group: "Simple Voice Chat".to_string(),
                context: String::new(),
            },
        ];

        // Fresh install creates minimal options.txt WITH version:3955 so DataFixerUpper does not crash
        let created = apply_keybinds_in_options_txt(dir.path(), "1.21.1", &initial)?;
        assert_eq!(
            created,
            KeybindsSyncOutcome::Created {
                applied: vec![
                    "key_gui.xaero_new_waypoint".to_string(),
                    "key_key.mute_microphone".to_string(),
                ]
            }
        );
        let created_text =
            fs::read_to_string(dir.path().join(OPTIONS_TXT_FILE_NAME)).expect("read");
        assert!(created_text.starts_with("version:3955\n"));

        // Idempotent when already matching
        assert_eq!(
            apply_keybinds_in_options_txt(dir.path(), "1.21.1", &initial)?,
            KeybindsSyncOutcome::Unchanged
        );

        // Existing options.txt with CRLF, custom user keys, and video settings (missing version gets fixed!)
        let custom_options = concat!(
            "fov:1.0\r\n",
            "key_key.forward:key.keyboard.e\r\n",
            "key_gui.xaero_new_waypoint:key.keyboard.b\r\n",
            "renderDistance:14\r\n"
        );
        fs::write(dir.path().join(OPTIONS_TXT_FILE_NAME), custom_options).expect("write");

        let delta = vec![
            RecommendedKeybind {
                key: "key_gui.xaero_new_waypoint".to_string(),
                value: "key.keyboard.i".to_string(),
                label: "Nuevo Waypoint".to_string(),
                group: "Xaero's Minimap".to_string(),
                context: String::new(),
            },
            RecommendedKeybind {
                key: "key_key.corpse.death_history".to_string(),
                value: "key.keyboard.minus".to_string(),
                label: "Historial de muertes".to_string(),
                group: "Corpse".to_string(),
                context: String::new(),
            },
        ];
        let updated = apply_keybinds_in_options_txt(dir.path(), "1.21.1", &delta)?;
        assert_eq!(
            updated,
            KeybindsSyncOutcome::Updated {
                applied: vec![
                    "key_gui.xaero_new_waypoint".to_string(),
                    "key_key.corpse.death_history".to_string(),
                ]
            }
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("options.txt.bak")).expect("bak"),
            custom_options
        );
        let result = fs::read_to_string(dir.path().join(OPTIONS_TXT_FILE_NAME)).expect("read");
        assert_eq!(
            result,
            concat!(
                "version:3955\r\n",
                "fov:1.0\r\n",
                "key_key.forward:key.keyboard.e\r\n",
                "key_gui.xaero_new_waypoint:key.keyboard.i\r\n",
                "renderDistance:14\r\n",
                "key_key.corpse.death_history:key.keyboard.minus\r\n"
            )
        );

        Ok(())
    }

    #[test]
    fn previews_overwritten_and_colliding_user_keybinds() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        fs::write(
            dir.path().join(OPTIONS_TXT_FILE_NAME),
            concat!(
                "version:3955\n",
                "key_gui.xaero_new_waypoint:key.keyboard.b\n",
                "key_key.inventory:key.keyboard.i\n",
                "key_key.jump:key.keyboard.space\n",
            ),
        )?;

        let recommended = vec![
            RecommendedKeybind {
                key: "key_gui.xaero_new_waypoint".to_string(),
                value: "key.keyboard.i".to_string(),
                label: "Crear marca (waypoint)".to_string(),
                group: "Xaero's Minimap".to_string(),
                context: "world".to_string(),
            },
            RecommendedKeybind {
                key: "key_key.corpse.death_history".to_string(),
                value: "key.keyboard.minus".to_string(),
                label: "Historial de muertes".to_string(),
                group: "Corpse".to_string(),
                context: "world".to_string(),
            },
        ];

        let conflicts = preview_keybind_conflicts(dir.path(), &recommended);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].action_label, "Crear marca (waypoint)");
        assert_eq!(conflicts[0].current_key.as_deref(), Some("B"));
        assert_eq!(conflicts[0].new_key, "I");
        assert_eq!(conflicts[0].colliding_actions, vec!["Inventario".to_string()]);

        // Una vez confirmadas y aplicadas las recomendadas, volver a consultar no debe reportar choques
        // porque ya coinciden con `options.txt` y aplicar de nuevo no sobrescribiría nada.
        apply_keybinds_in_options_txt(dir.path(), "1.21.1", &recommended)?;
        let after_apply = preview_keybind_conflicts(dir.path(), &recommended);
        assert!(after_apply.is_empty());
        Ok(())
    }

    #[test]
    fn preview_keybind_conflicts_ignores_disjoint_contexts_and_flags_real_collisions()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        fs::write(
            dir.path().join("options.txt"),
            concat!(
                "version:3955\n",
                "key_key.sophisticatedcore.transfer_to_storage:key.keyboard.left.bracket\n",
                "key_key.dragon_change_view:key.keyboard.f7\n",
                "key_key.swem.horse.toggle_flight:key.keyboard.j\n",
                "key_key.custom.mech_boost:key.keyboard.g\n",
                "key_key.jump:key.keyboard.space\n",
                "key_key.screenshot:key.keyboard.f2\n",
            ),
        )?;

        let recommended = vec![
            // World vs GUI (`[`): NO real conflict -> must NOT appear in conflicts at all!
            RecommendedKeybind {
                key: "key_key.recruits.team_screen_key".to_string(),
                value: "key.keyboard.left.bracket".to_string(),
                label: "Facciones de reclutas".to_string(),
                group: "Villager Recruits".to_string(),
                context: "world".to_string(),
            },
            // mount:horse vs mount:dragon (`F7`): NO collision, only informs `J -> F7` change!
            RecommendedKeybind {
                key: "key_key.swem.horse.toggle_flight".to_string(),
                value: "key.keyboard.f7".to_string(),
                label: "Toggle Flight".to_string(),
                group: "Swem".to_string(),
                context: "mount:horse".to_string(),
            },
            // mount:horse vs custom mod classified as mount:mech in manifest `keybind_contexts`: NO collision!
            RecommendedKeybind {
                key: "key_key.swem.horse.decrement".to_string(),
                value: "key.keyboard.g".to_string(),
                label: "Bajar velocidad".to_string(),
                group: "SWEM".to_string(),
                context: "mount:horse".to_string(),
            },
            // mount:horse reusing vanilla Space: NO collision!
            RecommendedKeybind {
                key: "key_key.swem.horse.rise_flight".to_string(),
                value: "key.keyboard.space".to_string(),
                label: "Subir vuelo".to_string(),
                group: "SWEM".to_string(),
                context: "mount:horse".to_string(),
            },
            // Universal (`F2` screenshot) vs GUI: REAL conflict -> MUST flag!
            RecommendedKeybind {
                key: "key_key.jei.extra".to_string(),
                value: "key.keyboard.f2".to_string(),
                label: "JEI Extra".to_string(),
                group: "JEI".to_string(),
                context: "gui".to_string(),
            },
        ];

        let mut known_contexts = BTreeMap::new();
        known_contexts.insert(
            "key_key.sophisticatedcore.transfer_to_storage".to_string(),
            "gui".to_string(),
        );
        known_contexts.insert(
            "key_key.dragon_change_view".to_string(),
            "mount:dragon".to_string(),
        );
        known_contexts.insert(
            "key_key.custom.mech_boost".to_string(),
            "mount:mech".to_string(),
        );

        let conflicts =
            preview_keybind_conflicts_with_contexts(dir.path(), &recommended, &known_contexts);

        // Only 2 entries should appear:
        // 1. `toggle_flight` (only because `current_key = Some("J")`, with EMPTY `colliding_actions`!)
        // 2. `jei.extra` (real collision with Universal `F2` screenshot)
        assert_eq!(conflicts.len(), 2);

        let flight = conflicts
            .iter()
            .find(|c| c.key == "key_key.swem.horse.toggle_flight")
            .expect("flight change reported");
        assert_eq!(flight.current_key.as_deref(), Some("J"));
        assert_eq!(flight.new_key, "F7");
        assert!(flight.colliding_actions.is_empty());

        let jei = conflicts
            .iter()
            .find(|c| c.key == "key_key.jei.extra")
            .expect("universal screenshot collision reported");
        assert_eq!(jei.colliding_actions, vec!["Captura de pantalla".to_string()]);

        // `team_screen_key`, `swem.horse.decrement`, and `swem.horse.rise_flight` produced ZERO conflicts!
        assert!(!conflicts.iter().any(|c| c.key == "key_key.recruits.team_screen_key"));
        assert!(!conflicts.iter().any(|c| c.key == "key_key.swem.horse.decrement"));
        assert!(!conflicts.iter().any(|c| c.key == "key_key.swem.horse.rise_flight"));

        Ok(())
    }
}
