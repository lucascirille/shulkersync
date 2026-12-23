# SPEC: ShulkerSync — Instalador y Sincronizador Universal de Minecraft (MVP v0.1)

## 1. Identidad del Producto, Objetivo y Alcance

### Identidad: ShulkerSync
**Concepto:** Así como una *Shulker Box* guarda tu equipamiento completo y lo lleva intacto a cualquier lugar, **ShulkerSync** empaqueta y despliega el entorno exacto de un servidor de Minecraft (Java, NeoForge, mods, configuraciones y resourcepacks) dentro de cualquier launcher, sin mezclar ni romper otras instalaciones del jugador.

**Convenciones técnicas del proyecto:**
- **Nombre de la app / título de ventana:** `ShulkerSync`
- **Paquete y binario (`Cargo.toml`):** `shulkersync`
- **Binarios de release:** `shulkersync-windows-x86_64.exe` y `shulkersync-linux-x86_64`
- **Variables de entorno en build-time:** `SHULKERSYNC_MANIFEST_URL` y `SHULKERSYNC_UPDATE_URL`
- **Lockfile local (`game_dir`):** `.shulkersync.lock.json`
- **Directorios de app (`directories`):** `ProjectDirs::from("", "shulkersync", "ShulkerSync")`

### Objetivo
Construir una aplicación de escritorio nativa, liviana y multiplataforma (**Windows x86_64** y **Linux x86_64**) en **Rust** con interfaz gráfica en **`egui`/`eframe`**. La herramienta funciona para **cualquier servidor de Minecraft** mediante un `manifest.json` estándar, permitiendo instalar, sincronizar el entorno del cliente y mantener actualizado el propio instalador sin importar qué launcher use el jugador ni cómo esté alojado el servidor.

### Dentro del alcance (MVP v0.1)
- **Agnóstico al servidor:** Consume un único `manifest.json` remoto por HTTP/HTTPS (GitHub Pages, S3/R2, Nginx, etc.).
- **Bootstrap de Java:** Verifica `java >= required_java` en el sistema y descarga un JRE portable (Adoptium Temurin) en caché solo si hace falta.
- **Instalación de NeoForge:** Instala la versión exacta de NeoForge indicada en el manifiesto de forma silenciosa (*headless*), o actualiza la instancia en Prism Launcher.
- **Sincronización de archivos del servidor y recomendados del cliente:**
  - Filtra automáticamente todo lo marcado como `side = "server"`.
  - Instala siempre los archivos obligatorios para entrar al servidor.
  - Permite activar o desactivar (tildados por defecto) los **mods recomendados del cliente**, **resourcepacks recomendados** y **configuraciones recomendadas**.
  - Sincronización diferencial por hash, descargas concurrentes atómicas, limpieza segura vía *lockfile*, preservación de archivos personales (`preserve_files`) y botón **Reparar**.
- **Compatibilidad universal con launchers:** Detección automática (con override manual) para **Launcher Oficial** (`launcher_profiles.json`), **Prism Launcher / MultiMC**, **TLauncher** y **carpetas genéricas**, más selector nativo de carpetas (`rfd`).
- **Auto-actualización del instalador:** Comprueba una fuente de releases confiable e independiente del servidor (`update.json`), valida SHA-256 y reemplaza el binario tras confirmación explícita del usuario en Windows y Linux.
- **UI nativa con identidad ShulkerSync:** Interfaz oscura moderna inspirada en la estética del End/Shulker Box, con paleta, tipografía y componentes centralizados en `theme.rs` (manteniendo facilidad *white-label* si un tercero recompila el proyecto).

### Fuera del alcance del MVP
- No autentica cuentas ni lanza Minecraft.
- No incluye auto-ajuste de RAM, ping al servidor, envío de crash reports ni soporte de otros modloaders (reservados para la sección 7).

---

## 2. Contratos de Datos

