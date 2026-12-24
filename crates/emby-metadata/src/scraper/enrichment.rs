//! Keep person lookups off the item scrape and share their concurrency limit
//! across libraries. A full queue leaves the persisted stub eligible for retry.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use emby_core::concurrency::{InflightClaimSet, InflightGuard, lock_unpoisoned};
use emby_db::repo::people::{
    PortraitSnapshot, cache_item_person_projection, claim_metadata_refreshes,
};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tracing::warn;

use super::{PersonInfo, refresh_person};
use crate::tmdb::TmdbProvider;

const CAPACITY: usize = 256;
const WORKERS: usize = 2;

pub(super) struct ActorBatch {
    pub pool: PgPool,
    pub item_id: i64,
    pub provider: TmdbProvider,
    pub client: reqwest::Client,
    pub cache_dir: PathBuf,
    pub language: String,
}

struct Job {
    batch: Arc<ActorBatch>,
    snapshot: PortraitSnapshot,
    credit: PersonInfo,
    _claim: InflightGuard<String>,
}

impl Job {
    async fn run(self) {
        let batch = self.batch;
        refresh_person(
            &batch.pool,
            &batch.provider,
            &batch.client,
            &batch.cache_dir,
            &batch.language,
            self.snapshot,
            self.credit,
        )
        .await;
        // Refresh the projection once, after the last person in this batch.
        if let Some(batch) = Arc::into_inner(batch)
            && let Err(error) = cache_item_person_projection(&batch.pool, batch.item_id).await
        {
            warn!(%error, "Cannot refresh person image projection");
        }
    }
}

pub(super) struct ActorEnrichmentQueue {
    tx: mpsc::Sender<Job>,
    claims: InflightClaimSet<String>,
}

impl ActorEnrichmentQueue {
    pub(super) fn global() -> Arc<Self> {
        static QUEUE: Mutex<Option<Arc<ActorEnrichmentQueue>>> = Mutex::new(None);
        let mut queue = lock_unpoisoned(&QUEUE);
        if let Some(active) = queue.as_ref().filter(|q| !q.tx.is_closed()) {
            return active.clone();
        }
        let (tx, rx) = mpsc::channel::<Job>(CAPACITY);
        let receiver = Arc::new(tokio::sync::Mutex::new(rx));
        for _ in 0..WORKERS {
            let receiver = receiver.clone();
            tokio::spawn(async move {
                loop {
                    let job = receiver.lock().await.recv().await;
                    let Some(job) = job else { break };
                    job.run().await;
                }
            });
        }
        let active = Arc::new(Self {
            tx,
            claims: InflightClaimSet::new(),
        });
        *queue = Some(active.clone());
        active
    }

    fn reserve(&self, id: &str) -> Option<(mpsc::Permit<'_, Job>, InflightGuard<String>)> {
        let permit = self.tx.try_reserve().ok()?;
        let claim = self.claims.try_claim(id.to_owned())?;
        Some((permit, claim))
    }

    pub(super) async fn enqueue(&self, batch: ActorBatch, people: HashMap<String, PersonInfo>) {
        // Reserve both queue space and the local identity before recording a
        // database refresh attempt. Never spend the retry window on dropped jobs.
        let mut reserved: HashMap<_, _> = people
            .into_iter()
            .filter(|(_, person)| person.provider_ids.contains_key("Tmdb"))
            .filter_map(|(id, credit)| Some((id.clone(), (self.reserve(&id)?, credit))))
            .collect();
        if reserved.is_empty() {
            return;
        }
        let keys: Vec<_> = reserved.keys().cloned().collect();
        let snapshots = match claim_metadata_refreshes(&batch.pool, &keys).await {
            Ok(snapshots) => snapshots,
            Err(error) => {
                warn!(%error, "Cannot reserve person metadata refreshes");
                return;
            }
        };
        let batch = Arc::new(batch);
        let pending: Vec<_> = snapshots
            .into_iter()
            .filter_map(|snapshot| {
                let ((permit, claim), credit) = reserved.remove(&snapshot.identity_key)?;
                Some((
                    permit,
                    Job {
                        batch: batch.clone(),
                        snapshot,
                        credit,
                        _claim: claim,
                    },
                ))
            })
            .collect();
        drop(batch);
        for (permit, job) in pending {
            permit.send(job);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_credits_share_a_claim_and_release_capacity_when_dropped() {
        let (tx, _rx) = mpsc::channel(2);
        let queue = ActorEnrichmentQueue {
            tx,
            claims: InflightClaimSet::new(),
        };
        let first = queue.reserve("one");
        assert!(first.is_some());
        assert!(queue.reserve("one").is_none());
        let second = queue.reserve("two");
        assert!(second.is_some());
        assert!(queue.reserve("three").is_none());
        assert!(!queue.claims.is_claimed(&"three".to_owned()));
        drop(first);
        assert!(queue.reserve("one").is_some());
        drop(second);
        assert!(queue.claims.is_empty());
    }
}
