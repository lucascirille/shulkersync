//! Interfaz gráfica síncrona en `egui`/`eframe` desacoplada del runtime Tokio.
//!
//! Sigue el patrón Command/Event ([`UiCommand`] / [`WorkerEvent`]) sobre canales `mpsc` para no
//! bloquear nunca el bucle de renderizado durante red, diálogos `rfd` o descargas.

pub mod theme;

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;

use egui::{
    Button, CentralPanel, ComboBox, CornerRadius, Frame, Margin, Panel, RichText, ScrollArea,
    Stroke, TextEdit, Ui, Vec2,
};
use tokio::sync::mpsc;

use crate::config::{APP_NAME, AppPaths, UserPreferences, save_preferences};
use crate::distant_horizons::has_distant_horizons_mod;
use crate::diagnostics::UploadedDiagnostic;
use crate::iris_properties::shader_pack_filename_from_path;
use crate::launcher::{
    DetectedLauncher, LauncherMode, default_minecraft_dir, detect_launcher_mode,
    discover_installed_launchers, is_prism_root_dir,
};
use crate::manifest::{
    FileCategory, ModloaderSpec, OptionalGroup, OptionalSelection, RecommendedKeybind,
};
use crate::memory::{
    GENERATIONAL_ZGC_MIN_JAVA, JvmArgsConfig, JvmArgsPreset, MIN_MAX_RAM_MB, MIN_SELECTABLE_RAM_MB,
    RAM_STEP_MB, RamAllocation, ResolvedJvmArgs, SystemMemoryInfo, detect_cpu_threads,
    format_gb_label, normalize_jvm_args_line, recommended_jvm_args, resolve_jvm_args,
};
use crate::options_txt::KeybindConflict;
use crate::ping::ServerStatus;
use crate::updater::is_self_update_managed_externally;
use crate::ui::theme::{
    CHORUS_AMBER, CONTROL_RADIUS, DRAGON_ROSE, END_PEARL, END_VOID, ENDER_EMERALD, EmblemState,
    MAX_CONTENT_WIDTH, PURPUR_ELEVATED, PURPUR_MIST, SHULKER_SHELL, SHULKER_VIOLET,
    SHULKER_VIOLET_HOVER, card_frame, draw_chevron, draw_creator_signature,
    draw_end_particles_background, draw_shulker_emblem, pill_badge, primary_button,
    secondary_button, show_banner, shulker_progress_bar, sticky_footer_frame,
};

const MAX_LOG_LINES: usize = 500;

/// Metadata for a newer version of ShulkerSync itself (populated by `updater.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub mandatory: bool,
    pub notes: String,
    pub download_url: String,
    pub sha256: String,
}

/// Display metadata for a single optional file shown inside a recommended category dropdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionalFileItem {
    pub path: String,
    pub display_name: String,
    pub description: String,
    pub category: FileCategory,
    pub kind_label: &'static str,
    pub size: u64,
    pub groups: Vec<String>,
}

/// Política solicitada por la UI para los controles recomendados pendientes durante una sincronización.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum KeybindsAction {
    /// Aplica las teclas pendientes seleccionadas (o todas si `selected_keys` es `None`) en
    /// `options.txt` y registra el conjunto completo pendiente en `.shulkersync.lock.json`.
    ApplyPending { selected_keys: Option<Vec<String>> },
    /// Conserva `options.txt` intacto y registra las teclas pendientes como vistas/descartadas en `.shulkersync.lock.json`.
    DismissPending,
    /// No modifica `options.txt` ni el historial de teclas.
    #[default]
    Skip,
}

/// Summary of the remote server manifest sent from the async worker to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackSummary {
    pub server_name: String,
    pub server_slug: String,
    pub minecraft_version: String,
    pub modloader: ModloaderSpec,
    pub required_java: u32,
    pub available_optional_categories: Vec<FileCategory>,
    pub optional_groups: Vec<OptionalGroup>,
    pub optional_files: Vec<OptionalFileItem>,
    pub recommended_keybinds: Vec<RecommendedKeybind>,
    pub recommended_keybind_conflicts: Vec<KeybindConflict>,
    pub pending_keybinds: Vec<RecommendedKeybind>,
    pub pending_keybind_conflicts: Vec<KeybindConflict>,
    pub pending_changes: Option<usize>,
    pub has_existing_install: bool,
}

/// Commands dispatched from the synchronous `egui` thread to the async Tokio worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    CheckRemote {
        target_dir: Option<PathBuf>,
        mode_override: Option<LauncherMode>,
        selection: OptionalSelection,
    },
    Sync {
        path: PathBuf,
        mode: LauncherMode,
        selection: OptionalSelection,
        ram_allocation: Option<RamAllocation>,
        jvm_args_config: Option<JvmArgsConfig>,
        keybinds_action: KeybindsAction,
        active_shader: Option<Option<String>>,
        repair: bool,
    },
    ApplyPendingKeybindsOnly {
        path: PathBuf,
        mode: LauncherMode,
        selected_keys: Vec<String>,
    },
    PreviewKeybindConflicts {
        path: PathBuf,
        mode: LauncherMode,
        selected_keys: Vec<String>,
    },
    ApplyAllRecommendedKeybinds {
        path: PathBuf,
        mode: LauncherMode,
        selected_keys: Vec<String>,
    },
    DismissPendingKeybinds {
        path: PathBuf,
        mode: LauncherMode,
    },
    RunDiagnostics {
        path: PathBuf,
        mode: LauncherMode,
    },
    ApplySelfUpdate,
}

/// Events pushed from the async Tokio worker to the synchronous `egui` thread.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkerEvent {
    Status(String),
    Progress(f32),
    Log(String),
    Warning(String),
    UpdateAvailable(UpdateInfo),
    PackSummary(PackSummary),
    ServerStatus(ServerStatus),
    DiagnosticUploaded(UploadedDiagnostic),
    DiagnosticError(String),
    KeybindConflictsPreview(Vec<KeybindConflict>),
    KeybindsApplied {
        applied: usize,
        unchanged: bool,
    },
    KeybindsError(String),
    Done {
        downloaded: usize,
        deleted: usize,
        preserved: usize,
        unchanged: usize,
    },
    Error(String),
}

/// Synchronous `eframe` application state strictly decoupled from Tokio I/O via `mpsc` channels.
pub struct ShulkerSyncApp {
    cmd_tx: mpsc::UnboundedSender<UiCommand>,
    event_rx: mpsc::UnboundedReceiver<WorkerEvent>,
    folder_tx: mpsc::UnboundedSender<Option<PathBuf>>,
    folder_rx: mpsc::UnboundedReceiver<Option<PathBuf>>,
    tokio_handle: tokio::runtime::Handle,
    paths: Option<AppPaths>,

    manifest_url_override: Option<String>,
    has_manifest_url: bool,
    detected_launchers: Vec<DetectedLauncher>,
    target_dir: Option<PathBuf>,
    target_dir_input: String,
    detected_mode: LauncherMode,
    mode_override: Option<LauncherMode>,
    optional_selection: OptionalSelection,
    active_shader_pack: Option<String>,
    expanded_categories: HashSet<FileCategory>,
    excluded_keybinds: HashSet<String>,
    expanded_keybinds: bool,
    confirm_apply_keybinds: Option<Vec<KeybindConflict>>,
    previewing_keybind_conflicts: bool,
    keybinds_notice: Option<(String, String)>,
    keybinds_error: Option<String>,
    system_memory: SystemMemoryInfo,
    cpu_threads: usize,
    manage_launcher_ram: bool,
    selected_ram: RamAllocation,
    manage_launcher_jvm_args: bool,
    jvm_args_preset: JvmArgsPreset,
    custom_jvm_args: String,

    pack_summary: Option<PackSummary>,
    server_status: Option<ServerStatus>,
    update_available: Option<UpdateInfo>,
    self_update_externally_managed: bool,
    diagnostics_busy: bool,
    diagnostic_result: Option<UploadedDiagnostic>,
    diagnostic_error: Option<String>,
    diagnostic_copied: bool,
    pending_copy_url: Option<String>,

    status_text: String,
    progress: f32,
    is_busy: bool,
    is_synced: bool,
    last_sync_was_update: bool,
    last_sync_was_repair: bool,
    sync_completed_notice: Option<(String, String)>,
    folder_dialog_open: bool,

    warnings: Vec<String>,
    last_error: Option<String>,
    logs: VecDeque<String>,
    show_technical_section: bool,
}

impl ShulkerSyncApp {
    #[must_use]
    pub fn new(
        cmd_tx: mpsc::UnboundedSender<UiCommand>,
        event_rx: mpsc::UnboundedReceiver<WorkerEvent>,
        tokio_handle: tokio::runtime::Handle,
        paths: Option<AppPaths>,
        prefs: UserPreferences,
    ) -> Self {
        let detected_launchers = discover_installed_launchers();
        Self::new_with_detected_launchers(
            cmd_tx,
            event_rx,
            tokio_handle,
            paths,
            prefs,
            detected_launchers,
        )
    }

    #[must_use]
    pub fn new_with_detected_launchers(
        cmd_tx: mpsc::UnboundedSender<UiCommand>,
        event_rx: mpsc::UnboundedReceiver<WorkerEvent>,
        tokio_handle: tokio::runtime::Handle,
        paths: Option<AppPaths>,
        prefs: UserPreferences,
        detected_launchers: Vec<DetectedLauncher>,
    ) -> Self {
        let effective_url = prefs
            .effective_manifest_url()
            .unwrap_or_default()
            .to_string();
        let has_manifest_url = !effective_url.trim().is_empty();
        let optional_selection = prefs.optional_selection();
        let system_memory = SystemMemoryInfo::detect();
        let cpu_threads = detect_cpu_threads();
        let manage_launcher_ram = prefs.manage_launcher_ram;
        let selected_ram = prefs
            .custom_ram_mb
            .map_or(system_memory.recommended, |custom| {
                custom.normalized(system_memory.max_safe_mb)
            });
        let manage_launcher_jvm_args = prefs.manage_launcher_jvm_args;
        let jvm_args_preset = prefs.jvm_args_preset;
        let custom_jvm_args = prefs.custom_jvm_args.unwrap_or_default();

        // Use saved target_dir only if it still exists on disk; otherwise auto-pick the top-ranked
        // discovered launcher (ignoring deleted/stale directories).
        let (target_dir, detected_mode, mode_override) = match prefs
            .last_target_dir
            .filter(|p| p.exists())
        {
            Some(saved_dir) => {
                let detected = detect_launcher_mode(&saved_dir);
                let saved_override = prefs.launcher_mode_override.filter(|m| *m != detected);
                (Some(saved_dir), detected, saved_override)
            }
            None => {
                if let Some(best) = detected_launchers.first() {
                    let detected = detect_launcher_mode(&best.path);
                    let override_mode = (best.mode != detected).then_some(best.mode);
                    (Some(best.path.clone()), detected, override_mode)
                } else {
                    let fallback = default_minecraft_dir();
                    let detected = fallback
                        .as_deref()
                        .map_or(LauncherMode::Generic, detect_launcher_mode);
                    (fallback, detected, None)
                }
            }
        };

        let target_dir_input = target_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();

        let (folder_tx, folder_rx) = mpsc::unbounded_channel();

        let initial_status = if has_manifest_url {
            "Consultando manifiesto del servidor...".to_string()
        } else {
            "No hay una URL de manifiesto configurada".to_string()
        };

        let mut app = Self {
            cmd_tx,
            event_rx,
            folder_tx,
            folder_rx,
            tokio_handle,
            paths,
            manifest_url_override: prefs.manifest_url_override,
            has_manifest_url,
            detected_launchers,
            target_dir,
            target_dir_input,
            detected_mode,
            mode_override,
            optional_selection,
            active_shader_pack: prefs.active_shader_pack,
            expanded_categories: HashSet::new(),
            excluded_keybinds: HashSet::new(),
            expanded_keybinds: false,
            confirm_apply_keybinds: None,
            previewing_keybind_conflicts: false,
            keybinds_notice: None,
            keybinds_error: None,
            system_memory,
            cpu_threads,
            manage_launcher_ram,
            selected_ram,
            manage_launcher_jvm_args,
            jvm_args_preset,
            custom_jvm_args,
            pack_summary: None,
            server_status: None,
            update_available: None,
            self_update_externally_managed: is_self_update_managed_externally(),
            diagnostics_busy: false,
            diagnostic_result: None,
            diagnostic_error: None,
            diagnostic_copied: false,
            pending_copy_url: None,
            status_text: initial_status,
            progress: 0.0,
            is_busy: false,
            is_synced: false,
            last_sync_was_update: false,
            last_sync_was_repair: false,
            sync_completed_notice: None,
            folder_dialog_open: false,
            warnings: Vec::new(),
            last_error: None,
            logs: VecDeque::with_capacity(128),
            show_technical_section: false,
        };

        if has_manifest_url {
            app.request_remote_check();
        }

        app
    }

    #[must_use]
    pub fn effective_mode(&self) -> LauncherMode {
        self.mode_override.unwrap_or(self.detected_mode)
    }

    #[must_use]
    pub fn effective_ram_allocation(&self) -> Option<RamAllocation> {
        if self.manage_launcher_ram && self.effective_mode() != LauncherMode::Generic {
            Some(self.selected_ram.normalized(self.system_memory.max_safe_mb))
        } else {
            None
        }
    }

    #[must_use]
    pub fn effective_jvm_args_config(&self) -> Option<JvmArgsConfig> {
        if self.manage_launcher_jvm_args
            && matches!(
                self.effective_mode(),
                LauncherMode::Standard | LauncherMode::PrismInstance
            )
        {
            let trimmed = normalize_jvm_args_line(&self.custom_jvm_args);
            Some(JvmArgsConfig {
                preset: self.jvm_args_preset,
                custom_args: (!trimmed.is_empty()).then_some(trimmed),
            })
        } else {
            None
        }
    }

    fn selected_has_distant_horizons(&self) -> bool {
        let Some(summary) = &self.pack_summary else {
            return false;
        };
        has_distant_horizons_mod(
            summary
                .optional_files
                .iter()
                .filter(|item| {
                    self.optional_selection
                        .is_file_enabled(&item.path, item.category)
                })
                .map(|item| item.path.as_str()),
        )
    }

    fn preview_required_java(&self) -> u32 {
        self.pack_summary
            .as_ref()
            .map_or(GENERATIONAL_ZGC_MIN_JAVA, |s| s.required_java)
    }

    fn preview_recommended_jvm_args(&self) -> ResolvedJvmArgs {
        recommended_jvm_args(
            self.preview_required_java(),
            self.cpu_threads,
            self.selected_ram.max_mb,
            self.selected_has_distant_horizons(),
        )
    }

