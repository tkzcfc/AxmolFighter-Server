//! Game projections after formal handoff. No Battle storage, legacy result,
//! release/close authority, FirstClear ordering or production adapter here.
//! A savepoint release (or even the outer SQL commit) is never a durable ACK.

use std::collections::HashSet;
use std::num::{NonZeroU32, NonZeroU64};

use anyhow::{Context, Result, ensure};
use backend_framework::service_id::SERVICE_ID_BATTLE;
use sqlx::{Acquire, PgConnection, Postgres, Transaction};

use super::{
    CharacterId, ExperienceGrant, PersonalClear, ThresholdCurve, decode_id, decode_u32,
    encode_id, progression, require_read_committed, write_progression,
};
use crate::domain::phase_one_evidence::{
    FinalLedgerEntry, OriginalRunKey, PendingSettlement, ReleaseVersion, VerifiedPersonalProgress,
};
use crate::player::reward::{ExperienceLine, ExperienceOrder, GrantPlan, OrderKey, OrderState};
use crate::player::reward::inputs::RewardInputs;
use crate::tables::{Difficulty, PhaseOnePve};

pub(crate) mod first_clear;

mod authority {
    pub trait Sealed {}
}

/// This boundary has NO non-test implementor. An audited adapter must bind
/// the actual database/transaction, approved inputs, release and dependency
/// durability, including after recovery. Never implement for an ordinary pool,
/// an arbitrary DTO, or an isolated sample against a live database.
#[async_trait::async_trait]
pub(crate) trait Publication: authority::Sealed + Sync {
    fn release(&self) -> ReleaseVersion;
    fn rules(&self) -> &PhaseOnePve;
    /// Manifest identity is independently authenticated, not taken from Lua.
    fn inputs_digest(&self) -> [u8; 32];
    fn reward_inputs(&self) -> Option<&RewardInputs>;

    /// Resolve the independently retained admission by original key, not a
    /// release label supplied by the SQL projection. This read-only authority
    /// must retain the original rules and manifest, not the current prices.
    fn original_publication(&self, key: OriginalRunKey) -> Result<&dyn Publication>;

    /// Independent durable findings, including all original dependencies, by
    /// run (one original seat) and, for the seal, its original character.
    /// None certifies absence under this exact key. Unknown, unavailable,
    /// conflicting or incomplete evidence is Err, never None. A handoff receipt
    /// alone proves neither projection, nor may a local SQL hit certify itself.
    async fn lookup_clear(
        &self,
        db: &mut PgConnection,
        key: OriginalRunKey,
    ) -> Result<Option<VerifiedPersonalProgress>>;

    async fn lookup_seal(
        &self,
        db: &mut PgConnection,
        key: OriginalRunKey,
        character: CharacterId,
    ) -> Result<Option<PendingSettlement>>;

    /// Independent read by original run and character, including the exact
    /// admission, clear, seal, frozen line and posted transition. None certifies
    /// absence; unknown is an error. Never require current write credentials.
    async fn published_experience(
        &self,
        db: &mut PgConnection,
        pending: &PendingSettlement,
    ) -> Result<Option<PublishedExperience>>;

    /// History is a read-only completeness check across releases, not a write
    /// permit. Each write requires a fresh absence finding for that projection
    /// and its original release and digest under the same fence. For an asset
    /// write this covers the immutable, approved reward AND threshold inputs,
    /// the exact committed clear/seal, original admission and serial history,
    /// and a fresh affirmative absence finding under the same write fence.
    /// Unavailable, unknown or unapproved must fail closed, not return Ok.
    async fn authorize(&self, db: &mut PgConnection, action: Dependency<'_>) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PublishedExperience {
    pub pending: PendingSettlement,
    pub order: ExperienceOrder,
    pub grant: ExperienceGrant,
}

impl dyn Publication + '_ {
    async fn published_clear(
        &self,
        db: &mut PgConnection,
        key: OriginalRunKey,
    ) -> Result<VerifiedPersonalProgress> {
        self.lookup_clear(db, key).await?.context("unpublished phase-one clear")
    }

    /// Mainline only needs the independently bound threshold source.
    pub(crate) fn curve(&self) -> Option<&ThresholdCurve> {
        self.reward_inputs()?.curve(self.release(), self.inputs_digest()).ok()
    }

