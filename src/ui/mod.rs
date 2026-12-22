pub mod theme;

use std::collections::VecDeque;
use std::path::PathBuf;

use egui::{CentralPanel, ComboBox, Frame, Margin, RichText, ScrollArea, TextEdit, Ui, Vec2};
use tokio::sync::mpsc;

use crate::config::{APP_NAME, AppPaths, UserPreferences, save_preferences};
use crate::launcher::{
    LauncherMode, detect_default_launcher_dir, detect_launcher_mode, is_prism_root_dir,
};
use crate::manifest::FileCategory;
use crate::ui::theme::{
    CHORUS_AMBER, DRAGON_ROSE, END_PEARL, END_VOID, ENDER_EMERALD, EmblemState, PURPUR_MIST,
    SHULKER_VIOLET, SHULKER_VIOLET_HOVER, banner_frame, card_frame, draw_end_particles_background,
    draw_shulker_emblem, pill_badge, primary_button, secondary_button, shulker_progress_bar,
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

/// Summary of the remote server manifest sent from the async worker to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackSummary {
    pub server_name: String,
    pub server_slug: String,
    pub minecraft_version: String,
    pub neoforge_version: Option<String>,
    pub required_java: u32,
    pub available_optional_categories: Vec<FileCategory>,
    pub pending_changes: Option<usize>,
    pub has_existing_install: bool,
}

