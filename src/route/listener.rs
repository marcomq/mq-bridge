//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The input of a route that serves clients, kept while only its output reconnects: the port
//! stays open, and what arrives meanwhile fails at once instead of waiting for the new output.

use super::*;
use std::time::Duration;

type Input = Box<dyn MessageConsumer>;

/// Holds the input between two attempts of a route.
#[derive(Default)]
pub(super) struct KeptListener(tokio::sync::Mutex<Option<Refusing>>);

struct Refusing {
    /// Dropped to end the task.
    stop: tokio::sync::oneshot::Sender<()>,
    /// Returns the input, or `None` once it failed itself.
    task: JoinHandle<Option<Input>>,
}

impl KeptListener {
    /// Refuses what `input` receives until the next attempt takes it.
    pub(super) async fn keep(&self, input: Input) {
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(refuse(input, stopped));
        *self.0.lock().await = Some(Refusing { stop, task });
    }

    /// The input the last attempt left, or `None` to create one.
    #[cfg_attr(not(feature = "config"), allow(dead_code))]
    pub(super) async fn take(&self) -> Option<Input> {
        let Refusing { stop, task } = self.0.lock().await.take()?;
        drop(stop);
        task.await.ok().flatten()
    }

    /// Closes the input when the route ends between two attempts.
    pub(super) async fn close(&self, route_name: &str) {
        if let Some(input) = self.take().await {
            run_consumer_disconnect_hook(route_name, &*input).await;
        }
    }
}

async fn refuse(
    mut input: Input,
    mut stopped: tokio::sync::oneshot::Receiver<()>,
) -> Option<Input> {
    loop {
        // A server's read is cancel-safe: a request not returned yet stays queued.
        let read = select! {
            biased;
            _ = &mut stopped => return Some(input),
            read = input.receive_batch(128) => read,
        };
        match read {
            Ok(batch) if batch.messages.is_empty() => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(batch) => {
                let refused = vec![MessageDisposition::Nack; batch.messages.len()];
                if let Err(err) = (batch.commit)(refused).await {
                    debug!("Could not refuse a request while the output reconnects: {err}");
                }
            }
            Err(err) => {
                warn!("The input failed while the output reconnects: {err}");
                return None;
            }
        }
    }
}
