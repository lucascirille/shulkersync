//! Sincronización segura de `shaderPack=` y `enableShaders=` dentro de `config/iris.properties`.
//!
//! Permite activar automáticamente en Iris el shader elegido por el usuario en la UI de
//! ShulkerSync, preservando el resto de ajustes y comentarios del archivo existente.

use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::fs_util::write_atomic_sync;

const ENABLE_SHADERS_PREFIX: &str = "enableShaders=";
const SHADER_PACK_PREFIX: &str = "shaderPack=";

#[derive(Debug, Error)]
pub enum IrisPropertiesError {
    #[error("I/O error accessing `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrisPropertiesOutcome {
    /// `config/iris.properties` no existía y fue creado con el shader elegido.
    Created {
        enable_shaders: bool,
        shader_pack: Option<String>,
    },
    /// `config/iris.properties` existente fue actualizado (conservando el resto de claves).
    Updated {
        enable_shaders: bool,
        shader_pack: Option<String>,
    },
    /// `config/iris.properties` ya tenía la misma configuración.
    Unchanged,
}

/// Extrae el nombre de archivo de un shaderpack (`shaderpacks/<archivo>`) ignorando archivos `.txt`
/// de configuración de shaders (como `ComplementaryReimagined.zip.txt`).
#[must_use]
pub fn shader_pack_filename_from_path(rel_path: &str) -> Option<&str> {
    let normalized = rel_path.trim().replace('\\', "/");
    let rest = normalized.strip_prefix("shaderpacks/")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    if rest.to_ascii_lowercase().ends_with(".txt") {
        return None;
    }
    // Devuelve el slice original tras `shaderpacks/` (evita vida temporal de `normalized`).
    let idx = rel_path.find("shaderpacks/")? + "shaderpacks/".len();
    let tail = &rel_path[idx..];
    (!tail.is_empty() && !tail.contains('/') && !tail.contains('\\')).then_some(tail)
}

