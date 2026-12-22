use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use thiserror::Error;

pub const SERVERS_DAT_FILE_NAME: &str = "servers.dat";
const DEFAULT_MINECRAFT_PORT: &str = "25565";
const MAX_NBT_DEPTH: usize = 64;

const TAG_END: u8 = 0;
const TAG_BYTE: u8 = 1;
const TAG_SHORT: u8 = 2;
const TAG_INT: u8 = 3;
const TAG_LONG: u8 = 4;
const TAG_FLOAT: u8 = 5;
const TAG_DOUBLE: u8 = 6;
const TAG_BYTE_ARRAY: u8 = 7;
const TAG_STRING: u8 = 8;
const TAG_LIST: u8 = 9;
const TAG_COMPOUND: u8 = 10;
const TAG_INT_ARRAY: u8 = 11;
const TAG_LONG_ARRAY: u8 = 12;

#[derive(Debug, Error)]
pub enum ServersDatError {
    #[error("server name and address must not be empty")]
    InvalidServerEntry,

    #[error("I/O error accessing `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid NBT format in `{path}`: {reason}")]
    InvalidNbt { path: PathBuf, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServersDatOutcome {
    Created,
    Added,
    AlreadyPresent,
}

/// Ensures the given Minecraft server (`server_name`, `server_address`) is present in
/// `<game_dir>/servers.dat` without ever erasing or overwriting other servers:
///
/// - If `servers.dat` does not exist, creates it with the server entry.
/// - If `servers.dat` exists and already contains an entry matching `server_address`
///   (case-insensitive, normalizing default `:25565`), leaves the file untouched.
/// - If `servers.dat` exists without this server, creates `servers.dat.bak`, prepends
///   the server at the top of the list preserving all existing servers and NBT tags
///   losslessly, and atomically replaces `servers.dat`.
pub fn ensure_server_in_servers_dat(
    game_dir: &Path,
    server_name: &str,
    server_address: &str,
) -> Result<ServersDatOutcome, ServersDatError> {
    let name = server_name.trim();
    let address = server_address.trim();
    if name.is_empty() || address.is_empty() {
        return Err(ServersDatError::InvalidServerEntry);
    }

    let path = game_dir.join(SERVERS_DAT_FILE_NAME);
    let existed = path.exists();

    let (root_name, mut root_entries) = if existed {
        let bytes = fs::read(&path).map_err(|source| ServersDatError::Io {
            path: path.clone(),
            source,
        })?;
        parse_root_compound(&bytes).map_err(|reason| ServersDatError::InvalidNbt {
            path: path.clone(),
            reason,
        })?
    } else {
        (String::new(), Vec::new())
    };

    let target_norm = normalize_server_address(address);
    let new_entry = NbtTag::Compound(vec![
        ("ip".to_string(), NbtTag::String(address.to_string())),
        ("name".to_string(), NbtTag::String(name.to_string())),
    ]);

    if let Some((_, servers_tag)) = root_entries
        .iter_mut()
        .find(|(key, _)| key == "servers")
    {
        match servers_tag {
            NbtTag::List { elem_type, items } => {
                if *elem_type == TAG_END && items.is_empty() {
                    // Vanilla Minecraft writes an empty list with TAG_End when all servers were deleted.
                    *elem_type = TAG_COMPOUND;
                } else if *elem_type != TAG_COMPOUND {
                    return Err(ServersDatError::InvalidNbt {
                        path,
                        reason: format!(
                            "expected `servers` TAG_List element type {TAG_COMPOUND} (Compound), found {elem_type}"
                        ),
                    });
                }

                let already_present = items.iter().any(|item| {
                    if let NbtTag::Compound(fields) = item {
                        fields.iter().any(|(k, v)| {
                            k == "ip"
                                && matches!(v, NbtTag::String(ip) if normalize_server_address(ip) == target_norm)
                        })
                    } else {
                        false
                    }
                });

                if already_present {
                    return Ok(ServersDatOutcome::AlreadyPresent);
                }

                items.insert(0, new_entry);
            }
            _ => {
                return Err(ServersDatError::InvalidNbt {
                    path,
                    reason: "`servers` tag is not a TAG_List".to_string(),
                });
            }
        }
    } else {
        root_entries.push((
            "servers".to_string(),
            NbtTag::List {
                elem_type: TAG_COMPOUND,
                items: vec![new_entry],
            },
        ));
    }

    let encoded = encode_root_compound(&root_name, &root_entries).map_err(|reason| {
        ServersDatError::InvalidNbt {
            path: path.clone(),
            reason,
        }
    })?;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| ServersDatError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    if existed {
        let backup_path = append_extension(&path, ".bak");
        fs::copy(&path, &backup_path).map_err(|source| ServersDatError::Io {
            path: backup_path,
            source,
        })?;
    }

    let tmp_path = append_extension(&path, ".tmp");
    {
        let mut file = fs::File::create(&tmp_path).map_err(|source| ServersDatError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        file.write_all(&encoded)
            .map_err(|source| ServersDatError::Io {
                path: tmp_path.clone(),
                source,
            })?;
        file.sync_all().map_err(|source| ServersDatError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }

    fs::rename(&tmp_path, &path).map_err(|source| ServersDatError::Io { path, source })?;

    Ok(if existed {
        ServersDatOutcome::Added
    } else {
        ServersDatOutcome::Created
    })
}

/// Normalizes a Minecraft server address for duplicate comparison:
/// lowercases host and strips the default `:25565` port (while preserving custom ports).
fn normalize_server_address(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('[') {
        // IPv6 literal, e.g. [::1]:25565
        if let Some((host, after_bracket)) = rest.split_once(']') {
            let port = after_bracket.strip_prefix(':');
            return match port {
                None | Some("") | Some(DEFAULT_MINECRAFT_PORT) => format!("[{host}]"),
                Some(custom) => format!("[{host}]:{custom}"),
            };
        }
        return lower;
    }

    if let Some((host, port)) = lower.rsplit_once(':')
        && !host.contains(':')
        && port.chars().all(|c| c.is_ascii_digit())
    {
        return if port.is_empty() || port == DEFAULT_MINECRAFT_PORT {
            host.to_string()
        } else {
            format!("{host}:{port}")
        };
    }

    lower
}

fn append_extension(path: &Path, suffix: &str) -> PathBuf {
    let mut os_str = path.as_os_str().to_os_string();
    os_str.push(suffix);
    PathBuf::from(os_str)
}

#[derive(Debug, Clone, PartialEq)]
enum NbtTag {
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    ByteArray(Vec<u8>),
    String(String),
    List { elem_type: u8, items: Vec<NbtTag> },
    Compound(Vec<(String, NbtTag)>),
    IntArray(Vec<i32>),
    LongArray(Vec<i64>),
}

impl NbtTag {
    const fn tag_id(&self) -> u8 {
        match self {
            Self::Byte(_) => TAG_BYTE,
            Self::Short(_) => TAG_SHORT,
            Self::Int(_) => TAG_INT,
            Self::Long(_) => TAG_LONG,
            Self::Float(_) => TAG_FLOAT,
            Self::Double(_) => TAG_DOUBLE,
            Self::ByteArray(_) => TAG_BYTE_ARRAY,
            Self::String(_) => TAG_STRING,
            Self::List { .. } => TAG_LIST,
            Self::Compound(_) => TAG_COMPOUND,
            Self::IntArray(_) => TAG_INT_ARRAY,
            Self::LongArray(_) => TAG_LONG_ARRAY,
        }
    }
}

struct NbtReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> NbtReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    const fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], String> {
        if self.remaining() < len {
            return Err(format!(
                "unexpected EOF at offset {} (needed {len} bytes, {} remaining)",
                self.pos,
                self.remaining()
            ));
        }
        let slice = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, String> {
        let bytes: [u8; 2] = self.read_bytes(2)?.try_into().expect("2 bytes");
        Ok(u16::from_be_bytes(bytes))
    }

    fn read_i16(&mut self) -> Result<i16, String> {
        let bytes: [u8; 2] = self.read_bytes(2)?.try_into().expect("2 bytes");
        Ok(i16::from_be_bytes(bytes))
    }

    fn read_i32(&mut self) -> Result<i32, String> {
        let bytes: [u8; 4] = self.read_bytes(4)?.try_into().expect("4 bytes");
        Ok(i32::from_be_bytes(bytes))
    }

    fn read_i64(&mut self) -> Result<i64, String> {
        let bytes: [u8; 8] = self.read_bytes(8)?.try_into().expect("8 bytes");
        Ok(i64::from_be_bytes(bytes))
    }

    fn read_f32(&mut self) -> Result<f32, String> {
        let bytes: [u8; 4] = self.read_bytes(4)?.try_into().expect("4 bytes");
        Ok(f32::from_be_bytes(bytes))
    }

    fn read_f64(&mut self) -> Result<f64, String> {
        let bytes: [u8; 8] = self.read_bytes(8)?.try_into().expect("8 bytes");
        Ok(f64::from_be_bytes(bytes))
    }

    fn read_string(&mut self) -> Result<String, String> {
        let len = usize::from(self.read_u16()?);
        let bytes = self.read_bytes(len)?;
        std::str::from_utf8(bytes)
            .map(ToOwned::to_owned)
            .map_err(|err| format!("invalid UTF-8 in NBT string: {err}"))
    }

    fn read_compound_entries(&mut self, depth: usize) -> Result<Vec<(String, NbtTag)>, String> {
        if depth > MAX_NBT_DEPTH {
            return Err(format!("NBT nesting exceeds max depth {MAX_NBT_DEPTH}"));
        }
        let mut entries = Vec::new();
        loop {
            let tag_type = self.read_u8()?;
            if tag_type == TAG_END {
                break;
            }
            let name = self.read_string()?;
            let value = self.read_payload(tag_type, depth + 1)?;
            entries.push((name, value));
        }
        Ok(entries)
    }

    fn read_payload(&mut self, tag_type: u8, depth: usize) -> Result<NbtTag, String> {
        if depth > MAX_NBT_DEPTH {
            return Err(format!("NBT nesting exceeds max depth {MAX_NBT_DEPTH}"));
        }
        match tag_type {
            TAG_BYTE => Ok(NbtTag::Byte(self.read_u8()? as i8)),
            TAG_SHORT => Ok(NbtTag::Short(self.read_i16()?)),
            TAG_INT => Ok(NbtTag::Int(self.read_i32()?)),
            TAG_LONG => Ok(NbtTag::Long(self.read_i64()?)),
            TAG_FLOAT => Ok(NbtTag::Float(self.read_f32()?)),
            TAG_DOUBLE => Ok(NbtTag::Double(self.read_f64()?)),
            TAG_BYTE_ARRAY => {
                let len = self.read_non_negative_len("ByteArray")?;
                let bytes = self.read_bytes(len)?.to_vec();
                Ok(NbtTag::ByteArray(bytes))
            }
            TAG_STRING => Ok(NbtTag::String(self.read_string()?)),
            TAG_LIST => {
                let elem_type = self.read_u8()?;
                let raw_len = self.read_i32()?;
                let len = if raw_len <= 0 {
                    0usize
                } else {
                    usize::try_from(raw_len).map_err(|_| "invalid TAG_List length".to_string())?
                };
                if len > 0 && elem_type == TAG_END {
                    return Err("non-empty TAG_List with TAG_End element type".to_string());
                }
                // Guard against absurd allocations on corrupt files
                if len > self.remaining() {
                    return Err(format!(
                        "TAG_List length {len} exceeds remaining bytes ({})",
                        self.remaining()
                    ));
                }
                let mut items = Vec::with_capacity(len);
                for _ in 0..len {
                    items.push(self.read_payload(elem_type, depth + 1)?);
                }
                Ok(NbtTag::List { elem_type, items })
            }
            TAG_COMPOUND => Ok(NbtTag::Compound(self.read_compound_entries(depth)?)),
            TAG_INT_ARRAY => {
                let len = self.read_non_negative_len("IntArray")?;
                let byte_len = len
                    .checked_mul(4)
                    .ok_or_else(|| "IntArray length overflow".to_string())?;
                if byte_len > self.remaining() {
                    return Err("IntArray exceeds remaining bytes".to_string());
                }
                let mut vals = Vec::with_capacity(len);
                for _ in 0..len {
                    vals.push(self.read_i32()?);
                }
                Ok(NbtTag::IntArray(vals))
            }
            TAG_LONG_ARRAY => {
                let len = self.read_non_negative_len("LongArray")?;
                let byte_len = len
                    .checked_mul(8)
                    .ok_or_else(|| "LongArray length overflow".to_string())?;
                if byte_len > self.remaining() {
                    return Err("LongArray exceeds remaining bytes".to_string());
                }
                let mut vals = Vec::with_capacity(len);
                for _ in 0..len {
                    vals.push(self.read_i64()?);
                }
                Ok(NbtTag::LongArray(vals))
            }
            other => Err(format!("unknown NBT tag type {other}")),
        }
    }

    fn read_non_negative_len(&mut self, kind: &str) -> Result<usize, String> {
        let len = self.read_i32()?;
        usize::try_from(len).map_err(|_| format!("negative {kind} length {len}"))
    }
}

fn parse_root_compound(bytes: &[u8]) -> Result<(String, Vec<(String, NbtTag)>), String> {
    let mut reader = NbtReader::new(bytes);
    let root_type = reader.read_u8()?;
    if root_type != TAG_COMPOUND {
        return Err(format!(
            "expected root TAG_Compound ({TAG_COMPOUND}), found tag type {root_type}"
        ));
    }
    let root_name = reader.read_string()?;
    let entries = reader.read_compound_entries(0)?;
    if reader.remaining() != 0 {
        return Err(format!(
            "trailing {} unexpected byte(s) after root NBT compound",
            reader.remaining()
        ));
    }
    Ok((root_name, entries))
}

fn encode_root_compound(
    root_name: &str,
    entries: &[(String, NbtTag)],
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    out.push(TAG_COMPOUND);
    write_string(&mut out, root_name)?;
    write_compound_entries(&mut out, entries)?;
    Ok(out)
}

fn write_string(out: &mut Vec<u8>, s: &str) -> Result<(), String> {
    let len = u16::try_from(s.len()).map_err(|_| "NBT string exceeds u16::MAX bytes".to_string())?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn write_compound_entries(out: &mut Vec<u8>, entries: &[(String, NbtTag)]) -> Result<(), String> {
    for (name, value) in entries {
        out.push(value.tag_id());
        write_string(out, name)?;
        write_payload(out, value)?;
    }
    out.push(TAG_END);
    Ok(())
}

fn write_payload(out: &mut Vec<u8>, value: &NbtTag) -> Result<(), String> {
    match value {
        NbtTag::Byte(v) => out.push(*v as u8),
        NbtTag::Short(v) => out.extend_from_slice(&v.to_be_bytes()),
        NbtTag::Int(v) => out.extend_from_slice(&v.to_be_bytes()),
        NbtTag::Long(v) => out.extend_from_slice(&v.to_be_bytes()),
        NbtTag::Float(v) => out.extend_from_slice(&v.to_be_bytes()),
        NbtTag::Double(v) => out.extend_from_slice(&v.to_be_bytes()),
        NbtTag::ByteArray(bytes) => {
            let len = i32::try_from(bytes.len())
                .map_err(|_| "ByteArray exceeds i32::MAX".to_string())?;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(bytes);
        }
        NbtTag::String(s) => write_string(out, s)?,
        NbtTag::List { elem_type, items } => {
            out.push(*elem_type);
            let len = i32::try_from(items.len())
                .map_err(|_| "TAG_List exceeds i32::MAX".to_string())?;
            out.extend_from_slice(&len.to_be_bytes());
            for item in items {
                if item.tag_id() != *elem_type {
                    return Err("TAG_List element type mismatch during encoding".to_string());
                }
                write_payload(out, item)?;
            }
        }
        NbtTag::Compound(entries) => write_compound_entries(out, entries)?,
        NbtTag::IntArray(vals) => {
            let len = i32::try_from(vals.len())
                .map_err(|_| "IntArray exceeds i32::MAX".to_string())?;
            out.extend_from_slice(&len.to_be_bytes());
            for v in vals {
                out.extend_from_slice(&v.to_be_bytes());
            }
        }
        NbtTag::LongArray(vals) => {
            let len = i32::try_from(vals.len())
                .map_err(|_| "LongArray exceeds i32::MAX".to_string())?;
            out.extend_from_slice(&len.to_be_bytes());
            for v in vals {
                out.extend_from_slice(&v.to_be_bytes());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn read_server_entries(game_dir: &Path) -> Vec<(String, String)> {
        let bytes = fs::read(game_dir.join(SERVERS_DAT_FILE_NAME)).expect("read servers.dat");
        let (_, root) = parse_root_compound(&bytes).expect("parse root compound");
        let (_, servers_tag) = root
            .into_iter()
            .find(|(k, _)| k == "servers")
            .expect("servers tag");
        let NbtTag::List { items, .. } = servers_tag else {
            panic!("expected TAG_List");
        };
        items
            .into_iter()
            .map(|item| {
                let NbtTag::Compound(fields) = item else {
                    panic!("expected TAG_Compound");
                };
                let mut name = String::new();
                let mut ip = String::new();
                for (k, v) in fields {
                    if k == "name"
                        && let NbtTag::String(s) = v
                    {
                        name = s;
                    } else if k == "ip"
                        && let NbtTag::String(s) = v
                    {
                        ip = s;
                    }
                }
                (name, ip)
            })
            .collect()
    }

    #[test]
    fn creates_servers_dat_when_missing_and_is_idempotent() -> Result<(), ServersDatError> {
        let dir = tempdir().expect("tempdir");

        let outcome =
            ensure_server_in_servers_dat(dir.path(), "Survival NeoForge", "losdolobu.duckdns.org")?;
        assert_eq!(outcome, ServersDatOutcome::Created);
        assert!(!dir.path().join("servers.dat.bak").exists());

        assert_eq!(
            read_server_entries(dir.path()),
            vec![(
                "Survival NeoForge".to_string(),
                "losdolobu.duckdns.org".to_string()
            )]
        );

        // Same address with uppercase and explicit default :25565 must NOT duplicate
        let again = ensure_server_in_servers_dat(
            dir.path(),
            "Survival NeoForge",
            "LOSDOLOBU.DUCKDNS.ORG:25565",
        )?;
        assert_eq!(again, ServersDatOutcome::AlreadyPresent);
        assert_eq!(read_server_entries(dir.path()).len(), 1);

        // Non-default port is a distinct server and should be added
        let other_port = ensure_server_in_servers_dat(
            dir.path(),
            "Survival Creative",
            "losdolobu.duckdns.org:25566",
        )?;
        assert_eq!(other_port, ServersDatOutcome::Added);
        assert_eq!(read_server_entries(dir.path()).len(), 2);

        Ok(())
    }

    #[test]
    fn merges_into_existing_servers_dat_preserving_other_servers_and_extra_tags()
    -> Result<(), ServersDatError> {
        let dir = tempdir().expect("tempdir");
        let existing_bytes = encode_root_compound(
            "",
            &[(
                "servers".to_string(),
                NbtTag::List {
                    elem_type: TAG_COMPOUND,
                    items: vec![NbtTag::Compound(vec![
                        ("acceptTextures".to_string(), NbtTag::Byte(1)),
                        ("hidden".to_string(), NbtTag::Byte(0)),
                        ("icon".to_string(), NbtTag::String("base64png==".to_string())),
                        ("ip".to_string(), NbtTag::String("play.hypixel.net".to_string())),
                        ("name".to_string(), NbtTag::String("Hypixel".to_string())),
                    ])],
                },
            )],
        )
        .expect("encode existing");
        fs::write(dir.path().join(SERVERS_DAT_FILE_NAME), &existing_bytes).expect("write");

        let outcome =
            ensure_server_in_servers_dat(dir.path(), "Survival NeoForge", "losdolobu.duckdns.org")?;
        assert_eq!(outcome, ServersDatOutcome::Added);

        // Backup must exist and equal original bytes
        let backup = fs::read(dir.path().join("servers.dat.bak")).expect("read bak");
        assert_eq!(backup, existing_bytes);

        // New server prepended at index 0, Hypixel preserved intact at index 1 with all tags
        let updated_bytes = fs::read(dir.path().join(SERVERS_DAT_FILE_NAME)).expect("read");
        let (_, root) = parse_root_compound(&updated_bytes).expect("parse");
        let (_, NbtTag::List { items, .. }) = root.into_iter().find(|(k, _)| k == "servers").unwrap()
        else {
            panic!("expected list");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0],
            NbtTag::Compound(vec![
                ("ip".to_string(), NbtTag::String("losdolobu.duckdns.org".to_string())),
                ("name".to_string(), NbtTag::String("Survival NeoForge".to_string())),
            ])
        );
        assert_eq!(
            items[1],
            NbtTag::Compound(vec![
                ("acceptTextures".to_string(), NbtTag::Byte(1)),
                ("hidden".to_string(), NbtTag::Byte(0)),
                ("icon".to_string(), NbtTag::String("base64png==".to_string())),
                ("ip".to_string(), NbtTag::String("play.hypixel.net".to_string())),
                ("name".to_string(), NbtTag::String("Hypixel".to_string())),
            ])
        );
        Ok(())
    }

    #[test]
    fn upgrades_empty_vanilla_servers_list_with_tag_end() -> Result<(), ServersDatError> {
        let dir = tempdir().expect("tempdir");
        let empty_vanilla = encode_root_compound(
            "",
            &[(
                "servers".to_string(),
                NbtTag::List {
                    elem_type: TAG_END,
                    items: vec![],
                },
            )],
        )
        .expect("encode");
        fs::write(dir.path().join(SERVERS_DAT_FILE_NAME), empty_vanilla).expect("write");

        let outcome =
            ensure_server_in_servers_dat(dir.path(), "Survival NeoForge", "losdolobu.duckdns.org")?;
        assert_eq!(outcome, ServersDatOutcome::Added);
        assert_eq!(
            read_server_entries(dir.path()),
            vec![(
                "Survival NeoForge".to_string(),
                "losdolobu.duckdns.org".to_string()
            )]
        );
        Ok(())
    }

    #[test]
    fn rejects_corrupt_servers_dat_without_overwriting() {
        let dir = tempdir().expect("tempdir");
        let corrupt = b"not valid nbt data at all";
        fs::write(dir.path().join(SERVERS_DAT_FILE_NAME), corrupt).expect("write");

        let err = ensure_server_in_servers_dat(
            dir.path(),
            "Survival NeoForge",
            "losdolobu.duckdns.org",
        )
        .expect_err("corrupt file must error");
        assert!(matches!(err, ServersDatError::InvalidNbt { .. }));
        assert_eq!(
            fs::read(dir.path().join(SERVERS_DAT_FILE_NAME)).expect("read"),
            corrupt
        );
    }
}
