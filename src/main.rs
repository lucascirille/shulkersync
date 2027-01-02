//! Punto de entrada nativo de ShulkerSync (GRASP: Controller + puente Tokio <-> `eframe`).
//!
//! Inicializa el runtime asíncrono, parsea flags CLI (`--manifest-url`), configura la ventana
//! `eframe` (OpenGL `glow`) y ejecuta el worker que orquesta manifest, launcher, Java, NeoForge,
//! sincronización y auto-actualizaciones.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use eframe::egui;
use tokio::sync::mpsc;
use tokio::time::{MissedTickBehavior, interval};

use shulkersync::config::{
    APP_NAME, AppPaths, MANIFEST_POLL_INTERVAL_SECS, SERVER_PING_INTERVAL_SECS, load_preferences,
    update_url,
};
use shulkersync::diagnostics::{DiagnosticContext, collect_and_upload_diagnostics};
use shulkersync::distant_horizons::{
    DistantHorizonsConfigOutcome, has_distant_horizons_mod, sync_dh_config,
};
use shulkersync::iris_properties::{IrisPropertiesOutcome, sync_shader_in_iris_properties};
use shulkersync::java::ensure_java;
use shulkersync::launcher::{
    LauncherMode, ResolvedLauncherTarget, check_tlauncher_untracked_mods_warning,
    is_minecraft_running, prepare_launcher_target_with_jvm_args, resolve_launcher_target,
    resolve_prism_game_dir,
};
use shulkersync::manifest::{
    Manifest, OptionalSelection, build_http_client, fetch_manifest, validate_http_url,
};
use shulkersync::memory::{
    JvmArgsConfig, RamAllocation, SystemMemoryInfo, detect_cpu_threads, format_gb_label,
    resolve_jvm_args,
};
use shulkersync::modloader::{
    ModloaderInstallOutcome, ModloaderInstallRequest, ensure_modloader_installed,
    should_install_modloader,
};
use shulkersync::options_txt::{
    KeybindsSyncOutcome, OptionsTxtOutcome, apply_keybinds_in_options_txt,
    preview_keybind_conflicts_with_contexts, sync_resource_packs_in_options_txt,
};
use shulkersync::ping::{DEFAULT_PING_TIMEOUT, check_server_status};
use shulkersync::servers_dat::{ServersDatOutcome, ensure_server_in_servers_dat};
use shulkersync::sync::{
    Lockfile, SyncOptions, SyncProgress, SyncReport, compute_pending_keybinds, load_lockfile,
    plan_sync_with_selection, record_keybinds_in_lockfile, sync_instance_with_selection,
};
use shulkersync::ui::{
    KeybindsAction, OptionalFileItem, PackSummary, ShulkerSyncApp, UiCommand, UpdateInfo,
    WorkerEvent, theme,
};
use shulkersync::updater::{
    apply_self_update_and_relaunch, check_for_update, download_and_verify_update,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    Run { manifest_url_override: Option<String> },
    PrintHelp,
    PrintVersion,
}

fn parse_cli_args<I>(args: I) -> anyhow::Result<CliAction>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter().skip(1);
    let mut manifest_url_override: Option<String> = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(CliAction::PrintHelp),
            "-V" | "--version" => return Ok(CliAction::PrintVersion),
            "--manifest-url" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value after `--manifest-url`"))?;
                validate_http_url(&raw)
                    .map_err(|err| anyhow::anyhow!("invalid `--manifest-url`: {err}"))?;
                manifest_url_override = Some(raw.trim().to_string());
            }
            other if other.starts_with("--manifest-url=") => {
                let raw = other.trim_start_matches("--manifest-url=");
                validate_http_url(raw)
                    .map_err(|err| anyhow::anyhow!("invalid `--manifest-url`: {err}"))?;
                manifest_url_override = Some(raw.trim().to_string());
            }
            other => {
                anyhow::bail!("unknown argument `{other}` (use `--help` to see supported options)");
            }
        }
    }

    Ok(CliAction::Run {
        manifest_url_override,
    })
}

