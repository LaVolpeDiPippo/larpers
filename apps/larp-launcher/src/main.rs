#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;

use std::path::PathBuf;

use eframe::egui;
use larp_launcher_core::config::{LauncherConfig, find_install_root, launcher_config_path};
use larp_launcher_core::launch::build_launch_plan;

fn main() -> eframe::Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let executable = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    let root = find_install_root(&executable);
    let config_path = launcher_config_path();
    let (config, warning) = LauncherConfig::load(&config_path, &root);
    let safe_mode = arguments.iter().any(|arg| arg == "--safe");

    if arguments.iter().any(|arg| arg == "--dry-run") {
        attach_parent_console();
        let mut preview_config = config.clone();
        if safe_mode {
            preview_config.mods_enabled = false;
        }
        match build_launch_plan(&preview_config, &root) {
            Ok(plan) => {
                println!("Comando: {}", plan.command_line());
                println!("Cartella di lavoro: {}", plan.working_directory.display());
                for (key, value) in &plan.environment {
                    println!("ENV {}={}", key.to_string_lossy(), value.to_string_lossy());
                }
                for key in &plan.remove_environment {
                    println!("Rimuovi ENV {}", key.to_string_lossy());
                }
                return Ok(());
            }
            Err(error) => {
                eprintln!("Piano di avvio non valido: {error:#}");
                std::process::exit(1);
            }
        }
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1080.0, 760.0])
            .with_min_inner_size([840.0, 620.0])
            .with_title("LARP Launcher"),
        ..Default::default()
    };

    eframe::run_native(
        "LARP Launcher",
        options,
        Box::new(move |context| {
            context.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(app::App::new(
                root,
                config,
                config_path,
                warning,
                safe_mode,
            )))
        }),
    )
}

fn attach_parent_console() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        // SAFETY: AttachConsole only attaches this process to its parent's console.
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}
