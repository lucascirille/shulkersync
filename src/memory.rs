//! Detección de RAM física del sistema (vía `sysinfo`) y cálculo seguro de memoria recomendada
//! (`-Xms` / `-Xmx`) para launchers de Minecraft con mods.
//!
//! Mantiene la lógica de rangos y transformación de `javaArgs` como funciones puras para poder
//! testearlas de forma determinista sin depender de la RAM del host de pruebas.

use serde::{Deserialize, Serialize};
use sysinfo::{MemoryRefreshKind, RefreshKind, System};

/// Paso de ajuste de memoria en los sliders de la interfaz (512 MiB).
pub const RAM_STEP_MB: u32 = 512;
/// Mínimo absoluto seleccionable para `-Xms` (1 GiB).
pub const MIN_SELECTABLE_RAM_MB: u32 = 1024;
/// Mínimo absoluto seleccionable para `-Xmx` en Minecraft con mods (2 GiB).
pub const MIN_MAX_RAM_MB: u32 = 2048;
/// Techo práctico de asignación para Minecraft con G1GC (16 GiB).
pub const MAX_SELECTABLE_RAM_MB: u32 = 16_384;
/// Margen reservado para el sistema operativo al calcular el tope del slider.
const OS_HEADROOM_MB: u64 = 2048;

/// Flags G1GC base heredados para compatibilidad con Java <= 17 sin override de perfil.
pub const STANDARD_G1GC_TAIL_ARGS: &str = "-XX:+UnlockExperimentalVMOptions -XX:+UseG1GC -XX:G1NewSizePercent=20 -XX:G1ReservePercent=20 -XX:MaxGCPauseMillis=50 -XX:G1HeapRegionSize=32M";

/// Flags G1GC optimizados para Minecraft con mods en equipos con `-Xmx <= 4 GB` (regiones de 8M).
/// Inicia recolección concurrente temprano (`IHOP=15`) para evitar que la RAM quede clavada al 100%.
pub const G1GC_OPTIMIZED_LOW_RAM_TAIL_ARGS: &str = "-XX:+UseG1GC -XX:+ParallelRefProcEnabled -XX:MaxGCPauseMillis=50 -XX:+UnlockExperimentalVMOptions -XX:G1NewSizePercent=30 -XX:G1MaxNewSizePercent=40 -XX:G1HeapRegionSize=8M -XX:G1ReservePercent=20 -XX:InitiatingHeapOccupancyPercent=15 -XX:G1MixedGCCountTarget=4 -XX:+UseStringDeduplication";

/// Flags G1GC optimizados para Minecraft con mods en equipos con `-Xmx > 4 GB` (regiones de 16M).
/// Inicia recolección concurrente temprano (`IHOP=15`) y deduplica strings para reducir presión de memoria.
pub const G1GC_OPTIMIZED_HIGH_RAM_TAIL_ARGS: &str = "-XX:+UseG1GC -XX:+ParallelRefProcEnabled -XX:MaxGCPauseMillis=50 -XX:+UnlockExperimentalVMOptions -XX:G1NewSizePercent=30 -XX:G1MaxNewSizePercent=40 -XX:G1HeapRegionSize=16M -XX:G1ReservePercent=20 -XX:InitiatingHeapOccupancyPercent=15 -XX:G1MixedGCCountTarget=4 -XX:+UseStringDeduplication";

/// Flags Generational ZGC recomendados para Java 21+ con Distant Horizons en CPUs de >= 4 hilos y >= 6 GB RAM.
/// Incluye `-XX:+ZUncommit -XX:ZUncommitDelay=30` para devolver memoria inactiva al SO en vez de quedar al 100%.
pub const JAVA21_ZGC_TAIL_ARGS: &str = "-XX:+UseZGC -XX:+ZGenerational -XX:+ZUncommit -XX:ZUncommitDelay=30 -XX:+UseStringDeduplication";

/// Versión mínima de Java a partir de la cual se permite activar Generational ZGC.
pub const GENERATIONAL_ZGC_MIN_JAVA: u32 = 21;

/// Cantidad mínima de hilos lógicos de CPU para activar Generational ZGC automáticamente.
/// En procesadores de <= 2 hilos (ej. Celeron N4020), G1GC rinde mejor porque no compite por los 2 núcleos.
pub const ZGC_MIN_CPU_THREADS: usize = 4;

/// RAM máxima mínima (`-Xmx` en MiB) para elegir Generational ZGC automáticamente (6 GiB).
/// Por debajo de 6 GB, G1GC evita stalls de asignación de ZGC en modpacks grandes.
pub const ZGC_MIN_RAM_MB: u32 = 6144;

/// Preset de argumentos del motor Java configurable por el usuario.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JvmArgsPreset {
    /// Selección automática según hardware (hilos de CPU, RAM asignada), versión de Java y Distant Horizons.
    #[default]
    Auto,
    /// G1GC optimizado para Minecraft con recolección progresiva (`IHOP=15`) para evitar que la RAM quede al 100%.
    G1Gc,
    /// Generational ZGC (Java 21+) con `ZUncommit` para pausas mínimas de GC.
    GenerationalZgc,
    /// Argumentos personalizados editados directamente por el usuario.
    Custom,
}

