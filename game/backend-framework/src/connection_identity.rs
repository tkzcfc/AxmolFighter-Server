use std::sync::Weak;

use tokio_util::sync::CancellationToken;

use crate::session::BackendSession;

/// Per-admission client credential. Bound to one admitted sid+generation.
///
/// `is_active` never looks up the live generation by sid: sid reuse, gateway
/// reconnect, and root/Closing must not revive a stale clone.
#[derive(Clone)]
pub struct ConnectionIdentity {
    session_id: u32,
    captured_gateway_generation: u64,
    revoke: CancellationToken,
    attached: bool,
    session: Weak<BackendSession>,
}

/// Explicit revoke handle from [`ConnectionIdentity::issue_owned`].
/// Production identities are revoked by the framework; fixtures must keep this.
pub struct ConnectionIdentityOwner {
    revoke: CancellationToken,
}

impl ConnectionIdentityOwner {
    /// Irrevocably deactivates every clone of the issued identity.
    pub fn revoke(&self) {
        self.revoke.cancel();
    }
}

impl ConnectionIdentity {
    /// Standalone owner-issued identity for Game fixtures.
    /// Active until `owner.revoke()`. Not a production default or live shim.
    pub fn issue_owned(session_id: u32) -> (Self, ConnectionIdentityOwner) {
        let revoke = CancellationToken::new();
        (
            Self {
                session_id,
                captured_gateway_generation: 0,
                revoke: revoke.clone(),
                attached: false,
                session: Weak::new(),
            },
            ConnectionIdentityOwner { revoke },
        )
    }

    pub(crate) fn issue_admitted(
        session_id: u32,
        captured_gateway_generation: u64,
        revoke: CancellationToken,
        session: Weak<BackendSession>,
    ) -> Self {
        Self {
            session_id,
            captured_gateway_generation,
            revoke,
            attached: true,
            session,
        }
    }

    pub(crate) fn revoke(&self) {
        self.revoke.cancel();
    }

    pub fn session_id(&self) -> u32 {
        self.session_id
    }

    /// Irrevocable: once false, later sid reuse / reconnect / root reset cannot
    /// make this clone true. Does not resolve current generation by sid.
    pub fn is_active(&self) -> bool {
        if self.revoke.is_cancelled() {
            return false;
        }
        if !self.attached {
            return true;
        }
        let Some(session) = self.session.upgrade() else {
            return false;
        };
        // Lock order matches session admit: phase then root, then the atomic gateway generation.
        if !session.phase_is_running() {
            return false;
        }
        if session.root_cancelled() {
            return false;
        }
        if session.current_gateway_generation() != self.captured_gateway_generation {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_identity_is_active_until_owner_revokes() {
        let (identity, owner) = ConnectionIdentity::issue_owned(42);
        assert_eq!(identity.session_id(), 42);
        assert!(identity.is_active());
        owner.revoke();
        assert!(!identity.is_active());
        owner.revoke();
        assert!(!identity.is_active());
    }

    #[test]
    fn owned_identity_clone_shares_irrevocable_revoke() {
        let (identity, owner) = ConnectionIdentity::issue_owned(7);
        let clone = identity.clone();
        assert!(clone.is_active());
        owner.revoke();
        assert!(!identity.is_active());
        assert!(!clone.is_active());
    }
}
