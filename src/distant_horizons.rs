//! Ajuste quirúrgico de `config/DistantHorizons.toml` para:
//! - Desactivar el aviso de chat `showGarbageCollectorWarning`.
//! - Desactivar las nubes propias de Distant Horizons (`enableCloudRendering = false`) cuando
//!   hay un shader activo en Iris, evitando nubes dobles y ahorrando GPU.
//!
//! Preserva cualquier otra preferencia, comentario o indentación existente del jugador.

use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::fs_util::write_atomic_sync;

/// Versión de esquema de `DistantHorizons.toml` esperada por Distant Horizons 3.5.x.
/// Si `_version` falta o es menor, DH reinicia el archivo completo al iniciar.
const DH_CONFIG_SCHEMA_VERSION: u32 = 6;
const WARNING_SECTION_HEADER: &str = "[common.logging.warning]";
const GC_WARNING_KEY: &str = "showGarbageCollectorWarning";
const GENERIC_RENDERING_SECTION_HEADER: &str = "[client.advanced.graphics.genericRendering]";
const CLOUD_RENDERING_KEY: &str = "enableCloudRendering";

#[derive(Debug, Error)]
pub enum DistantHorizonsConfigError {
    #[error("I/O error accessing `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistantHorizonsConfigOutcome {
    /// `config/DistantHorizons.toml` no existía y se creó con los ajustes mínimos requeridos.
    Created,
    /// `config/DistantHorizons.toml` existente fue actualizado (conservando todos los demás ajustes y comentarios).
    Updated,
    /// `config/DistantHorizons.toml` ya tenía todos los ajustes deseados.
    Unchanged,
}

/// Devuelve `true` si la lista de archivos sincronizados incluye el mod Distant Horizons.
#[must_use]
pub fn has_distant_horizons_mod<'a>(paths: impl IntoIterator<Item = &'a str>) -> bool {
    paths.into_iter().any(|p| {
        let lower = p.replace('\\', "/").to_ascii_lowercase();
        lower.starts_with("mods/") && lower.contains("distanthorizons") && lower.ends_with(".jar")
    })
}

/// Garantiza que `showGarbageCollectorWarning = false` esté configurado en
/// `<game_dir>/config/DistantHorizons.toml`, preservando cualquier otro ajuste del usuario.
pub fn disable_gc_warning_in_dh_config(
    game_dir: &Path,
) -> Result<DistantHorizonsConfigOutcome, DistantHorizonsConfigError> {
    sync_dh_config(game_dir, false)
}

