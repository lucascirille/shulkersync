# ShulkerSync

Instalador y sincronizador nativo y multiplataforma de modpacks de Minecraft construido en **Rust** + **`egui`/`eframe`**.

Empaqueta y despliega el entorno exacto de tu servidor (Java, NeoForge, mods, configuraciones, resourcepacks y entrada en `servers.dat`) dentro de cualquier launcher, sin romper ni mezclar otras instalaciones del jugador.

## Características principales

- **Agnóstico al servidor:** consume un único `manifest.json` remoto por HTTP/HTTPS (configurable en build-time vía `SHULKERSYNC_MANIFEST_URL` o en tiempo de ejecución vía `--manifest-url <URL>`).
- **Detección inteligente multi-launcher:** soporta **Launcher Oficial**, **Prism Launcher / MultiMC**, **TLauncher** y **Carpeta Genérica**, priorizando el launcher realmente activo y permitiendo resolver conflictos en un único selector.
- **Bootstrap automático de Java y Modloaders:** verifica Java en el sistema o descarga un JRE portable de Adoptium Temurin en caché, e instala **NeoForge**, **Fabric**, **Forge** o **Vanilla** según lo que indique `manifest.json` (y configura `mmc-pack.json` en Prism).
- **Ajuste opcional de RAM:** detecta la RAM física del equipo y sugiere mínima/máxima recomendadas con sliders ajustables (o permite desactivarlo para que ShulkerSync no toque la memoria configurada en tu launcher).
- **Estado en vivo y diagnóstico en 1 clic:** muestra en el encabezado si el servidor está online, jugadores conectados y latencia (ping TCP cada 30 s), y permite subir el último crash report o `latest.log` a `mclo.gs` con un clic copiando el enlace al portapapeles.
- **Sincronización diferencial segura:** descargas concurrentes atómicas (`.part` + verificación SHA-256/SHA-512), preservación de configuraciones personales (`preserve_files`), borrado exclusivo de archivos trackeados vía `.shulkersync.lock.json` y botón **Reparar**.
- **Extras opcionales granulares y perfiles rápidos:** desplegables para **Mods recomendados** y **Mejoras visuales recomendadas** con descripción corta por ítem, presets escalables opcionales (ej. *Más FPS* / *Más realismo*) y auto-activación de resourcepacks en `options.txt` + pre-carga de `servers.dat`.
- **Auto-actualización verificada:** chequeo SemVer contra `update.json` (con soporte de versiones mínimas obligatorias) y validación SHA-256 antes de reemplazar el binario.

---

## Descarga e instalación para jugadores

Descargá el ejecutable correspondiente a tu sistema operativo desde la sección [**Releases**](https://github.com/lucascirille/shulkersync/releases/latest):

### Windows (`shulkersync-windows-x86_64.exe`)
1. Descargá `shulkersync-windows-x86_64.exe` y abrilo con doble clic.
2. Si aparece **Windows SmartScreen** (*"Windows protegió su PC"* — normal en binarios gratuitos sin certificado comercial), hacé clic en **Más información → Ejecutar de todas formas**.
3. Si usás el **Launcher Oficial**, cerralo antes de pulsar **Instalar** para que no sobrescriba el perfil al cerrarse.

### Linux (`shulkersync-linux-x86_64` o `shulkersync-linux-x86_64.AppImage`)
```bash
chmod +x shulkersync-linux-x86_64
./shulkersync-linux-x86_64
# o usando el AppImage (con ícono y lanzador de escritorio incluidos):
chmod +x shulkersync-linux-x86_64.AppImage
./shulkersync-linux-x86_64.AppImage
```

### NixOS / Nix Flakes
```bash
nix run github:lucascirille/shulkersync
```
*(Cuando ShulkerSync se ejecuta desde `/nix/store`, el auto-updater en sitio se deshabilita automáticamente para que actualices de forma declarativa mediante tu flake).*

### macOS (`shulkersync-macos-aarch64` / `shulkersync-macos-x86_64`)
1. Descargá el binario correspondiente a tu Mac (`aarch64` para Apple Silicon M1/M2/M3/M4, `x86_64` para Intel).
2. Como el binario no está notarizado con cuenta paga de Apple, quitá el atributo de cuarentena y dale permisos de ejecución:
   ```bash
   xattr -dr com.apple.quarantine shulkersync-macos-*
   chmod +x shulkersync-macos-*
   ./shulkersync-macos-*
   ```

---

## Uso con otros servidores (CLI / build-time)

- **Override rápido por CLI:**
  ```bash
  shulkersync --manifest-url https://tu-servidor.com/manifest.json
  ```
- **Compilación personalizada (white-label):**
  ```bash
  SHULKERSYNC_MANIFEST_URL="https://tu-servidor.com/manifest.json" \
  SHULKERSYNC_UPDATE_URL="https://tu-repo/releases/latest/download/update.json" \
  cargo build --release
  ```

Consultá [SPEC.md](./SPEC.md) para el contrato completo de `manifest.json`, `update.json` y `.shulkersync.lock.json`.

---

## Desarrollo local

```bash
cargo check
cargo test --locked
cargo clippy --all-targets -- -D warnings
```

En NixOS, usá `nix develop` (desde `flake.nix`) para disponer de `rustc`, `cargo`, `openjdk21_headless` y todas las librerías gráficas/D-Bus (`libGL`, `wayland`, `libx11`, `dbus.lib`).
