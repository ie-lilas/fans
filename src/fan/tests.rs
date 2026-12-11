use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use super::*;
use crate::smc::Error;

#[derive(Default)]
pub(crate) struct SimulatedSmc {
    values: RefCell<HashMap<Key, Value>>,
    writes: RefCell<Vec<Key>>,
    reject: Cell<Option<Key>>,
}

fn value(key: Key, kind: Key, bytes: &[u8]) -> Value {
    let mut data = [0u8; 32];
    data[..bytes.len()].copy_from_slice(bytes);
    Value {
        key,
        kind,
        size: bytes.len(),
        data,
    }
}

impl SimulatedSmc {
    fn insert(&self, value: Value) {
        self.values.borrow_mut().insert(value.key, value);
    }

    fn set_byte(&self, key: Key, number: u8) {
        self.insert(value(key, *b"ui8 ", &[number]));
    }

    fn set_rpm(&self, key: Key, number: f32) {
        self.insert(value(key, *b"flt ", &number.to_le_bytes()));
    }

    pub(crate) fn two_fans() -> Self {
        let smc = Self::default();
        smc.set_byte(*b"FNum", 2);
        for id in 0..2 {
            smc.set_rpm(fan_key(id, *b"Ac"), 1678.5);
            smc.set_rpm(fan_key(id, *b"Tg"), 0.0);
            smc.set_rpm(fan_key(id, *b"Mn"), 1300.0);
            smc.set_rpm(fan_key(id, *b"Mx"), 5600.0);
        }
        smc.set_byte(*b"F0md", 0);
        smc.set_byte(*b"F1Md", 0);
        smc
    }
}

impl Bus for SimulatedSmc {
    fn read(&self, key: Key) -> Result<Value> {
        self.values.borrow().get(&key).copied().ok_or(Error::Smc {
            key,
            command: 9,
            code: 0x84,
        })
    }

    fn write(&self, value: Value) -> Result<()> {
        let key = value.key;
        self.writes.borrow_mut().push(key);
        if self.reject.get() == Some(key) {
            return Err(Error::Smc {
                key,
                command: 6,
                code: 0x86,
            });
        }
        if matches!(&key[2..], b"md" | b"Md") && byte(self.read(key)?)? == 3 {
            return Err(Error::Smc {
                key,
                command: 6,
                code: 0x82,
            });
        }
        self.insert(value);
        if key == TEST && byte(value)? == 1 {
            for key in [*b"F0md", *b"F1Md"] {
                if self.optional(key)?.map(byte).transpose()? == Some(3) {
                    self.set_byte(key, 0);
                }
            }
        }
        Ok(())
    }
}

impl<B: Bus> Session<'_, B> {
    pub(super) fn start_for_test(
        &mut self,
        all: &[Fan],
        selected: &[Fan],
        target: u16,
        stopped: impl Fn() -> bool,
    ) -> Result<bool> {
        let targets = self.prepare(selected, Speed::Rpm(target))?;
        self.apply(all, targets, stopped)
    }
}

#[test]
fn status_reads_both_key_spellings_and_reports_parked_fans() {
    let smc = SimulatedSmc::two_fans();
    smc.set_byte(*b"F1Md", 3);
    smc.set_rpm(*b"F1Ac", 0.0);
    let fans = discover(&smc).unwrap();
    let mut output = Vec::new();
    status(&smc, &fans, &mut output).unwrap();
    let output = String::from_utf8(output).unwrap();
    let mut lines = output.lines().skip(1);
    assert!(lines.next().unwrap().contains("1678.5"));
    assert!(lines.next().unwrap().ends_with("system"));
    assert!(smc.writes.borrow().is_empty());
}

#[test]
fn fanless_status_succeeds_and_selection_fails() {
    let smc = SimulatedSmc::default();
    smc.set_byte(*b"FNum", 0);
    let fans = discover(&smc).unwrap();
    let mut output = Vec::new();
    status(&smc, &fans, &mut output).unwrap();
    assert_eq!(output, b"AppleSMC reports no fans\n");
    assert!(select(&fans, Some(0)).is_err());
}

#[test]
fn all_speed_is_rejected_before_writes_if_one_fan_cannot_reach_it() {
    let smc = SimulatedSmc::two_fans();
    smc.set_rpm(*b"F1Mx", 4500.0);
    let fans = discover(&smc).unwrap();
    let mut session = Session::new(&smc);
    assert!(
        session
            .start_for_test(&fans, &fans, 5000, || false)
            .is_err()
    );
    session.finish().unwrap();
    assert!(smc.writes.borrow().is_empty());
}

