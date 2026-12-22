//! Only the Discord handler can issue document management requests.
//! Models reach read-only tools through a guild-scoped caller.

use super::{markitdown, MemoryMcp, ToolCall, MAX_DOCUMENT_CALLS};
use crate::rag;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Semaphore};

pub(super) const METHOD: &str = "knowsphere/documents";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    guild_id: u64,
    command: Command,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Publish {
        channel_id: u64,
        message_id: u64,
        name: String,
        text: String,
    },
    PublishNote {
        channel_id: u64,
        message_id: u64,
        text: String,
    },
    List,
    Status,
    Reindex,
    Remove {
        name: String,
    },
}

pub(super) async fn manage(store: &rag::Store, params: Value) -> Result<Value, String> {
    let Request { guild_id, command } =
        serde_json::from_value(params).map_err(|_| "Invalid document management request.")?;
    let message = match command {
        Command::Publish {
            channel_id,
            message_id,
            name,
            text,
        } => {
            store
                .publish(guild_id, channel_id, message_id, name, text.into_bytes())
                .await?
        }
        Command::PublishNote {
            channel_id,
            message_id,
            text,
        } => {
            store
                .publish_note(guild_id, channel_id, message_id, text)
                .await?
        }
        Command::Remove { name } => {
            rag::validate_name(&name)?;
            store.remove(guild_id, name).await?
        }
        Command::List => store.list(guild_id).await?,
        Command::Status => store.status(guild_id).await?,
        Command::Reindex => store.reindex(guild_id).await?,
    };
    Ok(json!({"message":message}))
}

pub struct DocumentClient {
    pub(super) calls: mpsc::Sender<ToolCall>,
    slots: Arc<Semaphore>,
}

impl DocumentClient {
    pub(super) fn new(calls: mpsc::Sender<ToolCall>) -> Self {
        Self {
            calls,
            slots: Arc::new(Semaphore::new(MAX_DOCUMENT_CALLS)),
        }
    }

    async fn manage(&self, guild_id: u64, command: Command) -> Result<String, String> {
        let params = serde_json::to_value(Request { guild_id, command })
            .map_err(|_| "Invalid document management request.")?;
        let result = MemoryMcp::limited_rpc(&self.calls, &self.slots, METHOD, params).await?;
        result["message"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "No document status was returned.".into())
    }

    pub async fn publish(
        &self,
        guild: u64,
        channel_id: u64,
        message_id: u64,
        name: String,
        bytes: Vec<u8>,
    ) -> Result<String, String> {
        // Conversion finishes before taking a document RPC slot or replacing a source.
        let bytes = if rag::is_pdf(&name) {
            rag::validate_name(&name)?;
            markitdown::convert(bytes).await?.into_bytes()
        } else {
            bytes
        };
        let text = rag::upload_text(&name, &bytes)?.to_owned();
        self.manage(
            guild,
            Command::Publish {
                channel_id,
                message_id,
                name,
                text,
            },
        )
        .await
    }

    pub async fn list(&self, guild: u64) -> Result<String, String> {
        self.manage(guild, Command::List).await
    }

    pub async fn publish_note(
        &self,
        guild: u64,
        channel_id: u64,
        message_id: u64,
        text: &str,
    ) -> Result<String, String> {
        self.manage(
            guild,
            Command::PublishNote {
                channel_id,
                message_id,
                text: text.to_owned(),
            },
        )
        .await
    }

    pub async fn status(&self, guild: u64) -> Result<String, String> {
        self.manage(guild, Command::Status).await
    }

    pub async fn reindex(&self, guild: u64) -> Result<String, String> {
        self.manage(guild, Command::Reindex).await
    }

    pub async fn remove(&self, guild: u64, name: String) -> Result<String, String> {
        self.manage(guild, Command::Remove { name }).await
    }

    pub async fn call(
        &self,
        guild: u64,
        name: &str,
        mut arguments: Value,
    ) -> Result<Value, String> {
        if !rag::is_tool(name) || guild == 0 {
            return Err("Unknown or unavailable document tool.".into());
        }
        let object = arguments
            .as_object_mut()
            .ok_or("Document arguments must be an object.")?;
        if ["guild_id", "user_id", "channel_id"]
            .iter()
            .any(|key| object.contains_key(*key))
        {
            return Err("This tool can only read the current server.".into());
        }
        object.insert("guild_id".into(), json!(guild));
        let params = json!({"name":name,"arguments":arguments});
        // Include queueing in the budget. An overloaded index must not stall chat.
        tokio::time::timeout(
            Duration::from_secs(3),
            MemoryMcp::limited_rpc(&self.calls, &self.slots, "tools/call", params),
        )
        .await
        .map_err(|_| "Document search timed out. Please try again.")?
    }

    pub async fn retrieve(
        &self,
        guild: u64,
        question: &str,
    ) -> Result<Option<Vec<rag::Hit>>, String> {
        self.search(guild, "rag_search", question).await
    }

    pub async fn leviathan(
        &self,
        guild: u64,
        question: &str,
    ) -> Result<Option<Vec<rag::Hit>>, String> {
        self.search(guild, rag::DATA_LEVIATHAN, question).await
    }

    async fn search(
        &self,
        guild: u64,
        tool: &str,
        question: &str,
    ) -> Result<Option<Vec<rag::Hit>>, String> {
        let query = question.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut response = self.call(guild, tool, json!({"query":query})).await?;
        if response["published_before"] == false {
            return Ok(None);
        }
        serde_json::from_value(response["results"].take())
            .map(Some)
            .map_err(|_| "Invalid document search response.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_saturated_document_queue_cannot_stall_chat_indefinitely() {
        let (calls, mut receiver) = mpsc::channel(1);
        let client = DocumentClient::new(calls);
        let _all_slots = client
            .slots
            .acquire_many(MAX_DOCUMENT_CALLS as u32)
            .await
            .unwrap();
        let result =
            tokio::time::timeout(Duration::from_secs(4), client.retrieve(1, "topic")).await;
        assert!(result
            .expect("automatic retrieval exceeded its budget")
            .is_err());
        assert!(receiver.try_recv().is_err());
    }
}
