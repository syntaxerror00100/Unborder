//! Settings, paired devices and this device's identity, kept in one file.

use crate::{
    discovery,
    id::{DeviceId, clean_name, decode_hex, encode_hex},
    layout::Layout,
    platform,
    secure::Identity,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub switch_at_edges: bool,
    pub share_clipboard: bool,
    /// Announce this device, and let others ask to pair.
    pub discoverable: bool,
    pub start_at_sign_in: bool,
    /// Let paired devices show this device's screen. Has to be allowed explicitly, because
    /// nothing here tells that somebody is looking.
    pub share_screen: bool,
    /// Ask on the internet whether there is a newer version when the window opens.
    pub look_for_updates: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            switch_at_edges: true,
            share_clipboard: true,
            discoverable: true,
            start_at_sign_in: true,
            share_screen: false,
            look_for_updates: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Paired {
    pub name: String,
    /// Where it was last seen, for networks that block discovery.
    pub address: Option<SocketAddr>,
    /// If set, its screen is shown here while the pointer is on it, or all the time.
    #[serde(default)]
    pub show: Option<Show>,
    /// The user has been told that this is possible, or has found out.
    #[serde(default)]
    pub show_offered: bool,
}

/// Where the screen of another device is shown.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Show {
    /// See `Monitor::id`. If not set, it is the monitor next to that device.
    pub monitor: Option<String>,
    /// It stays there when the pointer leaves.
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub name: String,
    /// Identity key, encrypted for the signed-in user.
    key: String,
    /// Local address to accept connections on. 0.0.0.0 means every network.
    pub listen_on: Ipv4Addr,
    pub port: u16,
    /// Folder for received files. Downloads/Unborder if not set.
    pub save_to: Option<PathBuf>,
    pub settings: Settings,
    pub paired: BTreeMap<DeviceId, Paired>,
    pub layout: Layout,
    /// The names of devices that were in the file, although the user has not agreed to them.
    #[serde(skip)]
    pub unapproved: Vec<String>,
    #[serde(skip)]
    path: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: clean_name(&platform::computer_name()),
            key: String::new(),
            listen_on: Ipv4Addr::UNSPECIFIED,
            port: discovery::PORT,
            save_to: None,
            settings: Settings::default(),
            paired: BTreeMap::new(),
            layout: Layout::default(),
            unapproved: Vec::new(),
            path: PathBuf::new(),
        }
    }
}

