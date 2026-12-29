//! Showing this device's screen on another one, and the other way round.
//!
//! `source` captures and encodes, `viewer` decodes and shows. Both keep everything on the
//! graphics card. They have threads of their own and never make the input thread wait.

pub(super) mod camera;
mod codec;
pub(super) mod exchange;
pub(super) mod gpu;
mod libraries;
mod menu;
mod monitors;
mod pointer;
mod source;
mod viewer;

pub use monitors::monitors;
pub(super) use monitors::text;
pub use source::Source;
pub use viewer::Viewer;

#[cfg(test)]
pub(super) mod tests;
