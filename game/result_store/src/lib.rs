//! Restricted phase-one command core. No listener, credentials, migration runner,
//! Game pool or production trust adapters. Only the narrow service owns this pool
//! and installs the independent ports; none is selected by a command sender.

mod checks;
mod courier;
mod store;

use std::num::NonZeroU64;
use std::sync::Arc;

use async_trait::async_trait;
use protocol::battle_internal::{PhaseOneOpening, PhaseOneOriginals};
use sqlx::PgPool;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Denied,
    Invalid,
    Conflict,
    NotReady,
    Closed,
    // Includes failed commits and uncertain reads. Never retry under a fresh key.
    Unknown,
    Unproven,
}

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        // Caller-facing errors must not contain SQL, row data or service diagnostics.
        Self::Unknown
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub battle_id: u32,
    pub party_dungeon_id: NonZeroU64,
    pub generation: NonZeroU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i16)]
pub enum Fact {
    Terminal = 1,
    Seal = 2,
    Wrap = 3,
}

/// These are permissions to check, not identity claims. The authenticated
/// transport context is opaque to this crate. Never trust a payload role bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    AdmissionMirror,
    BattleOpening,
    BattleRead(Fact),
    BattleSubmit(Fact),
    InternalClose,
    OccupancyRead,
    CourierRead(Fact),
    CourierSend(Fact, NonZeroU64),
    CourierReceipt(Fact),
}

/// Logical capabilities only, not database roles. No business-reader capability
/// exists here; the Game receiver owns its own, separate receipt boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Principal {
    Admission,
    Battle,
    Closer,
    Occupancy,
    Courier,
}

pub struct Grant {
    pub principal: Principal,
    pub run: Run,
    pub access: Access,
}

#[async_trait]
pub trait Identity: Send + Sync {
    /// Authenticate the actual channel principal and exact original scope. No
    /// Game business role may obtain courier, Battle or internal permissions.
    /// Bind Battle to the original producer, not just its current instance ID.
    /// Check expiry on every call. CourierSend requires a fresh dispatch permit
    /// for this exact original, never implied by read or receipt access.
    async fn authorize(&self, context: &[u8], run: Run, access: Access) -> Result<Grant>;
}

/// Trusted readback of the immutable original, with the Postgres transaction
/// that wrote BOTH copies. `row_id` is a local FK only. `record` is the
/// producer's retained fact key: seal/wrap use their full-width authority IDs.
#[derive(PartialEq)]
pub struct Original {
    pub fact: Fact,
    pub record: NonZeroU64,
    pub row_id: i64,
    pub xid: i64,
    pub body: PhaseOneOriginals,
    pub outbox: Vec<u8>,
}

#[derive(PartialEq)]
pub struct Fence {
    pub record: i64,
    pub xid: i64,
}

#[derive(PartialEq)]
pub struct Receipt {
    pub original_row_id: i64,
    pub game_receipt: NonZeroU64,
    pub xid: i64,
}

/// Service-internal proof input only. All records are reloaded by key under
/// the same run lock; a witness must cover the entire specified prefix.
#[derive(PartialEq)]
pub struct History {
    pub run: Run,
    pub opening: PhaseOneOpening,
    pub opening_xid: i64,
    pub originals: Vec<Original>,
    pub fence: Option<Fence>,
}

/// Independent durable readback; the caller compares every transaction,
/// original and outbox byte. This shape alone never constitutes evidence.
pub struct ProvenTransactions {
    pub history: History,
    pub receipt: Option<Receipt>,
}

