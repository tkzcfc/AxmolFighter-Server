use super::*;
use std::cell::RefCell;
use std::task::{Context, Poll, Waker};

// Exercise command ordering only. Unit values mark control flow; these tests
// neither implement a trusted port nor issue Game or local credentials.
fn attempt(
    reads: &[Result<Option<()>>], permit: Result<()>, send: Result<()>, expected: &[&str],
) -> Result<()> {
    let events = RefCell::new(Vec::new());
    let mut reads = reads.iter().copied();
    let mut future = std::pin::pin!(step(
        || {
            events.borrow_mut().push("lookup");
            std::future::ready(reads.next().unwrap())
        },
        async { events.borrow_mut().push("permit"); permit },
        async { events.borrow_mut().push("send"); send },
    ));
    let Poll::Ready(result) = future.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        else { panic!("unexpected pending command") };
    assert_eq!(events.borrow().as_slice(), expected);
    result
}

const DISPATCH: &[&str] = &["lookup", "permit", "send", "lookup"];

#[test]
fn lost_reply_requires_readback_and_restart_never_blindly_resends() {
    assert_eq!(attempt(&[Ok(None), Err(Error::Unknown)], Ok(()), Err(Error::Unknown), DISPATCH), Err(Error::Unknown));
    assert_eq!(attempt(&[Ok(Some(()))], Err(Error::Denied), Ok(()), &["lookup"]), Ok(()));
    assert_eq!(attempt(&[Ok(None), Ok(Some(()))], Ok(()), Err(Error::Unknown), DISPATCH), Ok(()));
}

#[test]
fn expired_or_uncertain_never_dispatches() {
    for error in [Error::Denied, Error::Unknown, Error::NotReady, Error::Unproven, Error::Conflict] {
        assert_eq!(attempt(&[Err(error)], Ok(()), Ok(()), &["lookup"]), Err(error));
    }
    assert_eq!(attempt(&[Ok(None)], Err(Error::Denied), Ok(()), &["lookup", "permit"]), Err(Error::Denied));
}

#[test]
fn successful_send_is_not_ack_and_retry_needs_fresh_permission() {
    assert_eq!(attempt(&[Ok(None), Ok(None)], Ok(()), Ok(()), DISPATCH), Err(Error::NotReady));
    assert_eq!(attempt(&[Ok(None), Err(Error::Unproven)], Ok(()), Ok(()), DISPATCH), Err(Error::Unproven));
    assert_eq!(attempt(&[Ok(None), Ok(Some(()))], Ok(()), Ok(()), DISPATCH), Ok(()));
}

#[test]
fn absence_cannot_cross_originals_or_override_local_receipt() {
    let run = Run { battle_id: 9, party_dungeon_id: NonZeroU64::MAX, generation: NonZeroU64::MIN };
    let key = DeliveryKey { run, fact: Fact::Wrap, original_record: NonZeroU64::MAX };
    for wrong in [
        DeliveryKey { run: Run { generation: NonZeroU64::MAX, ..run }, ..key },
        DeliveryKey { fact: Fact::Seal, ..key },
        DeliveryKey { original_record: NonZeroU64::MIN, ..key },
    ] {
        assert_eq!(pending(key, wrong, false), Err(Error::Conflict));
        assert!(!matches_original(key, &[1], wrong, &[1]));
    }
    assert!(!matches_original(key, &[1], key, &[1, 2]));
    assert_eq!(pending(key, key, true), Err(Error::Conflict));
    assert_eq!(pending(key, key, false), Ok(None));
}
