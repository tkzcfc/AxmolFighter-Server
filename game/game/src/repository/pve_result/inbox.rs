use prost::Message;
use protocol::battle_internal::PhaseOneOriginals;

use super::*;
use crate::domain::phase_one_evidence::{BattleDecision, BattleSeal, GroupWrapUp, Received, Retained};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fact {
    Terminal,
    Seal,
    Wrap,
}

impl Fact {
    fn name(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Seal => "seal",
            Self::Wrap => "wrap",
        }
    }
}

/// Courier lookup contains only identifiers, never a proposed payload or ACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ItemKey {
    pub run: OriginalRunKey,
    pub generation: NonZeroU64,
    pub fact: Fact,
    pub original_record: NonZeroU64,
}

pub(crate) struct Delivery {
    pub key: ItemKey,
    pub opening: Opening,
    pub payload: Vec<u8>,
}

pub(crate) enum ReceivedFact {
    Terminal(Received<BattleDecision>),
    Seal(Received<BattleSeal>),
    Wrap(Received<GroupWrapUp>),
}

/// Independently published Game readback, not a Battle-side receipt. The
/// courier still has to compare the exact outbox item and prove its own commit.
pub(crate) struct PublishedItem {
    key: ItemKey,
    opening: Opening,
    payload: Vec<u8>,
    game_receipt: NonZeroU64,
    writer: i64,
    fact: ReceivedFact,
}

impl PublishedItem {
    pub(crate) fn key(&self) -> ItemKey { self.key }
    pub(crate) fn opening(&self) -> &Opening { &self.opening }
    pub(crate) fn payload(&self) -> &[u8] { &self.payload }
    pub(crate) fn game_receipt(&self) -> NonZeroU64 { self.game_receipt }
    pub(crate) fn fact(&self) -> &ReceivedFact { &self.fact }

    // Called only after checked_local has matched the stored opening, item,
    // writer and independent publication (including prove_zero for a seal).
    fn from_readback(delivery: Delivery, receipt_record: NonZeroU64, writer: i64, checked: Checked) -> Self {
        let fact = match checked {
            Checked::Terminal(original) => ReceivedFact::Terminal(Received { original, receipt_record }),
            Checked::Seal(original) => ReceivedFact::Seal(Received { original, receipt_record }),
            Checked::Wrap(original) => ReceivedFact::Wrap(Received { original, receipt_record }),
        };
        Self { key: delivery.key, opening: delivery.opening, payload: delivery.payload,
            game_receipt: receipt_record, writer, fact }
    }

    #[cfg(test)]
    pub(super) fn fixture(delivery: Delivery, receipt: NonZeroU64) -> Result<Self> {
        let checked = delivery.checked(delivery.key)?;
        Ok(Self::from_readback(delivery, receipt, 1, checked))
    }
}

#[async_trait::async_trait]
pub(crate) trait InboxAuthority: audit::Sealed + Sync {
    /// Formal transfer only. Authenticate the producer, durable admission and
    /// exact single-fact projection. Unknown write outcome is not absence.
    async fn transfer(&self, db: &mut PgConnection, key: ItemKey) -> Result<(Finding, Delivery)>;

    /// Independently prove the exact committed Game transaction and dependencies
    /// by key, including database lineage, writer fence and recovery guarantees.
    /// Return its receipt, writer XID and committed content, not Battle's pending
    /// payload. The XID is a locator and is not itself proof of commitment.
    async fn published(&self, db: &mut PgConnection, key: ItemKey)
        -> Result<(NonZeroU64, i64, Delivery)>;

    /// Revalidate the narrow service's independent durable Z audit for this exact
    /// opening, generation, original record, seat, frame and seal. Require the
    /// complete reachable generation/pickup coverage and no economic items in
    /// flight. Never infer this from final_entry, a relay bit or SQL visibility.
    /// No terminal, Z audit payload or private prefix is returned to Game.
    async fn prove_zero(&self, db: &mut PgConnection, seal: &Retained<BattleSeal>) -> Result<()>;
}

