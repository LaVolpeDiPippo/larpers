use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eframe::egui;
use larp_launcher_core::config::{
    ConsoleModel, DirectStorageOrdering, InputMode, LauncherConfig,
};
use larp_launcher_core::display::supported_resolutions;
use larp_launcher_core::launch::{build_launch_plan, create_launch_directories, select_larp_executable};
use larp_launcher_core::mods::{self, ModFile};
use larp_launcher_core::modstore::{self, CatalogMod, InstallReport, InstalledPackage};
use larp_launcher_core::settings;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Home,
    Graphics,
    Performance,
    Mods,
    Settings,
}

pub struct App {
    root: PathBuf,
    config_path: PathBuf,
    config: LauncherConfig,
    larp_executable: String,
    game_directory: String,
    cache_directory: String,
    pipeline_directory: String,
    data_directory: String,
    mods_directory: String,
    sdl_directory: String,
    mod_source_url: String,
    allow_unverified_mods: bool,
    catalogue: Vec<CatalogMod>,
    catalogue_receiver: Option<Receiver<Result<Vec<CatalogMod>, String>>>,
    mod_install_receiver: Option<Receiver<Result<InstallReport, String>>>,
    sdl_install_receiver: Option<Receiver<Result<PathBuf, String>>>,
    resolution: String,
    page: Page,
    status: String,
    warning: Option<String>,
    child: Option<Child>,
    preload_child: Option<Child>,
    log_path: Option<PathBuf>,
    preload_log_path: Option<PathBuf>,
    mods: Vec<ModFile>,
    packages: Vec<InstalledPackage>,
    pending_mod_removal: Option<PathBuf>,
    safe_mode: bool,
}

impl App {
    pub fn new(
        root: PathBuf,
        config: LauncherConfig,
        config_path: PathBuf,
        warning: Option<String>,
        safe_mode: bool,
    ) -> Self {
        let larp_executable = config.larp_executable.display().to_string();
        let game_directory = config.game_directory.display().to_string();
        let cache_directory = config.cache_directory.display().to_string();
        let pipeline_directory = config.pipeline_directory.display().to_string();
        let data_directory = config.data_directory.display().to_string();
        let mods_directory = config.mods_directory.display().to_string();
        let sdl_directory = config.sdl_directory.display().to_string();
        let settings_path = settings::title_settings_path(&config.data_directory, &config.game_directory);
        let resolution = settings::read_resolution(&settings_path).unwrap_or_else(|_| "default".to_owned());
        let mods = mods::scan_mods_in(&config.larp_executable, &config.mods_directory);
        let packages = modstore::installed_packages(&config.mods_directory).unwrap_or_default();
        let status = warning.clone().unwrap_or_else(|| "Pronto".to_owned());
        Self {
            root,
            config_path,
            config,
            larp_executable,
            game_directory,
            cache_directory,
            pipeline_directory,
            data_directory,
            mods_directory,
            sdl_directory,
            mod_source_url: String::new(),
            allow_unverified_mods: false,
            catalogue: Vec::new(),
            catalogue_receiver: None,
            mod_install_receiver: None,
            sdl_install_receiver: None,
            resolution,
            page: Page::Home,
            status,
            warning,
            child: None,
            preload_child: None,
            log_path: None,
            preload_log_path: None,
            mods,
            packages,
            pending_mod_removal: None,
            safe_mode,
        }
    }

    fn update_config_from_fields(&mut self) {
        self.config.larp_executable = PathBuf::from(self.larp_executable.trim());
        self.config.game_directory = PathBuf::from(self.game_directory.trim());
        self.config.cache_directory = PathBuf::from(self.cache_directory.trim());
        self.config.pipeline_directory = PathBuf::from(self.pipeline_directory.trim());
        self.config.data_directory = PathBuf::from(self.data_directory.trim());
        self.config.mods_directory = PathBuf::from(self.mods_directory.trim());
        self.config.sdl_directory = PathBuf::from(self.sdl_directory.trim());
    }

    fn save_config(&mut self) -> anyhow::Result<()> {
        self.update_config_from_fields();
        self.config.save(&self.config_path)?;
        self.status = format!("Impostazioni salvate in {}", self.config_path.display());
        Ok(())
    }

    fn reload_resolution(&mut self) {
        let path = settings::title_settings_path(&self.config.data_directory, &self.config.game_directory);
        self.resolution = settings::read_resolution(&path).unwrap_or_else(|_| "default".to_owned());
    }

    fn apply_resolution(&mut self) {
        let path = settings::title_settings_path(&self.config.data_directory, &self.config.game_directory);
        match settings::write_resolution(&path, &self.resolution) {
            Ok(()) => {
                self.status = format!(
                    "Risoluzione salvata in {}. Il cambio vale al prossimo avvio.",
                    path.display()
                );
            }
            Err(error) => self.status = format!("Impossibile salvare la risoluzione: {error:#}"),
        }
    }

