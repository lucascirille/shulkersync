//! Ping TCP nativo de Minecraft Java Edition (Server List Ping / SLP 1.7+).
//!
//! Consulta en segundo plano si el servidor declarado en `manifest.json` está en línea,
//! la cantidad de jugadores conectados y la latencia real en milisegundos sin dependencias extra.

use std::time::{Duration, Instant};

use serde::Deserialize;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Puerto estándar de Minecraft Java Edition cuando `server.address` omite `:puerto`.
pub const DEFAULT_MINECRAFT_PORT: u16 = 25565;
/// Timeout total por defecto para no bloquear el worker si el servidor está caído o filtrado.
pub const DEFAULT_PING_TIMEOUT: Duration = Duration::from_secs(4);
/// Versión de protocolo usada en el Handshake SLP (`-1` solicita estado genérico a cualquier versión).
const SLP_PROTOCOL_VERSION: i32 = -1;
/// Límite defensivo del tamaño de paquete (256 KiB) ante respuestas malformadas.
const MAX_PACKET_BYTES: usize = 256 * 1024;

#[derive(Debug, Error)]
pub enum PingError {
    #[error("dirección de servidor inválida: `{0}`")]
    InvalidAddress(String),

    #[error("tiempo de espera agotado al conectar con el servidor")]
    Timeout,

    #[error("error de red: {0}")]
    Io(#[from] std::io::Error),

    #[error("respuesta SLP inválida: {0}")]
    Protocol(&'static str),

    #[error("JSON de estado inválido: {0}")]
    Json(#[from] serde_json::Error),
}

/// Estado en vivo del servidor reportado a la interfaz.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerStatus {
    Online {
        online_players: u32,
        max_players: u32,
        latency_ms: u64,
        version_name: Option<String>,
    },
    Offline {
        reason: String,
    },
}

#[derive(Debug, Deserialize)]
struct SlpStatusResponse {
    #[serde(default)]
    players: Option<SlpPlayers>,
    #[serde(default)]
    version: Option<SlpVersion>,
}

#[derive(Debug, Deserialize)]
struct SlpPlayers {
    #[serde(default)]
    online: u32,
    #[serde(default)]
    max: u32,
}

#[derive(Debug, Deserialize)]
struct SlpVersion {
    #[serde(default)]
    name: Option<String>,
}

/// Parsea `host`, `host:puerto` o `[ipv6]:puerto` (con puerto `25565` por defecto).
pub fn parse_server_address(address: &str) -> Result<(String, u16), PingError> {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return Err(PingError::InvalidAddress(address.to_string()));
    }

    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((host, after)) = rest.split_once(']') else {
            return Err(PingError::InvalidAddress(address.to_string()));
        };
        if host.is_empty() {
            return Err(PingError::InvalidAddress(address.to_string()));
        }
        if after.is_empty() {
            return Ok((host.to_string(), DEFAULT_MINECRAFT_PORT));
        }
        let Some(port_str) = after.strip_prefix(':') else {
            return Err(PingError::InvalidAddress(address.to_string()));
        };
        let port = port_str
            .parse::<u16>()
            .map_err(|_| PingError::InvalidAddress(address.to_string()))?;
        if port == 0 {
            return Err(PingError::InvalidAddress(address.to_string()));
        }
        return Ok((host.to_string(), port));
    }

    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && !host.contains(':')
    {
        if host.is_empty() {
            return Err(PingError::InvalidAddress(address.to_string()));
        }
        let port = port_str
            .parse::<u16>()
            .map_err(|_| PingError::InvalidAddress(address.to_string()))?;
        if port == 0 {
            return Err(PingError::InvalidAddress(address.to_string()));
        }
        return Ok((host.to_string(), port));
    }

    Ok((trimmed.to_string(), DEFAULT_MINECRAFT_PORT))
}

/// Ejecuta un ping SLP completo con timeout acotado y devuelve [`ServerStatus::Online`] o [`ServerStatus::Offline`].
pub async fn check_server_status(address: &str, timeout: Duration) -> ServerStatus {
    match ping_minecraft_server(address, timeout).await {
        Ok(status) => status,
        Err(err) => ServerStatus::Offline {
            reason: err.to_string(),
        },
    }
}

