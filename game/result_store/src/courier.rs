use super::*;

impl Store {
    /// One selected fact, at most one dispatch. Restart by calling this same
    /// command, without any process-local cursor or remembered send outcome.
    pub async fn courier_step(&self, context: &[u8], run: Run, fact: Fact) -> Result<NonZeroU64> {
        let item = self.delivery(context, run, fact).await?;
        let key = DeliveryKey { run, fact, original_record: item.original_record };
        step(
            || self.reconcile(context, key, Some(&item)),
            async {
                self.authorize(context, run, Access::CourierRead(fact)).await?;
                self.authorize(context, run, Access::CourierSend(fact, key.original_record)).await
            },
            async { self.transport.send(key, &item.payload).await },
        ).await
    }
}

pub(super) fn pending(key: DeliveryKey, found: DeliveryKey, recorded: bool) -> Result<Option<NonZeroU64>> {
    if found != key || recorded { return Err(Error::Conflict); }
    Ok(None)
}

pub(super) fn matches_original(key: DeliveryKey, payload: &[u8], found: DeliveryKey, bytes: &[u8]) -> bool {
    key == found && payload == bytes
}

// Only reconciliation produces a result. Even a lost response is followed by
// a fresh lookup, never a second send within this invocation.
async fn step<T, F: Future<Output = Result<Option<T>>>>(
    mut reconcile: impl FnMut() -> F,
    permit: impl Future<Output = Result<()>>,
    send: impl Future<Output = Result<()>>,
) -> Result<T> {
    if let Some(received) = reconcile().await? { return Ok(received); }
    permit.await?;
    let _ = send.await;
    reconcile().await?.ok_or(Error::NotReady)
}

#[cfg(test)]
mod tests;