pub(super) enum Checked {
    Terminal(Retained<BattleDecision>),
    Seal(Retained<BattleSeal>),
    Wrap(Retained<GroupWrapUp>),
}

impl Delivery {
    pub(super) fn checked(&self, key: ItemKey) -> Result<Checked> {
        let (admission, _) = self.opening.parts()?;
        self.opening.frozen.check_create(&self.opening.create)
            .map_err(|error| anyhow::anyhow!("invalid phase-one delivery opening: {error:?}"))?;
        ensure!(self.key == key && admission.binding.key == key.run
            && admission.binding.run_generation == key.generation, "wrong phase-one delivery key");
        // result_store projections are canonical prost bytes. Decoding alone
        // would silently discard unknown fields and merged duplicate values.
        let raw = PhaseOneOriginals::decode(self.payload.as_slice())?;
        ensure!(raw.encode_to_vec() == self.payload, "noncanonical phase-one delivery");
        let data = wire::decode_originals(&self.opening.frozen, &self.payload)
            .map_err(|error| anyhow::anyhow!("invalid phase-one delivery: {error:?}"))?;
        ensure!(data.zero().is_none(), "private audit in phase-one delivery");
        let record = key.original_record;
        match (key.fact, data.decision(), data.seal(), data.wrap_up()) {
            (Fact::Terminal, Some(decision), None, None) => {
                Ok(Checked::Terminal(Retained { admission, record, fact: decision.clone() }))
            }
            (Fact::Seal, None, Some(fact), None) if fact.authority_record == record => {
                Ok(Checked::Seal(Retained { admission, record, fact }))
            }
            (Fact::Wrap, None, None, Some(fact)) if fact.authority_record == record => {
                Ok(Checked::Wrap(Retained { admission, record, fact }))
            }
            _ => anyhow::bail!("wrong, missing or mixed phase-one delivery fact"),
        }
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct InboxRow {
    admission_record: i64,
    original_record: Vec<u8>,
    receipt_record: i64,
    writer_xid: i64,
    original: Vec<u8>,
}

impl InboxRow {
    fn verify_original(&self, delivery: &Delivery) -> Result<()> {
        ensure!(self.admission_record == sql_id(delivery.opening.parts()?.0.admission_record)?
            && self.original_record == delivery.key.original_record.get().to_be_bytes()
            && self.original == delivery.payload, "conflicting phase-one original");
        Ok(())
    }

    pub(super) async fn load(db: &mut PgConnection, key: ItemKey) -> Result<Option<Self>> {
        let (battle, dungeon) = sql_key(key.run)?;
        Ok(sqlx::query_as(
            "SELECT * FROM phase_one_result_inbox WHERE battle_id = $1 AND party_dungeon_id = $2 AND fact = $3",
        ).bind(battle).bind(dungeon).bind(key.fact.name()).fetch_optional(db).await?)
    }

    /// Never treat an observed row as proof. It only pins the independent
    /// readback to the transaction/content seen before the writer completed.
    pub(super) fn matches(&self, key: ItemKey, item: &PublishedItem) -> Result<()> {
        ensure!(item.key == key && self.original_record == key.original_record.get().to_be_bytes()
            && self.receipt_record == sql_id(item.game_receipt)? && self.writer_xid == item.writer
            && self.admission_record == sql_id(item.opening.parts()?.0.admission_record)?
            && self.original == item.payload, "phase-one published item changed across transactions");
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn assert_readback_pinned(item: &PublishedItem) {
        let row = || Self {
            admission_record: sql_id(item.opening.parts().unwrap().0.admission_record).unwrap(),
            original_record: item.key.original_record.get().to_be_bytes().to_vec(),
            receipt_record: sql_id(item.game_receipt).unwrap(), writer_xid: item.writer,
            original: item.payload.clone(),
        };
        row().matches(item.key, item).unwrap();
        let mutations: &[fn(&mut Self)] = &[
            |r| r.admission_record += 1, |r| r.original_record.reverse(),
            |r| r.receipt_record += 1, |r| r.writer_xid += 1, |r| r.original.push(0),
        ];
        for mutate in mutations {
            let mut changed = row();
            mutate(&mut changed);
            assert!(changed.matches(item.key, item).is_err());
        }
        assert!(row().matches(ItemKey { fact: Fact::Wrap, ..item.key }, item).is_err());
    }
}

async fn checked_local(
    db: &mut PgConnection,
    authority: &dyn InboxAuthority,
    key: ItemKey,
    delivery: &Delivery,
    finding: Finding,
    published_writer: Option<i64>,
) -> Result<(Staging, Checked)> {
    let checked = delivery.checked(key)?;
    StoredOpening::load(db, key.run).await?.context("missing phase-one inbox admission")?
        .verify(&delivery.opening)?;
    if let Checked::Seal(seal) = &checked {
        authority.prove_zero(db, seal).await?;
    }
    let row = InboxRow::load(db, key).await?;
    let staging = reconcile(finding, row.as_ref().map(|row| row.receipt_record))?;
    if let Some(row) = row {
        row.verify_original(delivery)?;
        let writer = match published_writer {
            Some(writer) => writer,
            None => {
                let (receipt, writer, published) = authority.published(db, key).await?;
                ensure!(sql_id(receipt)? == row.receipt_record && published.key == key
                    && published.payload == row.original && published.opening.frozen == delivery.opening.frozen
                    && published.opening.create == delivery.opening.create,
                    "phase-one receipt differs from independent readback");
                writer
            }
        };
        ensure!(writer > 0 && writer == row.writer_xid, "phase-one receipt transaction mismatch");
    }
    Ok((staging, checked))
}

/// Independent per-fact staging. No receipt is returned even after successful
/// savepoint release. Missing seal or wrap never delays terminal acceptance.
pub(crate) async fn stage_delivery(
    outer: &mut Transaction<'_, Postgres>,
    authority: &dyn InboxAuthority,
    key: ItemKey,
) -> Result<Staging> {
    let mut tx = outer.begin().await?;
    let (battle, dungeon) = sql_key(key.run)?;
    let (finding, delivery) = authority.transfer(&mut tx, key).await?;
    let (staging, _) = checked_local(&mut tx, authority, key, &delivery, finding, None).await?;
    if staging == Staging::Written {
        // A conflicting insert loses the transaction, never replaces a receipt.
        let inserted: InboxRow = sqlx::query_as(
            "INSERT INTO phase_one_result_inbox
              (battle_id, party_dungeon_id, admission_record, fact, original_record, original)
              VALUES ($1,$2,$3,$4,$5,$6) RETURNING *",
        ).bind(battle).bind(dungeon).bind(sql_id(delivery.opening.parts()?.0.admission_record)?)
            .bind(key.fact.name()).bind(key.original_record.get().to_be_bytes().as_slice())
            .bind(&delivery.payload).fetch_one(&mut *tx).await?;
        inserted.verify_original(&delivery)?;
    }
    tx.commit().await?;
    Ok(staging)
}

/// Only after outer commit and independent durability proof. Never returns a
/// result merely because the courier reports a send or Game can see a row.
pub(crate) async fn read_received(
    tx: &mut Transaction<'_, Postgres>,
    authority: &dyn InboxAuthority,
    key: ItemKey,
) -> Result<PublishedItem> {
    sql_key(key.run)?;
    let (receipt_record, writer, delivery) = authority.published(tx, key).await?;
    let (_, checked) = checked_local(tx, authority, key, &delivery,
        Finding::DurableOriginal(receipt_record), Some(writer)).await?;
    Ok(PublishedItem::from_readback(delivery, receipt_record, writer, checked))
}
