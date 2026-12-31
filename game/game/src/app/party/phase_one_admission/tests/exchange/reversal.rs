//! Each ignored entry point runs in its own process. The controller transports
//! files between disjoint roots; Game has no path to the early producer root.
//! Strict manifests are test preconditions, not a production access boundary.

use super::*;
use crate::domain::phase_one_evidence::{AdmissionRef, BattleDecision, LimitedClosure, Received};
use crate::player::exchange_earliest;

// Fixed-width test encoding of LimitedClosure only. Never serialize a terminal,
// seal, audit, frame, member eligibility, player spec or original envelope here.
// The controller owns provenance; the bytes themselves confer no authority.
fn limited_bytes(proof: LimitedClosure) -> Vec<u8> {
    let admission = proof.admission;
    let binding = admission.binding;
    assert_eq!(binding.target.difficulty, Difficulty::Normal);
    let mut bytes = b"isolated-close-v1".to_vec();
    bytes.extend(proof.close_record.get().to_le_bytes());
    bytes.extend(binding.key.battle_id.to_le_bytes());
    bytes.extend(binding.key.party_dungeon_id.to_le_bytes());
    bytes.extend(binding.battle_source.service_id.to_le_bytes());
    bytes.extend(binding.battle_source.instance_id.to_le_bytes());
    bytes.extend(binding.target.copy.0.to_le_bytes());
    bytes.extend((pb::PhaseOneDifficulty::Normal as i32).to_le_bytes());
    bytes.extend(binding.release.fingerprint);
    bytes.extend(binding.release.version.get().to_le_bytes());
    bytes.extend(binding.run_generation.get().to_le_bytes());
    bytes.extend(admission.admission_record.get().to_le_bytes());
    bytes.extend(admission.inputs_digest);
    bytes.extend(proof.seat.identity.player_id.to_le_bytes());
    bytes.extend(proof.seat.identity.character.0.to_le_bytes());
    bytes.extend(proof.seat.identity.slot.to_le_bytes());
    bytes.extend(proof.seat.occupancy_generation.get().to_le_bytes());
    bytes
}

fn limited_readback(bytes: &[u8], frozen: &FrozenRun) -> Option<LimitedClosure> {
    let payload = bytes.strip_prefix(b"isolated-close-v1")?;
    let close_record = NonZeroU64::new(u64::from_le_bytes(payload.get(..8)?.try_into().ok()?))?;
    let opening = frozen.opening()?;
    let [seat] = frozen.seats() else { return None };
    let proof = LimitedClosure {
        admission: AdmissionRef {
            binding: frozen.binding(), admission_record: opening.admission_record,
            inputs_digest: opening.inputs_digest,
        },
        seat: *seat, close_record,
    };
    (limited_bytes(proof) == bytes).then_some(proof)
}

#[tokio::test]
#[ignore = "early evidence role only; never run in the Game directory"]
async fn close_early_101() {
    let root = directory();
    let first = expected_101(runtime_inputs(&root));
    let proof = audited::close_only(&root, &first).await;
    let bytes = limited_bytes(proof);
    assert_eq!(limited_readback(&bytes, &first.frozen), Some(proof));
    assert!(limited_readback(&bytes[..bytes.len() - 1], &first.frozen).is_none());
    write_new(root.join("limited.bin"), &bytes);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step { Reopen, LaterOnly, Both }

fn manifest(dir: &Path, names: &[&str]) {
    assert!(dir.symlink_metadata().unwrap().is_dir());
    let mut required: std::collections::BTreeSet<_> = names.iter().copied().collect();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        assert!(required.remove(name.as_str()), "unexpected Game input: {name}");
        let kind = entry.file_type().unwrap();
        assert!(if name == "later" { kind.is_dir() } else { kind.is_file() }, "unexpected input type: {name}");
    }
    assert!(required.is_empty(), "missing Game inputs: {required:?}");
}

struct Game {
    root: PathBuf,
    registry: audited::Registry,
    first: IsolatedOpening,
    later: IsolatedOpening,
}