pub struct GameReadback {
    pub run: Run,
    pub fact: Fact,
    pub original_record: NonZeroU64,
    pub payload: Vec<u8>,
    pub game_receipt: NonZeroU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeliveryKey {
    pub run: Run,
    pub fact: Fact,
    pub original_record: NonZeroU64,
}

pub enum GameLookup {
    Committed(GameReadback),
    /// Positive evidence from the authoritative writer, excluding unresolved
    /// writes. A cache miss, expired evidence or timeout must return Err.
    NotWritten(DeliveryKey),
}

/// Service-installed authenticated Game destination. Fence expired dispatches
/// and deduplicate concurrent attempts by original key at the receiver. No
/// automatic retry. Neither success nor failure proves a Game commit.
#[async_trait]
pub trait CourierTransport: Send + Sync {
    async fn send(&self, key: DeliveryKey, projection: &[u8]) -> Result<()>;
}

#[async_trait]
pub trait Durability: Send + Sync {
    /// Independently attest the exact committed transactions, full bytes,
    /// outboxes and dependencies (including admission/occupancy/predecessor,
    /// and for a receipt the Game commit). XIDs are locators, NOT proofs:
    /// bind database lineage, generation, original key and contents. Require
    /// recoverability without any one persistence node and its media. Fail
    /// closed on uncertain writer ownership, degradation or recovery pending
    /// reconciliation and both independent recovery sign-offs. Never cache ACKs.
    /// Producer/closure commands also use this witness under the run lock:
    /// use independent evidence, never a callback into Game or the locked run.
    async fn prove(&self, chain: &History, receipt: Option<&Receipt>) -> Result<ProvenTransactions>;
}

#[async_trait]
pub trait Authority: Send + Sync {
    /// Read the actual authorized, durable admission and its dependency chain.
    /// This is NOT permission to allocate occupancy or restart a simulation.
    async fn admission(&self, run: Run) -> Result<PhaseOneOpening>;

    /// Called only for an absent original under the run lock. Require positive
    /// non-commit evidence, a still-live grant to this exact producer/process
    /// and generation, and authentic facts. Independently verify Z audits and
    /// in-flight pickup exhaustion for seal, actual stopped group for wrap.
    /// The grant must remain fenced through this transaction; never infer it
    /// from the retained opening, a restart, a timeout or a matching payload.
    /// Neither this fence nor allow_close may call back into Game under lock.
    async fn allow_new(
        &self, context: &[u8], prior: &History, fact: Fact, body: &PhaseOneOriginals, xid: i64,
    ) -> Result<()>;

    /// Confirm stopped scheduling, no new inputs and drained in-flight work,
    /// bound to the exact complete retained chain and closing transaction.
    async fn allow_close(&self, prior: &History, xid: i64) -> Result<()>;

    /// Independently read the durable Game receipt by original business key,
    /// verify the exact delivered projection and its dependencies, not a send
    /// result or caller-supplied receipt number. Never create Game facts here.
    /// Lookup takes identifiers only: it must not leak a pending payload to Game.
    async fn game_receipt(&self, key: DeliveryKey) -> Result<GameLookup>;
}

/// A limited readback, not a transferable release capability. The occupancy
/// adapter must freshly verify it and all dependencies at its own CAS boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitedClosure {
    pub run: Run,
    pub admission_record: u64,
    pub battle_service: u32,
    pub battle_instance: i32,
    pub player_id: i64,
    pub character_id: i64,
    pub slot: i32,
    pub occupancy_generation: u64,
    pub copy_id: i32,
    pub difficulty: i32,
    pub release_version: u64,
    pub release_fingerprint: [u8; 32],
    pub inputs_digest: [u8; 32],
    pub close_record: NonZeroU64,
}

/// Only the authorized courier receives this exact immutable projection.
/// No API here accepts a destination or grants Game direct access to it.
pub struct Delivery {
    pub run: Run,
    pub fact: Fact,
    pub original_record: NonZeroU64,
    pub payload: Vec<u8>,
    pub received: Option<NonZeroU64>,
}

pub struct Store {
    pool: PgPool,
    identity: Arc<dyn Identity>,
    authority: Arc<dyn Authority>,
    durability: Arc<dyn Durability>,
    transport: Arc<dyn CourierTransport>,
}

impl Store {
    pub fn new(
        pool: PgPool,
        identity: Arc<dyn Identity>,
        authority: Arc<dyn Authority>,
        durability: Arc<dyn Durability>,
        transport: Arc<dyn CourierTransport>,
    ) -> Self {
        Self { pool, identity, authority, durability, transport }
    }
}
