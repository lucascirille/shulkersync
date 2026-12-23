//! Detección de Java del sistema y bootstrap portable con Adoptium Temurin.
//!
//! Prioriza un binario `java` compatible ya instalado en `PATH`; si falta, descarga y extrae
//! de forma segura (anti zip-slip / path traversal) un JRE portable en caché y localiza `bin/java`.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Windows process creation flag (`CREATE_NO_WINDOW`) to prevent spawning console windows.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_SEARCH_DEPTH: usize = 6;

#[derive(Debug, Error)]
pub enum JavaError {
    #[error("I/O error accessing `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to execute `{program}`: {source}")]
    ProcessSpawn {
        program: String,
        #[source]
        source: io::Error,
    },

    #[error("unable to parse Java major version from output: {output}")]
    VersionParseFailed { output: String },

    #[error("unsupported platform for Adoptium portable JRE: os={os}, arch={arch}")]
    UnsupportedPlatform { os: &'static str, arch: &'static str },

    #[error("HTTP error downloading portable JRE from `{url}`: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },

    #[error("failed to extract portable JRE archive `{path}`: {reason}")]
    ArchiveExtract { path: PathBuf, reason: String },

    #[error("extracted JRE in `{dir}` does not contain a `bin/java` executable")]
    ExtractedBinaryNotFound { dir: PathBuf },

    #[error("background extraction task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
}

/// Information about a resolved Java executable ready to run installers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaInstallation {
    pub executable: PathBuf,
    pub major_version: u32,
    pub is_portable_cache: bool,
}

/// Applies platform-specific background subprocess settings (`CREATE_NO_WINDOW` on Windows).
pub fn configure_background_command(cmd: &mut Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Returns the expected Java executable name for the current operating system.
#[must_use]
pub const fn java_executable_name() -> &'static str {
    #[cfg(windows)]
    {
        "java.exe"
    }
    #[cfg(not(windows))]
    {
        "java"
    }
}

/// Builds the Adoptium Temurin portable JRE download URL for the given major version, OS, and arch.
#[must_use]
pub fn adoptium_jre_url(major: u32, os: &str, arch: &str) -> String {
    format!(
        "https://api.adoptium.net/v3/binary/latest/{major}/ga/{os}/{arch}/jre/hotspot/normal/eclipse"
    )
}

/// Resolves the Adoptium `(os, arch)` pair for the current compilation target.
pub fn current_adoptium_platform() -> Result<(&'static str, &'static str), JavaError> {
    let os = match std::env::consts::OS {
        "windows" => "windows",
        "linux" => "linux",
        "macos" => "mac",
        other => {
            return Err(JavaError::UnsupportedPlatform {
                os: other,
                arch: std::env::consts::ARCH,
            });
        }
    };

    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "aarch64",
        other => {
            return Err(JavaError::UnsupportedPlatform { os, arch: other });
        }
    };

    Ok((os, arch))
}

/// Parses the Java major version from `java -version` output (typically written to `stderr`).
///
/// Handles modern OpenJDK/Oracle formats (`"21.0.5"`, `"17.0.12"`, `"21"`, `"22-ea"`) as well as
/// legacy `1.x` versions (`"1.8.0_421"` -> `8`).
pub fn parse_java_major_version(output: &str) -> Result<u32, JavaError> {
    for line in output.lines() {
        let Some(first_quote) = line.find('"') else {
            continue;
        };
        let rest = &line[first_quote + 1..];
        let Some(end_quote) = rest.find('"') else {
            continue;
        };
        let version_str = rest[..end_quote].trim();
        if let Some(major) = parse_version_token(version_str) {
            return Ok(major);
        }
    }

    Err(JavaError::VersionParseFailed {
        output: output.trim().to_string(),
    })
}

fn parse_version_token(token: &str) -> Option<u32> {
    let mut parts = token.split(['.', '-', '_', '+']);
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 {
        let second: u32 = parts.next()?.parse().ok()?;
        (second > 0).then_some(second)
    } else if first > 0 {
        Some(first)
    } else {
        None
    }
}

