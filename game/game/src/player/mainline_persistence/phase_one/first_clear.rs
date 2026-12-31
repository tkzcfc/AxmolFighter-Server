//! Independent qualification only. Neither personal progress nor entry reads
//! this projection. There is no production serial-history authority yet.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU64;

use anyhow::{Context, Result, ensure};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use super::{
    CharacterId, ClearRow, Dependency, Difficulty, Projection, Publication, decode_id, decode_u32,
    require_read_committed,
};
use crate::domain::phase_one_evidence::{
    AdmissionHistory, AdmissionRef, BattleDecision, ClearCandidate, FrozenRun, LimitedClosure,
    OriginalRunKey, PriorRelease, Received, ReleaseAction, ReleaseVersion,
};
use crate::tables::CopyTarget;

struct Admission {
    frozen: FrozenRun,
    /// Independently read limited closure and committed release, not inferred
    /// from the successor's reference or from a terminal outcome.
    released: Option<(LimitedClosure, PriorRelease)>,
    /// None is a known pending handoff. Unknown reads and conflicts are errors.
    delivered: Option<Received<BattleDecision>>,
}

pub(crate) struct History {
    first_record: NonZeroU64,
    tip: OriginalRunKey,
    admissions: Vec<Admission>,
}

mod authority {
    pub trait Sealed {}
}

/// No production implementor. Under the same transaction fence authenticate
/// the actual store, durability, original owner, positive first-admission proof,
/// current tip and COMPLETE serial history across targets, releases and modes.
/// Include only Game's formal receipts, never Battle-private originals. Missing
/// coverage (including an unsupported release boundary) must fail closed.
#[async_trait::async_trait]
pub(crate) trait SerialHistory: authority::Sealed + Sync {
    async fn complete(
        &self,
        db: &mut PgConnection,
        player_id: i64,
        character: CharacterId,
    ) -> Result<History>;

    fn publication(&self, release: ReleaseVersion) -> Result<&dyn Publication>;

    /// Independently authenticate the unique qualification and its commit, or
    /// fence a definitive absence including all earlier attempts. Unknown is Err.
    async fn qualification(
        &self,
        db: &mut PgConnection,
        player_id: i64,
        character: CharacterId,
        target: CopyTarget,
    ) -> Result<Qualification>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Qualification {
    FencedAbsent,
    Published(OriginalRunKey),
}

impl Qualification {
    fn reconcile(self, local: Option<OriginalRunKey>) -> Result<()> {
        let authenticated = match self {
            Self::FencedAbsent => None,
            Self::Published(key) => Some(key),
        };
        ensure!(authenticated == local, "first-clear publication disagrees with local original");
        Ok(())
    }