### 2.1 Manifiesto del servidor (`manifest.json`)
URL por defecto configurable en build-time (`option_env!("SHULKERSYNC_MANIFEST_URL")`) con fallback en `src/config.rs` y posibilidad de override desde la UI.

```json
{
  "schema_version": 1,
  "server": {
    "name": "Nombre del Servidor",
    "slug": "nombre-del-servidor"
  },
  "minecraft": {
    "version": "1.21.1",
    "required_java": 21,
    "neoforge_version": "21.1.268"
  },
  "preserve_files": [
    "options.txt",
    "servers.dat",
    "config/voicechat/voicechat-client.properties"
  ],
  "files": [
    {
      "path": "mods/lithium-neoforge-0.15.4+mc1.21.1.jar",
      "url": "[https://cdn.modrinth.com/data/.../lithium.jar](https://cdn.modrinth.com/data/.../lithium.jar)",
      "hash": "abc123...",
      "hash_format": "sha512",
      "size": 540123,
      "side": "both",
      "category": "required"
    },
    {
      "path": "mods/sodium-neoforge.jar",
      "url": "[https://cdn.modrinth.com/data/.../sodium.jar](https://cdn.modrinth.com/data/.../sodium.jar)",
      "hash": "def456...",
      "hash_format": "sha512",
      "size": 910200,
      "side": "client",
      "category": "client_mod"
    },
    {
      "path": "resourcepacks/recommended-pack.zip",
      "url": "[https://static.ejemplo.com/resourcepacks/recommended-pack.zip](https://static.ejemplo.com/resourcepacks/recommended-pack.zip)",
      "hash": "789abc...",
      "hash_format": "sha256",
      "size": 2048000,
      "side": "client",
      "category": "client_visuals"
    },
    {
      "path": "config/recommended-client.toml",
      "url": "[https://static.ejemplo.com/config/recommended-client.toml](https://static.ejemplo.com/config/recommended-client.toml)",
      "hash": "456def...",
      "hash_format": "sha256",
      "size": 1024,
      "side": "client",
      "category": "client_config"
    }
  ]
}
```
*Notas del contrato:*
- `side`: `"both" | "client" | "server"` (opcional, default `"both"`). Toda entrada con `side == "server"` se descarta siempre.
- `category`: `"required" | "client_mod" | "client_visuals" | "client_config"` (opcional, default `"required"`).
  - `"required"`: se sincroniza siempre.
  - `"client_mod"`, `"client_visuals"`, `"client_config"`: recomendados controlados por checkboxes en la UI (activos por defecto).

### 2.2 Manifiesto de actualización del instalador (`update.json`)
URL fija y confiable inyectada en build-time (`option_env!("SHULKERSYNC_UPDATE_URL")`, con fallback en `src/config.rs`). Nunca puede ser sobrescrita por `manifest.json` por seguridad.

```json
{
  "schema_version": 1,
  "latest_version": "0.2.0",
  "notes": "Mejoras de compatibilidad con TLauncher y descargas más rápidas.",
  "downloads": {
    "windows": {
      "url": "[https://github.com/usuario/shulkersync/releases/download/v0.2.0/shulkersync-windows-x86_64.exe](https://github.com/usuario/shulkersync/releases/download/v0.2.0/shulkersync-windows-x86_64.exe)",
      "sha256": "..."
    },
    "linux": {
      "url": "[https://github.com/usuario/shulkersync/releases/download/v0.2.0/shulkersync-linux-x86_64](https://github.com/usuario/shulkersync/releases/download/v0.2.0/shulkersync-linux-x86_64)",
      "sha256": "..."
    }
  }
}
```

### 2.3 Lockfile local (`<game_dir>/.shulkersync.lock.json`)
```json
{
  "schema_version": 1,
  "server_slug": "nombre-del-servidor",
  "minecraft_version": "1.21.1",
  "neoforge_version": "21.1.268",
  "enabled_categories": ["client_mod", "client_visuals", "client_config"],
  "files": {
    "mods/lithium-neoforge-0.15.4+mc1.21.1.jar": {
      "hash": "abc123...",
      "hash_format": "sha512",
      "size": 540123,
      "mtime_secs": 1734700000
    }
  }
}
```

