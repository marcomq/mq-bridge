//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use crate::CanonicalMessage;
use crate::canonical_message::tracing_support::LazyMessageIds;
use crate::models::SledConfig;
use crate::traits::{
    ConsumerError, EndpointStatus, MessageConsumer, MessageDisposition, MessagePublisher,
    PublisherError, ReceivedBatch, Sent, SentBatch,
};
use anyhow::{Context, anyhow};
use async_trait::async_trait;
use once_cell::sync::Lazy;
use sled::Transactional;
use sled::{Db, IVec, Tree};
use std::any::Any;
use std::collections::HashMap;
use std::ops::Bound;
use std::sync::Mutex;
use std::time::Duration;
use tracing::trace;

pub struct SledPublisher {
    db: Db,
    tree: Tree,
}

static SLED_DBS: Lazy<Mutex<HashMap<String, Db>>> = Lazy::new(|| Mutex::new(HashMap::new()));

fn get_or_open_db(path: &str) -> anyhow::Result<Db> {
    let mut dbs = SLED_DBS
        .lock()
        .map_err(|_| anyhow!("Sled DB registry lock poisoned"))?;
    if let Some(db) = dbs.get(path) {
        return Ok(db.clone());
    }
    let db = sled::open(path)?;
    dbs.insert(path.to_string(), db.clone());
    Ok(db)
}

pub fn close_db(path: &str) -> anyhow::Result<()> {
    let mut dbs = SLED_DBS
        .lock()
        .map_err(|_| anyhow!("Sled DB registry lock poisoned"))?;
    if let Some(db) = dbs.remove(path) {
        db.flush()?;
    }
    Ok(())
}

/// Flushes on a blocking thread: concurrent `Tree::flush_async` calls deadlock in sled 0.34.
pub(crate) async fn flush(tree: &Tree) -> anyhow::Result<()> {
    let tree = tree.clone();
    tokio::task::spawn_blocking(move || tree.flush()).await??;
    Ok(())
}

impl SledPublisher {
    pub fn new(config: &SledConfig) -> anyhow::Result<Self> {
        let db = get_or_open_db(&config.path).context("Failed to open Sled DB")?;
        let tree_name = config.tree.as_deref().unwrap_or("default");
        let tree = db
            .open_tree(tree_name)
            .context("Failed to open Sled tree")?;
        Ok(Self { db, tree })
    }
}

#[async_trait]
impl MessagePublisher for SledPublisher {
    async fn send(&self, mut message: CanonicalMessage) -> Result<Sent, PublisherError> {
        // Source/provenance keys are per-hop context, not persisted fields.
        message.strip_source_metadata();
        let id = self
            .db
            .generate_id()
            .map_err(|e| PublisherError::Retryable(anyhow!(e)))?;
        let key = id.to_be_bytes();
        let value =
            serde_json::to_vec(&message).map_err(|e| PublisherError::NonRetryable(anyhow!(e)))?;

        self.tree
            .insert(key, value)
            .map_err(|e| PublisherError::Retryable(anyhow!(e)))?;

        flush(&self.tree).await.map_err(PublisherError::Retryable)?;
        Ok(Sent::Ack)
    }

    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        trace!(count = messages.len(), message_ids = ?LazyMessageIds(&messages), "Publishing batch to Sled");
        let mut batch = sled::Batch::default();
        for mut message in messages {
            // Source/provenance keys are per-hop context, not persisted fields.
            message.strip_source_metadata();
            let id = self
                .db
                .generate_id()
                .map_err(|e| PublisherError::Retryable(anyhow!(e)))?;
            let key = id.to_be_bytes();
            let value = serde_json::to_vec(&message)
                .map_err(|e| PublisherError::NonRetryable(anyhow!(e)))?;
            batch.insert(&key, value);
        }
        self.tree
            .apply_batch(batch)
            .map_err(|e| PublisherError::Retryable(anyhow!(e)))?;
        flush(&self.tree).await.map_err(PublisherError::Retryable)?;

