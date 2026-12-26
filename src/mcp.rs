//! Local stdio MCP server and client for all durable bot state.

use crate::storage::{parse_memory_changes, ConversationStore, MemoryStore};
use crate::{quiz, rag, skills};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex, Semaphore};
use tokio::task::JoinSet;

mod documents;
mod markitdown;
pub(crate) mod summaries;

const PROTOCOL_VERSION: &str = "2025-11-25";
const MAX_CONCURRENT_SKILLS: usize = 4;
const MAX_DOCUMENT_CALLS: usize = 4;
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const PUBLIC_TOOLS: &[&str] = &[
    "memory_update",
    "memory_status",
    "memory_forget",
    "memory_off",
    "memory_on",
];
const MEMORY_TOOLS: &[&str] = &[
    "memory_context",
    "conversation_append",
    "conversation_reset",
    "quiz_context",
    "quiz_commit",
    "memory_update",
    "memory_status",
    "memory_forget",
    "memory_off",
    "memory_on",
];

fn scope_schema(channel: bool) -> (Map<String, Value>, Vec<String>) {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for name in if channel {
        &["guild_id", "user_id", "channel_id"][..]
    } else {
        &["guild_id", "user_id"][..]
    } {
        properties.insert((*name).to_owned(), json!({"type":"integer","minimum":1}));
        required.push((*name).to_owned());
    }
    (properties, required)
}

fn tool(name: &str, description: &str, extra: Value, channel: bool) -> Value {
    let (mut properties, mut required) = scope_schema(channel);
    if let Some(extra_properties) = extra.get("properties").and_then(Value::as_object) {
        properties.extend(extra_properties.clone());
    }
    if let Some(extra_required) = extra.get("required").and_then(Value::as_array) {
        required.extend(
            extra_required
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
    }
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type":"object","properties":properties,"required":required,"additionalProperties":false}
    })
}

pub fn tools_list() -> Vec<Value> {
    let mut tools = vec![
        tool("memory_context", "Get current member preferences and conversation history for this channel.", json!({}), true),
        tool("conversation_append", "Save a completed conversation turn.", json!({
            "properties":{"prompt":{"type":"string"},"response":{"type":"string"}},
            "required":["prompt","response"]
        }), true),
        tool("conversation_reset", "Clear this member's conversation in this channel.", json!({}), true),
        tool("quiz_context", "Read quiz state or the accepted reply for a Discord message.", json!({
            "properties":{"message_id":{"type":"integer","minimum":1}},
            "required":["message_id"]
        }), true),
        tool("quiz_commit", "Record an accepted quiz turn.", json!({
            "properties":{"message_id":{"type":"integer","minimum":1},"revision":{"type":["integer","null"]},"change":{"type":"object"},"label":{"type":"string"}},
            "required":["message_id","revision","change","label"]
        }), true),
        tool("memory_update", "Only change this member's memory on an explicit request in their latest message. Never save sensitive information. Set or remove nickname, pronouns, reply_style or preferred_language. Add or remove an interest, skill, learning_goal or project by value. For project_progress, supply the project name in project and set its latest update in value, or remove just the update. Setting progress also saves the named project.", json!({
            "properties":{"changes":{"type":"array","minItems":1,"maxItems":6,"items":{"type":"object","properties":{
                "field":{"type":"string","enum":["nickname","pronouns","interest","reply_style","preferred_language","learning_goal","skill","project","project_progress"]},
                "action":{"type":"string","enum":["set","remove","add"]},
                "value":{"type":"string","minLength":1,"maxLength":200,"description":"Required for set, add and removal of a list item. For project, use the project name."},
                "project":{"type":"string","minLength":1,"maxLength":80,"description":"Required only for project_progress. Use the name given in the latest message."}
            },"required":["field","action"],"additionalProperties":false}}},
            "required":["changes"]
        }), false),
        tool("memory_status", "Show whether memory is on and which preferences, projects, progress, goals and skills are saved for this member.", json!({}), false),
        tool("memory_forget", "Erase all of this member's saved preferences and chat history in this server without changing their opt-out. Only use for an explicit request to erase everything. For individual items use memory_update.", json!({}), false),
        tool("memory_off", "Erase this member's saved preferences and chat history and stop saving new ones. Use only when they explicitly ask to turn memory off.", json!({}), false),
        tool("memory_on", "Allow new preferences and chat history to be saved. Use only when the member explicitly asks to turn memory on.", json!({}), false),
    ];
    tools.extend(skills::tool_definitions());
    tools
}

pub struct MemoryServer {
    conversations: ConversationStore,
    memories: MemoryStore,
    summaries: summaries::Store,
    documents: Arc<rag::Store>,
}

impl MemoryServer {
    pub fn new(conversation_path: PathBuf, memory_path: PathBuf) -> Self {
        #[cfg(test)]
        let summary_path = conversation_path.with_extension("summaries.json");
        #[cfg(not(test))]
        let summary_path = PathBuf::from(".knownsphere_forum_summaries.json");
        #[cfg(test)]
        let documents = rag::Store::new(conversation_path.with_extension("rag"));
        #[cfg(not(test))]
        let documents = rag::Store::default();
        Self {
            summaries: summaries::Store::load(summary_path),
            conversations: ConversationStore::load(conversation_path),
            memories: MemoryStore::load(memory_path),
            documents: Arc::new(documents),
        }
    }