impl JvmArgsPreset {
    pub const ALL: [Self; 4] = [
        Self::Auto,
        Self::G1Gc,
        Self::GenerationalZgc,
        Self::Custom,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Automático",
            Self::G1Gc => "G1GC optimizado",
            Self::GenerationalZgc => "Generational ZGC",
            Self::Custom => "Personalizado",
        }
    }

    #[must_use]
    pub const fn short_badge(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::G1Gc => "G1GC",
            Self::GenerationalZgc => "ZGC",
            Self::Custom => "Personalizado",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Auto => {
                "Elige el mejor recolector de memoria según tu CPU, RAM asignada y si usás Distant Horizons."
            }
            Self::G1Gc => {
                "Libera RAM de forma continua (IHOP=15) para evitar picos al 100% y tirones. Ideal si ZGC te retiene memoria."
            }
            Self::GenerationalZgc => {
                "Pausas mínimas con ZUncommit para devolver memoria sin usar (requiere Java 21+; ideal con ≥ 6 GB y ≥ 4 hilos)."
            }
            Self::Custom => {
                "Escribí o pegá tus propios flags de Java. Se conservarán exactamente como los definas."
            }
        }
    }
}

/// Preferencia de argumentos JVM elegida por el usuario (enviada al worker al sincronizar).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JvmArgsConfig {
    pub preset: JvmArgsPreset,
    pub custom_args: Option<String>,
}

/// Resultado resuelto de los argumentos JVM que se escribirán en el launcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedJvmArgs {
    /// Preset efectivo aplicado (`G1Gc`, `GenerationalZgc` o `Custom`; nunca `Auto`).
    pub effective_preset: JvmArgsPreset,
    /// Cadena normalizada en una sola línea (sin saltos de línea).
    pub tail_args: String,
    /// Si es `true` (`Custom`), reemplaza por completo los flags existentes en vez de fusionar por GC.
    pub replace_all: bool,
    /// Explicación breve en español para la UI y el registro de sincronización.
    pub summary: String,
}

/// Detecta la cantidad de hilos lógicos del CPU actual (fallback conservador: 4).
#[must_use]
pub fn detect_cpu_threads() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4)
}

/// Devuelve los flags G1GC optimizados ajustando `G1HeapRegionSize` según la RAM máxima asignada.
#[must_use]
pub const fn g1gc_tail_for_ram(max_ram_mb: u32) -> &'static str {
    if max_ram_mb <= 4096 {
        G1GC_OPTIMIZED_LOW_RAM_TAIL_ARGS
    } else {
        G1GC_OPTIMIZED_HIGH_RAM_TAIL_ARGS
    }
}

/// Determina si conviene activar Generational ZGC en el cliente (compatibilidad histórica sin filtro de RAM).
#[must_use]
pub const fn should_use_generational_zgc(
    required_java: u32,
    cpu_threads: usize,
    has_distant_horizons: bool,
) -> bool {
    required_java >= GENERATIONAL_ZGC_MIN_JAVA
        && has_distant_horizons
        && cpu_threads >= ZGC_MIN_CPU_THREADS
}

/// Determina si el modo `Auto` debe elegir Generational ZGC considerando Java, CPU, RAM y Distant Horizons.
#[must_use]
pub const fn should_auto_use_generational_zgc(
    required_java: u32,
    cpu_threads: usize,
    max_ram_mb: u32,
    has_distant_horizons: bool,
) -> bool {
    should_use_generational_zgc(required_java, cpu_threads, has_distant_horizons)
        && max_ram_mb >= ZGC_MIN_RAM_MB
}