/// Runs `<java_bin> -version` and returns its detected major version.
pub async fn detect_java_version(java_bin: &Path) -> Result<u32, JavaError> {
    let mut cmd = Command::new(java_bin);
    cmd.arg("-version");
    configure_background_command(&mut cmd);

    let output = cmd.output().await.map_err(|source| JavaError::ProcessSpawn {
        program: java_bin.display().to_string(),
        source,
    })?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let combined = if stderr.trim().is_empty() {
        stdout.as_ref()
    } else {
        stderr.as_ref()
    };

    if !output.status.success() {
        return Err(JavaError::VersionParseFailed {
            output: combined.trim().to_string(),
        });
    }

    parse_java_major_version(combined)
}

/// Checks whether a compatible `java` (`major >= required_java`) is available in `PATH`.
pub async fn detect_system_java(required_java: u32) -> Option<JavaInstallation> {
    let system_java = PathBuf::from(java_executable_name());
    let major = detect_java_version(&system_java).await.ok()?;
    (major >= required_java).then_some(JavaInstallation {
        executable: system_java,
        major_version: major,
        is_portable_cache: false,
    })
}

/// Dynamically searches `root_dir` for `<any>/bin/java` (or `bin/java.exe` on Windows)
/// without assuming a fixed extracted top-level directory name.
pub fn find_java_binary(root_dir: &Path) -> Result<Option<PathBuf>, JavaError> {
    find_java_binary_named(root_dir, java_executable_name())
}

/// Testable variant of [`find_java_binary`] accepting an explicit executable filename (`"java"` or `"java.exe"`).
pub fn find_java_binary_named(
    root_dir: &Path,
    exe_name: &str,
) -> Result<Option<PathBuf>, JavaError> {
    if !root_dir.exists() {
        return Ok(None);
    }
    search_java_recursive(root_dir, exe_name, 0)
}

