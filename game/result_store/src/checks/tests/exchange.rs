//! Read-only exchange check. No admission, durability, closure or receipt port.
use std::fs;
use std::path::{Path, PathBuf};

use super::*;

fn read_digest(dir: &Path, name: &str) -> [u8; 32] {
    let bytes = fs::read(dir.join(name)).unwrap();
    assert_eq!(bytes.len(), 65, "invalid digest length: {name}");
    assert_eq!(bytes[64], b'\n', "missing final newline: {name}");
    let digit = |c| match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => panic!("expected lowercase hex: {name}"),
    };
    let value = std::array::from_fn(|i| digit(bytes[2 * i]) << 4 | digit(bytes[2 * i + 1]));
    assert_ne!(value, [0; 32], "zero digest: {name}");
    value
}

fn check_item(run: &PhaseOneFrozenRun, kind: Fact, prefix: &PhaseOneOriginals) {
    fact(run, kind, prefix).unwrap();
    let item: PhaseOneOriginals = decode(&projection(kind, prefix)).unwrap();
    assert_eq!(item.run.as_ref(), Some(run));
    assert!(item.zero.is_none());
    assert_eq!(item.terminal.as_ref(), (kind == Fact::Terminal).then(|| prefix.terminal.as_ref().unwrap()));
    assert_eq!(item.seal.as_ref(), (kind == Fact::Seal).then(|| prefix.seal.as_ref().unwrap()));
    assert_eq!(item.wrap_up.as_ref(), (kind == Fact::Wrap).then(|| prefix.wrap_up.as_ref().unwrap()));

    let mut wrong = prefix.clone();
    wrong.run.as_mut().unwrap().run_generation = Some(if run.run_generation == Some(1) { 2 } else { 1 });
    assert!(!extends(prefix, &wrong));
    assert!(fact(run, kind, &wrong).is_err());
}

#[test]
#[ignore = "requires an isolated Game opening and Battle originals in AXMOL_PHASE_ONE_EXCHANGE"]
fn verify_exchange_originals() {
    let dir = PathBuf::from(std::env::var_os("AXMOL_PHASE_ONE_EXCHANGE").expect("missing exchange directory"));
    assert!(dir.is_absolute() && dir.is_dir(), "expected an absolute exchange directory");
    let input: PhaseOneOpening = decode(&fs::read(dir.join("opening.pb")).unwrap()).unwrap();
    let create = input.create.as_ref().unwrap();
    let key = Run {
        battle_id: create.battle_id,
        party_dungeon_id: create.party_dungeon_id.try_into().unwrap(),
        generation: input.run.as_ref().unwrap().run_generation.unwrap().try_into().unwrap(),
    };
    let run = opening(key, &input).unwrap();
    assert_eq!(run.release_version, Some(1));
    assert_eq!(digest(&run.inputs_digest).unwrap(), read_digest(&dir, "inputs.hex"));
    assert_eq!(digest(&run.release_fingerprint).unwrap(), read_digest(&dir, "release.hex"));

    let raw: PhaseOneOriginals = decode(&fs::read(dir.join("originals.pb")).unwrap()).unwrap();
    let terminal = PhaseOneOriginals {
        run: raw.run.clone(), terminal: raw.terminal.clone(), ..Default::default()
    };
    check_item(run, Fact::Terminal, &terminal);
    assert!(fact(run, Fact::Seal, &terminal).is_err());
    assert!(fact(run, Fact::Wrap, &terminal).is_err());
    let mut missing = terminal.clone();
    missing.terminal.as_mut().unwrap().decision_frame = None;
    assert!(fact(run, Fact::Terminal, &missing).is_err());

    if raw.zero.is_none() {
        assert_eq!(raw, terminal, "seal or wrap without a Z audit");
        for kind in [Fact::Seal, Fact::Wrap] {
            let item: PhaseOneOriginals = decode(&projection(kind, &raw)).unwrap();
            assert_eq!(item, PhaseOneOriginals { run: raw.run.clone(), ..Default::default() });
        }
        println!("terminal only: no Z audit, seal or wrap");
        return;
    }

    let seal = PhaseOneOriginals { wrap_up: None, ..raw.clone() };
    check_item(run, Fact::Seal, &seal);
    check_item(run, Fact::Wrap, &raw);
    assert!(extends(&terminal, &seal) && extends(&seal, &raw));
    let mut wrong = raw.clone();
    let audit = wrong.zero.as_mut().unwrap();
    audit.pickup_audit_record = Some(if audit.pickup_audit_record == Some(1) { 2 } else { 1 });
    assert!(!extends(&seal, &wrong));
    wrong.zero.as_mut().unwrap().pickup_audit_record = None;
    assert!(!extends(&seal, &wrong));
    assert!(fact(run, Fact::Wrap, &wrong).is_err());
    let mut missing = seal.clone();
    missing.zero.as_mut().unwrap().economic_in_flight = None;
    assert!(fact(run, Fact::Seal, &missing).is_err());
    let mut missing = raw.clone();
    missing.seal = None;
    assert!(fact(run, Fact::Wrap, &missing).is_err());
    println!("terminal, audited seal and wrap prefixes verified; independent projections only");
}