    fn call(&mut self, name: &str, arguments: &Value) -> Result<Value, String> {
        let guild = arguments
            .get("guild_id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .ok_or("Missing guild_id")?;
        let user = arguments
            .get("user_id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .ok_or("Missing user_id")?;
        let member_key = format!("{guild}:{user}");
        let conversation_key = if matches!(
            name,
            "memory_context"
                | "conversation_append"
                | "conversation_reset"
                | "quiz_context"
                | "quiz_commit"
        ) {
            let channel = arguments
                .get("channel_id")
                .and_then(Value::as_u64)
                .filter(|id| *id > 0)
                .ok_or("Missing channel_id")?;
            Some(format!("{guild}:{channel}:{user}"))
        } else {
            None
        };
        match name {
            "memory_context" => {
                let enabled = self.memories.is_enabled(&member_key);
                Ok(json!({
                    "enabled":enabled,
                    "preferences": if enabled { self.memories.preferences(&member_key) } else { Default::default() },
                    "history": if enabled { self.conversations.requester_history(conversation_key.as_deref().unwrap()) } else { &[] }
                }))
            }
            "conversation_append" => {
                if !self.memories.is_enabled(&member_key) {
                    return Ok(json!({"saved":false,"reason":"memory is off"}));
                }
                let prompt = arguments
                    .get("prompt")
                    .and_then(Value::as_str)
                    .ok_or("Missing prompt")?;
                let response = arguments
                    .get("response")
                    .and_then(Value::as_str)
                    .ok_or("Missing response")?;
                self.conversations
                    .append_turn(conversation_key.as_deref().unwrap(), prompt, response)
                    .map_err(|e| e.to_string())?;
                Ok(json!({"saved":true}))
            }
            "conversation_reset" => {
                self.conversations
                    .reset(conversation_key.as_deref().unwrap())
                    .map_err(|e| e.to_string())?;
                Ok(json!({"cleared":true}))
            }
            "quiz_context" | "quiz_commit" => {
                let key = conversation_key.as_deref().ok_or("Missing quiz scope")?;
                let enabled = self.memories.is_enabled(&member_key);
                let message_id = arguments
                    .get("message_id")
                    .and_then(Value::as_u64)
                    .filter(|id| *id > 0)
                    .ok_or("Missing message_id")?;
                if name == "quiz_context" {
                    return Ok(json!(self
                        .conversations
                        .quiz_context(key, message_id, enabled)));
                }
                let expected = serde_json::from_value(arguments["revision"].clone())
                    .map_err(|_| "Invalid quiz revision")?;
                let change: quiz::Change = serde_json::from_value(arguments["change"].clone())
                    .map_err(|_| "Invalid quiz turn")?;
                let label = arguments
                    .get("label")
                    .and_then(Value::as_str)
                    .ok_or("Missing model label")?;
                let reply = self.conversations.commit_quiz(
                    key,
                    expected,
                    message_id,
                    change,
                    label.to_owned(),
                    enabled,
                )?;
                Ok(json!(reply))
            }
            "memory_update" => {
                if !self.memories.is_enabled(&member_key) {
                    return Ok(json!({"saved":false,"reason":"memory is off"}));
                }
                let changes = parse_memory_changes(&arguments.to_string());
                if changes.is_empty() {
                    return Err("No valid preference changes supplied".into());
                }
                // A replacement can remove the old item and add the new one in one call.
                if arguments["changes"]
                    .as_array()
                    .is_some_and(|items| items.len() != changes.len())
                {
                    return Err(
                        "No changes saved. Use up to six valid, non-sensitive changes together."
                            .into(),
                    );
                }
                self.memories.apply(&member_key, &changes)?;
                Ok(json!({"saved":true,"preferences":self.memories.preferences(&member_key)}))
            }
            "memory_status" => Ok(
                json!({"enabled":self.memories.is_enabled(&member_key),"preferences":self.memories.preferences(&member_key)}),
            ),
            "memory_forget" => {
                self.conversations
                    .reset_member(&member_key)
                    .map_err(|e| e.to_string())?;
                self.memories
                    .forget(&member_key)
                    .map_err(|e| e.to_string())?;
                self.summaries.erase_member(guild, user)?;
                Ok(json!({"forgotten":true,"enabled":self.memories.is_enabled(&member_key)}))
            }
            "memory_off" => {
                self.conversations
                    .reset_member(&member_key)
                    .map_err(|e| e.to_string())?;
                self.memories
                    .set_enabled(&member_key, false)
                    .map_err(|e| e.to_string())?;
                self.summaries.erase_member(guild, user)?;
                Ok(json!({"enabled":false,"erased":true}))
            }
            "memory_on" => {
                self.memories
                    .set_enabled(&member_key, true)
                    .map_err(|e| e.to_string())?;
                Ok(json!({"enabled":true}))
            }
            _ => Err("Unknown tool".into()),
        }
    }
}

fn rpc_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn tool_result(result: Result<Value, String>) -> Value {
    match result {
        Ok(value) => {
            json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":false})
        }
        Err(error) => json!({"content":[{"type":"text","text":error}],"isError":true}),
    }
}

#[derive(Default)]
struct Workers {
    skills: JoinSet<Value>,
    documents: JoinSet<Value>,
}

impl Workers {
    async fn next(&mut self) -> Option<Result<Value, tokio::task::JoinError>> {
        tokio::select! {
            Some(result) = self.skills.join_next() => Some(result),
            Some(result) = self.documents.join_next() => Some(result),
            else => None,
        }
    }
}

fn dispatch_rpc(
    server: &mut MemoryServer,
    skill_client: &reqwest::Client,
    initialized: bool,
    request: Value,
    workers: &mut Workers,
) -> Option<Value> {
    let id = request.get("id")?.clone();
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let result = match method {
        "initialize" => {
            json!({"protocolVersion":PROTOCOL_VERSION,"capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"knowsphere-tools","version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" if initialized => json!({"tools":tools_list()}),
        summaries::METHOD if initialized => {
            // Order eligibility checks and commits with member erasure, outside the model catalog.
            tool_result(
                server
                    .summaries
                    .handle(&server.memories, request["params"].clone()),
            )
        }
        "tools/call" | documents::METHOD if initialized => {
            let params = &request["params"];
            let name = params["name"].as_str().unwrap_or("");
            let manage = method == documents::METHOD;
            if !manage && MEMORY_TOOLS.contains(&name) {
                // Only this loop owns the stores. Mutations run in wire order.
                tool_result(server.call(name, &params["arguments"]))
            } else {
                // Document reads should not wait behind unrelated HTTP or rendering tools.
                let (tasks, limit) = if manage || rag::is_tool(name) {
                    (&mut workers.documents, MAX_DOCUMENT_CALLS)
                } else {
                    (&mut workers.skills, MAX_CONCURRENT_SKILLS)
                };
                if tasks.len() >= limit {
                    return Some(rpc_response(
                        id,
                        tool_result(Err("Too many active chat tools. Please try again.".into())),
                    ));
                }
                let client = skill_client.clone();
                let documents = Arc::clone(&server.documents);
                let name = name.to_owned();
                let mut request = request;
                tasks.spawn(async move {
                    let result = if manage {
                        documents::manage(&documents, request["params"].take()).await
                    } else {
                        skills::call(&client, &documents, &name, &request["params"]["arguments"])
                            .await
                    };
                    rpc_response(id, tool_result(result))
                });
                return None;
            }
        }
        _ => {
            return Some(rpc_error(
                id,
                -32601,
                "Method not found or server not initialized",
            ))
        }
    };
    Some(rpc_response(id, result))
}

pub async fn serve(conversation_path: PathBuf, memory_path: PathBuf) -> io::Result<()> {
    let skill_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(io::Error::other)?;
    serve_io(
        conversation_path,
        memory_path,
        skill_client,
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await
}

async fn serve_io<R, W>(
    conversation_path: PathBuf,
    memory_path: PathBuf,
    skill_client: reqwest::Client,
    stdin: BufReader<R>,
    mut stdout: W,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut server = MemoryServer::new(conversation_path, memory_path);
    let mut stdin = stdin.lines();
    let mut initialized = false;
    let mut workers = Workers::default();
    let mut eof = false;
    loop {
        let response = tokio::select! {
            line = stdin.next_line(), if !eof => {
                let Some(line) = line? else {
                    eof = true;
                    continue;
                };
                match serde_json::from_str::<Value>(&line) {
                    Ok(request) if request["method"] == "notifications/initialized" => {
                        initialized = true;
                        None
                    }
                    Ok(request) => dispatch_rpc(&mut server, &skill_client, initialized, request, &mut workers),
                    Err(_) => Some(rpc_error(Value::Null, -32700, "Parse error")),
                }
            }
            Some(result) = workers.next() => {
                match result {
                    Ok(response) => Some(response),
                    Err(error) => {
                        eprintln!("MCP skill task failed: {error}");
                        None
                    }
                }
            }
            else => break,
        };
        if let Some(response) = response {
            write_rpc(&mut stdout, &response).await?;
        }
    }
    Ok(())
}

async fn write_rpc(output: &mut (impl AsyncWrite + Unpin), value: &Value) -> io::Result<()> {
    output.write_all(value.to_string().as_bytes()).await?;
    output.write_all(b"\n").await?;
    output.flush().await
}

type McpWrite = Box<dyn AsyncWrite + Unpin + Send>;
type McpRead = Box<dyn AsyncRead + Unpin + Send>;
type RpcReply = oneshot::Sender<Result<Value, String>>;

struct ToolCall {
    method: &'static str,
    params: Value,
    reply: RpcReply,
}

struct Transport {
    _child: Option<Child>,
    stdin: McpWrite,
    stdout: BufReader<McpRead>,
    next_id: u64,
}

impl Transport {
    async fn initialize(&mut self) -> Result<(), String> {
        let initialized = self
            .request(
                "initialize",
                json!({
                    "protocolVersion":PROTOCOL_VERSION,
                    "capabilities":{},
                    "clientInfo":{"name":"knowsphere-bot","version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        if initialized.get("protocolVersion").and_then(Value::as_str) != Some(PROTOCOL_VERSION) {
            return Err("MCP protocol version mismatch".into());
        }
        self.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await
    }

    async fn send(&mut self, value: &Value) -> Result<(), String> {
        write_rpc(&mut self.stdin, value)
            .await
            .map_err(|e| e.to_string())
    }

    // The caller owns the deadline. MarkItDown has one budget for the full
    // conversion, while the memory server gets a budget per startup request.
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        let mut line = String::new();
        let bytes = self
            .stdout
            .read_line(&mut line)
            .await
            .map_err(|e| e.to_string())?;
        if bytes == 0 {
            return Err("Memory MCP server closed its output".into());
        }
        let value: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        if value.get("id").and_then(Value::as_u64) != Some(id) {
            return Err("Memory MCP response ID mismatch".into());
        }
        rpc_result(value)
    }

    async fn run(mut self, mut calls: mpsc::Receiver<ToolCall>) -> io::Result<()> {
        let pending = Mutex::new(HashMap::<u64, RpcReply>::new());
        // A large request and a large reply can fill both pipes at the same time.
        // Drain stdout even while writing, independently of any caller's cancellation.
        let write = async {
            while let Some(ToolCall {
                method,
                params,
                reply,
            }) = calls.recv().await
            {
                if reply.is_closed() {
                    continue;
                }
                self.next_id += 1;
                let id = self.next_id;
                {
                    let mut pending = pending.lock().await;
                    pending.retain(|_, sender| !sender.is_closed());
                    pending.insert(id, reply);
                }
                let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
                tokio::time::timeout(RPC_TIMEOUT, write_rpc(&mut self.stdin, &request)).await??;
            }
            Ok(())
        };
        let read = async {
            let mut lines = self.stdout.lines();
            while let Some(line) = lines.next_line().await? {
                let value: Value = serde_json::from_str(&line)?;
                let id = value["id"]
                    .as_u64()
                    .ok_or_else(|| io::Error::other("Missing MCP response ID"))?;
                // A cancelled or timed-out request can still receive a late reply.
                if let Some(reply) = pending.lock().await.remove(&id) {
                    let _ = reply.send(rpc_result(value));
                }
            }
            Err(io::Error::other("Memory MCP server closed its output"))
        };
        tokio::select! {
            result = write => result,
            result = read => result,
        }
    }
}

fn rpc_result(mut value: Value) -> Result<Value, String> {
    if let Some(error) = value.get("error") {
        return Err(error.to_string());
    }
    value
        .get_mut("result")
        .map(Value::take)
        .ok_or("Memory MCP response missing result".into())
}

pub struct MemoryMcp {
    pub documents: documents::DocumentClient,
    calls: mpsc::Sender<ToolCall>,
    skill_slots: Arc<Semaphore>,
    model_tools: Vec<Value>,
    chat_tools: Vec<Value>,
}

#[cfg(test)]
pub(super) fn observe_calls(client: &mut MemoryMcp) -> mpsc::UnboundedReceiver<String> {
    let (names, observed) = mpsc::unbounded_channel();
    let (sender, mut calls) = mpsc::channel(8);
    let transport = std::mem::replace(&mut client.calls, sender);
    client.documents.calls = client.calls.clone();
    tokio::spawn(async move {
        while let Some(call) = calls.recv().await {
            let _ = names.send(
                call.params["name"]
                    .as_str()
                    .unwrap_or(call.method)
                    .to_owned(),
            );
            if transport.send(call).await.is_err() {
                break;
            }
        }
    });
    observed
}

fn model_tools_from_available(
    available: &[Value],
    names: &[&str],
    strip_scope: bool,
) -> Result<Vec<Value>, String> {
    let mut model_tools = Vec::new();
    for name in names {
        let definition = available
            .iter()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
            .ok_or_else(|| format!("MCP missing tool {name}"))?;
        let mut schema = definition
            .get("inputSchema")
            .cloned()
            .ok_or("MCP tool missing inputSchema")?;
        if strip_scope || rag::is_tool(name) {
            strip_scope_arguments(&mut schema);
        }
        if *name == "channel_context" {
            strip_channel_context_arguments(&mut schema);
        }
        model_tools.push(json!({"type":"function","function":{
            "name":name,
            "description":definition.get("description").and_then(Value::as_str).unwrap_or(""),
            "parameters":schema
        }}));
    }
    Ok(model_tools)
}

fn strip_scope_arguments(schema: &mut Value) {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.remove("guild_id");
        properties.remove("user_id");
        properties.remove("channel_id");
    }
    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        required
            .retain(|item| !matches!(item.as_str(), Some("guild_id" | "user_id" | "channel_id")));
    }
}

fn strip_channel_context_arguments(schema: &mut Value) {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for field in [
            "name",
            "kind",
            "topic",
            "age_restricted",
            "guild_id",
            "channel_id",
        ] {
            properties.remove(field);
        }
    }
    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|item| {
            !matches!(
                item.as_str(),
                Some("name" | "kind" | "topic" | "age_restricted" | "guild_id" | "channel_id")
            )
        });
    }
}

fn chat_tools_from_available(available: &[Value]) -> Result<Vec<Value>, String> {
    let names = available
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .filter(|name| !MEMORY_TOOLS.contains(name))
        .collect::<Vec<_>>();
    model_tools_from_available(available, &names, false)
}

fn scoped_arguments(
    mut arguments: Value,
    guild: u64,
    user: u64,
    channel: Option<u64>,
) -> Result<Value, String> {
    let object = arguments
        .as_object_mut()
        .ok_or("MCP tool arguments must be an object")?;
    object.insert("guild_id".into(), json!(guild));
    object.insert("user_id".into(), json!(user));
    if let Some(channel) = channel {
        object.insert("channel_id".into(), json!(channel));
    }
    Ok(arguments)
}

impl MemoryMcp {
    pub async fn connect() -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut child = Command::new(exe)
            .arg("--memory-mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| e.to_string())?;
        let stdin = child.stdin.take().ok_or("Missing memory MCP stdin")?;
        let stdout = child.stdout.take().ok_or("Missing memory MCP stdout")?;
        let transport = Transport {
            _child: Some(child),
            stdin: Box::new(stdin),
            stdout: BufReader::new(Box::new(stdout)),
            next_id: 0,
        };
        Self::from_transport(transport).await
    }

    #[cfg(test)]
    pub async fn connect_for_test(
        conversation_path: PathBuf,
        memory_path: PathBuf,
    ) -> Result<Self, String> {
        Self::connect_with_client(conversation_path, memory_path, reqwest::Client::new()).await
    }

    #[cfg(test)]
    async fn connect_with_client(
        conversation_path: PathBuf,
        memory_path: PathBuf,
        skill_client: reqwest::Client,
    ) -> Result<Self, String> {
        let (client, server) = tokio::io::duplex(16 * 1024);
        let (server_read, server_write) = tokio::io::split(server);
        tokio::spawn(async move {
            let _ = serve_io(
                conversation_path,
                memory_path,
                skill_client,
                BufReader::new(server_read),
                server_write,
            )
            .await;
        });
        let (client_read, client_write) = tokio::io::split(client);
        let transport = Transport {
            _child: None,
            stdin: Box::new(client_write),
            stdout: BufReader::new(Box::new(client_read)),
            next_id: 0,
        };
        Self::from_transport(transport).await
    }

    async fn from_transport(mut transport: Transport) -> Result<Self, String> {
        tokio::time::timeout(RPC_TIMEOUT, transport.initialize())
            .await
            .map_err(|_| "MCP server timed out")??;
        let listed = tokio::time::timeout(RPC_TIMEOUT, transport.request("tools/list", json!({})))
            .await
            .map_err(|_| "MCP server timed out")??;
        let available = listed
            .get("tools")
            .and_then(Value::as_array)
            .ok_or("Memory MCP tools/list returned no tools")?;
        let model_tools = model_tools_from_available(available, PUBLIC_TOOLS, true)?;
        let chat_tools = chat_tools_from_available(available)?;
        let (calls, receiver) = mpsc::channel(MAX_CONCURRENT_SKILLS + MAX_DOCUMENT_CALLS + 1);
        tokio::spawn(async move {
            if let Err(error) = transport.run(receiver).await {
                eprintln!("Memory MCP transport failed: {error}");
            }
        });
        Ok(Self {
            documents: documents::DocumentClient::new(calls.clone()),
            calls,
            skill_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_SKILLS)),
            model_tools,
            chat_tools,
        })
    }

    pub fn model_tools(&self) -> &[Value] {
        &self.model_tools
    }

    pub fn chat_tools(&self) -> &[Value] {
        &self.chat_tools
    }

    pub async fn call(
        &self,
        name: &str,
        arguments: Value,
        guild: u64,
        user: u64,
        channel: Option<u64>,
    ) -> Result<Value, String> {
        let arguments = scoped_arguments(arguments, guild, user, channel)?;
        Self::rpc(
            &self.calls,
            "tools/call",
            json!({"name":name,"arguments":arguments}),
        )
        .await
    }

    pub async fn call_chat_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        if rag::is_tool(name)
            || !self
                .chat_tools
                .iter()
                .any(|tool| tool["function"]["name"] == name)
        {
            return Err("Unknown chat tool".into());
        }
        if !arguments.is_object() {
            return Err("MCP tool arguments must be an object".into());
        }
        let params = json!({"name":name,"arguments":arguments});
        Self::limited_rpc(&self.calls, &self.skill_slots, "tools/call", params).await
    }