/// Normaliza una cadena de argumentos JVM a una sola línea separada por espacios simples.
#[must_use]
pub fn normalize_jvm_args_line(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Calcula los argumentos JVM recomendados automáticamente para el hardware y perfil del cliente.
#[must_use]
pub fn recommended_jvm_args(
    required_java: u32,
    cpu_threads: usize,
    max_ram_mb: u32,
    has_distant_horizons: bool,
) -> ResolvedJvmArgs {
    if should_auto_use_generational_zgc(
        required_java,
        cpu_threads,
        max_ram_mb,
        has_distant_horizons,
    ) {
        ResolvedJvmArgs {
            effective_preset: JvmArgsPreset::GenerationalZgc,
            tail_args: JAVA21_ZGC_TAIL_ARGS.to_string(),
            replace_all: false,
            summary: format!(
                "Generational ZGC ({cpu_threads} hilos · {} máx. · Distant Horizons)",
                format_gb_label(max_ram_mb)
            ),
        }
    } else {
        let reason = if required_java < GENERATIONAL_ZGC_MIN_JAVA {
            format!("Java {required_java}")
        } else if !has_distant_horizons {
            "sin Distant Horizons".to_string()
        } else if cpu_threads < ZGC_MIN_CPU_THREADS {
            format!("CPU de {cpu_threads} hilos")
        } else {
            format!("{} máx. < 6 GB", format_gb_label(max_ram_mb))
        };
        ResolvedJvmArgs {
            effective_preset: JvmArgsPreset::G1Gc,
            tail_args: g1gc_tail_for_ram(max_ram_mb).to_string(),
            replace_all: false,
            summary: format!(
                "G1GC optimizado ({cpu_threads} hilos · {} máx. · {reason})",
                format_gb_label(max_ram_mb)
            ),
        }
    }
}

/// Resuelve los argumentos JVM efectivos a partir de la preferencia del usuario y del hardware detectado.
#[must_use]
pub fn resolve_jvm_args(
    config: &JvmArgsConfig,
    required_java: u32,
    cpu_threads: usize,
    max_ram_mb: u32,
    has_distant_horizons: bool,
) -> ResolvedJvmArgs {
    match config.preset {
        JvmArgsPreset::Auto => {
            recommended_jvm_args(required_java, cpu_threads, max_ram_mb, has_distant_horizons)
        }
        JvmArgsPreset::G1Gc => ResolvedJvmArgs {
            effective_preset: JvmArgsPreset::G1Gc,
            tail_args: g1gc_tail_for_ram(max_ram_mb).to_string(),
            replace_all: false,
            summary: format!(
                "G1GC optimizado (elegido manualmente · regiones {})",
                if max_ram_mb <= 4096 { "8M" } else { "16M" }
            ),
        },
        JvmArgsPreset::GenerationalZgc => {
            if required_java >= GENERATIONAL_ZGC_MIN_JAVA {
                ResolvedJvmArgs {
                    effective_preset: JvmArgsPreset::GenerationalZgc,
                    tail_args: JAVA21_ZGC_TAIL_ARGS.to_string(),
                    replace_all: false,
                    summary: "Generational ZGC con ZUncommit (elegido manualmente)".to_string(),
                }
            } else {
                ResolvedJvmArgs {
                    effective_preset: JvmArgsPreset::G1Gc,
                    tail_args: g1gc_tail_for_ram(max_ram_mb).to_string(),
                    replace_all: false,
                    summary: format!(
                        "G1GC optimizado (ZGC requiere Java 21+; el servidor usa Java {required_java})"
                    ),
                }
            }
        }
        JvmArgsPreset::Custom => {
            let normalized = config
                .custom_args
                .as_deref()
                .map(normalize_jvm_args_line)
                .unwrap_or_default();
            ResolvedJvmArgs {
                effective_preset: JvmArgsPreset::Custom,
                tail_args: normalized,
                replace_all: true,
                summary: "Argumentos personalizados".to_string(),
            }
        }
    }
}

/// Asignación de memoria JVM en MiB (`min_mb` = `-Xms`, `max_mb` = `-Xmx`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RamAllocation {
    pub min_mb: u32,
    pub max_mb: u32,
}

impl RamAllocation {
    #[must_use]
    pub const fn new(min_mb: u32, max_mb: u32) -> Self {
        Self { min_mb, max_mb }
    }

    /// Ajusta `min_mb` y `max_mb` a múltiplos de 512 MiB y los acota al rango seguro `[min, max_allowed_mb]`.
    #[must_use]
    pub fn normalized(self, max_allowed_mb: u32) -> Self {
        let upper = snap_to_step(max_allowed_mb).max(MIN_MAX_RAM_MB);
        let max_mb = snap_to_step(self.max_mb).clamp(MIN_MAX_RAM_MB, upper);
        let min_mb = snap_to_step(self.min_mb).clamp(MIN_SELECTABLE_RAM_MB, max_mb);
        Self { min_mb, max_mb }
    }
}

/// Información de RAM del equipo junto con la asignación recomendada y el límite seguro de slider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemMemoryInfo {
    /// Memoria física total reportada por el SO en MiB (`0` si no pudo determinarse).
    pub total_mb: u64,
    /// Asignación recomendada para modpacks NeoForge dejando margen al SO.
    pub recommended: RamAllocation,
    /// Tope máximo seguro del slider en MiB (siempre deja al menos 2 GiB libres al SO).
    pub max_safe_mb: u32,
}

impl SystemMemoryInfo {
    /// Consulta únicamente la RAM física del sistema (sin escanear procesos, discos ni CPU).
    #[must_use]
    pub fn detect() -> Self {
        let refresh = RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram());
        let total_mb = System::new_with_specifics(refresh)
            .map_or(0, |sys| sys.total_memory() / (1024 * 1024));
        Self::from_total_mb(total_mb)
    }

    /// Calcula la recomendación y límites seguros a partir de `total_mb` (determinista y testeable).
    #[must_use]
    pub fn from_total_mb(total_mb: u64) -> Self {
        // Si el SO no reporta RAM, asumimos un equipo conservador de 8 GiB.
        let effective_total = if total_mb == 0 { 8192 } else { total_mb };

        let recommended = match effective_total {
            0..=4096 => RamAllocation::new(1024, 2048),
            4097..=6144 => RamAllocation::new(2048, 3072),
            6145..=10_240 => RamAllocation::new(2048, 4096),
            10_241..=14_336 => RamAllocation::new(3072, 5120),
            14_337..=24_576 => RamAllocation::new(4096, 6144),
            _ => RamAllocation::new(4096, 8192),
        };

        let raw_safe = effective_total
            .saturating_sub(OS_HEADROOM_MB)
            .min(u64::from(MAX_SELECTABLE_RAM_MB)) as u32;
        let floored_safe = (raw_safe / RAM_STEP_MB) * RAM_STEP_MB;
        let max_safe_mb = floored_safe.clamp(recommended.max_mb, MAX_SELECTABLE_RAM_MB);

        Self {
            total_mb,
            recommended,
            max_safe_mb,
        }
    }

    /// Etiqueta legible del total detectado (ej. `"16 GB"` o `"7.8 GB"`).
    #[must_use]
    pub fn total_label(&self) -> String {
        if self.total_mb == 0 {
            return "desconocida".to_string();
        }
        let gb = self.total_mb as f64 / 1024.0;
        let rounded = gb.round();
        if (gb - rounded).abs() < 0.15 {
            format!("{} GB", rounded as u64)
        } else {
            format!("{gb:.1} GB")
        }
    }
}

