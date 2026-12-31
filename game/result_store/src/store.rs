use prost::Message;
use sqlx::{Postgres, Transaction};

use super::*;
use checks::{decode, require};

type Tx = Transaction<'static, Postgres>;
const CLOSE: i16 = 4;
const FACTS: [Fact; 3] = [Fact::Terminal, Fact::Seal, Fact::Wrap];

impl Run {
    fn battle(self) -> i64 { i64::from(self.battle_id) }
    fn dungeon(self) -> Vec<u8> { self.party_dungeon_id.get().to_be_bytes().to_vec() }
}

impl History {
    fn original(&self, kind: Fact) -> Result<&Original> {
        self.originals.iter().find(|row| row.fact == kind).ok_or(Error::NotReady)
    }
}

async fn xid(tx: &mut Tx) -> Result<i64> {
    Ok(sqlx::query_scalar("SELECT txid_current()").fetch_one(&mut **tx).await?)
}

// READ COMMITTED plus a separate statement AFTER acquiring the common row lock
// is intentional: see the previous lock owner's committed fence and outbox.
async fn load(tx: &mut Tx, run: Run, through: i16) -> Result<History> {
    let (generation, encoded, opening_xid): (Vec<u8>, Vec<u8>, i64) = sqlx::query_as(
        "SELECT generation, opening, writer_xid FROM battle_evidence.runs
         WHERE battle_id = $1 AND dungeon = $2 FOR UPDATE",
    ).bind(run.battle()).bind(run.dungeon()).fetch_optional(&mut **tx).await?.ok_or(Error::NotReady)?;
    if generation != run.generation.get().to_be_bytes() {
        return Err(Error::Denied);
    }
    let disputed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM battle_evidence.disputes WHERE battle_id = $1 AND dungeon = $2)",
    ).bind(run.battle()).bind(run.dungeon()).fetch_one(&mut **tx).await?;
    if disputed { return Err(Error::Conflict); }
    let opening = decode(&encoded)?;
    let frozen = checks::opening(run, &opening)?;
    type Row = (i16, i64, i64, Vec<u8>, Option<Vec<u8>>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT kind, record, writer_xid, body, outbox FROM battle_evidence.originals
         WHERE battle_id = $1 AND dungeon = $2 AND kind <= $3 ORDER BY kind",
    ).bind(run.battle()).bind(run.dungeon()).bind(through).fetch_all(&mut **tx).await?;
    let mut originals: Vec<Original> = Vec::new();
    let mut fence = None;
    for (kind, record, xid, bytes, outbox) in rows {
        require(kind == originals.len() as i16 + 1 && record > 0 && xid > 0)?;
        if kind == CLOSE {
            // Closure binds the exact wrap prefix; each immutable prior record
            // and outbox has already been reloaded and compared in this lock.
            require(outbox.is_none() && originals.last().is_some_and(|last| last.body.encode_to_vec() == bytes))?;
            fence = Some(Fence { record, xid });
            continue;
        }
        let fact = *FACTS.get(originals.len()).ok_or(Error::Invalid)?;
        let body = decode(&bytes)?;
        checks::fact(frozen, fact, &body)?;
        require(originals.last().is_none_or(|previous| checks::extends(&previous.body, &body)))?;
        let outbox = outbox.ok_or(Error::Invalid)?;
        require(outbox == checks::projection(fact, &body))?;
        let row_id = record;
        let record = match fact {
            Fact::Terminal => u64::try_from(row_id).ok(),
            Fact::Seal => body.seal.as_ref().and_then(|seal| seal.authority_record),
            Fact::Wrap => body.wrap_up.as_ref().and_then(|wrap| wrap.authority_record),
        }.and_then(NonZeroU64::new).ok_or(Error::Invalid)?;
        originals.push(Original { fact, record, row_id, xid, body, outbox });
    }
    Ok(History { run, opening, opening_xid, originals, fence })
}

async fn append(tx: &mut Tx, run: Run, kind: i16, bytes: &[u8], outbox: Option<Vec<u8>>) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO battle_evidence.originals (battle_id, dungeon, kind, body, outbox)
         VALUES ($1,$2,$3,$4,$5) RETURNING record",
    ).bind(run.battle()).bind(run.dungeon()).bind(kind).bind(bytes).bind(outbox)
        .fetch_one(&mut **tx).await?)
}

