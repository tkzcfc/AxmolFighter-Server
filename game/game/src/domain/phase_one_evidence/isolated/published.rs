//! Game consumes only repository-proven, single-fact readbacks. Raw `Received`,
//! transport bytes and a public admission reference are deliberately insufficient.
//! No Battle-private originals, occupancy query, close proof or wrap-up needed.

use super::*;
use crate::repository::pve_result::{PublishedItem, ReceivedFact};

fn terminal_receipt(item: &PublishedItem)
    -> Result<(ReceiptPayload, Option<VerifiedPersonalProgress>), ReconcileError>
{
    let ReceivedFact::Terminal(delivery) = item.fact() else {
        return Err(ReconcileError::MissingTerminal);
    };
    let opening = item.opening();
    let (initial, seat) = opening.frozen.check_create(&opening.create)?;
    let admission = AdmissionRef {
        binding: opening.frozen.binding(), admission_record: initial.admission_record,
        inputs_digest: initial.inputs_digest,
    };
    let original = &delivery.original;
    if original.admission != admission || original.record != item.key().original_record
        || delivery.receipt_record != item.game_receipt()
    {
        return Err(ReconcileError::Conflict);
    }
    let receipt = original.fact.verify(&opening.frozen)?;
    let progress = VerifiedPersonalProgress::from_receipt(&receipt, seat.identity.character,
        admission, original.record, delivery.receipt_record);
    Ok((receipt, progress))
}

impl VerifiedPersonalProgress {
    /// None is a verified non-winning or ineligible original seat, not a failed
    /// lookup. It does not block acceptance of the terminal itself.
    pub(crate) fn from_published(terminal: &PublishedItem) -> Result<Option<Self>, ReconcileError> {
        Ok(terminal_receipt(terminal)?.1)
    }
}

impl PendingSettlement {
    /// A published seal has already passed InboxAuthority::prove_zero. Compare
    /// the entire independently read opening, not just a run ID or character.
    pub(crate) fn from_published(terminal: &PublishedItem, seal: &PublishedItem)
        -> Result<Option<Self>, ReconcileError>
    {
        let (receipt, progress) = terminal_receipt(terminal)?;
        let ReceivedFact::Seal(delivery) = seal.fact() else {
            return Err(EvidenceError::MissingSeal.into());
        };
        let original = &delivery.original;
        let ReceivedFact::Terminal(decision) = terminal.fact() else {
            return Err(ReconcileError::MissingTerminal);
        };
        if seal.opening().frozen != terminal.opening().frozen
            || seal.opening().create != terminal.opening().create
            || original.admission != decision.original.admission
            || original.record != original.fact.authority_record || original.record != seal.key().original_record
            || delivery.receipt_record != seal.game_receipt() || seal.game_receipt() == terminal.game_receipt()
        {
            return Err(ReconcileError::Conflict);
        }
        let verified = original.fact.verify_after_audit(&receipt)?;
        Ok(progress.map(|progress| Self { progress, seal: verified, seal_receipt: delivery.receipt_record }))
    }
}