/// Formatea MiB para flags JVM (`-Xms`/`-Xmx`): usa `G` si es múltiplo exacto de 1024, si no `M`.
#[must_use]
pub fn format_jvm_arg_size(mb: u32) -> String {
    if mb.is_multiple_of(1024) {
        format!("{}G", mb / 1024)
    } else {
        format!("{mb}M")
    }
}

/// Formatea MiB para mostrar en la interfaz (ej. `"4 GB"`, `"5.5 GB"`).
#[must_use]
pub fn format_gb_label(mb: u32) -> String {
    if mb.is_multiple_of(1024) {
        format!("{} GB", mb / 1024)
    } else {
        format!("{:.1} GB", f64::from(mb) / 1024.0)
    }
}

/// Identifica flags de Garbage Collector que deben reemplazarse al cambiar de preset de GC
/// para evitar combinaciones incompatibles o duplicadas que impidan iniciar la JVM.
#[must_use]
fn is_conflicting_gc_flag(token: &str) -> bool {
    matches!(
        token,
        "-XX:+UseG1GC"
            | "-XX:-UseG1GC"
            | "-XX:+UseSerialGC"
            | "-XX:+UseParallelGC"
            | "-XX:+UseConcMarkSweepGC"
            | "-XX:+UseShenandoahGC"
            | "-XX:+UseZGC"
            | "-XX:-UseZGC"
            | "-XX:+ZGenerational"
            | "-XX:-ZGenerational"
            | "-XX:+ZUncommit"
            | "-XX:-ZUncommit"
            | "-XX:+ParallelRefProcEnabled"
            | "-XX:-ParallelRefProcEnabled"
            | "-XX:+UseStringDeduplication"
            | "-XX:-UseStringDeduplication"
            | "-XX:+UnlockExperimentalVMOptions"
    ) || token.starts_with("-XX:G1")
        || token.starts_with("-XX:MaxGCPauseMillis=")
        || token.starts_with("-XX:InitiatingHeapOccupancyPercent=")
        || token.starts_with("-XX:ZUncommitDelay=")
}

/// Actualiza o inserta `-Xms` y `-Xmx` en una cadena `javaArgs` del Launcher Oficial,
/// preservando cualquier otro flag personalizado del usuario.
#[must_use]
pub fn apply_ram_to_java_args(existing: Option<&str>, ram: RamAllocation) -> String {
    let min_flag = format!("-Xms{}", format_jvm_arg_size(ram.min_mb));
    let max_flag = format!("-Xmx{}", format_jvm_arg_size(ram.max_mb));

    let tail: Vec<&str> = match existing.map(str::trim).filter(|s| !s.is_empty()) {
        Some(args) => args
            .split_whitespace()
            .filter(|tok| !tok.starts_with("-Xms") && !tok.starts_with("-Xmx"))
            .collect(),
        None => STANDARD_G1GC_TAIL_ARGS.split_whitespace().collect(),
    };

    if tail.is_empty() {
        format!("{min_flag} {max_flag}")
    } else {
        format!("{min_flag} {max_flag} {}", tail.join(" "))
    }
}

/// Identifica flags específicos de ZGC (para poder revertir limpiamente a G1GC cuando se cambia
/// a perfil `Más FPS` o en CPUs de <= 2 hilos).
#[must_use]
fn is_zgc_flag(token: &str) -> bool {
    matches!(
        token,
        "-XX:+UseZGC"
            | "-XX:-UseZGC"
            | "-XX:+ZGenerational"
            | "-XX:-ZGenerational"
            | "-XX:+ZUncommit"
            | "-XX:-ZUncommit"
    ) || token.starts_with("-XX:ZUncommitDelay=")
}

/// Tokeniza una cadena de argumentos JVM existente limpiando comillas envolventes de INI/Qt
/// y separando flags `-XX:` concatenados por error (auto-reparación de perfiles Prism afectados por v0.2.7).
#[must_use]
fn tokenize_existing_jvm_args(raw: Option<&str>) -> Vec<String> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);

    let mut out = Vec::new();
    for raw_tok in unquoted.split_whitespace() {
        let tok = raw_tok.trim_matches('"');
        if tok.is_empty() {
            continue;
        }
        // Auto-reparación: si dos flags `-XX:` quedaron pegados (ej. `-XX:+UseStringDeduplication-XX:+UseG1GC`),
        // separarlos para que el filtro de GC conflictivos los limpie por completo.
        if tok.starts_with("-XX:") && tok[4..].contains("-XX:") {
            let mut rest = tok;
            while let Some(next_pos) = rest[4..].find("-XX:").map(|i| i + 4) {
                let piece = &rest[..next_pos];
                if !piece.is_empty() {
                    out.push(piece.to_string());
                }
                rest = &rest[next_pos..];
            }
            if !rest.is_empty() {
                out.push(rest.to_string());
            }
        } else {
            out.push(tok.to_string());
        }
    }
    out
}

