//! fgvk: a small settings window for framegen-vulkan frame generation profiles.

#[path = "../../rust/config/src/advanced.rs"]
mod advanced;
mod analysis;
mod app;
mod capture_ui;
mod config;
mod dll_check;
mod dll_locate;
mod launch;
mod launch_error;
mod launcher_conf;
mod live;
mod log_view;
mod pacing;
mod picker;
mod processes;
mod queues;
mod records;
mod state;
mod theme;
mod themes;
#[path = "../../rust/policy/src/tuning.rs"]
mod tuning;
mod ui_conf;

fn main() -> eframe::Result {
    // Arguments hand off to the launch helper before any window or graphics context exists.
    if let Err(status) = launch::dispatch(std::env::args_os()) {
        std::process::exit(status);
    }
    let themes = themes::Catalog::open(
        themes::resolve_dir(|key| std::env::var_os(key)),
        ui_conf::resolve_path(|key| std::env::var_os(key)),
    );
    let launch_profile = std::env::var(launch_error::PROFILE_ENV).ok();
    if let Ok(message) = std::env::var(launch_error::MESSAGE_ENV) {
        let profile = launch_profile.unwrap_or_default();
        return launch_error::show(message, profile, themes.palette());
    }
    let _window_lock = match state::window_lock_directory(|key| std::env::var_os(key)) {
        Some(directory) => match state::lock_window(&directory) {
            Ok(Some(lock)) => lock,
            Ok(None) => {
                eprintln!("framegen-vulkan: the settings window is already open");
                return Ok(());
            }
            Err(error) => {
                eprintln!("framegen-vulkan: cannot lock the settings window: {error}");
                std::process::exit(1);
            }
        },
        None => {
            eprintln!("framegen-vulkan: cannot locate the settings window lock directory");
            std::process::exit(1);
        }
    };
    let path = config::resolve_path(|key| std::env::var_os(key));
    let launcher_path = launcher_conf::resolve_path(|key| std::env::var_os(key));
    let state_path = state::resolve_path(|key| std::env::var_os(key));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("fgvk")
            .with_app_id("fgvk")
            .with_inner_size([744.0, 760.0])
            .with_min_inner_size([540.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native(
        "fgvk",
        options,
        Box::new(move |cc| {
            theme::apply(&cc.egui_ctx, &themes.palette());
            let mut app = app::App::new(path, state_path, launcher_path, themes);
            if let Some(name) = launch_profile {
                app.start_with(name);
            }
            Ok(Box::new(app))
        }),
    )
}
