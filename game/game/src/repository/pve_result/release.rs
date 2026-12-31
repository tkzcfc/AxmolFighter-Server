use super::*;
use crate::domain::phase_one_evidence::{LimitedClosure, PriorRelease, ReconcileError, ReleaseAction};
use sqlx::PgPool;

#[async_trait::async_trait]
pub(crate) trait ReleaseAuthority: audit::Sealed + Sync {
    /// Independently verify this exact limited proof with the narrow service:
    /// original admission, writer revocation, all originals and their outboxes,
    /// close commitment and (on replay) the original release transaction must
    /// remain durable. This port has no result payload or Battle read capability.
    async fn authenticate(
        &self,
        db: &mut PgConnection,
        proof: LimitedClosure,
    ) -> Result<(Finding, Opening)>;
}

async fn original_release(db: &mut PgConnection, admission: i64) -> Result<Option<(i64, i64)>> {
    Ok(sqlx::query_as(
        "SELECT release_record, close_record FROM phase_one_releases WHERE admission_record = $1",
    ).bind(admission).fetch_optional(db).await?)
}

fn matched_release(
    proof: LimitedClosure,
    record: i64,
    close: i64,
) -> Result<PriorRelease> {
    let prior = PriorRelease {
        run: proof.admission.binding.key,
        character: proof.seat.identity.character,
        release: proof.admission.binding.release,
        occupancy_generation: proof.seat.occupancy_generation,
        close_record: positive(close)?,
        release_record: positive(record)?,
    };
    ensure!(proof.release_action(Some(prior), None) == Ok(ReleaseAction::ReadOnly(prior)),
        "conflicting phase-one release proof");
    Ok(prior)
}

async fn authenticated_original(
    db: &mut PgConnection,
    authority: &dyn ReleaseAuthority,
    proof: LimitedClosure,
) -> Result<(Opening, StoredOpening, Option<PriorRelease>)> {
    let owner = proof.seat.identity;
    lock_owner(db, owner.player_id, owner.character).await?;
    let (finding, opening) = authority.authenticate(db, proof).await?;
    ensure!(opening.parts()? == (proof.admission, proof.seat), "closure does not bind original seat");
    let row = StoredOpening::load(db, proof.admission.binding.key).await?.context("unknown phase-one closure")?;
    row.verify(&opening)?;
    let previous = original_release(db, row.admission_record).await?;
    let _ = reconcile(finding, previous.map(|(record, _)| record))?;
    let prior = previous.map(|(record, close)| matched_release(proof, record, close)).transpose()?;
    Ok((opening, row, prior))
}

pub(crate) async fn stage_release(
    outer: &mut Transaction<'_, Postgres>,
    authority: &dyn ReleaseAuthority,
    proof: LimitedClosure,
) -> Result<Staging> {
    let mut tx = outer.begin().await?;
    let (opening, row, prior) = authenticated_original(&mut tx, authority, proof).await?;
    if prior.is_some() {
        // Never even consult the current occupancy for an old release retry.
        tx.commit().await?;
        return Ok(Staging::Unchanged);
    }
    let active = sqlx::query(
        "SELECT character_id FROM phase_one_occupancies WHERE character_id = $1
         AND admission_record = $2 AND occupancy_generation = $3 FOR UPDATE",
    ).bind(row.character_id).bind(row.admission_record).bind(row.occupancy_generation)
        .fetch_optional(&mut *tx).await?;
    let current = active.and_then(|_| opening.frozen.release_match(proof.seat.identity.character));
    ensure!(matches!(proof.release_action(None, current), Ok(ReleaseAction::CompareAndRemove(_))),
        "phase-one release no longer owns occupancy");
    {
        let deleted = sqlx::query(
            "DELETE FROM phase_one_occupancies WHERE character_id = $1
             AND admission_record = $2 AND occupancy_generation = $3",
        ).bind(row.character_id).bind(row.admission_record).bind(row.occupancy_generation)
            .execute(&mut *tx).await?.rows_affected();
        ensure!(deleted == 1, "phase-one occupancy changed during release");
        sqlx::query(
            "INSERT INTO phase_one_releases (admission_record, character_id, occupancy_generation, close_record)
             VALUES ($1,$2,$3,$4)",
        ).bind(row.admission_record).bind(row.character_id).bind(row.occupancy_generation)
            .bind(sql_id(proof.close_record)?).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(Staging::Written)
}

/// The narrow release role sees only a limited proof and Game admission. No
/// terminal, progress read, Battle credentials or blanket ReleasePort grant.
pub(crate) struct ReleaseStore<'a> {
    pool: &'a PgPool,
    authority: &'a dyn ReleaseAuthority,
}

