//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The event store behind `subscribe` with deletion, fed from the file.

use crate::event_store::{EventStore, RetentionPolicy};
use crate::models::FileFormat;
use crate::traits::ConsumerError;
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use tokio::fs::OpenOptions;
use tokio::io::BufReader;
use tokio::sync::Mutex;
use tracing::trace;

use super::get_file_lock;
use super::records::{
    MAX_READ_ERRORS, READ_RETRY, partial_record_settled, read_gave_up, read_options, read_record,
    remove_lines_from_file,
};
use crate::codec::CsvDialect;
use crate::codec::csv::CsvHeader;
use crate::codec::format::parse_message;

/// The failed tries in a row of a feed to read its file, and why the last one failed.
#[derive(Default)]
pub(super) struct FeedErrors(StdMutex<(u32, String)>);

impl FeedErrors {
    fn add(&self, path: &str, error: &std::io::Error) {
        let mut errors = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *errors = (errors.0.saturating_add(1), read_gave_up(path, error));
    }

    fn reset(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).0 = 0;
    }

    /// Whether an idle store means that the file was read to its end. `Err`: a drain gives up.
    pub(super) fn at_eof(&self) -> Result<bool, ConsumerError> {
        let errors = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if errors.0 >= MAX_READ_ERRORS {
            return Err(ConsumerError::Permanent(anyhow::anyhow!(errors.1.clone())));
        }
        Ok(errors.0 == 0)
    }
}

pub(super) type FileEventStore = (Weak<EventStore>, Arc<FeedErrors>);

pub(super) static FILE_EVENT_STORES: Lazy<Mutex<HashMap<String, FileEventStore>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

struct FileFeedState {
    /// For Consume mode: number of lines currently buffered in EventStore.
    lines_in_memory: usize,
}

/// Most lines a subscribe + delete store holds that no subscriber has received yet.
const MAX_UNREAD_LINES: u64 = 10_000;

