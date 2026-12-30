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

/// Flags G1GC base para Java <= 17 en el Launcher Oficial (sin `-Xms` ni `-Xmx`).
pub const STANDARD_G1GC_TAIL_ARGS: &str = "-XX:+UnlockExperimentalVMOptions -XX:+UseG1GC -XX:G1NewSizePercent=20 -XX:G1ReservePercent=20 -XX:MaxGCPauseMillis=50 -XX:G1HeapRegionSize=32M";

/// Flags Generational ZGC recomendados para Java 21+ con Distant Horizons en CPUs de >= 4 hilos.
pub const JAVA21_ZGC_TAIL_ARGS: &str = "-XX:+UseZGC -XX:+ZGenerational";

/// Versión mínima de Java a partir de la cual se permite activar Generational ZGC.
pub const GENERATIONAL_ZGC_MIN_JAVA: u32 = 21;

/// Cantidad mínima de hilos lógicos de CPU para activar Generational ZGC.
/// En procesadores de <= 2 hilos (ej. Celeron N4020), G1GC rinde mejor porque no compite por los 2 núcleos.
pub const ZGC_MIN_CPU_THREADS: usize = 4;

/// Detecta la cantidad de hilos lógicos del CPU actual (fallback conservador: 4).
#[must_use]
pub fn detect_cpu_threads() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4)
}

/// Determina si conviene activar Generational ZGC en el cliente:
/// solo con Java 21+, Distant Horizons instalado y CPU de al menos 4 hilos lógicos.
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

/// Identifica flags de Garbage Collector que deben reemplazarse al activar Generational ZGC
/// para evitar combinaciones incompatibles que impidan iniciar la JVM.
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
            | "-XX:+UnlockExperimentalVMOptions"
    ) || token.starts_with("-XX:G1")
        || token.starts_with("-XX:MaxGCPauseMillis=")
        || token.starts_with("-XX:InitiatingHeapOccupancyPercent=")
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
        "-XX:+UseZGC" | "-XX:-UseZGC" | "-XX:+ZGenerational" | "-XX:-ZGenerational"
    )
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
/// - `use_generational_zgc = true`: activa **Generational ZGC** (`-XX:+UseZGC -XX:+ZGenerational`),
///   limpiando flags G1GC previos/conflictivos y preservando flags personalizados (`-D...`, etc.).
/// - `use_generational_zgc = false`: usa **G1GC liviano** (ideal para CPUs <= 2 hilos o sin DH),
///   revirtiendo flags ZGC previos si el jugador venía de perfil `Ultra`.
#[must_use]
pub fn apply_java_args_with_gc(
    existing: Option<&str>,
    ram: Option<RamAllocation>,
    use_generational_zgc: bool,
) -> Option<String> {
    let existing_tokens: Vec<&str> = existing
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.split_whitespace().collect())
        .unwrap_or_default();

    if !use_generational_zgc {
        let had_zgc = existing_tokens.iter().any(|tok| is_zgc_flag(tok));
        if ram.is_none() && !had_zgc {
            return None;
        }
        if !had_zgc {
            return ram.map(|r| apply_ram_to_java_args(existing, r));
        }
        // Revertir ZGC -> G1GC liviano preservando -Xms/-Xmx y flags personalizados (-D...)
        let mut result: Vec<String> = Vec::new();
        match ram {
            Some(r) => {
                result.push(format!("-Xms{}", format_jvm_arg_size(r.min_mb)));
                result.push(format!("-Xmx{}", format_jvm_arg_size(r.max_mb)));
            }
            None => {
                let mut has_xmx = false;
                for &tok in &existing_tokens {
                    if tok.starts_with("-Xms") || tok.starts_with("-Xmx") {
                        if tok.starts_with("-Xmx") {
                            has_xmx = true;
                        }
                        result.push(tok.to_string());
                    }
                }
                if !has_xmx {
                    result.push("-Xmx2G".to_string());
                }
            }
        }
        for &tok in &existing_tokens {
            if tok.starts_with("-Xms") || tok.starts_with("-Xmx") || is_conflicting_gc_flag(tok) {
                continue;
            }
            result.push(tok.to_string());
        }
        result.extend(STANDARD_G1GC_TAIL_ARGS.split_whitespace().map(str::to_string));
        return Some(result.join(" "));
    }

    let mut result: Vec<String> = Vec::new();
    match ram {
        Some(r) => {
            result.push(format!("-Xms{}", format_jvm_arg_size(r.min_mb)));
            result.push(format!("-Xmx{}", format_jvm_arg_size(r.max_mb)));
        }
        None => {
            let mut has_xmx = false;
            for &tok in &existing_tokens {
                if tok.starts_with("-Xms") || tok.starts_with("-Xmx") {
                    if tok.starts_with("-Xmx") {
                        has_xmx = true;
                    }
                    result.push(tok.to_string());
                }
            }
            if !has_xmx {
                result.push("-Xmx2G".to_string());
            }
        }
    }

    for &tok in &existing_tokens {
        if tok.starts_with("-Xms") || tok.starts_with("-Xmx") || is_conflicting_gc_flag(tok) {
            continue;
        }
        result.push(tok.to_string());
    }

    result.extend(JAVA21_ZGC_TAIL_ARGS.split_whitespace().map(str::to_string));
    Some(result.join(" "))
}

