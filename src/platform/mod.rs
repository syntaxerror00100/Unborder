//! Everything that depends on the operating system.
//!
//! To support another system, add a module next to `windows` with the same functions and
//! select it here. Nothing outside this folder contains OS-specific code.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(windows))]
compile_error!("Unborder does not support this operating system yet. See src/platform/mod.rs.");

use crate::{
    proto::{ClipKind, ClipOffer},
    router::{Event, Outcome},
    transfer::Received,
};
use std::path::PathBuf;

/// What the platform layer reports back. Implemented by the engine.
pub trait Handler: Send + Sync + 'static {
    /// A physical mouse or key event. Called on the input thread, so it must be quick.
    fn input(&self, event: Event) -> Outcome;
    /// Something was copied on this device.
    fn copied(&self, offer: ClipOffer);
    /// Something offered by another device is being pasted here. Blocks until it arrives.
    fn paste(&self, token: u64, kind: ClipKind) -> Option<Received>;
    /// Files that were dragged here from another device are dropped. Blocks until they arrive.
    fn drop_here(&self, token: u64) -> Option<Received>;
    /// Files that were dragged to another device have been let go there.
    fn dragged_out(&self, files: Vec<PathBuf>);
    fn screens_changed(&self);
    /// The screen was locked, or this user's session went to the background.
    fn locked(&self);
    fn open_window(&self);
    fn show_received(&self);
}