    fn fixed_order(&self, pending: &PendingSettlement) -> Result<(ExperienceOrder, &ThresholdCurve)> {
        let admission = pending.progress().admission();
        ensure!(admission.binding.release == self.release() && admission.inputs_digest == self.inputs_digest(),
            "wrong original XP release or inputs");
        let inputs = self.reward_inputs().context("missing fixed XP inputs")?;
        let order = inputs.fixed_order(pending)?;
        let curve = inputs.curve(admission.binding.release, admission.inputs_digest)?;
        Ok((order, curve))
    }
}

pub(crate) enum Dependency<'a> {
    Clear(&'a VerifiedPersonalProgress),
    Seal(&'a PendingSettlement),
    History { player_id: i64, character: CharacterId },
    StageExperience { pending: &'a PendingSettlement, order: ExperienceOrder },
}

#[must_use = "neither staged nor replayed data proves durable commitment"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Projection<T> {
    Staged(T),
    Replay(T),
}

// Match the opening and inbox's full-width unsigned values byte for byte.
// Only Game's own SQL identities go through encode_id's signed range check.
fn original_bytes(value: NonZeroU64) -> Vec<u8> {
    value.get().to_be_bytes().to_vec()
}

// Exact projection of the domain's positive one-seat victory. The referenced
// immutable admission/terminal remain in the separate authenticated domains.
#[derive(sqlx::FromRow, Debug, PartialEq, Eq)]
struct ClearRow {
    battle_id: i64,
    party_dungeon_id: i64,
    player_id: i64,
    character_id: i64,
    slot: i32,
    source_service: i64,
    source_instance: i32,
    run_generation: Vec<u8>,
    release_version: i64,
    release_fingerprint: Vec<u8>,
    inputs_digest: Vec<u8>,
    admission_record: i64,
    terminal_record: Vec<u8>,
    receipt_record: i64,
    copy_id: i32,
    difficulty: String,
    lock_frame: Vec<u8>,
}

impl ClearRow {
    fn checked(progress: &VerifiedPersonalProgress, publication: &dyn Publication) -> Result<Self> {
        let binding = progress.parts().0;
        ensure!(binding.release == publication.release(), "phase-one release mismatch");
        ensure!(progress.admission().inputs_digest == publication.inputs_digest(),
            "phase-one admission input digest mismatch");
        ensure!(publication.rules().contains(binding.target), "unpublished phase-one target");
        Self::original(progress)
    }

    fn original(progress: &VerifiedPersonalProgress) -> Result<Self> {
        let (binding, seat, frame) = progress.parts();
        let admission = progress.admission();
        ensure!(admission.binding == binding, "phase-one admission mismatch");
        ensure!(binding.battle_source.service_id == SERVICE_ID_BATTLE
            && binding.battle_source.instance_id >= 0, "invalid phase-one producer");
        ensure!(binding.key.battle_id > 0 && frame > 0 && seat.slot == 0
            && seat.character.0 > 0 && seat.player_id > 0, "invalid phase-one original seat");
        ensure!(binding.target.difficulty == Difficulty::Normal && binding.target.copy.0 > 0,
            "invalid phase-one target");
        ensure!(binding.release.fingerprint != [0; 32] && admission.inputs_digest != [0; 32],
            "missing phase-one input binding");
        Ok(Self {
            battle_id: i64::from(binding.key.battle_id),
            party_dungeon_id: encode_id(NonZeroU64::new(binding.key.party_dungeon_id)
                .context("zero party dungeon ID")?)?,
            player_id: seat.player_id,
            character_id: seat.character.0,
            slot: seat.slot,
            source_service: i64::from(binding.battle_source.service_id),
            source_instance: binding.battle_source.instance_id,
            run_generation: original_bytes(binding.run_generation),
            release_version: encode_id(binding.release.version)?,
            release_fingerprint: binding.release.fingerprint.to_vec(),
            inputs_digest: admission.inputs_digest.to_vec(),
            admission_record: encode_id(admission.admission_record)?,
            terminal_record: original_bytes(progress.terminal_record()),
            receipt_record: encode_id(progress.receipt_record())?,
            copy_id: binding.target.copy.0,
            difficulty: "normal".into(),
            lock_frame: frame.to_be_bytes().to_vec(),
        })
    }

    async fn lock_owner(&self, db: &mut PgConnection) -> Result<(i32, i64)> {
        require_read_committed(db).await?;
        Ok(sqlx::query_as(
            "SELECT level, exp FROM characters WHERE player_id = $1 AND id = $2 FOR UPDATE",
        )
        .bind(self.player_id)
        .bind(self.character_id)
        .fetch_one(db)
        .await?)
    }

    async fn visible(&self, db: &mut PgConnection) -> Result<Option<Self>> {
        Ok(sqlx::query_as(
            "SELECT * FROM phase_one_personal_clears WHERE battle_id = $1 AND party_dungeon_id = $2",
        )
        .bind(self.battle_id)
        .bind(self.party_dungeon_id)
        .fetch_optional(db)
        .await?)
    }

    fn history_entry(
        &self,
        player_id: i64,
        character: CharacterId,
        published: &VerifiedPersonalProgress,
        original: &dyn Publication,
    ) -> Result<PersonalClear> {
        ensure!(self.player_id == player_id && self.character_id == character.0
            && *self == Self::checked(published, original)?,
            "phase-one history does not match published original");
        Ok(PersonalClear { character, target: published.parts().0.target })
    }
}

/// The requested original, SQL projection and independent readback must agree.
/// A one-sided miss could be a lost commit, not permission to retry the write.
fn reconcile_projection<Row: Eq, Original: Eq>(
    expected_row: &Row,
    visible: Option<&Row>,
    expected_original: &Original,
    published: Option<&Original>,
) -> Result<bool> {
    match (visible, published) {
        (None, None) => Ok(false),
        (Some(row), Some(original)) if row == expected_row && original == expected_original => Ok(true),
        _ => anyhow::bail!("conflicting or unresolved phase-one projection"),
    }
}

impl dyn Publication + '_ {
    /// No lock upgrade, price access, write authorization or insert on recovery.
    pub(crate) async fn recover_clear(
        &self,
        db: &mut PgConnection,
        progress: &VerifiedPersonalProgress,
    ) -> Result<bool> {
        let original = self.original_publication(progress.parts().0.key)?;
        Ok(original.read_clear(db, progress).await?.is_some())
    }

    // Pin one original publication for the whole dependency chain.
    async fn read_clear(
        &self,
        db: &mut PgConnection,
        progress: &VerifiedPersonalProgress,
    ) -> Result<Option<ClearRow>> {
        let row = ClearRow::checked(progress, self)?;
        sqlx::query("SELECT id FROM characters WHERE player_id = $1 AND id = $2")
            .bind(row.player_id).bind(row.character_id).fetch_one(&mut *db).await?;
        let visible = row.visible(db).await?;
        let published = self.lookup_clear(db, progress.parts().0.key).await?;
        let confirmed = reconcile_projection(&row, visible.as_ref(), progress, published.as_ref())?;
        Ok(confirmed.then_some(row))
    }
}