    fn refresh_mods(&mut self) {
        self.update_config_from_fields();
        self.mods = mods::scan_mods_in(&self.config.larp_executable, &self.config.mods_directory);
        self.packages = match modstore::installed_packages(&self.config.mods_directory) {
            Ok(packages) => packages,
            Err(error) => {
                self.status = format!("Elenco pacchetti mod non leggibile: {error:#}");
                Vec::new()
            }
        };
    }

    fn refresh_catalogue(&mut self) {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let result = modstore::fetch_catalogue().map_err(|error| format!("{error:#}"));
            let _ = sender.send(result);
        });
        self.catalogue_receiver = Some(receiver);
        self.status = "Download del catalogo community in corso...".to_owned();
    }

    fn install_repository(&mut self, repository: String, display_name: Option<String>) {
        self.update_config_from_fields();
        if self.config.mods_directory.as_os_str().is_empty() {
            self.status = "Seleziona prima la cartella delle mod.".to_owned();
            return;
        }
        let directory = self.config.mods_directory.clone();
        let allow_unverified = self.allow_unverified_mods;
        let repository_status = repository.clone();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let result = modstore::install_github_mod(
                &repository,
                display_name.as_deref(),
                &directory,
                allow_unverified,
            )
            .map_err(|error| format!("{error:#}"));
            let _ = sender.send(result);
        });
        self.mod_install_receiver = Some(receiver);
        self.status = format!("Download e verifica della mod da {repository_status} in corso...");
    }

    fn pick_zip_install(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Archivio mod ZIP", &["zip"])
            .pick_file()
        else {
            return;
        };
        if !self.allow_unverified_mods {
            self.status = "Conferma prima l'installazione di ZIP locali non verificati.".to_owned();
            return;
        }
        self.update_config_from_fields();
        let directory = self.config.mods_directory.clone();
        let path_status = path.display().to_string();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let result = modstore::install_zip_file(&path, &directory, true)
                .map_err(|error| format!("{error:#}"));
            let _ = sender.send(result);
        });
        self.mod_install_receiver = Some(receiver);
        self.status = format!("Importazione di {path_status} in corso...");
    }

    fn install_sdl_runtime(&mut self) {
        self.update_config_from_fields();
        let directory = self.config.sdl_directory.clone();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let result = modstore::install_sdl3_runtime(&directory)
                .map_err(|error| format!("{error:#}"));
            let _ = sender.send(result);
        });
        self.sdl_install_receiver = Some(receiver);
        self.status = "Download e verifica del runtime controller SDL3 in corso...".to_owned();
    }

    fn poll_background_tasks(&mut self) {
        if let Some(receiver) = self.catalogue_receiver.take() {
            match receiver.try_recv() {
                Ok(Ok(entries)) => {
                    self.status = format!("Catalogo aggiornato: {} mod disponibili.", entries.len());
                    self.catalogue = entries;
                }
                Ok(Err(error)) => self.status = format!("Catalogo non disponibile: {error}"),
                Err(TryRecvError::Empty) => self.catalogue_receiver = Some(receiver),
                Err(TryRecvError::Disconnected) => self.status = "Download del catalogo interrotto.".to_owned(),
            }
        }
        if let Some(receiver) = self.mod_install_receiver.take() {
            match receiver.try_recv() {
                Ok(Ok(report)) => {
                    self.status = format!(
                        "Mod '{}' installata in {} ({} plugin, {} file dati; checksum {}).",
                        report.name,
                        report.directory.display(),
                        report.plugin_files,
                        report.data_files,
                        if report.checksum_verified { "verificato" } else { "non verificato" },
                    );
                    self.refresh_mods();
                }
                Ok(Err(error)) => self.status = format!("Installazione mod non riuscita: {error}"),
                Err(TryRecvError::Empty) => self.mod_install_receiver = Some(receiver),
                Err(TryRecvError::Disconnected) => self.status = "Installazione mod interrotta.".to_owned(),
            }
        }
        if let Some(receiver) = self.sdl_install_receiver.take() {
            match receiver.try_recv() {
                Ok(Ok(path)) => self.status = format!("Runtime SDL3 installato e verificato: {}", path.display()),
                Ok(Err(error)) => self.status = format!("Installazione SDL3 non riuscita: {error}"),
                Err(TryRecvError::Empty) => self.sdl_install_receiver = Some(receiver),
                Err(TryRecvError::Disconnected) => self.status = "Installazione SDL3 interrotta.".to_owned(),
            }
        }
    }

    fn start_preload(&mut self) {
        if self.child.is_some() || self.preload_child.is_some() {
            self.status = "Chiudi prima la sessione LARP già in esecuzione.".to_owned();
            return;
        }
        if let Err(error) = self.save_config() {
            self.status = format!("Impossibile salvare le impostazioni: {error:#}");
            return;
        }
        if !self.config.larp_executable.is_file() {
            self.status = "Seleziona un larp.exe valido prima della precompilazione.".to_owned();
            return;
        }
        for directory in [
            &self.config.cache_directory,
            &self.config.data_directory,
            &self.config.pipeline_directory,
        ] {
            if let Err(error) = std::fs::create_dir_all(directory) {
                self.status = format!("Impossibile creare {}: {error}", directory.display());
                return;
            }
        }

        let binary_directory = self.config.larp_executable.parent().unwrap_or(&self.root);
        let log_directory = binary_directory.join("logs");
        if let Err(error) = std::fs::create_dir_all(&log_directory) {
            self.status = format!("Impossibile creare la cartella dei log: {error}");
            return;
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis());
        let log_path = log_directory.join(format!("preload-{stamp}.log"));
        let stdout = match File::create(&log_path) {
            Ok(file) => file,
            Err(error) => {
                self.status = format!("Impossibile creare il log di precompilazione: {error}");
                return;
            }
        };
        let stderr = match stdout.try_clone() {
            Ok(file) => file,
            Err(error) => {
                self.status = format!("Impossibile duplicare il log di precompilazione: {error}");
                return;
            }
        };

        let progress_path = self.config.pipeline_directory.join("offline-preload-progress.txt");
        let preload_executable = select_larp_executable(&self.config.larp_executable);
        let mut command = Command::new(&preload_executable);
        command
            .arg("preload")
            .current_dir(&self.root)
            .env("LARP_ROOT", &self.root)
            .env("LARP_GAME_DIR", &self.config.game_directory)
            .env("LARP_CACHE_DIR", &self.config.cache_directory)
            .env("LARP_DATA_DIR", &self.config.data_directory)
            .env("LARP_PIPELINE_CACHE_DIR", &self.config.pipeline_directory)
            .env("LARP_PRELOAD_PROGRESS_FILE", &progress_path)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        if self.config.preload_threads == "auto" {
            command.env_remove("LARP_PRELOAD_THREADS");
        } else {
            command.env("LARP_PRELOAD_THREADS", &self.config.preload_threads);
        }
        command.env_remove("LARP_PRELOAD");
        command.env_remove("LARP_PRELOAD_CPU");

        match command.spawn() {
            Ok(child) => {
                let binary_name = preload_executable
                    .file_name()
                    .map(|name| name.to_string_lossy())
                    .unwrap_or_default();
                self.status = format!(
                    "Precompilazione shader/pipeline avviata con {binary_name} (PID {}). Può richiedere tempo e memoria; il gioco deve restare chiuso.",
                    child.id()
                );
                self.preload_log_path = Some(log_path);
                self.preload_child = Some(child);
            }
            Err(error) => self.status = format!("Avvio della precompilazione non riuscito: {error}"),
        }
    }

    fn poll_preload(&mut self) {
        let finished = match self.preload_child.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(Some(status)) => Some(status),
                Ok(None) => None,
                Err(error) => {
                    self.status = format!("Errore durante il controllo della precompilazione: {error}");
                    None
                }
            },
            None => None,
        };
        if let Some(status) = finished {
            self.preload_child = None;
            self.status = match status.code() {
                Some(0) => "Precompilazione offline completata. Le pipeline registrate sono nella cache.".to_owned(),
                Some(code) => format!("Precompilazione terminata con codice {code}. Consulta il log."),
                None => "Precompilazione interrotta da Windows.".to_owned(),
            };
        }
    }

    fn start_game(&mut self) {
        if self.child.is_some() || self.preload_child.is_some() {
            self.status = "LARP è già in esecuzione da questo launcher.".to_owned();
            return;
        }
        if let Err(error) = self.save_config() {
            self.status = format!("Impossibile salvare le impostazioni: {error:#}");
            return;
        }
        let mut launch_config = self.config.clone();
        if self.safe_mode {
            launch_config.mods_enabled = false;
        }
        let plan = match build_launch_plan(&launch_config, &self.root) {
            Ok(plan) => plan,
            Err(error) => {
                self.status = format!("Avvio non pronto: {error:#}");
                return;
            }
        };
        if let Err(error) = create_launch_directories(&plan, &self.config) {
            self.status = format!("Impossibile creare le cartelle necessarie: {error:#}");
            return;
        }

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis());
        let log_path = plan.log_directory.join(format!("launcher-{stamp}.log"));
        let stdout = match File::create(&log_path) {
            Ok(file) => file,
            Err(error) => {
                self.status = format!("Impossibile creare il log {}: {error}", log_path.display());
                return;
            }
        };
        let stderr = match stdout.try_clone() {
            Ok(file) => file,
            Err(error) => {
                self.status = format!("Impossibile duplicare il file di log: {error}");
                return;
            }
        };

        let mut command = Command::new(&plan.executable);
        command
            .args(&plan.arguments)
            .current_dir(&plan.working_directory)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        for key in &plan.remove_environment {
            command.env_remove(key);
        }
        for (key, value) in &plan.environment {
            command.env(key, value);
        }

        match command.spawn() {
            Ok(child) => {
                self.status = format!(
                    "LARP avviato (PID {}). Log: {}",
                    child.id(),
                    log_path.display()
                );
                self.log_path = Some(log_path);
                self.child = Some(child);
            }
            Err(error) => self.status = format!("Avvio di larp.exe non riuscito: {error}"),
        }
    }

    fn poll_game(&mut self) {
        let finished = match self.child.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(Some(status)) => Some(status),
                Ok(None) => None,
                Err(error) => {
                    self.status = format!("Errore durante il controllo del processo: {error}");
                    None
                }
            },
            None => None,
        };
        if let Some(status) = finished {
            self.child = None;
            self.status = match status.code() {
                Some(0) => "LARP è terminato correttamente.".to_owned(),
                Some(code) => format!("LARP è terminato con codice {code}. Controlla il log."),
                None => "LARP è stato terminato da Windows.".to_owned(),
            };
            self.reload_resolution();
            self.refresh_mods();
        }
    }

    fn open_path(path: &Path) {
        #[cfg(windows)]
        {
            let _ = Command::new("explorer.exe").arg(path).spawn();
        }
        #[cfg(not(windows))]
        {
            let _ = Command::new("xdg-open").arg(path).spawn();
        }
    }

    fn open_logs(&mut self) {
        let Some(executable) = self.config.larp_executable.parent() else {
            self.status = "Percorso di larp.exe non valido.".to_owned();
            return;
        };
        let directory = executable.join("logs");
        if let Err(error) = std::fs::create_dir_all(&directory) {
            self.status = format!("Impossibile aprire la cartella log: {error}");
            return;
        }
        Self::open_path(&directory);
    }

    fn open_mod_folder(&mut self) {
        self.update_config_from_fields();
        let directory = self.config.mods_directory.clone();
        if let Err(error) = std::fs::create_dir_all(&directory) {
            self.status = format!("Impossibile creare la cartella mod: {error}");
            return;
        }
        Self::open_path(&directory);
    }

    fn draw_sidebar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("launcher-navigation")
            .resizable(false)
            .default_size(184.0)
            .show(ui, |ui| {
                ui.add_space(12.0);
                ui.heading("LARP");
                ui.label(egui::RichText::new("Launcher").color(egui::Color32::from_gray(190)));
                ui.add_space(24.0);
                for (page, title) in [
                    (Page::Home, "Home"),
                    (Page::Graphics, "Grafica"),
                    (Page::Performance, "Prestazioni"),
                    (Page::Mods, "Mod"),
                    (Page::Settings, "Impostazioni"),
                ] {
                    if ui.selectable_label(self.page == page, title).clicked() {
                        self.page = page;
                        if page == Page::Mods {
                            self.refresh_mods();
                        }
                        if page == Page::Graphics {
                            self.reload_resolution();
                        }
                    }
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(8.0);
                    ui.label(egui::RichText::new("LARP Launcher · anteprima").small().weak());
                    if self.child.is_some() {
                        ui.label(egui::RichText::new("Gioco in esecuzione").color(egui::Color32::from_rgb(130, 220, 150)));
                    }
                });
            });
    }

    fn draw_home(&mut self, ui: &mut egui::Ui) {
        ui.heading("Home");
        ui.label("Avvio diretto di LARP, senza script .bat o PowerShell intermedi.");
        ui.add_space(16.0);

        ui.group(|ui| {
            ui.label(egui::RichText::new("Cartella gioco").strong());
            ui.label(self.game_directory.as_str());
            ui.add_space(6.0);
            ui.label(egui::RichText::new("Eseguibile LARP").strong());
            ui.label(self.larp_executable.as_str());
            ui.add_space(6.0);
            ui.label(egui::RichText::new("Cache / pipeline").strong());
            ui.label(self.cache_directory.as_str());
            ui.label(self.pipeline_directory.as_str());
            ui.add_space(6.0);
            ui.label(egui::RichText::new("Dati e salvataggi").strong());
            ui.label(self.data_directory.as_str());
        });

        ui.add_space(18.0);
        ui.horizontal(|ui| {
            let can_launch = self.child.is_none() && self.preload_child.is_none();
            if ui
                .add_enabled(can_launch, egui::Button::new(egui::RichText::new("GIOCA").size(20.0)))
                .clicked()
            {
                self.start_game();
            }
            if ui.button("Apri log").clicked() {
                self.open_logs();
            }
        });
        if self.safe_mode {
            ui.label(egui::RichText::new("Modalità sicura: il loader delle mod è disattivato per questo avvio.").color(egui::Color32::YELLOW));
        }
        ui.add_space(16.0);
        ui.label(egui::RichText::new("Stato").strong());
        ui.label(&self.status);
        if let Some(path) = &self.log_path {
            ui.label(egui::RichText::new(format!("Ultimo log: {}", path.display())).small());
        }
        if let Some(warning) = &self.warning {
            ui.colored_label(egui::Color32::YELLOW, warning);
        }
    }

    fn draw_graphics(&mut self, ui: &mut egui::Ui) {
        ui.heading("Grafica");
        ui.label("Le opzioni proposte corrispondono al catalogo effettivo di questa build LARP.");
        ui.add_space(12.0);
        let current = self.resolution.clone();
        let mut selected = current.clone();
        egui::ComboBox::from_id_salt("larp-resolution")
            .selected_text(if current == "default" { "Predefinita del gioco" } else { current.as_str() })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut selected, "default".to_owned(), "Predefinita del gioco");
                for value in supported_resolutions() {
                    ui.selectable_value(&mut selected, value.to_owned(), value);
                }
            });
        if selected != current {
            self.resolution = selected;
        }
        ui.horizontal(|ui| {
            if ui.button("Applica risoluzione").clicked() {
                self.apply_resolution();
            }
            if ui.button("Rileggi settings.ini").clicked() {
                self.reload_resolution();
                self.status = "Risoluzione riletta dal file del gioco.".to_owned();
            }
        });
        ui.add_space(12.0);
        ui.label(format!(
            "File modificato: {}",
            settings::title_settings_path(&self.config.data_directory, &self.config.game_directory).display()
        ));
        ui.label("Il launcher scrive in settings.ini e rimuove gli override d'ambiente residui. F10 può ancora modificare il valore e la scelta viene riletta al riavvio del launcher.");
        ui.label("Le risoluzioni personalizzate non presenti nel catalogo runtime non sono offerte: in questa build verrebbero ignorate dal parser.");
    }

    fn draw_performance(&mut self, ui: &mut egui::Ui) {
        ui.heading("Prestazioni, shader e pipeline");
        ui.checkbox(
            &mut self.config.gpu_profiling,
            "Profiling GPU dettagliato (LARP_CARD_TIMES)",
        );
        ui.label("Aggiunge timestamp GPU a draw, dispatch e attività delle code. Usalo per sessioni brevi: la misurazione aggiunge lavoro.");
        ui.separator();

        ui.label(egui::RichText::new("Precompilazione offline").strong());
        ui.label("LARP riproduce e compila le pipeline registrate durante sessioni precedenti, senza avviare il gioco. Non può inventare pipeline mai osservate: per coprire nuove scene, esplorale prima in gioco.");
        egui::ComboBox::from_id_salt("preload-threads")
            .selected_text(match self.config.preload_threads.as_str() {
                "auto" => "Thread: Automatico (CPU/RAM)".to_owned(),
                "low" => "Thread: Basso".to_owned(),
                "medium" => "Thread: Medio".to_owned(),
                "high" => "Thread: Alto".to_owned(),
                "max" => "Thread: Massimo".to_owned(),
                value => format!("Thread: {value}"),
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.config.preload_threads, "auto".to_owned(), "Automatico (CPU/RAM)");
                ui.selectable_value(&mut self.config.preload_threads, "low".to_owned(), "Basso");
                ui.selectable_value(&mut self.config.preload_threads, "medium".to_owned(), "Medio");
                ui.selectable_value(&mut self.config.preload_threads, "high".to_owned(), "Alto");
                ui.selectable_value(&mut self.config.preload_threads, "max".to_owned(), "Massimo");
                ui.separator();
                for count in ["4", "6", "8", "12", "16", "24", "32"] {
                    ui.selectable_value(
                        &mut self.config.preload_threads,
                        count.to_owned(),
                        format!("{count} thread"),
                    );
                }
            });
        ui.horizontal(|ui| {
            let can_preload = self.child.is_none() && self.preload_child.is_none();
            if ui.add_enabled(can_preload, egui::Button::new("Precompila shader e pipeline offline")).clicked() {
                self.start_preload();
            }
            if ui.button("Apri log").clicked() {
                if let Some(path) = self.preload_log_path.as_ref() {
                    Self::open_path(path);
                } else {
                    self.open_logs();
                }
            }
        });
        if self.preload_child.is_some() {
            ui.label(egui::RichText::new("Precompilazione in corso…").color(egui::Color32::LIGHT_BLUE));
        }
        let progress_path = self.config.pipeline_directory.join("offline-preload-progress.txt");
        if let Ok(progress) = std::fs::read_to_string(&progress_path) {
            ui.label("Ultimo stato del preloader:");
            ui.monospace(progress.lines().take(8).collect::<Vec<_>>().join("\n"));
        }
        if let Some(path) = &self.preload_log_path {
            ui.label(egui::RichText::new(format!("Log: {}", path.display())).small());
        }

        ui.separator();
        ui.label(egui::RichText::new("Presentazione AMD").strong());
        ui.checkbox(
            &mut self.config.amd_fsr_swapchain,
            "Swapchain AMD FidelityFX (FSR Frame Generation, sperimentale)",
        );
        ui.label("Quando attiva, LARP chiede al runtime AMD FidelityFX di gestire la swapchain DX12 per FSR Frame Generation. È il wrapper di presentazione AMD, non una sostituzione generica della swapchain per ogni renderer; DLSS e gli altri generatori restano sul proprio percorso. Se manca il provider compatibile, LARP mantiene la swapchain standard.");
        let fsr_loader = self.config.larp_executable.parent()
            .map(|directory| directory.join("fsr").join("amd_fidelityfx_loader_dx12.dll"));
        if fsr_loader.as_ref().is_some_and(|path| path.is_file()) {
            ui.label(egui::RichText::new("Runtime AMD FidelityFX rilevato accanto a larp.exe.").color(egui::Color32::LIGHT_GREEN));
        } else {
            ui.colored_label(egui::Color32::YELLOW, "Runtime AMD FidelityFX non rilevato in bin\\fsr: il wrapper resterà sul percorso standard finché le librerie compatibili non saranno installate.");
        }
        ui.colored_label(egui::Color32::YELLOW, "Integrazione sperimentale: la stabilità del wrapper FSR 4.x non è ancora stata verificata su tutte le GPU RX 9000. Attivala solo se il runtime e il driver sono compatibili e controlla i log in caso di device removed.");

        ui.separator();
        ui.label(egui::RichText::new("Diagnostica").strong());
        ui.label("Il monitoraggio sessione è già disponibile nel runtime; il profiling GPU dettagliato non modifica profili del driver.");
        if ui.button("Salva impostazioni").clicked() {
            if let Err(error) = self.save_config() {
                self.status = format!("Salvataggio non riuscito: {error:#}");
            }
        }
    }

    fn draw_mods(&mut self, ui: &mut egui::Ui) {
        ui.heading("Mod");
        let mut changed = false;
        ui.horizontal(|ui| {
            let mut enabled = self.config.mods_enabled && !self.safe_mode;
            let response = ui.add_enabled(
                !self.safe_mode,
                egui::Checkbox::new(&mut enabled, "Carica mod native"),
            );
            changed = response.changed();
            if ui.button("Apri cartella mod").clicked() {
                self.open_mod_folder();
            }
            if ui.button("Aggiorna installate").clicked() {
                self.refresh_mods();
            }
            if changed && !self.safe_mode {
                self.config.mods_enabled = enabled;
            }
        });
        if changed && !self.safe_mode {
            if let Err(error) = self.save_config() {
                self.status = format!("Salvataggio non riuscito: {error:#}");
            }
        }
        if self.safe_mode {
            ui.label("La modalità sicura disattiva le mod per questa sessione.");
        }

        Self::path_field(ui, "Cartella mod dedicata", &mut self.mods_directory, true, false);
        ui.label("Il loader cerca ricorsivamente DLL e ASI in questa cartella. Ogni pacchetto viene installato in una sottocartella separata; le cartelle legacy restano disponibili.");
        ui.separator();

        ui.label(egui::RichText::new("Installa da GitHub o ZIP").strong());
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.mod_source_url)
                .desired_width(470.0)
                .hint_text("https://github.com/autore/mod"));
            if ui.button("Installa repository").clicked() {
                self.install_repository(self.mod_source_url.trim().to_owned(), None);
            }
        });
        ui.horizontal(|ui| {
            if ui.button("Importa archivio ZIP…").clicked() {
                self.pick_zip_install();
            }
            ui.checkbox(&mut self.allow_unverified_mods, "Consento mod community senza checksum verificato");
        });
        ui.label("Il launcher scarica gli asset della Release GitHub (ZIP, DLL o ASI), non esegue script del repository. Per gli asset con digest SHA-256 verifica il file; per ZIP locali o release senza digest richiede il consenso esplicito.");
        ui.label("DLL e ASI sono codice nativo: installa solo mod di cui ti fidi. L'estrattore blocca path traversal, link simbolici, eseguibili e DLL proxy di sistema.");
        ui.separator();

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Catalogo community").strong());
            if ui.button("Aggiorna catalogo online").clicked() {
                self.refresh_catalogue();
            }
            if self.catalogue_receiver.is_some() {
                ui.spinner();
            }
        });
        let catalogue = self.catalogue.clone();
        if catalogue.is_empty() {
            ui.label("Nessuna voce caricata. Il catalogo è filtrato usando il tracker delle segnalazioni.");
        } else {
            egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                for entry in catalogue {
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(&entry.name).strong());
                            ui.label(egui::RichText::new(&entry.category).weak().small());
                            if ui.button("Installa").clicked() {
                                self.install_repository(entry.repo.clone(), Some(entry.name.clone()));
                            }
                        });
                        if !entry.description.is_empty() {
                            ui.label(&entry.description);
                        }
                        ui.label(egui::RichText::new(format!(
                            "{} · {} · release {}",
                            entry.repo,
                            if entry.licence.is_empty() { "licenza non dichiarata" } else { &entry.licence },
                            if entry.latest_tag.is_empty() { "ultima" } else { &entry.latest_tag },
                        )).small().weak());
                    });
                }
            });
        }
        ui.separator();

        ui.label(egui::RichText::new("Pacchetti installati").strong());
        ui.label("Ogni mod importata dal catalogo, da GitHub o da ZIP resta nella propria cartella. Puoi attivare o disattivare l'intero pacchetto, aprirlo o rimuoverlo.");
        let packages = self.packages.clone();
        if packages.is_empty() {
            ui.label("Non ci sono pacchetti gestiti dal launcher. Le cartelle mod legacy restano intatte.");
        }
        for package in packages {
            let package_path = package.directory.clone();
            let mods_root = self.config.mods_directory.clone();
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    if package.plugin_files > 0 && package.enabled_files < package.plugin_files {
                        if ui.button("Attiva tutto").clicked() {
                            if self.child.is_some() {
                                self.status = "Chiudi il gioco prima di modificare i pacchetti mod.".to_owned();
                            } else {
                                match modstore::set_package_enabled(&mods_root, &package_path, true) {
                                    Ok(()) => self.refresh_mods(),
                                    Err(error) => self.status = format!("Attivazione del pacchetto non riuscita: {error:#}"),
                                }
                            }
                        }
                    }
                    if package.enabled_files > 0 {
                        if ui.button("Disattiva tutto").clicked() {
                            if self.child.is_some() {
                                self.status = "Chiudi il gioco prima di modificare i pacchetti mod.".to_owned();
                            } else {
                                match modstore::set_package_enabled(&mods_root, &package_path, false) {
                                    Ok(()) => self.refresh_mods(),
                                    Err(error) => self.status = format!("Disattivazione del pacchetto non riuscita: {error:#}"),
                                }
                            }
                        }
                    }
                    ui.label(egui::RichText::new(&package.name).strong());
                    ui.label(format!("{}/{} plugin attivi", package.enabled_files, package.plugin_files));
                    if ui.button("Apri").clicked() {
                        Self::open_path(&package_path);
                    }
                    if self.pending_mod_removal.as_ref() == Some(&package_path) {
                        if ui.button("Conferma rimozione").clicked() {
                            if self.child.is_some() {
                                self.status = "Chiudi il gioco prima di rimuovere una mod.".to_owned();
                            } else {
                                match modstore::remove_installed_package(&mods_root, &package_path) {
                                    Ok(()) => {
                                        self.pending_mod_removal = None;
                                        self.status = format!("Pacchetto '{}' rimosso.", package.name);
                                        self.refresh_mods();
                                    }
                                    Err(error) => self.status = format!("Rimozione del pacchetto non riuscita: {error:#}"),
                                }
                            }
                        }
                        if ui.button("Annulla").clicked() {
                            self.pending_mod_removal = None;
                        }
                    } else if ui.button("Rimuovi").clicked() {
                        self.pending_mod_removal = Some(package_path.clone());
                    }
                });
                ui.label(egui::RichText::new(format!(
                    "{} · {} · {}",
                    package.source,
                    if package.checksum_verified { "SHA-256 verificato" } else { "codice community non verificato" },
                    package.directory.display()
                )).small().weak());
                if package.plugin_files > 0 && package.enabled_files < package.plugin_files {
                    ui.colored_label(egui::Color32::YELLOW, "Pacchetto disattivato o parzialmente attivo.");
                }
            });
        }
        ui.separator();

        ui.label(egui::RichText::new("File DLL/ASI rilevati").strong());
        ui.label("Il loader carica i file DLL/ASI presenti; i file .off sono disattivati. L'ordine e i duplicati mostrati seguono la precedenza effettiva del runtime.");
        let items = self.mods.clone();
        if items.is_empty() {
            ui.label("Nessuna mod DLL/ASI trovata nelle cartelle riconosciute.");
        }
        egui::ScrollArea::vertical().max_height(250.0).show(ui, |ui| {
            for item in items {
                ui.horizontal(|ui| {
                    let mut enabled = item.enabled;
                    if ui.checkbox(&mut enabled, "").changed() {
                        match mods::set_enabled(&item.path, enabled) {
                            Ok(_) => self.refresh_mods(),
                            Err(error) => self.status = format!("Modifica mod non riuscita: {error}"),
                        }
                    }
                    ui.label(format!("{} · {}", item.file_name, item.kind.label()));
                    if item.shadowed {
                        ui.colored_label(egui::Color32::YELLOW, "duplicata: prevale un'altra cartella");
                    } else if let Some(order) = item.load_order {
                        ui.label(format!("ordine {order}"));
                    } else if !item.enabled {
                        ui.label("disattivata");
                    }
                });
                ui.label(egui::RichText::new(item.path.display().to_string()).small().weak());
                ui.separator();
            }
        });
        ui.label("Le cartelle separate evitano collisioni di file e rendono ogni mod gestibile singolarmente. Non possono però rimappare i tasti interni a DLL di terze parti: per eventuali hotkey condivise controlla la documentazione della mod. I duplicati di DLL/ASI vengono segnalati perché il loader ne caricherebbe una sola.");
    }

    fn path_field(
        ui: &mut egui::Ui,
        label: &str,
        value: &mut String,
        folder: bool,
        executable: bool,
    ) {
        ui.horizontal(|ui| {
            ui.label(label);
            ui.add(egui::TextEdit::singleline(value).desired_width(480.0));
            if ui.button("Sfoglia...").clicked() {
                let mut dialog = rfd::FileDialog::new();
                if executable {
                    dialog = dialog.add_filter("Eseguibile LARP", &["exe"]);
                    if let Some(path) = dialog.pick_file() {
                        *value = path.display().to_string();
                    }
                } else if folder {
                    if let Some(path) = dialog.pick_folder() {
                        *value = path.display().to_string();
                    }
                }
            }
        });
    }

    fn draw_settings(&mut self, ui: &mut egui::Ui) {
        ui.heading("Impostazioni");
        ui.label("Percorsi di gioco, cache, pipeline e dati persistenti.");
        ui.add_space(8.0);
        Self::path_field(ui, "larp.exe", &mut self.larp_executable, false, true);
        Self::path_field(ui, "Cartella gioco", &mut self.game_directory, true, false);
        Self::path_field(ui, "Cache shader", &mut self.cache_directory, true, false);
        Self::path_field(ui, "Cache pipeline", &mut self.pipeline_directory, true, false);
        Self::path_field(ui, "Dati / salvataggi", &mut self.data_directory, true, false);
        Self::path_field(ui, "Runtime controller SDL3", &mut self.sdl_directory, true, false);
        ui.horizontal(|ui| {
            if ui.button("Installa runtime SDL3 ufficiale").clicked() {
                self.install_sdl_runtime();
            }
            if ui.button("Apri cartella SDL3").clicked() {
                Self::open_path(Path::new(&self.sdl_directory));
            }
        });
        ui.label("DualShock 4, DualSense e DualSense Edge hanno già supporto HID nativo via USB/Bluetooth: non richiedono driver aggiuntivi. SDL3 amplia la compatibilità con gamepad generici e controller non esposti da XInput; il download installa solo SDL3.dll (libreria user-mode verificata), non un driver di sistema.");
        ui.label("Per i controller che richiedono un mapping specifico puoi usare il driver ufficiale del produttore o Steam Input. Evita di attivare contemporaneamente più remapper che creano pad virtuali.");
        ui.separator();

        egui::ComboBox::from_id_salt("console-model")
            .selected_text(match self.config.console {
                ConsoleModel::SeriesS => "Series S",
                ConsoleModel::SeriesX => "Series X",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.config.console, ConsoleModel::SeriesS, "Series S");
                ui.selectable_value(&mut self.config.console, ConsoleModel::SeriesX, "Series X");
            });
        egui::ComboBox::from_id_salt("input-mode")
            .selected_text(match self.config.input_mode {
                InputMode::Automatic => "Automatico",
                InputMode::KeyboardMouse => "Mouse e tastiera",
                InputMode::Gamepad => "Controller",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.config.input_mode, InputMode::Automatic, "Automatico");
                ui.selectable_value(&mut self.config.input_mode, InputMode::KeyboardMouse, "Mouse e tastiera");
                ui.selectable_value(&mut self.config.input_mode, InputMode::Gamepad, "Controller");
            });
        egui::ComboBox::from_id_salt("directstorage-order")
            .selected_text(match self.config.direct_storage_ordering {
                DirectStorageOrdering::Weighted => "Weighted",
                DirectStorageOrdering::Fifo => "FIFO",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.config.direct_storage_ordering, DirectStorageOrdering::Weighted, "Weighted");
                ui.selectable_value(&mut self.config.direct_storage_ordering, DirectStorageOrdering::Fifo, "FIFO");
            });
        ui.add_space(8.0);
        if ui.button("Salva impostazioni").clicked() {
            if let Err(error) = self.save_config() {
                self.status = format!("Salvataggio non riuscito: {error:#}");
            }
        }
        ui.label(format!("Configurazione launcher: {}", self.config_path.display()));
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_game();
        self.poll_preload();
        self.poll_background_tasks();
        ui.request_repaint_after(Duration::from_millis(350));
        egui::Panel::top("launcher-header").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("LARP Launcher");
                ui.separator();
                ui.label(egui::RichText::new("Windows · Direct3D 12").weak());
                if self.child.is_some() {
                    ui.label(egui::RichText::new("IN ESECUZIONE").color(egui::Color32::from_rgb(130, 220, 150)));
                } else if self.preload_child.is_some() {
                    ui.label(egui::RichText::new("PRECOMPILAZIONE").color(egui::Color32::LIGHT_BLUE));
                }
            });
        });
        self.draw_sidebar(ui);

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| match self.page {
                Page::Home => self.draw_home(ui),
                Page::Graphics => self.draw_graphics(ui),
                Page::Performance => self.draw_performance(ui),
                Page::Mods => self.draw_mods(ui),
                Page::Settings => self.draw_settings(ui),
            });
        });
    }
}
