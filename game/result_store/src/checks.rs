use prost::Message;
use protocol::battle_internal::{
    BattleMode, PhaseOneDifficulty, PhaseOneFrozenRun, PhaseOneOpening, PhaseOneOriginals,
    phase_one_frozen_run::History as Predecessor, phase_one_terminal::Outcome,
};

use crate::{Access, Error, Fact, Grant, History, LimitedClosure, Principal, ProvenTransactions, Receipt, Result, Run};

pub(crate) fn permission(grant: Grant, run: Run, access: Access) -> Result<()> {
    let required = match access {
        Access::AdmissionMirror => Principal::Admission,
        Access::BattleOpening | Access::BattleRead(_) | Access::BattleSubmit(_) => Principal::Battle,
        Access::InternalClose => Principal::Closer,
        Access::OccupancyRead => Principal::Occupancy,
        Access::CourierRead(_) | Access::CourierReceipt(_) | Access::CourierSend(_, _) => Principal::Courier,
    };
    if grant.principal != required || grant.run != run || grant.access != access {
        return Err(Error::Denied);
    }
    Ok(())
}

pub(crate) fn require(value: bool) -> Result<()> {
    value.then_some(()).ok_or(Error::Invalid)
}

pub(crate) fn decode<M: Message + Default>(bytes: &[u8]) -> Result<M> {
    let value = M::decode(bytes).map_err(|_| Error::Invalid)?;
    // Internal persisted projections have a single encoding. Do not normalize
    // unknown fields, duplicate scalar/oneof values or a changed list order.
    require(value.encode_to_vec() == bytes)?;
    Ok(value)
}

fn digest(bytes: &Option<Vec<u8>>) -> Result<[u8; 32]> {
    let value: [u8; 32] = bytes.as_deref().ok_or(Error::Invalid)?.try_into().map_err(|_| Error::Invalid)?;
    require(value != [0; 32])?;
    Ok(value)
}

pub(crate) fn opening(key: Run, value: &PhaseOneOpening) -> Result<&PhaseOneFrozenRun> {
    let run = value.run.as_ref().ok_or(Error::Invalid)?;
    let create = value.create.as_ref().ok_or(Error::Invalid)?;
    let [player] = create.players.as_slice() else { return Err(Error::Invalid) };
    require(key.battle_id != 0 && run.battle_id == Some(key.battle_id)
        && run.party_dungeon_id == Some(key.party_dungeon_id.get())
        && run.run_generation == Some(key.generation.get())
        && run.battle_service == Some(1) && matches!(run.battle_instance, Some(0..))
        && run.difficulty == Some(PhaseOneDifficulty::Normal as i32)
        && run.release_version > Some(0) && run.occupancy_generation > Some(0)
        && run.admission_record > Some(0) && run.slot == Some(0))?;
    digest(&run.release_fingerprint)?;
    digest(&run.inputs_digest)?;
    require(create.battle_id == key.battle_id && create.party_dungeon_id == key.party_dungeon_id.get()
        && create.mode == BattleMode::PartyDungeon as i32 && !create.pvp && value.pvp == Some(false)
        && create.copy_id > 0 && run.copy_id == Some(create.copy_id)
        && create.room_id > 0 && run.first_room == Some(create.room_id)
        && create.random_seed > 0 && run.seed == Some(create.random_seed)
        && player.player_id > 0 && run.player_id == Some(player.player_id)
        && player.character_id > 0 && run.character_id == Some(player.character_id)
        && player.session_id != 0 && player.slot == 0 && player.camp == 2
        && run.player_spec.as_deref() == Some(player.encode_to_vec().as_slice()))?;
    match run.history.as_ref().ok_or(Error::Invalid)? {
        Predecessor::FirstAdmissionRecord(record) => require(*record != 0)?,
        Predecessor::PriorRelease(prior) => require(prior.battle_id > Some(0)
            && prior.party_dungeon_id > Some(0)
            && (prior.battle_id, prior.party_dungeon_id) != (run.battle_id, run.party_dungeon_id)
            && prior.character_id == run.character_id && prior.release_version == run.release_version
            && prior.release_fingerprint == run.release_fingerprint && prior.occupancy_generation > Some(0)
            && prior.occupancy_generation != run.occupancy_generation
            && prior.close_record > Some(0) && prior.release_record > Some(0))?,
    }
    Ok(run)
}

fn sorted_set(ids: &[i32]) -> bool {
    ids.first().is_some_and(|id| *id > 0) && ids.windows(2).all(|pair| pair[0] < pair[1])
}

