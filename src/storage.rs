use crate::quiz;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MAX_HISTORY_MESSAGES: usize = 10;
const MAX_INTERESTS: usize = 10;
const MAX_SKILLS: usize = 10;
const MAX_LEARNING_GOALS: usize = 5;
const MAX_PROJECTS: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn new(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
        }
    }
}

pub(crate) fn read_json(path: &Path) -> Option<Value> {
    match fs::read(path) {
        Ok(data) => match serde_json::from_slice(&data) {
            Ok(value) => Some(value),
            Err(error) => {
                eprintln!("Could not load {}: {error}", path.display());
                None
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            eprintln!("Could not load {}: {error}", path.display());
            None
        }
    }
}

pub(crate) fn save_json<T: Serialize>(path: &Path, data: &T) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(data)?;
    bytes.push(b'\n');
    write_atomic(path, &bytes)
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut temp = path.as_os_str().to_os_string();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    fs::write(&temp, bytes)?;
    fs::rename(temp, path)
}

#[derive(Clone, Default, Serialize)]
struct ConversationRow {
    // Older prompts may quote unrelated Discord messages. Preserve them on
    // disk, but never promote them when a new turn or quiz rewrites this row.
    #[serde(rename = "history", skip_serializing_if = "Vec::is_empty")]
    legacy_history: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    requester_only_history: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quiz: Option<quiz::Journal>,
}

pub struct ConversationStore {
    path: PathBuf,
    rows: BTreeMap<String, ConversationRow>,
    temporary_quizzes: BTreeMap<String, quiz::Journal>,
}

impl ConversationStore {
    pub fn load(path: PathBuf) -> Self {
        let mut rows = BTreeMap::new();
        if let Some(Value::Object(data)) = read_json(&path) {
            for (key, value) in data {
                let legacy = conversation_messages(&value)
                    .or_else(|| value.get("history").and_then(conversation_messages));
                let history = value
                    .get("requester_only_history")
                    .and_then(conversation_messages);
                let mut quiz = value
                    .get("quiz")
                    .and_then(|value| serde_json::from_value::<quiz::Journal>(value.clone()).ok());
                if let Some(journal) = &mut quiz {
                    journal.restore_quiz_launcher();
                }
                if legacy.is_some() || history.is_some() || quiz.is_some() {
                    rows.insert(
                        key,
                        ConversationRow {
                            legacy_history: legacy.unwrap_or_default(),
                            requester_only_history: history.unwrap_or_default(),
                            quiz,
                        },
                    );
                }
            }
        }
        Self {
            path,
            rows,
            temporary_quizzes: BTreeMap::new(),
        }
    }

    pub fn requester_history(&self, key: &str) -> &[ChatMessage] {
        self.rows
            .get(key)
            .map(|row| row.requester_only_history.as_slice())
            .unwrap_or_default()
    }

    pub fn append_turn(&mut self, key: &str, prompt: &str, response: &str) -> io::Result<()> {
        let messages = &mut self
            .rows
            .entry(key.to_owned())
            .or_default()
            .requester_only_history;
        messages.push(ChatMessage::new("user", prompt));
        messages.push(ChatMessage::new("assistant", response));
        if messages.len() > MAX_HISTORY_MESSAGES {
            messages.drain(..messages.len() - MAX_HISTORY_MESSAGES);
        }
        save_json(&self.path, &self.rows)
    }

    pub fn reset(&mut self, key: &str) -> io::Result<()> {
        self.reset_matching(|candidate| candidate == key)
    }

    pub fn reset_member(&mut self, member_key: &str) -> io::Result<()> {
        let Some((guild, user)) = member_key.split_once(':') else {
            return Ok(());
        };
        self.reset_matching(|key| {
            let mut parts = key.split(':');
            matches!((parts.next(), parts.next(), parts.next(), parts.next()),
                (Some(g), Some(_), Some(u), None) if g == guild && u == user)
        })
    }

    fn reset_matching(&mut self, matches: impl Fn(&str) -> bool) -> io::Result<()> {
        let keys = self
            .rows
            .keys()
            .filter(|key| matches(key))
            .cloned()
            .collect::<Vec<_>>();
        let removed = keys
            .into_iter()
            .filter_map(|key| self.rows.remove(&key).map(|row| (key, row)))
            .collect::<Vec<_>>();
        if !removed.is_empty() {
            if let Err(error) = save_json(&self.path, &self.rows) {
                self.rows.extend(removed);
                return Err(error);
            }
        }
        self.temporary_quizzes.retain(|key, _| !matches(key));
        Ok(())
    }

