//! The service for the lock screen, and its helper. See `platform/windows/lock`.
#![windows_subsystem = "windows"]

use anyhow::Result;
use std::process::ExitCode;
use unborder::platform;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE, // The helper has already told the background process why.
    }
}

fn run() -> Result<()> {
    platform::lock::prepare()?;
    platform::init();
    platform::run_lock_program()
}
