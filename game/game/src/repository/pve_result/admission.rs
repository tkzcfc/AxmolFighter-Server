use super::*;
use crate::app::party::phase_one_admission::{
    AdmissionReadback, AuthorityDenial, CommittedClearReadback, IsolatedAdmissionAuthority,
    OpeningRequest, RuntimeInputs, verify_readback,
};
use crate::domain::phase_one_evidence::{ReleaseVersion, SeatIdentity};
use crate::player::{mainline::PersonalClear, phase_one_projection::{Publication, effective_history}};
use crate::tables::{CopyId, CopyTarget, Difficulty, PhaseOneAccess, PhaseOnePve};
use backend_framework::server_source::ServerSource;
use prost::Message;
use protocol::battle_internal::{PhaseOneDifficulty, PhaseOneOpening};
use sqlx::PgPool;

#[async_trait::async_trait]
pub(crate) trait AdmissionAuthority: audit::Sealed + Sync {
    /// Under this transaction authenticate the selected owner, producer, actual
    /// runtime inputs and rules. Require a positive serial root or exact durable
    /// tip/release (including the independent closure), and the published
    /// personal clear by its own commit record. Never pick a new seed, record,
    /// occupancy or prerequisite on retry. This is a proposed write or exact
    /// replay, NOT the post-commit IsolatedAdmissionAuthority readback.
    async fn proposal(
        &self,
        db: &mut PgConnection,
        request: &OpeningRequest,
    ) -> Result<(Finding, AdmissionReadback)>;
    /// Read only the exact committed admission and live original occupancy.
    /// Independently prove this commit, the full serial history, runtime grant,
    /// prerequisite and dependencies under the current owner and writer fence.
    /// A missing/uncertain result, superseded session or retired producer grant
    /// must return Err even if the same instance ID has since been registered.
    /// The request may be recovered from untrusted storage; never echo it as proof.
    async fn published(
        &self,
        db: &mut PgConnection,
        request: &OpeningRequest,
    ) -> Result<AdmissionReadback>;

    fn publication(&self) -> &dyn Publication;
}

/// Decode only a lookup candidate. The authenticated original must still pass
/// checked_opening and StoredOpening::verify (including the full wire history,
/// both generations and exact player spec) before anything leaves the store.
pub(super) fn recovery_candidate(
    row: &StoredOpening,
    player_id: i64,
    character: CharacterId,
    release: ReleaseVersion,
    rules: &PhaseOnePve,
) -> Result<OpeningRequest> {
    let raw = PhaseOneOpening::decode(row.opening.as_slice())?;
    ensure!(raw.encode_to_vec() == row.opening && raw.pvp == Some(false),
        "noncanonical stored phase-one opening");
    let run = raw.run.context("missing stored phase-one run")?;
    let create = raw.create.context("missing stored phase-one create")?;
    ensure!(row.player_id == player_id && row.character_id == character.0
        && run.player_id == Some(player_id) && run.character_id == Some(character.0)
        && run.admission_record == Some(positive(row.admission_record)?.get())
        && run.occupancy_generation == Some(positive(row.occupancy_generation)?.get()),
        "stored phase-one occupancy mismatch");
    ensure!(row.release_version == sql_id(release.version)? && row.release_fingerprint == release.fingerprint
        && run.release_version == Some(release.version.get())
        && run.release_fingerprint.as_deref() == Some(release.fingerprint.as_slice()),
        "stored phase-one admission outside current publication");
    ensure!(run.seed == Some(create.random_seed) && create.random_seed != 0
        && run.battle_id == Some(create.battle_id) && run.party_dungeon_id == Some(create.party_dungeon_id)
        && run.copy_id == Some(create.copy_id) && run.first_room == Some(create.room_id)
        && run.difficulty == Some(PhaseOneDifficulty::Normal as i32), "stored phase-one create mismatch");
    let target = CopyTarget { copy: CopyId(create.copy_id), difficulty: Difficulty::Normal };
    // The dependency target is not a wire field. Only the identical publication
    // can reconstruct it; the original clear and commit are checked separately.
    let required_clear = match rules.access(character.0, target, |_, _| false) {
        PhaseOneAccess::Open(_) => None,
        PhaseOneAccess::NeedsClear(required) => Some(required),
        PhaseOneAccess::NotConfigured => anyhow::bail!("unconfigured stored phase-one target"),
    };
    let digest = run.inputs_digest.as_deref().and_then(|bytes| bytes.try_into().ok())
        .context("invalid stored phase-one inputs")?;
    Ok(OpeningRequest {
        create, target, required_clear,
        source: ServerSource::new(run.battle_service.context("missing original battle service")?,
            run.battle_instance.context("missing original battle instance")?),
        observed_inputs: RuntimeInputs { release, digest },
        seat: SeatIdentity { player_id, character, slot: run.slot.context("missing original seat")? },
    })
}

