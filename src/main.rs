#![windows_subsystem = "windows"]

use anyhow::{Context, Result};
use std::{
    env,
    fs::File,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread::sleep,
    time::Duration,
};
use unborder::{config::Config, engine::Engine, ipc, log, platform, ui};

fn main() {
    platform::init();
    // Set this to run a separate copy with its own identity, for example for testing.
    let dir = env::var_os("UNBORDER_HOME").map_or_else(platform::data_dir, PathBuf::from);
    let result = match env::args().nth(1).as_deref() {
        Some("--background") => run_background(&dir, false),
        Some("--sign-in") => run_background(&dir, true),
        _ => show_window(&dir),
    };
    if let Err(e) = result {
        platform::show_error(&format!("Unborder could not start.\n\n{e:#}"));
    }
}

/// Everything except the window.
fn run_background(dir: &Path, at_sign_in: bool) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let lock = File::create(dir.join("lock"))?;
    if lock.try_lock().is_err() {
        return Ok(()); // Already running.
    }
    log::start(dir);
    if at_sign_in && !Config::load(dir)?.0.settings.start_at_sign_in {
        return Ok(());
    }
    let engine = Engine::start(dir, platform::input::desktop())?;
    ipc::serve(engine.clone(), dir)?;
    let handler: Arc<dyn platform::Handler> = Arc::new(engine);
    platform::clipboard::start(handler.clone());
    platform::input::capture(handler.clone());
    platform::run(handler);
    platform::input::show_pointer_without_mouse(false);
    Ok(())
}

/// Opens the window, starting the background process first if necessary.
fn show_window(dir: &Path) -> Result<()> {
    platform::allow_focus_handover();
    let mut connection = ipc::connect(dir);
    if connection.is_err() {
        Command::new(env::current_exe()?)
            .arg("--background")
            .spawn()?;
        for _ in 0..100 {
            sleep(Duration::from_millis(50));
            connection = ipc::connect(dir);
            if connection.is_ok() {
                break;
            }
        }
    }
    let (updates, commands) = connection.context("The background process does not respond")?;
    ui::run(updates, commands)
}
