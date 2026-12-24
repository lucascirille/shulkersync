//! Diagnóstico en 1 clic: inspección de conflictos locales y subida del último crash report
//! o `logs/latest.log` a `mclo.gs` para facilitar el soporte técnico.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use reqwest::header::CONTENT_TYPE;
use serde::Deserialize;
use thiserror::Error;

use crate::config::{APP_NAME, LOCKFILE_NAME};
use crate::launcher::LauncherMode;
use crate::memory::SystemMemoryInfo;
use crate::sync::Lockfile;

/// Endpoint oficial de la API v1 de `mclo.gs`.
pub const DEFAULT_MCLOGS_API_URL: &str = "https://api.mclo.gs/1/log";
/// Tope seguro de tamaño a subir (1 MiB) para mantener envíos rápidos sin perder cabecera ni final.
const MAX_UPLOAD_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum DiagnosticsError {
    #[error("no se encontró ningún crash report ni `logs/latest.log` en `{0}` (abrí Minecraft al menos una vez)")]
    NoLogsFound(PathBuf),

    #[error("error de lectura en `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("error al subir el diagnóstico a mclo.gs: {0}")]
    Http(#[from] reqwest::Error),

    #[error("mclo.gs rechazó la subida: {0}")]
    ApiRejected(String),
}

/// Resultado de una subida exitosa a `mclo.gs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedDiagnostic {
    pub source_name: String,
    pub url: String,
    pub untracked_mods: Vec<String>,
    pub findings: Vec<String>,
}

/// Contexto del cliente incluido al principio del log para acelerar el diagnóstico.
#[derive(Debug, Clone)]
pub struct DiagnosticContext {
    pub launcher_mode: LauncherMode,
    pub server_name: Option<String>,
    pub version_badge: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MclogsResponse {
    success: bool,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// Busca el log más relevante en `game_dir`: compara el crash report más reciente
/// (`crash-reports/*.txt`) contra `logs/latest.log` y elige el modificado más recientemente.
#[must_use]
pub fn find_best_log_file(game_dir: &Path) -> Option<(String, PathBuf)> {
    let latest_log = game_dir.join("logs").join("latest.log");
    let latest_candidate = latest_log
        .is_file()
        .then(|| ("logs/latest.log".to_string(), latest_log.clone(), mtime_secs(&latest_log)));

    let newest_crash = find_newest_crash_report(&game_dir.join("crash-reports"));

    match (newest_crash, latest_candidate) {
        (Some((c_name, c_path, c_mtime)), Some((l_name, l_path, l_mtime))) => {
            if c_mtime >= l_mtime {
                Some((c_name, c_path))
            } else {
                Some((l_name, l_path))
            }
        }
        (Some((c_name, c_path, _)), None) => Some((c_name, c_path)),
        (None, Some((l_name, l_path, _))) => Some((l_name, l_path)),
        (None, None) => None,
    }
}

fn find_newest_crash_report(crash_dir: &Path) -> Option<(String, PathBuf, u64)> {
    let entries = fs::read_dir(crash_dir).ok()?;
    let mut best: Option<(String, PathBuf, u64)> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_txt = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("txt"));
        if !is_txt {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let mtime = mtime_secs(&path);
        let rel = format!("crash-reports/{name}");
        match &best {
            Some((best_name, _, best_mtime))
                if mtime < *best_mtime || (mtime == *best_mtime && rel <= *best_name) => {}
            _ => best = Some((rel, path, mtime)),
        }
    }

    best
}

fn mtime_secs(path: &Path) -> u64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Inspecciona `game_dir` para detectar conflictos comunes (mods no administrados o lockfile ausente).
#[must_use]
pub fn inspect_instance_conflicts(game_dir: &Path) -> (Vec<String>, Vec<String>) {
    let mut findings = Vec::new();
    let mut untracked_mods = Vec::new();

    let lock_path = game_dir.join(LOCKFILE_NAME);
    let tracked: Option<HashSet<String>> = fs::read_to_string(&lock_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Lockfile>(&raw).ok())
        .map(|lock| lock.files.into_keys().collect());

    if tracked.is_none() {
        findings.push("No se encontró `.shulkersync.lock.json` en la instancia.".to_string());
    }

    let mods_dir = game_dir.join("mods");
    if let Ok(entries) = fs::read_dir(&mods_dir) {
        let mut total_jars = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let is_jar = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("jar"));
            if !is_jar {
                continue;
            }
            total_jars += 1;
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                let rel = format!("mods/{name}");
                if let Some(ref set) = tracked
                    && !set.contains(&rel)
                {
                    untracked_mods.push(name.to_string());
                }
            }
        }
        untracked_mods.sort();
        findings.push(format!("Mods .jar presentes en `mods/`: {total_jars}"));
        if !untracked_mods.is_empty() {
            findings.push(format!(
                "Se detectaron {} mod(s) externos no administrados por ShulkerSync.",
                untracked_mods.len()
            ));
        }
    } else {
        findings.push("No existe carpeta `mods/` en la instancia.".to_string());
    }

    (untracked_mods, findings)
}

