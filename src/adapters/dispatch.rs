use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Semaphore, oneshot},
    task::JoinSet,
};

type Peer = (&'static str, String);

// One dispatcher per long-poll adapter. Waiting for an earlier reply in the
// same chat must not consume a slot for active work.
pub(super) struct Replies {
    tasks: JoinSet<Option<i64>>,
    tails: HashMap<Peer, oneshot::Receiver<()>>,
    slots: Arc<Semaphore>,
    pending: BTreeSet<i64>,
    next: i64,
}

impl Replies {
    pub fn new() -> Self {
        Self {
            tasks: JoinSet::new(),
            tails: HashMap::new(),
            slots: Arc::new(Semaphore::new(32)),
            pending: BTreeSet::new(),
            next: 0,
        }
    }

    async fn finish_one(&mut self) -> anyhow::Result<()> {
        if let Some(id) = self.tasks.join_next().await.expect("non-empty reply set")? {
            self.pending.remove(&id);
        }
        Ok(())
    }

    pub async fn submit(
        &mut self,
        peer: Peer,
        update: Option<i64>,
        name: &'static str,
        reply: impl Future<Output = anyhow::Result<()>> + Send + 'static,
    ) -> anyhow::Result<()> {
        if self.tasks.len() >= 100 {
            self.finish_one().await?;
        }
        if let Some(id) = update {
            self.pending.insert(id);
        }
        self.tails
            .retain(|_, tail| matches!(tail.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        let (done, tail) = oneshot::channel();
        let previous = self.tails.insert(peer, tail);
        let slots = self.slots.clone();
        self.tasks.spawn(async move {
            let result = crate::telemetry::request(name, async {
                let _slot = crate::telemetry::request("dispatch.wait", async {
                    if let Some(previous) = previous {
                        let _ = previous.await;
                    }
                    slots.acquire().await
                })
                .await?;
                reply.await
            })
            .await;
            if result.is_err() {
                tracing::warn!(operation = name, "Chat reply failed");
            }
            let _ = done.send(());
            update
        });
        Ok(())
    }

    // Already dispatched updates can reappear while earlier replies are pending.
    pub fn fresh_telegram(&mut self, id: i64) -> bool {
        if id < self.next {
            return false;
        }
        self.next = id + 1;
        true
    }

    // Telegram confirms every lower update_id on the next getUpdates.
    // Re-read the unconfirmed suffix at most once a second during slow sends.
    pub async fn telegram_offset(&mut self) -> anyhow::Result<i64> {
        let drain = async {
            while !self.tasks.is_empty() {
                self.finish_one().await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        if let Ok(result) = tokio::time::timeout(Duration::from_secs(1), drain).await {
            result?;
        }
        Ok(self.pending.first().copied().unwrap_or(self.next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[tokio::test]
    async fn slow_chat_does_not_block_another_or_reorder_its_own_commands() -> anyhow::Result<()> {
        let mut replies = Replies::new();
        let (release, wait) = oneshot::channel();
        let peer = ("vk_chat", "7".to_owned());
        replies
            .submit(peer.clone(), None, "vk.request", async move {
                wait.await?;
                anyhow::bail!("simulated send failure")
            })
            .await?;
        // A backlog larger than the concurrency limit must not take all slots.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for n in 1..=40 {
            let tx = tx.clone();
            replies
                .submit(peer.clone(), None, "vk.request", async move {
                    tx.send(n)?;
                    Ok(())
                })
                .await?;
        }
        replies
            .submit(("vk_user", "7".into()), None, "vk.request", async move {
                tx.send(0)?;
                Ok(())
            })
            .await?;
        assert_eq!(timeout(Duration::from_secs(2), rx.recv()).await?, Some(0));
        assert!(rx.try_recv().is_err());
        release.send(()).unwrap();
        timeout(Duration::from_secs(2), async {
            for n in 1..=40 {
                assert_eq!(rx.recv().await, Some(n));
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn telegram_repoll_keeps_unfinished_update_and_skips_duplicates() -> anyhow::Result<()> {
        let mut replies = Replies::new();
        let (release, wait) = oneshot::channel();
        assert!(replies.fresh_telegram(10));
        replies
            .submit(
                ("telegram", "1".into()),
                Some(10),
                "telegram.request",
                async move {
                    wait.await?;
                    Ok(())
                },
            )
            .await?;
        assert!(replies.fresh_telegram(12));
        replies
            .submit(
                ("telegram", "2".into()),
                Some(12),
                "telegram.request",
                async { Ok(()) },
            )
            .await?;
        assert_eq!(replies.telegram_offset().await?, 10);
        assert!(!replies.fresh_telegram(10));
        assert!(!replies.fresh_telegram(12));
        assert!(replies.fresh_telegram(13));
        let (sent, received) = oneshot::channel();
        replies
            .submit(
                ("telegram", "2".into()),
                Some(13),
                "telegram.request",
                async move {
                    sent.send(()).unwrap();
                    Ok(())
                },
            )
            .await?;
        timeout(Duration::from_secs(2), received).await??;
        release.send(()).unwrap();
        assert_eq!(replies.telegram_offset().await?, 14);
        Ok(())
    }
}