pub(super) fn checked_opening(
    rules: &PhaseOnePve,
    request: &OpeningRequest,
    proposal: AdmissionReadback,
) -> Result<Opening> {
    let mut dependency = None;
    let access = rules.access(request.seat.character.0, request.target, |character, target| {
        dependency = Some(target);
        proposal.clear.is_some_and(|clear| clear.character.0 == character && clear.target == target)
    });
    let PhaseOneAccess::Open(entry) = access else { anyhow::bail!("phase-one target not open") };
    ensure!(entry.first_room.0 == request.create.room_id && dependency == request.required_clear
        && dependency == proposal.clear.map(|clear| clear.target), "wrong phase-one opening dependency");
    let isolated = verify_readback(rules, request.clone(), proposal)
        .map_err(|error| anyhow::anyhow!("invalid phase-one opening proposal: {error:?}"))?;
    let (frozen, create) = isolated.into_parts();
    Ok(Opening { frozen, create })
}

/// Only the published personal business projection is visible to this role.
/// Its commit reference is authenticated by the port, not inferred from a
/// receipt number or the presence of this SQL row.
async fn clear_reference(
    db: &mut PgConnection,
    player_id: i64,
    clear: Option<CommittedClearReadback>,
) -> Result<()> {
    let Some(clear) = clear else { return Ok(()) };
    ensure!(clear.target.difficulty == Difficulty::Normal, "unsupported personal clear difficulty");
    let (battle, dungeon) = sql_key(clear.original)?;
    sqlx::query(
        "SELECT c.admission_record FROM phase_one_personal_clears c
         JOIN phase_one_admissions a USING (admission_record, battle_id, party_dungeon_id,
             player_id, character_id, release_version, release_fingerprint)
         WHERE c.battle_id = $1 AND c.party_dungeon_id = $2 AND c.player_id = $3
           AND c.character_id = $4 AND c.copy_id = $5 AND c.difficulty = 'normal'
           AND c.release_version = $6 AND c.release_fingerprint = $7",
    ).bind(battle).bind(dungeon).bind(player_id).bind(clear.character.0).bind(clear.target.copy.0)
        .bind(sql_id(clear.release.version)?).bind(clear.release.fingerprint.as_slice())
        .fetch_one(db).await.context("unproven phase-one personal prerequisite")?;
    Ok(())
}

fn clear_ids(clear: Option<CommittedClearReadback>) -> Result<(Option<i64>, Option<i64>, Option<i64>)> {
    let Some(clear) = clear else { return Ok((None, None, None)) };
    let (battle, dungeon) = sql_key(clear.original)?;
    Ok((Some(battle), Some(dungeon), Some(sql_id(clear.commit_record)?)))
}

pub(super) fn verify_original(
    row: &StoredOpening, opening: &Opening, clear: Option<CommittedClearReadback>,
) -> Result<()> {
    row.verify(opening)?;
    ensure!(clear_ids(clear)? == (row.clear_battle_id, row.clear_party_dungeon_id, row.clear_commit_record),
        "changed phase-one clear reference");
    Ok(())
}

async fn require_tip(
    db: &mut PgConnection,
    character: CharacterId,
    history: AdmissionHistory,
    existing: Option<i64>,
) -> Result<()> {
    // Unique root and unique release successor form a chain. A missing
    // occupancy alone is never evidence of an authorized predecessor.
    match history {
        AdmissionHistory::FirstAdmission { .. } => {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM phase_one_admissions WHERE character_id = $1
                                 AND admission_record IS DISTINCT FROM $2)
                     OR EXISTS (SELECT 1 FROM phase_one_personal_clears WHERE character_id = $1
                                 AND admission_record IS DISTINCT FROM $2)",
            ).bind(character.0).bind(existing).fetch_one(db).await?;
            ensure!(!exists, "first admission contradicts personal history");
        }
        AdmissionHistory::AfterRelease(prior) => {
            let (battle, dungeon) = sql_key(prior.run)?;
            sqlx::query(
                "SELECT r.release_record FROM phase_one_releases r
                 JOIN phase_one_admissions a USING (admission_record, character_id, occupancy_generation)
                 WHERE r.character_id = $1 AND r.release_record = $2 AND r.close_record = $3
                   AND r.occupancy_generation = $4 AND a.battle_id = $5 AND a.party_dungeon_id = $6
                   AND a.release_version = $7 AND a.release_fingerprint = $8
                   AND NOT EXISTS (SELECT 1 FROM phase_one_admissions n WHERE n.previous_release = r.release_record
                                   AND n.admission_record IS DISTINCT FROM $9)",
            ).bind(character.0).bind(sql_id(prior.release_record)?).bind(sql_id(prior.close_record)?)
                .bind(sql_id(prior.occupancy_generation)?).bind(battle).bind(dungeon)
                .bind(sql_id(prior.release.version)?).bind(prior.release.fingerprint.as_slice()).bind(existing)
                .fetch_one(db).await.context("missing or stale phase-one predecessor")?;
        }
    }
    Ok(())
}

