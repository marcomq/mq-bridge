//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! What a publisher over several others (`fanout`, `switch`, `request`) asks of all its legs.

use crate::traits::{BoxFuture, MessagePublisher};
use std::sync::Arc;
use std::time::Duration;

type Leg = Arc<dyn MessagePublisher>;

/// Each leg's connect hook in order; the first error stops.
pub(super) fn connect<'a>(
    legs: impl Iterator<Item = &'a Leg> + Send + 'a,
) -> Option<BoxFuture<'a, anyhow::Result<()>>> {
    Some(Box::pin(async move {
        for leg in legs {
            if let Some(hook) = leg.on_connect_hook() {
                hook.await?;
            }
        }
        Ok(())
    }))
}

/// Every leg is torn down even if an earlier one fails, so one bad leg cannot skip another's
/// durable teardown. The first error is reported.
pub(super) fn disconnect<'a>(
    legs: impl Iterator<Item = &'a Leg> + Send + 'a,
) -> Option<BoxFuture<'a, anyhow::Result<()>>> {
    Some(Box::pin(async move {
        let mut first_error = None;
        for leg in legs {
            if let Some(hook) = leg.on_disconnect_hook() {
                if let Err(e) = hook.await {
                    first_error.get_or_insert(e);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }))
}

/// Ordered if any leg is: the composite is only as order-tolerant as its strictest sink.
pub(super) fn ordered<'a>(mut legs: impl Iterator<Item = &'a Leg>) -> bool {
    legs.any(|leg| leg.requires_ordered_publish())
}

/// The shortest interval of any leg: one flush covers every leg.
pub(super) fn deferred_commit_interval<'a>(legs: impl Iterator<Item = &'a Leg>) -> Option<Duration> {
    legs.filter_map(|leg| leg.deferred_commit_interval()).min()
}

/// Flushes all legs at once; the first error fails the flush.
pub(super) async fn flush<'a>(legs: impl Iterator<Item = &'a Leg>) -> anyhow::Result<()> {
    futures::future::try_join_all(legs.map(|leg| leg.flush())).await?;
    Ok(())
}
