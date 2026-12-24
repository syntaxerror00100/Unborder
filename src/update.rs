//! Finds out whether there is a newer version of Unborder.
//!
//! Nothing else uses the internet. The window does this, and not the background process, because
//! that one may run as administrator and is better off without it.

use crate::platform;
use std::fmt;

/// Leads to the page of the latest release. Test versions do not count.
const LATEST: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/latest");

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 3]);

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let parts: Option<Vec<u32>> = text.split('.').map(|part| part.parse().ok()).collect();
        Some(Self(parts?.try_into().ok()?))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(f, "{major}.{minor}.{patch}")
    }
}

/// The latest version, if it is newer than this one. Waits for the answer. Without an internet
/// connection there is none, which is nothing to bother anybody with.
pub fn find() -> Option<Version> {
    let page = platform::web::redirect(LATEST).ok()?;
    newer_than(env!("CARGO_PKG_VERSION"), &page)
}

/// Shows what is new there, with the installer below.
pub fn show_page() {
    platform::open_page(LATEST);
}

/// The address of a release ends with its version, such as `/releases/tag/v0.3.0`.
fn newer_than(current: &str, page: &str) -> Option<Version> {
    let (_, tag) = page.rsplit_once('/')?;
    let latest = Version::parse(tag.strip_prefix('v')?)?;
    (latest > Version::parse(current)?).then_some(latest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_versions_are_worth_telling() {
        let find = |tag: &str| {
            let page = format!("https://github.com/somebody/Unborder/releases/tag/{tag}");
            newer_than("0.9.1", &page).map(|version| version.to_string())
        };
        assert_eq!(find("v0.9.2").as_deref(), Some("0.9.2"));
        assert_eq!(find("v0.10.0").as_deref(), Some("0.10.0"));
        assert_eq!(find("v1.0.0").as_deref(), Some("1.0.0"));
        assert_eq!(find("v0.9.1"), None, "the same");
        assert_eq!(find("v0.8.7"), None, "this one is not released yet");
    }

    #[test]
    fn anything_unexpected_is_ignored() {
        for page in [
            "",
            "https://github.com/somebody/Unborder/releases",
            "https://github.com/somebody/Unborder/releases/tag/v2",
            "https://github.com/somebody/Unborder/releases/tag/v9.0.0-beta",
            "https://github.com/somebody/Unborder/releases/tag/v9.0.0.0",
            "https://github.com/somebody/Unborder/releases/tag/v9.0.99999999999",
            "https://github.com/login",
        ] {
            assert_eq!(newer_than("0.3.0", page), None, "{page}");
        }
    }

    #[test]
    fn this_version_can_be_compared() {
        assert!(Version::parse(env!("CARGO_PKG_VERSION")).is_some());
    }

    #[test]
    #[ignore = "asks GitHub"]
    fn the_latest_release_can_be_found() {
        let page = platform::web::redirect(LATEST).unwrap();
        assert!(newer_than("0.0.0", &page).is_some(), "{page}");
    }
}