    fn confirm(self, expected: OriginalRunKey) -> Result<OriginalRunKey> {
        ensure!(self == Self::Published(expected), "first-clear commit not proven for original");
        Ok(expected)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Win {
    candidate: ClearCandidate,
    admission: AdmissionRef,
    terminal_record: NonZeroU64,
    receipt_record: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pending,
    Ineligible,
    Eligible(Win),
}

impl Admission {
    fn reference(&self) -> Result<AdmissionRef> {
        let opening = self.frozen.opening().context("missing frozen opening")?;
        Ok(AdmissionRef {
            binding: self.frozen.binding(),
            admission_record: opening.admission_record,
            inputs_digest: opening.inputs_digest,
        })
    }

    fn verdict(&self, character: CharacterId) -> Result<Verdict> {
        let Some(delivered) = &self.delivered else { return Ok(Verdict::Pending) };
        let original = &delivered.original;
        ensure!(original.admission == self.reference()?, "first-clear admission mismatch");
        let receipt = original.fact.verify(&self.frozen)
            .map_err(|error| anyhow::anyhow!("invalid first-clear terminal: {error:?}"))?;
        Ok(match receipt.clear_candidate(character) {
            None => Verdict::Ineligible,
            Some(candidate) => Verdict::Eligible(Win {
                candidate,
                admission: original.admission,
                terminal_record: original.record,
                receipt_record: delivered.receipt_record,
            }),
        })
    }
}

/// Walk backwards from the authenticated tip. An older eligible or pending
/// run supersedes a later candidate. Always finish checking the whole chain,
/// including different-target bridges, before returning any candidate.
fn earliest(
    history: &History,
    player_id: i64,
    character: CharacterId,
    target: CopyTarget,
) -> Result<Option<Win>> {
    let mut remaining = HashMap::new();
    let mut admission_records = HashSet::new();
    for run in &history.admissions {
        let reference = run.reference()?;
        ensure!(admission_records.insert(reference.admission_record), "duplicate admission record");
        ensure!(remaining.insert(reference.binding.key, run).is_none(), "duplicate first-clear run");
    }
    let mut key = history.tip;
    let mut expected_release = None;
    let mut winner = None;
    loop {
        let run = remaining.remove(&key).context("missing or cyclic first-clear predecessor")?;
        let matched = run.frozen.release_match(character).context("missing original character")?;
        ensure!(matched.seat.identity.player_id == player_id, "first-clear owner mismatch");
        if let Some((closure, released)) = run.released {
            ensure!(closure.admission == run.reference()? && closure.seat == matched.seat
                && closure.release_action(Some(released), None) == Ok(ReleaseAction::ReadOnly(released)),
                "invalid first-clear closure or release");
        }
        if let Some(expected) = expected_release {
            ensure!(run.released.map(|(_, release)| release) == Some(expected),
                "first-clear predecessor proof mismatch");
        }
        let verdict = run.verdict(character)?;
        if matched.binding.target == target {
            match verdict {
                Verdict::Pending => winner = None,
                Verdict::Ineligible => (),
                Verdict::Eligible(win) => winner = Some(win),
            }
        }
        match run.frozen.opening().context("missing first-clear opening")?.history {
            AdmissionHistory::FirstAdmission { record } => {
                ensure!(record == history.first_record && remaining.is_empty(),
                    "unproven root or disconnected first-clear history");
                return Ok(winner);
            }
            AdmissionHistory::AfterRelease(prior) => {
                key = prior.run;
                expected_release = Some(prior);
            }
        }
    }
}

fn check_replay(winner: Option<Win>, prior: Option<OriginalRunKey>) -> Result<Option<Win>> {
    ensure!(prior.is_none() || prior == winner.map(|win| win.admission.binding.key),
        "conflicting or unproven first-clear original");
    Ok(winner)
}

/// A negative or pending terminal cannot coexist with a committed personal
/// clear for that run. An omitted clear must not be interpreted as a loss.
async fn committed_wins(
    db: &mut PgConnection,
    source: &dyn SerialHistory,
    history: &History,
    player_id: i64,
    character: CharacterId,
    target: CopyTarget,
) -> Result<HashMap<OriginalRunKey, ClearRow>> {
    let runs: HashMap<_, _> = history.admissions.iter()
        .map(|run| (run.frozen.binding().key, run)).collect();
    let rows: Vec<ClearRow> = sqlx::query_as(
        "SELECT * FROM phase_one_personal_clears
         WHERE character_id = $1 AND copy_id = $2 AND difficulty = 'normal' FOR SHARE",
    ).bind(character.0).bind(target.copy.0).fetch_all(&mut *db).await?;
    let mut wins = HashMap::new();
    for row in rows {
        let key = OriginalRunKey {
            battle_id: decode_u32(row.battle_id)?.get(),
            party_dungeon_id: decode_id(row.party_dungeon_id)?.get(),
        };
        let run = runs.get(&key).context("clear outside authenticated serial history")?;
        let Verdict::Eligible(win) = run.verdict(character)? else {
            anyhow::bail!("personal clear without eligible terminal");
        };
        let publication = source.publication(win.admission.binding.release)?;
        publication.authorize(db, Dependency::History { player_id, character }).await?;
        let progress = publication.published_clear(db, key).await?;
        ensure!(progress.parts() == win.candidate.parts() && progress.admission() == win.admission
            && progress.terminal_record() == win.terminal_record && progress.receipt_record() == win.receipt_record
            && row == ClearRow::checked(&progress, publication)?, "first-clear progress differs from terminal");
        ensure!(wins.insert(key, row).is_none(), "duplicate first-clear progress");
    }
    Ok(wins)
}

async fn inspect_locked(
    tx: &mut Transaction<'_, Postgres>,
    source: &dyn SerialHistory,
    player_id: i64,
    character: CharacterId,
    target: CopyTarget,
) -> Result<(Qualification, Option<(OriginalRunKey, ClearRow)>)> {
    ensure!(player_id > 0 && character.0 > 0 && target.copy.0 > 0
        && target.difficulty == Difficulty::Normal, "invalid phase-one first-clear request");
    require_read_committed(tx).await?;
    sqlx::query("SELECT id FROM characters WHERE player_id = $1 AND id = $2 FOR UPDATE")
        .bind(player_id).bind(character.0).fetch_one(&mut **tx).await?;
    let history = source.complete(tx, player_id, character).await?;
    let qualification = source.qualification(tx, player_id, character, target).await?;
    let winner = earliest(&history, player_id, character, target)?;
    let prior: Option<(i64, i64)> = sqlx::query_as(
        "SELECT battle_id, party_dungeon_id FROM phase_one_first_clears
         WHERE character_id = $1 AND copy_id = $2 AND difficulty = 'normal' FOR UPDATE",
    ).bind(character.0).bind(target.copy.0).fetch_optional(&mut **tx).await?;
    let prior = prior.map(|(battle, dungeon)| -> Result<_> {
        Ok(OriginalRunKey { battle_id: decode_u32(battle)?.get(), party_dungeon_id: decode_id(dungeon)?.get() })
    }).transpose()?;
    qualification.reconcile(prior)?;
    let mut wins = committed_wins(tx, source, &history, player_id, character, target).await?;
    let Some(win) = check_replay(winner, prior)? else { return Ok((qualification, None)) };
    let key = win.admission.binding.key;
    let row = wins.remove(&key).context("first eligible win has no committed personal clear")?;
    Ok((qualification, Some((key, row))))
}

async fn stage_first_clear(
    tx: &mut Transaction<'_, Postgres>,
    source: &dyn SerialHistory,
    player_id: i64,
    character: CharacterId,
    target: CopyTarget,
) -> Result<Option<Projection<OriginalRunKey>>> {
    let (qualification, candidate) = inspect_locked(tx, source, player_id, character, target).await?;
    let Some((key, row)) = candidate else { return Ok(None) };
    if let Qualification::Published(_) = qualification {
        return Ok(Some(Projection::Replay(qualification.confirm(key)?)));
    }
    sqlx::query(
        "INSERT INTO phase_one_first_clears
         (character_id, copy_id, difficulty, battle_id, party_dungeon_id) VALUES ($1,$2,$3,$4,$5)",
    ).bind(row.character_id).bind(row.copy_id).bind(&row.difficulty)
        .bind(row.battle_id).bind(row.party_dungeon_id).execute(&mut **tx).await?;
    Ok(Some(Projection::Staged(key)))
}

/// A separate worker boundary. Progress, entry and rewards never await this job.
pub(crate) struct FirstClearStore<'a> {
    pool: &'a PgPool,
    source: &'a dyn SerialHistory,
}

impl<'a> FirstClearStore<'a> {
    pub(crate) fn new(pool: &'a PgPool, source: &'a dyn SerialHistory) -> Self {
        Self { pool, source }
    }

