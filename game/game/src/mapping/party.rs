use crate::domain::party::{PartyMember, PartySnapshot};
use protocol::game::PartyMemberInfo;

pub(crate) fn party_leave_response(
    req: &protocol::game::PartyLeaveReq,
    code: i32,
    message: &str,
) -> protocol::game::PartyLeaveResp {
    protocol::game::PartyLeaveResp {
        code,
        message: message.to_owned(),
        intent: req.intent,
        party_id: req.party_id,
        party_revision: req.party_revision,
        battle_id: req.battle_id,
        party_dungeon_id: req.party_dungeon_id,
    }
}

impl From<&PartyMember> for PartyMemberInfo {
    fn from(member: &PartyMember) -> Self {
        Self {
            player_id: member.player_id,
            name: member.name.clone(),
            class_id: member.class_id,
            level: member.level,
            slot: 0,
            captain: false,
            profession_id: member.profession_id,
            online: member.online,
        }
    }
}

impl PartySnapshot {
    pub fn to_info(&self) -> protocol::game::PartyInfo {
        protocol::game::PartyInfo {
            party_id: self.party_id,
            name: self.name.clone(),
            leader_player_id: self.leader_player_id,
            members: self.member_info(),
            revision: self.revision,
            in_dungeon: self.dungeon_started,
        }
    }

    pub fn summary(&self) -> protocol::game::PartySummary {
        protocol::game::PartySummary {
            party_id: self.party_id,
            name: self.name.clone(),
            leader_player_id: self.leader_player_id,
            leader_name: self
                .members
                .iter()
                .find(|member| member.player_id == self.leader_player_id)
                .map_or_else(String::new, |member| member.name.clone()),
            member_count: self.members.len() as i32,
            revision: self.revision,
            in_dungeon: self.dungeon_started,
        }
    }
}

impl PartySnapshot {
    pub fn member_info(&self) -> Vec<PartyMemberInfo> {
        self.members
            .iter()
            .enumerate()
            .map(|(slot, member)| PartyMemberInfo {
                player_id: member.player_id,
                name: member.name.clone(),
                class_id: member.class_id,
                level: member.level,
                slot: slot as i32,
                captain: member.player_id == self.leader_player_id,
                profession_id: member.profession_id,
                online: member.online,
            })
            .collect()
    }
}