    pub fn quiz_context(&self, key: &str, message_id: u64, enabled: bool) -> quiz::Context {
        let temporary = self.temporary_quizzes.get(key);
        let durable = self.durable_quiz(key, enabled);
        let current = temporary
            .filter(|journal| journal.active.is_some())
            .or(durable)
            .or(temporary);
        let reply = temporary
            .and_then(|journal| journal.replies.get(&message_id))
            .or_else(|| durable.and_then(|journal| journal.replies.get(&message_id)))
            .cloned();
        let grade = reply
            .as_ref()
            .and_then(|reply| reply.quiz_id)
            .and_then(|id| {
                temporary
                    .into_iter()
                    .chain(durable)
                    .flat_map(|journal| journal.replies.values())
                    .find(|reply| reply.graded_quiz_id == Some(id))
                    .cloned()
            });
        quiz::Context {
            outcome: current.and_then(|journal| journal.outcome.clone()),
            revision: current.and_then(|journal| journal.revision),
            active: current.and_then(|journal| journal.active.clone()),
            reply,
            grade,
        }
    }

    fn durable_quiz(&self, key: &str, enabled: bool) -> Option<&quiz::Journal> {
        enabled
            .then(|| self.rows.get(key).and_then(|row| row.quiz.as_ref()))
            .flatten()
    }

    pub fn commit_quiz(
        &mut self,
        key: &str,
        expected: Option<u64>,
        message_id: u64,
        change: quiz::Change,
        label: String,
        enabled: bool,
    ) -> Result<quiz::Reply, String> {
        let context = self.quiz_context(key, message_id, enabled);
        if let Some(reply) = context.reply {
            return Ok(reply);
        }
        if expected != context.revision {
            return Err("The quiz changed before this turn was saved.".into());
        }
        let reply = quiz::Reply {
            text: change.text,
            label,
            choices: change.choices,
            quiz_id: change.quiz_id,
            graded_quiz_id: change.graded_quiz_id,
        };
        // An attempt started while memory was off stays temporary if memory is later enabled.
        if !enabled
            || self.temporary_quizzes.get(key).is_some_and(|journal| {
                journal.active.is_some()
                    || (change.retry_of.is_some() && change.retry_of == journal.revision)
            })
        {
            let journal = self.temporary_quizzes.entry(key.to_owned()).or_default();
            journal.revision = Some(message_id);
            journal.outcome = change.outcome;
            journal.active = change.active;
            journal.replies.insert(message_id, reply.clone());
            return Ok(reply);
        }
        let mut row = self.rows.get(key).cloned().unwrap_or_default();
        let journal = row.quiz.get_or_insert_with(quiz::Journal::default);
        journal.revision = Some(message_id);
        journal.outcome = change.outcome;
        journal.active = change.active;
        journal.replies.insert(message_id, reply.clone());
        let previous = self.rows.insert(key.to_owned(), row);
        if let Err(error) = save_json(&self.path, &self.rows) {
            self.rows.remove(key);
            self.rows.extend(previous.map(|row| (key.to_owned(), row)));
            return Err(format!("Could not save quiz: {error}"));
        }
        Ok(reply)
    }
}

fn conversation_messages(value: &Value) -> Option<Vec<ChatMessage>> {
    let items = value.as_array()?;
    if items.len() % 2 != 0 {
        return None;
    }
    let mut messages = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        messages.push(history_message(index, item)?);
    }
    Some(trim_history(messages))
}

fn history_message(index: usize, item: &Value) -> Option<ChatMessage> {
    let expected_role = if index.is_multiple_of(2) {
        "user"
    } else {
        "assistant"
    };
    let role = item.get("role").and_then(Value::as_str)?;
    let content = item.get("content").and_then(Value::as_str)?;
    if role != expected_role || content.trim().is_empty() {
        return None;
    }
    Some(ChatMessage::new(role, content))
}