/// Construye `javaArgs` para el Launcher Oficial con control independiente de RAM y argumentos JVM:
/// - `jvm_args = None`: no modifica los flags de GC/JVM del usuario (solo actualiza `-Xms`/`-Xmx` si `ram` es `Some`).
/// - `jvm_args = Some((tail, false))` (preset `Auto` / `G1Gc` / `GenerationalZgc`): preserva flags personalizados
///   del usuario (`-D...`, etc.), limpia flags de GC conflictivos y aplica `tail`.
/// - `jvm_args = Some((tail, true))` (preset `Custom`): escribe exactamente los flags personalizados de `tail`,
///   combinándolos con `-Xms`/`-Xmx` gestionados si `ram` es `Some`.
#[must_use]
pub fn apply_java_args_with_tail(
    existing: Option<&str>,
    ram: Option<RamAllocation>,
    jvm_args: Option<(&str, bool)>,
) -> Option<String> {
    let Some((tail_raw, replace_all)) = jvm_args else {
        return ram.map(|r| apply_ram_to_java_args(existing, r));
    };

    let existing_tokens = tokenize_existing_jvm_args(existing);
    let tail_tokens: Vec<&str> = tail_raw.split_whitespace().collect();

    let mut result: Vec<String> = Vec::new();
    match ram {
        Some(r) => {
            result.push(format!("-Xms{}", format_jvm_arg_size(r.min_mb)));
            result.push(format!("-Xmx{}", format_jvm_arg_size(r.max_mb)));
        }
        None => {
            let tail_has_heap = replace_all
                && tail_tokens
                    .iter()
                    .any(|tok| tok.starts_with("-Xms") || tok.starts_with("-Xmx"));
            if !tail_has_heap {
                let mut has_xmx = false;
                for tok in &existing_tokens {
                    if tok.starts_with("-Xms") || tok.starts_with("-Xmx") {
                        if tok.starts_with("-Xmx") {
                            has_xmx = true;
                        }
                        result.push(tok.clone());
                    }
                }
                if !has_xmx {
                    result.push("-Xmx2G".to_string());
                }
            }
        }
    }

    if replace_all {
        for &tok in &tail_tokens {
            if ram.is_some() && (tok.starts_with("-Xms") || tok.starts_with("-Xmx")) {
                continue;
            }
            result.push(tok.to_string());
        }
    } else {
        for tok in &existing_tokens {
            if tok.starts_with("-Xms") || tok.starts_with("-Xmx") || is_conflicting_gc_flag(tok) {
                continue;
            }
            result.push(tok.clone());
        }
        for &tok in &tail_tokens {
            if tok.starts_with("-Xms") || tok.starts_with("-Xmx") {
                continue;
            }
            result.push(tok.to_string());
        }
    }

    Some(result.join(" "))
}

/// Construye `JvmArgs` para Prism Launcher / MultiMC con control explícito de argumentos JVM:
/// - `jvm_args = None`: devuelve `None` (no toca `OverrideJavaArgs` ni `JvmArgs`).
/// - `jvm_args = Some((tail, false))` (presets): preserva flags no-GC (`-D...`), limpia GC previo y agrega `tail`.
/// - `jvm_args = Some((tail, true))` (`Custom`): escribe `tail` directamente (filtrando `-Xms`/`-Xmx` solo si
///   `strip_heap_flags` es `true`, porque Prism los gestiona en `MinMemAlloc`/`MaxMemAlloc`).
#[must_use]
pub fn apply_prism_jvm_args_with_tail(
    existing: Option<&str>,
    jvm_args: Option<(&str, bool)>,
    strip_heap_flags: bool,
) -> Option<String> {
    let (tail_raw, replace_all) = jvm_args?;
    let tail_tokens: Vec<&str> = tail_raw
        .split_whitespace()
        .filter(|tok| !(strip_heap_flags && (tok.starts_with("-Xms") || tok.starts_with("-Xmx"))))
        .collect();

    if replace_all {
        return Some(tail_tokens.join(" "));
    }

    let existing_tokens = tokenize_existing_jvm_args(existing);

    let mut result: Vec<String> = existing_tokens
        .into_iter()
        .filter(|tok| !is_conflicting_gc_flag(tok))
        .collect();
    result.extend(tail_tokens.into_iter().map(str::to_string));
    Some(result.join(" "))
}

/// Construye `javaArgs` para el Launcher Oficial considerando la versión requerida de Java
/// (compatibilidad hacia atrás: activa ZGC para Java 21+ si no se especifica política explícita).
#[must_use]
pub fn apply_java_args_for_java(
    existing: Option<&str>,
    ram: Option<RamAllocation>,
    required_java: u32,
) -> Option<String> {
    apply_java_args_with_gc(
        existing,
        ram,
        required_java >= GENERATIONAL_ZGC_MIN_JAVA,
    )
}