async fn dispute<T>(mut tx: Tx, run: Run, bytes: &[u8]) -> Result<T> {
    sqlx::query("INSERT INTO battle_evidence.disputes (battle_id, dungeon, disputed) VALUES ($1,$2,$3)")
        .bind(run.battle()).bind(run.dungeon()).bind(bytes).execute(&mut *tx).await?;
    tx.commit().await?;
    Err(Error::Conflict)
}

async fn receipt(tx: &mut Tx, original: i64) -> Result<Option<Receipt>> {
    let row: Option<(Vec<u8>, i64)> = sqlx::query_as(
        "SELECT game_receipt, writer_xid FROM battle_evidence.receipts WHERE original = $1",
    ).bind(original).fetch_optional(&mut **tx).await?;
    row.map(|(bytes, xid)| {
        let id = u64::from_be_bytes(bytes.try_into().map_err(|_| Error::Invalid)?);
        Ok(Receipt { original_row_id: original, game_receipt: NonZeroU64::new(id).ok_or(Error::Invalid)?, xid })
    }).transpose()
}

impl Store {
    pub(crate) async fn authorize(&self, context: &[u8], run: Run, access: Access) -> Result<()> {
        let grant = self.identity.authorize(context, run, access).await.map_err(|_| Error::Denied)?;
        checks::permission(grant, run, access)?;
        require(run.battle_id != 0)
    }

    async fn begin(&self, context: &[u8], run: Run, access: Access) -> Result<Tx> {
        self.authorize(context, run, access).await?;
        Ok(self.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?)
    }

    async fn prove(&self, history: &History, received: Option<&Receipt>) -> Result<()> {
        let proven = self.durability.prove(history, received).await.map_err(|_| Error::Unproven)?;
        checks::proof_matches(history, received, &proven)
    }

    /// Mirror only the independently committed original. This command cannot
    /// create an admission, grant a live writer or change an existing generation.
    pub async fn mirror(&self, context: &[u8], run: Run) -> Result<()> {
        self.authorize(context, run, Access::AdmissionMirror).await?;
        let opening = self.authority.admission(run).await?;
        checks::opening(run, &opening)?;
        let mut tx = self.begin(context, run, Access::AdmissionMirror).await?;
        let bytes = opening.encode_to_vec();
        let inserted: Option<i64> = sqlx::query_scalar(
            "INSERT INTO battle_evidence.runs (battle_id, dungeon, generation, opening)
             VALUES ($1,$2,$3,$4) ON CONFLICT (battle_id,dungeon) DO NOTHING RETURNING writer_xid",
        ).bind(run.battle()).bind(run.dungeon()).bind(run.generation.get().to_be_bytes().to_vec())
            .bind(&bytes).fetch_optional(&mut *tx).await?;
        if inserted.is_some() {
            tx.commit().await?;
            tx = self.begin(context, run, Access::AdmissionMirror).await?;
        }
        let chain = load(&mut tx, run, 0).await?;
        if chain.opening != opening || inserted.is_some_and(|id| chain.opening_xid != id) {
            return dispute(tx, run, &bytes).await;
        }
        self.prove(&chain, None).await?;
        tx.rollback().await?;
        Ok(())
    }

    /// Readback only. The independent admission consumer still has to enforce
    /// one-time use, ownership and the live generation before any simulation.
    pub async fn battle_opening(&self, context: &[u8], run: Run) -> Result<PhaseOneOpening> {
        let mut tx = self.begin(context, run, Access::BattleOpening).await?;
        let chain = load(&mut tx, run, 0).await?;
        self.prove(&chain, None).await?;
        tx.rollback().await?;
        Ok(chain.opening)
    }