#[test]
fn a_single_fan_is_held_and_restored_without_touching_the_other() {
    let smc = SimulatedSmc::two_fans();
    let fans = discover(&smc).unwrap();
    let mut session = Session::new(&smc);
    assert!(
        session
            .start_for_test(&fans, select(&fans, Some(1)).unwrap(), 3100, || false)
            .unwrap()
    );
    session.verify().unwrap();
    assert_eq!(byte(smc.read(*b"F1Md").unwrap()).unwrap(), 1);
    assert_eq!(rpm(smc.read(*b"F1Tg").unwrap()).unwrap(), 3100.0);
    session.finish().unwrap();
    assert_eq!(byte(smc.read(*b"F1Md").unwrap()).unwrap(), 0);
    assert_eq!(*smc.writes.borrow(), [*b"F1Md", *b"F1Tg", *b"F1Md"]);
}

#[test]
fn a_failed_target_write_rolls_back_all_changed_modes_and_ftst() {
    let smc = SimulatedSmc::two_fans();
    smc.set_byte(TEST, 0);
    smc.set_byte(*b"F0md", 3);
    smc.set_byte(*b"F1Md", 3);
    smc.reject.set(Some(*b"F1Tg"));
    let fans = discover(&smc).unwrap();
    let mut session = Session::new(&smc);
    let error = session
        .start_for_test(&fans, &fans, 3000, || false)
        .unwrap_err();
    assert!(error.to_string().contains("F1Tg"));
    assert_eq!(byte(smc.read(TEST).unwrap()).unwrap(), 1);
    assert_eq!(byte(smc.read(*b"F0md").unwrap()).unwrap(), 1);
    session.finish().unwrap();
    for key in [*b"F0md", *b"F1Md", TEST] {
        assert_eq!(byte(smc.read(key).unwrap()).unwrap(), 0);
    }
}

#[test]
fn cancel_during_unlock_clears_the_flag() {
    let smc = SimulatedSmc::two_fans();
    smc.set_byte(TEST, 0);
    smc.set_byte(*b"F0md", 3);
    let fans = discover(&smc).unwrap();
    {
        let mut session = Session::new(&smc);
        assert!(
            !session
                .start_for_test(&fans, &fans[..1], 3000, || {
                    smc.writes.borrow().contains(&TEST)
                })
                .unwrap()
        );
    }
    assert_eq!(byte(smc.read(TEST).unwrap()).unwrap(), 0);
    assert_eq!(*smc.writes.borrow(), [*b"F0md", TEST, TEST]);
}

#[test]
fn force_mask_preserves_other_fans_and_intel_rpm_round_trips() {
    let smc = SimulatedSmc::two_fans();
    smc.values.borrow_mut().remove(b"F0md");
    smc.values.borrow_mut().remove(b"F1Md");
    smc.insert(value(FORCE, *b"ui16", &[0, 2]));
    for (key, raw) in [(*b"F0Tg", 0u16), (*b"F0Mn", 5201), (*b"F0Mx", 22400)] {
        smc.insert(value(key, *b"fpe2", &raw.to_be_bytes()));
    }
    let fans = discover(&smc).unwrap();
    let mut session = Session::new(&smc);
    assert!(
        session
            .start_for_test(&fans, &fans[..1], 2500, || false)
            .unwrap()
    );
    assert_eq!(mask(smc.read(FORCE).unwrap()).unwrap(), 3);
    assert_eq!(
        &smc.read(*b"F0Tg").unwrap().data[..2],
        &10000u16.to_be_bytes()
    );
    session.finish().unwrap();
    assert_eq!(mask(smc.read(FORCE).unwrap()).unwrap(), 2);
}

#[test]
fn auto_all_clears_stale_ftst_and_leaves_macos_system_mode() {
    let smc = SimulatedSmc::two_fans();
    smc.set_byte(TEST, 1);
    smc.set_byte(*b"F0md", 1);
    smc.set_byte(*b"F1Md", 3);
    let fans = discover(&smc).unwrap();
    automatic(&smc, &fans, true).unwrap();
    assert_eq!(byte(smc.read(*b"F0md").unwrap()).unwrap(), 0);
    assert_eq!(byte(smc.read(*b"F1Md").unwrap()).unwrap(), 3);
    assert_eq!(*smc.writes.borrow(), [*b"F0md", TEST]);
}

#[test]
fn releasing_one_fan_preserves_the_other_until_the_last_release() {
    let smc = SimulatedSmc::two_fans();
    smc.set_byte(TEST, 0);
    smc.set_byte(*b"F0md", 3);
    smc.set_byte(*b"F1Md", 3);
    let fans = discover(&smc).unwrap();
    let mut session = Session::new(&smc);
    assert!(
        session
            .start_for_test(&fans, &fans, 3200, || false)
            .unwrap()
    );
    assert!(!session.release(&fans[..1], false).unwrap());
    assert_eq!(byte(smc.read(*b"F0md").unwrap()).unwrap(), 0);
    assert_eq!(byte(smc.read(*b"F1Md").unwrap()).unwrap(), 1);
    assert_eq!(byte(smc.read(TEST).unwrap()).unwrap(), 1);
    session.verify().unwrap();
    assert!(session.release(&fans[1..], false).unwrap());
    assert_eq!(byte(smc.read(*b"F1Md").unwrap()).unwrap(), 0);
    assert_eq!(byte(smc.read(TEST).unwrap()).unwrap(), 0);
}