/// Construye `JvmArgs` para una instancia de Prism Launcher / MultiMC según versión de Java.
#[must_use]
pub fn apply_prism_jvm_args(existing: Option<&str>, required_java: u32) -> Option<String> {
    apply_prism_jvm_args_with_gc(existing, required_java >= GENERATIONAL_ZGC_MIN_JAVA)
}

/// Construye `JvmArgs` para una instancia de Prism Launcher / MultiMC según política de GC:
/// - `use_generational_zgc = true`: garantiza `-XX:+UseZGC -XX:+ZGenerational`, limpiando flags GC conflictivos.
/// - `use_generational_zgc = false`: si había flags ZGC previos, los limpia (devolviendo `Some(cleaned)`)
///   para revertir a los defaults G1GC del launcher; si no había ZGC, devuelve `None` (no toca el archivo).
#[must_use]
pub fn apply_prism_jvm_args_with_gc(
    existing: Option<&str>,
    use_generational_zgc: bool,
) -> Option<String> {
    let tokens: Vec<&str> = existing
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.split_whitespace().collect())
        .unwrap_or_default();

    if !use_generational_zgc {
        if !tokens.iter().any(|tok| is_zgc_flag(tok)) {
            return None;
        }
        let cleaned: Vec<&str> = tokens
            .into_iter()
            .filter(|tok| !is_zgc_flag(tok))
            .collect();
        return Some(cleaned.join(" "));
    }

    let mut result: Vec<String> = tokens
        .into_iter()
        .filter(|tok| !is_conflicting_gc_flag(tok))
        .map(str::to_string)
        .collect();

    result.extend(JAVA21_ZGC_TAIL_ARGS.split_whitespace().map(str::to_string));
    Some(result.join(" "))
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
            Some("-Xms4G -Xmx6G -XX:+UseZGC -XX:+ZGenerational")
        );

        // Migración desde G1GC previo preservando flags -D personalizados
        let migrated = apply_java_args_for_java(
            Some("-Xms2G -Xmx4G -XX:+UnlockExperimentalVMOptions -XX:+UseG1GC -XX:G1NewSizePercent=20 -XX:MaxGCPauseMillis=50 -Dfoo=bar"),
            Some(RamAllocation::new(4096, 8192)),
            21,
        );
        assert_eq!(
            migrated.as_deref(),
            Some("-Xms4G -Xmx8G -Dfoo=bar -XX:+UseZGC -XX:+ZGenerational")
        );

        // Sin gestionar RAM (ram = None), preserva -Xmx del usuario y agrega Generational ZGC
        let keep_ram = apply_java_args_for_java(Some("-Xmx6G -Dlang=es"), None, 21);
        assert_eq!(
            keep_ram.as_deref(),
            Some("-Xmx6G -Dlang=es -XX:+UseZGC -XX:+ZGenerational")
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
            Some("-XX:+UseZGC -XX:+ZGenerational")
        );
        assert_eq!(
            apply_prism_jvm_args(
                Some("-XX:+UseG1GC -XX:G1HeapRegionSize=32M -Duser.language=es"),
                21
            )
            .as_deref(),
            Some("-Duser.language=es -XX:+UseZGC -XX:+ZGenerational")
        );
        // Idempotencia si ya tenía ZGC
        assert_eq!(
            apply_prism_jvm_args(Some("-XX:+UseZGC -XX:+ZGenerational -Dfoo=1"), 21).as_deref(),
            Some("-Dfoo=1 -XX:+UseZGC -XX:+ZGenerational")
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

        // Revertir Standard Launcher de ZGC a G1GC preservando flags personalizados
        let reverted_std = apply_java_args_with_gc(
            Some("-Xms2G -Xmx4G -Dlang=es -XX:+UseZGC -XX:+ZGenerational"),
            Some(RamAllocation::new(2048, 4096)),
            false,
        )
        .unwrap_or_default();
        assert!(reverted_std.starts_with("-Xms2G -Xmx4G -Dlang=es "));
        assert!(reverted_std.contains("-XX:+UseG1GC"));
        assert!(!reverted_std.contains("ZGC"));

        // Revertir Prism de ZGC a vacío o flags custom
        assert_eq!(
            apply_prism_jvm_args_with_gc(Some("-XX:+UseZGC -XX:+ZGenerational"), false).as_deref(),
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
}