    fn preview_resolved_jvm_args(&self) -> ResolvedJvmArgs {
        let trimmed = normalize_jvm_args_line(&self.custom_jvm_args);
        let cfg = JvmArgsConfig {
            preset: self.jvm_args_preset,
            custom_args: (!trimmed.is_empty()).then_some(trimmed),
        };
        resolve_jvm_args(
            &cfg,
            self.preview_required_java(),
            self.cpu_threads,
            self.selected_ram.max_mb,
            self.selected_has_distant_horizons(),
        )
    }

    #[must_use]
    pub fn emblem_state(&self) -> EmblemState {
        if self.is_busy {
            EmblemState::Working
        } else if self.last_error.is_some() {
            EmblemState::Error
        } else if self.is_synced {
            EmblemState::Synced
        } else {
            EmblemState::Idle
        }
    }

    /// Consumes all pending asynchronous worker and folder-dialog messages without blocking.
    pub fn drain_events(&mut self) {
        while let Ok(event) = self.event_rx.try_recv() {
            self.apply_worker_event(event);
        }

        while let Ok(picked) = self.folder_rx.try_recv() {
            self.folder_dialog_open = false;
            if let Some(new_dir) = picked {
                self.set_target_dir(new_dir);
            }
        }
    }

    fn apply_worker_event(&mut self, event: WorkerEvent) {
        match event {
            WorkerEvent::Status(text) => {
                self.status_text = text;
            }
            WorkerEvent::Progress(value) => {
                self.progress = value.clamp(0.0, 1.0);
            }
            WorkerEvent::Log(line) => {
                self.push_log(line);
            }
            WorkerEvent::Warning(warning) => {
                if !self.warnings.contains(&warning) {
                    self.warnings.push(warning.clone());
                }
                self.push_log(format!("[WARN] {warning}"));
            }
            WorkerEvent::UpdateAvailable(info) => {
                let kind = if info.mandatory {
                    "Actualización obligatoria"
                } else {
                    "Actualización disponible"
                };
                self.push_log(format!(
                    "{kind} de {APP_NAME}: v{} -> v{}",
                    info.current_version, info.latest_version
                ));
                self.update_available = Some(info);
            }
            WorkerEvent::PackSummary(summary) => {
                let prev_install_state = self
                    .pack_summary
                    .as_ref()
                    .map(|s| (s.has_existing_install, s.pending_keybinds.clone()));
                let keybinds_state_changed = prev_install_state.as_ref()
                    != Some(&(summary.has_existing_install, summary.pending_keybinds.clone()));
                if keybinds_state_changed {
                    self.excluded_keybinds.clear();
                    self.confirm_apply_keybinds = None;
                }

                self.last_error = None;
                self.is_busy = false;
                if let Some(changes) = summary.pending_changes {
                    if changes == 0 && summary.has_existing_install {
                        self.is_synced = true;
                        self.progress = 1.0;
                        self.status_text = "Tu Shulker está lista para jugar".to_string();
                    } else {
                        self.is_synced = false;
                        self.progress = 0.0;
                        self.status_text = if changes == 1 {
                            "1 cambio pendiente".to_string()
                        } else {
                            format!("{changes} cambios pendientes")
                        };
                    }
                } else {
                    self.is_synced = false;
                    self.status_text = "Manifiesto listo. Elegí una carpeta de destino".to_string();
                }
                self.pack_summary = Some(summary);
            }
            WorkerEvent::ServerStatus(status) => {
                self.server_status = Some(status);
            }
            WorkerEvent::DiagnosticUploaded(diag) => {
                self.diagnostics_busy = false;
                self.diagnostic_error = None;
                self.diagnostic_copied = true;
                self.pending_copy_url = Some(diag.url.clone());
                self.push_log(format!(
                    "Diagnóstico ({}) subido a mclo.gs: {}",
                    diag.source_name, diag.url
                ));
                self.diagnostic_result = Some(diag);
            }
            WorkerEvent::DiagnosticError(message) => {
                self.diagnostics_busy = false;
                self.diagnostic_copied = false;
                self.diagnostic_result = None;
                self.diagnostic_error = Some(message.clone());
                self.push_log(format!("[DIAG] {message}"));
            }
            WorkerEvent::KeybindConflictsPreview(conflicts) => {
                self.previewing_keybind_conflicts = false;
                self.confirm_apply_keybinds = Some(conflicts);
            }
            WorkerEvent::KeybindsApplied { applied, unchanged } => {
                self.is_busy = false;
                self.confirm_apply_keybinds = None;
                self.previewing_keybind_conflicts = false;
                self.keybinds_error = None;
                self.last_error = None;
                let (title, subtitle) = if unchanged {
                    (
                        "Controles ya actualizados".to_string(),
                        "Tus teclas en options.txt ya coincidían con los controles seleccionados."
                            .to_string(),
                    )
                } else {
                    (
                        "Controles recomendados aplicados".to_string(),
                        format!(
                            "Se actualizaron {applied} tecla(s) recomendada(s) en options.txt. El resto de tus controles se conservó intacto."
                        ),
                    )
                };
                self.keybinds_notice = Some((title, subtitle));
            }
            WorkerEvent::KeybindsError(message) => {
                self.is_busy = false;
                self.previewing_keybind_conflicts = false;
                self.keybinds_notice = None;
                self.keybinds_error = Some(message.clone());
                self.push_log(format!("[CONTROLES] {message}"));
            }
            WorkerEvent::Done {
                downloaded,
                deleted,
                preserved,
                unchanged,
            } => {
                self.is_busy = false;
                self.is_synced = true;
                self.last_error = None;
                self.progress = 1.0;
                self.status_text = "Tu Shulker está lista para jugar".to_string();
                self.push_log(format!(
                    "Sincronización completa: {downloaded} descargados, {deleted} eliminados, \
                     {preserved} preservados, {unchanged} sin cambios."
                ));

                let server_name = self
                    .pack_summary
                    .as_ref()
                    .map_or("el servidor", |s| s.server_name.as_str())
                    .to_string();
                let launcher_version_id = self
                    .pack_summary
                    .as_ref()
                    .map(|s| s.modloader.launcher_version_id(&s.minecraft_version))
                    .unwrap_or_default();

                let title = if self.last_sync_was_repair {
                    "Reparación completada al 100% — ¡Ya podés jugar!".to_string()
                } else if self.last_sync_was_update {
                    "Actualización completada al 100% — ¡Ya podés jugar!".to_string()
                } else {
                    "Instalación completada al 100% — ¡Ya podés jugar!".to_string()
                };
                let subtitle = match self.effective_mode() {
                    LauncherMode::PrismInstance => format!(
                        "Todo está sincronizado. Abrí Prism Launcher y ejecutá la instancia \"{server_name}\" para entrar al servidor."
                    ),
                    LauncherMode::Standard => format!(
                        "Todo está sincronizado. Abrí el Launcher Oficial de Minecraft y elegí el perfil \"{server_name}\" para entrar."
                    ),
                    LauncherMode::TLauncher => format!(
                        "Todo está sincronizado. Abrí TLauncher con la versión \"{launcher_version_id}\" para entrar al servidor."
                    ),
                    LauncherMode::Generic => format!(
                        "Todo quedó sincronizado para \"{server_name}\". Ya podés abrir tu launcher y entrar al servidor."
                    ),
                };
                self.sync_completed_notice = Some((title, subtitle));

                if let Some(summary) = &mut self.pack_summary {
                    summary.pending_changes = Some(0);
                    summary.has_existing_install = true;
                }
            }
            WorkerEvent::Error(message) => {
                self.is_busy = false;
                self.is_synced = false;
                self.sync_completed_notice = None;
                self.keybinds_notice = None;
                self.last_error = Some(message.clone());
                self.status_text = "Se produjo un error durante la operación".to_string();
                self.push_log(format!("[ERROR] {message}"));
            }
        }
    }

    fn push_log(&mut self, line: String) {
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
    }

    fn persist_preferences(&mut self) {
        let Some(paths) = &self.paths else {
            return;
        };
        let custom_ram_mb = (self.selected_ram != self.system_memory.recommended)
            .then_some(self.selected_ram);
        let normalized_custom_jvm = normalize_jvm_args_line(&self.custom_jvm_args);
        let custom_jvm_args = (!normalized_custom_jvm.is_empty()).then_some(normalized_custom_jvm);
        let prefs = UserPreferences {
            manifest_url_override: self.manifest_url_override.clone(),
            last_target_dir: self.target_dir.clone(),
            launcher_mode_override: self.mode_override,
            enabled_categories: self.optional_selection.enabled_categories.clone(),
            disabled_optional_files: self.optional_selection.disabled_files.clone(),
            enabled_optional_files: self.optional_selection.enabled_files.clone(),
            manage_launcher_ram: self.manage_launcher_ram,
            custom_ram_mb,
            manage_launcher_jvm_args: self.manage_launcher_jvm_args,
            jvm_args_preset: self.jvm_args_preset,
            custom_jvm_args,
            active_shader_pack: self.active_shader_pack.clone(),
        };
        if let Err(err) = save_preferences(&paths.preferences_path(), &prefs) {
            self.push_log(format!("[WARN] No se pudieron guardar preferencias: {err}"));
        }
    }

    pub fn set_target_dir(&mut self, path: PathBuf) {
        self.detected_mode = detect_launcher_mode(&path);
        self.mode_override = None;
        self.target_dir_input = path.display().to_string();
        self.target_dir = Some(path);
        self.warnings.clear();
        self.confirm_apply_keybinds = None;
        self.previewing_keybind_conflicts = false;
        self.keybinds_notice = None;
        self.keybinds_error = None;
        self.sync_completed_notice = None;
        self.persist_preferences();
        if self.has_manifest_url {
            self.request_remote_check();
        }
    }

    pub fn select_detected_launcher(&mut self, candidate: &DetectedLauncher) {
        self.detected_mode = detect_launcher_mode(&candidate.path);
        self.mode_override = (candidate.mode != self.detected_mode).then_some(candidate.mode);
        self.target_dir_input = candidate.path.display().to_string();
        self.target_dir = Some(candidate.path.clone());
        self.warnings.clear();
        self.confirm_apply_keybinds = None;
        self.previewing_keybind_conflicts = false;
        self.keybinds_notice = None;
        self.keybinds_error = None;
        self.sync_completed_notice = None;
        self.persist_preferences();
        if self.has_manifest_url {
            self.request_remote_check();
        }
    }

    pub fn request_remote_check(&mut self) {
        if self.is_busy {
            return;
        }
        self.is_busy = true;
        self.last_error = None;
        self.progress = 0.0;
        self.status_text = "Consultando manifiesto del servidor...".to_string();
        let _ = self.cmd_tx.send(UiCommand::CheckRemote {
            target_dir: self.target_dir.clone(),
            mode_override: self.mode_override,
            selection: self.optional_selection.clone(),
        });
    }

    #[must_use]
    pub fn has_blocking_pending_keybinds(&self) -> bool {
        self.pack_summary
            .as_ref()
            .is_some_and(|s| s.has_existing_install && !s.pending_keybinds.is_empty())
    }

    pub fn trigger_sync(&mut self, repair: bool) {
        if self.is_busy || self.has_blocking_pending_keybinds() {
            return;
        }
        let Some(path) = self.target_dir.clone() else {
            self.last_error = Some("Elegí primero una carpeta de destino".to_string());
            return;
        };

        self.is_busy = true;
        self.is_synced = false;
        self.last_error = None;
        self.warnings.clear();
        self.sync_completed_notice = None;
        self.last_sync_was_update = self
            .pack_summary
            .as_ref()
            .is_some_and(|s| s.has_existing_install);
        self.last_sync_was_repair = repair;
        self.progress = 0.0;
        self.status_text = if repair {
            "Verificando integridad de archivos...".to_string()
        } else {
            "Preparando tu Shulker...".to_string()
        };

        let keybinds_action = self.pack_summary.as_ref().map_or(KeybindsAction::Skip, |s| {
            if s.pending_keybinds.is_empty() {
                KeybindsAction::Skip
            } else if !s.has_existing_install {
                let selected = self.selected_keybind_keys(&s.pending_keybinds);
                if selected.is_empty() {
                    // En primera instalación, si el usuario desmarca todos los controles,
                    // se registran como omitidos en `.shulkersync.lock.json` para no insistir luego.
                    KeybindsAction::DismissPending
                } else {
                    KeybindsAction::ApplyPending {
                        selected_keys: Some(selected),
                    }
                }
            } else {
                KeybindsAction::Skip
            }
        });

        let active_shader = self
            .pack_summary
            .as_ref()
            .and_then(|s| self.effective_active_shader(&s.optional_files));

        let _ = self.cmd_tx.send(UiCommand::Sync {
            path,
            mode: self.effective_mode(),
            selection: self.optional_selection.clone(),
            ram_allocation: self.effective_ram_allocation(),
            jvm_args_config: self.effective_jvm_args_config(),
            keybinds_action,
            active_shader,
            repair,
        });
    }

