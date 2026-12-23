//! Utilidades de escritura atómica y copias de seguridad (GRASP: Pure Fabrication).
//!
//! Centraliza el patrón seguro `crear padres -> .bak opcional -> .tmp -> sync_all -> rename`
//! para evitar archivos corruptos o truncados ante cortes inesperados en todos los módulos.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use tokio::io::AsyncWriteExt;

/// Agrega un sufijo (p. ej. `.tmp`, `.bak`, `.part`) preservando la extensión original del archivo.
#[must_use]
pub fn append_extension(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Escribe `content` en `path` de forma síncrona y atómica (`.tmp` + `sync_all` + `rename`).
///
/// Si `backup_existing` es `true` y `path` ya existe, crea primero `<path>.bak`.
/// Ante cualquier fallo durante escritura o renombrado, limpia el `.tmp` temporal.
pub fn write_atomic_sync(
    path: &Path,
    content: &[u8],
    backup_existing: bool,
) -> Result<(), (PathBuf, std::io::Error)> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| (parent.to_path_buf(), err))?;
    }

    if backup_existing && path.exists() {
        let bak_path = append_extension(path, ".bak");
        fs::copy(path, &bak_path).map_err(|err| (bak_path, err))?;
    }

    let tmp_path = append_extension(path, ".tmp");
    let write_res = (|| -> Result<(), std::io::Error> {
        let mut tmp_file = fs::File::create(&tmp_path)?;
        tmp_file.write_all(content)?;
        tmp_file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err((tmp_path, err));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err((path.to_path_buf(), err));
    }

    Ok(())
}

/// Variante asíncrona de [`write_atomic_sync`] sobre Tokio (`flush` + `sync_all` + `rename`).
pub async fn write_atomic_async(
    path: &Path,
    content: &[u8],
) -> Result<(), (PathBuf, std::io::Error)> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| (parent.to_path_buf(), err))?;
    }

    let tmp_path = append_extension(path, ".tmp");
    let write_res = async {
        let mut file = tokio::fs::File::create(&tmp_path).await?;
        file.write_all(content).await?;
        file.flush().await?;
        file.sync_all().await?;
        Ok::<(), std::io::Error>(())
    }
    .await;

    if let Err(err) = write_res {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err((tmp_path, err));
    }

    if let Err(err) = tokio::fs::rename(&tmp_path, path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err((path.to_path_buf(), err));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn write_atomic_sync_creates_backup_and_cleans_tmp() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let target = dir.path().join("nested/file.json");

        write_atomic_sync(&target, b"v1", true).map_err(|(_, e)| e)?;
        assert_eq!(fs::read(&target)?, b"v1");
        assert!(!append_extension(&target, ".bak").exists());
        assert!(!append_extension(&target, ".tmp").exists());

        write_atomic_sync(&target, b"v2", true).map_err(|(_, e)| e)?;
        assert_eq!(fs::read(&target)?, b"v2");
        assert_eq!(fs::read(append_extension(&target, ".bak"))?, b"v1");
        assert!(!append_extension(&target, ".tmp").exists());

        Ok(())
    }

    #[tokio::test]
    async fn write_atomic_async_replaces_cleanly() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let target = dir.path().join("sub/lock.json");

        write_atomic_async(&target, b"payload").await.map_err(|(_, e)| e)?;
        assert_eq!(tokio::fs::read(&target).await?, b"payload");
        assert!(!append_extension(&target, ".tmp").exists());

        Ok(())
    }
}
