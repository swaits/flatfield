//! Flatfield binary entry point (`flatfield`).

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use flatfield_app::{FlatfieldApp, synthetic_laptop_backend};
use flatfield_audio::{Backend, CpalBackend};
use std::path::PathBuf;
use std::sync::Arc;

fn use_fake_audio() -> bool {
    std::env::args_os()
        .skip(1)
        .take_while(|arg| arg != "--")
        .any(|arg| arg == "--fake-audio")
}

fn main() -> eframe::Result {
    flatfield_app::install_crash_hook();
    match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(|arg| arg.to_str())
    {
        Some("--version") => {
            println!("Flatfield {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!(
                "Usage: flatfield [--fake-audio] [--] [SESSION.flatfield]\n\n\
                 --fake-audio  Use simulated speakers and microphone.\n\
                 --version     Show the Flatfield version."
            );
            return Ok(());
        }
        _ => {}
    }
    let fake = use_fake_audio();
    let backend: Arc<dyn Backend> = if fake {
        synthetic_laptop_backend()
    } else {
        Arc::new(CpalBackend::new())
    };
    let session = std::env::args_os()
        .skip(1)
        .find(|arg| arg != "--fake-audio" && arg != "--")
        .map(PathBuf::from);

    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/Flatfield.png"))
        .expect("embedded app icon");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(icon)
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([960.0, 600.0])
            .with_app_id("com.swaits.flatfield")
            .with_title("Flatfield"),
        ..Default::default()
    };

    eframe::run_native(
        "Flatfield",
        options,
        Box::new(move |cc| {
            let mut app = FlatfieldApp::new(cc, backend, fake);
            if !fake {
                let export = app.export_state_mut();
                export.set_open_folder_fn(flatfield_app::export_step::open_folder_system);
            }
            if let Some(path) = session {
                app.begin_open_session(path);
            }
            Ok(Box::new(app))
        }),
    )
}