fn trim_history(messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    messages
        .into_iter()
        .rev()
        .take(MAX_HISTORY_MESSAGES)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Project {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preferences {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pronouns: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub interests: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_style: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preferred_language: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub learning_goals: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub skills: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    projects: Vec<Project>,
}

impl Preferences {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    fn apply(&mut self, change: &MemoryChange) {
        let remove = change.action == "remove";
        let value = || (!remove).then(|| change.value.clone());
        match change.field.as_str() {
            "nickname" => self.nickname = value(),
            "pronouns" => self.pronouns = value(),
            "reply_style" => self.reply_style = value(),
            "preferred_language" => self.preferred_language = value(),
            "interest" => update_list(&mut self.interests, &change.value, remove),
            "skill" => update_list(&mut self.skills, &change.value, remove),
            "learning_goal" => update_list(&mut self.learning_goals, &change.value, remove),
            "project" | "project_progress" => {
                let name = change.project.as_deref().unwrap_or(&change.value);
                let key = name.to_lowercase();
                let index = self
                    .projects
                    .iter()
                    .position(|p| p.name.to_lowercase() == key);
                if let Some(index) = index {
                    if change.field == "project_progress" {
                        self.projects[index].progress = value();
                    } else if remove {
                        self.projects.remove(index);
                    }
                } else if !remove {
                    self.projects.push(Project {
                        name: name.to_owned(),
                        progress: (change.field == "project_progress")
                            .then(|| change.value.clone()),
                    });
                }
            }
            _ => {}
        }
    }

    fn check_limits(&self) -> Result<(), String> {
        for (name, count, limit) in [
            ("interests", self.interests.len(), MAX_INTERESTS),
            ("skills", self.skills.len(), MAX_SKILLS),
            (
                "learning goals",
                self.learning_goals.len(),
                MAX_LEARNING_GOALS,
            ),
            ("projects", self.projects.len(), MAX_PROJECTS),
        ] {
            if count > limit {
                return Err(format!(
                    "No changes saved. You can keep up to {limit} {name}. Remove one first."
                ));
            }
        }
        Ok(())
    }
}

fn update_list(items: &mut Vec<String>, value: &str, remove: bool) {
    let key = value.to_lowercase();
    if remove {
        items.retain(|item| item.to_lowercase() != key);
    } else if !items.iter().any(|item| item.to_lowercase() == key) {
        items.push(value.to_owned());
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct MemoryEntry {
    enabled: bool,
    preferences: Preferences,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary_after_ms: Option<u64>,
}

pub struct MemoryStore {
    path: PathBuf,
    entries: BTreeMap<String, MemoryEntry>,
}

impl MemoryStore {
    pub fn load(path: PathBuf) -> Self {
        let mut entries = BTreeMap::new();
        if let Some(Value::Object(data)) = read_json(&path) {
            for (key, value) in data {
                if let Some(entry) = memory_entry(&key, &value) {
                    entries.insert(key, entry);
                }
            }
        }
        Self { path, entries }
    }

    pub fn is_enabled(&self, key: &str) -> bool {
        self.entries.get(key).is_none_or(|entry| entry.enabled)
    }

    pub fn allows_summary(&self, guild: u64, user: u64, request: u64) -> bool {
        self.entries
            .get(&format!("{guild}:{user}"))
            .is_none_or(|entry| {
                entry.enabled
                    && entry
                        .summary_after_ms
                        .is_none_or(|after| crate::forum::snowflake_time_ms(request) > after)
            })
    }

    pub fn preferences(&self, key: &str) -> Preferences {
        self.entries
            .get(key)
            .map(|entry| entry.preferences.clone())
            .unwrap_or_default()
    }

    pub fn apply(&mut self, key: &str, changes: &[MemoryChange]) -> Result<(), String> {
        if !self.is_enabled(key) || changes.is_empty() {
            return Ok(());
        }
        let mut preferences = self.preferences(key);
        for change in changes {
            preferences.apply(change);
        }
        preferences.check_limits()?;
        if self
            .entries
            .get(key)
            .map_or(preferences.is_empty(), |e| e.preferences == preferences)
        {
            return Ok(());
        }
        let summary_after_ms = self
            .entries
            .get(key)
            .and_then(|entry| entry.summary_after_ms);
        let previous = self.entries.insert(
            key.to_owned(),
            MemoryEntry {
                enabled: true,
                preferences,
                summary_after_ms,
            },
        );
        if let Err(error) = save_json(&self.path, &self.entries) {
            self.entries.remove(key);
            self.entries
                .extend(previous.map(|entry| (key.to_owned(), entry)));
            return Err(format!("Could not save preferences: {error}"));
        }
        Ok(())
    }

    pub fn forget(&mut self, key: &str) -> io::Result<()> {
        self.erase(key, self.is_enabled(key))
    }

    pub fn set_enabled(&mut self, key: &str, enabled: bool) -> io::Result<()> {
        if enabled && self.is_enabled(key) {
            return Ok(());
        }
        self.erase(key, enabled)
    }

    fn erase(&mut self, key: &str, enabled: bool) -> io::Result<()> {
        // Discord retains old messages. Re-enabling must also exclude the time spent opted out.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis() as u64;
        self.entries.insert(
            key.to_owned(),
            MemoryEntry {
                enabled,
                preferences: Preferences::default(),
                summary_after_ms: Some(now),
            },
        );
        save_json(&self.path, &self.entries)
    }
}

fn memory_entry(key: &str, value: &Value) -> Option<MemoryEntry> {
    if !valid_member_key(key) {
        return None;
    }
    let enabled = value.get("enabled").and_then(Value::as_bool)?;
    let preferences = match value.get("preferences") {
        Some(Value::Object(raw)) if enabled => preferences_from_fields(raw),
        None | Some(Value::Object(_)) => Preferences::default(),
        _ => return None,
    };
    Some(MemoryEntry {
        enabled,
        preferences,
        summary_after_ms: value.get("summary_after_ms").and_then(Value::as_u64),
    })
}

fn preferences_from_fields(raw: &serde_json::Map<String, Value>) -> Preferences {
    let scalar = |field: &str| validate_memory_value(field, raw.get(field)?);
    let list = |key: &str, field: &str, limit| {
        let mut values = Vec::new();
        if let Some(items) = raw.get(key).and_then(Value::as_array) {
            for item in items.iter().take(limit) {
                if let Some(value) = validate_memory_value(field, item) {
                    update_list(&mut values, &value, false);
                }
            }
        }
        values
    };
    let mut projects = Vec::new();
    if let Some(items) = raw.get("projects").and_then(Value::as_array) {
        for item in items.iter().take(MAX_PROJECTS) {
            let Some(name) = validate_memory_value("project", &item["name"]) else {
                continue;
            };
            let key = name.to_lowercase();
            if !projects
                .iter()
                .any(|p: &Project| p.name.to_lowercase() == key)
            {
                projects.push(Project {
                    name,
                    progress: validate_memory_value("project_progress", &item["progress"]),
                });
            }
        }
    }
    Preferences {
        nickname: scalar("nickname"),
        pronouns: scalar("pronouns"),
        reply_style: scalar("reply_style"),
        preferred_language: scalar("preferred_language"),
        interests: list("interests", "interest", MAX_INTERESTS),
        learning_goals: list("learning_goals", "learning_goal", MAX_LEARNING_GOALS),
        skills: list("skills", "skill", MAX_SKILLS),
        projects,
    }
}

fn valid_member_key(key: &str) -> bool {
    key.split_once(':').is_some_and(|(guild, user)| {
        !guild.is_empty()
            && !user.is_empty()
            && guild.bytes().all(|b| b.is_ascii_digit())
            && user.bytes().all(|b| b.is_ascii_digit())
    })
}

fn sensitive_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:nsfw|porn|kink|fetish|sexual|diagnos\w*|medical|suicid\w*|politic\w*|religio\w*|trauma|abuse|address|phone|email)\b").unwrap())
}

fn private_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)https?://|www\.|@|<[@#]|\b\d{5,}\b|\b(?:password|api[_ -]?key|access[_ -]?token|private[_ -]?key)\s*(?:[:=]|is\b)").unwrap()
    })
}

