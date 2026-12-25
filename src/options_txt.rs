//! Sincronización segura de la clave `resourcePacks:` dentro de `options.txt`.
//!
//! Activa los resourcepacks gestionados por ShulkerSync y retira los desactivados sin modificar
//! ninguna otra preferencia del jugador ni packs propios, creando backup `.bak` antes de escribir.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::fs_util::write_atomic_sync;
use crate::manifest::RecommendedKeybind;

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
pub fn sync_resource_packs_in_options_txt(
    game_dir: &Path,
    minecraft_version: &str,
    enabled_paths: &[String],
    removed_paths: &[String],
) -> Result<OptionsTxtOutcome, OptionsTxtError> {
    let data_version = minecraft_options_data_version(minecraft_version);
    let enabled_ids: Vec<String> = dedup_ordered(
        enabled_paths
            .iter()
            .filter_map(|p| resource_pack_id_from_path(p)),
    );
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
}