    fn enabled_shader_items<'a>(
        &self,
        all_optional_files: &'a [OptionalFileItem],
    ) -> Vec<(&'a OptionalFileItem, &'a str)> {
        all_optional_files
            .iter()
            .filter_map(|item| {
                let filename = shader_pack_filename_from_path(&item.path)?;
                self.optional_selection
                    .is_file_enabled(&item.path, item.category)
                    .then_some((item, filename))
            })
            .collect()
    }

    /// Resuelve el shader que se escribirá en `config/iris.properties` según los shaders
    /// seleccionados actualmente en `Mejoras visuales recomendadas`:
    /// - `None`: no hay shaders seleccionados (no toca `iris.properties`).
    /// - `Some(None)`: el usuario eligió explícitamente desactivar shaders.
    /// - `Some(Some(filename))`: shader activo a configurar en Iris.
    fn effective_active_shader(
        &self,
        all_optional_files: &[OptionalFileItem],
    ) -> Option<Option<String>> {
        let enabled = self.enabled_shader_items(all_optional_files);
        if enabled.is_empty() {
            return None;
        }
        match self.active_shader_pack.as_deref() {
            Some("") => Some(None),
            Some(chosen) if enabled.iter().any(|(_, fname)| *fname == chosen) => {
                Some(Some(chosen.to_string()))
            }
            _ => Some(Some(enabled[0].1.to_string())),
        }
    }

    fn selected_keybind_keys(&self, list: &[RecommendedKeybind]) -> Vec<String> {
        list.iter()
            .filter(|kb| !self.excluded_keybinds.contains(&kb.key))
            .map(|kb| kb.key.clone())
            .collect()
    }

    pub fn trigger_apply_pending_keybinds(&mut self) {
        if self.is_busy {
            return;
        }
        let Some(path) = self.target_dir.clone() else {
            return;
        };
        let selected_keys = self
            .pack_summary
            .as_ref()
            .map(|s| self.selected_keybind_keys(&s.pending_keybinds))
            .unwrap_or_default();
        if selected_keys.is_empty() {
            return;
        }
        self.is_busy = true;
        self.last_error = None;
        self.keybinds_notice = None;
        self.keybinds_error = None;
        self.sync_completed_notice = None;
        self.status_text = "Aplicando controles recomendados nuevos...".to_string();
        let _ = self.cmd_tx.send(UiCommand::ApplyPendingKeybindsOnly {
            path,
            mode: self.effective_mode(),
            selected_keys,
        });
    }

    pub fn request_keybind_conflicts_preview(&mut self) {
        if self.is_busy || self.previewing_keybind_conflicts {
            return;
        }
        let Some(path) = self.target_dir.clone() else {
            return;
        };
        let selected_keys = self
            .pack_summary
            .as_ref()
            .map(|s| self.selected_keybind_keys(&s.recommended_keybinds))
            .unwrap_or_default();
        if selected_keys.is_empty() {
            return;
        }
        self.previewing_keybind_conflicts = true;
        self.confirm_apply_keybinds = None;
        self.keybinds_notice = None;
        self.keybinds_error = None;
        let _ = self.cmd_tx.send(UiCommand::PreviewKeybindConflicts {
            path,
            mode: self.effective_mode(),
            selected_keys,
        });
    }

    pub fn trigger_apply_all_recommended_keybinds(&mut self) {
        if self.is_busy {
            return;
        }
        let Some(path) = self.target_dir.clone() else {
            return;
        };
        let selected_keys = self
            .pack_summary
            .as_ref()
            .map(|s| self.selected_keybind_keys(&s.recommended_keybinds))
            .unwrap_or_default();
        if selected_keys.is_empty() {
            return;
        }
        self.is_busy = true;
        self.confirm_apply_keybinds = None;
        self.previewing_keybind_conflicts = false;
        self.keybinds_notice = None;
        self.keybinds_error = None;
        self.last_error = None;
        self.sync_completed_notice = None;
        self.status_text = "Aplicando controles recomendados...".to_string();
        let _ = self.cmd_tx.send(UiCommand::ApplyAllRecommendedKeybinds {
            path,
            mode: self.effective_mode(),
            selected_keys,
        });
    }

    pub fn trigger_dismiss_pending_keybinds(&mut self) {
        if self.is_busy {
            return;
        }
        let Some(path) = self.target_dir.clone() else {
            return;
        };
        self.is_busy = true;
        self.last_error = None;
        self.status_text = "Guardando preferencia de controles...".to_string();
        let _ = self.cmd_tx.send(UiCommand::DismissPendingKeybinds {
            path,
            mode: self.effective_mode(),
        });
    }

    pub fn trigger_diagnostics(&mut self) {
        if self.diagnostics_busy {
            return;
        }
        let Some(path) = self.target_dir.clone() else {
            self.diagnostic_error = Some("Elegí primero una carpeta de destino".to_string());
            return;
        };
        self.diagnostics_busy = true;
        self.diagnostic_error = None;
        self.diagnostic_result = None;
        self.diagnostic_copied = false;
        let _ = self.cmd_tx.send(UiCommand::RunDiagnostics {
            path,
            mode: self.effective_mode(),
        });
    }

    pub fn trigger_self_update(&mut self) {
        if self.is_busy {
            return;
        }
        self.is_busy = true;
        self.last_error = None;
        self.progress = 0.0;
        self.status_text = format!("Actualizando {APP_NAME}...");
        let _ = self.cmd_tx.send(UiCommand::ApplySelfUpdate);
    }

    fn open_folder_picker(&mut self, ctx: &egui::Context) {
        if self.folder_dialog_open {
            return;
        }
        self.folder_dialog_open = true;
        let start_dir = self.target_dir.clone();
        let tx = self.folder_tx.clone();
        let ctx_clone = ctx.clone();

        self.tokio_handle.spawn(async move {
            let mut dialog = rfd::AsyncFileDialog::new().set_title("Elegir carpeta de Minecraft");
            if let Some(dir) = start_dir.filter(|p| p.is_dir()) {
                dialog = dialog.set_directory(dir);
            }
            let picked = dialog.pick_folder().await.map(|h| h.path().to_path_buf());
            let _ = tx.send(picked);
            ctx_clone.request_repaint();
        });
    }

    fn render_contents(&mut self, ui: &mut Ui) {
        if let Some(url) = self.pending_copy_url.take() {
            ui.ctx().copy_text(url);
        }

        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                centered_column(ui, MAX_CONTENT_WIDTH, |ui| {
                    ui.spacing_mut().item_spacing.y = 12.0;

                    // 1. Conditional self-update banner
                    self.render_update_banner(ui);

                    // 2. Header: Shulker emblem + server identity + version pill + microcopy
                    self.render_header(ui);

                    // 2b. Inline warnings & errors
                    self.render_alerts(ui);

                    // 3. Target directory & launcher mode card
                    self.render_target_card(ui);

                    // 3b. Optional launcher RAM allocation card (auto-detected via sysinfo + user sliders)
                    self.render_ram_card(ui);

                    // 3c. Optional launcher Java engine arguments card (hardware-recommended + presets/custom)
                    self.render_jvm_args_card(ui);

                    // 4. Optional recommended client categories card (conditional on manifest)
                    self.render_recommended_card(ui);

                    // 4b. Incremental keybinds notice for existing installs when new mod keybinds arrive
                    self.render_pending_keybinds_banner(ui);
                });
            });
    }

    fn render_update_banner(&mut self, ui: &mut Ui) {
        let Some(update) = self.update_available.clone() else {
            return;
        };

        let accent = if update.mandatory {
            DRAGON_ROSE
        } else {
            SHULKER_VIOLET
        };
        let heading = if update.mandatory {
            format!(
                "Actualización obligatoria de {APP_NAME}: v{} -> v{}",
                update.current_version, update.latest_version
            )
        } else {
            format!(
                "Nueva versión de {APP_NAME}: v{} -> v{}",
                update.current_version, update.latest_version
            )
        };
        let button_label = if update.mandatory {
            "Actualizar ahora"
        } else {
            "Actualizar ShulkerSync"
        };

        show_banner(ui, accent, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(heading).strong().color(END_PEARL));
                    if update.mandatory {
                        ui.label(
                            RichText::new(
                                "Debés actualizar ShulkerSync antes de sincronizar con el servidor.",
                            )
                            .small()
                            .color(DRAGON_ROSE),
                        );
                    }
                    if !update.notes.trim().is_empty() {
                        ui.label(RichText::new(&update.notes).small().color(PURPUR_MIST));
                    }
                    if self.self_update_externally_managed {
                        ui.label(
                            RichText::new(
                                "Instalado vía Nix/NixOS (/nix/store): actualizá con `nix flake update` o `nix run`.",
                            )
                            .small()
                            .color(CHORUS_AMBER),
                        );
                    }
                });

                if !self.self_update_externally_managed {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if primary_button(ui, button_label, !self.is_busy).clicked() {
                            self.trigger_self_update();
                        }
                    });
                }
            });
        });
    }

    fn render_header(&self, ui: &mut Ui) {
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                draw_shulker_emblem(ui, 52.0, self.emblem_state());
                ui.add_space(6.0);

                ui.vertical(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        let title = self
                            .pack_summary
                            .as_ref()
                            .map_or(APP_NAME, |s| s.server_name.as_str());
                        ui.label(RichText::new(title).heading().strong().color(END_PEARL));

                        if let Some(summary) = &self.pack_summary {
                            let pill = summary
                                .modloader
                                .display_badge(&summary.minecraft_version);
                            pill_badge(ui, &pill, SHULKER_VIOLET_HOVER);
                        }

                        if let Some(status) = &self.server_status {
                            match status {
                                ServerStatus::Online {
                                    online_players,
                                    max_players,
                                    latency_ms,
                                    version_name,
                                } => {
                                    let text = format!(
                                        "Online · {online_players}/{max_players} · {latency_ms} ms"
                                    );
                                    let resp = ui
                                        .scope(|ui| pill_badge(ui, &text, ENDER_EMERALD))
                                        .response;
                                    if let Some(ver) = version_name {
                                        resp.on_hover_text(format!("Servidor activo ({ver})"));
                                    }
                                }
                                ServerStatus::Offline { reason } => {
                                    ui.scope(|ui| pill_badge(ui, "Offline", DRAGON_ROSE))
                                        .response
                                        .on_hover_text(format!("Servidor inaccesible: {reason}"));
                                }
                            }
                        }
                    });

                    ui.add_space(2.0);
                    let subtitle_color = if self.last_error.is_some() {
                        DRAGON_ROSE
                    } else if self.is_synced {
                        ENDER_EMERALD
                    } else {
                        PURPUR_MIST
                    };
                    ui.label(RichText::new(&self.status_text).color(subtitle_color));
                });
            });
        });
    }

    fn render_target_card(&mut self, ui: &mut Ui) {
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Destino de instalación").strong().color(END_PEARL));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    pill_badge(ui, self.effective_mode().label(), SHULKER_VIOLET);
                });
            });

            let detected_candidates = self.detected_launchers.clone();
            let mut chosen_detected: Option<DetectedLauncher> = None;
            let mut chosen_manual_mode: Option<LauncherMode> = None;
            let mut reset_to_auto = false;

            if detected_candidates.len() > 1 {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Se detectaron varios launchers o carpetas previas. Elegí cuál usás:",
                    )
                    .small()
                    .color(CHORUS_AMBER),
                );
            }

            ui.add_space(6.0);

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Launcher:").small().color(PURPUR_MIST));

                let current_mode = self.effective_mode();
                let current_path = self.target_dir.as_deref();
                let duplicate_detected_mode = |mode: LauncherMode| {
                    detected_candidates
                        .iter()
                        .filter(|c| c.mode == mode)
                        .count()
                        > 1
                };

                let selected_label = if let Some(matched) = detected_candidates
                    .iter()
                    .find(|c| c.mode == current_mode && current_path == Some(c.path.as_path()))
                {
                    if duplicate_detected_mode(matched.mode) {
                        let tail = matched
                            .path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("carpeta");
                        format!("{} ({tail})", matched.mode.label())
                    } else {
                        matched.mode.label().to_string()
                    }
                } else {
                    current_mode.label().to_string()
                };

                ComboBox::from_id_salt("launcher_unified_selector")
                    .selected_text(selected_label)
                    .show_ui(ui, |ui| {
                        if !detected_candidates.is_empty() {
                            ui.label(
                                RichText::new("Detectados en este equipo")
                                    .small()
                                    .color(PURPUR_MIST),
                            );
                            for candidate in &detected_candidates {
                                let is_active = current_mode == candidate.mode
                                    && current_path == Some(candidate.path.as_path());
                                let item_label = if duplicate_detected_mode(candidate.mode) {
                                    let tail = candidate
                                        .path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("carpeta");
                                    format!("{} ({tail})", candidate.mode.label())
                                } else {
                                    candidate.mode.label().to_string()
                                };
                                if ui
                                    .add_enabled(
                                        !self.is_busy,
                                        egui::Button::selectable(is_active, item_label),
                                    )
                                    .on_hover_text(candidate.path.display().to_string())
                                    .clicked()
                                    && !is_active
                                {
                                    chosen_detected = Some(candidate.clone());
                                }
                            }
                            ui.separator();
                            ui.label(
                                RichText::new("Modo manual (carpeta actual)")
                                    .small()
                                    .color(PURPUR_MIST),
                            );
                        }

                        for mode in LauncherMode::all() {
                            let is_active = current_mode == mode
                                && (detected_candidates.is_empty()
                                    || !detected_candidates.iter().any(|c| {
                                        c.mode == mode && current_path == Some(c.path.as_path())
                                    }));
                            if ui
                                .add_enabled(
                                    !self.is_busy,
                                    egui::Button::selectable(is_active, mode.label()),
                                )
                                .clicked()
                                && current_mode != mode
                            {
                                chosen_manual_mode = Some(mode);
                            }
                        }
                    });

                if self.mode_override.is_some()
                    && ui
                        .small_button(RichText::new("Usar autodetectado").color(PURPUR_MIST))
                        .clicked()
                {
                    reset_to_auto = true;
                }
            });

            if let Some(candidate) = chosen_detected {
                self.select_detected_launcher(&candidate);
            } else if let Some(mode) = chosen_manual_mode {
                self.mode_override = if mode == self.detected_mode {
                    None
                } else {
                    Some(mode)
                };
                self.persist_preferences();
                if self.has_manifest_url {
                    self.request_remote_check();
                }
            } else if reset_to_auto {
                self.mode_override = None;
                self.persist_preferences();
                if self.has_manifest_url {
                    self.request_remote_check();
                }
            }

            ui.add_space(6.0);

            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 38.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    let pick_label = if self.folder_dialog_open {
                        "Abriendo..."
                    } else {
                        "Cambiar carpeta"
                    };
                    if secondary_button(ui, pick_label, !self.is_busy && !self.folder_dialog_open)
                        .clicked()
                    {
                        let ctx = ui.ctx().clone();
                        self.open_folder_picker(&ctx);
                    }

                    let response = ui.add_enabled(
                        !self.is_busy,
                        TextEdit::singleline(&mut self.target_dir_input)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("Elegí o pegá la ruta de Minecraft...")
                            .desired_width(ui.available_width()),
                    );
                    let commit_path = response.lost_focus()
                        && (ui.input(|i| i.key_pressed(egui::Key::Enter))
                            || self.target_dir.as_ref().is_none_or(|p| {
                                p.display().to_string() != self.target_dir_input.trim()
                            }));
                    if commit_path {
                        let trimmed = self.target_dir_input.trim();
                        if !trimmed.is_empty() {
                            self.set_target_dir(PathBuf::from(trimmed));
                        }
                    }
                },
            );

            if self.effective_mode() == LauncherMode::Standard {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Tip: cerrá el Launcher Oficial de Minecraft antes de instalar para evitar que sobrescriba el perfil al cerrarse.",
                    )
                    .small()
                    .color(CHORUS_AMBER),
                );
            }

            if self.effective_mode() == LauncherMode::PrismInstance
                && self
                    .target_dir
                    .as_deref()
                    .is_some_and(is_prism_root_dir)
            {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Se creará o actualizará una instancia aislada en Prism Launcher para este servidor.",
                    )
                    .small()
                    .color(PURPUR_MIST),
                );
            }
        });
    }

    fn render_ram_card(&mut self, ui: &mut Ui) {
        let mode = self.effective_mode();
        if mode == LauncherMode::Generic {
            return;
        }

        let is_tlauncher = mode == LauncherMode::TLauncher;
        let mut persist_needed = false;

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                let cb = ui.add_enabled(
                    !self.is_busy,
                    egui::Checkbox::new(
                        &mut self.manage_launcher_ram,
                        RichText::new("Ajustar RAM recomendada en el launcher")
                            .strong()
                            .color(END_PEARL),
                    ),
                );
                if cb.changed() {
                    persist_needed = true;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.manage_launcher_ram {
                        let badge = if is_tlauncher {
                            format!("Máx {}", format_gb_label(self.selected_ram.max_mb))
                        } else {
                            format!(
                                "Mín {} · Máx {}",
                                format_gb_label(self.selected_ram.min_mb),
                                format_gb_label(self.selected_ram.max_mb)
                            )
                        };
                        pill_badge(ui, &badge, SHULKER_VIOLET);
                    } else {
                        pill_badge(ui, "Manual (tu launcher)", PURPUR_MIST);
                    }
                });
            });

            ui.add_space(4.0);

            if self.manage_launcher_ram {
                let summary_text = if is_tlauncher {
                    format!(
                        "Equipo: {} RAM · Se asignarán {} de máxima en TLauncher. Desactivá esta opción si preferís configurarla desde tu launcher.",
                        self.system_memory.total_label(),
                        format_gb_label(self.selected_ram.max_mb),
                    )
                } else {
                    format!(
                        "Equipo: {} RAM · Se asignarán {} mín. (-Xms) y {} máx. (-Xmx). Desactivá esta opción si preferís configurarla desde tu launcher.",
                        self.system_memory.total_label(),
                        format_gb_label(self.selected_ram.min_mb),
                        format_gb_label(self.selected_ram.max_mb),
                    )
                };
                ui.label(RichText::new(summary_text).small().color(PURPUR_MIST));

                ui.add_space(6.0);

                let max_upper = self.system_memory.max_safe_mb.max(MIN_MAX_RAM_MB);
                let mut max_mb = self.selected_ram.max_mb.clamp(MIN_MAX_RAM_MB, max_upper);
                let mut min_mb = self.selected_ram.min_mb.clamp(MIN_SELECTABLE_RAM_MB, max_mb);

                egui::Grid::new("ram_sliders_grid")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        if !is_tlauncher {
                            ui.label(RichText::new("Mínima (-Xms):").small().color(PURPUR_MIST));
                            let min_resp = ui.add_enabled(
                                !self.is_busy,
                                egui::Slider::new(&mut min_mb, MIN_SELECTABLE_RAM_MB..=max_mb)
                                    .step_by(f64::from(RAM_STEP_MB))
                                    .custom_formatter(|v, _| format_gb_label(v.round() as u32)),
                            );
                            if min_resp.changed() {
                                self.selected_ram.min_mb = min_mb;
                            }
                            if min_resp.drag_stopped() || min_resp.lost_focus() {
                                persist_needed = true;
                            }
                            ui.end_row();
                        }

                        let max_label = if is_tlauncher {
                            "RAM máxima:"
                        } else {
                            "Máxima (-Xmx):"
                        };
                        ui.label(RichText::new(max_label).small().color(PURPUR_MIST));
                        let max_resp = ui.add_enabled(
                            !self.is_busy,
                            egui::Slider::new(&mut max_mb, MIN_MAX_RAM_MB..=max_upper)
                                .step_by(f64::from(RAM_STEP_MB))
                                .custom_formatter(|v, _| format_gb_label(v.round() as u32)),
                        );
                        if max_resp.changed() {
                            self.selected_ram.max_mb = max_mb;
                            if self.selected_ram.min_mb > max_mb {
                                self.selected_ram.min_mb = max_mb;
                            }
                        }
                        if max_resp.drag_stopped() || max_resp.lost_focus() {
                            persist_needed = true;
                        }
                        ui.end_row();
                    });

                let rec = self.system_memory.recommended;
                if self.selected_ram != rec {
                    ui.add_space(4.0);
                    let reset_label = if is_tlauncher {
                        format!("Usar recomendada ({})", format_gb_label(rec.max_mb))
                    } else {
                        format!(
                            "Usar recomendada (Mín {} / Máx {})",
                            format_gb_label(rec.min_mb),
                            format_gb_label(rec.max_mb)
                        )
                    };
                    if ui
                        .add_enabled(
                            !self.is_busy,
                            Button::new(RichText::new(reset_label).small().color(PURPUR_MIST))
                                .fill(PURPUR_ELEVATED)
                                .stroke(Stroke::new(1.0, SHULKER_SHELL))
                                .corner_radius(CornerRadius::same(6)),
                        )
                        .clicked()
                    {
                        self.selected_ram = rec;
                        persist_needed = true;
                    }
                }
            } else {
                ui.label(
                    RichText::new(
                        "ShulkerSync no modificará la RAM de tu launcher; podés ajustarla a tu gusto directamente ahí.",
                    )
                    .small()
                    .color(PURPUR_MIST),
                );
            }
        });

        if persist_needed {
            self.selected_ram = self.selected_ram.normalized(self.system_memory.max_safe_mb);
            self.persist_preferences();
        }
    }

    fn render_jvm_args_card(&mut self, ui: &mut Ui) {
        let mode = self.effective_mode();
        if !matches!(mode, LauncherMode::Standard | LauncherMode::PrismInstance) {
            return;
        }

        let required_java = self.preview_required_java();
        let zgc_supported = required_java >= GENERATIONAL_ZGC_MIN_JAVA;
        let recommended = self.preview_recommended_jvm_args();
        let resolved = self.preview_resolved_jvm_args();
        let mut persist_needed = false;

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                let cb = ui.add_enabled(
                    !self.is_busy,
                    egui::Checkbox::new(
                        &mut self.manage_launcher_jvm_args,
                        RichText::new("Ajustar argumentos del motor Java en el launcher")
                            .strong()
                            .color(END_PEARL),
                    ),
                );
                if cb.changed() {
                    persist_needed = true;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.manage_launcher_jvm_args {
                        let badge = match self.jvm_args_preset {
                            JvmArgsPreset::Auto => format!(
                                "Auto · {}",
                                resolved.effective_preset.short_badge()
                            ),
                            other => other.short_badge().to_string(),
                        };
                        pill_badge(ui, &badge, SHULKER_VIOLET);
                    } else {
                        pill_badge(ui, "Manual (tu launcher)", PURPUR_MIST);
                    }
                });
            });

            ui.add_space(4.0);

            if self.manage_launcher_jvm_args {
                ui.label(
                    RichText::new(format!(
                        "Hardware: {} hilos · {} máx. · Activo: {}.",
                        self.cpu_threads,
                        format_gb_label(self.selected_ram.max_mb),
                        resolved.summary,
                    ))
                    .small()
                    .color(PURPUR_MIST),
                );

                ui.add_space(6.0);

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for preset in JvmArgsPreset::ALL {
                        let selected = self.jvm_args_preset == preset;
                        let enabled = !self.is_busy
                            && (preset != JvmArgsPreset::GenerationalZgc || zgc_supported);
                        let fill = if selected {
                            SHULKER_VIOLET
                        } else {
                            PURPUR_ELEVATED
                        };
                        let text_color = if selected { END_PEARL } else { PURPUR_MIST };
                        let btn = Button::new(RichText::new(preset.label()).small().color(text_color))
                            .fill(fill)
                            .stroke(Stroke::new(
                                1.0,
                                if selected {
                                    SHULKER_VIOLET_HOVER
                                } else {
                                    SHULKER_SHELL
                                },
                            ))
                            .corner_radius(CornerRadius::same(CONTROL_RADIUS));
                        let resp = ui.add_enabled(enabled, btn);
                        if resp.clicked() && !selected {
                            if preset == JvmArgsPreset::Custom
                                && self.custom_jvm_args.trim().is_empty()
                            {
                                self.custom_jvm_args = recommended.tail_args.clone();
                            }
                            self.jvm_args_preset = preset;
                            persist_needed = true;
                        }
                        if !zgc_supported && preset == JvmArgsPreset::GenerationalZgc {
                            resp.on_disabled_hover_text(format!(
                                "Requiere Java {GENERATIONAL_ZGC_MIN_JAVA}+ (este servidor usa Java {required_java})."
                            ));
                        }
                    }
                });

                ui.add_space(4.0);
                ui.label(
                    RichText::new(self.jvm_args_preset.description())
                        .small()
                        .color(PURPUR_MIST),
                );

                ui.add_space(6.0);

                if self.jvm_args_preset == JvmArgsPreset::Custom {
                    let edit = TextEdit::multiline(&mut self.custom_jvm_args)
                        .font(egui::TextStyle::Monospace)
                        .desired_rows(2)
                        .desired_width(f32::INFINITY)
                        .hint_text("-XX:+UseG1GC -XX:MaxGCPauseMillis=50 -XX:InitiatingHeapOccupancyPercent=15 ...");
                    let resp = ui.add_enabled(!self.is_busy, edit);
                    if resp.lost_focus() {
                        self.custom_jvm_args = normalize_jvm_args_line(&self.custom_jvm_args);
                        persist_needed = true;
                    }

                    ui.add_space(4.0);
                    let ram_hint = if self.manage_launcher_ram {
                        "No hace falta escribir -Xms ni -Xmx aquí: se aplican automáticamente desde la tarjeta de RAM."
                    } else {
                        "Se guardarán exactamente estos argumentos al presionar Actualizar."
                    };
                    ui.label(RichText::new(ram_hint).small().color(PURPUR_MIST));

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !self.is_busy,
                                Button::new(
                                    RichText::new("Cargar recomendados")
                                        .small()
                                        .color(PURPUR_MIST),
                                )
                                .fill(PURPUR_ELEVATED)
                                .stroke(Stroke::new(1.0, SHULKER_SHELL))
                                .corner_radius(CornerRadius::same(6)),
                            )
                            .clicked()
                        {
                            self.custom_jvm_args = recommended.tail_args.clone();
                            persist_needed = true;
                        }
                        if ui
                            .add_enabled(
                                !self.is_busy,
                                Button::new(
                                    RichText::new("Volver a Automático")
                                        .small()
                                        .color(PURPUR_MIST),
                                )
                                .fill(PURPUR_ELEVATED)
                                .stroke(Stroke::new(1.0, SHULKER_SHELL))
                                .corner_radius(CornerRadius::same(6)),
                            )
                            .clicked()
                        {
                            self.jvm_args_preset = JvmArgsPreset::Auto;
                            persist_needed = true;
                        }
                    });
                } else {
                    Frame::new()
                        .fill(END_VOID)
                        .stroke(Stroke::new(1.0, SHULKER_SHELL))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(&resolved.tail_args)
                                    .monospace()
                                    .small()
                                    .color(END_PEARL),
                            );
                        });

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !self.is_busy,
                                Button::new(
                                    RichText::new("Editar como personalizado")
                                        .small()
                                        .color(PURPUR_MIST),
                                )
                                .fill(PURPUR_ELEVATED)
                                .stroke(Stroke::new(1.0, SHULKER_SHELL))
                                .corner_radius(CornerRadius::same(6)),
                            )
                            .clicked()
                        {
                            self.custom_jvm_args = resolved.tail_args.clone();
                            self.jvm_args_preset = JvmArgsPreset::Custom;
                            persist_needed = true;
                        }
                        if self.jvm_args_preset != JvmArgsPreset::Auto
                            && ui
                                .add_enabled(
                                    !self.is_busy,
                                    Button::new(
                                        RichText::new(format!(
                                            "Usar recomendados ({})",
                                            recommended.effective_preset.short_badge()
                                        ))
                                        .small()
                                        .color(PURPUR_MIST),
                                    )
                                    .fill(PURPUR_ELEVATED)
                                    .stroke(Stroke::new(1.0, SHULKER_SHELL))
                                    .corner_radius(CornerRadius::same(6)),
                                )
                                .clicked()
                        {
                            self.jvm_args_preset = JvmArgsPreset::Auto;
                            persist_needed = true;
                        }
                    });
                }
            } else {
                ui.label(
                    RichText::new(
                        "ShulkerSync no modificará los argumentos de Java de tu launcher; podés ajustarlos a tu gusto directamente ahí.",
                    )
                    .small()
                    .color(PURPUR_MIST),
                );
            }
        });

        if persist_needed {
            self.persist_preferences();
        }
    }

    fn render_recommended_card(&mut self, ui: &mut Ui) {
        let Some((
            available,
            optional_groups,
            all_optional_files,
            show_initial_keybinds,
            show_existing_keybinds,
            pending_keybinds,
            all_recommended_keybinds,
            recommended_keybind_conflicts,
        )) = self.pack_summary.as_ref().and_then(|s| {
            let show_initial_kb = !s.has_existing_install && !s.pending_keybinds.is_empty();
            let show_existing_kb = s.has_existing_install
                && s.pending_keybinds.is_empty()
                && !s.recommended_keybinds.is_empty();
            (!s.available_optional_categories.is_empty() || show_initial_kb || show_existing_kb)
                .then(|| {
                    (
                        s.available_optional_categories.clone(),
                        s.optional_groups.clone(),
                        s.optional_files.clone(),
                        show_initial_kb,
                        show_existing_kb,
                        s.pending_keybinds.clone(),
                        s.recommended_keybinds.clone(),
                        s.recommended_keybind_conflicts.clone(),
                    )
                })
        })
        else {
            return;
        };

        let mut changed = false;
        let mut preview_conflicts_now = false;
        let mut apply_all_keybinds_now = false;
        let mut cancel_confirm_keybinds = false;

        card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("Recomendados del cliente")
                    .strong()
                    .color(END_PEARL),
            );
            ui.label(
                RichText::new(
                    "Estas opciones no son obligatorias, pero mejoran mucho la experiencia de juego. \
                     Elegí las que más te gusten:",
                )
                .small()
                .color(PURPUR_MIST),
            );

            if !optional_groups.is_empty() {
                ui.add_space(6.0);
                let opt_tuples: Vec<(&str, FileCategory, &[String])> = all_optional_files
                    .iter()
                    .map(|f| (f.path.as_str(), f.category, f.groups.as_slice()))
                    .collect();

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Perfiles rápidos:")
                            .small()
                            .color(PURPUR_MIST),
                    );
                    for group in &optional_groups {
                        let is_active = self
                            .optional_selection
                            .matches_group(group, opt_tuples.iter().copied());
                        let (fill, stroke_color, text_color) = if is_active {
                            (SHULKER_VIOLET, SHULKER_VIOLET_HOVER, END_PEARL)
                        } else {
                            (PURPUR_ELEVATED, SHULKER_SHELL, END_PEARL)
                        };
                        let mut btn = ui.add_enabled(
                            !self.is_busy,
                            Button::new(RichText::new(&group.name).small().strong().color(text_color))
                                .fill(fill)
                                .stroke(Stroke::new(1.0, stroke_color))
                                .corner_radius(CornerRadius::same(10)),
                        );
                        if !group.description.trim().is_empty() {
                            btn = btn.on_hover_text(&group.description);
                        }
                        if btn.clicked() {
                            self.optional_selection
                                .apply_group(group, opt_tuples.iter().copied());
                            changed = true;
                        }
                    }
                });
            }

            ui.add_space(6.0);

            let mut categories_to_render = available.clone();
            let has_enabled_shaders = !self.enabled_shader_items(&all_optional_files).is_empty();
            if has_enabled_shaders && !categories_to_render.contains(&FileCategory::ClientConfig) {
                categories_to_render.push(FileCategory::ClientConfig);
            }

            for &category in &categories_to_render {
                let items: Vec<&OptionalFileItem> = all_optional_files
                    .iter()
                    .filter(|item| item.category == category)
                    .collect();
                let item_paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
                let show_shader_picker =
                    category == FileCategory::ClientConfig && has_enabled_shaders;
                let has_expandable_content = !items.is_empty() || show_shader_picker;

                let (selected_count, total_count) = if item_paths.is_empty() {
                    if show_shader_picker {
                        let active = self
                            .effective_active_shader(&all_optional_files)
                            .flatten()
                            .is_some();
                        (usize::from(active), 1)
                    } else {
                        let on = usize::from(
                            self.optional_selection
                                .enabled_categories
                                .contains(&category),
                        );
                        (on, 1)
                    }
                } else {
                    self.optional_selection
                        .category_counts(category, &item_paths)
                };

                let is_all = total_count > 0 && selected_count == total_count;
                let is_partial = selected_count > 0 && selected_count < total_count;
                let is_expanded = self.expanded_categories.contains(&category);
                let label = category_ui_label(category);

                ui.horizontal(|ui| {
                    let mut master_checked = is_all;
                    let master_resp = ui.add_enabled(
                        !self.is_busy,
                        egui::Checkbox::without_text(&mut master_checked).indeterminate(is_partial),
                    );
                    if master_resp.clicked() {
                        let target_enabled = !is_all;
                        self.optional_selection.set_category_all(
                            category,
                            target_enabled,
                            &item_paths,
                        );
                        changed = true;
                    }

                    let mut toggle_expand = false;
                    if has_expandable_content {
                        let chevron_color = if is_expanded {
                            SHULKER_VIOLET_HOVER
                        } else {
                            PURPUR_MIST
                        };
                        if draw_chevron(ui, is_expanded, chevron_color).clicked() {
                            toggle_expand = true;
                        }
                    }

                    if ui
                        .add(
                            Button::new(RichText::new(label).strong().color(END_PEARL))
                                .frame(false),
                        )
                        .clicked()
                        && has_expandable_content
                    {
                        toggle_expand = true;
                    }

                    if has_expandable_content {
                        let count_color = if is_all {
                            ENDER_EMERALD
                        } else if is_partial {
                            SHULKER_VIOLET_HOVER
                        } else {
                            PURPUR_MIST
                        };
                        pill_badge(ui, &format!("{selected_count}/{total_count}"), count_color);

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let toggle_label = if is_expanded { "Ocultar" } else { "Ver contenido" };
                            if ui
                                .small_button(RichText::new(toggle_label).color(PURPUR_MIST))
                                .clicked()
                            {
                                toggle_expand = true;
                            }
                        });
                    }

                    if toggle_expand {
                        if is_expanded {
                            self.expanded_categories.remove(&category);
                        } else {
                            self.expanded_categories.insert(category);
                        }
                    }
                });

                if is_expanded && has_expandable_content {
                    ui.indent(format!("recommended_group_{category:?}"), |ui| {
                        Frame::new()
                            .fill(END_VOID)
                            .stroke(Stroke::new(1.0, SHULKER_SHELL))
                            .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                            .inner_margin(Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());

                                if !items.is_empty() {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{selected_count} de {total_count} seleccionados"
                                            ))
                                            .small()
                                            .color(PURPUR_MIST),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui
                                                    .add_enabled(
                                                        !self.is_busy && selected_count > 0,
                                                        Button::new(
                                                            RichText::new("Ninguno")
                                                                .small()
                                                                .color(PURPUR_MIST),
                                                        )
                                                        .fill(PURPUR_ELEVATED)
                                                        .stroke(Stroke::new(1.0, SHULKER_SHELL))
                                                        .corner_radius(CornerRadius::same(6)),
                                                    )
                                                    .clicked()
                                                {
                                                    self.optional_selection.set_category_all(
                                                        category,
                                                        false,
                                                        &item_paths,
                                                    );
                                                    changed = true;
                                                }
                                                if ui
                                                    .add_enabled(
                                                        !self.is_busy && !is_all,
                                                        Button::new(
                                                            RichText::new("Todos")
                                                                .small()
                                                                .color(END_PEARL),
                                                        )
                                                        .fill(PURPUR_ELEVATED)
                                                        .stroke(Stroke::new(1.0, SHULKER_SHELL))
                                                        .corner_radius(CornerRadius::same(6)),
                                                    )
                                                    .clicked()
                                                {
                                                    self.optional_selection.set_category_all(
                                                        category,
                                                        true,
                                                        &item_paths,
                                                    );
                                                    changed = true;
                                                }
                                            },
                                        );
                                    });

                                    ui.add_space(4.0);
                                }

                                for (idx, item) in items.iter().enumerate() {
                                    if idx > 0 {
                                        ui.add_space(4.0);
                                    }

                                    let mut item_checked = self
                                        .optional_selection
                                        .is_file_enabled(&item.path, category);

                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.horizontal(|ui| {
                                            let cb = ui
                                                .add_enabled(
                                                    !self.is_busy,
                                                    egui::Checkbox::new(
                                                        &mut item_checked,
                                                        RichText::new(&item.display_name)
                                                            .strong()
                                                            .color(END_PEARL),
                                                    ),
                                                )
                                                .on_hover_text(&item.path);

                                            if cb.changed() {
                                                self.optional_selection.set_file_enabled(
                                                    category,
                                                    &item.path,
                                                    item_checked,
                                                    &item_paths,
                                                );
                                                changed = true;
                                            }

                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "{} · {}",
                                                            item.kind_label,
                                                            format_human_size(item.size)
                                                        ))
                                                        .small()
                                                        .color(PURPUR_MIST),
                                                    );
                                                },
                                            );
                                        });

                                        if !item.description.trim().is_empty() {
                                            ui.horizontal(|ui| {
                                                ui.add_space(24.0);
                                                ui.label(
                                                    RichText::new(&item.description)
                                                        .small()
                                                        .color(PURPUR_MIST),
                                                );
                                            });
                                        }
                                    });
                                }

                                if show_shader_picker {
                                    let enabled_shaders =
                                        self.enabled_shader_items(&all_optional_files);
                                    if !enabled_shaders.is_empty() {
                                        if !items.is_empty() {
                                            ui.add_space(6.0);
                                            ui.separator();
                                            ui.add_space(4.0);
                                        }

                                        let current = self
                                            .effective_active_shader(&all_optional_files)
                                            .flatten();
                                        let current_label = match current.as_deref() {
                                            Some(fname) => enabled_shaders
                                                .iter()
                                                .find(|(_, f)| *f == fname)
                                                .map(|(it, _)| it.display_name.as_str())
                                                .unwrap_or(fname),
                                            None => "Ninguno (desactivado)",
                                        };

                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 4.0;
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new("Shader activo en Iris")
                                                        .strong()
                                                        .color(END_PEARL),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.add_enabled_ui(!self.is_busy, |ui| {
                                                            ComboBox::from_id_salt(
                                                                "active_iris_shader_combo",
                                                            )
                                                            .selected_text(current_label)
                                                            .width(230.0)
                                                            .show_ui(ui, |ui| {
                                                                for (shader_item, fname) in
                                                                    &enabled_shaders
                                                                {
                                                                    let is_selected =
                                                                        current.as_deref()
                                                                            == Some(*fname);
                                                                    if ui
                                                                        .selectable_label(
                                                                            is_selected,
                                                                            &shader_item
                                                                                .display_name,
                                                                        )
                                                                        .clicked()
                                                                    {
                                                                        self.active_shader_pack =
                                                                            Some(
                                                                                (*fname)
                                                                                    .to_string(),
                                                                            );
                                                                        changed = true;
                                                                    }
                                                                }
                                                                let is_none = current.is_none();
                                                                if ui
                                                                    .selectable_label(
                                                                        is_none,
                                                                        "Ninguno (desactivado)",
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    self.active_shader_pack =
                                                                        Some(String::new());
                                                                    changed = true;
                                                                }
                                                            });
                                                        });
                                                    },
                                                );
                                            });
                                            ui.label(
                                                RichText::new(
                                                    "Elige cuál de los shaders marcados en Mejoras visuales se activa al abrir el juego.",
                                                )
                                                .small()
                                                .color(PURPUR_MIST),
                                            );
                                        });
                                    }
                                }
                            });
                    });
                    ui.add_space(4.0);
                }
            }

            if show_initial_keybinds {
                if !available.is_empty() {
                    ui.add_space(4.0);
                }
                let total_kb = pending_keybinds.len();
                let selected_kb = pending_keybinds
                    .iter()
                    .filter(|kb| !self.excluded_keybinds.contains(&kb.key))
                    .count();
                let is_all_kb = total_kb > 0 && selected_kb == total_kb;
                let is_partial_kb = selected_kb > 0 && selected_kb < total_kb;
                let mut toggle_kb_expand = false;

                ui.horizontal(|ui| {
                    let mut master_checked = is_all_kb;
                    if ui
                        .add_enabled(
                            !self.is_busy,
                            egui::Checkbox::without_text(&mut master_checked)
                                .indeterminate(is_partial_kb),
                        )
                        .clicked()
                    {
                        let target_on = !is_all_kb;
                        for kb in &pending_keybinds {
                            if target_on {
                                self.excluded_keybinds.remove(&kb.key);
                            } else {
                                self.excluded_keybinds.insert(kb.key.clone());
                            }
                        }
                    }

                    let chevron_color = if self.expanded_keybinds {
                        SHULKER_VIOLET_HOVER
                    } else {
                        PURPUR_MIST
                    };
                    if draw_chevron(ui, self.expanded_keybinds, chevron_color).clicked() {
                        toggle_kb_expand = true;
                    }

                    if ui
                        .add(
                            Button::new(
                                RichText::new("Controles recomendados")
                                    .strong()
                                    .color(END_PEARL),
                            )
                            .frame(false),
                        )
                        .clicked()
                    {
                        toggle_kb_expand = true;
                    }

                    let badge_color = if is_all_kb {
                        ENDER_EMERALD
                    } else if is_partial_kb {
                        SHULKER_VIOLET_HOVER
                    } else {
                        PURPUR_MIST
                    };
                    pill_badge(ui, &format!("{selected_kb}/{total_kb} teclas"), badge_color);

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let toggle_label = if self.expanded_keybinds {
                            "Ocultar"
                        } else {
                            "Ver teclas"
                        };
                        if ui
                            .small_button(RichText::new(toggle_label).color(PURPUR_MIST))
                            .clicked()
                        {
                            toggle_kb_expand = true;
                        }
                    });
                });

                if toggle_kb_expand {
                    self.expanded_keybinds = !self.expanded_keybinds;
                }

                ui.horizontal(|ui| {
                    ui.add_space(24.0);
                    ui.label(
                        RichText::new(
                            "Se aplican solo en esta primera instalación en options.txt; tus cambios futuros dentro del juego se conservan.",
                        )
                        .small()
                        .color(PURPUR_MIST),
                    );
                });

                if self.expanded_keybinds {
                    render_keybinds_preview_list(
                        ui,
                        "initial_keybinds_list",
                        &pending_keybinds,
                        &[],
                        &mut self.excluded_keybinds,
                        !self.is_busy,
                    );
                }
            } else if show_existing_keybinds {
                if !available.is_empty() {
                    ui.add_space(4.0);
                }
                let total_kb = all_recommended_keybinds.len();
                let selected_kb = all_recommended_keybinds
                    .iter()
                    .filter(|kb| !self.excluded_keybinds.contains(&kb.key))
                    .count();
                let is_all_kb = total_kb > 0 && selected_kb == total_kb;
                let is_partial_kb = selected_kb > 0 && selected_kb < total_kb;
                let active_conflicts: Vec<KeybindConflict> = recommended_keybind_conflicts
                    .iter()
                    .filter(|c| !self.excluded_keybinds.contains(&c.key))
                    .cloned()
                    .collect();
                let conflict_count = active_conflicts.len();
                let mut toggle_kb_expand = false;

                ui.horizontal(|ui| {
                    let mut master_checked = is_all_kb;
                    if ui
                        .add_enabled(
                            !self.is_busy,
                            egui::Checkbox::without_text(&mut master_checked)
                                .indeterminate(is_partial_kb),
                        )
                        .clicked()
                    {
                        let target_on = !is_all_kb;
                        for kb in &all_recommended_keybinds {
                            if target_on {
                                self.excluded_keybinds.remove(&kb.key);
                            } else {
                                self.excluded_keybinds.insert(kb.key.clone());
                            }
                        }
                        self.confirm_apply_keybinds = None;
                    }

                    let chevron_color = if self.expanded_keybinds {
                        SHULKER_VIOLET_HOVER
                    } else {
                        PURPUR_MIST
                    };
                    if draw_chevron(ui, self.expanded_keybinds, chevron_color).clicked() {
                        toggle_kb_expand = true;
                    }

                    if ui
                        .add(
                            Button::new(
                                RichText::new("Controles recomendados")
                                    .strong()
                                    .color(END_PEARL),
                            )
                            .frame(false),
                        )
                        .clicked()
                    {
                        toggle_kb_expand = true;
                    }

                    let count_badge = if is_all_kb {
                        format!("{total_kb} teclas")
                    } else {
                        format!("{selected_kb}/{total_kb} teclas")
                    };
                    let count_color = if is_all_kb {
                        SHULKER_VIOLET
                    } else if is_partial_kb {
                        SHULKER_VIOLET_HOVER
                    } else {
                        PURPUR_MIST
                    };
                    pill_badge(ui, &count_badge, count_color);
                    if conflict_count > 0 {
                        let badge = if conflict_count == 1 {
                            "1 choque con tus teclas".to_string()
                        } else {
                            format!("{conflict_count} choques con tus teclas")
                        };
                        pill_badge(ui, &badge, CHORUS_AMBER);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let apply_btn_label = if self.previewing_keybind_conflicts {
                            "Revisando...".to_string()
                        } else if is_partial_kb {
                            format!("Aplicar seleccionadas ({selected_kb})")
                        } else {
                            "Aplicar recomendadas".to_string()
                        };
                        if ui
                            .add_enabled(
                                !self.is_busy
                                    && !self.previewing_keybind_conflicts
                                    && selected_kb > 0,
                                Button::new(
                                    RichText::new(apply_btn_label)
                                        .small()
                                        .color(END_PEARL),
                                )
                                .fill(PURPUR_ELEVATED)
                                .stroke(Stroke::new(1.0, SHULKER_VIOLET))
                                .corner_radius(CornerRadius::same(6)),
                            )
                            .on_hover_text(
                                "Revisa qué teclas cambiarían en tu options.txt y pide confirmación antes de sobrescribir",
                            )
                            .clicked()
                        {
                            preview_conflicts_now = true;
                        }

                        let toggle_label = if self.expanded_keybinds {
                            "Ocultar"
                        } else {
                            "Ver teclas"
                        };
                        if ui
                            .small_button(RichText::new(toggle_label).color(PURPUR_MIST))
                            .clicked()
                        {
                            toggle_kb_expand = true;
                        }
                    });
                });

                if toggle_kb_expand {
                    self.expanded_keybinds = !self.expanded_keybinds;
                }

                if let Some((title, subtitle)) = self.keybinds_notice.clone() {
                    let mut dismiss_kb_notice = false;
                    ui.add_space(6.0);
                    show_banner(ui, ENDER_EMERALD, |ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            if ui
                                .small_button(RichText::new("Cerrar").color(PURPUR_MIST))
                                .clicked()
                            {
                                dismiss_kb_notice = true;
                            }
                            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                                ui.label(RichText::new(title).strong().color(ENDER_EMERALD));
                                ui.add_space(2.0);
                                ui.label(RichText::new(subtitle).small().color(END_PEARL));
                            });
                        });
                    });
                    if dismiss_kb_notice {
                        self.keybinds_notice = None;
                    }
                }

                if let Some(kb_err) = self.keybinds_error.clone() {
                    let mut dismiss_kb_err = false;
                    ui.add_space(6.0);
                    show_banner(ui, DRAGON_ROSE, |ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            if ui
                                .small_button(RichText::new("Cerrar").color(PURPUR_MIST))
                                .clicked()
                            {
                                dismiss_kb_err = true;
                            }
                            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                                ui.label(RichText::new(kb_err).small().color(DRAGON_ROSE));
                            });
                        });
                    });
                    if dismiss_kb_err {
                        self.keybinds_error = None;
                    }
                }

                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.add_space(24.0);
                    ui.label(
                        RichText::new(
                            "Elegí todas o solo algunas teclas recomendadas; solo se actualizan las marcadas en options.txt.",
                        )
                        .small()
                        .color(PURPUR_MIST),
                    );
                });

                if let Some(conflicts) = self.confirm_apply_keybinds.clone() {
                    ui.add_space(6.0);
                    show_banner(ui, CHORUS_AMBER, |ui| {
                        if conflicts.is_empty() {
                            ui.label(
                                RichText::new("Confirmar aplicación de controles recomendados")
                                    .strong()
                                    .color(END_PEARL),
                            );
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new(
                                    "No se detectaron choques con tus teclas actuales. Se aplicarán las teclas seleccionadas en options.txt (tus demás teclas y ajustes del juego no se tocan, y se guarda una copia en options.txt.bak).",
                                )
                                .small()
                                .color(PURPUR_MIST),
                            );
                        } else {
                            ui.label(
                                RichText::new(
                                    "Aviso: esta acción va a sobrescribir tus teclas cambiando las que tenías con sus funciones:",
                                )
                                .strong()
                                .color(CHORUS_AMBER),
                            );
                            ui.add_space(4.0);
                            render_keybind_conflicts_list(
                                ui,
                                "keybind_conflicts_confirm_scroll",
                                &conflicts,
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "(Tus demás teclas y ajustes del juego no se tocan, y se guarda una copia en options.txt.bak).",
                                )
                                .small()
                                .color(PURPUR_MIST),
                            );
                        }

                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            let confirm_label = if is_partial_kb {
                                format!("Sí, aplicar {selected_kb} seleccionada(s)")
                            } else {
                                "Sí, aplicar recomendadas".to_string()
                            };
                            if primary_button(ui, &confirm_label, !self.is_busy && selected_kb > 0)
                                .clicked()
                            {
                                apply_all_keybinds_now = true;
                            }
                            if secondary_button(ui, "Cancelar", !self.is_busy).clicked() {
                                cancel_confirm_keybinds = true;
                            }
                        });
                    });
                }

                if self.expanded_keybinds {
                    let selection_changed = render_keybinds_preview_list(
                        ui,
                        "existing_keybinds_list",
                        &all_recommended_keybinds,
                        &recommended_keybind_conflicts,
                        &mut self.excluded_keybinds,
                        !self.is_busy,
                    );
                    if selection_changed {
                        self.confirm_apply_keybinds = None;
                    }
                }
            }
        });

        if cancel_confirm_keybinds {
            self.confirm_apply_keybinds = None;
        } else if preview_conflicts_now {
            self.request_keybind_conflicts_preview();
        } else if apply_all_keybinds_now {
            self.trigger_apply_all_recommended_keybinds();
        } else if changed {
            self.persist_preferences();
            if self.has_manifest_url {
                self.request_remote_check();
            }
        }
    }

    fn render_pending_keybinds_banner(&mut self, ui: &mut Ui) {
        let Some((pending, pending_conflicts)) = self.pack_summary.as_ref().and_then(|s| {
            (s.has_existing_install && !s.pending_keybinds.is_empty())
                .then(|| (s.pending_keybinds.clone(), s.pending_keybind_conflicts.clone()))
        }) else {
            return;
        };

        let count = pending.len();
        let selected_count = pending
            .iter()
            .filter(|kb| !self.excluded_keybinds.contains(&kb.key))
            .count();
        let active_conflicts: Vec<KeybindConflict> = pending_conflicts
            .iter()
            .filter(|c| !self.excluded_keybinds.contains(&c.key))
            .cloned()
            .collect();

        let heading = if count == 1 {
            "Nuevo control recomendado disponible (1 tecla)".to_string()
        } else {
            format!("Nuevos controles recomendados disponibles ({count} teclas)")
        };

        let mut apply_now = false;
        let mut dismiss_now = false;

        show_banner(ui, CHORUS_AMBER, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&heading).strong().color(END_PEARL));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let toggle_label = if self.expanded_keybinds {
                        "Ocultar teclas"
                    } else {
                        "Ver / elegir teclas"
                    };
                    if ui
                        .small_button(RichText::new(toggle_label).color(CHORUS_AMBER))
                        .clicked()
                    {
                        self.expanded_keybinds = !self.expanded_keybinds;
                    }
                });
            });

            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "El servidor agregó teclas recomendadas para evitar conflictos. Elegí cuáles aplicar antes de actualizar \
                     (desplegá 'Ver / elegir teclas' para seleccionar solo algunas) o mantené las tuyas — igual podrás aplicarlas cuando quieras desde Controles recomendados.",
                )
                .small()
                .color(PURPUR_MIST),
            );

            if !active_conflicts.is_empty() {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Aviso: si aplicás las teclas seleccionadas, se sobrescribirán configuraciones que ya tenías:",
                    )
                    .small()
                    .strong()
                    .color(CHORUS_AMBER),
                );
                ui.add_space(3.0);
                render_keybind_conflicts_list(
                    ui,
                    "pending_keybind_conflicts_scroll",
                    &active_conflicts,
                );
                ui.add_space(3.0);
                ui.label(
                    RichText::new(
                        "(Tus demás teclas y ajustes del juego no se tocan, y se guarda una copia en options.txt.bak).",
                    )
                    .small()
                    .color(PURPUR_MIST),
                );
            }

            if self.expanded_keybinds {
                ui.add_space(6.0);
                render_keybinds_preview_list(
                    ui,
                    "incremental_keybinds_list",
                    &pending,
                    &pending_conflicts,
                    &mut self.excluded_keybinds,
                    !self.is_busy,
                );
            }

            if let Some(kb_err) = self.keybinds_error.clone() {
                let mut dismiss_kb_err = false;
                ui.add_space(6.0);
                show_banner(ui, DRAGON_ROSE, |ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                        if ui
                            .small_button(RichText::new("Cerrar").color(PURPUR_MIST))
                            .clicked()
                        {
                            dismiss_kb_err = true;
                        }
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.label(RichText::new(kb_err).small().color(DRAGON_ROSE));
                        });
                    });
                });
                if dismiss_kb_err {
                    self.keybinds_error = None;
                }
            }

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                let apply_label = if selected_count == count {
                    if count == 1 {
                        "Aplicar esta tecla".to_string()
                    } else {
                        "Aplicar solo estas teclas".to_string()
                    }
                } else if selected_count == 1 {
                    "Aplicar 1 tecla seleccionada".to_string()
                } else {
                    format!("Aplicar {selected_count} teclas seleccionadas")
                };
                if primary_button(ui, &apply_label, !self.is_busy && selected_count > 0).clicked() {
                    apply_now = true;
                }
                if secondary_button(ui, "Mantener mis teclas", !self.is_busy).clicked() {
                    dismiss_now = true;
                }
            });
        });

        if apply_now {
            self.trigger_apply_pending_keybinds();
        } else if dismiss_now {
            self.trigger_dismiss_pending_keybinds();
        }
    }

    fn render_alerts(&self, ui: &mut Ui) {
        for warning in &self.warnings {
            show_banner(ui, CHORUS_AMBER, |ui| {
                ui.label(
                    RichText::new(format!("Advertencia: {warning}"))
                        .small()
                        .color(CHORUS_AMBER),
                );
            });
        }

        if let Some(error) = &self.last_error {
            show_banner(ui, DRAGON_ROSE, |ui| {
                ui.label(RichText::new(error).small().color(DRAGON_ROSE));
            });
        }
    }

    fn render_footer_panel(&mut self, ui: &mut Ui) {
        centered_column(ui, MAX_CONTENT_WIDTH, |ui| {
            let update_blocks_sync = self
                .update_available
                .as_ref()
                .is_some_and(|u| u.mandatory);
            let pending_keybinds_blocks_sync = self.has_blocking_pending_keybinds();
            let can_sync = !self.is_busy
                && !update_blocks_sync
                && !pending_keybinds_blocks_sync
                && self.target_dir.is_some()
                && self.has_manifest_url;

            let primary_label = if self
                .pack_summary
                .as_ref()
                .is_some_and(|s| s.has_existing_install)
            {
                "Actualizar"
            } else {
                "Instalar"
            };

            ui.horizontal(|ui| {
                if primary_button(ui, primary_label, can_sync).clicked() {
                    self.trigger_sync(false);
                }
                if secondary_button(ui, "Reparar", can_sync).clicked() {
                    self.trigger_sync(true);
                }
                if secondary_button(
                    ui,
                    "Buscar actualizaciones",
                    !self.is_busy && self.has_manifest_url,
                )
                .clicked()
                {
                    self.request_remote_check();
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let pct = (self.progress.clamp(0.0, 1.0) * 100.0).round() as u32;
                    ui.label(RichText::new(format!("{pct}%")).small().color(PURPUR_MIST));
                });
            });

            if pending_keybinds_blocks_sync {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Elegí primero una opción en el aviso de controles recomendados para habilitar Actualizar.",
                    )
                    .small()
                    .color(CHORUS_AMBER),
                );
            }

            ui.add_space(8.0);
            shulker_progress_bar(ui, self.progress, self.is_busy);

            if let Some((title, subtitle)) = self.sync_completed_notice.clone() {
                ui.add_space(8.0);
                let mut dismiss = false;
                show_banner(ui, ENDER_EMERALD, |ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                        if ui
                            .small_button(RichText::new("Cerrar").color(PURPUR_MIST))
                            .clicked()
                        {
                            dismiss = true;
                        }
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(RichText::new(title).strong().color(ENDER_EMERALD));
                            ui.add_space(2.0);
                            ui.label(RichText::new(subtitle).small().color(END_PEARL));
                        });
                    });
                });
                if dismiss {
                    self.sync_completed_notice = None;
                }
            }

            if let Some(diag) = self.diagnostic_result.clone() {
                ui.add_space(8.0);
                let mut clear_diag = false;
                show_banner(ui, ENDER_EMERALD, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("Diagnóstico subido ({}):", diag.source_name))
                                .small()
                                .strong()
                                .color(END_PEARL),
                        );
                        ui.hyperlink(&diag.url);
                        if ui
                            .small_button(RichText::new("Copiar enlace").color(END_PEARL))
                            .clicked()
                        {
                            ui.ctx().copy_text(diag.url.clone());
                            self.diagnostic_copied = true;
                        }
                        if self.diagnostic_copied {
                            ui.label(RichText::new("(copiado)").small().color(ENDER_EMERALD));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button(RichText::new("Cerrar").color(PURPUR_MIST))
                                .clicked()
                            {
                                clear_diag = true;
                            }
                        });
                    });
                    if !diag.untracked_mods.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "Se detectaron {} mod(s) externos en mods/: {}",
                                diag.untracked_mods.len(),
                                diag.untracked_mods
                                    .iter()
                                    .take(5)
                                    .cloned()
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ))
                            .small()
                            .color(CHORUS_AMBER),
                        );
                    }
                });
                if clear_diag {
                    self.diagnostic_result = None;
                    self.diagnostic_copied = false;
                }
            } else if let Some(diag_err) = self.diagnostic_error.clone() {
                ui.add_space(8.0);
                let mut clear_err = false;
                show_banner(ui, CHORUS_AMBER, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("Diagnóstico: {diag_err}"))
                                .small()
                                .color(CHORUS_AMBER),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button(RichText::new("Cerrar").color(PURPUR_MIST))
                                .clicked()
                            {
                                clear_err = true;
                            }
                        });
                    });
                });
                if clear_err {
                    self.diagnostic_error = None;
                }
            }

            ui.add_space(8.0);

            let toggle_text = if self.show_technical_section {
                "Ocultar logs técnicos"
            } else {
                "Mostrar logs técnicos"
            };
            ui.horizontal(|ui| {
                let chevron_color = if self.show_technical_section {
                    SHULKER_VIOLET_HOVER
                } else {
                    PURPUR_MIST
                };
                let mut toggle_logs = false;
                if draw_chevron(ui, self.show_technical_section, chevron_color).clicked() {
                    toggle_logs = true;
                }
                if ui
                    .add(
                        Button::new(RichText::new(toggle_text).small().color(PURPUR_MIST))
                            .frame(false),
                    )
                    .clicked()
                {
                    toggle_logs = true;
                }
                if toggle_logs {
                    self.show_technical_section = !self.show_technical_section;
                }

                ui.add_space(8.0);
                let diag_label = if self.diagnostics_busy {
                    "Subiendo diagnóstico..."
                } else {
                    "Diagnóstico (mclo.gs)"
                };
                if ui
                    .add_enabled(
                        !self.diagnostics_busy && self.target_dir.is_some(),
                        Button::new(RichText::new(diag_label).small().color(END_PEARL))
                            .fill(PURPUR_ELEVATED)
                            .stroke(Stroke::new(1.0, SHULKER_SHELL))
                            .corner_radius(CornerRadius::same(6)),
                    )
                    .on_hover_text(
                        "Analiza la instancia y sube el último crash report o latest.log a mclo.gs",
                    )
                    .clicked()
                {
                    self.trigger_diagnostics();
                }

                draw_creator_signature(ui, APP_NAME, env!("CARGO_PKG_VERSION"));
            });

            if self.show_technical_section {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Logs técnicos").small().color(PURPUR_MIST));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button(RichText::new("Copiar logs").color(PURPUR_MIST))
                            .clicked()
                        {
                            let all_logs = self
                                .logs
                                .iter()
                                .cloned()
                                .collect::<Vec<_>>()
                                .join("\n");
                            ui.ctx().copy_text(all_logs);
                        }
                    });
                });

                Frame::new()
                    .fill(END_VOID)
                    .stroke(egui::Stroke::new(1.0, theme::SHULKER_SHELL))
                    .corner_radius(egui::CornerRadius::same(theme::CONTROL_RADIUS))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ScrollArea::vertical()
                            .id_salt("technical_logs_scroll")
                            .max_height(150.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                if self.logs.is_empty() {
                                    ui.label(
                                        RichText::new("Sin actividad registrada todavía.")
                                            .monospace()
                                            .color(PURPUR_MIST),
                                    );
                                } else {
                                    for line in &self.logs {
                                        ui.label(RichText::new(line).monospace().color(END_PEARL));
                                    }
                                }
                            });
                    });
            }
        });
    }
}

