//! Which devices may control this one, if that means more than any program of the user can do.
//!
//! The background process may run as administrator, and then so can whoever sends it input. All
//! programs of the user can change the settings file, and they can tell the background process
//! whatever the window can. So neither is enough to add a device: the user has to be asked in a
//! way that those programs cannot answer, and the answer has to be kept where they cannot write.

use crate::id::DeviceId;
use anyhow::Result;
use std::collections::BTreeSet;

pub trait Guard: Send + Sync {
    /// The devices that the user has agreed to. Nothing if this has never been stored.
    fn approved(&self) -> Result<Option<BTreeSet<DeviceId>>>;
    fn set_approved(&self, devices: &BTreeSet<DeviceId>) -> Result<()>;
    /// Waits for the answer.
    fn ask(&self, question: &str) -> bool;
    /// The answer does not matter any more.
    fn withdraw(&self);
}
