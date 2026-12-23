//! Pairing: pick a nearby device, compare six digits on both screens, confirm on both.
//!
//! The digits are derived from the encrypted connection itself (see `secure`), so they
//! only match when nobody sits in between. After that the devices recognise each other by
//! their keys and never ask again.

use super::Engine;
use crate::{
    config::Paired,
    discovery,
    id::{DeviceId, clean_name},
    ipc::PairingView,
    log,
    log::now_ms,
    proto::{PairMsg, Purpose, Reply},
    secure::{Link, commitment, new_nonce, pairing_code},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(60);
const BROKEN: &str = "The connection was lost.";

pub struct Pairing {
    pub view: PairingView,
    /// Where the user's answer goes, once there is a code to answer about.
    answers: Option<mpsc::Sender<Event>>,
}

/// After a request from another device that led to nothing, further ones are refused for a
/// while, and longer each time. Otherwise a stranger could make the window pop up forever.
#[derive(Default)]
pub struct Patience {
    failures: u32,
    refuse_until: Option<Instant>,
}

impl Patience {
    fn is_over(&self) -> bool {
        self.refuse_until.is_some_and(|t| Instant::now() < t)
    }

    fn lose(&mut self) {
        let wait = Duration::from_secs(5 << self.failures.min(6));
        self.refuse_until = Some(Instant::now() + wait);
        self.failures += 1;
    }
}

enum Event {
    Here(bool),
    There(PairMsg),
}

impl Engine {
    pub(super) fn pair_with_nearby(self: &Arc<Self>, id: DeviceId) {
        let found = {
            let nearby = self.nearby.lock().unwrap();
            nearby.get(&id).map(|n| (n.address, n.beacon.name.clone()))
        };
        if let Some((address, name)) = found {
            self.start_pairing(address, Some(id), name);
        }
    }

    pub(super) fn pair_with_address(self: &Arc<Self>, text: &str) {
        let text = text.trim();
        match parse_address(text) {
            Some(address) => self.start_pairing(address, None, text.to_owned()),
            None => self.notice(format!("“{text}” is not an IP address.")),
        }
    }

    pub(super) fn answer_pairing(&self, accept: bool) {
        let mut pairing = self.pairing.lock().unwrap();
        match pairing.as_ref().map(|p| &p.answers) {
            Some(Some(answers)) => drop(answers.send(Event::Here(accept))),
            Some(None) if !accept => *pairing = None, // Still connecting.
            _ => {}
        }
    }

    fn start_pairing(self: &Arc<Self>, address: SocketAddr, id: Option<DeviceId>, name: String) {
        *self.patience.lock().unwrap() = Patience::default();
        if !self.begin_pairing(&name, false) {
            return;
        }
        self.spawn("pair", move |e| {
            let result = e.open(address, id, Purpose::Pair).map_err(|error| {
                log!("pairing: {error:#}");
                anyhow!("It could not be reached.")
            });
            let result = result.and_then(|(link, reply)| match reply {
                Reply::Welcome { name } => e.pair(link, &clean_name(&name), address, false),
                Reply::WrongVersion => bail!("It uses a different version of Unborder."),
                _ => bail!("It is not accepting new devices right now."),
            });
            e.end_pairing(result, &name);
        });
    }

    pub(super) fn accept_pairing(
        self: &Arc<Self>,
        mut link: Link,
        welcome: Reply,
        name: String,
        address: SocketAddr,
    ) -> Result<()> {
        let closed =
            !self.config().settings.discoverable || self.patience.lock().unwrap().is_over();
        if closed || !self.begin_pairing(&name, true) {
            return link.tx.send(&Reply::Refused);
        }
        let result = link
            .tx
            .send(&welcome)
            .and_then(|_| self.pair(link, &name, address, true));
        match result {
            Ok(true) => *self.patience.lock().unwrap() = Patience::default(),
            _ => self.patience.lock().unwrap().lose(),
        }
        self.end_pairing(result, &name);
        Ok(())
    }

    /// Only one pairing at a time, so nobody can flood the user with requests.
    fn begin_pairing(&self, name: &str, incoming: bool) -> bool {
        {
            let mut pairing = self.pairing.lock().unwrap();
            if pairing.is_some() {
                return false;
            }
            let view = PairingView {
                name: name.into(),
                code: None,
                incoming,
                confirmed: false,
            };
            *pairing = Some(Pairing {
                view,
                answers: None,
            });
        }
        self.refresh();
        true
    }

    fn end_pairing(&self, result: Result<bool>, name: &str) {
        let cancelled = self.pairing.lock().unwrap().take().is_none();
        if let Err(e) = result {
            log!("pairing with {name}: {e:#}");
            if !cancelled {
                self.notice(format!("{name} was not added. {e}"));
            }
        }
        self.refresh();
    }

    /// Returns whether the device was added. Declining here is not an error.
    fn pair(
        self: &Arc<Self>,
        mut link: Link,
        name: &str,
        address: SocketAddr,
        incoming: bool,
    ) -> Result<bool> {
        let code = agree_on_code(&mut link, incoming)?;
        let (answers, events) = mpsc::channel();
        {
            let mut pairing = self.pairing.lock().unwrap();
            let pairing = pairing.as_mut().context("cancelled")?;
            pairing.view.name = name.into();
            pairing.view.code = Some(code);
            pairing.answers = Some(answers.clone());
        }
        self.refresh();
        self.show_window();

        link.rx.set_timeout(Some(TIMEOUT))?;
        let (peer, mut tx, mut rx) = (link.peer, link.tx, link.rx);
        self.spawn("pair-answer", move |_| {
            while let Ok(message) = rx.recv() {
                if answers.send(Event::There(message)).is_err() {
                    return;
                }
            }
            let _ = answers.send(Event::There(PairMsg::Decline));
        });

        let deadline = Instant::now() + TIMEOUT;
        let (mut here, mut there) = (false, false);
        while !(here && there) {
            let left = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(left) {
                Ok(Event::Here(true)) => {
                    if !here {
                        here = true;
                        tx.send(&PairMsg::Accept).context(BROKEN)?;
                        if let Some(pairing) = self.pairing.lock().unwrap().as_mut() {
                            pairing.view.confirmed = true;
                        }
                        self.refresh();
                    }
                }
                Ok(Event::Here(false)) => {
                    let _ = tx.send(&PairMsg::Decline);
                    tx.close();
                    return Ok(false);
                }
                Ok(Event::There(PairMsg::Accept)) => there = true,
                Ok(Event::There(_)) => bail!("The other device did not confirm."),
                Err(_) => bail!("The code was not confirmed in time."),
            }
        }

        self.add_device(peer, name, address, !incoming);
        // Connecting before the other side has stored the pairing would be refused.
        let _ = tx.send(&PairMsg::Saved);
        while let Ok(Event::Here(_)) = events.recv_timeout(Duration::from_secs(3)) {}
        tx.close();
        self.redial.lock().unwrap().remove(&peer);
        self.redial_if_due(peer);
        Ok(true)
    }

    /// `decides` is true on the device that started the pairing: its arrangement wins.
    fn add_device(&self, id: DeviceId, name: &str, address: SocketAddr, decides: bool) {
        let layout = {
            let mut config = self.config();
            config.paired.insert(
                id,
                Paired {
                    name: name.into(),
                    address: Some(address),
                    show: None,
                    show_offered: false,
                },
            );
            config.layout.add(self.identity.id, id);
            if decides {
                config.layout.rev = now_ms();
            }
            config.save();
            config.layout.clone()
        };
        log!("{id:?} paired");
        self.router.lock().unwrap().set_layout(layout);
        self.refresh();
    }
}

/// Runs the exchange described in `secure::commitment`.
fn agree_on_code(link: &mut Link, incoming: bool) -> Result<String> {
    let mine = new_nonce();
    if incoming {
        let PairMsg::Commit(commit) = link.rx.recv().context(BROKEN)? else {
            bail!(BROKEN)
        };
        link.tx.send(&PairMsg::Nonce(mine)).context(BROKEN)?;
        let PairMsg::Reveal(theirs) = link.rx.recv().context(BROKEN)? else {
            bail!(BROKEN)
        };
        ensure!(
            commitment(&theirs) == commit,
            "The connection was tampered with."
        );
        Ok(pairing_code(&link.fingerprint, &theirs, &mine))
    } else {
        link.tx
            .send(&PairMsg::Commit(commitment(&mine)))
            .context(BROKEN)?;
        let PairMsg::Nonce(theirs) = link.rx.recv().context(BROKEN)? else {
            bail!(BROKEN)
        };
        link.tx.send(&PairMsg::Reveal(mine)).context(BROKEN)?;
        Ok(pairing_code(&link.fingerprint, &mine, &theirs))
    }
}

/// Accepts "192.168.1.20" and "192.168.1.20:47630".
fn parse_address(text: &str) -> Option<SocketAddr> {
    let without_port = || {
        text.parse::<IpAddr>()
            .ok()
            .map(|ip| (ip, discovery::PORT).into())
    };
    text.parse().ok().or_else(without_port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert_eq!(parse_address("10.0.0.5").unwrap().port(), discovery::PORT);
        assert_eq!(parse_address("10.0.0.5:99").unwrap().port(), 99);
        assert_eq!(parse_address("my-laptop"), None);
    }
}
