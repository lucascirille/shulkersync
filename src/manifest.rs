use std::collections::HashSet;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinecraftInfo {
    pub version: String,
    pub required_java: u32,
    #[serde(default)]
    pub neoforge_version: Option<String>,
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
}

/// Validated, client-safe manifest representation (with `side == "server"` entries stripped).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub server: ServerInfo,
    pub minecraft: MinecraftInfo,
    #[serde(default)]
    pub preserve_files: Vec<String>,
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

    /// Resolves all target files for synchronization: always includes [`FileCategory::Required`]
    /// plus any file belonging to one of `enabled_optional`.
    #[must_use]
    pub fn files_for_categories(&self, enabled_optional: &[FileCategory]) -> Vec<&ManifestFile> {
        self.files
            .iter()
            .filter(|file| {
                file.category == FileCategory::Required
                    || enabled_optional.contains(&file.category)
            })
            .collect()
    }
}

#[derive(Debug, Deserialize)]
struct RawManifest {
    schema_version: u32,
    server: ServerInfo,
    minecraft: MinecraftInfo,
    #[serde(default)]
    preserve_files: Vec<String>,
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
    let neoforge_version = raw
        .minecraft
        .neoforge_version
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    if raw.minecraft.required_java == 0 {
        return Err(ManifestError::InvalidJavaVersion(
            raw.minecraft.required_java,
        ));
    }

    let mut preserve_files = Vec::with_capacity(raw.preserve_files.len());
    let mut seen_preserve = HashSet::with_capacity(raw.preserve_files.len());
    for entry in raw.preserve_files {
        let normalized = sanitize_relative_path(&entry)?;
        if seen_preserve.insert(normalized.clone()) {
            preserve_files.push(normalized);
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

        files.push(ManifestFile {
            path: normalized_path,
            url: file.url.trim().to_string(),
            hash: normalized_hash,
            hash_format: file.hash_format,
            size: file.size,
            side: file.side,
            category: file.category,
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
            neoforge_version,
        },
        preserve_files,
        files,
    })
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
    fn builds_shared_http_client() -> Result<(), ManifestError> {
        let _client = build_http_client()?;
        Ok(())
    }
}