fn main() -> anyhow::Result<()> {
    let cli_manifest_override = match parse_cli_args(std::env::args())? {
        CliAction::PrintHelp => {
            println!(
                "{APP_NAME} v{}\n\nUso:\n  shulkersync [--manifest-url <URL>]\n\nOpciones:\n  --manifest-url <URL>  Usa una URL alternativa de manifest.json para esta sesión\n  -V, --version         Muestra la versión instalada\n  -h, --help            Muestra esta ayuda",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        CliAction::PrintVersion => {
            println!("{APP_NAME} v{}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        CliAction::Run {
            manifest_url_override,
        } => manifest_url_override,
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to initialize Tokio runtime")?;

    let paths = AppPaths::resolve().ok();
    let mut prefs = paths
        .as_ref()
        .and_then(|p| load_preferences(&p.preferences_path()).ok())
        .unwrap_or_default();

    let initial_manifest_url = cli_manifest_override
        .clone()
        .or_else(|| prefs.effective_manifest_url().map(ToOwned::to_owned));
    if let Some(cli_url) = cli_manifest_override {
        prefs.manifest_url_override = Some(cli_url);
    }

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<UiCommand>();
    let (event_tx, event_rx) = mpsc::unbounded_channel::<WorkerEvent>();

    let tokio_handle = runtime.handle().clone();
    let worker_handle = runtime.handle().clone();
    let worker_paths = paths.clone();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(APP_NAME)
        .with_inner_size([640.0, 680.0])
        .with_min_inner_size([520.0, 520.0]);
    if let Some(icon) = theme::app_window_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let native_options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        APP_NAME,
        native_options,
        Box::new(move |cc| {
            egui_extras::install_image_loaders(&cc.egui_ctx);
            theme::apply_theme(&cc.egui_ctx);

            let worker_ctx = cc.egui_ctx.clone();
            worker_handle.spawn(run_worker(
                cmd_rx,
                event_tx,
                worker_ctx,
                worker_paths,
                initial_manifest_url,
            ));

            Ok(Box::new(ShulkerSyncApp::new(
                cmd_tx,
                event_rx,
                tokio_handle,
                paths,
                prefs,
            )))
        }),
    )
    .map_err(|err| anyhow::anyhow!("eframe failed to launch window: {err}"))?;

    Ok(())
}

#[derive(Debug, Clone)]
struct CheckContext {
    target_dir: Option<PathBuf>,
    mode_override: Option<LauncherMode>,
    selection: OptionalSelection,
}

struct WorkerState {
    client: reqwest::Client,
    paths: Option<AppPaths>,
    manifest_url: Option<String>,
    cached_manifest: Option<Manifest>,
    available_update: Option<UpdateInfo>,
    last_check: Option<CheckContext>,
    last_summary: Option<PackSummary>,
    event_tx: mpsc::UnboundedSender<WorkerEvent>,
    egui_ctx: egui::Context,
}

impl WorkerState {
    fn emit(&self, event: WorkerEvent) {
        let _ = self.event_tx.send(event);
        self.egui_ctx.request_repaint();
    }

    async fn fetch_and_cache_manifest(&mut self, silent: bool) -> Result<Manifest, String> {
        let Some(url) = self
            .manifest_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        else {
            return Err("No hay una URL de manifiesto configurada.".to_string());
        };

        if !silent {
            self.emit(WorkerEvent::Log(
                "Consultando manifiesto del servidor...".to_string(),
            ));
        }
        let manifest = fetch_manifest(&self.client, url)
            .await
            .map_err(|err| format!("Error al cargar manifest.json: {err}"))?;
        self.cached_manifest = Some(manifest.clone());
        Ok(manifest)
    }

    async fn compute_pack_summary(
        &self,
        manifest: &Manifest,
        ctx: &CheckContext,
        emit_warnings: bool,
    ) -> PackSummary {
        let (
            pending_changes,
            has_existing_install,
            pending_keybinds,
            pending_keybind_conflicts,
            recommended_keybind_conflicts,
        ) = if let Some(root_dir) = &ctx.target_dir {
            let resolved = resolve_launcher_target(root_dir, ctx.mode_override, manifest);
            match load_lockfile(&resolved.game_dir).await {
                Ok(prev_lock) => {
                    let has_install = prev_lock.is_some();
                    let pending_kb = compute_pending_keybinds(manifest, prev_lock.as_ref());
                    let pending_conflicts = if has_install && !pending_kb.is_empty() {
                        preview_keybind_conflicts_with_contexts(
                            &resolved.game_dir,
                            &pending_kb,
                            &manifest.keybind_contexts,
                        )
                    } else {
                        Vec::new()
                    };
                    let recommended_conflicts =
                        if has_install && !manifest.recommended_keybinds.is_empty() {
                            preview_keybind_conflicts_with_contexts(
                                &resolved.game_dir,
                                &manifest.recommended_keybinds,
                                &manifest.keybind_contexts,
                            )
                        } else {
                            Vec::new()
                        };
                    match plan_sync_with_selection(
                        &resolved.game_dir,
                        manifest,
                        &ctx.selection,
                        prev_lock.as_ref(),
                        false,
                    )
                    .await
                    {
                        Ok(plan) => (
                            Some(plan.total_changes()),
                            has_install,
                            pending_kb,
                            pending_conflicts,
                            recommended_conflicts,
                        ),
                        Err(err) => {
                            if emit_warnings {
                                self.emit(WorkerEvent::Warning(format!(
                                    "No se pudo calcular el diff local: {err}"
                                )));
                            }
                            (
                                None,
                                has_install,
                                pending_kb,
                                pending_conflicts,
                                recommended_conflicts,
                            )
                        }
                    }
                }
                Err(err) => {
                    if emit_warnings {
                        self.emit(WorkerEvent::Warning(format!(
                            "No se pudo leer el lockfile previo: {err}"
                        )));
                    }
                    (
                        None,
                        false,
                        compute_pending_keybinds(manifest, None),
                        Vec::new(),
                        Vec::new(),
                    )
                }
            }
        } else {
            (
                None,
                false,
                compute_pending_keybinds(manifest, None),
                Vec::new(),
                Vec::new(),
            )
        };

        let optional_files = manifest
            .files
            .iter()
            .filter(|file| file.category.is_optional())
            .map(|file| OptionalFileItem {
                path: file.path.clone(),
                display_name: file.display_name(),
                description: file.display_description(),
                category: file.category,
                kind_label: file.file_kind_label(),
                size: file.size,
                groups: file.groups.clone(),
            })
            .collect();

        PackSummary {
            server_name: manifest.server.name.clone(),
            server_slug: manifest.server.slug.clone(),
            minecraft_version: manifest.minecraft.version.clone(),
            modloader: manifest.minecraft.modloader_spec(),
            required_java: manifest.minecraft.required_java,
            available_optional_categories: manifest.available_optional_categories(),
            optional_groups: manifest.optional_groups.clone(),
            optional_files,
            recommended_keybinds: manifest.recommended_keybinds.clone(),
            recommended_keybind_conflicts,
            pending_keybinds,
            pending_keybind_conflicts,
            pending_changes,
            has_existing_install,
        }
    }

    async fn handle_check_remote(
        &mut self,
        target_dir: Option<PathBuf>,
        mode_override: Option<LauncherMode>,
        selection: OptionalSelection,
    ) {
        let ctx = CheckContext {
            target_dir,
            mode_override,
            selection,
        };
        self.last_check = Some(ctx.clone());

        let manifest = match self.fetch_and_cache_manifest(false).await {
            Ok(m) => m,
            Err(err) => {
                self.emit(WorkerEvent::Error(err));
                return;
            }
        };

        let summary = self.compute_pack_summary(&manifest, &ctx, true).await;
        self.last_summary = Some(summary.clone());
        self.emit(WorkerEvent::PackSummary(summary));

        if let Some(address) = manifest.server.address.clone() {
            self.spawn_server_ping(address);
        }
    }

    async fn handle_background_poll(&mut self) {
        let Some(ctx) = self.last_check.clone() else {
            return;
        };

        let prev_manifest = self.cached_manifest.clone();
        let Ok(manifest) = self.fetch_and_cache_manifest(true).await else {
            return;
        };

        if let Some(address) = manifest.server.address.clone() {
            self.spawn_server_ping(address);
        }

        let summary = self.compute_pack_summary(&manifest, &ctx, false).await;
        let manifest_changed = prev_manifest.as_ref() != Some(&manifest);
        let summary_changed = self.last_summary.as_ref() != Some(&summary);

        if manifest_changed || summary_changed {
            self.last_summary = Some(summary.clone());
            self.emit(WorkerEvent::Log(
                "Actualización detectada automáticamente en el servidor.".to_string(),
            ));
            self.emit(WorkerEvent::PackSummary(summary));
        }
    }

    /// Ejecuta el ping SLP en una tarea independiente para nunca bloquear el ciclo del worker.
    fn spawn_server_ping(&self, address: String) {
        let tx = self.event_tx.clone();
        let ctx = self.egui_ctx.clone();
        tokio::spawn(async move {
            let status = check_server_status(&address, DEFAULT_PING_TIMEOUT).await;
            let _ = tx.send(WorkerEvent::ServerStatus(status));
            ctx.request_repaint();
        });
    }

    async fn handle_run_diagnostics(&self, path: PathBuf, mode: LauncherMode) {
        let game_dir = if let Some(manifest) = &self.cached_manifest {
            resolve_launcher_target(&path, Some(mode), manifest).game_dir
        } else if mode == LauncherMode::PrismInstance {
            resolve_prism_game_dir(&path)
        } else {
            path
        };

        let diag_ctx = DiagnosticContext {
            launcher_mode: mode,
            server_name: self
                .cached_manifest
                .as_ref()
                .map(|m| m.server.name.clone()),
            version_badge: self.cached_manifest.as_ref().map(|m| {
                m.minecraft
                    .modloader_spec()
                    .display_badge(&m.minecraft.version)
            }),
        };

        self.emit(WorkerEvent::Log(format!(
            "Recopilando diagnóstico desde {}...",
            game_dir.display()
        )));

        match collect_and_upload_diagnostics(&self.client, &game_dir, &diag_ctx).await {
            Ok(uploaded) => {
                self.emit(WorkerEvent::DiagnosticUploaded(uploaded));
            }
            Err(err) => {
                self.emit(WorkerEvent::DiagnosticError(err.to_string()));
            }
        }
    }

    async fn check_self_update_silently(&mut self) {
        let Some(url) = update_url() else {
            return;
        };

        match check_for_update(&self.client, url, env!("CARGO_PKG_VERSION")).await {
            Ok(Some(info)) => {
                if self.available_update.as_ref() != Some(&info) {
                    self.available_update = Some(info.clone());
                    self.emit(WorkerEvent::UpdateAvailable(info));
                }
            }
            Ok(None) => {}
            Err(err) => {
                self.emit(WorkerEvent::Log(format!(
                    "[WARN] No se pudo verificar actualizaciones de {APP_NAME}: {err}"
                )));
            }
        }
    }

    async fn handle_apply_self_update(&mut self) {
        let Some(update) = self.available_update.clone() else {
            self.emit(WorkerEvent::Error(
                "No hay ninguna actualización pendiente para aplicar.".to_string(),
            ));
            return;
        };

        let Some(app_paths) = self.paths.clone() else {
            self.emit(WorkerEvent::Error(
                "No se pudo determinar la carpeta de caché para descargar la actualización."
                    .to_string(),
            ));
            return;
        };

        self.emit(WorkerEvent::Status(format!(
            "Descargando {APP_NAME} v{}...",
            update.latest_version
        )));
        self.emit(WorkerEvent::Progress(0.05));

        let prog_tx = self.event_tx.clone();
        let prog_ctx = self.egui_ctx.clone();
        let staged_path = match download_and_verify_update(
            &self.client,
            &app_paths.update_cache_dir(),
            &update,
            move |frac| {
                let _ = prog_tx.send(WorkerEvent::Progress(0.05 + 0.85 * frac));
                prog_ctx.request_repaint();
            },
        )
        .await
        {
            Ok(path) => path,
            Err(err) => {
                self.emit(WorkerEvent::Error(format!(
                    "Error verificando la actualización de {APP_NAME}: {err}"
                )));
                return;
            }
        };

        self.emit(WorkerEvent::Status(format!(
            "Aplicando actualización v{} y reiniciando...",
            update.latest_version
        )));
        self.emit(WorkerEvent::Progress(0.95));

        match apply_self_update_and_relaunch(&staged_path) {
            Ok(()) => {
                std::process::exit(0);
            }
            Err(err) => {
                self.emit(WorkerEvent::Error(format!(
                    "No se pudo reemplazar el ejecutable: {err}"
                )));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_sync(
        &mut self,
        path: PathBuf,
        mode: LauncherMode,
        selection: OptionalSelection,
        ram_allocation: Option<RamAllocation>,
        jvm_args_config: Option<JvmArgsConfig>,
        keybinds_action: KeybindsAction,
        active_shader: Option<Option<String>>,
        repair: bool,
    ) {
        if is_minecraft_running() {
            self.emit(WorkerEvent::Error(
                "Minecraft está abierto en este momento. Cerrá el juego por completo y volvé a intentarlo para evitar archivos bloqueados o que se pierdan tus controles."
                    .to_string(),
            ));
            return;
        }

        let manifest = match self.cached_manifest.clone() {
            Some(m) => m,
            None => match self.fetch_and_cache_manifest(false).await {
                Ok(m) => m,
                Err(err) => {
                    self.emit(WorkerEvent::Error(err));
                    return;
                }
            },
        };

        self.last_check = Some(CheckContext {
            target_dir: Some(path.clone()),
            mode_override: Some(mode),
            selection: selection.clone(),
        });

        let resolved = resolve_launcher_target(&path, Some(mode), &manifest);

        let previous_lockfile = match load_lockfile(&resolved.game_dir).await {
            Ok(lock) => lock,
            Err(err) => {
                self.emit(WorkerEvent::Warning(format!(
                    "Lockfile previo inválido, se recreará al finalizar: {err}"
                )));
                None
            }
        };

        // Check TLauncher untracked mods warning before touching files
        let mut tracked_paths: HashSet<String> = manifest
            .files
            .iter()
            .map(|f| f.path.clone())
            .collect();
        if let Some(lock) = &previous_lockfile {
            tracked_paths.extend(lock.files.keys().cloned());
        }
        if let Ok(Some(warning)) = check_tlauncher_untracked_mods_warning(&resolved, &tracked_paths)
        {
            self.emit(WorkerEvent::Warning(warning));
        }

        // Java + Modloader se ejecuta ANTES de escribir perfiles para evitar que el instalador
        // sobrescriba `launcher_profiles.json` o deje su perfil por defecto encima del nuestro.
        if let Err(err) = self
            .run_modloader_bootstrap(&manifest, &resolved, previous_lockfile.as_ref(), repair)
            .await
        {
            self.emit(WorkerEvent::Error(err));
            return;
        }

        self.emit(WorkerEvent::Status(format!(
            "Preparando entorno {}...",
            resolved.mode.label()
        )));
        self.emit(WorkerEvent::Progress(0.26));
        let selected_has_dh = has_distant_horizons_mod(
            manifest
                .files_for_selection(&selection)
                .into_iter()
                .map(|f| f.path.as_str()),
        );
        let cpu_threads = detect_cpu_threads();
        let effective_max_ram_mb = ram_allocation
            .map(|r| r.max_mb)
            .unwrap_or_else(|| SystemMemoryInfo::detect().recommended.max_mb);
        let resolved_jvm_args = jvm_args_config.as_ref().map(|cfg| {
            resolve_jvm_args(
                cfg,
                manifest.minecraft.required_java,
                cpu_threads,
                effective_max_ram_mb,
                selected_has_dh,
            )
        });
        if let Err(err) = prepare_launcher_target_with_jvm_args(
            &resolved,
            &manifest,
            ram_allocation,
            resolved_jvm_args.as_ref(),
        ) {
            self.emit(WorkerEvent::Error(format!(
                "Error configurando el launcher: {err}"
            )));
            return;
        }
        if let Some(ram) = ram_allocation {
            match resolved.mode {
                LauncherMode::TLauncher => {
                    self.emit(WorkerEvent::Log(format!(
                        "RAM configurada en TLauncher: {} máx.",
                        format_gb_label(ram.max_mb)
                    )));
                }
                LauncherMode::Standard | LauncherMode::PrismInstance => {
                    self.emit(WorkerEvent::Log(format!(
                        "RAM configurada en {}: {} mín. (-Xms) / {} máx. (-Xmx).",
                        resolved.mode.label(),
                        format_gb_label(ram.min_mb),
                        format_gb_label(ram.max_mb)
                    )));
                }
                LauncherMode::Generic => {}
            }
        }
        if resolved.mode == LauncherMode::Standard {
            self.emit(WorkerEvent::Log(format!(
                "Perfil '{}' configurado en launcher_profiles.json (instancia aislada en {}). Si el Launcher Oficial estaba abierto, reinicialo.",
                manifest.server.name,
                resolved.game_dir.display()
            )));
        }
        if matches!(
            resolved.mode,
            LauncherMode::Standard | LauncherMode::PrismInstance
        ) {
            match &resolved_jvm_args {
                Some(jvm) => {
                    if jvm.tail_args.is_empty() {
                        self.emit(WorkerEvent::Log(format!(
                            "Argumentos Java limpiados en {} ({}).",
                            resolved.mode.label(),
                            jvm.summary
                        )));
                    } else {
                        self.emit(WorkerEvent::Log(format!(
                            "Motor Java {} configurado en {}: {} → {}",
                            manifest.minecraft.required_java,
                            resolved.mode.label(),
                            jvm.summary,
                            jvm.tail_args
                        )));
                    }
                }
                None => {
                    self.emit(WorkerEvent::Log(format!(
                        "Argumentos de Java preservados sin cambios en {} (gestión manual).",
                        resolved.mode.label()
                    )));
                }
            }
        }

        // Sincronización diferencial concurrente y atómica de archivos.
        self.emit(WorkerEvent::Status("Sincronizando archivos del servidor...".to_string()));
        self.emit(WorkerEvent::Progress(0.30));

        let sync_options = SyncOptions {
            force_repair: repair,
            ..SyncOptions::default()
        };

        let prog_tx = self.event_tx.clone();
        let prog_ctx = self.egui_ctx.clone();
        match sync_instance_with_selection(
            &self.client,
            &resolved.game_dir,
            &manifest,
            &selection,
            &sync_options,
            move |progress_event| {
                forward_sync_progress(&prog_tx, &prog_ctx, progress_event);
            },
        )
        .await
        {
            Ok(report) => {
                self.apply_post_sync_integrations(
                    &manifest,
                    &resolved,
                    &selection,
                    &report,
                    previous_lockfile.as_ref(),
                    keybinds_action,
                    active_shader,
                )
                .await;

                if let Some(ctx) = self.last_check.clone() {
                    let summary = self.compute_pack_summary(&manifest, &ctx, false).await;
                    self.last_summary = Some(summary.clone());
                    self.emit(WorkerEvent::PackSummary(summary));
                }

                self.emit(WorkerEvent::Done {
                    downloaded: report.downloaded.len(),
                    deleted: report.deleted.len(),
                    preserved: report.preserved.len(),
                    unchanged: report.unchanged.len(),
                });
            }
            Err(err) => {
                self.emit(WorkerEvent::Error(format!(
                    "Error sincronizando archivos: {err}"
                )));
            }
        }
    }

    async fn run_modloader_bootstrap(
        &self,
        manifest: &Manifest,
        resolved: &ResolvedLauncherTarget,
        previous_lockfile: Option<&Lockfile>,
        repair: bool,
    ) -> Result<(), String> {
        let modloader = manifest.minecraft.modloader_spec();
        if !should_install_modloader(
            resolved,
            &manifest.minecraft.version,
            &modloader,
            previous_lockfile,
            repair,
        ) {
            return Ok(());
        }

        let app_paths = self.paths.clone().ok_or_else(|| {
            "No se pudo determinar la carpeta de caché del sistema para Java/modloader.".to_string()
        })?;

        self.emit(WorkerEvent::Status(format!(
            "Verificando Java {}...",
            manifest.minecraft.required_java
        )));
        self.emit(WorkerEvent::Progress(0.08));

        let log_tx = self.event_tx.clone();
        let log_ctx = self.egui_ctx.clone();
        let java_install = ensure_java(
            &self.client,
            &app_paths.jre_cache_dir(),
            manifest.minecraft.required_java,
            move |line| {
                let _ = log_tx.send(WorkerEvent::Log(line));
                log_ctx.request_repaint();
            },
        )
        .await
        .map_err(|err| format!("Error preparando Java {}: {err}", manifest.minecraft.required_java))?;

        let loader_name = modloader.display_name();
        let loader_ver = modloader.version().unwrap_or_default();
        self.emit(WorkerEvent::Status(format!(
            "Instalando {loader_name} {loader_ver}..."
        )));
        self.emit(WorkerEvent::Progress(0.18));

        let ml_request = ModloaderInstallRequest {
            cache_dir: &app_paths.cache_dir,
            java_bin: &java_install.executable,
            target: resolved,
            minecraft_version: &manifest.minecraft.version,
            modloader: &modloader,
            previous_lockfile,
            force_repair: repair,
        };

        let log_tx = self.event_tx.clone();
        let log_ctx = self.egui_ctx.clone();
        match ensure_modloader_installed(&self.client, &ml_request, move |line| {
            let _ = log_tx.send(WorkerEvent::Log(line));
            log_ctx.request_repaint();
        })
        .await
        {
            Ok(ModloaderInstallOutcome::Installed { .. }) => {
                self.emit(WorkerEvent::Log(format!(
                    "{loader_name} {loader_ver} instalado correctamente."
                )));
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(err) => Err(format!("Error instalando {loader_name}: {err}")),
        }
    }

    async fn apply_post_sync_integrations(
        &self,
        manifest: &Manifest,
        resolved: &ResolvedLauncherTarget,
        selection: &OptionalSelection,
        report: &SyncReport,
        previous_lockfile: Option<&Lockfile>,
        keybinds_action: KeybindsAction,
        active_shader: Option<Option<String>>,
    ) {
        if let Some(address) = manifest.server.address.as_deref() {
            match ensure_server_in_servers_dat(&resolved.game_dir, &manifest.server.name, address) {
                Ok(ServersDatOutcome::Created) => {
                    self.emit(WorkerEvent::Log(format!(
                        "servers.dat creado con '{}' ({address}).",
                        manifest.server.name
                    )));
                }
                Ok(ServersDatOutcome::Added) => {
                    self.emit(WorkerEvent::Log(format!(
                        "Servidor '{}' ({address}) agregado a servers.dat (conservando tus otros servidores).",
                        manifest.server.name
                    )));
                }
                Ok(ServersDatOutcome::AlreadyPresent) => {
                    self.emit(WorkerEvent::Log(format!(
                        "El servidor ({address}) ya figuraba en servers.dat."
                    )));
                }
                Err(err) => {
                    self.emit(WorkerEvent::Warning(format!(
                        "No se pudo actualizar servers.dat (tu archivo existente no fue modificado): {err}"
                    )));
                }
            }
        }

        let enabled_rp_paths: Vec<String> = manifest
            .files_for_selection(selection)
            .into_iter()
            .map(|f| f.path.clone())
            .collect();
        let mut removed_rp_paths: Vec<String> = report.deleted.clone();
        for file in &manifest.files {
            if file.category.is_optional()
                && !selection.is_file_enabled(&file.path, file.category)
            {
                removed_rp_paths.push(file.path.clone());
            }
        }
        match sync_resource_packs_in_options_txt(
            &resolved.game_dir,
            &manifest.minecraft.version,
            &enabled_rp_paths,
            &removed_rp_paths,
        ) {
            Ok(OptionsTxtOutcome::Created { added }) => {
                self.emit(WorkerEvent::Log(format!(
                    "options.txt creado con {} resourcepack(s) activado(s).",
                    added.len()
                )));
            }
            Ok(OptionsTxtOutcome::Updated { added, removed }) => {
                self.emit(WorkerEvent::Log(format!(
                    "options.txt actualizado: {} resourcepack(s) activado(s), {} desactivado(s).",
                    added.len(),
                    removed.len()
                )));
            }
            Ok(OptionsTxtOutcome::Unchanged) => {}
            Err(err) => {
                self.emit(WorkerEvent::Warning(format!(
                    "No se pudo actualizar resourcePacks en options.txt (tu archivo no fue modificado): {err}"
                )));
            }
        }

        if has_distant_horizons_mod(enabled_rp_paths.iter().map(String::as_str)) {
            let disable_dh_clouds = active_shader.as_ref().is_some_and(Option::is_some);
            match sync_dh_config(&resolved.game_dir, disable_dh_clouds) {
                Ok(DistantHorizonsConfigOutcome::Created)
                | Ok(DistantHorizonsConfigOutcome::Updated) => {
                    let msg = if disable_dh_clouds {
                        "Distant Horizons configurado (aviso de GC y nubes dobles con shaders desactivados)."
                    } else {
                        "Distant Horizons configurado (aviso de Garbage Collector en chat desactivado)."
                    };
                    self.emit(WorkerEvent::Log(msg.to_string()));
                }
                Ok(DistantHorizonsConfigOutcome::Unchanged) => {}
                Err(err) => {
                    self.emit(WorkerEvent::Warning(format!(
                        "No se pudo actualizar config/DistantHorizons.toml: {err}"
                    )));
                }
            }
        }

        if let Some(shader_choice) = active_shader {
            match sync_shader_in_iris_properties(&resolved.game_dir, shader_choice.as_deref()) {
                Ok(IrisPropertiesOutcome::Created {
                    enable_shaders: true,
                    shader_pack: Some(pack),
                })
                | Ok(IrisPropertiesOutcome::Updated {
                    enable_shaders: true,
                    shader_pack: Some(pack),
                }) => {
                    self.emit(WorkerEvent::Log(format!(
                        "Iris configurado con shader activo: {pack}"
                    )));
                }
                Ok(IrisPropertiesOutcome::Created {
                    enable_shaders: false,
                    ..
                })
                | Ok(IrisPropertiesOutcome::Updated {
                    enable_shaders: false,
                    ..
                }) => {
                    self.emit(WorkerEvent::Log(
                        "Iris configurado con shaders desactivados.".to_string(),
                    ));
                }
                Ok(_) => {}
                Err(err) => {
                    self.emit(WorkerEvent::Warning(format!(
                        "No se pudo actualizar config/iris.properties: {err}"
                    )));
                }
            }
        }

        let pending_keybinds = compute_pending_keybinds(manifest, previous_lockfile);
        match keybinds_action {
            KeybindsAction::ApplyPending { selected_keys } if !pending_keybinds.is_empty() => {
                let to_apply = match selected_keys {
                    Some(keys) => {
                        let allowed: HashSet<&str> = keys.iter().map(String::as_str).collect();
                        pending_keybinds
                            .iter()
                            .filter(|kb| allowed.contains(kb.key.as_str()))
                            .cloned()
                            .collect()
                    }
                    None => pending_keybinds.clone(),
                };
                if to_apply.is_empty() {
                    let _ =
                        record_keybinds_in_lockfile(&resolved.game_dir, &pending_keybinds).await;
                } else {
                    match apply_keybinds_in_options_txt(
                        &resolved.game_dir,
                        &manifest.minecraft.version,
                        &to_apply,
                    ) {
                        Ok(KeybindsSyncOutcome::Created { applied }) => {
                            self.emit(WorkerEvent::Log(format!(
                                "options.txt creado con {} control(es) recomendado(s).",
                                applied.len()
                            )));
                            let _ =
                                record_keybinds_in_lockfile(&resolved.game_dir, &pending_keybinds)
                                    .await;
                        }
                        Ok(KeybindsSyncOutcome::Updated { applied }) => {
                            self.emit(WorkerEvent::Log(format!(
                                "options.txt actualizado con {} control(es) nuevo(s) (el resto de tus teclas se conservó).",
                                applied.len()
                            )));
                            let _ =
                                record_keybinds_in_lockfile(&resolved.game_dir, &pending_keybinds)
                                    .await;
                        }
                        Ok(KeybindsSyncOutcome::Unchanged) => {
                            let _ =
                                record_keybinds_in_lockfile(&resolved.game_dir, &pending_keybinds)
                                    .await;
                        }
                        Err(err) => {
                            self.emit(WorkerEvent::Warning(format!(
                                "No se pudieron aplicar los controles recomendados en options.txt: {err}"
                            )));
                        }
                    }
                }
            }
            KeybindsAction::DismissPending if !pending_keybinds.is_empty() => {
                if let Err(err) =
                    record_keybinds_in_lockfile(&resolved.game_dir, &pending_keybinds).await
                {
                    self.emit(WorkerEvent::Warning(format!(
                        "No se pudo guardar el historial de controles en el lockfile: {err}"
                    )));
                } else {
                    self.emit(WorkerEvent::Log(
                        "Controles recomendados omitidos por elección del jugador (tus teclas se conservan)."
                            .to_string(),
                    ));
                }
            }
            _ => {}
        }

        if resolved.mode == LauncherMode::TLauncher {
            let version_id = manifest.minecraft.launcher_version_id();
            self.emit(WorkerEvent::Log(format!(
                "TLauncher listo: abrí (o reiniciá) TLauncher con la versión {version_id} para jugar."
            )));
        }
    }

    async fn handle_pending_keybinds_only(
        &mut self,
        path: PathBuf,
        mode: LauncherMode,
        selected_keys: Option<Vec<String>>,
    ) {
        let manifest = match self.cached_manifest.clone() {
            Some(m) => m,
            None => match self.fetch_and_cache_manifest(false).await {
                Ok(m) => m,
                Err(err) => {
                    self.emit(WorkerEvent::Error(err));
                    return;
                }
            },
        };

        let resolved = resolve_launcher_target(&path, Some(mode), &manifest);
        let prev_lock = match load_lockfile(&resolved.game_dir).await {
            Ok(lock) => lock,
            Err(err) => {
                self.emit(WorkerEvent::Error(format!(
                    "No se pudo leer .shulkersync.lock.json: {err}"
                )));
                return;
            }
        };
        let pending = compute_pending_keybinds(&manifest, prev_lock.as_ref());
        let mut applied_feedback: Option<(usize, bool)> = None;

        if !pending.is_empty() {
            if let Some(keys) = selected_keys {
                if is_minecraft_running() {
                    self.emit(WorkerEvent::KeybindsError(
                        "Minecraft está abierto en este momento. Cerrá el juego por completo antes de aplicar los controles recomendados (si está abierto, Minecraft sobrescribirá options.txt al cerrarse)."
                            .to_string(),
                    ));
                    return;
                }
                let allowed: HashSet<&str> = keys.iter().map(String::as_str).collect();
                let to_apply: Vec<_> = pending
                    .iter()
                    .filter(|kb| allowed.contains(kb.key.as_str()))
                    .cloned()
                    .collect();

                if to_apply.is_empty() {
                    self.emit(WorkerEvent::Log(
                        "Controles nuevos descartados: tus teclas actuales en options.txt se conservan intactas."
                            .to_string(),
                    ));
                } else {
                    match apply_keybinds_in_options_txt(
                        &resolved.game_dir,
                        &manifest.minecraft.version,
                        &to_apply,
                    ) {
                        Ok(KeybindsSyncOutcome::Created { applied })
                        | Ok(KeybindsSyncOutcome::Updated { applied }) => {
                            self.emit(WorkerEvent::Log(format!(
                                "Se aplicaron {} control(es) recomendado(s) en options.txt (tus demás teclas quedaron intactas).",
                                applied.len()
                            )));
                            applied_feedback = Some((applied.len(), false));
                        }
                        Ok(KeybindsSyncOutcome::Unchanged) => {
                            self.emit(WorkerEvent::Log(
                                "Tus controles en options.txt ya coincidían con las teclas seleccionadas."
                                    .to_string(),
                            ));
                            applied_feedback = Some((0, true));
                        }
                        Err(err) => {
                            self.emit(WorkerEvent::KeybindsError(format!(
                                "No se pudieron aplicar las teclas en options.txt: {err}"
                            )));
                            return;
                        }
                    }
                }
            } else {
                self.emit(WorkerEvent::Log(
                    "Controles nuevos descartados: tus teclas actuales en options.txt se conservan intactas."
                        .to_string(),
                ));
            }

            if let Err(err) = record_keybinds_in_lockfile(&resolved.game_dir, &pending).await {
                self.emit(WorkerEvent::Warning(format!(
                    "No se pudo actualizar .shulkersync.lock.json: {err}"
                )));
            }
        }

        if let Some(ctx) = self.last_check.clone() {
            let summary = self.compute_pack_summary(&manifest, &ctx, false).await;
            self.last_summary = Some(summary.clone());
            self.emit(WorkerEvent::PackSummary(summary));
        }

        if let Some((applied, unchanged)) = applied_feedback {
            self.emit(WorkerEvent::KeybindsApplied { applied, unchanged });
        }
    }

    async fn handle_preview_keybind_conflicts(
        &mut self,
        path: PathBuf,
        mode: LauncherMode,
        selected_keys: Vec<String>,
    ) {
        let manifest = match self.cached_manifest.clone() {
            Some(m) => m,
            None => match self.fetch_and_cache_manifest(false).await {
                Ok(m) => m,
                Err(err) => {
                    self.emit(WorkerEvent::Error(err));
                    return;
                }
            },
        };
        let allowed: HashSet<&str> = selected_keys.iter().map(String::as_str).collect();
        let selected: Vec<_> = manifest
            .recommended_keybinds
            .iter()
            .filter(|kb| allowed.contains(kb.key.as_str()))
            .cloned()
            .collect();
        let resolved = resolve_launcher_target(&path, Some(mode), &manifest);
        let conflicts = preview_keybind_conflicts_with_contexts(
            &resolved.game_dir,
            &selected,
            &manifest.keybind_contexts,
        );
        self.emit(WorkerEvent::KeybindConflictsPreview(conflicts));
    }

    async fn handle_apply_all_recommended_keybinds(
        &mut self,
        path: PathBuf,
        mode: LauncherMode,
        selected_keys: Vec<String>,
    ) {
        let manifest = match self.cached_manifest.clone() {
            Some(m) => m,
            None => match self.fetch_and_cache_manifest(false).await {
                Ok(m) => m,
                Err(err) => {
                    self.emit(WorkerEvent::Error(err));
                    return;
                }
            },
        };

        let allowed: HashSet<&str> = selected_keys.iter().map(String::as_str).collect();
        let selected: Vec<_> = manifest
            .recommended_keybinds
            .iter()
            .filter(|kb| allowed.contains(kb.key.as_str()))
            .cloned()
            .collect();

        if selected.is_empty() {
            self.emit(WorkerEvent::KeybindsApplied {
                applied: 0,
                unchanged: true,
            });
            return;
        }

        if is_minecraft_running() {
            self.emit(WorkerEvent::KeybindsError(
                "Minecraft está abierto en este momento. Cerrá el juego por completo antes de aplicar los controles recomendados (si está abierto, Minecraft sobrescribirá options.txt al cerrarse)."
                    .to_string(),
            ));
            return;
        }

        let resolved = resolve_launcher_target(&path, Some(mode), &manifest);
        let (applied_count, unchanged) = match apply_keybinds_in_options_txt(
            &resolved.game_dir,
            &manifest.minecraft.version,
            &selected,
        ) {
            Ok(KeybindsSyncOutcome::Created { applied })
            | Ok(KeybindsSyncOutcome::Updated { applied }) => {
                self.emit(WorkerEvent::Log(format!(
                    "Se aplicaron {} control(es) recomendado(s) en options.txt (tus demás teclas quedaron intactas).",
                    applied.len()
                )));
                (applied.len(), false)
            }
            Ok(KeybindsSyncOutcome::Unchanged) => {
                self.emit(WorkerEvent::Log(
                    "Tus controles en options.txt ya coincidían con las teclas recomendadas."
                        .to_string(),
                ));
                (0, true)
            }
            Err(err) => {
                self.emit(WorkerEvent::KeybindsError(format!(
                    "No se pudieron aplicar las teclas en options.txt: {err}"
                )));
                return;
            }
        };

        if let Err(err) =
            record_keybinds_in_lockfile(&resolved.game_dir, &manifest.recommended_keybinds).await
        {
            self.emit(WorkerEvent::Warning(format!(
                "No se pudo actualizar .shulkersync.lock.json: {err}"
            )));
        }

        if let Some(ctx) = self.last_check.clone() {
            let summary = self.compute_pack_summary(&manifest, &ctx, false).await;
            self.last_summary = Some(summary.clone());
            self.emit(WorkerEvent::PackSummary(summary));
        }

        self.emit(WorkerEvent::KeybindsApplied {
            applied: applied_count,
            unchanged,
        });
    }
}

fn forward_sync_progress(
    prog_tx: &mpsc::UnboundedSender<WorkerEvent>,
    prog_ctx: &egui::Context,
    progress_event: SyncProgress,
) {
    match progress_event {
        SyncProgress::Deleting { path } => {
            let _ = prog_tx.send(WorkerEvent::Log(format!("Eliminando {path}")));
        }
        SyncProgress::Downloading {
            path,
            completed,
            total,
        } => {
            let frac = if total > 0 {
                0.30 + 0.68 * (completed as f32 / total as f32)
            } else {
                0.95
            };
            let _ = prog_tx.send(WorkerEvent::Progress(frac));
            let _ = prog_tx.send(WorkerEvent::Status(format!(
                "Desempacando {completed}/{total}: {path}"
            )));
        }
        SyncProgress::CompletedFile {
            path,
            completed,
            total,
        } => {
            let frac = if total > 0 {
                0.30 + 0.68 * (completed as f32 / total as f32)
            } else {
                0.98
            };
            let _ = prog_tx.send(WorkerEvent::Progress(frac));
            let _ = prog_tx.send(WorkerEvent::Log(format!(
                "Verificado ({completed}/{total}): {path}"
            )));
        }
        SyncProgress::Retrying {
            path,
            attempt,
            reason,
        } => {
            let _ = prog_tx.send(WorkerEvent::Log(format!(
                "Reintento #{attempt} para {path}: {reason}"
            )));
        }
    }
    prog_ctx.request_repaint();
}

async fn run_worker(
    mut cmd_rx: mpsc::UnboundedReceiver<UiCommand>,
    event_tx: mpsc::UnboundedSender<WorkerEvent>,
    egui_ctx: egui::Context,
    paths: Option<AppPaths>,
    initial_manifest_url: Option<String>,
) {
    let client = match build_http_client() {
        Ok(c) => c,
        Err(err) => {
            let _ = event_tx.send(WorkerEvent::Error(format!(
                "No se pudo inicializar el cliente HTTP: {err}"
            )));
            egui_ctx.request_repaint();
            return;
        }
    };

    let mut state = WorkerState {
        client,
        paths,
        manifest_url: initial_manifest_url,
        cached_manifest: None,
        available_update: None,
        last_check: None,
        last_summary: None,
        event_tx,
        egui_ctx,
    };

    // Non-blocking startup self-update check (never blocks or fails startup if offline/unpublished)
    state.check_self_update_silently().await;

    let mut poll_ticker = interval(Duration::from_secs(MANIFEST_POLL_INTERVAL_SECS));
    poll_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Consume the immediate first tick; startup already triggers an initial CheckRemote.
    poll_ticker.tick().await;

    let mut ping_ticker = interval(Duration::from_secs(SERVER_PING_INTERVAL_SECS));
    ping_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ping_ticker.tick().await;

    loop {
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                match cmd {
                    UiCommand::CheckRemote {
                        target_dir,
                        mode_override,
                        selection,
                    } => {
                        state
                            .handle_check_remote(target_dir, mode_override, selection)
                            .await;
                        state.check_self_update_silently().await;
                    }
                    UiCommand::Sync {
                        path,
                        mode,
                        selection,
                        ram_allocation,
                        jvm_args_config,
                        keybinds_action,
                        active_shader,
                        repair,
                    } => {
                        state
                            .handle_sync(
                                path,
                                mode,
                                selection,
                                ram_allocation,
                                jvm_args_config,
                                keybinds_action,
                                active_shader,
                                repair,
                            )
                            .await;
                    }
                    UiCommand::ApplyPendingKeybindsOnly {
                        path,
                        mode,
                        selected_keys,
                    } => {
                        state
                            .handle_pending_keybinds_only(path, mode, Some(selected_keys))
                            .await;
                    }
                    UiCommand::PreviewKeybindConflicts {
                        path,
                        mode,
                        selected_keys,
                    } => {
                        state
                            .handle_preview_keybind_conflicts(path, mode, selected_keys)
                            .await;
                    }
                    UiCommand::ApplyAllRecommendedKeybinds {
                        path,
                        mode,
                        selected_keys,
                    } => {
                        state
                            .handle_apply_all_recommended_keybinds(path, mode, selected_keys)
                            .await;
                    }
                    UiCommand::DismissPendingKeybinds { path, mode } => {
                        state.handle_pending_keybinds_only(path, mode, None).await;
                    }
                    UiCommand::RunDiagnostics { path, mode } => {
                        state.handle_run_diagnostics(path, mode).await;
                    }
                    UiCommand::ApplySelfUpdate => {
                        state.handle_apply_self_update().await;
                    }
                }
            }
            _ = poll_ticker.tick() => {
                state.handle_background_poll().await;
                state.check_self_update_silently().await;
            }
            _ = ping_ticker.tick() => {
                if let Some(address) = state
                    .cached_manifest
                    .as_ref()
                    .and_then(|m| m.server.address.clone())
                {
                    state.spawn_server_ping(address);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_flags_and_validates_manifest_url() -> anyhow::Result<()> {
        assert_eq!(
            parse_cli_args(["shulkersync".to_string()])?,
            CliAction::Run {
                manifest_url_override: None
            }
        );
        assert_eq!(
            parse_cli_args(["shulkersync".to_string(), "--help".to_string()])?,
            CliAction::PrintHelp
        );
        assert_eq!(
            parse_cli_args(["shulkersync".to_string(), "-V".to_string()])?,
            CliAction::PrintVersion
        );
        assert_eq!(
            parse_cli_args([
                "shulkersync".to_string(),
                "--manifest-url".to_string(),
                "https://example.com/manifest.json".to_string()
            ])?,
            CliAction::Run {
                manifest_url_override: Some("https://example.com/manifest.json".to_string())
            }
        );
        assert_eq!(
            parse_cli_args([
                "shulkersync".to_string(),
                "--manifest-url=https://example.com/m.json".to_string()
            ])?,
            CliAction::Run {
                manifest_url_override: Some("https://example.com/m.json".to_string())
            }
        );
        assert!(parse_cli_args([
            "shulkersync".to_string(),
            "--manifest-url".to_string(),
            "file:///etc/passwd".to_string()
        ])
        .is_err());
        assert!(parse_cli_args(["shulkersync".to_string(), "--unknown".to_string()]).is_err());
        Ok(())
    }
}
