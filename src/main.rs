#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod app_audio;
mod audio;
mod clips;
mod config;
mod desktop;
mod engine;
mod folder;
mod hotkeys;
mod monitors;
mod playback;
mod quality;
mod startup;
mod ui;
mod updates;
mod window;

fn main() -> eframe::Result<()> {
    if std::env::args().any(|a| a == "--quit") {
        desktop::request_exit();
        return Ok(());
    }
    if std::env::args().any(|a| a == "--background-test") {
        if let Err(e) = desktop::background_test() {
            let _ = std::fs::write(
                config::data_dir().join("background-test.txt"),
                format!("FAILED: {e:#}"),
            );
            std::process::exit(1);
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--behavior-test") {
        if let Err(e) = engine::behavior_test() {
            let _ = std::fs::write(
                config::data_dir().join("behavior-test.txt"),
                format!("FAILED: {e:#}"),
            );
            std::process::exit(1);
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--soak-test" || a == "--worker-test") {
        if let Err(e) = engine::soak_test() {
            let _ = std::fs::write(
                config::data_dir().join("soak-test.txt"),
                format!("FAILED: {e:#}"),
            );
            std::process::exit(1);
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--capture-test") {
        if let Err(e) = engine::capture_test() {
            let _ = std::fs::write(
                config::data_dir().join("capture-test.txt"),
                format!("FAILED: {e:#}"),
            );
            std::process::exit(1);
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--nvenc-test") {
        if engine::nvenc_check::run().is_err() {
            std::process::exit(1);
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--self-test") {
        if let Err(e) = engine::self_test() {
            let _ = std::fs::write(
                config::data_dir().join("self-test.txt"),
                format!("FAILED: {e:#}"),
            );
            std::process::exit(1);
        }
        return Ok(());
    }
    let Some(_instance) = desktop::Instance::acquire() else {
        return Ok(());
    };
    let preview = std::env::args().any(|a| a == "--ui-snapshot");
    let compact_preview = preview && std::env::args().any(|a| a == "--compact");
    let settings_preview = preview && std::env::args().any(|a| a == "--settings");
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_visible(!startup::background())
            .with_active(!startup::background())
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!(
                    "../distribution/assets/xivReplay.png"
                ))
                .expect("embedded xivReplay icon"),
            )
            .with_inner_size(if compact_preview {
                [375.0, 680.0]
            } else if settings_preview {
                [934.0, 850.0]
            } else {
                [934.0, 685.0]
            })
            .with_min_inner_size([370.0, 460.0]),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    let result = eframe::run_native(
        "xivReplay",
        options,
        Box::new(|cc| Ok(Box::new(ui::App::new(cc)))),
    );
    // All capture threads and queued exports have finished before setup starts.
    drop(_instance);
    if result.is_ok() {
        updates::launch_pending();
    }
    result
}
