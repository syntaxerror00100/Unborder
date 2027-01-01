//! Pairing: pick a nearby device, compare six digits on both screens, confirm on both.
//!
//! The digits are derived from the encrypted connection itself (see `secure`), so they
//! only match when nobody sits in between. After that the devices recognise each other by
//! their keys and never ask again.

use super::{Engine, Greeting};
use crate::{
    config::Paired,
    discovery,
    id::{DeviceId, clean_name, random_u64},
    ipc::PairingView,
    log,
    proto::{Checked, PairMsg, Purpose, Reply},
    secure::{Link, commitment, new_nonce, pairing_code},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(60);
/// For the messages that lead to the code. No person is involved in those.
const EXCHANGE: Duration = Duration::from_secs(5);
const BROKEN: &str = "The connection was lost.";
const BUSY: &str = "It is not accepting new devices right now.";

struct Pairing {
    view: PairingView,
    /// Where the user's answer goes, once there is a code to answer about.
    answers: Option<mpsc::Sender<Event>>,
}

/// The pairing that is going on. There is only one at a time, so nobody can flood the user with
/// requests. Everything that happens to it names it by its id: when it has ended, the next one may
/// be with a stranger.
#[derive(Default)]
pub struct Pairings {
    current: Option<Pairing>,
    /// In here, so that nothing can happen between the end of one and a decision about the next.
    patience: Patience,
}

impl Pairings {
    pub fn view(&self) -> Option<PairingView> {
        self.current.as_ref().map(|p| p.view.clone())
    }

    /// Whether another device may ask now.
    fn is_open(&self) -> bool {
        self.current.is_none() && !self.patience.is_over()
    }

    /// Returns the id of the new one.
    fn begin(&mut self, name: &str, incoming: bool) -> Option<u64> {
        if incoming {
            if !self.is_open() {
                return None;
            }
        } else {
            // The user has not seen a request without a code, so it must not be in their way.
            let is_unseen = |p: &Pairing| p.view.incoming && p.view.code.is_none();
            if !self.current.as_ref().is_none_or(is_unseen) {
                return None;
            }
            self.patience = Patience::default();
        }
        let id = random_u64();
        self.current = Some(Pairing {
            view: PairingView {
                id,
                name: name.into(),
                code: None,
                incoming,
                asking: false,
                confirmed: false,
            },
            answers: None,
        });
        Some(id)
    }

    fn get(&mut self, id: u64) -> Option<&mut Pairing> {
        self.current.as_mut().filter(|p| p.view.id == id)
    }

    fn answer(&mut self, id: u64, accept: bool) {
        let Some(pairing) = self.get(id) else { return };
        if let Some(answers) = &pairing.answers {
            drop(answers.send(Event::Here(accept)));
        } else if !accept && !pairing.view.incoming {
            self.current = None; // Still connecting.
        }
    }

    /// What the user still has to be asked outside the window. Only once, however often the button
    /// is clicked.
    fn ask(&mut self, id: u64) -> Option<String> {
        let view = &mut self.get(id)?.view;
        let code = view.code.as_ref().filter(|_| !view.asking)?;
        let (first, second) = code.split_at(code.len() / 2);
        view.asking = true;
        Some(format!(
            "Do both screens show this number?\n\n{first} {second}\n\nIf you click OK, “{}” can \
             control this computer, and also programs that run as administrator.",
            view.name
        ))
    }

    /// Returns what the user has seen of it last, unless they have cancelled it.
    fn end(&mut self, id: u64, incoming: bool, was_added: bool) -> Option<PairingView> {
        let ended = self.current.take_if(|p| p.view.id == id).map(|p| p.view);
        let had_code = ended.as_ref().is_some_and(|view| view.code.is_some());
        if was_added {
            self.patience = Patience::default();
        } else if incoming || had_code {
            // The same goes for one that was started here. Somebody could cut the connection and
            // ask under the same name, right when the user is about to confirm.
            self.patience.lose();
        }
        ended.filter(|_| had_code || !incoming)
    }
}

/// After a pairing that led to nothing, requests from other devices are refused for a while, and
/// longer each time. Otherwise a stranger could make the window pop up forever, or try until the
/// codes happen to match.
#[derive(Default)]
struct Patience {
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
            nearby
                .get(&id)
                .map(|n| (n.address(), n.beacon.name.clone()))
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

    /// The button in the window was clicked, or another program of the user pretends that.
    pub(super) fn confirm_pairing(self: &Arc<Self>, id: u64) {
        let Some(guard) = self.guard.clone() else {
            return self.answer_pairing(id, true);
        };
        let question = self.pairing.lock().unwrap().ask(id);
        if let Some(question) = question {
            self.refresh();
            self.spawn("ask", move |e| {
                let answer = guard.ask(id, &question);
                e.answer_pairing(id, answer);
            });
        }
    }

    /// Remembers what the user has decided about a device, where other programs cannot. The
    /// settings are locked meanwhile, so that no two of these get in each other's way.
    pub(super) fn approve(&self, id: DeviceId, is_approved: bool) -> Result<()> {
        let Some(guard) = &self.guard else {
            return Ok(());
        };
        let mut devices = guard.approved()?;
        if is_approved {
            devices.insert(id);
        } else {
            devices.remove(&id);
        }
        guard.set_approved(&devices)
    }

    pub(super) fn answer_pairing(&self, id: u64, accept: bool) {
        self.pairing.lock().unwrap().answer(id, accept);
        self.refresh();
    }

    /// For when the window is closed.
    pub(super) fn cancel_pairing(&self) {
        let shown = self.pairing.lock().unwrap().view();
        if let Some(view) = shown {
            self.answer_pairing(view.id, false);
        }
    }

    fn start_pairing(self: &Arc<Self>, address: SocketAddr, to: Option<DeviceId>, name: String) {
        let Some(id) = self.pairing.lock().unwrap().begin(&name, false) else {
            return;
        };
        self.refresh();
        self.spawn("pair", move |e| {
            // It was either chosen from those that are announced, or the address was typed in.
            let result = e
                .open(address, to.is_some(), to, Purpose::Pair)
                .map_err(|error| {
                    log!("pairing: {error:#}");
                    anyhow!("It could not be reached.")
                });
            let result = result.and_then(|(mut link, reply, checked)| match reply {
                Reply::Welcome { name } => {
                    let is_wanted = e.pairing.lock().unwrap().get(id).is_some();
                    ensure!(is_wanted, "cancelled"); // Do not bother anybody over there.
                    let code = ask_for_code(&mut link)?;
                    // What is announced can be wrong, and what was typed in is up to the user.
                    let is_certain = checked == Some(Checked(true)) || to.is_none();
                    if checked == Some(Checked(false)) {
                        let mut behind_router = e.behind_router.lock().unwrap();
                        behind_router.insert(link.peer, address);
                    }
                    let address = is_certain.then_some(address);
                    e.pair(id, link, code, &clean_name(&name), address, false)
                }
                Reply::WrongVersion => bail!("It uses a different version of Unborder."),
                _ => bail!(BUSY),
            });
            e.end_pairing(id, false, result, &name);
        });
    }

    pub(super) fn accept_pairing(
        self: &Arc<Self>,
        mut link: Link,
        welcome: (Reply, Checked),
        name: String,
        address: Option<SocketAddr>,
        greeting: Greeting,
    ) -> Result<()> {
        let is_open = self.config().settings.discoverable && self.pairing.lock().unwrap().is_open();
        if !is_open {
            return link.tx.send(&Reply::Refused);
        }
        link.tx.send(&welcome)?;
        // Whoever stops here has learned nothing, and is not in the way of anybody else. From the
        // next message on, they know what the code will be, so it counts as an attempt.
        let PairMsg::Commit(commit) = link.rx.recv().context(BROKEN)? else {
            bail!(BROKEN)
        };
        let Some(id) = self.pairing.lock().unwrap().begin(&name, true) else {
            return link.tx.send(&PairMsg::Decline);
        };
        drop(greeting);
        let result = answer_for_code(&mut link, commit)
            .and_then(|code| self.pair(id, link, code, &name, address, true));
        self.end_pairing(id, true, result, &name);
        Ok(())
    }

    fn end_pairing(&self, id: u64, incoming: bool, result: Result<bool>, name: &str) {
        let was_added = matches!(result, Ok(true));
        let ended = self.pairing.lock().unwrap().end(id, incoming, was_added);
        if let Some(guard) = &self.guard
            && ended.as_ref().is_some_and(|p| p.asking && !p.confirmed)
        {
            guard.withdraw(id);
        }
        if let Err(e) = result {
            log!("pairing with {name}: {e:#}");
            if ended.is_some() {
                self.notice(format!("{name} was not added. {e}"));
            }
        }
        self.refresh();
    }

    /// Shows the code and waits for both answers. Returns whether the device was added. Declining
    /// here is not an error.
    fn pair(
        self: &Arc<Self>,
        id: u64,
        mut link: Link,
        code: String,
        name: &str,
        address: Option<SocketAddr>,
        incoming: bool,
    ) -> Result<bool> {
        let name = &self.config().name_for(link.peer, name);
        let (answers, events) = mpsc::channel();
        {
            let mut pairing = self.pairing.lock().unwrap();
            let pairing = pairing.get(id).context("cancelled")?;
            pairing.view.name = name.into();
            pairing.view.code = Some(code);
            pairing.answers = Some(answers.clone());
        }
        self.refresh();
        self.show_request();

        link.rx.set_deadline(Instant::now() + TIMEOUT + EXCHANGE);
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
                        if let Some(pairing) = self.pairing.lock().unwrap().get(id) {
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

        self.add_device(peer, name, address, !incoming)?;
        // Connecting before the other side has stored the pairing would be refused.
        let _ = tx.send(&PairMsg::Saved);
        while let Ok(Event::Here(_)) = events.recv_timeout(Duration::from_secs(3)) {}
        tx.close();
        self.redial.lock().unwrap().remove(&peer);
        self.redial_if_due(peer);
        Ok(true)
    }

    /// `decides` is true on the device that started the pairing: its arrangement wins.
    fn add_device(
        &self,
        id: DeviceId,
        name: &str,
        address: Option<SocketAddr>,
        decides: bool,
    ) -> Result<()> {
        let layout = {
            let mut config = self.config();
            self.approve(id, true).context("It could not be stored.")?;
            config.paired.insert(
                id,
                Paired {
                    name: name.into(),
                    address,
                    show: None,
                    show_offered: false,
                },
            );
            config.layout.add(self.identity.id, id);
            if decides {
                config.layout.touch();
            }
            config.save();
            config.layout.clone()
        };
        log!("{id:?} paired");
        self.router.lock().unwrap().set_layout(layout);
        self.refresh();
        Ok(())
    }
}

/// Runs the exchange described in `secure::commitment`, on the device that started this.
fn ask_for_code(link: &mut Link) -> Result<String> {
    let mine = new_nonce();
    link.rx.set_deadline(Instant::now() + EXCHANGE);
    link.tx
        .send(&PairMsg::Commit(commitment(&mine)))
        .context(BROKEN)?;
    let theirs = match link.rx.recv().context(BROKEN)? {
        PairMsg::Nonce(theirs) => theirs,
        PairMsg::Decline => bail!(BUSY), // Somebody else was faster.
        _ => bail!(BROKEN),
    };
    link.tx.send(&PairMsg::Reveal(mine)).context(BROKEN)?;
    Ok(pairing_code(&link.fingerprint, &mine, &theirs))
}

/// The same on the other device, after the first message.
fn answer_for_code(link: &mut Link, commit: [u8; 32]) -> Result<String> {
    let mine = new_nonce();
    link.rx.set_deadline(Instant::now() + EXCHANGE);
    link.tx.send(&PairMsg::Nonce(mine)).context(BROKEN)?;
    let PairMsg::Reveal(theirs) = link.rx.recv().context(BROKEN)? else {
        bail!(BROKEN)
    };
    ensure!(
        commitment(&theirs) == commit,
        "The connection was tampered with."
    );
    Ok(pairing_code(&link.fingerprint, &theirs, &mine))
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

    /// Whether the user's answer has arrived there.
    fn show(pairings: &mut Pairings, id: u64) -> mpsc::Receiver<Event> {
        let (answers, events) = mpsc::channel();
        let pairing = pairings.get(id).unwrap();
        pairing.view.code = Some("123456".into());
        pairing.answers = Some(answers);
        events
    }

    #[test]
    fn an_answer_is_never_taken_for_another_request() {
        let mut pairings = Pairings::default();
        let first = pairings.begin("laptop", false).unwrap();
        drop(show(&mut pairings, first));
        assert!(pairings.end(first, false, false).is_some());
        // Whoever has cut the connection cannot take its place at once,
        assert!(!pairings.is_open());
        assert_eq!(pairings.begin("laptop", true), None);
        // and if they come later, the answer to the first one is not theirs.
        pairings.patience = Patience::default();
        let second = pairings.begin("laptop", true).unwrap();
        let events = show(&mut pairings, second);
        pairings.answer(first, true);
        assert!(events.try_recv().is_err());
        pairings.answer(second, true);
        assert!(matches!(events.try_recv(), Ok(Event::Here(true))));
    }

    #[test]
    fn a_pairing_that_was_cancelled_does_not_end_the_next_one() {
        let mut pairings = Pairings::default();
        let first = pairings.begin("laptop", false).unwrap();
        pairings.answer(first, false);
        let second = pairings.begin("desk", false).unwrap();
        assert_eq!(pairings.end(first, false, false), None);
        assert!(pairings.get(second).is_some());
        assert!(pairings.end(second, false, false).is_some());
        assert!(pairings.is_open(), "nobody has seen a code");
    }

    #[test]
    fn a_request_without_a_code_is_not_in_the_way() {
        let mut pairings = Pairings::default();
        let stranger = pairings.begin("stranger", true).unwrap();
        assert_eq!(pairings.begin("another", true), None);
        pairings.answer(stranger, false);
        assert!(pairings.get(stranger).is_some(), "the user has not seen it");
        let own = pairings.begin("laptop", false).unwrap();
        assert_eq!(pairings.end(stranger, true, false), None);
        assert!(pairings.get(own).is_some());
        assert!(
            pairings.patience.is_over(),
            "it was an attempt all the same"
        );
        drop(show(&mut pairings, own));
        assert_eq!(pairings.begin("desk", false), None, "one at a time");
    }
}