impl<'a> ReleaseStore<'a> {
    pub(crate) fn new(pool: &'a PgPool, authority: &'a dyn ReleaseAuthority) -> Self {
        Self { pool, authority }
    }

    pub(crate) async fn release_or_read(
        &self,
        proof: LimitedClosure,
    ) -> Result<PriorRelease, ReconcileError> {
        self.submit(proof).await.map_err(|_| ReconcileError::DependencyUnproven)
    }

    async fn submit(&self, proof: LimitedClosure) -> Result<PriorRelease> {
        let mut tx = self.pool.begin().await?;
        let action = stage_release(&mut tx, self.authority, proof).await?;
        let (record, close) = original_release(&mut tx, sql_id(proof.admission.admission_record)?)
            .await?.context("missing staged release")?;
        let expected = matched_release(proof, record, close)?;
        match action {
            Staging::Unchanged => tx.rollback().await?,
            Staging::Written => {
                if let Err(error) = tx.commit().await {
                    return self.read_back(proof, Some(expected)).await
                        .with_context(|| format!("unresolved phase-one release commit: {error}"));
                }
            }
        }
        self.read_back(proof, Some(expected)).await
    }

    /// Recovery after cancellation or a lost response is lookup only, even if
    /// the original is absent. It cannot remove occupancy or create a release.
    pub(crate) async fn resolve(&self, proof: LimitedClosure) -> Result<PriorRelease> {
        self.read_back(proof, None).await
    }

    async fn read_back(&self, proof: LimitedClosure, expected: Option<PriorRelease>) -> Result<PriorRelease> {
        let mut tx = self.pool.begin().await?;
        let (_, _, original) = authenticated_original(&mut tx, self.authority, proof).await?;
        let prior = original.context("release commitment not proven")?;
        ensure!(expected.is_none_or(|staged| staged == prior), "release readback changed");
        tx.rollback().await?;
        Ok(prior)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use backend_framework::{server_source::ServerSource, service_id::SERVICE_ID_BATTLE};
    use crate::domain::phase_one_evidence::{ReleaseVersion, RunBinding, SeatIdentity};
    use crate::tables::{CopyId, CopyTarget, Difficulty};

    #[test]
    fn readback_binds_original_occupancy_and_exact_closure() {
        let id = |n| NonZeroU64::new(n).unwrap();
        let proof = LimitedClosure {
            admission: AdmissionRef {
                binding: RunBinding {
                    key: OriginalRunKey { battle_id: 9, party_dungeon_id: 3 },
                    battle_source: ServerSource::new(SERVICE_ID_BATTLE, 4),
                    target: CopyTarget { copy: CopyId(101), difficulty: Difficulty::Normal },
                    release: ReleaseVersion { version: id(5), fingerprint: [1; 32] },
                    run_generation: id(7),
                },
                admission_record: id(8), inputs_digest: [3; 32],
            },
            seat: AdmissionSeat {
                identity: SeatIdentity { character: CharacterId(71), player_id: 7, slot: 0 },
                occupancy_generation: id(12),
            },
            close_record: id(16),
        };
        let prior = matched_release(proof, 19, 16).unwrap();
        assert_eq!(prior.release_record, id(19));
        assert!(matched_release(proof, 19, 17).is_err());
        assert!(matched_release(proof, 0, 16).is_err());
        let mut later = proof;
        later.seat.occupancy_generation = id(20);
        assert!(later.release_action(Some(prior), None).is_err());
    }
}