impl eframe::App for ShulkerSyncApp {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events();
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        Panel::bottom("shulker_sticky_footer")
            .frame(sticky_footer_frame())
            .show_separator_line(true)
            .show(ui, |ui| {
                self.render_footer_panel(ui);
            });

        let panel_frame = Frame::new()
            .fill(END_VOID)
            .inner_margin(Margin::same(16));

        CentralPanel::default()
            .frame(panel_frame)
            .show(ui, |ui| {
                draw_end_particles_background(ui, ui.max_rect());
                ui.set_min_size(Vec2::new(480.0, 240.0));
                self.render_contents(ui);
            });
    }
}

/// Centra horizontalmente el contenido hasta `max_width` sin afectar ventanas angostas.
fn centered_column(ui: &mut Ui, max_width: f32, add_contents: impl FnOnce(&mut Ui)) {
    let avail = ui.available_width();
    let target_w = avail.min(max_width).max(320.0).min(avail);
    let side_pad = ((avail - target_w) * 0.5).max(0.0);
    let orig_spacing_x = ui.spacing().item_spacing.x;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        if side_pad > 0.0 {
            ui.add_space(side_pad);
        }
        ui.allocate_ui_with_layout(
            Vec2::new(target_w, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.spacing_mut().item_spacing.x = orig_spacing_x;
                ui.set_width(target_w);
                add_contents(ui);
            },
        );
    });
}

