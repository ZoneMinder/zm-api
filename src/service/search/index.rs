//! Indexing events as they happen.
//!
//! Ingest is one task for all cameras, and a camera's recording waits for its
//! answer. So it only says which event has something new
//! ([`super::SearchService::queue_event`]). One task here takes those ids in
//! turn, reads what the database has by then, and waits for the model server.
//! What it can't index, or has no room for, is left to the
//! [`super::backfill`].

use std::sync::Arc;

use tokio::sync::mpsc;
use tracing::warn;

use super::provider::EmbeddingProvider;
use super::store::{EmbedKind, UpsertItem, VectorStore};
use super::{SearchError, SearchResult};

/// How many events may wait for their turn.
const ROOM: usize = 1000;

/// Where to send the ids of events that have something new.
#[derive(Clone)]
pub struct IndexQueue(mpsc::Sender<u64>);

impl IndexQueue {
    /// Start the task that takes from the queue. It ends with the last sender.
    pub fn start(store: Arc<dyn VectorStore>, embed: Arc<dyn EmbeddingProvider>) -> Self {
        Self::with_room(ROOM, store, embed)
    }

    fn with_room(
        room: usize,
        store: Arc<dyn VectorStore>,
        embed: Arc<dyn EmbeddingProvider>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel(room);
        tokio::spawn(async move {
            while let Some(event_id) = rx.recv().await {
                if let Err(e) = index(&*store, &*embed, event_id).await {
                    warn!("event search: event {event_id} is not indexed for now: {e}");
                }
            }
        });
        Self(tx)
    }

    /// Never waits. `false` when there was no room.
    pub(super) fn send(&self, event_id: u64) -> bool {
        let sent = self.0.try_send(event_id).is_ok();
        if !sent {
            warn!(
                "event search: event {event_id} is not indexed for now: too many others are waiting"
            );
        }
        sent
    }
}

/// Bring the row of an event up to date.
async fn index(
    store: &dyn VectorStore,
    embed: &dyn EmbeddingProvider,
    event_id: u64,
) -> SearchResult<()> {
    let Some(event) = store.event(event_id).await? else {
        return Ok(());
    };
    let text = event.words();
    if text.is_empty() {
        return Ok(());
    }
    // An event with only labels never replaces a row that has a text.
    let described = !event.text.trim().is_empty();
    let classes = event.classes();
    if (!described || event.indexed.as_deref() == Some(text.as_str()))
        && store.set_classes(event_id, &classes).await?
    {
        return Ok(());
    }
    let vec = embed
        .embed(std::slice::from_ref(&text))
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| SearchError::Provider("embed returned no vector".into()))?;
    let item = UpsertItem {
        event_id,
        monitor_id: event.monitor_id,
        ts: event.ts,
        kind: EmbedKind::Text,
        vec,
        classes,
        text,
    };
    if described {
        return store.upsert(&[item]).await;
    }
    store.insert_new(std::slice::from_ref(&item)).await?;
    store.set_classes(event_id, &item.classes).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::provider::mock::MockInference;
    use super::super::store::NullVectorStore;
    use super::*;

    #[tokio::test]
    async fn a_full_queue_drops_and_does_not_wait() {
        let embed = Arc::new(MockInference { dim: 4 });
        // The task gets no turn before this test waits for something.
        let queue = IndexQueue::with_room(2, Arc::new(NullVectorStore), embed);
        assert!(queue.send(1));
        assert!(queue.send(2));
        assert!(!queue.send(3));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(queue.send(4), "there is room again");
    }
}