async fn validate_locked(
    tx: &mut Transaction<'_, Postgres>,
    publication: &dyn Publication,
    request: &OpeningRequest,
    proposal: &AdmissionReadback,
    finding: Finding,
) -> Result<(Staging, Opening)> {
    let owner = request.seat;
    ensure!(publication.release() == request.observed_inputs.release, "unpublished admission release");
    ensure!(publication.inputs_digest() == request.observed_inputs.digest, "unpublished admission inputs");
    let opening = checked_opening(publication.rules(), request, AdmissionReadback {
        opening: proposal.opening.clone(), ..*proposal
    })?;
    // Same dependency checks and projection as 1520, under the stronger owner
    // lock already held here. The clear reference must also name a specific win.
    let clears = effective_history(tx, publication, owner.player_id, owner.character).await?;
    if let Some(required) = request.required_clear {
        ensure!(clears.contains(&PersonalClear { character: owner.character, target: required }),
            "missing effective personal clear");
    }
    let (reference, seat) = opening.parts()?;
    let record = sql_id(reference.admission_record)?;
    let generation = sql_id(seat.occupancy_generation)?;
    let history = opening.frozen.opening().context("missing opening")?.history;
    clear_reference(tx, owner.player_id, proposal.clear).await?;
    let existing = StoredOpening::load(tx, request.key()).await?;
    let previous = existing.as_ref().map(|row| row.admission_record);
    let action = reconcile(finding, previous)?;
    require_tip(tx, owner.character, history, previous).await?;
    let active: Option<(i64, i64)> = sqlx::query_as(
        "SELECT admission_record, occupancy_generation FROM phase_one_occupancies
         WHERE character_id = $1 FOR UPDATE",
    ).bind(owner.character.0).fetch_optional(&mut **tx).await?;
    if let Some(row) = existing {
        verify_original(&row, &opening, proposal.clear)?;
        ensure!(active == Some((record, generation)), "old admission no longer holds occupancy");
        let released: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM phase_one_releases WHERE admission_record = $1)",
        ).bind(record).fetch_one(&mut **tx).await?;
        ensure!(!released, "released admission cannot reopen");
    } else {
        ensure!(active.is_none(), "phase-one character occupied");
    }
    Ok((action, opening))
}

pub(crate) async fn stage_admission(
    outer: &mut Transaction<'_, Postgres>,
    authority: &dyn AdmissionAuthority,
    request: &OpeningRequest,
) -> Result<Staging> {
    let mut tx = outer.begin().await?;
    let owner = request.seat;
    lock_owner(&mut tx, owner.player_id, owner.character).await?;
    let (finding, proposal) = authority.proposal(&mut tx, request).await?;
    let (action, opening) = validate_locked(&mut tx, authority.publication(), request, &proposal, finding).await?;
    if action == Staging::Written {
        let (reference, seat) = opening.parts()?;
        let record = sql_id(reference.admission_record)?;
        let generation = sql_id(seat.occupancy_generation)?;
        let history = opening.frozen.opening().context("missing opening")?.history;
        let dependency = clear_ids(proposal.clear)?;
        let (first, previous) = history_ids(history)?;
        let (battle, dungeon) = sql_key(request.key())?;
        let bytes = wire::encode_opening(&opening.frozen, &opening.create)
            .map_err(|error| anyhow::anyhow!("invalid frozen create: {error:?}"))?;
        sqlx::query(
            "INSERT INTO phase_one_admissions (admission_record, battle_id, party_dungeon_id,
             player_id, character_id, occupancy_generation, release_version, release_fingerprint,
             opening, first_record, previous_release, clear_battle_id, clear_party_dungeon_id, clear_commit_record)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)",
        ).bind(record).bind(battle).bind(dungeon).bind(owner.player_id).bind(owner.character.0)
            .bind(generation).bind(sql_id(reference.binding.release.version)?)
            .bind(reference.binding.release.fingerprint.as_slice()).bind(bytes).bind(first).bind(previous)
            .bind(dependency.0).bind(dependency.1).bind(dependency.2).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO phase_one_occupancies (character_id, admission_record, occupancy_generation)
             VALUES ($1,$2,$3)",
        ).bind(owner.character.0).bind(record).bind(generation).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(action)
}

/// The only result offered to the pre-Create boundary is a separate published
/// readback. No pool-only constructor and no automatic retry after uncertainty.
pub(crate) struct AdmissionStore<'a> {
    pool: &'a PgPool,
    authority: &'a dyn AdmissionAuthority,
}