/// Idempotent by original run, not by mutable party membership or target.
/// Repeated wins remain independently attributable. Missing seal does not
/// block the personal clear; settlement never creates or repairs a clear.
pub(crate) async fn stage_clear(
    outer: &mut Transaction<'_, Postgres>,
    publication: &dyn Publication,
    progress: &VerifiedPersonalProgress,
) -> Result<Projection<()>> {
    let mut tx = outer.begin().await?;
    if publication.recover_clear(&mut tx, progress).await? {
        tx.rollback().await?;
        return Ok(Projection::Replay(()));
    }
    let row = ClearRow::original(progress)?;
    row.lock_owner(&mut tx).await?;
    if publication.recover_clear(&mut tx, progress).await? {
        tx.rollback().await?;
        return Ok(Projection::Replay(()));
    }
    let row = ClearRow::checked(progress, publication)?;
    publication.authorize(&mut tx, Dependency::Clear(progress)).await?;
    let inserted = sqlx::query(
        "INSERT INTO phase_one_personal_clears (
            battle_id, party_dungeon_id, player_id, character_id, slot, source_service,
            source_instance, run_generation, release_version, release_fingerprint,
            inputs_digest, admission_record, terminal_record, receipt_record, copy_id, difficulty, lock_frame
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)",
    )
    .bind(row.battle_id).bind(row.party_dungeon_id).bind(row.player_id).bind(row.character_id)
    .bind(row.slot).bind(row.source_service).bind(row.source_instance).bind(&row.run_generation)
    .bind(row.release_version).bind(&row.release_fingerprint).bind(&row.inputs_digest)
    .bind(row.admission_record).bind(&row.terminal_record).bind(row.receipt_record).bind(row.copy_id)
    .bind(&row.difficulty).bind(&row.lock_frame)
    .execute(&mut *tx).await?.rows_affected();
    ensure!(inserted == 1 && row.visible(&mut tx).await?.as_ref() == Some(&row),
        "missing or inconsistent staged phase-one clear");
    tx.commit().await?;
    Ok(Projection::Staged(()))
}