    async fn limited_rpc(
        calls: &mpsc::Sender<ToolCall>,
        slots: &Arc<Semaphore>,
        method: &'static str,
        params: Value,
    ) -> Result<Value, String> {
        let slot = Arc::clone(slots)
            .acquire_owned()
            .await
            .map_err(|_| "MCP is unavailable")?;
        // Dropping a Discord request does not cancel work already sent to the child.
        // Keep its slot until the child replies or the RPC times out.
        let calls = calls.clone();
        tokio::spawn(async move {
            let _slot = slot;
            Self::rpc(&calls, method, params).await
        })
        .await
        .map_err(|_| "MCP chat tool failed")?
    }

    async fn rpc(
        calls: &mpsc::Sender<ToolCall>,
        method: &'static str,
        params: Value,
    ) -> Result<Value, String> {
        let (reply, response) = oneshot::channel();
        let call = ToolCall {
            method,
            params,
            reply,
        };
        let mut result = tokio::time::timeout(RPC_TIMEOUT, async {
            calls
                .send(call)
                .await
                .map_err(|_| "Memory MCP server closed")?;
            response.await.map_err(|_| "Memory MCP server closed")?
        })
        .await
        .map_err(|_| "MCP server timed out")??;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let message = result
                .get("content")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .and_then(|item| item.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("Memory MCP tool failed");
            return Err(message.to_owned());
        }
        result
            .get_mut("structuredContent")
            .map(Value::take)
            .ok_or("Memory MCP result missing structuredContent".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn handle_rpc(
        server: &mut MemoryServer,
        skill_client: &reqwest::Client,
        initialized: bool,
        request: Value,
    ) -> Option<Value> {
        let mut workers = Workers::default();
        match dispatch_rpc(server, skill_client, initialized, request, &mut workers) {
            Some(response) => Some(response),
            None => workers.next().await.map(Result::unwrap),
        }
    }

    #[test]
    fn chat_tools_follow_mcp_catalog_without_exposing_memory() {
        let mut available = tools_list();
        available.push(json!({
            "name":"future_lookup",
            "description":"An additional read-only lookup",
            "inputSchema":{"type":"object","properties":{},"additionalProperties":false}
        }));
        let tools = chat_tools_from_available(&available).unwrap();
        let names = tools
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "weather",
                "quote",
                "current_time",
                "calculate",
                "plot",
                "roll_dice",
                "define_word",
                "search_encyclopedia",
                "web_search",
                "research",
                "export_file",
                "plan",
                "plan_ask",
                "channel_context",
                "schedule_create",
                "schedule_edit",
                "schedule_list",
                "schedule_cancel",
                "generate_image",
                "retouch_image",
                "retouch_with_reference",
                quiz::TOOL,
                "rag_search",
                "rag_sources",
                "rag_read",
                "data-leviathan",
                "future_lookup"
            ]
        );
        assert_eq!(
            tools[0]["function"]["parameters"]["properties"]["day"]["type"],
            "string"
        );
        let plot = tools
            .iter()
            .find(|tool| tool["function"]["name"] == "plot")
            .unwrap();
        assert_eq!(
            plot["function"]["parameters"]["additionalProperties"],
            false
        );
        assert_eq!(
            plot["function"]["parameters"]["properties"]["kind"]["enum"],
            json!(["line", "bar", "scatter"])
        );
        assert_eq!(
            plot["function"]["parameters"]["properties"]["series"]["maxItems"],
            3
        );
        let export_file = tools
            .iter()
            .find(|tool| tool["function"]["name"] == "export_file")
            .unwrap();
        assert_eq!(
            export_file["function"]["parameters"]["additionalProperties"],
            false
        );
        assert_eq!(
            export_file["function"]["parameters"]["properties"]["parts"]["items"]["properties"]
                ["kind"]["enum"],
            json!(["excel", "markdown", "text", "code"])
        );
        assert!(
            export_file["function"]["parameters"]["properties"]["parts"]["items"]["properties"]
                ["body"]
                .get("maxLength")
                .is_none()
        );
        let plan = tools
            .iter()
            .find(|tool| tool["function"]["name"] == "plan")
            .unwrap();
        assert_eq!(
            plan["function"]["parameters"]["additionalProperties"],
            false
        );
        assert_eq!(
            plan["function"]["parameters"]["required"],
            json!(["filename", "intention", "steps", "roast"])
        );
        assert_eq!(
            plan["function"]["parameters"]["properties"]["roast"]["maxLength"],
            300
        );
        let plan_ask = tools
            .iter()
            .find(|tool| tool["function"]["name"] == "plan_ask")
            .unwrap();
        assert_eq!(
            plan_ask["function"]["parameters"]["additionalProperties"],
            false
        );
        assert_eq!(
            plan_ask["function"]["parameters"]["properties"]["options"]["maxItems"],
            8
        );
        assert_eq!(
            plan_ask["function"]["parameters"]["required"],
            json!(["question"])
        );
        assert_eq!(
            plan_ask["function"]["parameters"]["properties"]["input"]["enum"],
            json!([
                "choices",
                "date",
                "number",
                "time",
                "text",
                "paragraph",
                "url",
                "duration",
                "form"
            ])
        );
        assert_eq!(
            plan_ask["function"]["parameters"]["properties"]["fields"]["maxItems"],
            5
        );
        assert_eq!(
            plan_ask["function"]["parameters"]["properties"]["fields"]["items"]
                ["additionalProperties"],
            false
        );
        assert_eq!(
            plan_ask["function"]["parameters"]["properties"]["fields"]["items"]["properties"]
                ["input"]["enum"],
            json!([
                "date",
                "number",
                "time",
                "text",
                "paragraph",
                "url",
                "duration"
            ])
        );
        let channel_context = tools
            .iter()
            .find(|tool| tool["function"]["name"] == "channel_context")
            .unwrap();
        let parameters = &channel_context["function"]["parameters"];
        assert_eq!(parameters["additionalProperties"], false);
        assert!(parameters["properties"].as_object().unwrap().is_empty());
        assert!(parameters["required"].as_array().unwrap().is_empty());
        assert!(parameters["properties"].get("age_restricted").is_none());
        let schedule = tools
            .iter()
            .find(|tool| tool["function"]["name"] == "schedule_create")
            .unwrap();
        assert_eq!(
            schedule["function"]["parameters"]["additionalProperties"],
            false
        );
        assert_eq!(
            schedule["function"]["parameters"]["required"],
            json!(["kind", "text", "time", "repeat"])
        );
        assert_eq!(
            schedule["function"]["parameters"]["properties"]["kind"]["enum"],
            json!(["reminder", "prompt"])
        );
        assert_eq!(
            schedule["function"]["parameters"]["properties"]["repeat"]["enum"],
            json!(["once", "daily", "weekdays", "weekly"])
        );
    }

