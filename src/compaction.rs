//! Merge one batch of older forum messages per answering turn, under the thread lock.

use crate::forum::{self, ForumContextTurn, ForumMessage, History};
use crate::mcp::summaries::{Scope, Summary};
use crate::State;
use serde_json::json;
use serenity::all::{ChannelId, GetMessages, MessageId};
use serenity::http::Http;
use std::sync::atomic::Ordering;
use std::time::Duration;

const PAGE: usize = 100;
const BATCH_CHARS: usize = 16_000;

pub struct Thread<'a> {
    pub starter: &'a ForumMessage,
    pub recent: &'a [ForumMessage],
    pub current_id: u64,
    pub guild: u64,
    pub model: &'a str,
    pub repeat: bool,
}

impl Thread<'_> {
    pub async fn history(&self, state: &State, http: &Http) -> Vec<ForumContextTurn> {
        let bot_id = state.bot_id.load(Ordering::Relaxed);
        let mut history = History::new(self.current_id, self.starter, self.recent, bot_id);
        if self.repeat {
            history.items.retain(|m| m.id < self.current_id);
        }
        let raw = || history.render(&Summary::default());
        let Some(forum) = &state.forum else {
            return forum::build_context(self.current_id, self.starter, self.recent, bot_id);
        };
        if self.current_id == self.starter.id
            || (!history.overflows(&Summary::default()) && self.recent.len() < PAGE)
            || history.summary_budget() == 0
            || forum.is_paused(ChannelId::new(self.starter.id)).await
        {
            return raw();
        }
        let scope = Scope {
            guild: self.guild,
            forum: forum.forum_id.get(),
            activation: forum.activated_at_ms,
            thread: self.starter.id,
        };
        forum.summary_threads.lock().await.insert(scope.thread);
        match self.compact(state, http, scope, &history, bot_id).await {
            Ok(summary) => history.render(&summary),
            Err(error) => {
                eprintln!("Could not compact forum thread {}: {error}", scope.thread);
                raw()
            }
        }
    }

    async fn compact(
        &self,
        state: &State,
        http: &Http,
        scope: Scope,
        history: &History<'_>,
        bot_id: u64,
    ) -> Result<Summary, String> {
        let cache = &state.memory_mcp;
        let mut snapshot = cache.read_summary(scope).await?;
        let mut summary = snapshot.summary.take().unwrap_or_default();
        // A replay can precede the latest summary. It must never consume later requests
        // or move the live thread's coverage backwards.
        if summary
            .sources
            .iter()
            .any(|(id, s)| s.request >= self.current_id || (self.repeat && *id >= self.current_id))
        {
            return Ok(Summary::default());
        }
        if !summary.sources.is_empty() {
            let verified = tokio::time::timeout(
                Duration::from_secs(10),
                self.verify(http, history, bot_id, &summary, snapshot.verified),
            )
            .await
            .map_err(|_| "Forum history verification timed out")??;
            if !verified {
                if self.repeat {
                    return Ok(Summary::default());
                }
                cache.invalidate_summary(scope.thread, vec![]).await?;
                snapshot = cache.read_summary(scope).await?;
                summary = Summary::default();
            }
        }
        if self.repeat {
            return Ok(summary);
        }

        let changed = self
            .advance(state, http, history, bot_id, &mut summary)
            .await?;
        if changed || (!snapshot.verified && !summary.text.is_empty()) {
            cache
                .save_summary(scope, snapshot.revision, summary.clone())
                .await?;
        }
        Ok(summary)
    }

    async fn advance(
        &self,
        state: &State,
        http: &Http,
        history: &History<'_>,
        bot_id: u64,
        summary: &mut Summary,
    ) -> Result<bool, String> {
        let oldest = self.recent.iter().map(|m| m.id).min();
        let page_start = oldest.filter(|id| self.recent.len() >= PAGE && *id > self.starter.id);
        // The bot may have missed a whole page while offline or paused. An opted-out
        // page must advance the cursor even when it contributes no saved text.
        let scanned = summary
            .scanned_through
            .or_else(|| summary.sources.keys().next_back().copied());
        if page_start > scanned {
            summary.before = page_start;
        }
        let overflow = history.overflows(summary);
        if overflow {
            let candidates = history.older(summary);
            summary.scanned_through = scanned.max(candidates.iter().map(|m| m.id).max());
            if self
                .merge(state, history, &candidates, summary, false)
                .await?
            {
                return Ok(true);
            }
        }

        let Some(before) = summary.before else {
            return Ok(false);
        };
        summary.scanned_through = summary.scanned_through.max(oldest);
        if Some(before) > oldest || self.recent.len() < PAGE {
            // A character-limited batch can leave work inside the current page.
            summary.before = page_start;
            let older = history.uncovered_before(before, summary);
            self.merge(state, history, &older, summary, true).await?;
            return Ok(true);
        }

        let mut page = self.page(http, before).await?;
        summary.before = page
            .iter()
            .map(|m| m.id)
            .min()
            .filter(|id| page.len() == PAGE && *id > self.starter.id);
        // Bots and operational replies can fill a page without filling the context.
        let sparse = summary.sources.is_empty() && !overflow;
        if sparse {
            page.extend_from_slice(self.recent);
        }
        let prior = History::new(self.current_id, self.starter, &page, bot_id);
        if sparse && !prior.overflows(summary) {
            return Ok(true);
        }
        let older = if sparse {
            prior.older(summary)
        } else {
            prior.uncovered_before(before, summary)
        };
        self.merge(state, &prior, &older, summary, true).await?;
        Ok(true)
    }

    async fn merge(
        &self,
        state: &State,
        history: &History<'_>,
        candidates: &[&ForumMessage],
        summary: &mut Summary,
        backfill: bool,
    ) -> Result<bool, String> {
        let sources = history.sources(candidates, summary);
        if sources.is_empty() {
            return Ok(false);
        }
        let eligible = state
            .memory_mcp
            .eligible_sources(self.guild, sources.clone())
            .await?;
        let first_covered = summary.sources.keys().next().copied();
        let mut earlier = true;
        let mut messages = Vec::new();
        let mut remaining = BATCH_CHARS;
        for (index, item) in candidates
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, m)| eligible.contains(&m.id))
        {
            let source = sources[&item.id];
            let message = json!({
                "speaker": if item.id == source.request { "member" } else { "assistant" },
                "text":history.transcript(item),
            });
            let chars = message.to_string().chars().count();
            if chars > remaining {
                // Reply order may differ from Discord ID order. Include every unprocessed
                // ID on the next pass, then skip sources already covered.
                let oldest_batch = candidates[..=index]
                    .iter()
                    .map(|m| m.id.saturating_add(1))
                    .max();
                summary.before = summary.before.max(oldest_batch);
                break;
            }
            earlier &= Some(item.id) < first_covered;
            remaining -= chars;
            messages.push(message);
            summary.sources.insert(item.id, source);
        }
        if messages.is_empty() {
            return Ok(false);
        }
        messages.reverse();
        let data = json!({"previous_summary":summary.text, "backfill":backfill || earlier, "messages":messages});
        summary.text = state.summarize_thread(self.model, data).await?;
        Ok(true)
    }

    async fn verify(
        &self,
        http: &Http,
        history: &History<'_>,
        bot_id: u64,
        summary: &Summary,
        verified: bool,
    ) -> Result<bool, String> {
        let mut from = self
            .recent
            .iter()
            .map(|m| m.id)
            .min()
            .unwrap_or(self.starter.id);
        if self.recent.len() < PAGE {
            from = self.starter.id;
        }
        if verified || summary.sources.keys().all(|id| *id >= from) {
            return Ok(history.matches(summary, from));
        }
        // Reconnects may have missed edits or deletions outside the latest Discord page.
        let mut all = self.recent.to_vec();
        while summary.sources.keys().any(|id| *id < from) {
            let page = self.page(http, from).await?;
            let done = page.len() < PAGE;
            from = page.iter().map(|m| m.id).min().unwrap_or(self.starter.id);
            all.extend(page);
            if done {
                break;
            }
        }
        Ok(History::new(self.current_id, self.starter, &all, bot_id)
            .matches(summary, self.starter.id))
    }

    async fn page(&self, http: &Http, before: u64) -> Result<Vec<ForumMessage>, String> {
        let channel = ChannelId::new(self.starter.id);
        let query = GetMessages::new()
            .before(MessageId::new(before))
            .limit(PAGE as u8);
        let page = tokio::time::timeout(Duration::from_secs(5), channel.messages(http, query))
            .await
            .map_err(|_| "Forum history lookup timed out")?
            .map_err(|_| "Forum history unavailable")?;
        if page.iter().any(|m| {
            m.channel_id != channel
                || m.id.get() >= before
                || m.guild_id.is_some_and(|guild| guild.get() != self.guild)
        }) {
            return Err("Invalid forum history page".into());
        }
        Ok(page.iter().map(ForumMessage::from).collect())
    }
}
