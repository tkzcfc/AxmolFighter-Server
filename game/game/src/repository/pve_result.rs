//! Separate admission, limited release, receipt and single-step projection coordinators.
//! Each requires its own sealed authority and independent durable readback.
//! No production authority, route or ACK is installed here.
#![allow(dead_code)]

use std::num::NonZeroU64;

use anyhow::{Context, Result, ensure};
use protocol::battle_internal::BattleCreateReq;
use sqlx::{Acquire, PgConnection, Postgres, Transaction};

use crate::domain::phase_one_evidence::{
    AdmissionHistory, AdmissionRef, AdmissionSeat, FrozenRun, OriginalRunKey, wire,
};
use crate::player::mainline::CharacterId;

mod admission;
mod coordinator;
mod inbox;
mod release;
#[cfg(test)]
mod tests;

mod audit {
    // Deliberately no production, ordinary-pool or blanket implementation.
    pub trait Sealed {}
}

/// Each role independently checks the real database, role, transaction fence,
/// single-writer authority, dependency history and recovery guarantees under
/// the owner lock. Unknown, degraded or disputed is Err, never Absent. A local
/// SELECT is only compared against this finding; it cannot supply the finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Finding {
    ConfirmedAbsent,
    DurableOriginal(NonZeroU64),
}

#[must_use = "savepoint completion is not a durable ACK or permission to proceed"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Staging {
    Written,
    Unchanged,
}

fn reconcile(finding: Finding, local: Option<i64>) -> Result<Staging> {
    match (finding, local) {
        (Finding::ConfirmedAbsent, None) => Ok(Staging::Written),
        (Finding::DurableOriginal(record), Some(value)) if sql_id(record)? == value => {
            Ok(Staging::Unchanged)
        }
        _ => anyhow::bail!("phase-one durable finding differs from the original key"),
    }
}

fn sql_id(id: NonZeroU64) -> Result<i64> {
    i64::try_from(id.get()).context("phase-one ID outside positive BIGINT")
}

fn positive(value: i64) -> Result<NonZeroU64> {
    NonZeroU64::new(u64::try_from(value)?).context("invalid phase-one record ID")
}

fn sql_key(key: OriginalRunKey) -> Result<(i64, i64)> {
    ensure!(key.battle_id != 0 && key.party_dungeon_id != 0, "invalid phase-one run key");
    Ok((i64::from(key.battle_id), i64::try_from(key.party_dungeon_id)?))
}

async fn lock_owner(db: &mut PgConnection, player: i64, character: CharacterId) -> Result<()> {
    ensure!(player > 0 && character.0 > 0, "invalid phase-one owner");
    let isolation: String = sqlx::query_scalar("SHOW transaction_isolation").fetch_one(&mut *db).await?;
    ensure!(isolation == "read committed", "phase-one requires READ COMMITTED");
    sqlx::query("SELECT id FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE")
        .bind(character.0).bind(player).fetch_one(db).await?;
    Ok(())
}

/// Independently authenticated Game admission, not reconstructed from the
/// incoming proof, result or current party. Field equality alone grants nothing.
pub(crate) struct Opening {
    pub frozen: FrozenRun,
    pub create: BattleCreateReq,
}

impl Opening {
    fn parts(&self) -> Result<(AdmissionRef, AdmissionSeat)> {
        let initial = self.frozen.opening().context("missing phase-one opening")?;
        let [seat] = self.frozen.seats() else { anyhow::bail!("expected one phase-one seat") };
        Ok((AdmissionRef {
            binding: self.frozen.binding(),
            admission_record: initial.admission_record,
            inputs_digest: initial.inputs_digest,
        }, *seat))
    }
}

#[derive(sqlx::FromRow)]
struct StoredOpening {
    admission_record: i64,
    player_id: i64,
    character_id: i64,
    occupancy_generation: i64,
    release_version: i64,
    release_fingerprint: Vec<u8>,
    opening: Vec<u8>,
    first_record: Option<i64>,
    previous_release: Option<i64>,
    clear_battle_id: Option<i64>,
    clear_party_dungeon_id: Option<i64>,
    clear_commit_record: Option<i64>,
}

fn history_ids(history: AdmissionHistory) -> Result<(Option<i64>, Option<i64>)> {
    Ok(match history {
        AdmissionHistory::FirstAdmission { record } => (Some(sql_id(record)?), None),
        AdmissionHistory::AfterRelease(prior) => (None, Some(sql_id(prior.release_record)?)),
    })
}

impl StoredOpening {
    async fn load(db: &mut PgConnection, key: OriginalRunKey) -> Result<Option<Self>> {
        let (battle, dungeon) = sql_key(key)?;
        Ok(sqlx::query_as(
            "SELECT * FROM phase_one_admissions WHERE battle_id = $1 AND party_dungeon_id = $2",
        ).bind(battle).bind(dungeon).fetch_optional(db).await?)
    }

    fn verify(&self, expected: &Opening) -> Result<()> {
        let (reference, seat) = expected.parts()?;
        let release = reference.binding.release;
        let history = expected.frozen.opening().context("missing admission history")?.history;
        ensure!(self.admission_record == sql_id(reference.admission_record)?
            && self.player_id == seat.identity.player_id && self.character_id == seat.identity.character.0
            && self.occupancy_generation == sql_id(seat.occupancy_generation)?
            && self.release_version == sql_id(release.version)?
            && self.release_fingerprint == release.fingerprint
            && (self.first_record, self.previous_release) == history_ids(history)?,
            "conflicting phase-one admission projection");
        wire::verify_opening(&expected.frozen, &expected.create, &self.opening)
            .map_err(|error| anyhow::anyhow!("phase-one opening mismatch: {error:?}"))?;
        let encoded = wire::encode_opening(&expected.frozen, &expected.create)
            .map_err(|error| anyhow::anyhow!("invalid phase-one original: {error:?}"))?;
        ensure!(self.opening == encoded, "phase-one opening bytes changed");
        Ok(())
    }
}

#[allow(unused_imports)] // No production authority is installed.
pub(crate) use self::{
    admission::{AdmissionAuthority, AdmissionStore, stage_admission},
    coordinator::{ProjectionCoordinator, ProjectionState, ProjectionStep, ReceiptCoordinator},
    inbox::{Delivery, Fact, InboxAuthority, ItemKey, PublishedItem, ReceivedFact, read_received, stage_delivery},
    release::{ReleaseAuthority, ReleaseStore, stage_release},
};
