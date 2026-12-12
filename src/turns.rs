//! Ordering and cooldowns for Discord requests.

use crate::model_lock;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedRwLockReadGuard, RwLock};

const COOLDOWN_SECONDS: u64 = 8;
const CLEANUP_INTERVAL: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Chat {
    pub guild: u64,
    pub channel: u64,
    pub user: u64,
}

impl Chat {
    pub fn new(guild: u64, channel: u64, user: u64) -> Self {
        Self {
            guild,
            channel,
            user,
        }
    }
}

#[derive(Default)]
pub struct Turns {
    registry: Mutex<Registry>,
}

#[derive(Default)]
struct Registry {
    conversations: HashMap<String, Arc<Mutex<()>>>,
    members: HashMap<(u64, u64), Arc<RwLock<()>>>,
    last_request: HashMap<Chat, Instant>,
    since_cleanup: usize,
}

impl Registry {
    fn prune_idle(&mut self) {
        self.since_cleanup += 1;
        if self.since_cleanup < CLEANUP_INTERVAL {
            return;
        }
        self.since_cleanup = 0;
        // Both active and queued turns own an Arc outside this registry.
        self.conversations
            .retain(|_, lock| Arc::strong_count(lock) > 1);
        self.members.retain(|_, lock| Arc::strong_count(lock) > 1);
        let now = Instant::now();
        self.last_request
            .retain(|_, last| cooldown_left_since(*last, now) > 0);
    }
}

#[must_use = "Keep the turn until delivery and any history write have finished"]
pub struct Turn {
    pub chat: Chat,
    pub key: String,
    _conversation: OwnedMutexGuard<()>,
    memory: OwnedRwLockReadGuard<()>,
}

impl Turn {
    /// Finish older writes across this member's channels before erasing history
    /// or changing opt-out. Keep the conversation's place while waiting.
    pub async fn with_exclusive_memory<T>(mut self, change: impl Future<Output = T>) -> (Self, T) {
        let member = Arc::clone(OwnedRwLockReadGuard::rwlock(&self.memory));
        drop(self.memory);
        let exclusive = member.write_owned().await;
        let result = change.await;
        self.memory = exclusive.downgrade();
        (self, result)
    }
}

impl Turns {
    // Reserve the thread before the Discord lookup so a faster comment cannot
    // overtake its starter. Ignore non-forum messages without touching memory.
    pub async fn enter_forum_if(
        &self,
        chat: Chat,
        eligible: impl Future<Output = bool>,
    ) -> Option<Turn> {
        let key = model_lock::forum_key(chat.channel);
        let conversation = self.lock_conversation(&key).await;
        if eligible.await {
            Some(self.start(chat, key, conversation).await)
        } else {
            None
        }
    }

    pub async fn enter(&self, chat: Chat, forum: bool) -> Turn {
        let key = if forum {
            model_lock::forum_key(chat.channel)
        } else {
            model_lock::guild_key(chat.guild, chat.channel, chat.user)
        };
        let conversation = self.lock_conversation(&key).await;
        self.start(chat, key, conversation).await
    }

    async fn lock_conversation(&self, key: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut registry = self.registry.lock().await;
            registry.prune_idle();
            registry
                .conversations
                .entry(key.to_owned())
                .or_default()
                .clone()
        };
        lock.lock_owned().await
    }

    async fn start(&self, chat: Chat, key: String, conversation: OwnedMutexGuard<()>) -> Turn {
        // A turn queued behind a forget request must not hold a read lock.
        let member = self
            .registry
            .lock()
            .await
            .members
            .entry((chat.guild, chat.user))
            .or_default()
            .clone();
        let memory = member.read_owned().await;
        Turn {
            chat,
            key,
            _conversation: conversation,
            memory,
        }
    }

    pub async fn cooldown_remaining(&self, chat: Chat) -> u64 {
        let mut registry = self.registry.lock().await;
        let now = Instant::now();
        if let Some(last) = registry.last_request.get(&chat) {
            let remaining = cooldown_left_since(*last, now);
            if remaining > 0 {
                return remaining;
            }
        }
        registry.last_request.insert(chat, now);
        0
    }

    /// Does not record a new request.
    pub async fn cooldown_left(&self, chat: Chat) -> u64 {
        self.registry
            .lock()
            .await
            .last_request
            .get(&chat)
            .map(|last| cooldown_left_since(*last, Instant::now()))
            .unwrap_or(0)
    }
}