fn validate_memory_value(field: &str, value: &Value) -> Option<String> {
    let limit = match field {
        "nickname" | "preferred_language" => 40,
        "pronouns" => 50,
        "interest" | "skill" | "project" => 80,
        "reply_style" | "learning_goal" => 120,
        "project_progress" => 200,
        _ => return None,
    };
    let text = value.as_str()?;
    if text.chars().any(char::is_control) {
        return None;
    }
    let text = text.trim();
    if text.is_empty()
        || text.chars().count() > limit
        || private_regex().is_match(text)
        || sensitive_regex().is_match(text)
    {
        return None;
    }
    Some(text.to_owned())
}

#[derive(Clone, Debug)]
pub struct MemoryChange {
    field: String,
    action: String,
    value: String,
    project: Option<String>,
}

fn parse_memory_change(item: &Value) -> Option<MemoryChange> {
    let item = item.as_object()?;
    if item
        .keys()
        .any(|key| !matches!(key.as_str(), "field" | "action" | "project" | "value"))
    {
        return None;
    }
    let field = item.get("field")?.as_str()?;
    let action = item.get("action")?.as_str()?;
    let project = match (field, item.get("project")) {
        ("project_progress", Some(name)) => Some(validate_memory_value("project", name)?),
        ("project_progress", None) | (_, Some(_)) => return None,
        _ => None,
    };
    let list = match field {
        "interest" | "skill" | "learning_goal" | "project" => true,
        "nickname" | "pronouns" | "reply_style" | "preferred_language" | "project_progress" => {
            false
        }
        _ => return None,
    };
    let value = match (list, action) {
        (true, "add" | "remove") | (false, "set") => {
            validate_memory_value(field, item.get("value")?)?
        }
        (false, "remove") if item.get("value").is_none_or(Value::is_string) => String::new(),
        _ => return None,
    };
    Some(MemoryChange {
        field: field.to_owned(),
        action: action.to_owned(),
        value,
        project,
    })
}