/// Ejecuta el handshake SLP + Status Request + Ping/Pong devolviendo el error detallado si falla.
pub async fn ping_minecraft_server(
    address: &str,
    timeout: Duration,
) -> Result<ServerStatus, PingError> {
    let (host, port) = parse_server_address(address)?;
    tokio::time::timeout(timeout, ping_inner(&host, port))
        .await
        .map_err(|_| PingError::Timeout)?
}

async fn ping_inner(host: &str, port: u16) -> Result<ServerStatus, PingError> {
    let connect_start = Instant::now();
    let mut stream = TcpStream::connect((host, port)).await?;
    let _ = stream.set_nodelay(true);

    // 1. Handshake (packet ID 0x00): protocol_version, host, port, next_state = 1 (Status)
    let mut handshake_body = Vec::with_capacity(host.len() + 16);
    write_varint(&mut handshake_body, 0x00);
    write_varint(&mut handshake_body, SLP_PROTOCOL_VERSION);
    write_mc_string(&mut handshake_body, host);
    handshake_body.extend_from_slice(&port.to_be_bytes());
    write_varint(&mut handshake_body, 1);

    // 2. Status Request (packet ID 0x00, cuerpo vacío)
    let mut out = Vec::with_capacity(handshake_body.len() + 8);
    append_framed_packet(&mut out, &handshake_body);
    append_framed_packet(&mut out, &[0x00]);
    stream.write_all(&out).await?;
    stream.flush().await?;

    // 3. Leer Status Response (packet ID 0x00 + JSON string)
    let status_packet = read_framed_packet(&mut stream).await?;
    let mut cursor = status_packet.as_slice();
    let packet_id = read_varint_slice(&mut cursor)?;
    if packet_id != 0x00 {
        return Err(PingError::Protocol("ID de paquete de estado inesperado"));
    }
    let json_str = read_mc_string_slice(&mut cursor)?;
    let parsed: SlpStatusResponse = serde_json::from_str(&json_str)?;

    let fallback_rtt_ms = connect_start.elapsed().as_millis() as u64;

    // 4. Medir RTT real con Ping/Pong (0x01 + i64); si el servidor cierra antes, usar RTT de conexión.
    let latency_ms = measure_pong_latency(&mut stream)
        .await
        .unwrap_or(fallback_rtt_ms);

    let (online_players, max_players) = parsed
        .players
        .map_or((0, 0), |p| (p.online, p.max));
    let version_name = parsed
        .version
        .and_then(|v| v.name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Ok(ServerStatus::Online {
        online_players,
        max_players,
        latency_ms,
        version_name,
    })
}

async fn measure_pong_latency(stream: &mut TcpStream) -> Option<u64> {
    let token: i64 = 0x5348_554C_4B45_5201; // "SHULKER\x01"
    let mut ping_body = Vec::with_capacity(9);
    write_varint(&mut ping_body, 0x01);
    ping_body.extend_from_slice(&token.to_be_bytes());

    let mut framed = Vec::with_capacity(12);
    append_framed_packet(&mut framed, &ping_body);

    let start = Instant::now();
    stream.write_all(&framed).await.ok()?;
    stream.flush().await.ok()?;

    let pong = read_framed_packet(stream).await.ok()?;
    let mut cursor = pong.as_slice();
    let packet_id = read_varint_slice(&mut cursor).ok()?;
    if packet_id != 0x01 || cursor.len() < 8 {
        return None;
    }
    let elapsed = start.elapsed().as_millis() as u64;
    Some(elapsed)
}

fn append_framed_packet(out: &mut Vec<u8>, payload: &[u8]) {
    write_varint(out, payload.len() as i32);
    out.extend_from_slice(payload);
}

fn write_mc_string(out: &mut Vec<u8>, value: &str) {
    write_varint(out, value.len() as i32);
    out.extend_from_slice(value.as_bytes());
}

fn write_varint(out: &mut Vec<u8>, value: i32) {
    let mut v = value as u32;
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

async fn read_varint_async<R: AsyncRead + Unpin>(reader: &mut R) -> Result<i32, PingError> {
    let mut num_read = 0u32;
    let mut result = 0u32;
    loop {
        let byte = reader.read_u8().await?;
        let val = u32::from(byte & 0x7F);
        result |= val << (7 * num_read);
        num_read += 1;
        if num_read > 5 {
            return Err(PingError::Protocol("VarInt excede 5 bytes"));
        }
        if (byte & 0x80) == 0 {
            return Ok(result as i32);
        }
    }
}

async fn read_framed_packet<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, PingError> {
    let len = read_varint_async(reader).await?;
    if len <= 0 || (len as usize) > MAX_PACKET_BYTES {
        return Err(PingError::Protocol("longitud de paquete fuera de rango"));
    }
    let mut buf = vec![0u8; len as usize];
    reader.read_exact(&mut buf).await?;
    Ok(buf)
}

fn read_varint_slice(cursor: &mut &[u8]) -> Result<i32, PingError> {
    let mut num_read = 0u32;
    let mut result = 0u32;
    loop {
        let (&byte, rest) = cursor
            .split_first()
            .ok_or(PingError::Protocol("fin inesperado leyendo VarInt"))?;
        *cursor = rest;
        let val = u32::from(byte & 0x7F);
        result |= val << (7 * num_read);
        num_read += 1;
        if num_read > 5 {
            return Err(PingError::Protocol("VarInt excede 5 bytes"));
        }
        if (byte & 0x80) == 0 {
            return Ok(result as i32);
        }
    }
}

fn read_mc_string_slice(cursor: &mut &[u8]) -> Result<String, PingError> {
    let len = read_varint_slice(cursor)?;
    if len < 0 || (len as usize) > cursor.len() {
        return Err(PingError::Protocol("longitud de cadena fuera de rango"));
    }
    let (bytes, rest) = cursor.split_at(len as usize);
    *cursor = rest;
    String::from_utf8(bytes.to_vec())
        .map_err(|_| PingError::Protocol("cadena SLP con UTF-8 inválido"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parses_host_port_and_ipv6_addresses() -> Result<(), PingError> {
        assert_eq!(
            parse_server_address("losdolobu.duckdns.org")?,
            ("losdolobu.duckdns.org".to_string(), 25565)
        );
        assert_eq!(
            parse_server_address("play.example.com:25570")?,
            ("play.example.com".to_string(), 25570)
        );
        assert_eq!(
            parse_server_address("[::1]:25566")?,
            ("::1".to_string(), 25566)
        );
        assert_eq!(parse_server_address("[::1]")?, ("::1".to_string(), 25565));
        assert!(parse_server_address("   ").is_err());
        assert!(parse_server_address("host:0").is_err());
        assert!(parse_server_address("host:abc").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn pings_mock_minecraft_slp_server_and_measures_latency()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server_task = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            // Leer handshake + status request
            let _ = read_framed_packet(&mut socket).await;
            let _ = read_framed_packet(&mut socket).await;

            // Responder Status Response JSON
            let status_json = r#"{"version":{"name":"NeoForge 1.21.1","protocol":767},"players":{"max":20,"online":5}}"#;
            let mut body = Vec::new();
            write_varint(&mut body, 0x00);
            write_mc_string(&mut body, status_json);
            let mut out = Vec::new();
            append_framed_packet(&mut out, &body);
            let _ = socket.write_all(&out).await;

            // Leer Ping y responder Pong
            if let Ok(ping_pkt) = read_framed_packet(&mut socket).await {
                let mut pong_out = Vec::new();
                append_framed_packet(&mut pong_out, &ping_pkt);
                let _ = socket.write_all(&pong_out).await;
            }
        });

        let status = check_server_status(&addr.to_string(), Duration::from_secs(2)).await;
        server_task.await?;

        match status {
            ServerStatus::Online {
                online_players,
                max_players,
                version_name,
                ..
            } => {
                assert_eq!(online_players, 5);
                assert_eq!(max_players, 20);
                assert_eq!(version_name.as_deref(), Some("NeoForge 1.21.1"));
            }
            ServerStatus::Offline { reason } => {
                panic!("expected mock server to be online, got offline: {reason}");
            }
        }

        Ok(())
    }

    #[tokio::test]
    async fn reports_offline_when_port_is_closed() -> Result<(), Box<dyn std::error::Error>> {
        // Reservar y cerrar un puerto efímero para garantizar conexión rechazada inmediata
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        drop(listener);

        let status = check_server_status(&addr.to_string(), Duration::from_secs(2)).await;
        assert!(matches!(status, ServerStatus::Offline { .. }));
        Ok(())
    }
}