fn render_keybind_conflicts_list(ui: &mut Ui, id_salt: &str, conflicts: &[KeybindConflict]) {
    let draw_rows = |ui: &mut Ui| {
        for conflict in conflicts {
            let group_suffix = if conflict.action_group.is_empty() {
                String::new()
            } else {
                format!(" · {}", conflict.action_group)
            };
            if let Some(old_key) = &conflict.current_key {
                ui.label(
                    RichText::new(format!(
                        "• {}{group_suffix}: tenías {} -> pasará a {}",
                        conflict.action_label, old_key, conflict.new_key
                    ))
                    .small()
                    .color(END_PEARL),
                );
            }
            if !conflict.colliding_actions.is_empty() {
                ui.label(
                    RichText::new(format!(
                        "• Tecla {} ({}{group_suffix}) choca con tu función actual: {}",
                        conflict.new_key,
                        conflict.action_label,
                        conflict.colliding_actions.join(", ")
                    ))
                    .small()
                    .color(CHORUS_AMBER),
                );
            }
        }
    };

    if conflicts.len() <= 4 {
        draw_rows(ui);
    } else {
        ScrollArea::vertical()
            .id_salt(id_salt)
            .min_scrolled_height(160.0)
            .max_height(200.0)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                draw_rows(ui);
            });
    }
}

