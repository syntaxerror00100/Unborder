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

/// Set this to run a separate copy with its own identity, for example for testing.
const HOME: &str = "UNBORDER_HOME";
/// This file exists while a window is waiting for the background process to start.
const WANTED: &str = "wanted";

fn main() {
    platform::init();
    let home = env::var_os(HOME);
    let dir = home.map_or_else(platform::data_dir, PathBuf::from);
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
    let lock = platform::with_normal_rights(|| {
        std::fs::create_dir_all(dir)?;
        Ok(File::create(dir.join("lock"))?)
    })?;
    if lock.try_lock().is_err() {
        return Ok(()); // Already running.
    }
    log::start(dir);
    let take = || Ok(std::fs::remove_file(dir.join(WANTED))?);
    let wanted = platform::with_normal_rights(take).is_ok();
    if at_sign_in && !wanted && !Config::load(dir, None)?.0.settings.start_at_sign_in {
        return Ok(());
    }
    let engine = Engine::start(dir, platform::input::desktop(), platform::guard()?)?;
    // The mouse and keyboard matter more than the window.
    if let Err(e) = ipc::serve(engine.clone(), dir) {
        unborder::log!("the window cannot be used: {e:#}");
    }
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
        platform::with_normal_rights(|| {
            std::fs::create_dir_all(dir)?;
            Ok(File::create(dir.join(WANTED))?)
        })?;
        let started = env::var_os(HOME).is_none() && platform::start_as_installed();
        for attempt in 0..150 {
            // If that did not help after 3 seconds, start it without special rights.
            if attempt == if started { 60 } else { 0 } {
                Command::new(env::current_exe()?)
                    .arg("--background")
                    .spawn()?;
            }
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
