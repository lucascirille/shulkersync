//! Ajuste quirúrgico de `config/DistantHorizons.toml` para desactivar el aviso de chat
//! `showGarbageCollectorWarning` sin alterar ninguna otra preferencia de Distant Horizons.

use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::fs_util::write_atomic_sync;

/// Versión de esquema de `DistantHorizons.toml` esperada por Distant Horizons 3.5.x.
/// Si `_version` falta o es menor, DH reinicia el archivo completo al iniciar.
const DH_CONFIG_SCHEMA_VERSION: u32 = 6;
const WARNING_SECTION_HEADER: &str = "[common.logging.warning]";
const GC_WARNING_KEY: &str = "showGarbageCollectorWarning";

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
    /// `config/DistantHorizons.toml` no existía y se creó con la sección mínima para silenciar el aviso de GC.
    Created,
    /// `config/DistantHorizons.toml` existente fue actualizado (conservando todos los demás ajustes y comentarios).
    Updated,
    /// `showGarbageCollectorWarning` ya estaba en `false`.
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
    let config_dir = game_dir.join("config");
    let dh_path = config_dir.join("DistantHorizons.toml");

    if !dh_path.exists() {
        fs::create_dir_all(&config_dir).map_err(|source| DistantHorizonsConfigError::Io {
            path: config_dir.clone(),
            source,
        })?;
        let minimal = format!(
            "_version = {DH_CONFIG_SCHEMA_VERSION}\n\n{WARNING_SECTION_HEADER}\n\t{GC_WARNING_KEY} = false\n"
        );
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

    let mut found_key = false;
    let mut changed = false;

    for line in &mut lines {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix(GC_WARNING_KEY) {
            let after_key = rest.trim_start();
            if let Some(val_part) = after_key.strip_prefix('=') {
                found_key = true;
                let current_val = val_part.split('#').next().unwrap_or("").trim();
                if current_val != "false" {
                    let indent_len = line.len() - trimmed.len();
                    let indent = &line[..indent_len];
                    *line = format!("{indent}{GC_WARNING_KEY} = false");
                    changed = true;
                }
                break;
            }
        }
    }

    if !found_key {
        if let Some(section_idx) = lines
            .iter()
            .position(|l| l.trim().eq_ignore_ascii_case(WARNING_SECTION_HEADER))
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
                format!("{base_indent}\t{GC_WARNING_KEY} = false"),
            );
        } else {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push(WARNING_SECTION_HEADER.to_string());
            lines.push(format!("\t{GC_WARNING_KEY} = false"));
        }
        changed = true;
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

        // Idempotencia
        assert_eq!(
            disable_gc_warning_in_dh_config(dir.path())?,
            DistantHorizonsConfigOutcome::Unchanged
        );

        // Actualiza archivo existente preservando comentarios, CRLF y ajustes de renderizado
        let existing = "_version = 6\r\n\r\n[client.graphics.quality]\r\n\tlodChunkRenderDistanceRadius = 256\r\n\r\n\t\t[common.logging.warning]\r\n\t\t\t# Keep comment\r\n\t\t\tshowGarbageCollectorWarning = true\r\n\t\t\tlogGarbageCollectorWarning = true\r\n";
        fs::write(&dh_path, existing)?;

        assert_eq!(
            disable_gc_warning_in_dh_config(dir.path())?,
            DistantHorizonsConfigOutcome::Updated
        );
        let updated = fs::read_to_string(&dh_path)?;
        assert!(updated.contains("lodChunkRenderDistanceRadius = 256\r\n"));
        assert!(updated.contains("\t\t\t# Keep comment\r\n"));
        assert!(updated.contains("\t\t\tshowGarbageCollectorWarning = false\r\n"));
        assert!(updated.contains("\t\t\tlogGarbageCollectorWarning = true\r\n"));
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