    /// Submit exactly one new fact and its outbox, or verify an identical
    /// retained prefix. A replay never enters the live writer authorization path.
    pub async fn retain(
        &self, context: &[u8], run: Run, kind: Fact, body: &PhaseOneOriginals,
    ) -> Result<NonZeroU64> {
        let access = Access::BattleSubmit(kind);
        let mut tx = self.begin(context, run, access).await?;
        let chain = load(&mut tx, run, CLOSE).await?;
        let frozen = checks::opening(run, &chain.opening)?;
        checks::fact(frozen, kind, body)?;
        let bytes = body.encode_to_vec();
        if let Ok(original) = chain.original(kind) {
            if &original.body != body { return dispute(tx, run, &bytes).await; }
            // A later unresolved seal/close must not revoke a proven terminal.
            let prefix = load(&mut tx, run, kind as i16).await?;
            self.prove(&prefix, None).await?;
            tx.rollback().await?;
            return Ok(original.record);
        }
        if chain.fence.is_some() { return Err(Error::Closed); }
        if chain.originals.len() + 1 != kind as usize { return Err(Error::NotReady); }
        if chain.originals.last().is_some_and(|last| !checks::extends(&last.body, body)) {
            return dispute(tx, run, &bytes).await;
        }
        self.prove(&chain, None).await?;
        let writer = xid(&mut tx).await?;
        self.authority.allow_new(context, &chain, kind, body, writer).await?;
        let record = append(&mut tx, run, kind as i16, &bytes, Some(checks::projection(kind, body))).await?;
        tx.commit().await?;
        let mut tx = self.begin(context, run, access).await?;
        let committed = load(&mut tx, run, kind as i16).await?;
        let readback = committed.original(kind)?;
        if readback.row_id != record || readback.xid != writer || &readback.body != body
            || !checks::same_prefix(&chain, &committed)
        {
            return Err(Error::Conflict);
        }
        self.prove(&committed, None).await?;
        tx.rollback().await?;
        Ok(readback.record)
    }

    /// Original-key recovery only. Cannot resume a simulation or authorize a new write.
    pub async fn battle_read(&self, context: &[u8], run: Run, kind: Fact) -> Result<Original> {
        let mut tx = self.begin(context, run, Access::BattleRead(kind)).await?;
        let mut chain = load(&mut tx, run, kind as i16).await?;
        chain.original(kind)?;
        self.prove(&chain, None).await?;
        tx.rollback().await?;
        chain.originals.pop().ok_or(Error::NotReady)
    }

    /// An immutable fourth entry is BOTH fence and closure record. No receipt
    /// dependency: a stopped, durably retained run may still await delivery.
    pub async fn close(&self, context: &[u8], run: Run) -> Result<LimitedClosure> {
        let mut tx = self.begin(context, run, Access::InternalClose).await?;
        let mut chain = load(&mut tx, run, CLOSE).await?;
        if chain.fence.is_none() {
            let wrap = chain.original(Fact::Wrap)?;
            self.prove(&chain, None).await?;
            let writer = xid(&mut tx).await?;
            self.authority.allow_close(&chain, writer).await?;
            let bytes = wrap.body.encode_to_vec();
            let record = append(&mut tx, run, CLOSE, &bytes, None).await?;
            tx.commit().await?;
            tx = self.begin(context, run, Access::InternalClose).await?;
            let readback = load(&mut tx, run, CLOSE).await?;
            if !checks::same_prefix(&chain, &readback) { return Err(Error::Conflict); }
            chain = readback;
            let fence = chain.fence.as_ref().ok_or(Error::Unknown)?;
            if fence.record != record || fence.xid != writer || chain.original(Fact::Wrap)?.body.encode_to_vec() != bytes {
                return Err(Error::Conflict);
            }
        }
        self.prove(&chain, None).await?;
        tx.rollback().await?;
        checks::limited(&chain)
    }

    /// The only occupancy-facing read. Deliberately collapse all unproven
    /// states; even detailed dependency failures must not reveal the outcome.
    pub async fn closure(&self, context: &[u8], run: Run) -> Result<LimitedClosure> {
        let mut tx = self.begin(context, run, Access::OccupancyRead).await?;
        let chain = load(&mut tx, run, CLOSE).await.map_err(|_| Error::Unproven)?;
        let proof = checks::limited(&chain).map_err(|_| Error::Unproven)?;
        self.prove(&chain, None).await?;
        tx.rollback().await?;
        Ok(proof)
    }

