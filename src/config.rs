//! Settings, paired devices and this device's identity, kept in one file.

use crate::{
    discovery,
    id::{DeviceId, clean_name, decode_hex, encode_hex},
    layout::Layout,
    platform,
    secure::Identity,
};
use anyhow::{Context, Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

/// Why `load` fails. Nothing has been changed then.
const UNREADABLE: &str = "reading the settings";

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
    ///
    /// Fails, and leaves the file as it is, if it cannot be read, or is of no use and cannot be kept.
    pub fn load(dir: &Path, approved: Option<&BTreeSet<DeviceId>>) -> Result<(Self, Identity)> {
        Self::load_with(dir, approved, |line| crate::log!("{line}"))
    }

    fn load_with(
        dir: &Path,
        approved: Option<&BTreeSet<DeviceId>>,
        log: impl Fn(&str),
    ) -> Result<(Self, Identity)> {
        let path = dir.join("config.json");
        let damaged = dir.join("config.damaged.json");
        platform::with_normal_rights(|| Ok(fs::create_dir_all(dir)?))?;
        // Whoever sits here sees this, and then the program ends. The log says it, too.
        let give_up = |error: Error, what: String| {
            let error = error.context(what).context(UNREADABLE);
            log(&format!("{error:#}"));
            error
        };
        let no_copy = |error| give_up(error, format!("keeping a copy as {}", damaged.display()));
        let bytes = read(&path).map_err(|e| give_up(e, path.display().to_string()))?;
        let parsed = bytes.as_deref().map(serde_json::from_slice);
        let mut config = match parsed {
            Some(Ok(config)) => config,
            Some(Err(e)) => {
                // Keep the unreadable file so nothing is lost silently.
                let keep = || Ok(fs::rename(&path, &damaged)?);
                platform::with_normal_rights(keep).map_err(no_copy)?;
                // Not the message of the error, which can quote the file.
                let (kind, line, column) = (e.classify(), e.line(), e.column());
                log(&format!(
                    "config is damaged ({kind:?}, {line}:{column}), starting fresh"
                ));
                Config::default()
            }
            None => Config::default(),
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
                if let Some(bytes) = bytes.filter(|_| !config.key.is_empty()) {
                    // The names of the connected computers are still worth something.
                    let keep = || Ok(fs::write(&damaged, bytes)?);
                    platform::with_normal_rights(keep).map_err(no_copy)?;
                    log("the key cannot be opened, keeping a copy of the config");
                }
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

    /// What a device is called here if it says that this is its name. If another one is called that
    /// already, it gets a number: nobody must take it for the other one.
    pub fn name_for(&self, id: DeviceId, name: &str) -> String {
        let name = clean_name(name);
        let others = self.paired.iter().filter(|(other, _)| **other != id);
        let others = others.map(|(_, paired)| &paired.name).chain([&self.name]);
        let taken: BTreeSet<_> = others.map(|name| name.to_lowercase()).collect();
        let numbered = (2..).map(|n| format!("{name} ({n})"));
        let mut names = std::iter::once(name.clone()).chain(numbered);
        names
            .find(|name| !taken.contains(&name.to_lowercase()))
            .expect("there is always another number")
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

/// What is in the file, or `None` if there is none yet. Virus scanners and backup programs can keep
/// it to themselves for a moment, and only a missing file may be taken for a first start.
fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match platform::with_normal_rights(|| Ok(fs::read(path)))? {
            Ok(bytes) => return Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) if Instant::now() >= deadline => return Err(e.into()),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// The message about this kind of damage would quote it.
    const DAMAGED: &str = r#"{"port":"do not tell"}"#;
    const SECRET: &str = "do not tell";
    const LAPTOP: DeviceId = DeviceId([9; 32]);

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("unborder-test-{:x}", crate::id::random_u64()))
    }

    /// Settings with one connected computer, as the program has saved them.
    fn connected() -> (PathBuf, DeviceId) {
        let dir = temp_dir();
        let (mut config, identity) = Config::load(&dir, None).unwrap();
        let laptop = serde_json::json!({ "name": "Laptop", "address": null });
        let laptop = serde_json::from_value(laptop).unwrap();
        config.paired.insert(LAPTOP, laptop);
        config.save();
        (dir, identity.id)
    }

    #[test]
    fn no_device_is_called_like_another_one() {
        let (dir, _) = connected();
        let mut config = Config::load(&dir, None).unwrap().0;
        config.name = "Desk".into();
        let new = DeviceId([7; 32]);
        assert_eq!(config.name_for(LAPTOP, "Laptop"), "Laptop", "its own");
        assert_eq!(config.name_for(new, "Tablet"), "Tablet");
        assert_eq!(config.name_for(new, "lap\u{200B}TOP "), "lapTOP (2)");
        assert_eq!(config.name_for(new, "desk"), "desk (2)", "like this one");
        config.paired.get_mut(&LAPTOP).unwrap().name = "Desk (2)".into();
        assert_eq!(config.name_for(new, "Desk"), "Desk (3)");
        fs::remove_dir_all(dir).unwrap();
    }

    /// As a virus scanner or a backup program may do for a moment.
    fn keep_to_itself(file: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        let mut options = fs::OpenOptions::new();
        options.read(true).share_mode(0).open(file).unwrap()
    }

    /// Changes the key to one that nobody can open, and returns what is in the file then.
    fn spoil_key(file: &Path) -> Vec<u8> {
        let mut json: serde_json::Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        json["key"] = "0123456789abcdef".into();
        let bytes = serde_json::to_vec(&json).unwrap();
        fs::write(file, &bytes).unwrap();
        bytes
    }

    /// Loads the settings, and gives the lines for the log, too.
    fn load(dir: &Path) -> (Result<(Config, Identity)>, Vec<String>) {
        let lines = RefCell::new(vec![]);
        let log = |line: &str| lines.borrow_mut().push(line.to_string());
        let loaded = Config::load_with(dir, None, log);
        (loaded, lines.take())
    }

    /// The user sees which file is the problem, and the log says the same and nothing else.
    fn assert_refused(dir: &Path, file: &str) {
        let (Err(error), lines) = load(dir) else {
            panic!("the settings have been replaced");
        };
        let (message, file) = (format!("{error:#}"), dir.join(file).display().to_string());
        assert!(message.starts_with("reading the settings: "), "{message}");
        assert!(message.contains(&format!("{file}: ")), "{message}");
        assert!(!message.contains(SECRET), "{message}");
        assert_eq!(lines, [message]);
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
        assert_eq!(config.unapproved, ["Not yours"]);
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
        for damaged in ["{ not json", DAMAGED] {
            fs::write(dir.join("config.json"), damaged).unwrap();
            let (loaded, lines) = load(&dir);
            loaded.unwrap();
            let kept = fs::read_to_string(dir.join("config.damaged.json")).unwrap();
            assert_eq!(kept, damaged);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].starts_with("config is damaged ("), "{lines:?}");
            assert!(!lines[0].contains(SECRET), "{lines:?}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_that_cannot_be_read_are_not_replaced() {
        let (dir, _) = connected();
        let file = dir.join("config.json");
        let before = fs::read(&file).unwrap();

        let held = keep_to_itself(&file);
        let start = Instant::now();
        assert_refused(&dir, "config.json");
        let waited = start.elapsed();
        assert!(
            waited > Duration::from_millis(2500) && waited < Duration::from_secs(6),
            "{waited:?}"
        );
        drop(held);
        assert_eq!(fs::read(&file).unwrap(), before);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_that_can_be_read_a_moment_later_are_kept() {
        let (dir, me) = connected();
        let held = keep_to_itself(&dir.join("config.json"));
        let other = thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            drop(held);
        });
        let (config, identity) = Config::load(&dir, None).unwrap();
        other.join().unwrap();
        assert_eq!(identity.id, me);
        assert_eq!(config.paired[&LAPTOP].name, "Laptop");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_damaged_file_that_cannot_be_set_aside_is_not_replaced() {
        let dir = temp_dir();
        // A folder with something in it cannot be replaced by a file.
        fs::create_dir_all(dir.join("config.damaged.json").join("in the way")).unwrap();
        let file = dir.join("config.json");
        fs::write(&file, DAMAGED).unwrap();
        assert_refused(&dir, "config.damaged.json");
        assert_eq!(fs::read_to_string(&file).unwrap(), DAMAGED);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_file_is_kept_if_its_key_cannot_be_opened() {
        let (dir, me) = connected();
        let before = spoil_key(&dir.join("config.json"));
        let (loaded, lines) = load(&dir);
        let (config, identity) = loaded.unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("the key cannot be opened"));
        assert_ne!(identity.id, me);
        assert!(config.paired.is_empty());
        assert_eq!(fs::read(dir.join("config.damaged.json")).unwrap(), before);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_whose_key_cannot_be_opened_is_not_replaced_without_a_copy() {
        let (dir, _) = connected();
        let before = spoil_key(&dir.join("config.json"));
        fs::create_dir_all(dir.join("config.damaged.json").join("in the way")).unwrap();
        assert_refused(&dir, "config.damaged.json");
        assert_eq!(fs::read(dir.join("config.json")).unwrap(), before);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_first_start_sets_nothing_aside() {
        let dir = temp_dir();
        let starts = || {
            let (loaded, lines) = load(&dir);
            loaded.unwrap();
            assert!(!dir.join("config.damaged.json").exists());
            assert!(lines.is_empty(), "{lines:?}");
        };
        starts();
        // A file without a key is a first start, too.
        fs::write(dir.join("config.json"), br#"{"name":"Desktop"}"#).unwrap();
        starts();
        fs::remove_dir_all(dir).unwrap();
    }
}