    #[test]
    fn rag_catalog_keeps_server_scope_and_admin_methods_out_of_model_arguments() {
        let catalog = tools_list();
        let chat = chat_tools_from_available(&catalog).unwrap();
        let router = model_tools_from_available(&catalog, PUBLIC_TOOLS, true).unwrap();
        for (name, required) in [
            ("rag_search", json!(["query"])),
            ("data-leviathan", json!(["query"])),
            ("rag_sources", json!([])),
            ("rag_read", json!(["source_id", "passage"])),
        ] {
            let schema = &catalog.iter().find(|t| t["name"] == name).expect(name)["inputSchema"];
            assert_eq!(schema["properties"]["guild_id"]["minimum"], 1);
            assert!(schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("guild_id")));
            let model = &chat.iter().find(|t| t["function"]["name"] == name).unwrap()["function"]
                ["parameters"];
            assert_eq!(model["additionalProperties"], false);
            assert_eq!(model["required"], required);
            for key in [
                "guild_id",
                "channel_id",
                "user_id",
                "message_id",
                "url",
                "path",
            ] {
                assert!(model["properties"].get(key).is_none());
            }
            assert!(!router.iter().any(|t| t["function"]["name"] == name));
        }
        assert_eq!(
            catalog
                .iter()
                .filter(|t| t["name"].as_str().unwrap().starts_with("rag_"))
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn document_client_shares_changes_with_search_and_rejects_forged_scope() {
        let (history, memory) = temp_pair("rag-client");
        let root = history.with_extension("rag");
        std::fs::create_dir(&root).unwrap();
        let client = MemoryMcp::connect_for_test(history.clone(), memory.clone())
            .await
            .unwrap();
        let docs = &client.documents;
        for name in [
            "data-leviathan",
            "rag_search",
            "rag_read",
            "rag_sources",
            "rag_publish",
            "knowsphere/documents",
        ] {
            assert!(client
                .call_chat_tool(name, json!({"guild_id":1}))
                .await
                .is_err());
        }
        for args in [
            json!([]),
            json!({"guild_id":2}),
            json!({"channel_id":2}),
            json!({"user_id":2}),
        ] {
            assert!(docs.call(1, "rag_sources", args).await.is_err());
        }
        for args in [
            json!({"guild_id":2,"query":"orchid"}),
            json!({"user_id":2,"query":"orchid"}),
            json!({"channel_id":2,"query":"orchid"}),
            json!({"action":"add","query":"orchid"}),
        ] {
            assert!(docs.call(1, "data-leviathan", args).await.is_err());
        }
        for name in [
            "rag_publish",
            "rag_remove",
            "memory_forget",
            "knowsphere/documents",
        ] {
            assert!(docs.call(1, name, json!({})).await.is_err());
        }
        assert!(docs.retrieve(1, "orchid").await.unwrap().is_none());
        docs.publish(1, 2, 3, "info.md".into(), b"Old Orchid".to_vec())
            .await
            .unwrap();
        let old = json!({"source_id":"3","passage":1});
        assert_eq!(
            docs.call(1, "rag_read", old.clone()).await.unwrap()["results"][0]["text"],
            "Old Orchid"
        );
        assert!(docs.call(2, "rag_read", old.clone()).await.is_err());
        assert!(docs.retrieve(2, "orchid").await.unwrap().is_none());
        assert!(docs
            .publish(1, 2, 4, "info.md".into(), vec![0xff])
            .await
            .is_err());
        let text = format!("New Orchid\n\n{}", "long ".repeat(45_000));
        docs.publish(1, 2, 4, "info.md".into(), text.into_bytes())
            .await
            .unwrap();
        assert!(docs.call(1, "rag_read", old).await.is_err());
        let hits = docs
            .retrieve(1, "Where is\nOrchid?")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rag::context(&hits)[0]["text"], "New Orchid");
        let reopened = MemoryMcp::connect_for_test(history, memory).await.unwrap();
        assert!(reopened
            .documents
            .status(1)
            .await
            .unwrap()
            .contains("embeddings are off"));
        assert!(reopened
            .documents
            .reindex(1)
            .await
            .unwrap()
            .contains("Rebuilt"));
        assert_eq!(
            reopened
                .documents
                .retrieve(1, "orchid")
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        assert!(reopened
            .documents
            .list(1)
            .await
            .unwrap()
            .contains("info.md"));
        reopened
            .documents
            .remove(1, "info.md".into())
            .await
            .unwrap();
        assert!(reopened
            .documents
            .retrieve(1, "Orchid")
            .await
            .unwrap()
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn rag_rpc_returns_only_published_sources_and_reads_bounded_passages() {
        let (conversation, memory) = temp_pair("rag-read");
        let root = conversation.with_extension("rag");
        std::fs::create_dir(&root).unwrap();
        let store = crate::rag::Store::new(root.clone());
        for (guild, id, name, contents) in [
            (
                1,
                10,
                "guide.md",
                "Alpha\n\nOrchid desk\n\nUse door 4\n\nLast note.",
            ),
            (1, 11, "rooms.txt", "Orchid practice"),
            (2, 12, "hidden.md", "Orchid private pass"),
        ] {
            store
                .publish(guild, 4, id, name.into(), contents.as_bytes().to_vec())
                .await
                .unwrap();
        }
        drop(store);
        let mut server = MemoryServer::new(conversation, memory);
        let http = reqwest::Client::new();
        let mut results = Vec::new();
        for (name, args) in [
            ("rag_sources", json!({"guild_id":1})),
            (
                "rag_search",
                json!({"guild_id":1,"query":"orchid","source":"guide.md","limit":1}),
            ),
            (
                "rag_read",
                json!({"guild_id":1,"source_id":"10","passage":2,"count":2}),
            ),
            ("rag_search", json!({"guild_id":1,"query":"pelican"})),
            (
                "data-leviathan",
                json!({"guild_id":1,"query":"orchid","source":"guide.md","limit":1}),
            ),
        ] {
            let request =
                json!({"id":1,"method":"tools/call","params":{"name":name,"arguments":args}});
            let value = handle_rpc(&mut server, &http, true, request).await.unwrap();
            assert_eq!(value["result"]["isError"], false, "{name}");
            let result = value["result"]["structuredContent"].clone();
            assert!(!result.to_string().contains("private pass"));
            results.push(result);
        }
        assert_eq!(results[0]["sources"].as_array().unwrap().len(), 2);
        assert_eq!(results[0]["sources"][0]["source"], "guide.md");
        assert_eq!(results[0]["sources"][0]["passages"], 4);
        assert!(!results[0].to_string().contains("desk"));
        let matched = &results[1]["results"][0];
        assert_eq!(matched["source_id"], "10");
        assert_eq!(matched["passage"], 2);
        assert_eq!(matched["line"], 3);
        assert_eq!(matched["source_url"], "https://discord.com/channels/1/4/10");
        assert_eq!(results[2]["results"].as_array().unwrap().len(), 2);
        assert_eq!(results[2]["results"][1]["text"], "Use door 4");
        assert!(!results[2].to_string().contains("Last note"));
        assert_eq!(results[3]["results"], json!([]));
        assert_eq!(results[4], results[1]);
        for (name, args) in [
            ("data-leviathan", json!({"query":"orchid"})),
            ("data-leviathan", json!({"guild_id":1,"query":true})),
            (
                "data-leviathan",
                json!({"guild_id":1,"query":"orchid","text":"poison"}),
            ),
            (
                "rag_search",
                json!({"guild_id":1,"query":"Orchid","user_id":2}),
            ),
            ("rag_search", json!({"guild_id":0,"query":"Orchid"})),
            ("rag_search", json!({"query":"Orchid"})),
            (
                "rag_search",
                json!({"guild_id":1,"query":"Orchid","limit":6}),
            ),
            (
                "rag_search",
                json!({"guild_id":1,"query":"Orchid","limit":"1"}),
            ),
            ("rag_search", json!({"guild_id":1,"query":" "})),
            (
                "rag_search",
                json!({"guild_id":1,"query":"Orchid","source":"../guide.md"}),
            ),
            (
                "rag_read",
                json!({"guild_id":1,"source_id":"12","passage":1}),
            ),
            ("rag_read", json!({"guild_id":1,"source_id":10,"passage":1})),
            (
                "rag_read",
                json!({"guild_id":1,"source_id":"10","passage":0}),
            ),
            (
                "rag_read",
                json!({"guild_id":1,"source_id":"10","passage":5}),
            ),
            (
                "rag_read",
                json!({"guild_id":1,"source_id":"10","passage":1,"count":4}),
            ),
            ("rag_sources", json!({"guild_id":1,"url":"x"})),
            ("rag_sources", json!([])),
            ("rag_publish", json!({"guild_id":1})),
        ] {
            let request =
                json!({"id":1,"method":"tools/call","params":{"name":name,"arguments":args}});
            let value = handle_rpc(&mut server, &http, true, request).await.unwrap();
            assert_eq!(value["result"]["isError"], true, "{name}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn memory_router_can_address_projects_and_learning_preferences() {
        let tools = model_tools_from_available(&tools_list(), PUBLIC_TOOLS, true).unwrap();
        let update = tools
            .iter()
            .find(|t| t["function"]["name"] == "memory_update")
            .unwrap();
        let item = &update["function"]["parameters"]["properties"]["changes"]["items"];
        assert_eq!(item["additionalProperties"], false);
        let properties = &item["properties"];
        let fields = properties["field"]["enum"].as_array().unwrap();
        for name in [
            "project",
            "project_progress",
            "learning_goal",
            "skill",
            "preferred_language",
        ] {
            assert!(fields.contains(&json!(name)), "missing {name}");
        }
        assert_eq!(properties["project"]["type"], "string");
        assert_eq!(properties["project"]["maxLength"], 80);
    }

    #[test]
    fn model_cannot_choose_another_members_scope() {
        let tools = model_tools_from_available(&tools_list(), PUBLIC_TOOLS, true).unwrap();
        assert_eq!(tools.len(), PUBLIC_TOOLS.len());
        for tool in tools {
            let schema = &tool["function"]["parameters"];
            for name in ["guild_id", "user_id", "channel_id"] {
                assert!(schema["properties"].get(name).is_none());
                assert!(!schema["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(name)));
            }
        }
        let args = scoped_arguments(
            json!({"guild_id":999,"user_id":999,"changes":[]}),
            1,
            2,
            None,
        )
        .unwrap();
        assert_eq!(args["guild_id"], 1);
        assert_eq!(args["user_id"], 2);
    }

    #[tokio::test]
    async fn rpc_lists_tools_and_scopes_memory() {
        let conversation_path = std::env::temp_dir().join(format!(
            "knowsphere-mcp-{}-history.json",
            std::process::id()
        ));
        let memory_path =
            std::env::temp_dir().join(format!("knowsphere-mcp-{}-memory.json", std::process::id()));
        let _ = std::fs::remove_file(&conversation_path);
        let _ = std::fs::remove_file(&memory_path);
        let mut server = MemoryServer::new(conversation_path.clone(), memory_path.clone());
        let skill_client = reqwest::Client::new();
        let mut initialized = false;
        let init = handle_rpc(
            &mut server,
            &skill_client,
            initialized,
            json!({"id":1,"method":"initialize"}),
        )
        .await
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], PROTOCOL_VERSION);
        initialized = true;
        let tools = handle_rpc(
            &mut server,
            &skill_client,
            initialized,
            json!({"id":2,"method":"tools/list"}),
        )
        .await
        .unwrap();
        assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 36);
        let channel_context = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "channel_context")
            .unwrap();
        assert!(channel_context["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("age_restricted")));
        assert!(tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "quote"));
        let time = handle_rpc(
            &mut server,
            &skill_client,
            initialized,
            json!({"id":5,"method":"tools/call","params":{"name":"current_time","arguments":{}}}),
        )
        .await
        .unwrap();
        assert_eq!(time["result"]["isError"], false);
        assert!(time["result"]["structuredContent"]["unix_seconds"].is_i64());
        let invalid_lookup = handle_rpc(
            &mut server,
            &skill_client,
            initialized,
            json!({"id":6,"method":"tools/call","params":{"name":"define_word","arguments":{"word":"bad/word"}}}),
        )
        .await
        .unwrap();
        assert_eq!(invalid_lookup["result"]["isError"], true);
        let bad_quote = handle_rpc(&mut server, &skill_client, initialized, json!({"id":4,"method":"tools/call","params":{"name":"quote","arguments":{"kind":"unknown"}}})).await.unwrap();
        assert_eq!(bad_quote["result"]["isError"], true);
        let update = handle_rpc(&mut server, &skill_client, initialized, json!({"id":3,"method":"tools/call","params":{"name":"memory_update","arguments":{"guild_id":1,"user_id":2,"changes":[{"field":"nickname","action":"set","value":"Momo"}]}}})).await.unwrap();
        assert_eq!(update["result"]["structuredContent"]["saved"], true);
        let own = server
            .call("memory_status", &json!({"guild_id":1,"user_id":2}))
            .unwrap();
        let other = server
            .call("memory_status", &json!({"guild_id":1,"user_id":3}))
            .unwrap();
        assert_eq!(own["preferences"]["nickname"], "Momo");
        assert!(other["preferences"].get("nickname").is_none());
        server
            .call("memory_off", &json!({"guild_id":1,"user_id":2}))
            .unwrap();
        assert_eq!(
            server
                .call("memory_status", &json!({"guild_id":1,"user_id":2}))
                .unwrap()["enabled"],
            false
        );
        let _ = std::fs::remove_file(conversation_path);
        let _ = std::fs::remove_file(memory_path);
    }

    #[test]
    fn long_term_memory_is_scoped_to_one_member_and_survives_channel_reset() {
        let (conversations, memories) = temp_pair("long-term");
        let load = || MemoryServer::new(conversations.clone(), memories.clone());
        let mut server = load();
        let member = json!({"guild_id":1,"user_id":2,"channel_id":10});
        let changes = json!({
            "guild_id":1,"user_id":2,
            "changes":[
                {"field":"preferred_language","action":"set","value":"Thai"},
                {"field":"skill","action":"add","value":"Rust"},
                {"field":"learning_goal","action":"add","value":"Learn SQL"},
                {"field":"project_progress","action":"set","project":"Atlas","value":"Draft ready"}
            ]
        });
        let expected = json!({
            "preferred_language":"Thai", "skills":["Rust"], "learning_goals":["Learn SQL"],
            "projects":[{"name":"Atlas","progress":"Draft ready"}]
        });
        assert_eq!(
            server.call("memory_update", &changes).unwrap()["preferences"],
            expected
        );
        server.call("conversation_reset", &member).unwrap();
        let mut server = load();
        assert_eq!(
            server.call("memory_status", &member).unwrap()["preferences"],
            expected
        );
        for (guild, user, want) in [(1, 2, expected), (1, 3, json!({})), (2, 2, json!({}))] {
            let scope = json!({"guild_id":guild,"user_id":user,"channel_id":11});
            assert_eq!(
                server.call("memory_context", &scope).unwrap()["preferences"],
                want
            );
        }
        server.call("memory_forget", &member).unwrap();
        assert_eq!(
            load().call("memory_status", &member).unwrap()["preferences"],
            json!({})
        );
        server.call("memory_update", &changes).unwrap();
        server.call("memory_off", &member).unwrap();
        let mut server = load();
        assert_eq!(
            server.call("memory_update", &changes).unwrap()["saved"],
            false
        );
        server.call("memory_on", &member).unwrap();
        assert_eq!(
            server.call("memory_context", &member).unwrap()["preferences"],
            json!({})
        );
        let _ = std::fs::remove_file(conversations);
        let _ = std::fs::remove_file(memories);
    }

    #[test]
    fn invalid_goal_replacement_keeps_the_existing_goal() {
        let (conversations, memories) = temp_pair("goal-edit");
        let mut server = MemoryServer::new(conversations, memories.clone());
        let member = json!({"guild_id":1,"user_id":2});
        server
            .call(
                "memory_update",
                &json!({
                    "guild_id":1,"user_id":2,"changes":[
                        {"field":"learning_goal","action":"add","value":"Learn SQL"}
                    ]
                }),
            )
            .unwrap();
        let edit = server.call(
            "memory_update",
            &json!({
                "guild_id":1,"user_id":2,"changes":[
                    {"field":"learning_goal","action":"remove","value":"Learn SQL"},
                    {"field":"learning_goal","action":"add","value":"https://example.org"}
                ]
            }),
        );
        let status = server.call("memory_status", &member).unwrap();
        let _ = std::fs::remove_file(memories);
        assert!(edit.is_err());
        assert_eq!(
            status["preferences"]["learning_goals"],
            json!(["Learn SQL"])
        );
    }

    #[test]
    fn full_lists_refuse_new_items_but_allow_progress_and_removals() {
        let (conversations, memories) = temp_pair("profile-limits");
        let mut server = MemoryServer::new(conversations, memories.clone());
        let mut update = |changes: Value| {
            server.call(
                "memory_update",
                &json!({"guild_id":1, "user_id":2, "changes":changes}),
            )
        };
        for (field, limit) in [("project", 5), ("learning_goal", 5), ("skill", 10)] {
            let add = |value: &str| json!([{"field":field,"action":"add","value":value}]);
            for i in 0..limit {
                update(add(&format!("Item {i}"))).unwrap();
            }
            assert!(update(add("Extra")).is_err());
            update(add("ITEM 0")).unwrap();
        }
        assert!(update(json!([
            {"field":"project_progress","action":"set","project":"Extra","value":"Draft"}
        ]))
        .is_err());
        let result = update(json!([
            {"field":"project_progress","action":"set","project":"item 0","value":"Revised"},
            {"field":"learning_goal","action":"remove","value":"Item 0"},
            {"field":"learning_goal","action":"add","value":"Extra"}
        ]))
        .unwrap();
        let _ = std::fs::remove_file(memories);
        assert_eq!(result["preferences"]["projects"][0]["progress"], "Revised");
        assert_eq!(
            result["preferences"]["projects"].as_array().unwrap().len(),
            5
        );
        assert_eq!(result["preferences"]["learning_goals"][4], "Extra");
    }

    #[test]
    fn memory_opt_out_clears_all_member_channels_and_survives_restart() {
        let conversation_path = std::env::temp_dir().join(format!(
            "knowsphere-mcp-{}-opt-out-history.json",
            std::process::id()
        ));
        let memory_path = std::env::temp_dir().join(format!(
            "knowsphere-mcp-{}-opt-out-memory.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&conversation_path);
        let _ = std::fs::remove_file(&memory_path);

        let mut server = MemoryServer::new(conversation_path.clone(), memory_path.clone());
        let member = json!({"guild_id":1,"user_id":2});
        server
            .call(
                "memory_update",
                &json!({
                    "guild_id":1,"user_id":2,
                    "changes":[{"field":"nickname","action":"set","value":"Momo"}]
                }),
            )
            .unwrap();
        for channel in [10, 11] {
            assert_eq!(
                server
                    .call(
                        "conversation_append",
                        &json!({
                            "guild_id":1,"user_id":2,"channel_id":channel,
                            "prompt":"hello","response":"hi"
                        })
                    )
                    .unwrap()["saved"],
                true
            );
        }
        server
            .call(
                "conversation_append",
                &json!({
                    "guild_id":1,"user_id":3,"channel_id":10,
                    "prompt":"other member","response":"still here"
                }),
            )
            .unwrap();

        assert_eq!(
            server.call("memory_status", &member).unwrap()["preferences"]["nickname"],
            "Momo"
        );
        for channel in [10, 11] {
            assert_eq!(
                server
                    .call(
                        "memory_context",
                        &json!({
                            "guild_id":1,"user_id":2,"channel_id":channel
                        })
                    )
                    .unwrap()["history"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
        }

        assert_eq!(server.call("memory_off", &member).unwrap()["erased"], true);
        assert_eq!(
            server
                .call(
                    "conversation_append",
                    &json!({
                        "guild_id":1,"user_id":2,"channel_id":10,
                        "prompt":"do not save","response":"ok"
                    })
                )
                .unwrap()["saved"],
            false
        );
        drop(server);

        let mut reopened = MemoryServer::new(conversation_path.clone(), memory_path.clone());
        for channel in [10, 11] {
            let context = reopened
                .call(
                    "memory_context",
                    &json!({
                        "guild_id":1,"user_id":2,"channel_id":channel
                    }),
                )
                .unwrap();
            assert_eq!(context["enabled"], false);
            assert_eq!(context["preferences"], json!({}));
            assert_eq!(context["history"], json!([]));
        }
        let other = reopened
            .call(
                "memory_context",
                &json!({
                    "guild_id":1,"user_id":3,"channel_id":10
                }),
            )
            .unwrap();
        assert_eq!(other["history"][0]["content"], "other member");

        reopened.call("memory_on", &member).unwrap();
        let context = reopened
            .call(
                "memory_context",
                &json!({
                    "guild_id":1,"user_id":2,"channel_id":10
                }),
            )
            .unwrap();
        assert_eq!(context["enabled"], true);
        assert_eq!(context["preferences"], json!({}));
        assert_eq!(context["history"], json!([]));

        let _ = std::fs::remove_file(conversation_path);
        let _ = std::fs::remove_file(memory_path);
    }

    #[test]
    fn memory_context_only_returns_requester_history_across_upgrades_and_quiz_writes() {
        let (conversations, memories) = temp_pair("requester-history");
        let old = json!([{"role":"user","content":"old quote"},{"role":"assistant","content":"old answer"}]);
        std::fs::write(
            &conversations,
            json!({
                "1:3:2": old,
                "1:4:2": {"history": old, "quiz": {"revision":11, "active":null, "replies":{}}},
                "1:3:5": old,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            &memories,
            json!({
                "1:2":{"enabled":true,"preferences":{"nickname":"Momo"}},
                "1:5":{"enabled":false}
            })
            .to_string(),
        )
        .unwrap();
        let load = || MemoryServer::new(conversations.clone(), memories.clone());
        let mut server = load();
        for channel in [3, 4] {
            let scope = json!({"guild_id":1, "channel_id":channel, "user_id":2});
            let context = server.call("memory_context", &scope).unwrap();
            assert_eq!(context["preferences"]["nickname"], "Momo");
            assert_eq!(context["history"], json!([]));
            server.call("conversation_append", &json!({
                "guild_id":1,"channel_id":channel,"user_id":2,"prompt":"new request","response":"new answer"
            })).unwrap();
        }
        server
            .call(
                "quiz_commit",
                &json!({
                    "guild_id":1,"user_id":2,"channel_id":4,"message_id":12,
                    "revision":11,"change":{"active":null,"text":"quiz"},"label":"test/model"
                }),
            )
            .unwrap();
        let mut restarted = load();
        let saved: Value = serde_json::from_slice(&std::fs::read(&conversations).unwrap()).unwrap();
        for channel in [3, 4] {
            let scope = json!({"guild_id":1, "channel_id":channel, "user_id":2});
            let context = restarted.call("memory_context", &scope).unwrap();
            assert_eq!(
                context["history"],
                json!([
                    {"role":"user","content":"new request"},{"role":"assistant","content":"new answer"}
                ])
            );
            assert_eq!(saved[format!("1:{channel}:2")]["history"], old);
        }
        let off = restarted
            .call(
                "memory_context",
                &json!({"guild_id":1,"channel_id":3,"user_id":5}),
            )
            .unwrap();
        assert_eq!(off["enabled"], false);
        restarted
            .call("memory_forget", &json!({"guild_id":1, "user_id":2}))
            .unwrap();
        let erased: Value =
            serde_json::from_slice(&std::fs::read(&conversations).unwrap()).unwrap();
        assert!(erased.get("1:3:2").is_none() && erased.get("1:4:2").is_none());
        assert!(erased.get("1:3:5").is_some());
        std::fs::remove_file(conversations).unwrap();
        std::fs::remove_file(memories).unwrap();
    }

    #[test]
    fn quiz_turns_replay_and_follow_member_erasure_and_opt_out() {
        let (conversations, memories) = temp_pair("quiz");
        let mut server = MemoryServer::new(conversations.clone(), memories.clone());
        let commit =
            |server: &mut MemoryServer, user, channel, message, revision, text: &str| {
                server.call("quiz_commit", &json!({
                "guild_id":1,"user_id":user,"channel_id":channel,"message_id":message,
                "revision":revision,"change":{"active":null,"text":text},"label":"test/model"
            }))
            };
        let context = |server: &mut MemoryServer, user, channel, message| {
            server
                .call(
                    "quiz_context",
                    &json!({
                        "guild_id":1,"user_id":user,"channel_id":channel,"message_id":message
                    }),
                )
                .unwrap()
        };
        commit(&mut server, 2, 3, 10, None::<u64>, "First learner").unwrap();
        commit(&mut server, 4, 3, 11, None, "Second learner").unwrap();
        commit(&mut server, 2, 5, 12, None, "Another channel").unwrap();
        let mut server = MemoryServer::new(conversations.clone(), memories.clone());
        assert_eq!(
            context(&mut server, 2, 3, 10)["reply"]["text"],
            "First learner"
        );
        assert_eq!(
            commit(&mut server, 2, 3, 10, None, "Regenerated").unwrap()["text"],
            "First learner"
        );
        assert!(commit(&mut server, 2, 3, 13, None, "Stale").is_err());
        server
            .call(
                "conversation_reset",
                &json!({"guild_id":1,"user_id":2,"channel_id":5}),
            )
            .unwrap();
        assert!(context(&mut server, 2, 5, 12)["reply"].is_null());
        server
            .call("memory_off", &json!({"guild_id":1,"user_id":2}))
            .unwrap();
        assert!(context(&mut server, 2, 3, 10)["reply"].is_null());
        assert_eq!(
            context(&mut server, 4, 3, 11)["reply"]["text"],
            "Second learner"
        );
        commit(&mut server, 2, 3, 14, None, "Temporary").unwrap();
        assert_eq!(context(&mut server, 2, 3, 14)["reply"]["text"], "Temporary");
        let mut server = MemoryServer::new(conversations.clone(), memories.clone());
        assert!(context(&mut server, 2, 3, 14)["reply"].is_null());
        commit(&mut server, 2, 3, 15, None, "Also temporary").unwrap();
        server
            .call("memory_forget", &json!({"guild_id":1,"user_id":2}))
            .unwrap();
        assert!(context(&mut server, 2, 3, 15)["reply"].is_null());
        let _ = std::fs::remove_file(conversations);
        let _ = std::fs::remove_file(memories);
    }

    fn temp_pair(label: &str) -> (PathBuf, PathBuf) {
        let id = std::process::id();
        let conversation_path =
            std::env::temp_dir().join(format!("knowsphere-mcp-{id}-{label}-history.json"));
        let memory_path =
            std::env::temp_dir().join(format!("knowsphere-mcp-{id}-{label}-memory.json"));
        let _ = std::fs::remove_file(&conversation_path);
        let _ = std::fs::remove_file(&memory_path);
        (conversation_path, memory_path)
    }

    #[tokio::test]
    async fn forum_summary_is_private_and_erasure_rejects_late_writes_across_threads() {
        let (history, memory) = temp_pair("forum-summary");
        let path = history.with_extension("summaries.json");
        let _ = std::fs::remove_file(&path);
        let open = || MemoryMcp::connect_for_test(history.clone(), memory.clone());
        let client = open().await.unwrap();
        let method = "knowsphere/forum_summary";
        let scope = |thread| json!({"guild":1,"forum":2,"activation":100,"thread":thread});
        let read = |thread| json!({"read":scope(thread)});
        let save = |thread, revision: Value| {
            json!({"save":{
                "scope":scope(thread),"revision":revision,
                "summary":{"text":"The team chose green.","sources":{
                    "30":{"member":7,"request":30,"fingerprint":111},
                    "31":{"member":7,"request":30,"fingerprint":112}
                }}
            }})
        };
        assert!(client.call_chat_tool(method, read(3)).await.is_err());
        assert!(client
            .model_tools()
            .iter()
            .all(|t| t["function"]["name"] != method));
        let pending = MemoryMcp::rpc(&client.calls, method, read(4))
            .await
            .unwrap();
        let first = MemoryMcp::rpc(&client.calls, method, read(3))
            .await
            .unwrap();
        assert!(first["summary"].is_null());
        MemoryMcp::rpc(&client.calls, method, save(3, first["revision"].clone()))
            .await
            .unwrap();
        drop(client);
        let client = open().await.unwrap();
        let cached = MemoryMcp::rpc(&client.calls, method, read(3))
            .await
            .unwrap();
        assert_eq!(cached["summary"]["text"], "The team chose green.");
        assert_eq!(cached["verified"], false);
        let mut other = read(3);
        other["read"]["activation"] = json!(200);
        assert!(MemoryMcp::rpc(&client.calls, method, other).await.unwrap()["summary"].is_null());
        client
            .call("memory_forget", json!({}), 1, 7, None)
            .await
            .unwrap();
        assert!(MemoryMcp::rpc(&client.calls, method, read(3))
            .await
            .unwrap()["summary"]
            .is_null());
        let late = MemoryMcp::rpc(&client.calls, method, read(4))
            .await
            .unwrap();
        assert_eq!(late["revision"], pending["revision"]);
        assert!(
            MemoryMcp::rpc(&client.calls, method, save(4, late["revision"].clone()))
                .await
                .is_err()
        );
        assert!(
            MemoryMcp::rpc(&open().await.unwrap().calls, method, read(3))
                .await
                .unwrap()["summary"]
                .is_null()
        );
        for file in [memory, history, path] {
            let _ = std::fs::remove_file(file);
        }
    }

    #[test]
    fn memory_server_rejects_bad_calls_and_resets_one_channel() {
        let (conversation_path, memory_path) = temp_pair("calls");
        let mut server = MemoryServer::new(conversation_path.clone(), memory_path.clone());
        let member = json!({"guild_id":4,"user_id":5,"channel_id":6});
        assert!(server
            .call("nope", &member)
            .unwrap_err()
            .contains("Unknown"));
        assert!(server
            .call(
                "memory_update",
                &json!({"guild_id":4,"user_id":5,"changes":[]})
            )
            .unwrap_err()
            .contains("No valid"));
        server
            .call(
                "conversation_append",
                &json!({"guild_id":4,"user_id":5,"channel_id":6,"prompt":"a","response":"b"}),
            )
            .unwrap();
        assert_eq!(
            server.call("conversation_reset", &member).unwrap()["cleared"],
            true
        );
        assert!(server.call("memory_context", &member).unwrap()["history"]
            .as_array()
            .unwrap()
            .is_empty());
        server.call("memory_off", &member).unwrap();
        assert_eq!(
            server
                .call(
                    "memory_update",
                    &json!({"guild_id":4,"user_id":5,"changes":[{"field":"nickname","action":"set","value":"Momo"}]}),
                )
                .unwrap()["saved"],
            false
        );
        server.call("memory_on", &member).unwrap();
        assert_eq!(
            server.call("memory_forget", &member).unwrap()["forgotten"],
            true
        );
        let _ = std::fs::remove_file(conversation_path);
        let _ = std::fs::remove_file(memory_path);
    }

    async fn lookup_client(label: &str) -> (MemoryMcp, tokio::net::TcpListener) {
        let (history, memory) = temp_pair(label);
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", proxy.local_addr().unwrap());
        let http = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(url).unwrap())
            .build()
            .unwrap();
        let client = MemoryMcp::connect_with_client(history, memory, http)
            .await
            .unwrap();
        (client, proxy)
    }

    #[tokio::test]
    async fn a_pending_lookup_does_not_block_another_chats_memory_or_tools() {
        let (client, proxy) = lookup_client("parallel").await;
        let slow = client.call_chat_tool("quote", json!({}));
        let other = async {
            // Keep the proxy handshake open until a different chat has its results.
            let (held, _) = proxy.accept().await.unwrap();
            let context = client
                .call("memory_context", json!({}), 7, 8, Some(9))
                .await
                .unwrap();
            assert_eq!(context["history"], json!([]));
            let answer = client
                .call_chat_tool("calculate", json!({"expression":"3*7"}))
                .await
                .unwrap();
            assert_eq!(answer["result"], 21.0);
            drop(held);
        };
        let (quote, ()) =
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(slow, other) })
                .await
                .expect("the unrelated chat waited for the blocked quote service");
        assert!(quote.unwrap_err().contains("Quote service"));
    }

    #[tokio::test]
    async fn a_cancelled_lookup_does_not_cost_another_chat_its_result() {
        let (client, proxy) = lookup_client("cancelled").await;
        let client = Arc::new(client);
        tokio::time::timeout(Duration::from_secs(4), async {
            let mut held = Vec::new();
            let mut lookups = JoinSet::new();
            for _ in 0..MAX_CONCURRENT_SKILLS {
                let client = client.clone();
                lookups.spawn(async move { client.call_chat_tool("quote", json!({})).await });
                held.push(proxy.accept().await.unwrap().0);
            }
            lookups.shutdown().await;
            // The callers are gone, but their lookups are still active in the child.
            assert!(client
                .documents
                .retrieve(1, "guide")
                .await
                .unwrap()
                .is_none());
            let next = client.call_chat_tool("calculate", json!({"expression":"7+5"}));
            tokio::pin!(next);
            let status = client.call("memory_status", json!({}), 1, 2, None);
            tokio::select! {
                biased;
                result = &mut next => panic!("a full pool should queue new lookups: {result:?}"),
                result = status => assert_eq!(result.unwrap()["enabled"], true),
            }
            drop(held);
            assert_eq!(next.await.unwrap()["result"], 12.0);
        })
        .await
        .expect("cancelled lookups blocked further work");
    }

    #[tokio::test]
    async fn concurrent_exports_larger_than_the_pipe_keep_their_payloads() {
        let (history, memory) = temp_pair("exports");
        let client = Arc::new(MemoryMcp::connect_for_test(history, memory).await.unwrap());
        let mut batch = JoinSet::new();
        for channel in 0..MAX_CONCURRENT_SKILLS * 2 {
            let client = Arc::clone(&client);
            batch.spawn(async move {
                let body = format!("channel {channel}\n{}\n", "x".repeat(64 * 1024));
                let filename = format!("report-{channel}.md");
                let mut result = client
                    .call_chat_tool(
                        "export_file",
                        json!({"filename":filename,"parts":[{"kind":"markdown","body":body}]}),
                    )
                    .await
                    .unwrap();
                let (name, bytes) = crate::export::detach_file(&mut result).unwrap().unwrap();
                assert_eq!(name, filename);
                assert!(bytes == body.as_bytes());
            });
        }
        tokio::time::timeout(Duration::from_secs(5), batch.join_all())
            .await
            .expect("simultaneous large requests and replies blocked each other");
    }

    #[tokio::test]
    async fn rpc_reports_parse_errors_and_uninitialized_calls() {
        let (conversation_path, memory_path) = temp_pair("rpc");
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server);
        tokio::spawn(async move {
            let _ = serve_io(
                conversation_path,
                memory_path,
                reqwest::Client::new(),
                BufReader::new(server_read),
                server_write,
            )
            .await;
        });
        let (client_read, mut client_write) = tokio::io::split(client);
        let mut client_read = BufReader::new(client_read);
        client_write.write_all(b"not-json\n").await.unwrap();
        client_write.flush().await.unwrap();
        let mut line = String::new();
        client_read.read_line(&mut line).await.unwrap();
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["error"]["code"], -32700);
        client_write
            .write_all(br#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#)
            .await
            .unwrap();
        client_write.write_all(b"\n").await.unwrap();
        client_write.flush().await.unwrap();
        line.clear();
        client_read.read_line(&mut line).await.unwrap();
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["error"]["code"], -32601);
        assert_eq!(rpc_error(json!(3), -1, "nope")["error"]["message"], "nope");
        let _ = std::fs::remove_file(std::env::temp_dir().join(format!(
            "knowsphere-mcp-{}-rpc-history.json",
            std::process::id()
        )));
        let _ = std::fs::remove_file(std::env::temp_dir().join(format!(
            "knowsphere-mcp-{}-rpc-memory.json",
            std::process::id()
        )));
    }

    #[tokio::test]
    async fn in_process_client_saves_and_rejects_a_bad_protocol() {
        let (conversation_path, memory_path) = temp_pair("client");
        let client = MemoryMcp::connect_for_test(conversation_path.clone(), memory_path.clone())
            .await
            .unwrap();
        assert!(!client.model_tools().is_empty());
        assert!(client
            .chat_tools()
            .iter()
            .any(|tool| tool["function"]["name"] == "calculate"));
        let saved = client
            .call(
                "memory_update",
                json!({"changes":[{"field":"pronouns","action":"set","value":"they/them"}]}),
                8,
                9,
                None,
            )
            .await
            .unwrap();
        assert_eq!(saved["saved"], true);
        assert!(client
            .call("memory_status", json!("nope"), 8, 9, None)
            .await
            .is_err());
        let calculated = client
            .call_chat_tool("calculate", json!({"expression":"2+2"}))
            .await
            .unwrap();
        assert_eq!(calculated["result"], 4.0);
        assert!(client
            .call_chat_tool("not-a-tool", json!({}))
            .await
            .unwrap_err()
            .contains("Unknown"));
        assert!(client
            .call_chat_tool("calculate", json!("nope"))
            .await
            .is_err());
        assert!(client
            .call_chat_tool("define_word", json!({"word":"bad/word"}))
            .await
            .unwrap_err()
            .contains("English word"));
        drop(client);

        let (local, remote) = tokio::io::duplex(4096);
        let (remote_read, mut remote_write) = tokio::io::split(remote);
        tokio::spawn(async move {
            let mut incoming = BufReader::new(remote_read);
            let mut line = String::new();
            incoming.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let response =
                json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":"nope"}});
            remote_write
                .write_all(response.to_string().as_bytes())
                .await
                .unwrap();
            remote_write.write_all(b"\n").await.unwrap();
            remote_write.flush().await.unwrap();
        });
        let (client_read, client_write) = tokio::io::split(local);
        let transport = Transport {
            _child: None,
            stdin: Box::new(client_write),
            stdout: BufReader::new(Box::new(client_read)),
            next_id: 0,
        };
        let error = match MemoryMcp::from_transport(transport).await {
            Err(error) => error,
            Ok(_) => panic!("expected a protocol error"),
        };
        assert!(error.contains("protocol version"));

        let (local, remote) = tokio::io::duplex(4096);
        let (remote_read, remote_write) = tokio::io::split(remote);
        tokio::spawn(async move {
            let mut incoming = BufReader::new(remote_read);
            let mut line = String::new();
            let _ = incoming.read_line(&mut line).await;
            drop(remote_write);
        });
        let (client_read, client_write) = tokio::io::split(local);
        let mut transport = Transport {
            _child: None,
            stdin: Box::new(client_write),
            stdout: BufReader::new(Box::new(client_read)),
            next_id: 0,
        };
        assert!(transport
            .request("ping", json!({}))
            .await
            .unwrap_err()
            .contains("closed"));
        let (local, remote) = tokio::io::duplex(4096);
        let (remote_read, mut remote_write) = tokio::io::split(remote);
        tokio::spawn(async move {
            let mut incoming = BufReader::new(remote_read);
            let mut line = String::new();
            incoming.read_line(&mut line).await.unwrap();
            remote_write
                .write_all(br#"{"jsonrpc":"2.0","id":99,"result":{}}"#)
                .await
                .unwrap();
            remote_write.write_all(b"\n").await.unwrap();
            remote_write.flush().await.unwrap();
            line.clear();
            let _ = incoming.read_line(&mut line).await;
            remote_write
                .write_all(br#"{"jsonrpc":"2.0","id":2,"error":{"message":"bad"}}"#)
                .await
                .unwrap();
            remote_write.write_all(b"\n").await.unwrap();
            remote_write.flush().await.unwrap();
            line.clear();
            let _ = incoming.read_line(&mut line).await;
            remote_write
                .write_all(br#"{"jsonrpc":"2.0","id":3}"#)
                .await
                .unwrap();
            remote_write.write_all(b"\n").await.unwrap();
            remote_write.flush().await.unwrap();
            line.clear();
            let _ = incoming.read_line(&mut line).await;
            remote_write.write_all(b"not-json\n").await.unwrap();
            remote_write.flush().await.unwrap();
        });
        let (client_read, client_write) = tokio::io::split(local);
        let mut transport = Transport {
            _child: None,
            stdin: Box::new(client_write),
            stdout: BufReader::new(Box::new(client_read)),
            next_id: 0,
        };
        assert!(transport
            .request("ping", json!({}))
            .await
            .unwrap_err()
            .contains("ID mismatch"));
        assert!(transport
            .request("ping", json!({}))
            .await
            .unwrap_err()
            .contains("bad"));
        assert!(transport
            .request("ping", json!({}))
            .await
            .unwrap_err()
            .contains("missing result"));
        assert!(transport.request("ping", json!({})).await.is_err());

        let with_channel = scoped_arguments(json!({}), 1, 2, Some(3)).unwrap();
        assert_eq!(with_channel["channel_id"], 3);
        let _ = std::fs::remove_file(conversation_path);
        let _ = std::fs::remove_file(memory_path);
    }
}