/// Actualiza `enableShaders=` y `shaderPack=` en `<game_dir>/config/iris.properties` de forma
/// atómica, preservando cualquier otra propiedad o comentario ya presente.
///
/// - `Some(filename)` activa shaders y selecciona `filename`.
/// - `None` desactiva shaders (`enableShaders=false`).
pub fn sync_shader_in_iris_properties(
    game_dir: &Path,
    selected_shader: Option<&str>,
) -> Result<IrisPropertiesOutcome, IrisPropertiesError> {
    let config_dir = game_dir.join("config");
    let iris_path = config_dir.join("iris.properties");

    let target_enable = selected_shader.is_some();
    let target_enable_line = format!("{ENABLE_SHADERS_PREFIX}{target_enable}");
    let target_pack_line = selected_shader.map(|name| format!("{SHADER_PACK_PREFIX}{name}"));

    if !iris_path.exists() {
        fs::create_dir_all(&config_dir).map_err(|source| IrisPropertiesError::Io {
            path: config_dir.clone(),
            source,
        })?;
        let mut content = format!("{target_enable_line}\n");
        if let Some(pack_line) = &target_pack_line {
            content.push_str(pack_line);
            content.push('\n');
        }
        write_atomic_sync(&iris_path, content.as_bytes(), false)
            .map_err(|(path, source)| IrisPropertiesError::Io { path, source })?;
        return Ok(IrisPropertiesOutcome::Created {
            enable_shaders: target_enable,
            shader_pack: selected_shader.map(str::to_string),
        });
    }

    let raw = fs::read_to_string(&iris_path).map_err(|source| IrisPropertiesError::Io {
        path: iris_path.clone(),
        source,
    })?;
    let line_ending = if raw.contains("\r\n") { "\r\n" } else { "\n" };

    let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
    let mut found_enable = false;
    let mut found_pack = false;
    let mut changed = false;

    for line in &mut lines {
        if line.starts_with(ENABLE_SHADERS_PREFIX) {
            found_enable = true;
            if *line != target_enable_line {
                *line = target_enable_line.clone();
                changed = true;
            }
        } else if line.starts_with(SHADER_PACK_PREFIX) {
            found_pack = true;
            if let Some(pack_line) = &target_pack_line
                && *line != *pack_line
            {
                *line = pack_line.clone();
                changed = true;
            }
        }
    }

    if !found_enable {
        lines.push(target_enable_line);
        changed = true;
    }
    if let Some(pack_line) = target_pack_line
        && !found_pack
    {
        lines.push(pack_line);
        changed = true;
    }

    if !changed {
        return Ok(IrisPropertiesOutcome::Unchanged);
    }

    let mut updated = lines.join(line_ending);
    updated.push_str(line_ending);

    write_atomic_sync(&iris_path, updated.as_bytes(), true)
        .map_err(|(path, source)| IrisPropertiesError::Io { path, source })?;

    Ok(IrisPropertiesOutcome::Updated {
        enable_shaders: target_enable,
        shader_pack: selected_shader.map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn extracts_shaderpack_filenames_and_ignores_txt_configs() {
        assert_eq!(
            shader_pack_filename_from_path("shaderpacks/ComplementaryReimagined_r5.10.1.zip"),
            Some("ComplementaryReimagined_r5.10.1.zip")
        );
        assert_eq!(
            shader_pack_filename_from_path("shaderpacks/ComplementaryReimagined_r5.10.1.zip.txt"),
            None
        );
        assert_eq!(
            shader_pack_filename_from_path("resourcepacks/FreshAnimations.zip"),
            None
        );
        assert_eq!(shader_pack_filename_from_path("shaderpacks/sub/a.zip"), None);
    }

    #[test]
    fn creates_updates_and_preserves_other_iris_properties() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;

        let created = sync_shader_in_iris_properties(
            dir.path(),
            Some("ComplementaryReimagined_r5.10.1.zip"),
        )?;
        assert_eq!(
            created,
            IrisPropertiesOutcome::Created {
                enable_shaders: true,
                shader_pack: Some("ComplementaryReimagined_r5.10.1.zip".to_string()),
            }
        );

        let iris_path = dir.path().join("config/iris.properties");
        assert_eq!(
            fs::read_to_string(&iris_path)?,
            "enableShaders=true\nshaderPack=ComplementaryReimagined_r5.10.1.zip\n"
        );

        // Idempotencia
        assert_eq!(
            sync_shader_in_iris_properties(
                dir.path(),
                Some("ComplementaryReimagined_r5.10.1.zip"),
            )?,
            IrisPropertiesOutcome::Unchanged
        );

        // Preserva claves adicionales y comentarios
        fs::write(
            &iris_path,
            "#Iris Config\nmaxShadowRenderDistance=16\nenableShaders=true\nshaderPack=ComplementaryReimagined_r5.10.1.zip\n",
        )?;
        let updated = sync_shader_in_iris_properties(dir.path(), Some("MakeUp-UltraFast-9.6b.zip"))?;
        assert_eq!(
            updated,
            IrisPropertiesOutcome::Updated {
                enable_shaders: true,
                shader_pack: Some("MakeUp-UltraFast-9.6b.zip".to_string()),
            }
        );
        assert_eq!(
            fs::read_to_string(&iris_path)?,
            "#Iris Config\nmaxShadowRenderDistance=16\nenableShaders=true\nshaderPack=MakeUp-UltraFast-9.6b.zip\n"
        );

        // Desactivar shaders conserva shaderPack previo y cambia enableShaders=false
        let disabled = sync_shader_in_iris_properties(dir.path(), None)?;
        assert_eq!(
            disabled,
            IrisPropertiesOutcome::Updated {
                enable_shaders: false,
                shader_pack: None,
            }
        );
        assert_eq!(
            fs::read_to_string(&iris_path)?,
            "#Iris Config\nmaxShadowRenderDistance=16\nenableShaders=false\nshaderPack=MakeUp-UltraFast-9.6b.zip\n"
        );

        Ok(())
    }
}
