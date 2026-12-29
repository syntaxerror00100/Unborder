//! Adding devices while the background process has more rights than the user's other programs.
//! Those can send it the same commands as the window, and change its settings.

mod common;

use anyhow::Result;
use common::Device;
use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::Duration,
};
use unborder::{guard::Guard, id::DeviceId, ipc::Command};

/// Somebody at the screen, who can also be asked what has happened.
struct Person {
    approved: Mutex<Option<BTreeSet<DeviceId>>>,
    questions: Mutex<Vec<String>>,
    answers: Mutex<Receiver<bool>>,
    answer: Sender<bool>,
    was_withdrawn: AtomicBool,
}

impl Person {
    fn who_has_approved(devices: Option<BTreeSet<DeviceId>>) -> Arc<Self> {
        let (answer, answers) = channel();
        Arc::new(Self {
            approved: Mutex::new(devices),
            questions: Mutex::default(),
            answers: Mutex::new(answers),
            answer,
            was_withdrawn: false.into(),
        })
    }

    fn questions(&self) -> Vec<String> {
        self.questions.lock().unwrap().clone()
    }
}

impl Guard for Person {
    fn approved(&self) -> Result<Option<BTreeSet<DeviceId>>> {
        Ok(self.approved.lock().unwrap().clone())
    }

    fn set_approved(&self, devices: &BTreeSet<DeviceId>) -> Result<()> {
        *self.approved.lock().unwrap() = Some(devices.clone());
        Ok(())
    }

    fn ask(&self, question: &str) -> bool {
        self.questions.lock().unwrap().push(question.into());
        self.answers.lock().unwrap().recv().unwrap()
    }

    fn withdraw(&self) {
        self.was_withdrawn.store(true, SeqCst);
        let _ = self.answer.send(false);
    }
}

fn start(name: &str, person: &Arc<Person>) -> Device {
    Device::start_guarded(name, serde_json::json!({}), Some(person.clone()))
}

#[test]
fn the_window_alone_cannot_add_a_device() {
    let person = Person::who_has_approved(None);
    let (a, b) = (start("alpha", &person), Device::start("beta"));
    a.start_pairing(b.engine.port());
    let code = a.code();
    b.answer(Command::ConfirmPairing);
    for _ in 0..3 {
        a.answer(Command::ConfirmPairing);
    }
    a.until("question", |v| v.pairing?.asking.then_some(()));
    thread::sleep(Duration::from_millis(300));
    assert!(!a.engine.view().pairing.unwrap().confirmed);
    assert!(a.engine.view().devices.is_empty());

    let questions = person.questions();
    assert_eq!(questions.len(), 1, "one is enough: {questions:?}");
    let number = format!("{} {}", &code[..3], &code[3..]);
    assert!(questions[0].contains(&number), "{questions:?}");
    assert!(questions[0].contains("beta"), "{questions:?}");

    person.answer.send(true).unwrap();
    a.wait_online(true);
    assert_eq!(person.approved().unwrap(), Some([b.id()].into()));
    assert!(!person.was_withdrawn.load(SeqCst));

    a.engine.command(Command::Unpair(b.id()));
    assert_eq!(person.approved().unwrap(), Some([].into()));
}

#[test]
fn a_refusal_ends_it_on_both_sides() {
    let person = Person::who_has_approved(None);
    let (a, b) = (start("alpha", &person), Device::start("beta"));
    a.start_pairing(b.engine.port());
    a.code();
    b.answer(Command::ConfirmPairing);
    person.answer.send(false).unwrap();
    a.answer(Command::ConfirmPairing);
    a.until("end", |v| v.pairing.is_none().then_some(()));
    b.until("end", |v| v.pairing.is_none().then_some(()));
    assert_eq!(person.questions().len(), 1);
    assert!(a.engine.view().devices.is_empty() && b.engine.view().devices.is_empty());
}

#[test]
fn the_question_goes_away_with_the_request() {
    let person = Person::who_has_approved(None);
    let (a, b) = (start("alpha", &person), Device::start("beta"));
    a.start_pairing(b.engine.port());
    a.code();
    a.answer(Command::ConfirmPairing);
    a.until("question", |v| v.pairing?.asking.then_some(()));
    b.answer(Command::CancelPairing);
    a.until("end", |v| v.pairing.is_none().then_some(()));
    a.until("withdrawn", |_| {
        person.was_withdrawn.load(SeqCst).then_some(())
    });
}

#[test]
fn devices_from_before_are_kept_once() {
    let (friend, intruder) = (DeviceId([9; 32]), DeviceId([66; 32]));
    let with = |id: DeviceId| {
        serde_json::json!({
            "paired": { id.to_string(): { "name": "other", "address": null } }
        })
    };
    // The first time after an update, there is only the settings file.
    let person = Person::who_has_approved(None);
    let a = Device::start_guarded("alpha", with(friend), Some(person.clone()));
    // Without a key of its own in the file, this counts as a copy from another computer.
    assert!(a.engine.view().devices.is_empty());
    assert_eq!(person.approved().unwrap(), Some([].into()));

    let person = Person::who_has_approved(None);
    let a = Device::start_paired_and_guarded("alpha", friend, person.clone());
    assert_eq!(a.other().id, friend);
    assert_eq!(person.approved().unwrap(), Some([friend].into()));
    assert_eq!(a.engine.view().notice, None);

    // From then on, what is in there does not count.
    let a = Device::start_paired_and_guarded("alpha", intruder, person.clone());
    assert!(a.engine.view().devices.is_empty());
    assert_eq!(person.approved().unwrap(), Some([friend].into()));
    let notice = a.engine.view().notice.unwrap();
    assert!(notice.contains("other"), "{notice}");
}