        Ok(SentBatch::Ack)
    }

    async fn status(&self) -> EndpointStatus {
        let (healthy, error) = match self.tree.first() {
            Ok(_) => (true, None),
            Err(e) => (false, Some(format!("Sled error: {}", e))),
        };
        EndpointStatus {
            healthy,
            target: String::from_utf8_lossy(&self.tree.name()).to_string(),
            error,
            ..Default::default()
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Messages handed out in queue mode: they wait in the inflight tree until they are settled.
/// Dropped without a commit, they go back to the queue.
struct Inflight {
    tree: Tree,
    inflight_tree: Tree,
    items: Vec<(IVec, IVec)>,
}

impl Inflight {
    fn give_back(&mut self) -> anyhow::Result<()> {
        if self.items.is_empty() {
            return Ok(());
        }
        (&self.tree, &self.inflight_tree)
            .transaction(|(t_main, t_inflight)| {
                for (key, value) in &self.items {
                    if t_inflight.remove(key)?.is_some() {
                        t_main.insert(key, value)?;
                    }
                }
                Ok(())
            })
            .map_err(|e: sled::transaction::TransactionError<()>| anyhow!("{:?}", e))?;
        self.items.clear();
        Ok(())
    }

    /// Forgets the acked messages; the nacked ones and those without a disposition go back.
    /// Plain removes: every sled batch or transaction costs two disk syncs of its own.
    fn settle(mut self, dispositions: Vec<MessageDisposition>) -> anyhow::Result<()> {
        let mut dispositions = dispositions.into_iter();
        let mut open = std::mem::take(&mut self.items).into_iter();
        while let Some((key, value)) = open.next() {
            match dispositions.next() {
                Some(MessageDisposition::Nack) | None => self.items.push((key, value)),
                Some(disposition) => {
                    if matches!(disposition, MessageDisposition::Reply(_)) {
                        tracing::debug!("Sled consumer cannot send a reply; dropping it");
                    }
                    if let Err(error) = self.inflight_tree.remove(&key) {
                        self.items.push((key, value));
                        self.items.extend(open);
                        return Err(error.into());
                    }
                }
            }
        }
        self.give_back()
    }
}

impl Drop for Inflight {
    fn drop(&mut self) {
        if let Err(e) = self.give_back() {
            tracing::warn!(error = %e, "Sled messages dropped without a commit stay inflight until the next start");
        }
    }
}

pub struct SledConsumer {
    _db: Db,
    tree: Tree,
    inflight_tree: Tree,
    notify_rx: async_channel::Receiver<()>,
    delete_after_read: bool,
    last_key: Option<IVec>,
    /// Drain mode: only then does an idle wait time out into an empty batch.
    exit_on_empty: bool,
}

impl SledConsumer {
    pub fn new(config: &SledConfig) -> anyhow::Result<Self> {
        let db = get_or_open_db(&config.path).context("Failed to open Sled DB")?;
        let tree_name = config.tree.as_deref().unwrap_or("default");
        let tree = db
            .open_tree(tree_name)
            .context("Failed to open Sled tree")?;
        let inflight_tree = db
            .open_tree(format!("{}_inflight", tree_name))
            .context("Failed to open Sled inflight tree")?;

        if config.delete_after_read && !inflight_tree.is_empty() {
            let inflight_items: Vec<_> = inflight_tree.iter().collect::<Result<_, _>>()?;
            if !inflight_items.is_empty() {
                tracing::info!(
                    "Found {} inflight messages from previous Sled session, attempting recovery...",
                    inflight_items.len()
                );
                let (tree_ref, inflight_tree_ref) = (&tree, &inflight_tree);
                let tx_result: Result<(), _> =
                    (tree_ref, inflight_tree_ref).transaction(|(t_main, t_inflight)| {
                        for (key, value) in &inflight_items {
                            t_main.insert(key, value)?;
                            t_inflight.remove(key)?;
                        }
                        Ok::<(), sled::transaction::ConflictableTransactionError<()>>(())
                    });
                if let Err(e) = tx_result {
                    return Err(anyhow!("Failed to recover inflight Sled messages: {:?}", e));
                }
            }
        }

        let subscriber = tree.watch_prefix(vec![]);
        let (tx, rx) = async_channel::bounded(1);

        std::thread::spawn(move || {
            let mut subscriber = subscriber;
            loop {
                match subscriber.next_timeout(Duration::from_millis(100)) {
                    // Never block here: an undrained subscriber stalls every write to the tree.
                    Ok(_event) => {
                        if let Err(async_channel::TrySendError::Closed(_)) = tx.try_send(()) {
                            break;
                        }
                    }
                    Err(_) => {
                        if tx.is_closed() {
                            break;
                        }
                    }
                }
                if tx.is_closed() {
                    break;
                }
            }
        });

        let last_key = if !config.read_from_start {
            tree.last().map_err(|e| anyhow!(e))?.map(|(k, _)| k)
        } else {
            None
        };

        Ok(Self {
            _db: db,
            tree,
            inflight_tree,
            notify_rx: rx,
            delete_after_read: config.delete_after_read,
            last_key,
            exit_on_empty: false,
        })
    }

    /// Takes up to `max` messages that are there now; in queue mode they move to the inflight tree.
    fn take_ready(&mut self, max: usize) -> anyhow::Result<Vec<(IVec, IVec)>> {
        if !self.delete_after_read {
            let start = match &self.last_key {
                Some(key) => Bound::Excluded(key),
                None => Bound::Unbounded,
            };
            let items = self
                .tree
                .range::<&IVec, _>((start, Bound::Unbounded))
                .take(max)
                .collect::<Result<Vec<_>, _>>()?;
            if let Some((key, _)) = items.last() {
                self.last_key = Some(key.clone());
            }
            return Ok(items);
        }
        loop {
            let found = self
                .tree
                .iter()
                .take(max)
                .collect::<Result<Vec<_>, _>>()?;
            if found.is_empty() {
                return Ok(found);
            }
            // Another consumer may have taken some of them in the meantime.
            let taken = (&self.tree, &self.inflight_tree)
                .transaction(|(t_main, t_inflight)| {
                    let mut taken = Vec::with_capacity(found.len());
                    for (key, _) in &found {
                        if let Some(value) = t_main.remove(key)? {
                            t_inflight.insert(key, &value)?;
                            taken.push((key.clone(), value));
                        }
                    }
                    Ok(taken)
                })
                .map_err(|e: sled::transaction::TransactionError<()>| anyhow!("{:?}", e))?;
            if !taken.is_empty() {
                return Ok(taken);
            }
        }
    }

    /// Waits for at least one message. Cancel safe: nothing is taken before the last await.
    async fn next_items(&mut self, max: usize) -> Result<Vec<(IVec, IVec)>, ConsumerError> {
        loop {
            let items = self.take_ready(max).map_err(ConsumerError::Connection)?;
            if !items.is_empty() {
                return Ok(items);
            }
            if self.notify_rx.recv().await.is_err() {
                return Err(ConsumerError::EndOfStream);
            }
        }
    }
}

#[async_trait]
impl MessageConsumer for SledConsumer {
    // Acking removes each message from the inflight tree by key (or is a no-op when
    // not deleting), so commits are independent and order-free.
    fn commit_requires_order(&self) -> bool {
        false
    }
    fn set_exit_on_empty(&mut self, exit_on_empty: bool) {
        self.exit_on_empty = exit_on_empty;
    }
    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        if max_messages == 0 {
            return Ok(ReceivedBatch {
                messages: Vec::new(),
                commit: Box::new(|_| Box::pin(async { Ok(()) })),
            });
        }
        let exit_on_empty = self.exit_on_empty;
        let Some(items) =
            crate::traits::drain_gated(exit_on_empty, self.next_items(max_messages)).await
        else {
            return Ok(ReceivedBatch::empty());
        };
        let items = items?;

        let messages = items
            .iter()
            .map(|(_, value)| {
                // A value some other writer put there must not stop the queue.
                serde_json::from_slice(value).unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "Sled value is not a stored message; delivering it as a raw payload");
                    CanonicalMessage::new(value.to_vec(), None)
                })
            })
            .collect();

        let inflight = self.delete_after_read.then(|| Inflight {
            tree: self.tree.clone(),
            inflight_tree: self.inflight_tree.clone(),
            items,
        });
        Ok(ReceivedBatch {
            messages,
            commit: Box::new(move |dispositions| {
                Box::pin(async move {
                    match inflight {
                        Some(inflight) => inflight.settle(dispositions),
                        None => Ok(()),
                    }
                })
            }),
        })
    }

    async fn status(&self) -> EndpointStatus {
        // Note: Tree::len() is O(n) in sled and can be expensive for large trees.
        let (healthy, error, pending, inflight) = match flush(&self.tree).await {
            Ok(_) => (
                true,
                None,
                Some(self.tree.len()),
                Some(self.inflight_tree.len()),
            ),
            Err(e) => (false, Some(format!("Sled flush failed: {}", e)), None, None),
        };

        EndpointStatus {
            healthy,
            target: String::from_utf8_lossy(&self.tree.name()).to_string(),
            pending,
            error,
            details: serde_json::json!({
                "inflight": inflight
            }),
            ..Default::default()
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CanonicalMessage;
    use tempfile::tempdir;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn test_sled_queue_mode() {
        let dir = tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let config = SledConfig {
            path: path.clone(),
            tree: None,
            read_from_start: true,
            delete_after_read: true,
        };

        let publisher = SledPublisher::new(&config).unwrap();
        let mut consumer = SledConsumer::new(&config).unwrap();

        let msg = CanonicalMessage::new(b"queue_item".to_vec(), None);
        publisher.send(msg.clone()).await.unwrap();

        let received = timeout(Duration::from_secs(2), consumer.receive())
            .await
            .expect("Timed out waiting for message")
            .unwrap();

        assert_eq!(received.message.payload, msg.payload);

        // Commit (Ack)
        (received.commit)(MessageDisposition::Ack).await.unwrap();

        // Verify DB is empty
        let db = get_or_open_db(&path).unwrap();
        let tree = db.open_tree("default").unwrap();
        assert!(tree.is_empty());
        close_db(&path).unwrap();
    }

    #[tokio::test]
    async fn test_sled_topic_mode() {
        let dir = tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let config = SledConfig {
            path: path.clone(),
            tree: Some("topic".to_string()),
            read_from_start: true,
            delete_after_read: false,
        };

        let publisher = SledPublisher::new(&config).unwrap();
        let mut consumer = SledConsumer::new(&config).unwrap();

        let msg1 = CanonicalMessage::new(b"msg1".to_vec(), None);
        publisher.send(msg1.clone()).await.unwrap();

        let received1 = timeout(Duration::from_secs(2), consumer.receive())
            .await
            .expect("Timed out waiting for msg1")
            .unwrap();
        assert_eq!(received1.message.payload, msg1.payload);

        let msg2 = CanonicalMessage::new(b"msg2".to_vec(), None);
        publisher.send(msg2.clone()).await.unwrap();

        let received2 = timeout(Duration::from_secs(2), consumer.receive())
            .await
            .expect("Timed out waiting for msg2")
            .unwrap();
        assert_eq!(received2.message.payload, msg2.payload);
        close_db(&path).unwrap();
    }

    #[tokio::test]
    async fn test_sled_nack_requeue() {
        let dir = tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let config = SledConfig {
            path: path.clone(),
            tree: None,
            read_from_start: true,
            delete_after_read: true,
        };

        let publisher = SledPublisher::new(&config).unwrap();
        let mut consumer = SledConsumer::new(&config).unwrap();

        let msg = CanonicalMessage::new(b"retry_me".to_vec(), None);
        publisher.send(msg.clone()).await.unwrap();

        // Receive and Nack
        let received = consumer.receive().await.unwrap();
        (received.commit)(MessageDisposition::Nack).await.unwrap();

        // Should be available again
        let received_retry = timeout(Duration::from_secs(2), consumer.receive())
            .await
            .expect("Timed out waiting for retry")
            .unwrap();

        assert_eq!(received_retry.message.payload, msg.payload);
        close_db(&path).unwrap();
    }

    fn queue(path: &str) -> SledConfig {
        SledConfig {
            path: path.to_string(),
            tree: None,
            read_from_start: true,
            delete_after_read: true,
        }
    }

    async fn next_payload(consumer: &mut SledConsumer) -> Vec<u8> {
        let received = timeout(Duration::from_secs(2), consumer.receive())
            .await
            .expect("a message is waiting")
            .unwrap();
        let payload = received.message.payload.to_vec();
        (received.commit)(MessageDisposition::Ack).await.unwrap();
        payload
    }

    #[tokio::test]
    async fn a_message_dropped_without_a_commit_goes_back_to_the_queue() {
        let dir = tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let publisher = SledPublisher::new(&queue(&path)).unwrap();
        let mut consumer = SledConsumer::new(&queue(&path)).unwrap();
        for payload in ["one", "two", "three"] {
            publisher.send(payload.into()).await.unwrap();
        }

        drop(consumer.receive().await.unwrap());
        let batch = consumer.receive_batch(2).await.unwrap();
        assert_eq!(batch.messages[0].payload.as_ref(), b"one");
        // One disposition for two messages: the second was never settled.
        (batch.commit)(vec![MessageDisposition::Ack]).await.unwrap();

        assert_eq!(next_payload(&mut consumer).await, b"two");
        assert_eq!(next_payload(&mut consumer).await, b"three");
        close_db(&path).unwrap();
    }

    #[tokio::test]
    async fn a_batch_is_settled_message_by_message() {
        let dir = tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let publisher = SledPublisher::new(&queue(&path)).unwrap();
        let mut consumer = SledConsumer::new(&queue(&path)).unwrap();
        for payload in ["one", "two", "three"] {
            publisher.send(payload.into()).await.unwrap();
        }

        let batch = consumer.receive_batch(10).await.unwrap();
        assert_eq!(batch.messages.len(), 3);
        use MessageDisposition::{Ack, Nack};
        (batch.commit)(vec![Ack, Nack, Ack]).await.unwrap();

        assert!(consumer.inflight_tree.is_empty());
        assert_eq!(next_payload(&mut consumer).await, b"two");
        assert!(consumer.tree.is_empty());
        close_db(&path).unwrap();
    }

    #[test]
    fn writes_do_not_stall_while_the_consumer_is_busy() {
        // More writes than sled buffers for an undrained watcher (1024 events).
        const COUNT: u64 = 1200;
        let dir = tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let publisher = SledPublisher::new(&queue(&path)).unwrap();
        let consumer = SledConsumer::new(&queue(&path)).unwrap();
        let tree = publisher.tree.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        // Its own thread: a stalled sled write blocks the thread, so the deadline sits outside.
        std::thread::spawn(move || {
            for i in 0..COUNT {
                tree.insert(i.to_be_bytes(), "item").unwrap();
            }
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("writes finish while the consumer reads nothing");
        assert_eq!(publisher.tree.len(), COUNT as usize);
        drop(consumer);
        close_db(&path).unwrap();
    }

    #[tokio::test]
    async fn a_value_that_is_no_message_does_not_stop_the_queue() {
        let dir = tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let publisher = SledPublisher::new(&queue(&path)).unwrap();
        let mut consumer = SledConsumer::new(&queue(&path)).unwrap();
        publisher.tree.insert([0u8; 4], "foreign").unwrap();
        publisher.send("ours".into()).await.unwrap();

        let batch = consumer.receive_batch(2).await.unwrap();
        let payloads: Vec<&[u8]> = batch.messages.iter().map(|m| m.payload.as_ref()).collect();
        assert_eq!(payloads, [b"foreign".as_slice(), b"ours"]);
        close_db(&path).unwrap();
    }

    #[tokio::test]
    async fn test_sled_status() {
        let dir = tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let config = SledConfig {
            path: path.clone(),
            tree: Some("status_tree".to_string()),
            ..Default::default()
        };

        let publisher = SledPublisher::new(&config).unwrap();
        let status = publisher.status().await;
        assert!(status.healthy);
        assert_eq!(status.target, "status_tree");
        close_db(&path).unwrap();
    }
}