    pub(crate) async fn process(
        &self, player_id: i64, character: CharacterId, target: CopyTarget,
    ) -> Result<Option<OriginalRunKey>> {
        let mut tx = self.pool.begin().await?;
        let expected = match stage_first_clear(&mut tx, self.source, player_id, character, target).await? {
            None => {
                tx.rollback().await?;
                return Ok(None);
            }
            Some(Projection::Replay(key)) => {
                tx.rollback().await?;
                key
            }
            Some(Projection::Staged(key)) => {
                if let Err(error) = tx.commit().await {
                    return self.resolve(player_id, character, target, key).await.map(Some)
                        .with_context(|| format!("unresolved first-clear commit: {error}"));
                }
                key
            }
        };
        self.resolve(player_id, character, target, expected).await.map(Some)
    }

    /// No inserts on recovery, even if an older terminal has since arrived.
    pub(crate) async fn resolve(
        &self, player_id: i64, character: CharacterId, target: CopyTarget, expected: OriginalRunKey,
    ) -> Result<OriginalRunKey> {
        let mut tx = self.pool.begin().await?;
        let (qualification, _) = inspect_locked(&mut tx, self.source, player_id, character, target).await?;
        let original = qualification.confirm(expected)?;
        tx.rollback().await?;
        Ok(original)
    }
}

/// Test-only adapter for an independently replayed serial chain. The caller
/// provides Game receipts, not private Battle storage or preselected winners.
#[cfg(test)]
pub(crate) fn exchange_earliest(
    first_record: NonZeroU64,
    tip: OriginalRunKey,
    player_id: i64,
    character: CharacterId,
    target: CopyTarget,
    entries: &[(&FrozenRun, Option<(LimitedClosure, PriorRelease)>, Option<&Received<BattleDecision>>)],
    prior: Option<OriginalRunKey>,
) -> Result<Option<OriginalRunKey>> {
    let admissions = entries.iter().map(|&(frozen, released, delivered)| Admission {
        frozen: frozen.clone(), released,
        delivered: delivered.map(|entry| Received {
            original: entry.original.clone(), receipt_record: entry.receipt_record,
        }),
    }).collect();
    let history = History { first_record, tip, admissions };
    let winner = earliest(&history, player_id, character, target)?;
    Ok(check_replay(winner, prior)?.map(|win| win.admission.binding.key))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use backend_framework::{server_source::ServerSource, service_id::SERVICE_ID_BATTLE};
    use protocol::types::BattlePlayerSpec;

    use super::*;
    use crate::domain::phase_one_evidence::{
        AdmissionSeat, FrozenOpening, Outcome, Retained, RunBinding, SeatIdentity, Terminal,
        VictoryEvidence, VictorySeat,
    };
    use crate::tables::{CopyId, GameTables, PhaseOnePve, RoomId};

    const OWNER: CharacterId = CharacterId(5);
    const PLAYER: i64 = 17;
    const TARGET: CopyTarget = CopyTarget { copy: CopyId(102), difficulty: Difficulty::Normal };
    const BRIDGE: CopyTarget = CopyTarget { copy: CopyId(101), difficulty: Difficulty::Normal };

    #[test]
    fn recovery_requires_published_exact_original_and_local_agreement() {
        let key = OriginalRunKey { battle_id: 3, party_dungeon_id: 7 };
        let other = OriginalRunKey { battle_id: 3, party_dungeon_id: 8 };
        let published = Qualification::Published(key);
        assert!(Qualification::FencedAbsent.reconcile(None).is_ok());
        assert!(Qualification::FencedAbsent.reconcile(Some(key)).is_err());
        assert!(Qualification::FencedAbsent.confirm(key).is_err());
        assert!(published.reconcile(None).is_err());
        assert!(published.reconcile(Some(other)).is_err());
        assert!(published.confirm(other).is_err());
        assert!(published.reconcile(Some(key)).is_ok());
        assert_eq!(published.confirm(key).unwrap(), key);
    }

    fn id(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).unwrap()
    }

