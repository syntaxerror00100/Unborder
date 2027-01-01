//! Adding devices while the background process has more rights than the user's other programs.
//! Those can send it the same commands as the window, and change its settings.

mod common;

use anyhow::Result;
use common::Device;
use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::Duration,
};
use unborder::{guard::Guard, id::DeviceId, ipc::Command};

/// Somebody at the screen, who can also be asked what has happened.
struct Person {
    approved: Mutex<BTreeSet<DeviceId>>,
    questions: Mutex<Vec<String>>,
    answers: Mutex<Receiver<bool>>,
    answer: Sender<bool>,
    withdrawn: Mutex<Vec<u64>>,
}

impl Person {
    fn who_has_approved(devices: BTreeSet<DeviceId>) -> Arc<Self> {
        let (answer, answers) = channel();
        Arc::new(Self {
            approved: Mutex::new(devices),
            questions: Mutex::default(),
            answers: Mutex::new(answers),
            answer,
            withdrawn: Mutex::default(),
        })
    }

    fn questions(&self) -> Vec<String> {
        self.questions.lock().unwrap().clone()
    }

    fn withdrawn(&self) -> Vec<u64> {
        self.withdrawn.lock().unwrap().clone()
    }
}

impl Guard for Person {
    fn approved(&self) -> Result<BTreeSet<DeviceId>> {
        Ok(self.approved.lock().unwrap().clone())
    }

    fn set_approved(&self, devices: &BTreeSet<DeviceId>) -> Result<()> {
        *self.approved.lock().unwrap() = devices.clone();
        Ok(())
    }

    fn ask(&self, _: u64, question: &str) -> bool {
        self.questions.lock().unwrap().push(question.into());
        self.answers.lock().unwrap().recv().unwrap()
    }

    fn withdraw(&self, id: u64) {
        self.withdrawn.lock().unwrap().push(id);
        let _ = self.answer.send(false);
    }
}

fn start(name: &str, person: &Arc<Person>) -> Device {
    Device::start_guarded(name, serde_json::json!({}), Some(person.clone()))
}

#[test]
fn the_window_alone_cannot_add_a_device() {
    let person = Person::who_has_approved([].into());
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
    assert_eq!(person.approved().unwrap(), [b.id()].into());
    assert!(person.withdrawn().is_empty());

    a.engine.command(Command::Unpair(b.id()));
    assert!(person.approved().unwrap().is_empty());
}

#[test]
fn a_refusal_ends_it_on_both_sides() {
    let person = Person::who_has_approved([].into());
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
    let person = Person::who_has_approved([].into());
    let (a, b) = (start("alpha", &person), Device::start("beta"));
    a.start_pairing(b.engine.port());
    a.code();
    a.answer(Command::ConfirmPairing);
    let id = a.until("question", |v| v.pairing.filter(|p| p.asking).map(|p| p.id));
    b.answer(Command::CancelPairing);
    a.until("end", |v| v.pairing.is_none().then_some(()));
    a.until("withdrawn", |_| (person.withdrawn() == [id]).then_some(()));
}

#[test]
fn devices_that_are_only_in_the_file_are_removed() {
    let (friend, intruder) = (DeviceId([9; 32]), DeviceId([66; 32]));
    // The first time after an update or on a new computer, nothing has been approved yet. Any
    // program can have written that file.
    for approved in [BTreeSet::new(), [friend].into()] {
        let person = Person::who_has_approved(approved.clone());
        let a = Device::start_paired_and_guarded("alpha", intruder, person.clone());
        assert!(a.engine.view().devices.is_empty());
        assert!(!person.approved().unwrap().contains(&intruder));
        assert!(person.questions().is_empty());
        let notice = a.engine.view().notice.unwrap();
        assert!(notice.contains("other"), "{notice}");
    }

    let person = Person::who_has_approved([friend].into());
    let a = Device::start_paired_and_guarded("alpha", friend, person.clone());
    assert_eq!(a.other().id, friend);
    assert_eq!(a.engine.view().notice, None);
    assert_eq!(person.approved().unwrap(), [friend].into());
}

#[test]
fn a_device_that_was_removed_with_normal_rights_is_not_approved_any_more() {
    let (friend, removed) = (DeviceId([9; 32]), DeviceId([66; 32]));
    let person = Person::who_has_approved([friend, removed].into());
    let a = Device::start_paired_and_guarded("alpha", friend, person.clone());
    assert_eq!(person.approved().unwrap(), [friend].into());
    assert_eq!(a.engine.view().notice, None, "nothing is wrong");

    // So it is of no use to put it back into the file.
    let a = Device::start_paired_and_guarded("alpha", removed, person);
    assert!(a.engine.view().devices.is_empty());
}