---

## 3. Arquitectura y Estructura del Repositorio

La lógica asíncrona (**Tokio**) DEBE estar estrictamente desacoplada del bucle de renderizado síncrono (**`eframe`/`egui`**), comunicándose únicamente por canales `tokio::sync::mpsc`.

```text
shulkersync/
├── Cargo.toml
├── SPEC.md
├── assets/                     # Fuentes .ttf e ícono Shulker embebidos con include_bytes!
├── .github/workflows/
│   └── release.yml             # Compilación en windows-latest y ubuntu-22.04 + update.json
└── src/
    ├── main.rs                 # Entrypoint, windows_subsystem, runtime Tokio y puente de canales
    ├── config.rs               # Constantes ShulkerSync, UPDATE_URL, caché y preferencias locales
    ├── manifest.rs             # Descarga, validación, sanitización de rutas y filtrado por side
    ├── java.rs                 # Detección de versión Java y bootstrap portable (Adoptium Temurin)
    ├── neoforge.rs             # Descarga Maven e instalación headless de NeoForge
    ├── launcher.rs             # Detección de launcher y edición segura de JSONs
    ├── sync.rs                 # Lockfile, cálculo de diff, borrado seguro y descarga atómica
    ├── updater.rs              # Chequeo SemVer contra update.json, SHA-256 y self-replace
    └── ui/
        ├── mod.rs              # Estado UI, consumo de WorkerEvent y layout principal
        └── theme.rs            # Identidad visual ShulkerSync (paleta End/Purpur, tipografía, widgets)
```

---

## 4. Stack Tecnológico y Restricciones

- **GUI:** `eframe` + `egui` usando backend `glow` (OpenGL). En Linux habilitar `x11` y `wayland`. Usar `egui_extras` (`image`) + `image` (`png`, `webp`). Prohibido usar WebView / Tauri.
- **Diálogos, Sistema y Updates:** `rfd` (en Linux usar feature `xdg-portal` sin `gtk3`), `directories`, `self-replace`, `semver`, `anyhow`, `thiserror`.
- **Async y Red:** `tokio` (`rt-multi-thread`, `fs`, `sync`, `process`, `macros`), `reqwest` exclusivamente con `rustls-tls` (sin OpenSSL del sistema, `json`, `stream`), `futures` (`buffer_unordered`).
- **Datos y Criptografía:** `serde`, `serde_json`, `sha2` (SHA-256 y SHA-512), `hex`.
- **Compresión (JRE portable):** `zip` (Windows) y `flate2` + `tar` (Linux).
- **Optimización Release (`Cargo.toml`):**
  - `lto = true`, `codegen-units = 1`, `opt-level = "s"`, `strip = true`.
  - En `src/main.rs`: `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`.

---

## 5. Especificación por Módulo