fn cooldown_left_since(last: Instant, now: Instant) -> u64 {
    let remaining = Duration::from_secs(COOLDOWN_SECONDS).saturating_sub(now.duration_since(last));
    if remaining.is_zero() {
        0
    } else {
        remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[tokio::test]
    async fn a_members_other_channels_and_threads_can_start_immediately() {
        let turns = Turns::default();
        let first = turns.enter(Chat::new(1, 10, 2), false).await;
        let (second, forum, other_forum, other_member) = timeout(Duration::from_secs(1), async {
            tokio::join!(
                turns.enter(Chat::new(1, 11, 2), false),
                turns.enter(Chat::new(1, 12, 2), true),
                turns.enter(Chat::new(1, 13, 2), true),
                turns.enter(Chat::new(1, 10, 3), false),
            )
        })
        .await
        .expect("an independent chat waited on another conversation");
        assert_eq!(first.key, "1:10:2");
        assert_eq!(second.key, "1:11:2");
        assert_eq!(forum.key, "forum:12");
        assert_eq!(other_forum.key, "forum:13");
        assert_eq!(other_member.key, "1:10:3");
    }

    #[tokio::test]
    async fn a_slow_forum_lookup_keeps_its_place_in_the_thread() {
        let turns = Turns::default();
        let (ready, lookup) = tokio::sync::oneshot::channel();
        let opening = turns.enter_forum_if(Chat::new(1, 10, 2), async { lookup.await.unwrap() });
        let comment = turns.enter_forum_if(Chat::new(1, 10, 3), async { true });
        tokio::pin!(opening, comment);
        tokio::select! {
            biased;
            _ = &mut opening => panic!("the forum check is still pending"),
            _ = &mut comment => panic!("a later comment overtook the starter"),
            _ = std::future::ready(()) => {}
        }
        ready.send(true).unwrap();
        drop(
            timeout(Duration::from_secs(1), opening)
                .await
                .unwrap()
                .unwrap(),
        );
        let _next = timeout(Duration::from_secs(1), comment)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn one_member_chat_or_shared_forum_thread_stays_in_order() {
        let turns = Turns::default();
        for (forum, next_user) in [(false, 2), (true, 3)] {
            let active = turns.enter(Chat::new(1, 10, 2), forum).await;
            let next = turns.enter(Chat::new(1, 10, next_user), forum);
            tokio::pin!(next);
            tokio::select! {
                biased;
                _ = &mut next => panic!("overlapping turns in one conversation"),
                _ = std::future::ready(()) => {}
            }
            drop(active);
            let _next = timeout(Duration::from_secs(1), next).await.unwrap();
        }
    }

    #[tokio::test]
    async fn idle_threads_are_reclaimed_without_splitting_active_conversations() {
        let turns = Turns::default();
        let active = turns.enter(Chat::new(1, 10, 2), true).await;
        let old = turns.enter(Chat::new(1, 11, 3), true).await;
        let unused = Arc::downgrade(OwnedMutexGuard::mutex(&old._conversation));
        drop(old);
        for channel in 12..12 + CLEANUP_INTERVAL as u64 {
            drop(turns.enter(Chat::new(1, channel, 4), true).await);
        }
        assert!(unused.upgrade().is_none());
        let next = turns.enter(Chat::new(1, 10, 3), true);
        tokio::pin!(next);
        tokio::select! {
            biased;
            _ = &mut next => panic!("cleanup removed a thread that was still in use"),
            _ = std::future::ready(()) => {}
        }
        drop(active);
        let _next = timeout(Duration::from_secs(1), next).await.unwrap();
    }

    #[test]
    fn cooldown_rounds_up_a_partial_second() {
        let now = Instant::now();
        assert_eq!(cooldown_left_since(now, now), COOLDOWN_SECONDS);
        assert_eq!(
            cooldown_left_since(now - Duration::from_secs(COOLDOWN_SECONDS), now),
            0
        );
        assert_eq!(
            cooldown_left_since(now - Duration::from_secs(COOLDOWN_SECONDS - 1), now),
            1
        );
        assert_eq!(
            cooldown_left_since(now - Duration::from_millis(7_500), now),
            1
        );
    }

    #[tokio::test]
    async fn chat_cooldown_applies_to_one_member_in_one_channel() {
        let turns = Turns::default();
        let chat = Chat::new(1, 10, 2);
        assert_eq!(turns.cooldown_remaining(chat).await, 0);
        assert!(turns.cooldown_remaining(chat).await > 0);
        assert!(turns.cooldown_left(chat).await > 0);
        for unrelated in [
            Chat::new(1, 11, 2),
            Chat::new(1, 10, 3),
            Chat::new(9, 10, 2),
        ] {
            assert_eq!(turns.cooldown_left(unrelated).await, 0);
            assert_eq!(turns.cooldown_remaining(unrelated).await, 0);
        }
    }
}
