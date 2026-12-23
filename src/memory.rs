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

/// Flags G1GC base para el Launcher Oficial (sin `-Xms` ni `-Xmx`, que se inyectan dinámicamente).
pub const STANDARD_G1GC_TAIL_ARGS: &str = "-XX:+UnlockExperimentalVMOptions -XX:+UseG1GC -XX:G1NewSizePercent=20 -XX:G1ReservePercent=20 -XX:MaxGCPauseMillis=50 -XX:G1HeapRegionSize=32M";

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
}