fn search_java_recursive(
    dir: &Path,
    exe_name: &str,
    depth: usize,
) -> Result<Option<PathBuf>, JavaError> {
    if depth > MAX_SEARCH_DEPTH {
        return Ok(None);
    }

    // Fast check: `<dir>/bin/<exe_name>`
    let direct_candidate = dir.join("bin").join(exe_name);
    if direct_candidate.is_file() {
        return Ok(Some(direct_candidate));
    }

    let entries = fs::read_dir(dir).map_err(|source| JavaError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    let mut subdirs = Vec::new();
    for entry_result in entries {
        let entry = entry_result.map_err(|source| JavaError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let file_type = entry.file_type().map_err(|source| JavaError::Io {
            path: entry.path(),
            source,
        })?;
        // Avoid following symlinks to directories to prevent traversal cycles.
        if file_type.is_dir() {
            subdirs.push(entry.path());
        }
    }

    subdirs.sort();
    for subdir in subdirs {
        if let Some(found) = search_java_recursive(&subdir, exe_name, depth + 1)? {
            return Ok(Some(found));
        }
    }

    Ok(None)
}

/// Ensures a Java runtime with `major >= required_java` is available:
/// 1. Checks `java` in `PATH`.
/// 2. Checks the portable Adoptium JRE cache under `jre_cache_dir`.
/// 3. Downloads and extracts a portable Adoptium Temurin JRE into `jre_cache_dir` if needed.
pub async fn ensure_java<F>(
    client: &reqwest::Client,
    jre_cache_dir: &Path,
    required_java: u32,
    on_log: F,
) -> Result<JavaInstallation, JavaError>
where
    F: Fn(String) + Send + Sync,
{
    if let Some(system) = detect_system_java(required_java).await {
        on_log(format!(
            "Java del sistema detectado: versión {} (requerida >= {required_java})",
            system.major_version
        ));
        return Ok(system);
    }

    let cached_dir = jre_cache_dir.join(format!("temurin-{required_java}"));
    if let Some(cached_bin) = find_java_binary(&cached_dir)?
        && let Ok(major) = detect_java_version(&cached_bin).await
        && major >= required_java
    {
        on_log(format!(
            "Usando JRE portable en caché: versión {major} ({})",
            cached_bin.display()
        ));
        return Ok(JavaInstallation {
            executable: cached_bin,
            major_version: major,
            is_portable_cache: true,
        });
    }

    let (os, arch) = current_adoptium_platform()?;
    let download_url = adoptium_jre_url(required_java, os, arch);
    on_log(format!(
        "Descargando JRE portable Adoptium Temurin {required_java} ({os}/{arch})..."
    ));

    tokio::fs::create_dir_all(jre_cache_dir)
        .await
        .map_err(|source| JavaError::Io {
            path: jre_cache_dir.to_path_buf(),
            source,
        })?;

    let archive_ext = if cfg!(windows) { "zip" } else { "tar.gz" };
    let archive_path = jre_cache_dir.join(format!("temurin-{required_java}.{archive_ext}.part"));
    download_to_file(client, &download_url, &archive_path).await?;

    let staging_dir = jre_cache_dir.join(format!("temurin-{required_java}.extracting"));
    if staging_dir.exists() {
        tokio::fs::remove_dir_all(&staging_dir)
            .await
            .map_err(|source| JavaError::Io {
                path: staging_dir.clone(),
                source,
            })?;
    }

    on_log(format!(
        "Descomprimiendo JRE portable en {}...",
        cached_dir.display()
    ));

    let archive_for_extract = archive_path.clone();
    let staging_for_extract = staging_dir.clone();
    let extract_result = tokio::task::spawn_blocking(move || {
        if cfg!(windows) {
            extract_zip_safe(&archive_for_extract, &staging_for_extract)
        } else {
            extract_tar_gz_safe(&archive_for_extract, &staging_for_extract)
        }
    })
    .await?;

    // Always clean up the downloaded archive file.
    let _ = tokio::fs::remove_file(&archive_path).await;

    if let Err(err) = extract_result {
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
        return Err(err);
    }

    // Verify `bin/java` exists inside the staging directory before promoting it into cache.
    if find_java_binary(&staging_dir)?.is_none() {
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
        return Err(JavaError::ExtractedBinaryNotFound { dir: staging_dir });
    }

    if cached_dir.exists() {
        tokio::fs::remove_dir_all(&cached_dir)
            .await
            .map_err(|source| JavaError::Io {
                path: cached_dir.clone(),
                source,
            })?;
    }

    tokio::fs::rename(&staging_dir, &cached_dir)
        .await
        .map_err(|source| JavaError::Io {
            path: cached_dir.clone(),
            source,
        })?;

    let java_bin =
        find_java_binary(&cached_dir)?.ok_or_else(|| JavaError::ExtractedBinaryNotFound {
            dir: cached_dir.clone(),
        })?;

    let major = detect_java_version(&java_bin)
        .await
        .unwrap_or(required_java);

    on_log(format!(
        "JRE portable Temurin {major} listo en {}",
        java_bin.display()
    ));

    Ok(JavaInstallation {
        executable: java_bin,
        major_version: major,
        is_portable_cache: true,
    })
}

async fn download_to_file(
    client: &reqwest::Client,
    url: &str,
    dest_path: &Path,
) -> Result<(), JavaError> {
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|source| JavaError::Http {
            url: url.to_string(),
            source,
        })?;

    let mut file = tokio::fs::File::create(dest_path)
        .await
        .map_err(|source| JavaError::Io {
            path: dest_path.to_path_buf(),
            source,
        })?;

    while let Some(chunk) = response.chunk().await.map_err(|source| JavaError::Http {
        url: url.to_string(),
        source,
    })? {
        file.write_all(&chunk).await.map_err(|source| JavaError::Io {
            path: dest_path.to_path_buf(),
            source,
        })?;
    }

    file.flush().await.map_err(|source| JavaError::Io {
        path: dest_path.to_path_buf(),
        source,
    })?;
    file.sync_all().await.map_err(|source| JavaError::Io {
        path: dest_path.to_path_buf(),
        source,
    })?;

    Ok(())
}

/// Safely extracts a `.tar.gz` archive into `dest_dir`, rejecting path traversal entries.
pub fn extract_tar_gz_safe(archive_path: &Path, dest_dir: &Path) -> Result<(), JavaError> {
    fs::create_dir_all(dest_dir).map_err(|source| JavaError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;

    let file = fs::File::open(archive_path).map_err(|source| JavaError::Io {
        path: archive_path.to_path_buf(),
        source,
    })?;
    let decoder = GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    let entries = archive.entries().map_err(|err| JavaError::ArchiveExtract {
        path: archive_path.to_path_buf(),
        reason: err.to_string(),
    })?;

    for entry_result in entries {
        let mut entry = entry_result.map_err(|err| JavaError::ArchiveExtract {
            path: archive_path.to_path_buf(),
            reason: err.to_string(),
        })?;

        let entry_path = entry
            .path()
            .map_err(|err| JavaError::ArchiveExtract {
                path: archive_path.to_path_buf(),
                reason: err.to_string(),
            })?
            .into_owned();

        let safe_rel = validate_archive_entry_path(&entry_path, archive_path)?;
        let out_path = dest_dir.join(&safe_rel);
        let entry_type = entry.header().entry_type();

        if entry_type.is_dir() {
            fs::create_dir_all(&out_path).map_err(|source| JavaError::Io {
                path: out_path,
                source,
            })?;
        } else if entry_type.is_file() {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|source| JavaError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            let mut out_file = fs::File::create(&out_path).map_err(|source| JavaError::Io {
                path: out_path.clone(),
                source,
            })?;
            io::copy(&mut entry, &mut out_file).map_err(|source| JavaError::Io {
                path: out_path.clone(),
                source,
            })?;

            #[cfg(unix)]
            if let Ok(mode) = entry.header().mode() {
                use std::os::unix::fs::PermissionsExt;
                let perms = fs::Permissions::from_mode(mode & 0o777);
                let _ = fs::set_permissions(&out_path, perms);
            }
        }
    }

    Ok(())
}

/// Safely extracts a `.zip` archive into `dest_dir`, rejecting zip-slip / traversal entries.
pub fn extract_zip_safe(archive_path: &Path, dest_dir: &Path) -> Result<(), JavaError> {
    fs::create_dir_all(dest_dir).map_err(|source| JavaError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;

    let file = fs::File::open(archive_path).map_err(|source| JavaError::Io {
        path: archive_path.to_path_buf(),
        source,
    })?;
    let mut archive = zip::ZipArchive::new(file).map_err(|err| JavaError::ArchiveExtract {
        path: archive_path.to_path_buf(),
        reason: err.to_string(),
    })?;

    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|err| JavaError::ArchiveExtract {
                path: archive_path.to_path_buf(),
                reason: err.to_string(),
            })?;

        let Some(enclosed) = entry.enclosed_name() else {
            let raw_name = entry
                .name()
                .map(|name| name.into_owned())
                .unwrap_or_else(|_| "<invalid-name>".to_string());
            return Err(JavaError::ArchiveExtract {
                path: archive_path.to_path_buf(),
                reason: format!("unsafe zip entry path `{raw_name}`"),
            });
        };

        let safe_rel = validate_archive_entry_path(&enclosed, archive_path)?;
        let out_path = dest_dir.join(&safe_rel);

        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|source| JavaError::Io {
                path: out_path,
                source,
            })?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|source| JavaError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            let mut out_file = fs::File::create(&out_path).map_err(|source| JavaError::Io {
                path: out_path.clone(),
                source,
            })?;
            io::copy(&mut entry, &mut out_file).map_err(|source| JavaError::Io {
                path: out_path.clone(),
                source,
            })?;

            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                let perms = fs::Permissions::from_mode(mode & 0o777);
                let _ = fs::set_permissions(&out_path, perms);
            }
        }
    }

    Ok(())
}