/// Construye `javaArgs` para el Launcher Oficial según política explícita de Garbage Collector:
/// - `use_generational_zgc = true`: activa **Generational ZGC**,
///   limpiando flags G1GC previos/conflictivos y preservando flags personalizados (`-D...`, etc.).
/// - `use_generational_zgc = false`: usa **G1GC liviano** (ideal para CPUs <= 2 hilos o sin DH),
///   revirtiendo flags ZGC previos si el jugador venía de perfil `Ultra`.
#[must_use]
pub fn apply_java_args_with_gc(
    existing: Option<&str>,
    ram: Option<RamAllocation>,
    use_generational_zgc: bool,
) -> Option<String> {
    if use_generational_zgc {
        return apply_java_args_with_tail(existing, ram, Some((JAVA21_ZGC_TAIL_ARGS, false)));
    }

    let existing_tokens: Vec<&str> = existing
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.split_whitespace().collect())
        .unwrap_or_default();
    let had_zgc = existing_tokens.iter().any(|tok| is_zgc_flag(tok));
    if ram.is_none() && !had_zgc {
        return None;
    }
    if !had_zgc {
        return ram.map(|r| apply_ram_to_java_args(existing, r));
    }

    apply_java_args_with_tail(existing, ram, Some((STANDARD_G1GC_TAIL_ARGS, false)))
}

/// Construye `JvmArgs` para una instancia de Prism Launcher / MultiMC según versión de Java.
#[must_use]
pub fn apply_prism_jvm_args(existing: Option<&str>, required_java: u32) -> Option<String> {
    apply_prism_jvm_args_with_gc(existing, required_java >= GENERATIONAL_ZGC_MIN_JAVA)
}

/// Construye `JvmArgs` para una instancia de Prism Launcher / MultiMC según política de GC:
/// - `use_generational_zgc = true`: garantiza Generational ZGC, limpiando flags GC conflictivos.
/// - `use_generational_zgc = false`: si había flags ZGC previos, los limpia (devolviendo `Some(cleaned)`)
///   para revertir a los defaults G1GC del launcher; si no había ZGC, devuelve `None` (no toca el archivo).
#[must_use]
pub fn apply_prism_jvm_args_with_gc(
    existing: Option<&str>,
    use_generational_zgc: bool,
) -> Option<String> {
    if use_generational_zgc {
        return apply_prism_jvm_args_with_tail(existing, Some((JAVA21_ZGC_TAIL_ARGS, false)), true);
    }

    let tokens: Vec<&str> = existing
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.split_whitespace().collect())
        .unwrap_or_default();

    if !tokens.iter().any(|tok| is_zgc_flag(tok)) {
        return None;
    }
    let cleaned: Vec<&str> = tokens
        .into_iter()
        .filter(|tok| !is_zgc_flag(tok))
        .collect();
    Some(cleaned.join(" "))
}