pub fn parse_memory_changes(text: &str) -> Vec<MemoryChange> {
    let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(text) else {
        return vec![];
    };
    let Some(items) = payload.get("changes").and_then(Value::as_array) else {
        return vec![];
    };
    items
        .iter()
        .take(6)
        .filter_map(parse_memory_change)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("knowsphere-{}-{name}", std::process::id()))
    }

    #[test]
    fn reads_existing_history_and_forgets_only_own_server() {
        let file = path("conversations.json");
        fs::write(&file, r#"{"1:10:2":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"}],"1:11:2":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"}],"2:10:2":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"}],"bad":[{"role":"user","content":"hi"}]}"#).unwrap();
        let mut store = ConversationStore::load(file.clone());
        assert_eq!(store.rows["1:10:2"].legacy_history.len(), 2);
        assert!(store.requester_history("1:10:2").is_empty());
        assert!(!store.rows.contains_key("bad"));
        store.reset_member("1:2").unwrap();
        let reopened = ConversationStore::load(file.clone());
        assert!(!reopened.rows.contains_key("1:10:2"));
        assert!(!reopened.rows.contains_key("1:11:2"));
        assert_eq!(reopened.rows["2:10:2"].legacy_history.len(), 2);
        let _ = fs::remove_file(file);
    }

    fn update_and_reload(file: &Path, changes: Value) -> Preferences {
        let mut store = MemoryStore::load(file.to_owned());
        let changes = parse_memory_changes(&json!({"changes": changes}).to_string());
        store.apply("1:2", &changes).unwrap();
        MemoryStore::load(file.to_owned()).preferences("1:2")
    }

    #[test]
    fn goals_skills_and_language_survive_restart_and_can_be_changed_individually() {
        let file = path("learning-preferences.json");
        fs::write(
            &file,
            r#"{"1:2":{"enabled":true,"preferences":{"nickname":"Momo"}}}"#,
        )
        .unwrap();
        let saved = update_and_reload(
            &file,
            json!([
                {"field":"preferred_language","action":"set","value":" Tiếng Việt "},
                {"field":"learning_goal","action":"add","value":"Learn async Rust"},
                {"field":"learning_goal","action":"add","value":"learn ASYNC rust"},
                {"field":"skill","action":"add","value":"Python"},
                {"field":"skill","action":"add","value":"PYTHON"},
                {"field":"skill","action":"add","value":"Guitar"}
            ]),
        );
        assert_eq!(saved.preferred_language.as_deref(), Some("Tiếng Việt"));
        assert_eq!(saved.learning_goals, ["Learn async Rust"]);
        assert_eq!(saved.skills, ["Python", "Guitar"]);

        let saved = update_and_reload(
            &file,
            json!([
                {"field":"preferred_language","action":"set","value":"Thai"},
                {"field":"learning_goal","action":"remove","value":"LEARN ASYNC RUST"},
                {"field":"skill","action":"remove","value":"python"}
            ]),
        );
        assert_eq!(
            json!(saved),
            json!({
                "nickname":"Momo", "preferred_language":"Thai", "skills":["Guitar"]
            })
        );
        let empty = update_and_reload(
            &file,
            json!([
                {"field":"preferred_language","action":"remove"},
                {"field":"skill","action":"remove","value":"Guitar"},
                {"field":"nickname","action":"remove"}
            ]),
        );
        fs::remove_file(file).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn project_updates_replace_only_the_named_projects_progress() {
        let file = path("named-projects.json");
        let _ = fs::remove_file(&file);
        update_and_reload(
            &file,
            json!([
                {"field":"project","action":"add","value":"Atlas"},
                {"field":"project_progress","action":"set","project":"atlas","value":"First draft"},
                {"field":"project_progress","action":"set","project":"Orion","value":"Design done"}
            ]),
        );
        let saved = update_and_reload(
            &file,
            json!([
                {"field":"project_progress","action":"set","project":" ATLAS ","value":"Tests pass"},
                {"field":"project","action":"add","value":"ATLAS"}
            ]),
        );
        assert!(!saved.is_empty());
        assert_eq!(
            json!(saved.projects),
            json!([
                {"name":"Atlas","progress":"Tests pass"}, {"name":"Orion","progress":"Design done"}
            ])
        );

        let saved = update_and_reload(
            &file,
            json!([
                {"field":"project_progress","action":"remove","project":"AtLaS"},
                {"field":"project_progress","action":"remove","project":"Missing"},
                {"field":"project","action":"remove","value":"orion"}
            ]),
        );
        fs::remove_file(file).unwrap();
        assert_eq!(json!(saved), json!({"projects":[{"name":"Atlas"}]}));
    }

    #[test]
    fn richer_memory_checks_each_value_and_project_name_before_writing() {
        for (field, action, limit) in [
            ("preferred_language", "set", 40),
            ("learning_goal", "add", 120),
            ("skill", "add", 80),
            ("project", "add", 80),
            ("project_progress", "set", 200),
        ] {
            let accepts = |value: Value| {
                let mut item = json!({"field":field,"action":action,"value":value});
                if field == "project_progress" {
                    item["project"] = Value::from("Atlas");
                }
                parse_memory_change(&item).is_some()
            };
            assert!(accepts(Value::from("é".repeat(limit))), "{field}");
            for value in [
                " ",
                "a\nb",
                "https://example.org",
                "my email",
                "<@7>",
                "12345",
                "trauma",
                "api key: example",
                "password = example",
                "a\u{7f}b",
            ] {
                assert!(!accepts(Value::from(value)), "{field}");
            }
            assert!(!accepts(Value::from("é".repeat(limit + 1))), "{field}");
            assert!(!accepts(Value::from(1)), "{field}");
        }
        let invalid = json!([
            {"field":"project_progress","action":"set","value":"Tests pass"},
            {"field":"project_progress","action":"set","project":"@name","value":"OK"},
            {"field":"project_progress","action":"set","project":"Atlas"},
            {"field":"project_progress","action":"remove","project":"https://example.org"},
            {"field":"skill","action":"set","value":"Rust"},
            {"field":"learning_goal","action":"remove"},
            {"field":"project","action":"remove","value":"One","project":"Two"},
            {"field":"project_progress","action":"remove","project":"One","user_id":8},
            {"field":"project_progress","action":"remove","project":"One","value":false}
        ]);
        for item in invalid.as_array().unwrap() {
            assert!(parse_memory_change(item).is_none());
        }
    }

    #[test]
    fn loaded_profiles_drop_invalid_details_and_ignore_stale_data_while_off() {
        let file = path("profile-validation.json");
        let profile = json!({
            "preferred_language":"<@42>",
            "skills":["  Rust ", "rust", "contact@example.org", false],
            "learning_goals":["Learn to draw", "medical details", "x".repeat(121)],
            "projects":[
                {"name":"Atlas", "progress":"https://example.org"},
                {"name":"ATLAS", "progress":"duplicate"},
                {"name":"<@3>", "progress":"invalid name"},
                {"name":"Orbit", "progress":"First draft"},
                {"name":"x".repeat(81)}
            ]
        });
        fs::write(
            &file,
            json!({
                "1:2":{"enabled":true, "preferences":profile},
                "1:3":{"enabled":false, "preferences":profile}
            })
            .to_string(),
        )
        .unwrap();
        let mut store = MemoryStore::load(file.clone());
        assert_eq!(
            json!(store.preferences("1:2")),
            json!({
                "skills":["Rust"], "learning_goals":["Learn to draw"],
                "projects":[{"name":"Atlas"},{"name":"Orbit","progress":"First draft"}]
            })
        );
        assert!(!store.is_enabled("1:3"));
        assert!(store.preferences("1:3").is_empty());
        store.set_enabled("1:3", true).unwrap();
        assert!(store.preferences("1:3").is_empty());
        let _ = fs::remove_file(file);
    }

    #[test]
    fn failed_preference_save_does_not_change_what_the_bot_recalls() {
        let file = path("blocked-preferences.json");
        let temp = path("blocked-preferences.json.tmp");
        fs::write(
            &file,
            r#"{"1:2":{"enabled":true,"preferences":{"skills":["Rust"]}}}"#,
        )
        .unwrap();
        let mut store = MemoryStore::load(file.clone());
        fs::create_dir(&temp).unwrap();
        let changes = parse_memory_changes(
            r#"{"changes":[
            {"field":"skill","action":"add","value":"Piano"}
        ]}"#,
        );
        let result = store.apply("1:2", &changes);
        fs::remove_dir(temp).unwrap();
        fs::remove_file(file).unwrap();
        assert!(result.is_err());
        assert_eq!(store.preferences("1:2").skills, ["Rust"]);
    }

    #[test]
    fn forum_backfill_cannot_restore_erased_or_opted_out_exchanges() {
        let file = path("forum-backfill.json");
        let mut memory = MemoryStore::load(file.clone());
        assert!(memory.allows_summary(1, 2, 10));
        memory.forget("1:2").unwrap();
        assert!(!memory.allows_summary(1, 2, 10));
        assert!(memory.allows_summary(2, 2, 10));
        assert!(memory.allows_summary(1, 3, 10));
        memory.set_enabled("1:2", false).unwrap();
        assert!(!memory.allows_summary(1, 2, u64::MAX));
        memory.set_enabled("1:2", true).unwrap();
        memory
            .apply(
                "1:2",
                &parse_memory_changes(
                    r#"{"changes":[{"field":"nickname","action":"set","value":"River"}]}"#,
                ),
            )
            .unwrap();
        let reopened = MemoryStore::load(file.clone());
        assert!(!reopened.allows_summary(1, 2, 11));
        assert!(reopened.allows_summary(1, 2, u64::MAX));
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn memory_opt_out_and_validation_survive_restart() {
        let file = path("memories.json");
        let _ = fs::remove_file(&file);
        let mut store = MemoryStore::load(file.clone());
        let changes = parse_memory_changes(
            r#"{"changes":[{"field":"nickname","action":"set","value":"Momo"},{"field":"interest","action":"add","value":"crochet"},{"field":"interest","action":"add","value":"http://private.example"}]}"#,
        );
        store.apply("1:2", &changes).unwrap();
        assert_eq!(
            MemoryStore::load(file.clone())
                .preferences("1:2")
                .nickname
                .as_deref(),
            Some("Momo")
        );
        assert_eq!(store.preferences("1:2").interests, ["crochet"]);
        store.set_enabled("1:2", false).unwrap();
        store.apply("1:2", &changes).unwrap();
        let reopened = MemoryStore::load(file.clone());
        assert!(!reopened.is_enabled("1:2"));
        assert!(reopened.preferences("1:2").is_empty());
        let _ = fs::remove_file(file);
    }

    #[test]
    fn load_keeps_preferences_and_drops_a_broken_history_row() {
        let memories = path("preference-fields.json");
        fs::write(
            &memories,
            r#"{"9:8":{"enabled":true,"preferences":{"nickname":"Momo","pronouns":"they","reply_style":"brief","interests":["crochet","http://private.example"]}},"1:2":{"enabled":false,"preferences":[]},"nope":{"enabled":false}}"#,
        )
        .unwrap();
        let store = MemoryStore::load(memories.clone());
        let prefs = store.preferences("9:8");
        assert_eq!(prefs.nickname.as_deref(), Some("Momo"));
        assert_eq!(prefs.pronouns.as_deref(), Some("they"));
        assert_eq!(prefs.reply_style.as_deref(), Some("brief"));
        assert_eq!(prefs.interests, ["crochet"]);
        assert!(store.is_enabled("1:2"));
        assert!(store.is_enabled("nope"));
        let _ = fs::remove_file(memories);

        let history = path("history-edges.json");
        let mut turns = Vec::new();
        for index in 0..6 {
            turns.push(format!(r#"{{"role":"user","content":"u{index}"}}"#));
            turns.push(format!(r#"{{"role":"assistant","content":"a{index}"}}"#));
        }
        fs::write(
            &history,
            format!(
                r#"{{"1:2:9":[{kept}],"1:2:1":[{{"role":"assistant","content":"nope"}},{{"role":"user","content":"x"}}],"1:2:2":[{{"role":"user","content":"  "}},{{"role":"assistant","content":"y"}}]}}"#,
                kept = turns.join(",")
            ),
        )
        .unwrap();
        let store = ConversationStore::load(history.clone());
        let kept = &store.rows["1:2:9"].legacy_history;
        assert_eq!(kept.len(), 10);
        assert_eq!(kept[0].content, "u1");
        assert_eq!(kept.last().expect("newest turn").content, "a5");
        assert!(!store.rows.contains_key("1:2:1"));
        assert!(!store.rows.contains_key("1:2:2"));
        let _ = fs::remove_file(history);
    }

    #[test]
    fn loads_legacy_opt_out_without_preferences_field() {
        let file = path("legacy-opt-out.json");
        fs::write(&file, r#"{"1:2":{"enabled":false}}"#).unwrap();
        let store = MemoryStore::load(file.clone());
        assert!(!store.is_enabled("1:2"));
        let _ = fs::remove_file(file);
    }

    #[test]
    fn broken_files_and_preference_removals_stay_local() {
        let missing = path("missing-read.json");
        let _ = fs::remove_file(&missing);
        assert!(read_json(&missing).is_none());
        let directory = path("read-directory");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).unwrap();
        assert!(read_json(&directory).is_none());
        let _ = fs::remove_dir_all(&directory);
        let broken = path("broken.json");
        fs::write(&broken, b"{").unwrap();
        assert!(read_json(&broken).is_none());
        let _ = fs::remove_file(&broken);

        let history = path("trim-history.json");
        let _ = fs::remove_file(&history);
        let mut store = ConversationStore::load(history.clone());
        for index in 0..6 {
            store
                .append_turn("1:2:3", &format!("user {index}"), &format!("bot {index}"))
                .unwrap();
        }
        let kept = store.requester_history("1:2:3");
        assert_eq!(kept.len(), MAX_HISTORY_MESSAGES);
        assert_eq!(kept[0].content, "user 1");
        store.reset("1:2:3").unwrap();
        assert!(store.requester_history("1:2:3").is_empty());
        store.reset_member("no-colon").unwrap();
        let _ = fs::remove_file(&history);

        let memories = path("preference-edges.json");
        let _ = fs::remove_file(&memories);
        let mut memory = MemoryStore::load(memories.clone());
        memory
            .apply(
                "1:2",
                &parse_memory_changes(
                    r#"{"changes":[
                        {"field":"pronouns","action":"set","value":"they/them"},
                        {"field":"reply_style","action":"set","value":"short"},
                        {"field":"interest","action":"add","value":"crochet"},
                        {"field":"nickname","action":"remove"},
                        {"field":"nope","action":"set","value":"x"}
                    ]}"#,
                ),
            )
            .unwrap();
        let saved = memory.preferences("1:2");
        assert_eq!(saved.pronouns.as_deref(), Some("they/them"));
        assert_eq!(saved.reply_style.as_deref(), Some("short"));
        assert!(saved.nickname.is_none());
        memory
            .apply(
                "1:2",
                &parse_memory_changes(
                    r#"{"changes":[
                        {"field":"pronouns","action":"remove"},
                        {"field":"reply_style","action":"remove"},
                        {"field":"interest","action":"remove","value":"Crochet"}
                    ]}"#,
                ),
            )
            .unwrap();
        let saved = memory.preferences("1:2");
        assert!(saved.pronouns.is_none());
        assert!(saved.reply_style.is_none());
        assert!(saved.interests.is_empty());
        memory.forget("1:2").unwrap();
        assert!(memory.is_enabled("1:2"));
        memory.set_enabled("1:2", false).unwrap();
        memory.forget("1:2").unwrap();
        assert!(!memory.is_enabled("1:2"));
        assert!(parse_memory_changes("not-json").is_empty());
        assert!(parse_memory_changes("{}").is_empty());
        assert!(validate_memory_value("secret", &Value::String("ok".into())).is_none());
        let _ = fs::remove_file(memories);
    }
}