impl<'a> AdmissionStore<'a> {
    pub(crate) fn new(pool: &'a PgPool, authority: &'a dyn AdmissionAuthority) -> Self {
        Self { pool, authority }
    }

    async fn submit(&self, request: &OpeningRequest) -> Result<AdmissionReadback> {
        let mut tx = self.pool.begin().await?;
        let action = stage_admission(&mut tx, self.authority, request).await?;
        let expected = StoredOpening::load(&mut tx, request.key()).await?
            .context("missing staged phase-one admission")?;
        match action {
            Staging::Unchanged => tx.rollback().await?,
            Staging::Written => {
                if let Err(error) = tx.commit().await {
                    return self.read_back(request, Some(&expected)).await
                        .with_context(|| format!("unresolved phase-one admission commit: {error}"));
                }
            }
        }
        self.read_back(request, Some(&expected)).await
    }

    /// After cancellation or an unknown commit, never allocate a new opening.
    /// This only validates the original and its still-live occupancy. It cannot
    /// authorize restarting a retired Battle producer or bypass enqueue checks.
    pub(crate) async fn resolve(&self, request: &OpeningRequest) -> Result<AdmissionReadback> {
        self.read_back(request, None).await
    }

    /// Restart without an in-memory request. A missing row is not a free slot.
    /// Locking reads require a regular PostgreSQL transaction; no writes are
    /// staged and it is always rolled back. This does not establish whether
    /// Create was sent, authorize resending it, or restore a Battle writer.
    pub(crate) async fn resolve_occupied(
        &self, player_id: i64, character: CharacterId,
    ) -> Result<AdmissionReadback> {
        let mut tx = self.pool.begin().await?;
        lock_owner(&mut tx, player_id, character).await?;
        let row: StoredOpening = sqlx::query_as(
            "SELECT a.* FROM phase_one_occupancies o
             JOIN phase_one_admissions a USING (character_id, admission_record, occupancy_generation)
             WHERE a.player_id = $1 AND o.character_id = $2 FOR UPDATE OF o",
        ).bind(player_id).bind(character.0).fetch_one(&mut *tx).await
            .context("unresolved phase-one occupancy")?;
        let publication = self.authority.publication();
        let request = recovery_candidate(&row, player_id, character, publication.release(), publication.rules())?;
        let published = self.published_locked(&mut tx, publication, &request, Some(&row)).await?;
        tx.rollback().await?;
        Ok(published)
    }

    async fn read_back(
        &self,
        request: &OpeningRequest,
        expected: Option<&StoredOpening>,
    ) -> Result<AdmissionReadback> {
        let mut tx = self.pool.begin().await?;
        lock_owner(&mut tx, request.seat.player_id, request.seat.character).await?;
        let published = self.published_locked(&mut tx, self.authority.publication(), request, expected).await?;
        tx.rollback().await?;
        Ok(published)
    }

    async fn published_locked(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        publication: &dyn Publication,
        request: &OpeningRequest,
        expected: Option<&StoredOpening>,
    ) -> Result<AdmissionReadback> {
        let published = self.authority.published(tx, request).await?;
        let (_, opening) = validate_locked(tx, publication, request,
            &published, Finding::DurableOriginal(published.admission_record)).await?;
        if let Some(expected) = expected {
            verify_original(expected, &opening, published.clear)?;
        }
        Ok(published)
    }
}

#[async_trait::async_trait]
impl IsolatedAdmissionAuthority for AdmissionStore<'_> {
    async fn authorize_and_read_back(
        &self,
        opening: &OpeningRequest,
    ) -> Result<AdmissionReadback, AuthorityDenial> {
        self.submit(opening).await.map_err(|_| AuthorityDenial::NotProven)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_uses_the_precreate_port_and_binds_the_clear_commit_not_only_the_run() {
        fn accepts<T: IsolatedAdmissionAuthority>() {}
        accepts::<AdmissionStore<'static>>();
        let id = |n| NonZeroU64::new(n).unwrap();
        let mut clear = CommittedClearReadback {
            character: CharacterId(7),
            target: CopyTarget { copy: CopyId(101), difficulty: Difficulty::Normal },
            release: ReleaseVersion { fingerprint: [3; 32], version: id(1) },
            original: OriginalRunKey { battle_id: 9, party_dungeon_id: 13 },
            commit_record: id(14),
        };
        let expected = clear_ids(Some(clear)).unwrap();
        assert_eq!(expected, (Some(9), Some(13), Some(14)));
        clear.commit_record = id(15);
        assert_ne!(clear_ids(Some(clear)).unwrap(), expected);
        assert_ne!(clear_ids(None).unwrap(), expected);
        clear.commit_record = id(u64::MAX);
        assert!(clear_ids(Some(clear)).is_err());
    }
}