fn validate_archive_entry_path(
    entry_path: &Path,
    archive_path: &Path,
) -> Result<PathBuf, JavaError> {
    let mut clean = PathBuf::new();
    for component in entry_path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(JavaError::ArchiveExtract {
                    path: archive_path.to_path_buf(),
                    reason: format!("archive contains unsafe path `{}`", entry_path.display()),
                });
            }
        }
    }
    Ok(clean)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;
    use tempfile::tempdir;
    use zip::write::SimpleFileOptions;

    #[test]
    fn parses_openjdk_17_21_oracle_and_legacy_java_8_versions() -> Result<(), JavaError> {
        let openjdk_21 = r#"openjdk version "21.0.5" 2024-10-15 LTS
OpenJDK Runtime Environment Temurin-21.0.5+11 (build 21.0.5+11-LTS)
OpenJDK 64-Bit Server VM Temurin-21.0.5+11 (build 21.0.5+11-LTS, mixed mode, sharing)"#;
        assert_eq!(parse_java_major_version(openjdk_21)?, 21);

        let openjdk_17 = r#"openjdk version "17.0.12" 2024-07-16
OpenJDK Runtime Environment Temurin-17.0.12+7 (build 17.0.12+7)"#;
        assert_eq!(parse_java_major_version(openjdk_17)?, 17);

        let openjdk_ea = r#"openjdk version "22-ea" 2024-03-19"#;
        assert_eq!(parse_java_major_version(openjdk_ea)?, 22);

        let oracle_8 = r#"java version "1.8.0_421"
Java(TM) SE Runtime Environment (build 1.8.0_421-b09)"#;
        assert_eq!(parse_java_major_version(oracle_8)?, 8);

        assert!(matches!(
            parse_java_major_version("not a java version output"),
            Err(JavaError::VersionParseFailed { .. })
        ));

        Ok(())
    }

    #[test]
    fn builds_adoptium_temurin_jre_url() {
        assert_eq!(
            adoptium_jre_url(21, "linux", "x64"),
            "https://api.adoptium.net/v3/binary/latest/21/ga/linux/x64/jre/hotspot/normal/eclipse"
        );
        assert_eq!(
            adoptium_jre_url(17, "windows", "x64"),
            "https://api.adoptium.net/v3/binary/latest/17/ga/windows/x64/jre/hotspot/normal/eclipse"
        );
    }

    #[test]
    fn finds_java_binary_dynamically_regardless_of_top_level_dir()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;

        // Nested arbitrary Adoptium directory name on Linux
        let linux_java = dir.path().join("jdk-21.0.5+11-jre/bin/java");
        fs::create_dir_all(linux_java.parent().ok_or("missing parent")?)?;
        fs::write(&linux_java, b"#!/bin/sh\n")?;

        let found_linux = find_java_binary_named(dir.path(), "java")?;
        assert_eq!(found_linux, Some(linux_java));

        // Nested Windows JRE layout
        let win_dir = tempdir()?;
        let win_java = win_dir.path().join("custom-temurin-folder/sub/bin/java.exe");
        fs::create_dir_all(win_java.parent().ok_or("missing parent")?)?;
        fs::write(&win_java, b"MZ")?;

        let found_win = find_java_binary_named(win_dir.path(), "java.exe")?;
        assert_eq!(found_win, Some(win_java));

        // Missing binary returns None
        let empty_dir = tempdir()?;
        assert_eq!(find_java_binary_named(empty_dir.path(), "java")?, None);

        Ok(())
    }

    #[test]
    fn extracts_tar_gz_and_finds_bin_java() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let archive_path = dir.path().join("jre.tar.gz");
        let extract_dir = dir.path().join("extracted");

        {
            let tar_gz = fs::File::create(&archive_path)?;
            let enc = GzEncoder::new(tar_gz, Compression::default());
            let mut builder = tar::Builder::new(enc);

            let content = b"#!/bin/sh\necho java\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, "jdk-21.0.5+11-jre/bin/java", &content[..])?;
            builder.finish()?;
        }

        extract_tar_gz_safe(&archive_path, &extract_dir)?;
        let found = find_java_binary_named(&extract_dir, "java")?;
        assert_eq!(
            found,
            Some(extract_dir.join("jdk-21.0.5+11-jre/bin/java"))
        );

        Ok(())
    }

    #[test]
    fn extracts_zip_safely_and_finds_bin_java_exe() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let archive_path = dir.path().join("jre.zip");
        let extract_dir = dir.path().join("extracted");

        {
            let zip_file = fs::File::create(&archive_path)?;
            let mut writer = zip::ZipWriter::new(zip_file);
            writer.start_file("jdk-21.0.5+11-jre/bin/java.exe", SimpleFileOptions::default())?;
            writer.write_all(b"fake-java-exe")?;
            writer.finish()?;
        }

        extract_zip_safe(&archive_path, &extract_dir)?;
        let found = find_java_binary_named(&extract_dir, "java.exe")?;
        assert_eq!(
            found,
            Some(extract_dir.join("jdk-21.0.5+11-jre/bin/java.exe"))
        );

        Ok(())
    }

    #[test]
    fn rejects_zip_slip_traversal_entries() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let archive_path = dir.path().join("evil.zip");
        let extract_dir = dir.path().join("extracted");

        {
            let zip_file = fs::File::create(&archive_path)?;
            let mut writer = zip::ZipWriter::new(zip_file);
            writer.start_file("../../escape.txt", SimpleFileOptions::default())?;
            writer.write_all(b"evil")?;
            writer.finish()?;
        }

        let err = extract_zip_safe(&archive_path, &extract_dir)
            .expect_err("zip-slip archive must be rejected");
        assert!(matches!(err, JavaError::ArchiveExtract { .. }));
        assert!(!dir.path().join("escape.txt").exists());

        Ok(())
    }

    #[test]
    fn create_no_window_constant_and_command_helper_compile() {
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
        let mut cmd = Command::new("java");
        configure_background_command(&mut cmd);
    }
}
