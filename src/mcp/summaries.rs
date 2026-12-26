//! Private forum history cache. Only the MCP child can check all contributors' memory settings.

use super::MemoryMcp;
use crate::storage::{read_json, save_json, MemoryStore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

pub(super) const METHOD: &str = "knowsphere/forum_summary";
pub const MAX_SUMMARY_CHARS: usize = 2_000;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Scope {
    pub guild: u64,
    pub forum: u64,
    pub activation: u64,
    pub thread: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Source {
    // A bot answer belongs to the human who wrote the referenced request.
    pub member: u64,
    pub request: u64,
    pub fingerprint: u64,
}

impl Source {
    fn allowed(&self, memories: &MemoryStore, guild: u64) -> bool {
        self.member > 0
            && self.request > 0
            && memories.allows_summary(guild, self.member, self.request)
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub text: String,
    pub sources: BTreeMap<u64, Source>,
    // A whole page may be ineligible. Track scanning separately from model coverage.
    #[serde(default)]
    pub scanned_through: Option<u64>,
    #[serde(default)]
    pub before: Option<u64>,
}

impl Summary {
    fn valid(&self) -> bool {
        if self.before == Some(0) || self.scanned_through == Some(0) {
            return false;
        }
        if self.sources.is_empty() {
            return self.text.is_empty() && self.scanned_through.is_some();
        }
        !self.text.trim().is_empty()
            && self.text.chars().count() <= MAX_SUMMARY_CHARS
            && !self
                .text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            && self.sources.iter().all(|(id, source)| {
                *id >= source.request && source.request > 0 && source.member > 0
            })
    }

    fn allowed(&self, memories: &MemoryStore, guild: u64) -> bool {
        self.sources.values().all(|s| s.allowed(memories, guild))
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    scope: Scope,
    summary: Summary,
}

#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    pub revision: u64,
    pub verified: bool,
    pub summary: Option<Summary>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Command {
    Read(Scope),
    Eligible {
        guild: u64,
        sources: BTreeMap<u64, Source>,
    },
    Save {
        scope: Scope,
        revision: u64,
        summary: Summary,
    },
    Invalidate {
        thread: u64,
        ids: Vec<u64>,
    },
    Recheck,
}

#[derive(Default)]
struct Check {
    revision: u64,
    verified: bool,
}

impl Check {
    fn invalidate(&mut self) {
        self.revision += 1;
        self.verified = false;
    }
}

pub(super) struct Store {
    path: PathBuf,
    records: BTreeMap<u64, Record>,
    checks: HashMap<u64, Check>,
    pending_removal: bool,
}

impl Store {
    pub fn load(path: PathBuf) -> Self {
        let mut records = BTreeMap::new();
        if let Some(Value::Object(rows)) = read_json(&path) {
            for (id, row) in rows {
                let Ok(record) = serde_json::from_value::<Record>(row) else {
                    continue;
                };
                if id.parse().ok() == Some(record.scope.thread) && record.summary.valid() {
                    records.insert(record.scope.thread, record);
                }
            }
        }
        Self {
            path,
            records,
            checks: HashMap::new(),
            pending_removal: false,
        }
    }

    fn persist(&self) -> Result<(), String> {
        save_json(&self.path, &self.records)
            .map_err(|e| format!("Could not save {}: {e}", self.path.display()))
    }

    pub fn erase_member(&mut self, guild: u64, user: u64) -> Result<(), String> {
        let old_len = self.records.len();
        self.records.retain(|thread, record| {
            if record.scope.guild == guild
                && record.summary.sources.values().any(|s| s.member == user)
            {
                self.checks.entry(*thread).or_default().invalidate();
                return false;
            }
            true
        });
        // Memory and its exclusion cutoff are already durable. Never serve a removed
        // entry, even when a failed disk write must be retried on the next erasure.
        if self.pending_removal || old_len != self.records.len() {
            self.pending_removal = true;
            self.persist().map_err(|error| {
                eprintln!("Could not erase forum summaries: {error}");
                "Could not finish clearing forum summaries. Please try again."
            })?;
            self.pending_removal = false;
        }
        Ok(())
    }

    pub fn handle(&mut self, memories: &MemoryStore, params: Value) -> Result<Value, String> {
        let cmd = serde_json::from_value(params).map_err(|_| "Invalid forum summary request")?;
        match cmd {
            Command::Read(scope) => {
                let check = self.checks.entry(scope.thread).or_default();
                let summary = self
                    .records
                    .get(&scope.thread)
                    .filter(|record| {
                        record.scope == scope && record.summary.allowed(memories, scope.guild)
                    })
                    .map(|record| &record.summary);
                return Ok(
                    json!({"summary":summary,"revision":check.revision,"verified":check.verified}),
                );
            }
            Command::Eligible { guild, sources } => {
                return Ok(json!(sources
                    .into_iter()
                    .filter(|(_, source)| source.allowed(memories, guild))
                    .map(|(id, _)| id)
                    .collect::<Vec<_>>()));
            }
            Command::Save {
                scope,
                revision,
                summary,
            } => {
                if !summary.valid()
                    || !summary.allowed(memories, scope.guild)
                    || self
                        .checks
                        .get(&scope.thread)
                        .is_none_or(|check| check.revision != revision)
                {
                    return Err("Forum summary sources changed".into());
                }
                let thread = scope.thread;
                if self
                    .records
                    .get(&thread)
                    .is_none_or(|r| r.scope != scope || r.summary != summary)
                {
                    let previous = self.records.insert(thread, Record { scope, summary });
                    if let Err(error) = self.persist() {
                        self.records.remove(&thread);
                        self.records.extend(previous.map(|r| (thread, r)));
                        return Err(error);
                    }
                }
                self.checks.insert(
                    thread,
                    Check {
                        revision: revision + 1,
                        verified: true,
                    },
                );
            }
            Command::Invalidate { thread, ids } => {
                if let Some(check) = self.checks.get_mut(&thread) {
                    check.revision += 1;
                }
                if self.records.get(&thread).is_some_and(|r| {
                    ids.is_empty()
                        || ids.iter().any(|id| {
                            r.summary.sources.contains_key(id)
                                || r.summary.sources.values().any(|s| s.request == *id)
                        })
                }) {
                    self.records.remove(&thread);
                    self.persist()?;
                }
            }
            Command::Recheck => {
                for check in self.checks.values_mut() {
                    check.invalidate();
                }
                return Ok(json!(self.records.keys().collect::<Vec<_>>()));
            }
        }
        Ok(Value::Null)
    }
}

impl MemoryMcp {
    async fn summaries<T: DeserializeOwned>(&self, command: Command) -> Result<T, String> {
        let value = Self::rpc(&self.calls, METHOD, json!(command)).await?;
        serde_json::from_value(value).map_err(|_| "Invalid forum summary response".into())
    }

    pub async fn read_summary(&self, scope: Scope) -> Result<Snapshot, String> {
        self.summaries(Command::Read(scope)).await
    }

    pub async fn eligible_sources(
        &self,
        guild: u64,
        sources: BTreeMap<u64, Source>,
    ) -> Result<HashSet<u64>, String> {
        self.summaries(Command::Eligible { guild, sources }).await
    }

    pub async fn save_summary(
        &self,
        scope: Scope,
        revision: u64,
        summary: Summary,
    ) -> Result<(), String> {
        self.summaries(Command::Save {
            scope,
            revision,
            summary,
        })
        .await
    }

    pub async fn invalidate_summary(&self, thread: u64, ids: Vec<u64>) -> Result<(), String> {
        self.summaries(Command::Invalidate { thread, ids }).await
    }

    pub async fn recheck_summaries(&self) -> Result<Vec<u64>, String> {
        self.summaries(Command::Recheck).await
    }
}
