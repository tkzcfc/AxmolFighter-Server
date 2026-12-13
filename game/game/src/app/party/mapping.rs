use protocol::game::*;

use crate::domain::party::{PartyError, PartyMember, PartySnapshot};

pub(super) fn party_member(
    player_id: i64,
    character: &protocol::types::CharacterInfo,
) -> PartyMember {
    PartyMember {
        player_id,
        character_id: character.character_id,
        name: character.name.clone(),
        class_id: character.class_id,
        profession_id: character.profession_id,
        level: character.level,
        online: true,
    }
}

pub(super) fn party_create_response(party: &PartySnapshot) -> PartyCreateResp {
    PartyCreateResp {
        code: 0,
        message: String::new(),
        party_id: party.party_id,
        members: party.member_info(),
        leader_player_id: party.leader_player_id,
        name: party.name.clone(),
        revision: party.revision,
        in_dungeon: party.in_dungeon,
    }
}

pub(super) fn party_create_error(code: i32, message: &str) -> PartyCreateResp {
    PartyCreateResp {
        code,
        message: message.to_string(),
        party_id: 0,
        members: vec![],
        leader_player_id: 0,
        name: String::new(),
        revision: 0,
        in_dungeon: false,
    }
}

pub(super) fn party_invite_error(code: i32, message: &str) -> PartyInviteResp {
    PartyInviteResp {
        code,
        message: message.to_string(),
        invitation_id: 0,
        remaining_ms: 0,
    }
}

pub(super) fn party_kick_error(code: i32, message: &str) -> PartyKickResp {
    PartyKickResp {
        code,
        message: message.into(),
        party: None,
    }
}

pub(super) fn party_respond_error(code: i32, message: &str) -> PartyRespondResp {
    PartyRespondResp {
        code,
        message: message.to_string(),
        party_id: 0,
        members: vec![],
        leader_player_id: 0,
        name: String::new(),
        revision: 0,
        in_dungeon: false,
    }
}

pub(super) fn party_leave_error(code: i32, message: &str) -> PartyLeaveResp {
    PartyLeaveResp {
        code,
        message: message.to_string(),
    }
}

pub(super) fn party_dungeon_leave_error(error: PartyError) -> PartyLeaveResp {
    match error {
        PartyError::InactiveSession => party_leave_error(401, "session is no longer active"),
        _ => party_leave_error(409, "party dungeon changed during leave"),
    }
}

pub(super) fn party_error_code(error: PartyError) -> i32 {
    match error {
        PartyError::AlreadyInParty => 407,
        PartyError::NotInParty => 404,
        PartyError::PartyFull => 409,
        PartyError::TargetAlreadyInParty => 408,
        PartyError::InviteAlreadyPending => 410,
        PartyError::NoInvite => 404,
        PartyError::PartyChanged => 409,
        PartyError::InvalidTarget => 403,
        PartyError::InvalidMember => 400,
        PartyError::InactiveSession => 401,
        PartyError::NotInTown => 406,
        PartyError::NotCaptain => 403,
        PartyError::NoJoinRequest => 404,
        PartyError::DuplicateJoinRequest => 409,
        PartyError::UnknownParty => 404,
        PartyError::InvalidName => 400,
        PartyError::IdExhausted => -1,
    }
}

pub(super) fn party_error_message(error: PartyError) -> &'static str {
    match error {
        PartyError::AlreadyInParty => "player is already in a party",
        PartyError::NotInParty => "player is not in a party",
        PartyError::PartyFull => "party is full",
        PartyError::TargetAlreadyInParty => "target player is already in a party",
        PartyError::InviteAlreadyPending => "target player already has a pending party invite",
        PartyError::NoInvite => "no pending party invite",
        PartyError::PartyChanged => "party changed while processing invite",
        PartyError::InvalidTarget => "invalid party target",
        PartyError::InvalidMember => "invalid party member",
        PartyError::InactiveSession => "session is no longer active",
        PartyError::NotInTown => "player is no longer in town",
        PartyError::NotCaptain => "captain authorization required",
        PartyError::NoJoinRequest => "join request not found",
        PartyError::DuplicateJoinRequest => "join request already pending",
        PartyError::UnknownParty => "party not found",
        PartyError::InvalidName => "invalid party name",
        PartyError::IdExhausted => "party id exhausted",
    }
}

pub(super) fn dungeon_error(
    req: &PartyEnterDungeonReq,
    code: i32,
    message: &str,
) -> PartyEnterDungeonResp {
    PartyEnterDungeonResp {
        code,
        message: message.into(),
        copy_id: req.copy_id,
        battle_id: 0,
        room_id: req.room_id,
        party_dungeon_id: 0,
        roster: vec![],
    }
}