### 5.1 `manifest.rs`
- Reutilizar un único `reqwest::Client`.
- Validar `schema_version == 1`, `hash_format` (`"sha256"` o `"sha512"`) y `server.slug` (`[a-z0-9-_]`).
- Descartar automáticamente todas las entradas con `side == "server"`.
- Normalizar separadores (`\` → `/`) y rechazar estrictamente cualquier `path` con traversal (`..`), rutas absolutas o prefijos de disco.

### 5.2 `launcher.rs`
Orden estricto de detección automática sobre la ruta elegida por el usuario (con override manual en UI):

1. **`PrismInstance`** — si existe `mmc-pack.json` o `instance.cfg`:
   - `game_dir`: `<ruta>/minecraft` o `<ruta>/.minecraft` (si no existe ninguno, crear `minecraft/`).
   - No ejecutar el `.jar` de NeoForge.
   - Actualizar/insertar `net.neoforged` y `net.minecraft` en `mmc-pack.json`.
2. **`TLauncher`** — si existe `TlauncherProfiles.json` (evaluar ANTES de `launcher_profiles.json`):
   - Ejecutar instalador de NeoForge contra `mc_dir`.
   - Si existe `<mc_dir>/versions/neoforge-<ver>`, sugerirla como `game_dir`.
   - Si `game_dir == mc_dir` y hay `.jar` no trackeados en `mods/`, emitir `WorkerEvent::Warning` recomendando activar *"Versión en carpeta separada"* en TLauncher.
3. **`Standard`** — si existe `launcher_profiles.json`:
   - Ejecutar instalador de NeoForge contra `mc_dir`.
   - Aislar archivos en `game_dir = <mc_dir>/instances/<server.slug>`.
   - Insertar/actualizar perfil `<server.slug>` en `launcher_profiles.json` con `"lastVersionId": "neoforge-<ver>"` y `"gameDir"` apuntando a `game_dir`.
4. **`Generic`** — cualquier otra carpeta:
   - Sincronizar archivos directo en esa ruta, con opción para instalar también NeoForge en el `.minecraft` por defecto del SO.

**Reglas obligatorias al editar JSONs de launchers:**
- Parsear SIEMPRE como `serde_json::Value` y mutar solo las claves necesarias.
- Crear copia `<archivo>.bak` antes de escribir y guardar de forma atómica (`.tmp` + `rename`).

### 5.3 `java.rs` y `neoforge.rs`
- **`java.rs`:**
  - Buscar `java` en `PATH`, ejecutar `java -version` (`stderr`) y validar `major >= required_java`.
  - Si falta o es inferior, descargar JRE portable desde Adoptium Temurin (`https://api.adoptium.net/v3/binary/latest/{major}/ga/{os}/{arch}/jre/hotspot/normal/eclipse`) en la carpeta de caché (`directories::ProjectDirs`).
  - Al descomprimir, buscar `bin/java` (o `bin/java.exe`) dinámicamente dentro del directorio extraído sin asumir un nombre fijo de subcarpeta.
- **`neoforge.rs`:**
  - Omitir si `LauncherMode::PrismInstance` o si el lockfile ya registra la misma `neoforge_version` (salvo `force_repair == true`).
  - **Pre-condición NeoForge:** Si `<mc_dir>/launcher_profiles.json` no existe, crear un `{"profiles":{}}` mínimo antes de invocar el instalador.
  - Descargar `https://maven.neoforged.net/releases/net/neoforged/neoforge/{ver}/neoforge-{ver}-installer.jar`.
  - Ejecutar `java -jar <installer> --install-client <mc_dir>` enviando `stdout`/`stderr` a eventos de log.
  - En Windows aplicar `creation_flags(0x08000000)` (`CREATE_NO_WINDOW`) en todos los subprocesos.

### 5.4 `sync.rs`
- **Resolución de archivos objetivo:** Incluir siempre `category == "required"` más los archivos cuya categoría opcional (`client_mod`, `client_visuals`, `client_config`) esté activada por el usuario.
- **Cálculo de Diff:**
  - **Eliminar:** Archivos presentes en el lockfile previo que ya no estén en los archivos objetivo (incluyendo recomendados desactivados por el usuario) y NO figuren en `preserve_files`. Nunca borrar archivos ajenos no trackeados.
  - **Preservar:** Si un archivo figura en `preserve_files` y ya existe en disco, omitirlo siempre.
  - **Caché de hashes:** Si el archivo existe, coincide su hash en el lockfile y coincide `(size, mtime_secs)`, saltear re-hasheo. En `force_repair == true`, ignorar caché y verificar hashes reales.
- **Descarga concurrente y atómica:** Pool de 8 descargas (`buffer_unordered(8)`). Escribir stream a `<destino>.part` calculando el hash (SHA-256 o SHA-512) en vuelo. Renombrar con `tokio::fs::rename` únicamente si el hash coincide. Reintentar hasta 3 veces con backoff exponencial.
- Guardar `.shulkersync.lock.json` de forma atómica al finalizar sin errores.

### 5.5 `updater.rs`
- Al iniciar la aplicación, consultar `SHULKERSYNC_UPDATE_URL` (si está configurada) en segundo plano sin bloquear la UI. Si falla por red, loguear advertencia y continuar normalmente.
- Comparar `latest_version` contra `env!("CARGO_PKG_VERSION")` mediante `semver::Version`.
- Si existe una versión más nueva para el SO actual (`windows` o `linux`), emitir `WorkerEvent::UpdateAvailable` — **nunca auto-reemplazar en silencio**.
- Al confirmar el usuario (`UiCommand::ApplySelfUpdate`):
  1. Descargar el binario a un archivo temporal en la carpeta de caché emitiendo progreso.
  2. Verificar que su SHA-256 coincida exactamente con el declarado en `update.json` (abortar y borrar el temporal si no coincide).
  3. Ejecutar `self_replace::self_replace(&tmp_bin)`.
  4. Relanzar `std::env::current_exe()` y terminar limpiamente el proceso actual.

### 5.6 `ui/` — Diseño e Identidad Visual ShulkerSync
- Canales `UiCommand` (`CheckRemote`, `Sync { path, mode, enabled_categories, repair }`, `ApplySelfUpdate`, `SetManifestUrl(String)`) y `WorkerEvent` (`Status`, `Progress(f32)`, `Log(String)`, `Warning(String)`, `UpdateAvailable(UpdateInfo)`, `PackSummary`, `Done`, `Error(String)`).
- El worker DEBE llamar a `egui_ctx.request_repaint()` tras cada evento.

**Sistema visual (`src/ui/theme.rs` — Paleta End & Shulker):**
- **Fondo principal (End Void):** `#111018`
- **Superficie / Tarjetas (Purpur Dark):** `#1B1826`
- **Bordes / Separadores (Shulker Shell):** `#2E2842`
- **Acento primario (Shulker Violet):** `#9B6BFF` (hover `#B18CFF`, activo `#7C4DFF`)
- **Texto principal (End Pearl):** `#EDE9F8` | **Texto secundario (Purpur Mist):** `#9A92B2`
- **Estados semánticos:** Sincronizado `#34D399` (Ender Emerald), Advertencia `#FBBF24` (Chorus Amber), Error `#F87171` (Dragon Rose).
- **Geometría:** Tarjetas con bordes redondeados (`8.0–10.0 px`), botones con buen padding vertical y espaciado respirable (evitar el aspecto por defecto gris/compacto de `egui`).
- **Emblema Shulker:** Dibujar un ícono vectorial minimalista en `egui::Painter` (cubo Shulker geométrico violeta con costura central y tapa que refleja sutilmente el estado: cerrada en reposo, entreabierta con núcleo brillante durante sincronización, check esmeralda al finalizar) o cargar un PNG embebido desde `assets/` con fallback vectorial.

**Layout y microcopy (`src/ui/mod.rs`):**
1. **Banner superior condicional** si hay actualización de ShulkerSync (versión actual → nueva, notas breves y botón explícito **"Actualizar ShulkerSync"**).
2. **Header:** Emblema Shulker + nombre del servidor + píldora con versión (`MC 1.21.1 · NeoForge 21.1.268`) y subtítulo de estado claro con toque sutil (ej. *"Tu Shulker está lista para jugar"*, *"Desempacando 12 archivos..."*, *"3 cambios pendientes"*).
3. **Tarjeta de destino:** Ruta autodetectada + botón `rfd` (*Cambiar carpeta*) + chip del modo de launcher detectado (editable).
4. **Tarjeta de recomendados del cliente** (solo muestra las categorías presentes en el manifiesto): checkboxes claros para *Mods recomendados*, *Resourcepacks recomendados* y *Configuraciones recomendadas*.
5. **Zona de acción:** Botón primario violeta (*Instalar* / *Actualizar*), botón secundario (*Reparar*), barra de progreso fluida con tinte violeta Shulker y sección colapsable inferior con logs técnicos + campo de URL del manifiesto.

---

## 6. Plan de Fases y Criterios de Aceptación (MVP v0.1)

| Fase | Entregables | Criterio de Aceptación (DoD) |
| :--- | :--- | :--- |
| **Fase 1** | `Cargo.toml`, estructura de módulos, `config.rs`, `manifest.rs` | `cargo test` valida deserialización de `manifest.json`, filtrado `side == "server"`, categorización (`required` vs `client_*`), sanitización de `server.slug` y rechazo de path traversal. |
| **Fase 2** | `launcher.rs`, `sync.rs` | `cargo test` con `tempfile` valida orden de detección de launchers, backups `.bak`, edición `Value` de JSONs, `preserve_files`, activación/desactivación de recomendados, borrado solo de trackeados y descarga atómica con verificación de hash. |
| **Fase 3** | `java.rs`, `neoforge.rs` | Tests unitarios de parseo `java -version` (OpenJDK 17/21), búsqueda dinámica de `bin/java`, creación de `launcher_profiles.json` mínimo si falta y `CREATE_NO_WINDOW` bajo `#[cfg(windows)]`. `cargo check` limpio. |
| **Fase 4** | `main.rs`, `ui/theme.rs`, `ui/mod.rs` | La ventana compila y abre sin bloquearse; identidad visual ShulkerSync (paleta End/Purpur + emblema vectorial); canales con `request_repaint()`; banner de update condicional, checkboxes de recomendados, selector `rfd` (`xdg-portal`), override de URL, progreso y logs colapsables operativos. |
| **Fase 5** | `updater.rs`, `.github/workflows/release.yml` | Tests unitarios de comparación SemVer, selección de asset por SO y validación/rechazo por SHA-256; workflow de GitHub Actions que compila `shulkersync` en `windows-latest` y `ubuntu-22.04`, calcula hashes SHA-256 y genera `update.json` en cada tag `v*`. |

---

## 7. Roadmap / Posteriores Iteraciones (NO implementar en el MVP)

### Iteración 2 — Diferenciales frente a mods in-game (como AutoModpack)
1. **Auto-ajuste de RAM y flags JVM (`sysinfo`):** Detectar RAM física, calcular asignación segura con slider en UI y escribir `javaArgs` / `instance.cfg` / `tlauncher-2.0.properties` (opcional, sin tocar el launcher si el usuario lo desactiva).
2. **Estado en vivo del servidor (`ping.rs`):** Ping TCP nativo (Minecraft Server List Ping) mostrando estado online, jugadores conectados y latencia en el header.
3. **Diagnóstico en 1 clic (`diagnostics.rs`):** Detección básica de conflictos y subida automática del último crash report o `latest.log` a `mclo.gs`.
4. **Pre-carga de `servers.dat` (NBT):** Inyectar dirección y nombre del servidor automáticamente al principio de la lista de servidores.

### Iteración 3 — Ecosistema Universal
5. **Más Modloaders:** Abstracción `ModloaderInstaller` para sumar soporte a **Fabric**, **Forge** y **Vanilla**.
6. **Grupos opcionales granulares (`optional_groups`):** Perfiles configurables por hardware (ej. *FPS/Gama baja*, *Shaders/Gama alta*).
7. **CLI compañera para admins (`shulkersync-gen`):** Segundo crate en Cargo workspace para generar `manifest.json` desde `.mrpack`, Packwiz o carpetas locales.
8. **Empaquetado extendido:** macOS, `.AppImage` en Linux y `flake.nix`.