    fn tables() -> GameTables {
        GameTables::load(&Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../AxmolFighter-Config/table")).unwrap()
    }

    fn run(rules: &PhaseOnePve, n: u32, target: CopyTarget, history: AdmissionHistory) -> Admission {
        let serial = u64::from(n);
        let binding = RunBinding {
            key: OriginalRunKey { battle_id: n, party_dungeon_id: serial + 10 },
            battle_source: ServerSource::new(SERVICE_ID_BATTLE, 2),
            target,
            release: ReleaseVersion { version: id(4), fingerprint: [7; 32] },
            run_generation: id(serial),
        };
        let identity = SeatIdentity { player_id: PLAYER, character: OWNER, slot: 0 };
        let seat = AdmissionSeat { identity, occupancy_generation: id(serial + 30) };
        let spec = BattlePlayerSpec {
            slot: 0, player_id: PLAYER, character_id: OWNER.0, session_id: 2, camp: 2,
            current_weapon_id: Some(0), ..Default::default()
        };
        let room = if target == BRIDGE { RoomId(2010101) } else { RoomId(2010201) };
        let opening = FrozenOpening::new(room, id(12), [9; 32], id(serial + 50), history, &spec);
        let frozen = FrozenRun::freeze_opening(binding, seat, opening, rules).unwrap();
        let mut run = Admission { frozen, released: None, delivered: None };
        let release = PriorRelease {
            run: binding.key, character: OWNER, release: binding.release,
            occupancy_generation: seat.occupancy_generation,
            close_record: id(serial + 70), release_record: id(serial + 90),
        };
        run.released = Some((LimitedClosure {
            admission: run.reference().unwrap(), seat, close_record: release.close_record,
        }, release));
        run
    }

    fn deliver(run: &mut Admission, outcome: Outcome) {
        let admission = run.reference().unwrap();
        let serial = admission.binding.run_generation.get();
        run.delivered = Some(Received {
            original: Retained {
                admission, record: id(serial + 100),
                fact: BattleDecision {
                    run: run.frozen.clone(),
                    terminal: Terminal { decision_frame: 7, outcome },
                },
            },
            receipt_record: id(serial + 120),
        });
    }

    fn victory(present_at_lock: bool) -> Outcome {
        Outcome::Victory(VictoryEvidence {
            lock_frame: 7,
            seats: vec![VictorySeat {
                identity: SeatIdentity { player_id: PLAYER, character: OWNER, slot: 0 },
                present_at_lock,
            }],
        })
    }

    fn history(rules: &PhaseOnePve) -> History {
        let first_record = id(42);
        let mut root = run(rules, 18, BRIDGE, AdmissionHistory::FirstAdmission { record: first_record });
        deliver(&mut root, victory(true));
        let early = run(rules, 90, TARGET, AdmissionHistory::AfterRelease(root.released.unwrap().1));
        let middle = run(rules, 54, BRIDGE, AdmissionHistory::AfterRelease(early.released.unwrap().1));
        let mut late = run(rules, 3, TARGET, AdmissionHistory::AfterRelease(middle.released.unwrap().1));
        deliver(&mut late, victory(true));
        late.released = None;
        History { first_record, tip: late.frozen.binding().key, admissions: vec![late, early, middle, root] }
    }

    #[test]
    fn late_delivery_cannot_steal_first_clear_and_replay_cannot_replace_it() {
        let tables = tables();
        let mut chain = history(tables.phase_one_pve());
        let early = chain.admissions[1].frozen.binding().key;
        let root = chain.admissions[3].frozen.binding().key;
        assert_eq!(earliest(&chain, PLAYER, OWNER, TARGET).unwrap(), None);
        assert!(check_replay(None, Some(chain.tip)).is_err());
        deliver(&mut chain.admissions[1], victory(true));
        let winner = earliest(&chain, PLAYER, OWNER, TARGET).unwrap();
        assert_eq!(winner.unwrap().admission.binding.key, early);
        assert_eq!(check_replay(winner, Some(early)).unwrap(), winner);
        assert!(check_replay(winner, Some(chain.tip)).is_err());
        chain.admissions.reverse();
        assert_eq!(earliest(&chain, PLAYER, OWNER, TARGET).unwrap(), winner);
        assert_eq!(earliest(&chain, PLAYER, OWNER, BRIDGE).unwrap().unwrap().admission.binding.key, root);
    }

    #[test]
    fn earlier_ineligible_terminals_do_not_consume_qualification() {
        let tables = tables();
        for outcome in [Outcome::Failure, Outcome::Aborted, victory(false)] {
            let mut chain = history(tables.phase_one_pve());
            deliver(&mut chain.admissions[1], outcome);
            let win = earliest(&chain, PLAYER, OWNER, TARGET).unwrap().unwrap();
            assert_eq!(win.admission.binding.key, chain.tip);
            deliver(&mut chain.admissions[0], Outcome::Failure);
            assert_eq!(earliest(&chain, PLAYER, OWNER, TARGET).unwrap(), None);
        }
    }

    #[test]
    fn refuses_missing_disconnected_or_conflicting_evidence() {
        let tables = tables();
        let make = || history(tables.phase_one_pve());
        let rejected = |chain: &History| assert!(earliest(chain, PLAYER, OWNER, TARGET).is_err());
        let mut chain = make();
        assert!(earliest(&chain, PLAYER + 1, OWNER, TARGET).is_err());
        assert!(earliest(&chain, PLAYER, CharacterId(6), TARGET).is_err());
        chain.admissions.pop();
        rejected(&chain);
        let mut chain = make();
        chain.first_record = id(99);
        rejected(&chain);
        let mut chain = make();
        chain.tip = chain.admissions[1].frozen.binding().key;
        rejected(&chain);
        let mut chain = make();
        chain.admissions[2].released = None;
        rejected(&chain);
        let mut chain = make();
        chain.admissions[1].released.as_mut().unwrap().1.release_record = id(800);
        rejected(&chain);
        let mut chain = make();
        chain.admissions[2].released.as_mut().unwrap().0.seat.occupancy_generation = id(88);
        rejected(&chain);
        let mut chain = make();
        chain.admissions[0].delivered.as_mut().unwrap().original.admission.inputs_digest = [3; 32];
        rejected(&chain);
        let mut chain = make();
        chain.admissions[0].delivered.as_mut().unwrap().original.fact.terminal.decision_frame = 8;
        rejected(&chain);
        let mut chain = make();
        chain.admissions.push(make().admissions.remove(0));
        rejected(&chain);
    }
}