/// Sincroniza quirúrgicamente `config/DistantHorizons.toml`:
/// - Siempre garantiza `showGarbageCollectorWarning = false`.
/// - Si `disable_clouds` es `true` (shader activo en Iris), también garantiza `enableCloudRendering = false`
///   para evitar nubes duplicadas entre el shaderpack y Distant Horizons.
pub fn sync_dh_config(
    game_dir: &Path,
    disable_clouds: bool,
) -> Result<DistantHorizonsConfigOutcome, DistantHorizonsConfigError> {
    let config_dir = game_dir.join("config");
    let dh_path = config_dir.join("DistantHorizons.toml");

    if !dh_path.exists() {
        fs::create_dir_all(&config_dir).map_err(|source| DistantHorizonsConfigError::Io {
            path: config_dir.clone(),
            source,
        })?;
        let mut minimal = format!(
            "_version = {DH_CONFIG_SCHEMA_VERSION}\n\n{WARNING_SECTION_HEADER}\n\t{GC_WARNING_KEY} = false\n"
        );
        if disable_clouds {
            minimal.push_str(&format!(
                "\n{GENERIC_RENDERING_SECTION_HEADER}\n\t{CLOUD_RENDERING_KEY} = false\n"
            ));
        }
        write_atomic_sync(&dh_path, minimal.as_bytes(), false)
            .map_err(|(path, source)| DistantHorizonsConfigError::Io { path, source })?;
        return Ok(DistantHorizonsConfigOutcome::Created);
    }

    let raw = fs::read_to_string(&dh_path).map_err(|source| DistantHorizonsConfigError::Io {
        path: dh_path.clone(),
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

    let mut changed = upsert_toml_bool_key(
        &mut lines,
        WARNING_SECTION_HEADER,
        GC_WARNING_KEY,
        false,
    );
    if disable_clouds {
        changed |= upsert_toml_bool_key(
            &mut lines,
            GENERIC_RENDERING_SECTION_HEADER,
            CLOUD_RENDERING_KEY,
            false,
        );
    }

    if !changed {
        return Ok(DistantHorizonsConfigOutcome::Unchanged);
    }

    let mut rendered = lines.join(line_ending);
    if had_trailing_newline || !rendered.is_empty() {
        rendered.push_str(line_ending);
    }

    write_atomic_sync(&dh_path, rendered.as_bytes(), true)
        .map_err(|(path, source)| DistantHorizonsConfigError::Io { path, source })?;

    Ok(DistantHorizonsConfigOutcome::Updated)
}

/// Actualiza o inserta una clave booleana dentro de una sección TOML preservando indentación y comentarios.
fn upsert_toml_bool_key(
    lines: &mut Vec<String>,
    section_header: &str,
    key: &str,
    desired_value: bool,
) -> bool {
    let desired_str = if desired_value { "true" } else { "false" };

    for line in lines.iter_mut() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix(key) {
            let after_key = rest.trim_start();
            if let Some(val_part) = after_key.strip_prefix('=') {
                let current_val = val_part.split('#').next().unwrap_or("").trim();
                if current_val != desired_str {
                    let indent_len = line.len() - trimmed.len();
                    let indent = &line[..indent_len];
                    *line = format!("{indent}{key} = {desired_str}");
                    return true;
                }
                return false;
            }
        }
    }

    if let Some(section_idx) = lines
        .iter()
        .position(|l| l.trim().eq_ignore_ascii_case(section_header))
    {
        let next_section = lines[section_idx + 1..]
            .iter()
            .position(|l| {
                let t = l.trim();
                t.starts_with('[') && t.ends_with(']')
            })
            .map_or(lines.len(), |rel| section_idx + 1 + rel);
        let indent_len = lines[section_idx].len() - lines[section_idx].trim_start().len();
        let base_indent = &lines[section_idx][..indent_len];
        lines.insert(
            next_section,
            format!("{base_indent}\t{key} = {desired_str}"),
        );
    } else {
        if lines.last().is_some_and(|l| !l.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push(section_header.to_string());
        lines.push(format!("\t{key} = {desired_str}"));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn detects_distant_horizons_jar_in_manifest_paths() {
        assert!(has_distant_horizons_mod([
            "mods/sodium.jar",
            "mods/DistantHorizons-3.5.0-1.21.1-fabric-neoforge.jar",
        ]));
        assert!(!has_distant_horizons_mod([
            "mods/sodium.jar",
            "config/DistantHorizons.toml",
        ]));
    }

    #[test]
    fn creates_updates_and_preserves_distant_horizons_toml()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let dh_path = dir.path().join("config/DistantHorizons.toml");

        assert_eq!(
            disable_gc_warning_in_dh_config(dir.path())?,
            DistantHorizonsConfigOutcome::Created
        );
        let created = fs::read_to_string(&dh_path)?;
        assert!(created.contains("_version = 6"));
        assert!(created.contains("[common.logging.warning]"));
        assert!(created.contains("showGarbageCollectorWarning = false"));
        assert!(!created.contains("enableCloudRendering"));

        // Idempotencia sin shaders
        assert_eq!(
            disable_gc_warning_in_dh_config(dir.path())?,
            DistantHorizonsConfigOutcome::Unchanged
        );

        // Con shaders activos añade enableCloudRendering = false
        assert_eq!(
            sync_dh_config(dir.path(), true)?,
            DistantHorizonsConfigOutcome::Updated
        );
        let with_clouds_off = fs::read_to_string(&dh_path)?;
        assert!(with_clouds_off.contains("[client.advanced.graphics.genericRendering]"));
        assert!(with_clouds_off.contains("enableCloudRendering = false"));
        assert_eq!(
            sync_dh_config(dir.path(), true)?,
            DistantHorizonsConfigOutcome::Unchanged
        );

        // Actualiza archivo existente preservando comentarios, CRLF y ajustes de renderizado
        let existing = "_version = 6\r\n\r\n[client.graphics.quality]\r\n\tlodChunkRenderDistanceRadius = 256\r\n\r\n\t\t[common.logging.warning]\r\n\t\t\t# Keep comment\r\n\t\t\tshowGarbageCollectorWarning = true\r\n\t\t\tlogGarbageCollectorWarning = true\r\n\r\n\t\t\t[client.advanced.graphics.genericRendering]\r\n\t\t\t\tenableCloudRendering = true\r\n";
        fs::write(&dh_path, existing)?;

        assert_eq!(
            sync_dh_config(dir.path(), true)?,
            DistantHorizonsConfigOutcome::Updated
        );
        let updated = fs::read_to_string(&dh_path)?;
        assert!(updated.contains("lodChunkRenderDistanceRadius = 256\r\n"));
        assert!(updated.contains("\t\t\t# Keep comment\r\n"));
        assert!(updated.contains("\t\t\tshowGarbageCollectorWarning = false\r\n"));
        assert!(updated.contains("\t\t\tlogGarbageCollectorWarning = true\r\n"));
        assert!(updated.contains("\t\t\t\tenableCloudRendering = false\r\n"));
        assert!(dir.path().join("config/DistantHorizons.toml.bak").is_file());

        // Si la sección existe pero falta la clave, la inserta dentro de la sección
        let without_key = "_version = 6\n\n[common.logging.warning]\n\tlogGarbageCollectorWarning = true\n\n[common.worldGenerator]\n\tenable = true\n";
        fs::write(&dh_path, without_key)?;
        assert_eq!(
            disable_gc_warning_in_dh_config(dir.path())?,
            DistantHorizonsConfigOutcome::Updated
        );
        let inserted = fs::read_to_string(&dh_path)?;
        let warn_pos = inserted
            .find("showGarbageCollectorWarning = false")
            .ok_or("missing key")?;
        let wg_pos = inserted
            .find("[common.worldGenerator]")
            .ok_or("missing section")?;
        assert!(warn_pos < wg_pos);

        Ok(())
    }
}