    /// Read one selected item only. No scan or head-of-line dependency on
    /// another run: the courier may withhold an early item before Game delivery.
    pub async fn delivery(&self, context: &[u8], run: Run, kind: Fact) -> Result<Delivery> {
        let mut tx = self.begin(context, run, Access::CourierRead(kind)).await?;
        let chain = load(&mut tx, run, kind as i16).await?;
        let original = chain.original(kind)?;
        let ack = receipt(&mut tx, original.row_id).await?;
        tx.rollback().await?;
        self.prove(&chain, ack.as_ref()).await?;
        self.authorize(context, run, Access::CourierRead(kind)).await?;
        Ok(Delivery {
            run, fact: kind, original_record: original.record, payload: original.outbox.clone(),
            received: ack.map(|row| row.game_receipt),
        })
    }

    /// No caller-supplied "delivered" bit. Missing/unknown receipt leaves the
    /// same original pending. Courier metadata cannot add facts after closure.
    pub async fn record_receipt(
        &self, context: &[u8], run: Run, kind: Fact, original_record: NonZeroU64,
    ) -> Result<NonZeroU64> {
        let key = DeliveryKey { run, fact: kind, original_record };
        self.reconcile(context, key, None).await?.ok_or(Error::NotReady)
    }

    /// Only an exact, independently confirmed non-write can return Ok(None).
    pub(crate) async fn reconcile(
        &self, context: &[u8], key: DeliveryKey, expected: Option<&Delivery>,
    ) -> Result<Option<NonZeroU64>> {
        let DeliveryKey { run, fact: kind, original_record } = key;
        let access = Access::CourierReceipt(kind);
        let mut tx = self.begin(context, run, access).await?;
        let before = load(&mut tx, run, kind as i16).await?;
        let original = before.original(kind)?;
        if original.record != original_record || expected.is_some_and(|item| {
            item.run != run || item.fact != kind || item.original_record != original_record || item.payload != original.outbox
        }) {
            return Err(Error::Conflict);
        }
        let prior = receipt(&mut tx, original.row_id).await?;
        tx.rollback().await?;
        self.prove(&before, prior.as_ref()).await?;
        self.authorize(context, run, access).await?;
        let lookup = self.authority.game_receipt(key).await?;

        // Game may itself need the run lock. Reacquire only after its read
        // finishes, and account for a concurrent courier or a new dispute.
        let mut tx = self.begin(context, run, access).await?;
        let chain = load(&mut tx, run, kind as i16).await?;
        if chain != before { return Err(Error::Conflict); }
        let current = receipt(&mut tx, original.row_id).await?;
        if prior.is_some() && prior != current { return Err(Error::Conflict); }
        if let Some(id) = expected.and_then(|item| item.received) {
            if current.as_ref().map(|row| row.game_receipt) != Some(id) { return Err(Error::Conflict); }
        }
        let game = match lookup {
            GameLookup::NotWritten(found) => {
                tx.rollback().await?;
                return courier::pending(key, found, current.is_some());
            }
            GameLookup::Committed(game) => game,
        };
        let found = DeliveryKey { run: game.run, fact: game.fact, original_record: game.original_record };
        if !courier::matches_original(key, &original.outbox, found, &game.payload) {
            return dispute(tx, run, &game.payload).await;
        }
        let confirmed = game.game_receipt;
        let encoded = confirmed.get().to_be_bytes();
        if let Some(existing) = current {
            if existing.game_receipt != confirmed { return dispute(tx, run, &encoded).await; }
            tx.rollback().await?;
            self.prove(&chain, Some(&existing)).await?;
            self.authorize(context, run, access).await?;
            return Ok(Some(confirmed));
        }
        let writer: i64 = sqlx::query_scalar(
            "INSERT INTO battle_evidence.receipts (original, game_receipt) VALUES ($1,$2) RETURNING writer_xid",
        ).bind(original.row_id).bind(encoded.as_slice()).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        let mut tx = self.begin(context, run, access).await?;
        let committed = load(&mut tx, run, kind as i16).await?;
        let readback = receipt(&mut tx, original.row_id).await?.ok_or(Error::Unknown)?;
        if committed != chain || readback.xid != writer
            || readback.game_receipt != confirmed
        {
            return Err(Error::Conflict);
        }
        tx.rollback().await?;
        self.prove(&committed, Some(&readback)).await?;
        self.authorize(context, run, access).await?;
        Ok(Some(confirmed))
    }
}