fn render_keybinds_preview_list(
    ui: &mut Ui,
    id_salt: &str,
    keybinds: &[RecommendedKeybind],
    conflicts: &[KeybindConflict],
    excluded: &mut HashSet<String>,
    enabled: bool,
) -> bool {
    let mut selection_changed = false;
    let total_count = keybinds.len();
    let selected_count = keybinds
        .iter()
        .filter(|kb| !excluded.contains(&kb.key))
        .count();
    let is_all = total_count > 0 && selected_count == total_count;

    ui.indent(id_salt, |ui| {
        Frame::new()
            .fill(END_VOID)
            .stroke(Stroke::new(1.0, SHULKER_SHELL))
            .corner_radius(CornerRadius::same(CONTROL_RADIUS))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{selected_count} de {total_count} seleccionadas"))
                            .small()
                            .color(PURPUR_MIST),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(
                                enabled && selected_count > 0,
                                Button::new(RichText::new("Ninguno").small().color(PURPUR_MIST))
                                    .fill(PURPUR_ELEVATED)
                                    .stroke(Stroke::new(1.0, SHULKER_SHELL))
                                    .corner_radius(CornerRadius::same(6)),
                            )
                            .clicked()
                        {
                            for kb in keybinds {
                                excluded.insert(kb.key.clone());
                            }
                            selection_changed = true;
                        }
                        if ui
                            .add_enabled(
                                enabled && !is_all,
                                Button::new(RichText::new("Todos").small().color(END_PEARL))
                                    .fill(PURPUR_ELEVATED)
                                    .stroke(Stroke::new(1.0, SHULKER_SHELL))
                                    .corner_radius(CornerRadius::same(6)),
                            )
                            .clicked()
                        {
                            for kb in keybinds {
                                excluded.remove(&kb.key);
                            }
                            selection_changed = true;
                        }
                    });
                });

                ui.add_space(6.0);

                let mut render_rows = |ui: &mut Ui| {
                    for (idx, kb) in keybinds.iter().enumerate() {
                        if idx > 0 {
                            ui.add_space(4.0);
                        }
                        let mut checked = !excluded.contains(&kb.key);
                        let conflict = conflicts.iter().find(|c| c.key == kb.key);
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(enabled, egui::Checkbox::without_text(&mut checked))
                                .changed()
                            {
                                if checked {
                                    excluded.remove(&kb.key);
                                } else {
                                    excluded.insert(kb.key.clone());
                                }
                                selection_changed = true;
                            }

                            let label_color = if !checked {
                                PURPUR_MIST
                            } else if conflict.is_some() {
                                CHORUS_AMBER
                            } else {
                                END_PEARL
                            };
                            ui.label(
                                RichText::new(kb.display_label()).small().color(label_color),
                            );
                            if !kb.group.trim().is_empty() {
                                ui.label(
                                    RichText::new(format!("({})", kb.group))
                                        .small()
                                        .color(PURPUR_MIST),
                                );
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if let Some(c) = conflict.filter(|_| checked) {
                                        let badge_text = match &c.current_key {
                                            Some(old) => format!("{old} -> {}", c.new_key),
                                            None => c.new_key.clone(),
                                        };
                                        pill_badge(ui, &badge_text, CHORUS_AMBER);
                                    } else {
                                        let pill_color = if checked {
                                            SHULKER_VIOLET_HOVER
                                        } else {
                                            PURPUR_MIST
                                        };
                                        pill_badge(ui, &kb.display_key_name(), pill_color);
                                    }
                                    if let Some(ctx_label) = kb.display_context_label() {
                                        pill_badge(ui, &ctx_label, PURPUR_MIST);
                                    }
                                },
                            );
                        });

                        if let Some(c) = conflict.filter(|_| checked) {
                            let mut parts = Vec::new();
                            if let Some(old) = &c.current_key {
                                parts.push(format!("En tu options.txt tenías {old}"));
                            }
                            if !c.colliding_actions.is_empty() {
                                parts.push(format!(
                                    "tecla {} choca con tu función actual: {}",
                                    c.new_key,
                                    c.colliding_actions.join(", ")
                                ));
                            }
                            if !parts.is_empty() {
                                ui.horizontal(|ui| {
                                    ui.add_space(28.0);
                                    ui.label(
                                        RichText::new(format!("• {}", parts.join(" · ")))
                                            .small()
                                            .color(CHORUS_AMBER),
                                    );
                                });
                            }
                        }
                    }
                };

                if keybinds.len() <= 6 {
                    render_rows(ui);
                } else {
                    ScrollArea::vertical()
                        .id_salt(format!("{id_salt}_scroll"))
                        .min_scrolled_height(280.0)
                        .max_height(320.0)
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            render_rows(ui);
                        });
                }
            });
    });

    selection_changed
}