const fn snap_to_step(mb: u32) -> u32 {
    ((mb + RAM_STEP_MB / 2) / RAM_STEP_MB) * RAM_STEP_MB
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_recommended_tiers_for_common_ram_sizes() {
        let ram_4g = SystemMemoryInfo::from_total_mb(4096);
        assert_eq!(ram_4g.recommended, RamAllocation::new(1024, 2048));
        assert_eq!(ram_4g.max_safe_mb, 2048);

        let ram_8g = SystemMemoryInfo::from_total_mb(8192);
        assert_eq!(ram_8g.recommended, RamAllocation::new(2048, 4096));
        assert_eq!(ram_8g.max_safe_mb, 6144);

        let ram_12g = SystemMemoryInfo::from_total_mb(12_288);
        assert_eq!(ram_12g.recommended, RamAllocation::new(3072, 5120));
        assert_eq!(ram_12g.max_safe_mb, 10_240);

        let ram_16g = SystemMemoryInfo::from_total_mb(16_384);
        assert_eq!(ram_16g.recommended, RamAllocation::new(4096, 6144));
        assert_eq!(ram_16g.max_safe_mb, 14_336);

        let ram_32g = SystemMemoryInfo::from_total_mb(32_768);
        assert_eq!(ram_32g.recommended, RamAllocation::new(4096, 8192));
        assert_eq!(ram_32g.max_safe_mb, MAX_SELECTABLE_RAM_MB);

        // Fallback conservador cuando el SO reporta 0
        let unknown = SystemMemoryInfo::from_total_mb(0);
        assert_eq!(unknown.recommended, RamAllocation::new(2048, 4096));
        assert_eq!(unknown.total_label(), "desconocida");
    }

    #[test]
    fn normalizes_and_clamps_ram_allocation() {
        let alloc = RamAllocation::new(7000, 6000).normalized(10_240);
        assert_eq!(alloc, RamAllocation::new(6144, 6144));

        let low = RamAllocation::new(256, 512).normalized(8192);
        assert_eq!(low, RamAllocation::new(1024, 2048));
    }

    #[test]
    fn applies_ram_to_java_args_preserving_custom_flags() {
        let fresh = apply_ram_to_java_args(None, RamAllocation::new(4096, 6144));
        assert!(fresh.starts_with("-Xms4G -Xmx6G "));
        assert!(fresh.contains("-XX:+UseG1GC"));

        let half_gb = apply_ram_to_java_args(
            Some("-Xmx2G -XX:+UseZGC -Dfoo=bar -Xms1G"),
            RamAllocation::new(2560, 5120),
        );
        assert_eq!(half_gb, "-Xms2560M -Xmx5G -XX:+UseZGC -Dfoo=bar");
    }

    #[test]
    fn formats_labels_cleanly() {
        assert_eq!(format_gb_label(4096), "4 GB");
        assert_eq!(format_gb_label(5632), "5.5 GB");
        assert_eq!(format_jvm_arg_size(6144), "6G");
        assert_eq!(format_jvm_arg_size(2560), "2560M");
    }

    #[test]
    fn optimizes_java21_standard_args_with_generational_zgc_and_strips_g1() {
        // Perfil nuevo con RAM en Java 21 -> Generational ZGC sin G1GC
        let fresh = apply_java_args_for_java(None, Some(RamAllocation::new(4096, 6144)), 21);
        assert_eq!(
            fresh.as_deref(),
            Some(format!("-Xms4G -Xmx6G {JAVA21_ZGC_TAIL_ARGS}").as_str())
        );

        // Migración desde G1GC previo preservando flags -D personalizados
        let migrated = apply_java_args_for_java(
            Some("-Xms2G -Xmx4G -XX:+UnlockExperimentalVMOptions -XX:+UseG1GC -XX:G1NewSizePercent=20 -XX:MaxGCPauseMillis=50 -Dfoo=bar"),
            Some(RamAllocation::new(4096, 8192)),
            21,
        );
        assert_eq!(
            migrated.as_deref(),
            Some(format!("-Xms4G -Xmx8G -Dfoo=bar {JAVA21_ZGC_TAIL_ARGS}").as_str())
        );

        // Sin gestionar RAM (ram = None), preserva -Xmx del usuario y agrega Generational ZGC
        let keep_ram = apply_java_args_for_java(Some("-Xmx6G -Dlang=es"), None, 21);
        assert_eq!(
            keep_ram.as_deref(),
            Some(format!("-Xmx6G -Dlang=es {JAVA21_ZGC_TAIL_ARGS}").as_str())
        );

        // Java 17 conserva comportamiento G1GC y no toca nada si ram = None
        assert_eq!(apply_java_args_for_java(Some("-Xmx6G"), None, 17), None);
        let java17 = apply_java_args_for_java(None, Some(RamAllocation::new(2048, 4096)), 17)
            .unwrap_or_default();
        assert!(java17.contains("-XX:+UseG1GC"));
        assert!(!java17.contains("ZGC"));
    }

    #[test]
    fn builds_prism_jvm_args_for_java21_preserving_custom_flags() {
        assert_eq!(apply_prism_jvm_args(None, 17), None);
        assert_eq!(
            apply_prism_jvm_args(None, 21).as_deref(),
            Some(JAVA21_ZGC_TAIL_ARGS)
        );
        assert_eq!(
            apply_prism_jvm_args(
                Some("-XX:+UseG1GC -XX:G1HeapRegionSize=32M -Duser.language=es"),
                21
            )
            .as_deref(),
            Some(format!("-Duser.language=es {JAVA21_ZGC_TAIL_ARGS}").as_str())
        );
        // Idempotencia si ya tenía ZGC
        assert_eq!(
            apply_prism_jvm_args(Some(&format!("{JAVA21_ZGC_TAIL_ARGS} -Dfoo=1")), 21).as_deref(),
            Some(format!("-Dfoo=1 {JAVA21_ZGC_TAIL_ARGS}").as_str())
        );
    }

    #[test]
    fn selects_gc_policy_by_cpu_threads_and_distant_horizons_and_reverts_cleanly() {
        // Celeron N4020 (2 hilos): siempre G1GC incluso con Java 21 y DH
        assert!(!should_use_generational_zgc(21, 2, true));
        // CPU >= 4 hilos sin Distant Horizons (perfil Más FPS / Más realismo): G1GC liviano
        assert!(!should_use_generational_zgc(21, 8, false));
        // CPU >= 4 hilos con Distant Horizons y Java 21: Generational ZGC
        assert!(should_use_generational_zgc(21, 4, true));
        assert!(should_use_generational_zgc(21, 8, true));
        // Java 17: nunca ZGenerational
        assert!(!should_use_generational_zgc(17, 8, true));

        // Auto también exige >= 6 GB RAM para ZGC (evita stalls en 4 GB)
        assert!(!should_auto_use_generational_zgc(21, 8, 4096, true));
        assert!(should_auto_use_generational_zgc(21, 8, 6144, true));

        // Revertir Standard Launcher de ZGC a G1GC preservando flags personalizados
        let reverted_std = apply_java_args_with_gc(
            Some("-Xms2G -Xmx4G -Dlang=es -XX:+UseZGC -XX:+ZGenerational -XX:+ZUncommit -XX:ZUncommitDelay=30"),
            Some(RamAllocation::new(2048, 4096)),
            false,
        )
        .unwrap_or_default();
        assert!(reverted_std.starts_with("-Xms2G -Xmx4G -Dlang=es "));
        assert!(reverted_std.contains("-XX:+UseG1GC"));
        assert!(!reverted_std.contains("ZGC"));
        assert!(!reverted_std.contains("ZUncommit"));

        // Revertir Prism de ZGC a vacío o flags custom
        assert_eq!(
            apply_prism_jvm_args_with_gc(
                Some("-XX:+UseZGC -XX:+ZGenerational -XX:+ZUncommit -XX:ZUncommitDelay=30"),
                false
            )
            .as_deref(),
            Some("")
        );
        assert_eq!(
            apply_prism_jvm_args_with_gc(
                Some("-Dfoo=bar -XX:+UseZGC -XX:+ZGenerational"),
                false
            )
            .as_deref(),
            Some("-Dfoo=bar")
        );
        assert_eq!(apply_prism_jvm_args_with_gc(Some("-Dfoo=bar"), false), None);
    }

    #[test]
    fn resolves_hardware_adaptive_presets_and_user_custom_overrides() {
        // 8 hilos + 8 GB + DH + Java 21 -> Auto elige ZGC con ZUncommit
        let auto_zgc = resolve_jvm_args(&JvmArgsConfig::default(), 21, 8, 8192, true);
        assert_eq!(auto_zgc.effective_preset, JvmArgsPreset::GenerationalZgc);
        assert_eq!(auto_zgc.tail_args, JAVA21_ZGC_TAIL_ARGS);
        assert!(!auto_zgc.replace_all);

        // 8 hilos + 4 GB + DH + Java 21 -> Auto elige G1GC optimizado con regiones 8M
        let auto_low_ram = resolve_jvm_args(&JvmArgsConfig::default(), 21, 8, 4096, true);
        assert_eq!(auto_low_ram.effective_preset, JvmArgsPreset::G1Gc);
        assert!(auto_low_ram.tail_args.contains("-XX:G1HeapRegionSize=8M"));
        assert!(auto_low_ram.tail_args.contains("-XX:InitiatingHeapOccupancyPercent=15"));

        // 8 hilos + 8 GB sin DH -> Auto elige G1GC optimizado con regiones 16M
        let auto_no_dh = resolve_jvm_args(&JvmArgsConfig::default(), 21, 8, 8192, false);
        assert_eq!(auto_no_dh.effective_preset, JvmArgsPreset::G1Gc);
        assert!(auto_no_dh.tail_args.contains("-XX:G1HeapRegionSize=16M"));

        // Override manual a G1GC aun con 8 GB + DH (caso del usuario que prefiere G1GC sobre ZGC)
        let manual_g1 = resolve_jvm_args(
            &JvmArgsConfig {
                preset: JvmArgsPreset::G1Gc,
                custom_args: None,
            },
            21,
            16,
            8192,
            true,
        );
        assert_eq!(manual_g1.effective_preset, JvmArgsPreset::G1Gc);
        assert!(manual_g1.tail_args.contains("-XX:G1HeapRegionSize=16M"));

        // Override manual a ZGC en Java 17 cae de forma segura a G1GC
        let zgc_java17 = resolve_jvm_args(
            &JvmArgsConfig {
                preset: JvmArgsPreset::GenerationalZgc,
                custom_args: None,
            },
            17,
            8,
            8192,
            true,
        );
        assert_eq!(zgc_java17.effective_preset, JvmArgsPreset::G1Gc);

        // Personalizado normaliza saltos de línea y espacios
        let custom = resolve_jvm_args(
            &JvmArgsConfig {
                preset: JvmArgsPreset::Custom,
                custom_args: Some("  -XX:+UseShenandoahGC\n\t-Dfoo=bar  ".to_string()),
            },
            21,
            8,
            8192,
            true,
        );
        assert_eq!(custom.effective_preset, JvmArgsPreset::Custom);
        assert_eq!(custom.tail_args, "-XX:+UseShenandoahGC -Dfoo=bar");
        assert!(custom.replace_all);
    }

    #[test]
    fn applies_tail_for_disabled_preset_and_custom_modes_without_duplicating_heap() {
        // jvm_args = None + ram = None -> no toca nada
        assert_eq!(apply_java_args_with_tail(Some("-Xmx6G -XX:+UseParallelGC"), None, None), None);
        assert_eq!(apply_prism_jvm_args_with_tail(Some("-XX:+UseParallelGC"), None, true), None);

        // jvm_args = None + ram = Some -> solo actualiza -Xms/-Xmx y respeta GC del usuario
        assert_eq!(
            apply_java_args_with_tail(
                Some("-Xmx4G -XX:+UseParallelGC -Dfoo=1"),
                Some(RamAllocation::new(4096, 8192)),
                None,
            )
            .as_deref(),
            Some("-Xms4G -Xmx8G -XX:+UseParallelGC -Dfoo=1")
        );

        // Custom con RAM gestionada filtra -Xms/-Xmx duplicados que el usuario haya pegado
        assert_eq!(
            apply_java_args_with_tail(
                Some("-Xms2G -Xmx4G -XX:+UseZGC"),
                Some(RamAllocation::new(4096, 8192)),
                Some(("-Xmx10G -XX:+UseShenandoahGC -Dcustom=1", true)),
            )
            .as_deref(),
            Some("-Xms4G -Xmx8G -XX:+UseShenandoahGC -Dcustom=1")
        );
        assert_eq!(
            apply_prism_jvm_args_with_tail(
                Some("-XX:+UseZGC"),
                Some(("-Xmx10G -XX:+UseShenandoahGC -Dcustom=1", true)),
                true,
            )
            .as_deref(),
            Some("-XX:+UseShenandoahGC -Dcustom=1")
        );

        // Custom con RAM NO gestionada respeta -Xms/-Xmx escritos por el usuario
        assert_eq!(
            apply_java_args_with_tail(
                Some("-Xmx4G -XX:+UseZGC"),
                None,
                Some(("-Xms3G -Xmx7G -XX:+UseG1GC", true)),
            )
            .as_deref(),
            Some("-Xms3G -Xmx7G -XX:+UseG1GC")
        );
    }
}