impl Config {
    /// If `approved` is given, no other devices are trusted, whatever the file says. See `guard`.
    pub fn load(dir: &Path, approved: Option<&BTreeSet<DeviceId>>) -> Result<(Self, Identity)> {
        let path = dir.join("config.json");
        let read = || {
            fs::create_dir_all(dir)?;
            Ok(fs::read(&path))
        };
        let mut config = match platform::with_normal_rights(read)? {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                // Keep the unreadable file so nothing is lost silently.
                crate::log!("config is damaged, starting fresh: {e}");
                let keep = || Ok(fs::rename(&path, dir.join("config.damaged.json"))?);
                let _ = platform::with_normal_rights(keep);
                Config::default()
            }),
            Err(_) => Config::default(),
        };
        config.path = path;

        let identity = decode_hex(&config.key)
            .and_then(|sealed| platform::unprotect(&sealed))
            .and_then(|bytes| Identity::from_bytes(&bytes));
        let identity = match identity {
            Some(identity) => identity,
            None => {
                // First start, or the file was copied from another computer. Other devices
                // know us by the old key, so those pairings cannot be kept.
                let identity = Identity::generate();
                let sealed =
                    platform::protect(&identity.to_bytes()).context("protecting the key")?;
                config.key = encode_hex(&sealed);
                config.paired.clear();
                config.layout = Layout::default();
                identity
            }
        };
        if let Some(approved) = approved {
            let unapproved = config
                .paired
                .iter()
                .filter(|(id, _)| !approved.contains(id));
            config.unapproved = unapproved.map(|(_, p)| clean_name(&p.name)).collect();
            config.paired.retain(|id, _| approved.contains(id));
        }
        config.layout.cells.entry(identity.id).or_insert((0, 0));
        config.tidy_layout(identity.id);
        config.save();
        Ok((config, identity))
    }

    /// The arrangement comes from other devices, too. Whatever they put into it, only devices that
    /// are paired with this one stay in there, and all of them can be found.
    pub fn tidy_layout(&mut self, me: DeviceId) {
        let paired = &self.paired;
        let is_known = |id: &DeviceId| *id == me || paired.contains_key(id);
        self.layout.tidy(is_known);
        for id in self.paired.keys() {
            self.layout.add(me, *id);
        }
    }

    pub fn save(&self) {
        let write = || -> Result<()> {
            // Replace the file in one step so a crash cannot leave half of it behind.
            let temp = self.path.with_extension("tmp");
            fs::write(&temp, serde_json::to_vec_pretty(self)?)?;
            Ok(fs::rename(&temp, &self.path)?)
        };
        if let Err(e) = platform::with_normal_rights(write) {
            crate::log!("saving the config failed: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("unborder-test-{:x}", crate::id::random_u64()))
    }

    #[test]
    fn identity_and_pairings_survive_a_restart() {
        let dir = temp_dir();
        let (mut config, identity) = Config::load(&dir, None).unwrap();
        let other = DeviceId([9; 32]);
        config.paired.insert(
            other,
            Paired {
                name: "Laptop".into(),
                address: None,
                show: Some(Show {
                    monitor: Some("right".into()),
                    pinned: true,
                }),
                show_offered: true,
            },
        );
        config.settings.share_clipboard = false;
        config.save();

        let (again, same) = Config::load(&dir, None).unwrap();
        assert_eq!(same.id, identity.id);
        assert_eq!(again.paired[&other].name, "Laptop");
        let show = again.paired[&other].show.clone().unwrap();
        assert_eq!(show.monitor.as_deref(), Some("right"));
        assert!(show.pinned);
        assert!(!again.settings.share_clipboard);

        let text = fs::read_to_string(dir.join("config.json")).unwrap();
        assert!(
            !text.contains(&encode_hex(&identity.to_bytes()[..32])),
            "key is not in clear text"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn files_from_before_screens_were_shown_still_load() {
        let paired: Paired = serde_json::from_str(r#"{"name":"Laptop","address":null}"#).unwrap();
        assert_eq!(paired.show, None);
        let settings: Settings = serde_json::from_str(r#"{"share_clipboard":false}"#).unwrap();
        assert!(
            !settings.share_screen,
            "nobody can look without being allowed to"
        );
        let show: Show = serde_json::from_str(r#"{"monitor":null}"#).unwrap();
        assert!(!show.pinned, "from before screens could stay");
    }

    #[test]
    fn devices_that_another_program_has_added_are_not_trusted() {
        let dir = temp_dir();
        let (mut config, _) = Config::load(&dir, None).unwrap();
        let (laptop, intruder) = (DeviceId([9; 32]), DeviceId([66; 32]));
        for (id, name) in [(laptop, "Laptop"), (intruder, "Not\nyours")] {
            let paired = serde_json::json!({ "name": name, "address": null });
            let paired = serde_json::from_value(paired).unwrap();
            config.paired.insert(id, paired);
        }
        config.save();

        let (config, _) = Config::load(&dir, Some(&[laptop].into())).unwrap();
        let known: Vec<_> = config.paired.keys().copied().collect();
        assert_eq!(known, [laptop]);
        assert!(!config.layout.cells.contains_key(&intruder));
        assert_eq!(config.unapproved, ["Notyours"]);
        // And it does not come back when the program runs without special rights.
        let (config, _) = Config::load(&dir, None).unwrap();
        assert_eq!(config.paired.len(), 1);
        assert!(config.unapproved.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_damaged_file_is_set_aside() {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.json"), b"{ not json").unwrap();
        Config::load(&dir, None).unwrap();
        assert!(dir.join("config.damaged.json").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