/// Commands dispatched from the synchronous `egui` thread to the async Tokio worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    CheckRemote {
        target_dir: Option<PathBuf>,
        mode_override: Option<LauncherMode>,
        enabled_categories: Vec<FileCategory>,
    },
    Sync {
        path: PathBuf,
        mode: LauncherMode,
        enabled_categories: Vec<FileCategory>,
        repair: bool,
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
    target_dir: Option<PathBuf>,
    target_dir_input: String,
    detected_mode: LauncherMode,
    mode_override: Option<LauncherMode>,
    enabled_categories: Vec<FileCategory>,

    pack_summary: Option<PackSummary>,
    update_available: Option<UpdateInfo>,

    status_text: String,
    progress: f32,
    is_busy: bool,
    is_synced: bool,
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
        let effective_url = prefs
            .effective_manifest_url()
            .unwrap_or_default()
            .to_string();
        let has_manifest_url = !effective_url.trim().is_empty();

        let target_dir = prefs.last_target_dir.or_else(detect_default_launcher_dir);
        let target_dir_input = target_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let detected_mode = target_dir
            .as_deref()
            .map_or(LauncherMode::Generic, detect_launcher_mode);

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
            target_dir,
            target_dir_input,
            detected_mode,
            mode_override: None,
            enabled_categories: prefs.enabled_categories,
            pack_summary: None,
            update_available: None,
            status_text: initial_status,
            progress: 0.0,
            is_busy: false,
            is_synced: false,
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
                if let Some(summary) = &mut self.pack_summary {
                    summary.pending_changes = Some(0);
                    summary.has_existing_install = true;
                }
            }
            WorkerEvent::Error(message) => {
                self.is_busy = false;
                self.is_synced = false;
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
        let prefs = UserPreferences {
            manifest_url_override: self.manifest_url_override.clone(),
            last_target_dir: self.target_dir.clone(),
            enabled_categories: self.enabled_categories.clone(),
        };
        if let Err(err) = save_preferences(&paths.preferences_path(), &prefs) {
            self.push_log(format!("[WARN] No se pudieron guardar preferencias: {err}"));
        }
    }

    pub fn set_target_dir(&mut self, path: PathBuf) {
        self.detected_mode = detect_launcher_mode(&path);
        self.target_dir_input = path.display().to_string();
        self.target_dir = Some(path);
        self.warnings.clear();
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
            enabled_categories: self.enabled_categories.clone(),
        });
    }

    pub fn trigger_sync(&mut self, repair: bool) {
        if self.is_busy {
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
        self.progress = 0.0;
        self.status_text = if repair {
            "Verificando integridad de archivos...".to_string()
        } else {
            "Preparando tu Shulker...".to_string()
        };

        let _ = self.cmd_tx.send(UiCommand::Sync {
            path,
            mode: self.effective_mode(),
            enabled_categories: self.enabled_categories.clone(),
            repair,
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
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 12.0;

                // 1. Conditional self-update banner
                self.render_update_banner(ui);

                // 2. Header: Shulker emblem + server identity + version pill + microcopy
                self.render_header(ui);

                // 3. Target directory & launcher mode card
                self.render_target_card(ui);

                // 4. Optional recommended client categories card (conditional on manifest)
                self.render_recommended_card(ui);

                // Inline warnings / error banners
                self.render_alerts(ui);

                // 5. Action zone: primary/repair buttons, progress bar, collapsible logs + URL override
                self.render_action_zone(ui);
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
                "Actualización obligatoria de {APP_NAME}: v{} → v{}",
                update.current_version, update.latest_version
            )
        } else {
            format!(
                "Nueva versión de {APP_NAME}: v{} → v{}",
                update.current_version, update.latest_version
            )
        };
        let button_label = if update.mandatory {
            "Actualizar ahora"
        } else {
            "Actualizar ShulkerSync"
        };

        banner_frame(accent).show(ui, |ui| {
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
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_button(ui, button_label, !self.is_busy).clicked() {
                        self.trigger_self_update();
                    }
                });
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
                            let pill = match &summary.neoforge_version {
                                Some(nf) => format!("MC {} · NeoForge {}", summary.minecraft_version, nf),
                                None => format!("MC {}", summary.minecraft_version),
                            };
                            pill_badge(ui, &pill, SHULKER_VIOLET_HOVER);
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

            ui.add_space(6.0);

            let previous_mode = self.effective_mode();
            let mut selected_mode = previous_mode;

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Modo de launcher:").small().color(PURPUR_MIST));

                ComboBox::from_id_salt("launcher_mode_selector")
                    .selected_text(selected_mode.label())
                    .show_ui(ui, |ui| {
                        for candidate in LauncherMode::all() {
                            ui.selectable_value(&mut selected_mode, candidate, candidate.label());
                        }
                    });

                if self.mode_override.is_some()
                    && ui
                        .small_button(RichText::new("Usar autodetectado").color(PURPUR_MIST))
                        .clicked()
                {
                    self.mode_override = None;
                    if self.has_manifest_url {
                        self.request_remote_check();
                    }
                }
            });

            if selected_mode != previous_mode {
                self.mode_override = if selected_mode == self.detected_mode {
                    None
                } else {
                    Some(selected_mode)
                };
                if self.has_manifest_url {
                    self.request_remote_check();
                }
            }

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

    fn render_recommended_card(&mut self, ui: &mut Ui) {
        let Some(available) = self
            .pack_summary
            .as_ref()
            .map(|s| s.available_optional_categories.clone())
            .filter(|cats| !cats.is_empty())
        else {
            return;
        };

        let mut changed = false;

        card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("Recomendados del cliente")
                    .strong()
                    .color(END_PEARL),
            );
            ui.label(
                RichText::new(
                    "Los archivos obligatorios del servidor se sincronizan siempre. \
                     Podés activar o desactivar extras opcionales:",
                )
                .small()
                .color(PURPUR_MIST),
            );
            ui.add_space(6.0);

            for category in available {
                let mut is_enabled = self.enabled_categories.contains(&category);
                let label = category_ui_label(category);
                if ui
                    .add_enabled(!self.is_busy, egui::Checkbox::new(&mut is_enabled, label))
                    .changed()
                {
                    changed = true;
                    if is_enabled {
                        if !self.enabled_categories.contains(&category) {
                            self.enabled_categories.push(category);
                        }
                    } else {
                        self.enabled_categories.retain(|c| *c != category);
                    }
                }
            }
        });

        if changed {
            self.persist_preferences();
            if self.has_manifest_url {
                self.request_remote_check();
            }
        }
    }

    fn render_alerts(&self, ui: &mut Ui) {
        for warning in &self.warnings {
            banner_frame(CHORUS_AMBER).show(ui, |ui| {
                ui.label(
                    RichText::new(format!("Advertencia: {warning}"))
                        .small()
                        .color(CHORUS_AMBER),
                );
            });
        }

        if let Some(error) = &self.last_error {
            banner_frame(DRAGON_ROSE).show(ui, |ui| {
                ui.label(RichText::new(error).small().color(DRAGON_ROSE));
            });
        }
    }

    fn render_action_zone(&mut self, ui: &mut Ui) {
        card_frame().show(ui, |ui| {
            let update_blocks_sync = self
                .update_available
                .as_ref()
                .is_some_and(|u| u.mandatory);
            let can_sync = !self.is_busy
                && !update_blocks_sync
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

            ui.add_space(8.0);
            shulker_progress_bar(ui, self.progress, self.is_busy);

            ui.add_space(10.0);

            let toggle_text = if self.show_technical_section {
                "- Ocultar logs técnicos"
            } else {
                "+ Mostrar logs técnicos"
            };
            ui.horizontal(|ui| {
                if ui
                    .button(RichText::new(toggle_text).small().color(PURPUR_MIST))
                    .clicked()
                {
                    self.show_technical_section = !self.show_technical_section;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{APP_NAME} v{}", env!("CARGO_PKG_VERSION")))
                            .small()
                            .color(PURPUR_MIST),
                    );
                });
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
        let panel_frame = Frame::new()
            .fill(END_VOID)
            .inner_margin(Margin::same(16));

        CentralPanel::default()
            .frame(panel_frame)
            .show(ui, |ui| {
                draw_end_particles_background(ui, ui.max_rect());
                ui.set_min_size(Vec2::new(480.0, 420.0));
                self.render_contents(ui);
            });
    }
}

#[must_use]
fn category_ui_label(category: FileCategory) -> &'static str {
    match category {
        FileCategory::Required => "Obligatorios del servidor",
        FileCategory::ClientMod => "Mods recomendados del cliente",
        FileCategory::ClientVisuals => "Mejoras visuales",
        FileCategory::ClientConfig => "Configuraciones recomendadas",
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
            enabled_categories: FileCategory::default_enabled_optional(),
        };

        let mut app = ShulkerSyncApp::new(cmd_tx, event_rx, rt.handle().clone(), None, prefs);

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
            neoforge_version: Some("21.1.268".to_string()),
            required_java: 21,
            available_optional_categories: vec![
                FileCategory::ClientMod,
                FileCategory::ClientVisuals,
            ],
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
    fn renders_full_layout_headlessly_without_panicking() -> Result<(), Box<dyn std::error::Error>> {
        let rt = test_runtime()?;
        let dir = tempdir()?;
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let prefs = UserPreferences {
            manifest_url_override: Some("https://example.com/manifest.json".to_string()),
            last_target_dir: Some(dir.path().to_path_buf()),
            enabled_categories: FileCategory::default_enabled_optional(),
        };

        let mut app = ShulkerSyncApp::new(cmd_tx, event_rx, rt.handle().clone(), None, prefs);
        app.show_technical_section = true;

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
            neoforge_version: Some("21.1.268".to_string()),
            required_java: 21,
            available_optional_categories: FileCategory::ALL_OPTIONAL.to_vec(),
            pending_changes: Some(2),
            has_existing_install: true,
        }))?;
        event_tx.send(WorkerEvent::Log("Test log entry".to_string()))?;
        app.drain_events();

        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);

        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            CentralPanel::default().show(ui, |ui| {
                app.render_contents(ui);
            });
        });
        assert!(!output.shapes.is_empty());
        output.textures_delta.clear();

        Ok(())
    }
}
