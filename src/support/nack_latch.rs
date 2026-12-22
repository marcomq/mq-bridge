//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Stops a consumer whose commits are cumulative after its first nack.

use crate::errors::ConsumerError;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

/// Committing a later batch also commits everything before it, a nacked one included, which is
/// then never redelivered. So after a nack the consumer stops committing, and its next read
/// fails, making the route reconnect and resume from the last committed position. Later
/// batches are replayed too: duplicates, not loss.
#[derive(Clone)]
pub(crate) struct NackLatch(Arc<Inner>);

struct Inner {
    tripped: AtomicBool,
    /// Wakes a read blocked on an idle source, so the replay doesn't wait for new traffic.
    notify: Notify,
    message: &'static str,
}

impl NackLatch {
    /// `message` is the error of a read after the nack.
    pub(crate) fn new(message: &'static str) -> Self {
        Self(Arc::new(Inner {
            tripped: AtomicBool::new(false),
            notify: Notify::new(),
            message,
        }))
    }

    pub(crate) fn trip(&self) {
        self.0.tripped.store(true, Ordering::Release);
        self.0.notify.notify_waiters();
    }

    pub(crate) fn is_tripped(&self) -> bool {
        self.0.tripped.load(Ordering::Acquire)
    }

    pub(crate) fn check(&self) -> Result<(), ConsumerError> {
        if self.is_tripped() {
            return Err(self.error());
        }
        Ok(())
    }

    pub(crate) fn error(&self) -> ConsumerError {
        ConsumerError::Connection(anyhow::anyhow!(self.0.message))
    }

    pub(crate) async fn tripped(&self) {
        let notified = self.0.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.is_tripped() {
            notified.await;
        }
    }
}