/// Creates an EventStore backed by a file.
/// The EventStore acts as an in-memory buffer for the file content, allowing unified handling of Consume and Subscribe modes.
pub(super) async fn create_file_event_store(
    path: &str,
    delimiter: Vec<u8>,
    format: FileFormat,
) -> anyhow::Result<(Arc<EventStore>, Arc<FeedErrors>)> {
    let path = path.to_string();
    // Shared state to coordinate the reader and the drop (delete) logic.
    let feed_state = Arc::new(Mutex::new(FileFeedState { lines_in_memory: 0 }));

    // Lock to serialize file modification operations
    let file_op_lock = get_file_lock(&path);

    let feed_state_clone = feed_state.clone();
    let path_clone = path.clone();
    let file_op_lock_clone = file_op_lock.clone();
    let delimiter_clone = delimiter.clone();
    let format_gc = format.clone();

    // Never drop unacked lines: the drop callback deletes them from the file. The reader
    // bounds memory instead (`MAX_UNREAD_LINES`).
    let retention = RetentionPolicy {
        gc_interval: std::time::Duration::ZERO,
        max_count: None,
        max_age: None,
        ..Default::default()
    };
    // Use immediate GC for file stores to ensure files are truncated promptly on ack.

    // 1. Create EventStore with on_drop callback
    let store = Arc::new(
        EventStore::new(retention).with_async_drop_callback(move |events| {
            let count = events.len();
            let state = feed_state_clone.clone();
            let path = path_clone.clone();
            let file_op_lock = file_op_lock_clone.clone();
            let delimiter = delimiter_clone.clone();
            let format = format_gc.clone();

            // Awaited by the ack, so acked lines are gone before the commit returns.
            Box::pin(async move {
                if count == 0 {
                    return;
                }
                // Serialize file operations to prevent race conditions between multiple GCs
                let _guard = file_op_lock.lock().await;

                if let Err(e) = remove_lines_from_file(
                    &path,
                    0,
                    count,
                    &delimiter,
                    &format,
                    &CsvDialect::default(),
                )
                .await
                {
                    // The lines stay counted, so this run skips them; a restart reads
                    // them again.
                    tracing::error!("Failed to remove lines from file {}: {}", path, e);
                } else {
                    let mut s = state.lock().await;
                    s.lines_in_memory = s.lines_in_memory.saturating_sub(count);
                    trace!("Removed {} lines from {}", count, path);
                }
            })
        }),
    );

    // 2. Spawn background reader task
    let store_weak = Arc::downgrade(&store);
    let errors = Arc::new(FeedErrors::default());
    let feed_errors = errors.clone();
    let path_clone = path.clone();
    let feed_state_clone = feed_state.clone();
    let file_op_lock_clone = file_op_lock.clone();
    let format_clone = format;

    tokio::spawn(async move {
        let mut current_sleep = std::time::Duration::from_millis(1);
        const MAX_SLEEP: std::time::Duration = std::time::Duration::from_millis(100);
        // CSV is not supported in this backend (Subscribe + delete); see FileConsumer::new.
        let mut csv_header: Option<CsvHeader> = None;
        let mut held_partial = None;

        loop {
            // Check if the store is still alive
            let store_clone = match store_weak.upgrade() {
                Some(s) => s,
                None => break, // Exit if EventStore is dropped
            };

            // Acquire file op lock first to coordinate with GC
            let file_guard = Some(file_op_lock_clone.lock().await);

            let mut state = feed_state_clone.lock().await;

            // Open file
            let file_res = OpenOptions::from(read_options(&path_clone))
                .open(&path_clone)
                .await;
            let file = match file_res {
                Ok(f) => f,
                Err(e) => {
                    tracing::error!("Failed to open file {}: {}", path_clone, e);
                    feed_errors.add(&path_clone, &e);
                    drop(state);
                    drop(file_guard);
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    continue;
                }
            };

            // Position the reader
            // In consume mode, we skip lines that are already buffered in memory
            // because they are still in the file (until dropped).
            let mut reader = BufReader::new(file);
            let mut lines_skipped = 0;
            let mut error = None;
            let lines_to_skip = state.lines_in_memory;
            while lines_skipped < lines_to_skip {
                let mut buf = Vec::new();
                match read_record(
                    &mut reader,
                    &delimiter,
                    &format_clone,
                    &CsvDialect::default(),
                    &mut buf,
                )
                .await
                {
                    Ok(0) => break, // EOF
                    Ok(_) => lines_skipped += 1,
                    Err(e) => {
                        tracing::error!("Error skipping lines in {}: {}", path_clone, e);
                        error = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = error {
                feed_errors.add(&path_clone, &e);
                drop(state);
                drop(file_guard);
                tokio::time::sleep(READ_RETRY).await;
                continue;
            }
            // Release file op lock to allow publisher to write while we read
            drop(file_guard);

            // Keep the same reader: its buffer already holds the bytes after the skipped lines.
            let mut lines_read = 0;
            let mut batch = Vec::with_capacity(128);
            let mut pending_partial = false;

            while store_clone.unread() < MAX_UNREAD_LINES {
                let mut buffer = Vec::new();
                match read_record(
                    &mut reader,
                    &delimiter,
                    &format_clone,
                    &CsvDialect::default(),
                    &mut buffer,
                )
                .await
                {
                    Ok(0) => break,
                    Ok(_)
                        if !buffer.ends_with(&delimiter)
                            && !partial_record_settled(&mut held_partial, buffer.len()) =>
                    {
                        pending_partial = true;
                        break;
                    }
                    Ok(_) => {
                        if buffer.ends_with(&delimiter) {
                            buffer.truncate(buffer.len() - delimiter.len());
                        }
                        if delimiter.len() == 1 && delimiter[0] == b'\n' && buffer.ends_with(b"\r")
                        {
                            buffer.pop();
                        }
                        if let Some(msg) = parse_message(&buffer, &format_clone, &mut csv_header) {
                            batch.push(msg);
                        }
                        lines_read += 1;

                        state.lines_in_memory += 1;

                        if batch.len() >= 128 {
                            store_clone.append_batch(std::mem::take(&mut batch)).await;
                            batch.reserve(128);
                        }
                    }
                    Err(e) => {
                        tracing::error!("Error reading from {}: {}", path_clone, e);
                        error = Some(e);
                        break;
                    }
                }
            }

            if !batch.is_empty() {
                store_clone.append_batch(batch).await;
            }
            if !pending_partial {
                held_partial = None;
            }

            drop(state); // Release lock before sleeping

            if let Some(e) = error {
                feed_errors.add(&path_clone, &e);
                tokio::time::sleep(READ_RETRY).await;
                continue;
            }
            feed_errors.reset();

            // If we didn't read anything, sleep a bit (polling)
            if lines_read == 0 {
                tokio::time::sleep(current_sleep).await;
                current_sleep = std::cmp::min(current_sleep * 2, MAX_SLEEP);
            } else {
                current_sleep = std::time::Duration::from_millis(1);
            }
        }
    });

    Ok((store, errors))
}