#[test]
fn reapplying_an_override_recovers_a_fan_reclaimed_by_macos() {
    let smc = SimulatedSmc::two_fans();
    smc.set_byte(TEST, 0);
    let fans = discover(&smc).unwrap();
    let mut session = Session::new(&smc);
    assert!(
        session
            .start_for_test(&fans, &fans[..1], 3200, || false)
            .unwrap()
    );
    smc.set_byte(*b"F0md", 3);
    smc.set_rpm(*b"F0Tg", 0.0);
    assert!(session.verify().is_err());
    assert!(session.reapply(&fans, Speed::Rpm(3200), || false).unwrap());
    session.verify().unwrap();
    session.finish().unwrap();
    assert_eq!(byte(smc.read(TEST).unwrap()).unwrap(), 0);
}

#[test]
fn minimum_maximum_and_percentage_resolve_independently_for_each_fan() {
    let smc = SimulatedSmc::two_fans();
    smc.set_rpm(*b"F0Mx", 5777.0);
    smc.insert(value(*b"F1Mn", *b"fpe2", &6201u16.to_be_bytes()));
    smc.insert(value(*b"F1Mx", *b"fpe2", &18801u16.to_be_bytes()));
    smc.insert(value(*b"F1Tg", *b"fpe2", &[0, 0]));
    let fans = discover(&smc).unwrap();

    for (speed, expected) in [
        (Speed::Min, [1300.0, 1550.25]),
        (Speed::Max, [5777.0, 4700.25]),
        (Speed::Percent(60.0), [3466.2, 2820.25]),
    ] {
        let mut session = Session::new(&smc);
        let targets = session.prepare(&fans, speed).unwrap();
        assert!(session.apply(&fans, targets, || false).unwrap());
        session.verify().unwrap();
        assert_eq!(rpm(smc.read(*b"F0Tg").unwrap()).unwrap(), expected[0]);
        assert_eq!(rpm(smc.read(*b"F1Tg").unwrap()).unwrap(), expected[1]);
        session.finish().unwrap();
    }
}

#[test]
fn a_percentage_below_one_fans_minimum_changes_neither_fan() {
    let smc = SimulatedSmc::two_fans();
    smc.set_rpm(*b"F1Mn", 4500.0);
    let fans = discover(&smc).unwrap();
    let session = Session::new(&smc);
    assert!(session.prepare(&fans, Speed::Percent(60.0)).is_err());
    assert!(smc.writes.borrow().is_empty());
}

#[test]
fn a_replacement_keeps_the_unlock_and_releases_unselected_fans() {
    let smc = SimulatedSmc::two_fans();
    smc.set_byte(TEST, 0);
    smc.set_byte(*b"F0md", 3);
    smc.set_byte(*b"F1Md", 3);
    let fans = discover(&smc).unwrap();
    let mut session = Session::new(&smc);
    assert!(
        session
            .start_for_test(&fans, &fans, 3000, || false)
            .unwrap()
    );

    smc.writes.borrow_mut().clear();
    let targets = session.prepare(&fans[1..], Speed::Rpm(3500)).unwrap();
    assert!(matches!(
        session.replace(&fans, targets, || false).unwrap(),
        Replacement::Applied
    ));
    assert_eq!(byte(smc.read(TEST).unwrap()).unwrap(), 1);
    assert_eq!(byte(smc.read(*b"F0md").unwrap()).unwrap(), 0);
    assert_eq!(rpm(smc.read(*b"F1Tg").unwrap()).unwrap(), 3500.0);
    assert_eq!(*smc.writes.borrow(), [*b"F1Tg", *b"F0md"]);
    session.verify().unwrap();
}

#[test]
fn a_replacement_write_failure_restores_the_previous_targets() {
    let smc = SimulatedSmc::two_fans();
    let fans = discover(&smc).unwrap();
    let mut session = Session::new(&smc);
    assert!(
        session
            .start_for_test(&fans, &fans[..1], 3000, || false)
            .unwrap()
    );

    let targets = session.prepare(&fans, Speed::Rpm(3500)).unwrap();
    smc.reject.set(Some(*b"F1Tg"));
    assert!(matches!(
        session.replace(&fans, targets, || false).unwrap(),
        Replacement::KeptPrevious(_)
    ));
    assert_eq!(byte(smc.read(*b"F0md").unwrap()).unwrap(), 1);
    assert_eq!(rpm(smc.read(*b"F0Tg").unwrap()).unwrap(), 3000.0);
    assert_eq!(byte(smc.read(*b"F1Md").unwrap()).unwrap(), 0);
    session.verify().unwrap();
}