async fn lock_history_owner(
    db: &mut PgConnection,
    player_id: i64,
    character: CharacterId,
) -> Result<()> {
    ensure!(player_id > 0 && character.0 > 0, "invalid phase-one history owner");
    require_read_committed(db).await?;
    sqlx::query("SELECT id FROM characters WHERE player_id = $1 AND id = $2 FOR SHARE")
        .bind(player_id).bind(character.0).fetch_one(db).await?;
    Ok(())
}

/// Exact eligible personal history for the mainline facts and dungeon access
/// predicate. A dependency failure is an error, never an empty history.
pub(crate) async fn effective_history(
    tx: &mut Transaction<'_, Postgres>,
    publication: &dyn Publication,
    player_id: i64,
    character: CharacterId,
) -> Result<HashSet<PersonalClear>> {
    lock_history_owner(tx, player_id, character).await?;
    publication.authorize(tx, Dependency::History { player_id, character }).await?;
    let rows: Vec<ClearRow> = sqlx::query_as(
        "SELECT * FROM phase_one_personal_clears WHERE character_id = $1
         ORDER BY battle_id, party_dungeon_id",
    )
    .bind(character.0).fetch_all(&mut **tx).await?;
    let mut history = HashSet::new();
    for row in rows {
        let key = OriginalRunKey {
            battle_id: decode_u32(row.battle_id)?.get(),
            party_dungeon_id: decode_id(row.party_dungeon_id)?.get(),
        };
        let original = publication.original_publication(key)?;
        let published = original.published_clear(tx, key).await?;
        history.insert(row.history_entry(player_id, character, &published, original)?);
    }
    Ok(history)
}

impl super::LockedRequest<'_> {
    /// Call after `lookup` reports a new operation. This avoids taking a
    /// shared lock first and then upgrading it for a concurrent submission.
    pub(crate) async fn effective_history(
        &mut self,
        publication: &dyn Publication,
    ) -> Result<HashSet<PersonalClear>> {
        effective_history(&mut self.tx, publication, self.player_id, self.character).await
    }
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct SealRow {
    seal_record: Vec<u8>,
    seal_receipt: i64,
    seal_frame: Vec<u8>,
    final_entry: i64,
}

impl SealRow {
    fn checked(pending: &PendingSettlement) -> Result<Self> {
        let (binding, seat, frame) = pending.progress().parts();
        let seal = pending.seal().original();
        ensure!(seal.binding == binding && seal.fact.seat == seat && seal.fact.frame >= frame,
            "phase-one seal does not match personal clear");
        let FinalLedgerEntry::AuthorizedZero { authority_record } = seal.fact.final_entry;
        Ok(Self {
            seal_record: original_bytes(authority_record),
            seal_receipt: encode_id(pending.seal_receipt())?,
            seal_frame: seal.fact.frame.to_be_bytes().to_vec(),
            final_entry: 0,
        })
    }

    async fn visible(db: &mut PgConnection, row: &ClearRow) -> Result<Option<Self>> {
        Ok(sqlx::query_as(
            "SELECT seal_record, seal_receipt, seal_frame, final_entry FROM phase_one_personal_seals
             WHERE battle_id = $1 AND party_dungeon_id = $2 AND character_id = $3",
        )
        .bind(row.battle_id).bind(row.party_dungeon_id).bind(row.character_id)
        .fetch_optional(db).await?)
    }
}