/// Each write preserves a complete prefix. Never splice the current terminal
/// into a seal from another run, or infer a seal from a wrap-up.
pub(crate) fn fact(
    run: &PhaseOneFrozenRun, kind: Fact, body: &PhaseOneOriginals,
) -> Result<()> {
    require(body.run.as_ref() == Some(run))?;
    let terminal = body.terminal.as_ref().ok_or(Error::Invalid)?;
    let frame = terminal.decision_frame.ok_or(Error::Invalid)?;
    match terminal.outcome.as_ref().ok_or(Error::Invalid)? {
        Outcome::Victory(victory) => {
            let [seat] = victory.seats.as_slice() else { return Err(Error::Invalid) };
            require(frame > 0 && victory.lock_frame == Some(frame) && seat.player_id == run.player_id
                && seat.character_id == run.character_id && seat.slot == Some(0)
                && seat.present_at_lock.is_some())?;
        }
        Outcome::Failure(_) => require(frame > 0)?,
        Outcome::Aborted(_) => {}
    }
    require(body.wrap_up.is_some() == (kind == Fact::Wrap))?;
    if kind == Fact::Terminal {
        return require(body.seal.is_none() && body.zero.is_none());
    }
    let zero = body.zero.as_ref().ok_or(Error::Invalid)?;
    let seal = body.seal.as_ref().ok_or(Error::Invalid)?;
    require(zero.frame == Some(frame) && seal.frame == Some(frame)
        && zero.generation_audit_record > Some(0) && zero.pickup_audit_record > Some(0)
        && zero.generation_audit_record != zero.pickup_audit_record
        && zero.authority_record > Some(0) && zero.authority_record == seal.authority_record
        && zero.economic_generated == Some(0) && zero.economic_in_flight == Some(0)
        && zero.final_entry == Some(0) && seal.final_entry == Some(0)
        && sorted_set(&zero.rooms) && zero.rooms.contains(&run.first_room.ok_or(Error::Invalid)?)
        && sorted_set(&zero.goods) && zero.goods == zero.verified_local_goods)?;
    if let Some(wrap) = &body.wrap_up {
        require(wrap.frame >= Some(frame) && wrap.authority_record > Some(0))?;
    }
    Ok(())
}

pub(crate) fn extends(previous: &PhaseOneOriginals, body: &PhaseOneOriginals) -> bool {
    previous.run == body.run && previous.terminal == body.terminal
        && (previous.seal.is_none() || (previous.seal == body.seal && previous.zero == body.zero))
        && previous.wrap_up.is_none()
}

// The private evidence contains the entire checked prefix. Its independent
// outbox item exposes only this fact, not an earlier undelivered victory or Z audit.
pub(crate) fn projection(kind: Fact, body: &PhaseOneOriginals) -> Vec<u8> {
    let mut item = PhaseOneOriginals { run: body.run.clone(), ..Default::default() };
    match kind {
        Fact::Terminal => item.terminal.clone_from(&body.terminal),
        Fact::Seal => item.seal.clone_from(&body.seal),
        Fact::Wrap => item.wrap_up.clone_from(&body.wrap_up),
    }
    item.encode_to_vec()
}

pub(crate) fn same_prefix(before: &History, after: &History) -> bool {
    before.run == after.run && before.opening == after.opening && before.opening_xid == after.opening_xid
        && before.fence.is_none() && after.originals.starts_with(&before.originals)
}

pub(crate) fn proof_matches(chain: &History, receipt: Option<&Receipt>, proof: &ProvenTransactions) -> Result<()> {
    if &proof.history != chain || proof.receipt.as_ref() != receipt {
        return Err(Error::Unproven);
    }
    Ok(())
}

pub(crate) fn limited(chain: &History) -> Result<LimitedClosure> {
    let fence = chain.fence.as_ref().ok_or(Error::NotReady)?;
    require(chain.originals.iter().map(|row| row.fact).eq([Fact::Terminal, Fact::Seal, Fact::Wrap]))?;
    let run = opening(chain.run, &chain.opening)?;
    Ok(LimitedClosure {
        run: chain.run,
        admission_record: run.admission_record.ok_or(Error::Invalid)?,
        battle_service: run.battle_service.ok_or(Error::Invalid)?,
        battle_instance: run.battle_instance.ok_or(Error::Invalid)?,
        player_id: run.player_id.ok_or(Error::Invalid)?,
        character_id: run.character_id.ok_or(Error::Invalid)?,
        slot: run.slot.ok_or(Error::Invalid)?,
        occupancy_generation: run.occupancy_generation.ok_or(Error::Invalid)?,
        copy_id: run.copy_id.ok_or(Error::Invalid)?,
        difficulty: run.difficulty.ok_or(Error::Invalid)?,
        release_version: run.release_version.ok_or(Error::Invalid)?,
        release_fingerprint: digest(&run.release_fingerprint)?,
        inputs_digest: digest(&run.inputs_digest)?,
        close_record: u64::try_from(fence.record).ok().and_then(std::num::NonZeroU64::new).ok_or(Error::Invalid)?,
    })
}

#[cfg(test)]
mod tests;