#[must_use]
fn category_ui_label(category: FileCategory) -> &'static str {
    match category {
        FileCategory::Required => "Obligatorios del servidor",
        FileCategory::ClientMod => "Mods recomendados",
        FileCategory::ClientVisuals => "Mejoras visuales recomendadas",
        FileCategory::ClientConfig => "Configuraciones recomendadas",
    }
}

#[must_use]
fn format_human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn test_runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    }

    #[test]
    fn processes_worker_events_and_dispatches_commands() -> Result<(), Box<dyn std::error::Error>> {
        let rt = test_runtime()?;
        let dir = tempdir()?;
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let prefs = UserPreferences {
            manifest_url_override: Some("https://example.com/manifest.json".to_string()),
            last_target_dir: Some(dir.path().to_path_buf()),
            ..UserPreferences::default()
        };

        let mut app = ShulkerSyncApp::new_with_detected_launchers(
            cmd_tx,
            event_rx,
            rt.handle().clone(),
            None,
            prefs,
            Vec::new(),
        );

        // Startup triggers initial CheckRemote when manifest URL is configured
        assert!(matches!(cmd_rx.try_recv()?, UiCommand::CheckRemote { .. }));

        // Simulate worker delivering PackSummary + UpdateAvailable + Warning + Progress
        event_tx.send(WorkerEvent::UpdateAvailable(UpdateInfo {
            current_version: "0.1.0".to_string(),
            latest_version: "0.2.0".to_string(),
            mandatory: false,
            notes: "Mejoras".to_string(),
            download_url: "https://example.com/shulkersync".to_string(),
            sha256: "a".repeat(64),
        }))?;
        event_tx.send(WorkerEvent::PackSummary(PackSummary {
            server_name: "End Realms".to_string(),
            server_slug: "end-realms".to_string(),
            minecraft_version: "1.21.1".to_string(),
            modloader: ModloaderSpec::NeoForge("21.1.268".to_string()),
            required_java: 21,
            available_optional_categories: vec![
                FileCategory::ClientMod,
                FileCategory::ClientVisuals,
            ],
            optional_groups: vec![
                OptionalGroup {
                    id: "mas-fps".to_string(),
                    name: "Más FPS".to_string(),
                    description: "Prioriza fluidez y rendimiento".to_string(),
                    include_categories: vec![FileCategory::ClientMod, FileCategory::ClientConfig],
                    include_files: vec![],
                    exclude_files: vec![],
                },
                OptionalGroup {
                    id: "mas-realismo".to_string(),
                    name: "Más realismo".to_string(),
                    description: "Activa mejoras visuales y animaciones".to_string(),
                    include_categories: vec![
                        FileCategory::ClientMod,
                        FileCategory::ClientVisuals,
                        FileCategory::ClientConfig,
                    ],
                    include_files: vec![],
                    exclude_files: vec![],
                },
            ],
            optional_files: vec![
                OptionalFileItem {
                    path: "mods/sodium-neoforge-0.8.15+mc1.21.1.jar".to_string(),
                    display_name: "Sodium".to_string(),
                    description: "Optimiza el motor gráfico y aumenta los FPS.".to_string(),
                    category: FileCategory::ClientMod,
                    kind_label: "Mod",
                    size: 910_200,
                    groups: vec![],
                },
                OptionalFileItem {
                    path: "resourcepacks/FreshAnimations_v1.11.2_1.20+.zip".to_string(),
                    display_name: "Fresh Animations".to_string(),
                    description: "Animaciones fluidas para los mobs.".to_string(),
                    category: FileCategory::ClientVisuals,
                    kind_label: "Resourcepack",
                    size: 2_048_000,
                    groups: vec![],
                },
            ],
            recommended_keybinds: vec![],
            recommended_keybind_conflicts: vec![],
            pending_keybinds: vec![],
            pending_keybind_conflicts: vec![],
            pending_changes: Some(3),
            has_existing_install: false,
        }))?;
        event_tx.send(WorkerEvent::Warning("TLauncher warning".to_string()))?;
        event_tx.send(WorkerEvent::Progress(1.5))?; // clamps to 1.0

        app.drain_events();

        assert!(app.update_available.is_some());
        assert_eq!(app.status_text, "3 cambios pendientes");
        assert_eq!(app.warnings.len(), 1);
        assert!((app.progress - 1.0).abs() < f32::EPSILON);
        assert_eq!(app.emblem_state(), EmblemState::Idle);

        // Trigger repair sync and inspect outgoing UiCommand
        app.trigger_sync(true);
        assert_eq!(app.emblem_state(), EmblemState::Working);
        let sync_cmd = cmd_rx.try_recv()?;
        assert!(matches!(
            sync_cmd,
            UiCommand::Sync {
                repair: true,
                mode: LauncherMode::Generic,
                ..
            }
        ));

        // Done transitions emblem to Synced
        event_tx.send(WorkerEvent::Done {
            downloaded: 3,
            deleted: 0,
            preserved: 1,
            unchanged: 2,
        })?;
        app.drain_events();
        assert_eq!(app.emblem_state(), EmblemState::Synced);
        assert_eq!(app.status_text, "Tu Shulker está lista para jugar");

        // Error transitions emblem to Error
        event_tx.send(WorkerEvent::Error("boom".to_string()))?;
        app.drain_events();
        assert_eq!(app.emblem_state(), EmblemState::Error);

        Ok(())
    }

    #[test]
    fn falls_back_from_deleted_saved_path_and_switches_detected_launchers()
    -> Result<(), Box<dyn std::error::Error>> {
        let rt = test_runtime()?;
        let mc_dir = tempdir()?;
        let prism_dir = tempdir()?;
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let (_event_tx, event_rx) = mpsc::unbounded_channel();

        // Simulate stale deleted path in preferences.json + two detected launchers
        let prefs = UserPreferences {
            manifest_url_override: None,
            last_target_dir: Some(PathBuf::from("/nonexistent/deleted/launcher-dir")),
            ..UserPreferences::default()
        };
        let detected = vec![
            DetectedLauncher {
                mode: LauncherMode::PrismInstance,
                path: prism_dir.path().to_path_buf(),
                last_activity_secs: 200,
                has_existing_sync: false,
            },
            DetectedLauncher {
                mode: LauncherMode::Standard,
                path: mc_dir.path().to_path_buf(),
                last_activity_secs: 100,
                has_existing_sync: false,
            },
        ];

        let mut app = ShulkerSyncApp::new_with_detected_launchers(
            cmd_tx,
            event_rx,
            rt.handle().clone(),
            None,
            prefs,
            detected.clone(),
        );

        // Deleted saved path ignored -> picked top-ranked Prism launcher automatically
        assert_eq!(app.target_dir.as_deref(), Some(prism_dir.path()));
        assert_eq!(app.effective_mode(), LauncherMode::PrismInstance);

        // Switching to Standard candidate updates path and effective mode cleanly
        app.select_detected_launcher(&detected[1]);
        assert_eq!(app.target_dir.as_deref(), Some(mc_dir.path()));
        assert_eq!(app.effective_mode(), LauncherMode::Standard);

        // RAM opt-in sends Some(...) for managed launchers and None when user disables it
        assert!(app.effective_ram_allocation().is_some());
        app.manage_launcher_ram = false;
        assert!(app.effective_ram_allocation().is_none());

        // JVM args opt-in sends Some(Auto) for Standard/Prism, respects preset/custom, and None when disabled
        assert_eq!(
            app.effective_jvm_args_config(),
            Some(JvmArgsConfig {
                preset: JvmArgsPreset::Auto,
                custom_args: None,
            })
        );
        app.jvm_args_preset = JvmArgsPreset::Custom;
        app.custom_jvm_args = "  -XX:+UseG1GC\n-Dfoo=bar ".to_string();
        assert_eq!(
            app.effective_jvm_args_config(),
            Some(JvmArgsConfig {
                preset: JvmArgsPreset::Custom,
                custom_args: Some("-XX:+UseG1GC -Dfoo=bar".to_string()),
            })
        );
        app.manage_launcher_jvm_args = false;
        assert!(app.effective_jvm_args_config().is_none());

        Ok(())
    }

    #[test]
    fn renders_full_layout_headlessly_without_panicking() -> Result<(), Box<dyn std::error::Error>> {
        let rt = test_runtime()?;
        let dir = tempdir()?;
        let other_dir = tempdir()?;
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let prefs = UserPreferences {
            manifest_url_override: Some("https://example.com/manifest.json".to_string()),
            last_target_dir: Some(dir.path().to_path_buf()),
            ..UserPreferences::default()
        };

        let detected = vec![
            DetectedLauncher {
                mode: LauncherMode::PrismInstance,
                path: dir.path().to_path_buf(),
                last_activity_secs: 200,
                has_existing_sync: false,
            },
            DetectedLauncher {
                mode: LauncherMode::Standard,
                path: other_dir.path().to_path_buf(),
                last_activity_secs: 100,
                has_existing_sync: false,
            },
        ];

        let mut app = ShulkerSyncApp::new_with_detected_launchers(
            cmd_tx,
            event_rx,
            rt.handle().clone(),
            None,
            prefs,
            detected,
        );
        app.show_technical_section = true;
        app.expanded_keybinds = true;
        app.expanded_categories.insert(FileCategory::ClientMod);
        app.expanded_categories.insert(FileCategory::ClientVisuals);

        event_tx.send(WorkerEvent::UpdateAvailable(UpdateInfo {
            current_version: "0.1.0".to_string(),
            latest_version: "0.2.0".to_string(),
            mandatory: true,
            notes: "Release notes".to_string(),
            download_url: "https://example.com/bin".to_string(),
            sha256: "b".repeat(64),
        }))?;
        event_tx.send(WorkerEvent::PackSummary(PackSummary {
            server_name: "End Realms".to_string(),
            server_slug: "end-realms".to_string(),
            minecraft_version: "1.21.1".to_string(),
            modloader: ModloaderSpec::NeoForge("21.1.268".to_string()),
            required_java: 21,
            available_optional_categories: vec![
                FileCategory::ClientMod,
                FileCategory::ClientVisuals,
            ],
            optional_groups: vec![
                OptionalGroup {
                    id: "mas-fps".to_string(),
                    name: "Más FPS".to_string(),
                    description: "Prioriza fluidez y rendimiento".to_string(),
                    include_categories: vec![FileCategory::ClientMod, FileCategory::ClientConfig],
                    include_files: vec![],
                    exclude_files: vec![],
                },
                OptionalGroup {
                    id: "mas-realismo".to_string(),
                    name: "Más realismo".to_string(),
                    description: "Activa mejoras visuales y animaciones".to_string(),
                    include_categories: vec![
                        FileCategory::ClientMod,
                        FileCategory::ClientVisuals,
                        FileCategory::ClientConfig,
                    ],
                    include_files: vec![],
                    exclude_files: vec![],
                },
            ],
            optional_files: vec![
                OptionalFileItem {
                    path: "mods/sodium-neoforge-0.8.15+mc1.21.1.jar".to_string(),
                    display_name: "Sodium".to_string(),
                    description: "Optimiza el motor gráfico y aumenta los FPS.".to_string(),
                    category: FileCategory::ClientMod,
                    kind_label: "Mod",
                    size: 910_200,
                    groups: vec![],
                },
                OptionalFileItem {
                    path: "resourcepacks/FreshAnimations_v1.11.2_1.20+.zip".to_string(),
                    display_name: "Fresh Animations".to_string(),
                    description: "Animaciones fluidas para los mobs.".to_string(),
                    category: FileCategory::ClientVisuals,
                    kind_label: "Resourcepack",
                    size: 2_048_000,
                    groups: vec![],
                },
            ],
            recommended_keybinds: vec![RecommendedKeybind {
                key: "key_gui.xaero_new_waypoint".to_string(),
                value: "key.keyboard.i".to_string(),
                label: "Nuevo Waypoint".to_string(),
                group: "Xaero's Minimap".to_string(),
                context: "world".to_string(),
            }],
            recommended_keybind_conflicts: vec![KeybindConflict {
                key: "key_gui.xaero_new_waypoint".to_string(),
                action_label: "Nuevo Waypoint".to_string(),
                action_group: "Xaero's Minimap".to_string(),
                current_key: Some("B".to_string()),
                new_key: "I".to_string(),
                colliding_actions: vec!["Inventario".to_string()],
            }],
            pending_keybinds: vec![RecommendedKeybind {
                key: "key_gui.xaero_new_waypoint".to_string(),
                value: "key.keyboard.i".to_string(),
                label: "Nuevo Waypoint".to_string(),
                group: "Xaero's Minimap".to_string(),
                context: "world".to_string(),
            }],
            pending_keybind_conflicts: vec![KeybindConflict {
                key: "key_gui.xaero_new_waypoint".to_string(),
                action_label: "Nuevo Waypoint".to_string(),
                action_group: "Xaero's Minimap".to_string(),
                current_key: Some("B".to_string()),
                new_key: "I".to_string(),
                colliding_actions: vec!["Inventario".to_string()],
            }],
            pending_changes: Some(2),
            has_existing_install: true,
        }))?;
        event_tx.send(WorkerEvent::ServerStatus(ServerStatus::Online {
            online_players: 4,
            max_players: 20,
            latency_ms: 42,
            version_name: Some("NeoForge 1.21.1".to_string()),
        }))?;
        event_tx.send(WorkerEvent::DiagnosticUploaded(UploadedDiagnostic {
            source_name: "logs/latest.log".to_string(),
            url: "https://mclo.gs/test123".to_string(),
            untracked_mods: vec!["extra.jar".to_string()],
            findings: vec![],
        }))?;
        event_tx.send(WorkerEvent::Log("Test log entry".to_string()))?;
        app.drain_events();

        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);

        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            Panel::bottom("test_sticky_footer")
                .frame(sticky_footer_frame())
                .show(ui, |ui| {
                    app.render_footer_panel(ui);
                });
            CentralPanel::default().show(ui, |ui| {
                app.render_contents(ui);
            });
        });
        assert!(!output.shapes.is_empty());
        output.textures_delta.clear();

        // Con pending_keybinds en instalación existente, trigger_sync queda bloqueado hasta decidir
        assert!(app.has_blocking_pending_keybinds());

        // Cuando el usuario decide (pending_keybinds vacío), se desbloquea Actualizar y aparece la opción permanente
        if let Some(summary) = &mut app.pack_summary {
            summary.pending_keybinds.clear();
        }
        assert!(!app.has_blocking_pending_keybinds());

        // Simula vista previa de conflictos al tocar "Aplicar recomendadas"
        event_tx.send(WorkerEvent::KeybindConflictsPreview(vec![KeybindConflict {
            key: "key_gui.xaero_new_waypoint".to_string(),
            action_label: "Nuevo Waypoint".to_string(),
            action_group: "Xaero's Minimap".to_string(),
            current_key: Some("B".to_string()),
            new_key: "I".to_string(),
            colliding_actions: vec!["Inventario".to_string()],
        }]))?;
        app.drain_events();
        assert!(app.confirm_apply_keybinds.is_some());

        let mut output_after = ctx.run_ui(egui::RawInput::default(), |ui| {
            Panel::bottom("test_sticky_footer_after")
                .frame(sticky_footer_frame())
                .show(ui, |ui| {
                    app.render_footer_panel(ui);
                });
            CentralPanel::default().show(ui, |ui| {
                app.render_contents(ui);
            });
        });
        assert!(!output_after.shapes.is_empty());
        output_after.textures_delta.clear();

        Ok(())
    }

    #[test]
    fn partial_keybind_selection_dispatches_only_selected_keys()
    -> Result<(), Box<dyn std::error::Error>> {
        let rt = test_runtime()?;
        let dir = tempdir()?;
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let prefs = UserPreferences {
            manifest_url_override: Some("https://example.com/manifest.json".to_string()),
            last_target_dir: Some(dir.path().to_path_buf()),
            ..UserPreferences::default()
        };

        let mut app = ShulkerSyncApp::new_with_detected_launchers(
            cmd_tx,
            event_rx,
            rt.handle().clone(),
            None,
            prefs,
            Vec::new(),
        );
        let _ = cmd_rx.try_recv()?; // startup CheckRemote

        let kb_a = RecommendedKeybind {
            key: "key_gui.xaero_enlarge_map".to_string(),
            value: "key.keyboard.z".to_string(),
            label: "Agrandar minimapa".to_string(),
            group: "Xaero's Minimap".to_string(),
            context: "world".to_string(),
        };
        let kb_b = RecommendedKeybind {
            key: "key_gui.xaero_new_waypoint".to_string(),
            value: "key.keyboard.i".to_string(),
            label: "Crear marca (waypoint)".to_string(),
            group: "Xaero's Minimap".to_string(),
            context: "world".to_string(),
        };

        // 1. Cartel amarillo (instalación existente con 2 pendientes): deseleccionamos kb_b
        event_tx.send(WorkerEvent::PackSummary(PackSummary {
            server_name: "Test".to_string(),
            server_slug: "test".to_string(),
            minecraft_version: "1.21.1".to_string(),
            modloader: ModloaderSpec::NeoForge("21.1.268".to_string()),
            required_java: 21,
            available_optional_categories: vec![],
            optional_groups: vec![],
            optional_files: vec![],
            recommended_keybinds: vec![kb_a.clone(), kb_b.clone()],
            recommended_keybind_conflicts: vec![],
            pending_keybinds: vec![kb_a.clone(), kb_b.clone()],
            pending_keybind_conflicts: vec![],
            pending_changes: Some(0),
            has_existing_install: true,
        }))?;
        app.drain_events();

        app.excluded_keybinds.insert(kb_b.key.clone());
        app.trigger_apply_pending_keybinds();
        match cmd_rx.try_recv()? {
            UiCommand::ApplyPendingKeybindsOnly { selected_keys, .. } => {
                assert_eq!(selected_keys, vec![kb_a.key.clone()]);
            }
            other => panic!("expected ApplyPendingKeybindsOnly, got {other:?}"),
        }

        // 2. Controles recomendados (sin pendientes): vista previa y aplicación parcial de kb_a
        event_tx.send(WorkerEvent::PackSummary(PackSummary {
            server_name: "Test".to_string(),
            server_slug: "test".to_string(),
            minecraft_version: "1.21.1".to_string(),
            modloader: ModloaderSpec::NeoForge("21.1.268".to_string()),
            required_java: 21,
            available_optional_categories: vec![],
            optional_groups: vec![],
            optional_files: vec![],
            recommended_keybinds: vec![kb_a.clone(), kb_b.clone()],
            recommended_keybind_conflicts: vec![],
            pending_keybinds: vec![],
            pending_keybind_conflicts: vec![],
            pending_changes: Some(0),
            has_existing_install: true,
        }))?;
        app.drain_events();

        app.excluded_keybinds.insert(kb_b.key.clone());
        app.request_keybind_conflicts_preview();
        match cmd_rx.try_recv()? {
            UiCommand::PreviewKeybindConflicts { selected_keys, .. } => {
                assert_eq!(selected_keys, vec![kb_a.key.clone()]);
            }
            other => panic!("expected PreviewKeybindConflicts, got {other:?}"),
        }

        app.trigger_apply_all_recommended_keybinds();
        match cmd_rx.try_recv()? {
            UiCommand::ApplyAllRecommendedKeybinds { selected_keys, .. } => {
                assert_eq!(selected_keys, vec![kb_a.key.clone()]);
            }
            other => panic!("expected ApplyAllRecommendedKeybinds, got {other:?}"),
        }

        // 3. Feedback de teclas aplicadas queda en `keybinds_notice` (no en `sync_completed_notice`)
        event_tx.send(WorkerEvent::KeybindsApplied {
            applied: 1,
            unchanged: false,
        })?;
        app.drain_events();
        assert!(app.keybinds_notice.is_some());
        assert!(app.sync_completed_notice.is_none());

        Ok(())
    }

    #[test]
    fn sync_completed_notice_renders_in_sticky_footer_not_top_alerts()
    -> Result<(), Box<dyn std::error::Error>> {
        let rt = test_runtime()?;
        let dir = tempdir()?;
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let prefs = UserPreferences {
            manifest_url_override: Some("https://example.com/manifest.json".to_string()),
            last_target_dir: Some(dir.path().to_path_buf()),
            ..UserPreferences::default()
        };

        let mut app = ShulkerSyncApp::new_with_detected_launchers(
            cmd_tx,
            event_rx,
            rt.handle().clone(),
            None,
            prefs,
            Vec::new(),
        );

        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(640.0, 680.0),
            )),
            ..Default::default()
        };

        let measure = |app: &mut ShulkerSyncApp, id_suffix: &str| -> (f32, f32) {
            let mut footer_h = 0.0;
            let mut alerts_h = 0.0;
            let mut output = ctx.run_ui(raw_input.clone(), |ui| {
                let footer_resp = Panel::bottom(format!("test_footer_{id_suffix}"))
                    .frame(sticky_footer_frame())
                    .show(ui, |ui| {
                        app.render_footer_panel(ui);
                    });
                footer_h = footer_resp.response.rect.height();

                CentralPanel::default().show(ui, |ui| {
                    let alerts_resp = ui.vertical(|ui| {
                        app.render_alerts(ui);
                    });
                    alerts_h = alerts_resp.response.rect.height();
                });
            });
            output.textures_delta.clear();
            (footer_h, alerts_h)
        };

        let (footer_before, alerts_before) = measure(&mut app, "before");

        event_tx.send(WorkerEvent::Done {
            downloaded: 3,
            deleted: 0,
            preserved: 1,
            unchanged: 10,
        })?;
        app.drain_events();
        assert!(app.sync_completed_notice.is_some());

        let (footer_after, alerts_after) = measure(&mut app, "after");

        assert!(
            footer_after > footer_before + 20.0,
            "expected green completion banner inside sticky footer (before={footer_before}, after={footer_after})"
        );
        assert!(
            (alerts_after - alerts_before).abs() < 1.0,
            "expected top alerts area unchanged by sync_completed_notice (before={alerts_before}, after={alerts_after})"
        );

        Ok(())
    }
}