impl Game {
    async fn restore(step: Step) -> Self {
        let root = directory();
        let mut files = vec!["inputs.hex", "release.hex", "opening.pb", "limited.bin"];
        if step != Step::Reopen { files.push("later"); }
        if step == Step::Both { files.extend(["later.checked", "originals.pb"]); }
        manifest(&root, &files);
        if step != Step::Both {
            assert_eq!(fs::symlink_metadata(root.join("originals.pb")).unwrap_err().kind(),
                std::io::ErrorKind::NotFound, "early originals must not be visible to Game");
        }
        let runtime = runtime_inputs(&root);
        let first = expected_101(runtime);
        let opening = fs::read(root.join("opening.pb")).unwrap();
        wire::verify_opening(&first.frozen, &first.create, &opening).unwrap();
        assert_eq!(opening, first.encode_exchange().unwrap());
        let proof = limited_readback(&fs::read(root.join("limited.bin")).unwrap(), &first.frozen)
            .expect("missing or mismatched limited closure");
        let tables = tables();
        let repeat = request(&tables, runtime, BattleCreateReq {
            battle_id: 303, party_dungeon_id: 9_100_000_003, random_seed: 31,
            players: vec![], ..first.create.clone()
        });
        assert_eq!(repeat.required_clear, None);
        let registry = audited::Registry::new(&first.frozen);
        let later = registry.reopen(&first.frozen, proof, &tables, repeat, runtime).await;
        assert!(limited_readback(&limited_bytes(proof), &later.frozen).is_none());
        if step != Step::Reopen {
            let path = root.join("later");
            manifest(&path, &["inputs.hex", "release.hex", "opening.pb", "originals.pb"]);
            assert_eq!(runtime_inputs(&path), runtime);
            assert_eq!(fs::read(path.join("opening.pb")).unwrap(), later.encode_exchange().unwrap());
        }
        Self { root, registry, first, later }
    }

    fn earliest(&self, late: &Received<BattleDecision>, early: Option<&Received<BattleDecision>>,
        prior: Option<OriginalRunKey>) -> anyhow::Result<Option<OriginalRunKey>>
    {
        let root = self.first.frozen.binding().key;
        let tip = self.later.frozen.binding().key;
        let AdmissionHistory::FirstAdmission { record } = self.first.frozen.opening().unwrap().history
            else { panic!("missing first admission") };
        // Deliberately pass delivery order, not a sorted battle ID list.
        exchange_earliest(record, tip, PLAYER, CharacterId(CHARACTER), normal(101), &[
            (&self.later.frozen, Some(self.registry.release_pair(tip)), Some(late)),
            (&self.first.frozen, Some(self.registry.release_pair(root)), early),
        ], prior)
    }

    async fn later_only(&self) -> Received<BattleDecision> {
        let late = audited::deliver_current(&self.registry, &self.root.join("later"), &self.later).await;
        let tip = self.later.frozen.binding().key;
        let personal = self.registry.committed(tip).expect("missing later personal clear");
        assert_eq!((personal.original, personal.character, personal.target), (tip, CharacterId(CHARACTER), normal(101)));
        assert!(self.registry.committed(self.first.frozen.binding().key).is_none());
        assert_eq!(self.earliest(&late, None, None).unwrap(), None);
        assert!(self.earliest(&late, None, Some(tip)).is_err());
        late
    }
}

#[tokio::test]
#[ignore = "Game role: only the limited closure and initial opening may be delivered"]
async fn open_later_101() {
    let game = Game::restore(Step::Reopen).await;
    let later = game.root.join("later");
    fs::create_dir(&later).unwrap();
    for name in ["inputs.hex", "release.hex"] {
        write_new(later.join(name), &fs::read(game.root.join(name)).unwrap());
    }
    assert_eq!(runtime_inputs(&later), runtime_inputs(&game.root));
    write_opening(&later, &game.later);
}

#[tokio::test]
#[ignore = "Game role: only the audited later originals may be present"]
async fn verify_later_first() {
    let game = Game::restore(Step::LaterOnly).await;
    let path = game.root.join("later/originals.pb");
    let bytes = fs::read(&path).unwrap();
    game.later_only().await;
    assert_eq!(bytes, fs::read(path).unwrap());
    assert!(!game.root.join("originals.pb").try_exists().unwrap());
    // Local replay input, not an ACK. The next process must see exactly this
    // delivery and must revalidate the actual original, not trust a pass flag.
    write_new(game.root.join("later.checked"), &bytes);
    println!("isolated 303 personal clear committed; 301 not delivered; first clear pending");
}

#[tokio::test]
#[ignore = "Game role: controller has now delivered the earlier audited originals"]
async fn verify_early_last() {
    let game = Game::restore(Step::Both).await;
    assert_eq!(fs::read(game.root.join("later.checked")).unwrap(),
        fs::read(game.root.join("later/originals.pb")).unwrap());
    let late = game.later_only().await;
    let early = audited::deliver_released(&game.registry, &game.root, &game.first).await;
    let root = game.first.frozen.binding().key;
    let tip = game.later.frozen.binding().key;
    assert_eq!(game.registry.committed(root).unwrap().original, root);
    assert_eq!(game.registry.committed(tip).unwrap().original, tip);
    assert!(game.earliest(&late, Some(&early), Some(tip)).is_err());
    let mut first_clear = None;
    let mut inserts = 0;
    for _ in 0..2 {
        let winner = game.earliest(&late, Some(&early), first_clear).unwrap().unwrap();
        assert_eq!(winner, root);
        assert!(game.registry.committed(winner).is_some());
        first_clear.get_or_insert_with(|| { inserts += 1; winner });
    }
    assert_eq!((first_clear, inserts), (Some(root), 1));
    println!("isolated 303 then 301: two personal clears; first clear 301; replay unchanged");
}