impl dyn Publication + '_ {
    pub(crate) async fn recover_seal(
        &self,
        db: &mut PgConnection,
        pending: &PendingSettlement,
    ) -> Result<bool> {
        let original = self.original_publication(pending.progress().parts().0.key)?;
        Ok(original.read_seal(db, pending).await?.is_some())
    }

    async fn read_seal(
        &self,
        db: &mut PgConnection,
        pending: &PendingSettlement,
    ) -> Result<Option<ClearRow>> {
        let progress = pending.progress();
        let row = self.read_clear(db, progress).await?.context("phase-one seal requires a published clear")?;
        let (binding, seat, _) = progress.parts();
        let seal = SealRow::checked(pending)?;
        let visible = SealRow::visible(db, &row).await?;
        let published = self.lookup_seal(db, binding.key, seat.character).await?;
        let confirmed = reconcile_projection(&seal, visible.as_ref(), pending, published.as_ref())?;
        Ok(confirmed.then_some(row))
    }
}

/// Keep the authorized zero separate from XP so a missing curve cannot erase
/// a seal or let a different seal replace it on a later attempt.
pub(crate) async fn stage_seal(
    outer: &mut Transaction<'_, Postgres>,
    publication: &dyn Publication,
    pending: &PendingSettlement,
) -> Result<Projection<()>> {
    let mut tx = outer.begin().await?;
    if publication.recover_seal(&mut tx, pending).await? {
        tx.rollback().await?;
        return Ok(Projection::Replay(()));
    }
    let row = ClearRow::original(pending.progress())?;
    row.lock_owner(&mut tx).await?;
    if publication.recover_seal(&mut tx, pending).await? {
        tx.rollback().await?;
        return Ok(Projection::Replay(()));
    }
    let row = ClearRow::checked(pending.progress(), publication)?;
    let seal = SealRow::checked(pending)?;
    publication.authorize(&mut tx, Dependency::Seal(pending)).await?;
    let inserted = sqlx::query(
        "INSERT INTO phase_one_personal_seals
            (battle_id, party_dungeon_id, character_id, seal_record, seal_receipt, seal_frame, final_entry)
          VALUES ($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(row.battle_id).bind(row.party_dungeon_id).bind(row.character_id)
    .bind(&seal.seal_record).bind(seal.seal_receipt).bind(&seal.seal_frame).bind(seal.final_entry)
    .execute(&mut *tx).await?.rows_affected();
    ensure!(inserted == 1 && SealRow::visible(&mut tx, &row).await?.as_ref() == Some(&seal),
        "missing or inconsistent staged phase-one seal");
    tx.commit().await?;
    Ok(Projection::Staged(()))
}

fn configured_line(
    order: ExperienceOrder,
    character: CharacterId,
    run: OriginalRunKey,
    release: ReleaseVersion,
) -> Result<(NonZeroU32, NonZeroU32)> {
    ensure!(order.key() == (OrderKey::DungeonFixed { character, run })
        && order.version() == release.version, "phase-one order binding mismatch");
    let ExperienceLine::Configured { reward_id, line_id } = order.line() else {
        anyhow::bail!("phase-one fixed order requires a configured line");
    };
    Ok((reward_id, line_id))
}

#[derive(sqlx::FromRow)]
struct PostedLine {
    reward_id: i64,
    line_id: i64,
    order_version: i64,
    amount: i64,
    level_before: i32,
    exp_before: i64,
    level_after: i32,
    exp_after: i64,
}

impl PostedLine {
    fn original(&self, character: CharacterId, key: OriginalRunKey) -> Result<OrderState> {
        let amount = decode_u32(self.amount)?;
        let before = progression(self.level_before, self.exp_before)?;
        let after = progression(self.level_after, self.exp_after)?;
        // A level crossing consumes at least one point from this grant per
        // level. Check that invariant without recalculating at today's prices.
        let total = self.exp_before.checked_add(self.amount).context("invalid posted XP sum")?;
        ensure!(if self.level_before == self.level_after {
            self.exp_after == total
        } else {
            self.level_after > self.level_before && self.exp_after < self.amount
                && i64::from(self.level_after) - i64::from(self.level_before) <= self.amount - self.exp_after
        }, "invalid posted XP transition");
        let order = ExperienceOrder::dungeon_fixed(
            character, key, decode_id(self.order_version)?, decode_u32(self.reward_id)?,
            decode_u32(self.line_id)?, amount,
        )?;
        Ok(OrderState::Committed(order, ExperienceGrant { amount, before, after }))
    }
}

fn reconcile_experience(
    pending: &PendingSettlement,
    visible: Option<&PostedLine>,
    published: Option<&PublishedExperience>,
) -> Result<Option<ExperienceGrant>> {
    let (line, original) = match (visible, published) {
        (None, None) => return Ok(None),
        (Some(line), Some(original)) => (line, original),
        _ => anyhow::bail!("unresolved phase-one XP original"),
    };
    ensure!(&original.pending == pending, "conflicting phase-one settlement evidence");
    let (run, seat, _) = pending.progress().parts();
    configured_line(original.order, seat.character, run.key, run.release)?;
    let state = line.original(seat.character, run.key)?;
    let before = original.grant.before;
    let plan = original.order.plan(state, seat.character, before.level.get(), before.exp.get(), None)?;
    ensure!(plan == GrantPlan::Replay(original.grant), "conflicting phase-one XP receipt");
    Ok(Some(original.grant))
}

impl dyn Publication + '_ {
    /// Read-only recovery after an uncertain commit. Works in a READ ONLY
    /// transaction; even certified absence never triggers a write here.
    pub(crate) async fn recover_experience(
        &self,
        db: &mut PgConnection,
        pending: &PendingSettlement,
    ) -> Result<Option<ExperienceGrant>> {
        let key = pending.progress().parts().0.key;
        let original = self.original_publication(key)?;
        let row = original.read_seal(db, pending).await?.context("phase-one XP requires a published seal")?;
        let visible: Option<PostedLine> = sqlx::query_as(
            "SELECT reward_id, line_id, order_version, amount, level_before, exp_before, level_after, exp_after
             FROM phase_one_stage_exp_grants WHERE battle_id = $1 AND party_dungeon_id = $2 AND character_id = $3",
        )
        .bind(row.battle_id).bind(row.party_dungeon_id).bind(row.character_id)
        .fetch_optional(&mut *db).await?;
        let published = original.published_experience(db, pending).await?;
        reconcile_experience(pending, visible.as_ref(), published.as_ref())
    }
}

/// No amount comes from the caller or from an original result. The published
/// rule set must be the one bound to this run, not today's live stage table.
pub(crate) async fn stage_experience(
    outer: &mut Transaction<'_, Postgres>,
    publication: &dyn Publication,
    pending: &PendingSettlement,
) -> Result<Projection<ExperienceGrant>> {
    let mut tx = outer.begin().await?;
    if let Some(grant) = publication.recover_experience(&mut tx, pending).await? {
        tx.rollback().await?;
        return Ok(Projection::Replay(grant));
    }
    let row = ClearRow::original(pending.progress())?;
    let (level, exp) = row.lock_owner(&mut tx).await?;
    // READ COMMITTED may have waited for another posting on this character.
    // Re-read under its lock before touching any new-write inputs or authority.
    if let Some(grant) = publication.recover_experience(&mut tx, pending).await? {
        tx.rollback().await?;
        return Ok(Projection::Replay(grant));
    }
    let row = ClearRow::checked(pending.progress(), publication)?;
    let character = CharacterId(row.character_id);
    let binding = pending.progress().parts().0;
    let (order, curve) = publication.fixed_order(pending)?;
    let (reward_id, line_id) = configured_line(order, character, binding.key, binding.release)?;
    let GrantPlan::Post(grant) = order.plan(OrderState::Pending(order), character, level, exp, Some(curve))? else {
        anyhow::bail!("unexpected phase-one XP replay while planning new order");
    };
    publication.authorize(&mut tx, Dependency::StageExperience { pending, order }).await?;
    write_progression(&mut tx, row.player_id, character, grant).await?;
    let inserted = sqlx::query(
        "INSERT INTO phase_one_stage_exp_grants
           (battle_id, party_dungeon_id, character_id, reward_id, line_id, order_version, amount,
            level_before, exp_before, level_after, exp_after)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(row.battle_id).bind(row.party_dungeon_id).bind(row.character_id)
    .bind(i64::from(reward_id.get())).bind(i64::from(line_id.get())).bind(encode_id(order.version())?)
    .bind(i64::from(grant.amount.get())).bind(grant.before.level.get()).bind(grant.before.exp.get())
    .bind(grant.after.level.get()).bind(grant.after.exp.get())
    .execute(&mut *tx).await?;
    ensure!(inserted.rows_affected() == 1, "missing phase-one settlement receipt");
    tx.commit().await?;
    Ok(Projection::Staged(grant))
}

#[cfg(test)]
mod tests;