/// Prepara el payload completo (cabecera diagnóstica + contenido del log acotado a 1 MiB)
/// y lo sube a `mclo.gs`.
pub async fn collect_and_upload_diagnostics(
    client: &reqwest::Client,
    game_dir: &Path,
    ctx: &DiagnosticContext,
) -> Result<UploadedDiagnostic, DiagnosticsError> {
    collect_and_upload_diagnostics_to(client, DEFAULT_MCLOGS_API_URL, game_dir, ctx).await
}

/// Variante testeable que permite apuntar a un endpoint mock en pruebas unitarias.
pub async fn collect_and_upload_diagnostics_to(
    client: &reqwest::Client,
    api_url: &str,
    game_dir: &Path,
    ctx: &DiagnosticContext,
) -> Result<UploadedDiagnostic, DiagnosticsError> {
    let Some((source_name, log_path)) = find_best_log_file(game_dir) else {
        return Err(DiagnosticsError::NoLogsFound(game_dir.to_path_buf()));
    };

    let raw_bytes = fs::read(&log_path).map_err(|source| DiagnosticsError::Io {
        path: log_path.clone(),
        source,
    })?;
    let raw_text = String::from_utf8_lossy(&raw_bytes);

    let (untracked_mods, findings) = inspect_instance_conflicts(game_dir);
    let payload = build_diagnostic_payload(&source_name, &raw_text, ctx, &untracked_mods, &findings);

    let encoded_body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("content", &payload)
        .finish();

    let resp = client
        .post(api_url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(encoded_body)
        .send()
        .await?;

    let status = resp.status();
    let body_text = resp.text().await?;
    let parsed: MclogsResponse = serde_json::from_str(&body_text).map_err(|_| {
        DiagnosticsError::ApiRejected(format!("HTTP {} (respuesta inesperada)", status.as_u16()))
    })?;

    if !parsed.success {
        return Err(DiagnosticsError::ApiRejected(
            parsed
                .error
                .unwrap_or_else(|| format!("HTTP {}", status.as_u16())),
        ));
    }

    let url = parsed.url.ok_or_else(|| {
        DiagnosticsError::ApiRejected("la respuesta no incluyó el campo `url`".to_string())
    })?;

    Ok(UploadedDiagnostic {
        source_name,
        url,
        untracked_mods,
        findings,
    })
}

fn build_diagnostic_payload(
    source_name: &str,
    raw_log: &str,
    ctx: &DiagnosticContext,
    untracked_mods: &[String],
    findings: &[String],
) -> String {
    let mem = SystemMemoryInfo::detect();
    let mut header = String::new();
    header.push_str(&format!(
        "=== {APP_NAME} v{} — Diagnóstico automático ===\n",
        env!("CARGO_PKG_VERSION")
    ));
    header.push_str(&format!(
        "SO: {} ({}) | RAM del equipo: {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        mem.total_label()
    ));
    header.push_str(&format!("Launcher: {}\n", ctx.launcher_mode.label()));
    if let Some(server) = &ctx.server_name {
        header.push_str(&format!("Servidor: {server}\n"));
    }
    if let Some(badge) = &ctx.version_badge {
        header.push_str(&format!("Versión: {badge}\n"));
    }
    header.push_str(&format!("Archivo analizado: {source_name}\n"));
    for finding in findings {
        header.push_str(&format!("- {finding}\n"));
    }
    if !untracked_mods.is_empty() {
        header.push_str("Mods externos detectados:\n");
        for m in untracked_mods.iter().take(30) {
            header.push_str(&format!("  * {m}\n"));
        }
        if untracked_mods.len() > 30 {
            header.push_str(&format!("  * ... (+{} más)\n", untracked_mods.len() - 30));
        }
    }
    header.push_str("=== Inicio del log de Minecraft ===\n");

    let budget = MAX_UPLOAD_BYTES.saturating_sub(header.len());
    let body = truncate_preserving_head_and_tail(raw_log, budget);
    format!("{header}{body}")
}

/// Si el log supera `max_bytes`, conserva los primeros 16 KiB (entorno/carga de mods) y el tramo final
/// (donde suele estar el crash), cortando siempre en límites válidos de UTF-8.
fn truncate_preserving_head_and_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let marker = "\n... [contenido intermedio truncado por ShulkerSync] ...\n";
    if max_bytes <= marker.len() + 64 {
        let mut end = max_bytes.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }

    let head_budget = (16 * 1024).min((max_bytes - marker.len()) / 4);
    let tail_budget = max_bytes - marker.len() - head_budget;

    let mut head_end = head_budget.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }

    let mut tail_start = text.len().saturating_sub(tail_budget);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }

    format!("{}{marker}{}", &text[..head_end], &text[tail_start..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn picks_newest_between_crash_report_and_latest_log() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let game_dir = dir.path();

        assert!(find_best_log_file(game_dir).is_none());

        let logs_dir = game_dir.join("logs");
        let crash_dir = game_dir.join("crash-reports");
        fs::create_dir_all(&logs_dir)?;
        fs::create_dir_all(&crash_dir)?;

        let old_time = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let new_time = UNIX_EPOCH + std::time::Duration::from_secs(1_750_000_000);

        let latest = logs_dir.join("latest.log");
        fs::write(&latest, "latest log content")?;
        fs::File::options()
            .write(true)
            .open(&latest)?
            .set_modified(old_time)?;

        let crash = crash_dir.join("crash-2026-12-23-client.txt");
        fs::write(&crash, "crash report content")?;
        fs::File::options()
            .write(true)
            .open(&crash)?
            .set_modified(new_time)?;

        let (name, path) = find_best_log_file(game_dir).ok_or("expected log")?;
        assert_eq!(name, "crash-reports/crash-2026-12-23-client.txt");
        assert_eq!(path, crash);

        // Si latest.log es más nuevo que el crash report, se elige latest.log
        let newer_time = UNIX_EPOCH + std::time::Duration::from_secs(1_760_000_000);
        fs::File::options()
            .write(true)
            .open(&latest)?
            .set_modified(newer_time)?;
        let (name2, _) = find_best_log_file(game_dir).ok_or("expected log")?;
        assert_eq!(name2, "logs/latest.log");

        Ok(())
    }

    #[test]
    fn detects_untracked_mods_and_truncates_large_logs_safely()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let game_dir = dir.path();
        fs::create_dir_all(game_dir.join("mods"))?;
        fs::write(game_dir.join("mods/managed.jar"), b"ok")?;
        fs::write(game_dir.join("mods/extra-foreign.jar"), b"foreign")?;
        fs::write(
            game_dir.join(LOCKFILE_NAME),
            serde_json::to_string(&Lockfile {
                schema_version: 1,
                server_slug: "survival-neoforge".to_string(),
                minecraft_version: "1.21.1".to_string(),
                modloader: Some(crate::manifest::ModloaderKind::NeoForge),
                modloader_version: Some("21.1.268".to_string()),
                neoforge_version: Some("21.1.268".to_string()),
                enabled_categories: vec![],
                disabled_optional_files: vec![],
                enabled_optional_files: vec![],
                keybind_history: std::collections::BTreeMap::new(),
                files: std::collections::BTreeMap::from([(
                    "mods/managed.jar".to_string(),
                    crate::sync::LockedFile {
                        hash: "a".repeat(64),
                        hash_format: crate::manifest::HashFormat::Sha256,
                        size: 2,
                        mtime_secs: 0,
                    },
                )]),
            })?,
        )?;

        let (untracked, findings) = inspect_instance_conflicts(game_dir);
        assert_eq!(untracked, vec!["extra-foreign.jar".to_string()]);
        assert!(findings.iter().any(|f| f.contains("1 mod(s) externos")));

        let huge = format!("HEAD-START\n{}\nTAIL-CRASH-END", "x".repeat(4000));
        let truncated = truncate_preserving_head_and_tail(&huge, 512);
        assert!(truncated.len() <= 512);
        assert!(truncated.starts_with("HEAD-START"));
        assert!(truncated.ends_with("TAIL-CRASH-END"));
        Ok(())
    }

    #[tokio::test]
    async fn uploads_log_to_mock_mclogs_endpoint() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let game_dir = dir.path();
        fs::create_dir_all(game_dir.join("logs"))?;
        fs::write(game_dir.join("logs/latest.log"), "[main/ERROR]: Test crash\n")?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server_task = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("POST /1/log "));
            assert!(req.contains("content="));

            let body = r#"{"success":true,"id":"abc123","url":"https://mclo.gs/abc123"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        });

        let client = reqwest::Client::new();
        let ctx = DiagnosticContext {
            launcher_mode: LauncherMode::Standard,
            server_name: Some("Survival NeoForge".to_string()),
            version_badge: Some("MC 1.21.1 · NeoForge 21.1.268".to_string()),
        };

        let uploaded = collect_and_upload_diagnostics_to(
            &client,
            &format!("http://{addr}/1/log"),
            game_dir,
            &ctx,
        )
        .await?;
        server_task.await?;

        assert_eq!(uploaded.source_name, "logs/latest.log");
        assert_eq!(uploaded.url, "https://mclo.gs/abc123");
        Ok(())
    }
}
