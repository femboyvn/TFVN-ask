//! Server-wide documents and Q&A notes published by Discord administrators.

use crate::data_leviathan::Topic;
use crate::storage::{read_json, save_json};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex;

mod embeddings;
mod tools;
pub use tools::{is_tool, tool_definitions, DATA_LEVIATHAN};

pub const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_NAME_CHARS: usize = 80;
const MAX_DOCUMENTS: usize = 16;
const MAX_NOTES: usize = 64;
const MAX_NOTE_CHARS: usize = 4096;
const MAX_NOTE_PASSAGES: usize = 32;
const MAX_PASSAGES: usize = 1024;
const BODY_CHARS: usize = 1000;
const MAX_HITS: usize = 3;
const MAX_TOOL_CALLS: usize = 4;
const MAX_EVIDENCE: usize = 12;
const MAX_CACHED_GUILDS: usize = 16;
const CACHE_BUDGET: usize = 256 * 1024 * 1024;

pub fn is_pdf(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("pdf"))
}

pub fn attachment_limit(name: &str) -> u64 {
    if is_pdf(name) {
        crate::forum::MAX_PDF_BYTES
    } else {
        MAX_FILE_BYTES
    }
}

pub fn validate_name(name: &str) -> Result<(), String> {
    let valid = name.rsplit_once('.').is_some_and(|(stem, ext)| {
        stem.chars().any(char::is_alphanumeric)
            && matches!(
                ext.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "txt" | "csv" | "pdf"
            )
    });
    if !valid {
        return Err("Use a .md, .markdown, .txt, .csv or .pdf file.".into());
    }
    if name.chars().count() > MAX_NAME_CHARS
        || name.trim() != name
        || !name
            .chars()
            .all(|ch| ch.is_alphanumeric() || " ._-()".contains(ch))
    {
        return Err("Use a filename of up to 80 letters, numbers, spaces, dots, underscores, hyphens or parentheses.".into());
    }
    Ok(())
}

/// PDFs keep their Discord filename. Only extracted Markdown reaches the store.
pub fn upload_text<'a>(name: &str, bytes: &'a [u8]) -> Result<&'a str, String> {
    validate_name(name)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("The file is larger than 256 KiB.".into());
    }
    let text = std::str::from_utf8(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
        .map_err(|_| "Please use a UTF-8 text file.")?;
    if is_pdf(name) && text.trim_start().starts_with("%PDF-") {
        return Err("The PDF could not be converted to Markdown.".into());
    }
    if text.trim().is_empty()
        || text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
        return Err("The file is empty or contains non-text characters.".into());
    }
    Ok(text)
}

type Documents = BTreeMap<String, Document>;

#[derive(Serialize)]
struct Document {
    channel_id: u64,
    message_id: u64,
    note: bool,
    text: String,
    #[serde(skip)]
    index: Index,
    #[serde(skip)]
    semantic: embeddings::IndexState,
}

impl Document {
    fn new(name: &str, channel_id: u64, message_id: u64, bytes: &[u8]) -> Result<Self, String> {
        if channel_id == 0 || message_id == 0 {
            return Err("Missing Discord source for this file.".into());
        }
        let text = upload_text(name, bytes)?;
        Ok(Self {
            channel_id,
            message_id,
            note: false,
            text: text.to_owned(),
            index: build_index(name, text)?,
            semantic: Default::default(),
        })
    }

    fn restore(name: &str, record: &Value) -> Option<Self> {
        let mut doc = Self::new(
            name,
            record["channel_id"].as_u64()?,
            record["message_id"].as_u64()?,
            record["text"].as_str()?.as_bytes(),
        )
        .ok()?;
        if record["note"] == true {
            doc.mark_note(name).ok()?;
        }
        Some(doc)
    }

    fn mark_note(&mut self, name: &str) -> Result<(), String> {
        if name != note_name(self.message_id) || self.text.chars().count() > MAX_NOTE_CHARS {
            return Err("Use a shorter note or attach a PDF, Markdown, text or CSV file.".into());
        }
        if self.index.passages.len() > MAX_NOTE_PASSAGES {
            self.index = index_sections(name, &self.text, false)?;
            if self.index.passages.len() > MAX_NOTE_PASSAGES {
                return Err(
                    "Use a shorter note or attach a PDF, Markdown, text or CSV file.".into(),
                );
            }
        }
        self.note = true;
        Ok(())
    }
}

fn note_name(message_id: u64) -> String {
    format!("qa-{message_id}.md")
}

#[derive(Default)]
struct Index {
    passages: Vec<Passage>,
    // Each word maps to (passage index, occurrences) in document order.
    postings: HashMap<String, Vec<(usize, usize)>>,
    total_words: usize,
    heap_bytes: usize,
}

struct Passage {
    line: usize,
    last_line: usize,
    text: String,
    length: usize,
}

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    static STOP_WORDS: OnceLock<BTreeSet<&str>> = OnceLock::new();
    let ignored = STOP_WORDS.get_or_init(|| {
        "a about an and are at be can could discord do does for from have how i in is it \
         knowsphere me my of on or our please s server tell the this to transgpt we what \
         when where which who why you your \
         cho các có của gì hãy không là mình nào này ở thì tôi và với đâu"
            .split_whitespace()
            .collect()
    });
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty() && word.chars().count() <= 64)
        .map(str::to_lowercase)
        .filter(|word| !ignored.contains(word.as_str()))
}

impl Index {
    fn add(&mut self, title: &str, line: usize, heading: &str, body: &str) -> Result<(), String> {
        if body.is_empty() {
            return Ok(());
        }
        let id = self.passages.len();
        if id >= MAX_PASSAGES {
            return Err("Too many sections. Split this file into smaller documents.".into());
        }
        let text = if heading.is_empty() {
            body.to_owned()
        } else {
            format!("{heading}\n{body}")
        };
        let mut length = 0;
        for term in words(title).chain(words(&text)) {
            let postings = self.postings.entry(term).or_default();
            match postings.last_mut() {
                Some((last, count)) if *last == id => *count += 1,
                _ => postings.push((id, 1)),
            }
            length += 1;
        }
        self.total_words += length;
        self.passages.push(Passage {
            line,
            last_line: line + body.lines().count() - 1,
            text,
            length,
        });
        Ok(())
    }
}

fn faq_question(line: &str) -> Option<&str> {
    let (key, question) = line.trim().split_once(':')?;
    let question = question.trim();
    ((key.eq_ignore_ascii_case("Q") || key.eq_ignore_ascii_case("Question"))
        && !question.is_empty())
    .then_some(question)
}

fn build_index(name: &str, text: &str) -> Result<Index, String> {
    // Existing uploads close to the passage limit must still load after an upgrade.
    index_sections(name, text, true).or_else(|_| index_sections(name, text, false))
}

fn numbered_item() -> &'static Regex {
    static NUMBERED: OnceLock<Regex> = OnceLock::new();
    NUMBERED.get_or_init(|| {
        Regex::new(r"(?i)^(?:#{1,6}\s+)?(?:[-*]\s+)?\**(?:(?:mục|điều|rule)\s+)?#?([0-9]{1,4})\**[.:)]\**(?:\s|$)").unwrap()
    })
}

fn index_sections(name: &str, text: &str, split_numbered: bool) -> Result<Index, String> {
    let (title, extension) = name.rsplit_once('.').ok_or("Missing file extension.")?;
    let csv = extension.eq_ignore_ascii_case("csv");
    let markdown = !csv && !extension.eq_ignore_ascii_case("txt");
    let mut index = Index::default();
    let mut headings = Vec::new();
    let mut heading = String::new();
    let mut pending_heading = None;
    let mut body = String::new();
    let mut start = 1;
    let mut count = 0;
    for (i, raw) in text.lines().enumerate() {
        let mut line = raw.trim();
        let chars = line.chars().count();
        let content = line.trim_start_matches('#');
        // A short FAQ question stays attached to its answer even when the
        // author left a blank line between them. Nest it under Markdown headings.
        let question = !csv && faq_question(line).is_some();
        let depth = if question {
            7
        } else {
            line.len() - content.len()
        };
        let header = chars < 200
            && (question
                || (csv && i == 0)
                || (markdown && (1..=6).contains(&depth) && content.starts_with(' ')));
        let new_item = split_numbered && !csv && !body.is_empty() && numbered_item().is_match(line);
        if line.is_empty() || header || new_item || count + chars + 1 > BODY_CHARS {
            index.add(title, start, &heading, &body)?;
            body.clear();
            count = 0;
        }
        if header {
            // Keep a standalone heading when the next section isn't nested under it.
            if let Some((number, level, label)) = pending_heading {
                if depth <= level {
                    index.add(title, number, "", label)?;
                }
            }
            pending_heading = Some((i + 1, depth, line));
            headings.retain(|&(level, _)| level < depth);
            headings.push((depth, line));
            heading = headings
                .iter()
                .map(|(_, s)| *s)
                .collect::<Vec<_>>()
                .join("\n");
            if heading.chars().count() >= 200 {
                heading = line.to_owned();
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        pending_heading = None;
        while let Some((limit, _)) = line.char_indices().nth(BODY_CHARS) {
            let cut = line[..limit]
                .rfind(char::is_whitespace)
                .filter(|&cut| cut >= limit / 2)
                .unwrap_or(limit);
            index.add(title, i + 1, &heading, &line[..cut])?;
            line = line[cut..].trim_start();
        }
        if body.is_empty() {
            start = i + 1;
        } else {
            body.push('\n');
            count += 1;
        }
        body.push_str(line);
        count += line.chars().count();
    }
    index.add(title, start, &heading, &body)?;
    if let Some((line, _, label)) = pending_heading {
        index.add(title, line, "", label)?;
    }
    // Account for the expensive allocations once, off the Discord event loop.
    index.heap_bytes = index.passages.capacity() * size_of::<Passage>()
        + index
            .passages
            .iter()
            .map(|p| p.text.capacity())
            .sum::<usize>()
        + index.postings.capacity() * size_of::<(String, Vec<(usize, usize)>)>()
        + index
            .postings
            .iter()
            .map(|(word, postings)| {
                word.capacity() + postings.capacity() * size_of::<(usize, usize)>()
            })
            .sum::<usize>();
    Ok(index)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    #[serde(rename = "source")]
    name: String,
    source_id: String,
    passage: usize,
    passages: usize,
    line: usize,
    last_line: usize,
    text: String,
    #[serde(rename = "source_url")]
    url: String,
}

impl Document {
    fn url(&self, guild: u64) -> String {
        format!(
            "https://discord.com/channels/{guild}/{}/{}",
            self.channel_id, self.message_id
        )
    }

    fn hit(&self, guild: u64, name: &str, id: usize) -> Hit {
        let passage = &self.index.passages[id];
        Hit {
            name: name.to_owned(),
            source_id: self.message_id.to_string(),
            passage: id + 1,
            passages: self.index.passages.len(),
            line: passage.line,
            last_line: passage.last_line,
            text: passage.text.clone(),
            url: self.url(guild),
        }
    }
}

pub fn context(hits: &[Hit]) -> Value {
    Value::Array(
        hits.iter()
            .enumerate()
            .map(|(i, hit)| hit.context(i))
            .collect(),
    )
}

impl Hit {
    fn context(&self, index: usize) -> Value {
        json!({
            "id":format!("K{}", index + 1), "source":self.name, "source_id":self.source_id,
            "passage":self.passage, "passages":self.passages, "line":self.line,
            "last_line":self.last_line, "text":self.text
        })
    }
}

/// One registry per model attempt. A retry starts with only the initial search.
#[derive(Debug, Clone)]
pub struct Evidence {
    pub guild: u64,
    pub hits: Vec<Hit>,
    calls: usize,
    topic: Topic,
}

impl Evidence {
    pub fn new(guild: u64, mut hits: Vec<Hit>, topic: Topic) -> Self {
        hits.retain(|hit| topic.accepts(&hit.text));
        Self {
            guild,
            hits,
            calls: 0,
            topic,
        }
    }

    pub fn count_call(&mut self) -> Result<(), String> {
        if self.calls >= MAX_TOOL_CALLS || self.hits.len() >= MAX_EVIDENCE {
            return Err("Document lookup limit reached. Use the current evidence.".into());
        }
        self.calls += 1;
        Ok(())
    }

    pub fn record(&mut self, mut value: Value) -> Result<Value, String> {
        if value.get("sources").is_some() {
            return Ok(value);
        }
        let results: Vec<Hit> = serde_json::from_value(value["results"].take())
            .map_err(|_| "Invalid document results.")?;
        let mut passages = Vec::new();
        // A follow-up search or adjacent read can return other subjects.
        for hit in results
            .into_iter()
            .filter(|hit| self.topic.accepts(&hit.text))
        {
            let id = match self.hits.iter().position(|existing| {
                existing.source_id == hit.source_id && existing.passage == hit.passage
            }) {
                Some(id) => id,
                None if self.hits.len() >= MAX_EVIDENCE => {
                    value["truncated"] = json!(true);
                    break;
                }
                None => {
                    self.hits.push(hit);
                    self.hits.len() - 1
                }
            };
            passages.push(self.hits[id].context(id));
        }
        value["results"] = Value::Array(passages);
        Ok(value)
    }

    pub fn cite(&self, answer: &mut String, question: &str) -> bool {
        if self.topic.is_posting() && !self.supports_rule_numbers(answer) {
            return false;
        }
        append_citations(answer, &self.hits, question)
    }

    // K1 is a passage ID, never a rule number. Check each numbered claim
    // against its own marker before replacing markers with Discord links.
    fn supports_rule_numbers(&self, answer: &str) -> bool {
        static RULE: OnceLock<Regex> = OnceLock::new();
        let rule = RULE
            .get_or_init(|| Regex::new(r"(?i)\b(?:mục|điều|rule)\s+\**#?([0-9]{1,4})\b").unwrap());
        let mut claims = rule
            .captures_iter(answer)
            .filter_map(|m| m.get(1))
            .peekable();
        while let Some(claim) = claims.next() {
            let end = claims.peek().map_or(answer.len(), |next| next.start());
            let found = citation_marker()
                .captures_iter(&answer[claim.end()..end])
                .any(|marker| {
                    let Some(hit) = marker[1]
                        .parse::<usize>()
                        .ok()
                        .and_then(|n| n.checked_sub(1))
                        .and_then(|i| self.hits.get(i))
                    else {
                        return false;
                    };
                    hit.text.lines().any(|line| {
                        numbered_item()
                            .captures(line)
                            .is_some_and(|item| &item[1] == claim.as_str())
                    })
                });
            if !found {
                return false;
            }
        }
        true
    }
}

fn citation_marker() -> &'static Regex {
    static CITATION: OnceLock<Regex> = OnceLock::new();
    CITATION.get_or_init(|| Regex::new(r"\[\[doc:K([0-9]+)\]\](?:\([^\s)]*\))?").unwrap())
}

fn append_citations(answer: &mut String, hits: &[Hit], question: &str) -> bool {
    let mut used = BTreeSet::new();
    let cleaned = citation_marker().replace_all(answer, |captures: &regex::Captures<'_>| {
        match captures[1].parse::<usize>() {
            Ok(n) if (1..=hits.len()).contains(&n) => {
                used.insert(n);
                format!("[K{n}]")
            }
            _ => String::new(),
        }
    });
    if cleaned.trim().is_empty() && !answer.trim().is_empty() {
        *answer = "I couldn't verify that from the server documents.".into();
        return false;
    }
    *answer = cleaned.trim_end().to_owned();
    if answer.is_empty() || hits.is_empty() {
        return false;
    }
    // A shared word in the question and answer alone is not evidence that the
    // model used a passage. Only suggest matches that supply additional words.
    let mut added = BTreeSet::new();
    if used.is_empty() {
        added.extend(words(answer));
        for word in words(question) {
            added.remove(&word);
        }
    }
    let mut footer = String::new();
    let mut related = 0;
    for (i, hit) in hits.iter().enumerate() {
        let number = i + 1;
        let label = if used.contains(&number) {
            format!("[K{number}]")
        } else if used.is_empty()
            && related < MAX_HITS
            && words(&hit.text).any(|w| added.contains(&w))
        {
            related += 1;
            if footer.is_empty() {
                footer.push_str("\nRelated server documents");
            }
            "-".to_owned()
        } else {
            continue;
        };
        let lines = if hit.line == hit.last_line {
            format!("line {}", hit.line)
        } else {
            format!("lines {}–{}", hit.line, hit.last_line)
        };
        let format = if is_pdf(&hit.name) { "Markdown " } else { "" };
        footer.push_str(&format!(
            "\n{label} [{}, {format}{lines}]({})",
            hit.name, hit.url
        ));
    }
    if !footer.is_empty() {
        answer.push('\n');
        answer.push_str(&footer);
    }
    !used.is_empty()
}

#[cfg(test)]
fn search(documents: &Documents, guild: u64, question: &str) -> Vec<Hit> {
    ranked_hits(
        documents,
        guild,
        question,
        Topic::for_question(question),
        None,
        MAX_HITS,
    )
}

fn ranked_hits(
    documents: &Documents,
    guild: u64,
    question: &str,
    topic: Topic,
    source: Option<&str>,
    limit: usize,
) -> Vec<Hit> {
    let count = documents
        .values()
        .map(|doc| doc.index.passages.len())
        .sum::<usize>();
    let total = documents
        .values()
        .map(|doc| doc.index.total_words)
        .sum::<usize>();
    if total == 0 {
        return Vec::new();
    }
    let average = total as f64 / count as f64;
    // BM25 statistics are local to the requesting guild. Skip words absent from the index.
    let mut weights = Vec::new();
    for term in words(question)
        .chain(words(topic.synonyms()))
        .collect::<BTreeSet<_>>()
    {
        let frequency = documents
            .values()
            .filter_map(|doc| doc.index.postings.get(&term))
            .map(Vec::len)
            .sum::<usize>();
        if frequency > 0 {
            let idf = ((count as f64 + 1.0) / (frequency as f64 + 0.5)).ln();
            weights.push((term, idf));
        }
    }
    if weights.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for (name, doc) in documents {
        if source.is_some_and(|source| source != name) {
            continue;
        }
        let index = &doc.index;
        let mut scores = vec![0.0; index.passages.len()];
        for (term, idf) in &weights {
            let Some(postings) = index.postings.get(term) else {
                continue;
            };
            for &(id, occurrences) in postings {
                let tf = occurrences as f64;
                let norm = 1.2 * (0.25 + 0.75 * index.passages[id].length as f64 / average);
                scores[id] += idf * 2.2 * tf / (tf + norm);
            }
        }
        for (id, score) in scores.into_iter().enumerate() {
            if score > 0.0 && topic.accepts(&index.passages[id].text) {
                candidates.push((score, name, doc, id));
            }
        }
    }
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
    let Some(&(best, ..)) = candidates.first() else {
        return Vec::new();
    };
    // A matching table header alone should not fill the remaining slots.
    // A scoped rule can be much longer than a short channel direction.
    let cutoff = if topic == Topic::AdultPosting {
        0.0
    } else {
        0.4 * best
    };
    let mut seen = BTreeSet::new();
    candidates
        .into_iter()
        .take_while(|(score, ..)| *score >= cutoff)
        .filter(|(_, _, doc, id)| seen.insert(doc.index.passages[*id].text.as_str()))
        .take(limit)
        .map(|(_, name, doc, id)| doc.hit(guild, name, id))
        .collect()
}

#[derive(Default)]
struct Library {
    // An emptied library still needs the no-evidence rule for answers in chat history.
    published_before: bool,
    docs: Documents,
}

fn load(path: &Path) -> Result<Library, String> {
    match read_json(path) {
        None if matches!(path.try_exists(), Ok(false)) => Ok(Library::default()),
        Some(Value::Object(rows)) => {
            let mut sources = BTreeSet::new();
            let (mut files, mut notes) = (0, 0);
            let docs = rows
                .into_iter()
                .filter_map(|(name, record)| {
                    let doc = Document::restore(&name, &record)?;
                    let (count, max) = if doc.note {
                        (&mut notes, MAX_NOTES)
                    } else {
                        (&mut files, MAX_DOCUMENTS)
                    };
                    if *count >= max || !sources.insert(doc.message_id) {
                        return None;
                    }
                    *count += 1;
                    Some((name, doc))
                })
                .take(MAX_DOCUMENTS + MAX_NOTES)
                .collect();
            Ok(Library {
                published_before: true,
                docs,
            })
        }
        _ => {
            eprintln!("Could not load server documents from {}", path.display());
            Err("I couldn't read the server documents.".into())
        }
    }
}

fn save(path: &Path, documents: &BTreeMap<&String, &Document>) -> Result<(), String> {
    save_json(path, documents).map_err(|error| {
        eprintln!(
            "Could not save server documents at {}: {error}",
            path.display()
        );
        "I couldn't save that change. The previous documents are still in use.".into()
    })
}

type GuildDocuments = Arc<Mutex<Option<Library>>>;

// Most recent first. Never evict the writer, an active reader, or a queued caller.
fn trim_cache(guilds: &mut VecDeque<(u64, GuildDocuments)>) -> Vec<Library> {
    let mut bytes = 0;
    let mut count = 0;
    let mut evicted = Vec::new();
    guilds.retain(|(_, cache)| {
        let Ok(mut guard) = cache.try_lock() else {
            return true;
        };
        let cost = guard.as_ref().map_or(0, |library| {
            library
                .docs
                .values()
                .map(|doc| {
                    doc.text.capacity()
                        + doc.index.heap_bytes
                        + doc.semantic.reserved_bytes(doc.index.passages.len())
                })
                .sum::<usize>()
        });
        if (count >= MAX_CACHED_GUILDS || (bytes > 0 && bytes + cost > CACHE_BUDGET))
            && Arc::strong_count(cache) == 1
        {
            if let Some(library) = guard.take() {
                evicted.push(library);
            }
            return false;
        }
        bytes += cost;
        count += 1;
        true
    });
    evicted
}

pub struct Store {
    root: PathBuf,
    guilds: Arc<Mutex<VecDeque<(u64, GuildDocuments)>>>,
    embeddings: Option<Arc<embeddings::Endpoint>>,
}

impl Default for Store {
    fn default() -> Self {
        let root = PathBuf::from(".knownsphere_rag");
        match embeddings::Endpoint::from_env() {
            Ok(Some(endpoint)) => Self::with_embeddings(root, endpoint),
            Ok(None) => Self::new(root),
            Err(reason) => {
                eprintln!("Local embeddings disabled. {reason}");
                Self::new(root)
            }
        }
    }
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            guilds: Arc::default(),
            embeddings: None,
        }
    }

    async fn with_documents<T: Send + 'static>(
        &self,
        guild: u64,
        work: impl FnOnce(&mut Library, &Path) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        if guild == 0 {
            return Err("Missing server for this request.".into());
        }
        let path = self.root.join(format!("{guild}.json"));
        let guilds = self.guilds.clone();
        let cache = {
            let mut entries = guilds.lock().await;
            let cache = entries
                .iter()
                .position(|(id, _)| *id == guild)
                .and_then(|pos| entries.remove(pos))
                .map(|(_, cache)| cache)
                .unwrap_or_default();
            entries.push_front((guild, Arc::clone(&cache)));
            cache
        };
        let weak = Arc::downgrade(&cache);
        let embeddings = self.embeddings.clone();
        // Keep the guild lock through disk I/O even if the Discord turn is cancelled.
        let mut cache = cache.lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let result = (|| {
                let documents = match &mut *cache {
                    Some(library) => library,
                    None => {
                        let mut library = load(&path)?;
                        if let Some(endpoint) = &embeddings {
                            embeddings::load_cache(&mut library, &path, endpoint);
                        }
                        cache.insert(library)
                    }
                };
                let result = work(documents, &path);
                if let Some(endpoint) = &embeddings {
                    embeddings::enqueue(documents, &path, endpoint, weak);
                }
                result
            })();
            drop(cache);
            let retired = trim_cache(&mut guilds.blocking_lock());
            drop(retired);
            result
        })
        .await
        .map_err(|error| {
            eprintln!("Server document task failed: {error}");
            "I couldn't access the server documents."
        })?
    }

    pub async fn publish(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
        name: String,
        bytes: Vec<u8>,
    ) -> Result<String, String> {
        self.put(guild, channel, message, Some(name), bytes).await
    }

    pub async fn publish_note(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
        text: String,
    ) -> Result<String, String> {
        self.put(guild, channel, message, None, text.into_bytes())
            .await
    }

    async fn put(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
        filename: Option<String>,
        bytes: Vec<u8>,
    ) -> Result<String, String> {
        self.with_documents(guild, move |library, path| {
            let docs = &mut library.docs;
            let note = filename.is_none();
            let name = filename.unwrap_or_else(|| note_name(message));
            let replacing = docs.contains_key(&name);
            let mut doc = Document::new(&name, channel, message, &bytes)?;
            if note {
                doc.mark_note(&name)?;
            }
            // Passage reads and the vector cache use the upload as an immutable version.
            if let Some((existing, previous)) = docs.iter().find(|(_, d)| d.message_id == message) {
                if *existing == name && previous.channel_id == channel && previous.text == doc.text && previous.note == note
                {
                    return Ok(format!(
                        "Already published `{name}` for everyone in this server."
                    ));
                }
                return Err(
                    "This upload ID is already in use. Send the file in a new message.".into(),
                );
            }
            if note {
                if let Some((existing, _)) = docs.iter().find(|(_, d)| d.note && d.text.trim() == doc.text.trim()) {
                    return Ok(format!("Already published `{existing}` for everyone in this server."));
                }
                if replacing {
                    return Err("That note name is already in use. Send it in a new message.".into());
                }
                if docs.values().filter(|d| d.note).count() >= MAX_NOTES {
                    return Err("This server has 64 Q&A notes. Combine older answers into an FAQ file or remove a note first.".into());
                }
            } else if !docs.get(&name).is_some_and(|d| !d.note)
                && docs.values().filter(|d| !d.note).count() >= MAX_DOCUMENTS
            {
                return Err("This server already has 16 files. Remove a file first.".into());
            }
            let mut next = docs.iter().collect::<BTreeMap<_, _>>();
            next.insert(&name, &doc);
            save(path, &next)?;
            let action = if replacing { "Replaced" } else { "Published" };
            let mut reply = format!("{action} `{name}` for everyone in this server.");
            if is_pdf(&name) {
                reply.push_str(" Indexed the extracted Markdown.");
            }
            if let Some(previous) = docs.insert(name, doc) {
                embeddings::discard(path, previous.message_id);
            }
            library.published_before = true;
            Ok(reply)
        })
        .await
    }

    pub async fn remove(&self, guild: u64, name: String) -> Result<String, String> {
        self.with_documents(guild, move |library, path| {
            let docs = &mut library.docs;
            let mut next = docs.iter().collect::<BTreeMap<_, _>>();
            next.remove(&name)
                .ok_or("I couldn't find a document with that exact filename.")?;
            save(path, &next)?;
            if let Some(doc) = docs.remove(&name) {
                embeddings::discard(path, doc.message_id);
            }
            Ok(format!("Removed `{name}` from this server's documents."))
        })
        .await
    }

    pub async fn list(&self, guild: u64) -> Result<String, String> {
        self.with_documents(guild, |library, _| {
            let docs = &library.docs;
            if docs.is_empty() {
                return Ok("This server has no published documents.".into());
            }
            let mut list = String::from("Documents available to everyone in this server");
            for name in docs.keys() {
                list.push_str(&format!("\n- `{name}`"));
            }
            Ok(list)
        })
        .await
    }

    #[cfg(test)]
    async fn retrieve(&self, guild: u64, query: &str) -> Result<Option<Vec<Hit>>, String> {
        let query = query.to_owned();
        self.with_documents(guild, move |library, _| {
            Ok(library
                .published_before
                .then(|| search(&library.docs, guild, &query)))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn uploads_accept_only_safe_named_utf8_text_documents() {
        for name in [
            "Chính sách.md",
            "how-to.MARKDOWN",
            "faq (1).TXT",
            "groups.csv",
        ] {
            assert_eq!(
                upload_text(name, "\u{feff}Cà phê\r\n7\tPM".as_bytes()).unwrap(),
                "Cà phê\r\n7\tPM"
            );
        }
        for name in [
            "doc.pdf.exe",
            "photo.jpg",
            "app.exe.txt/other.txt",
            "..\\staff.csv",
            "maybe",
            ".txt",
            "bad\nname.md",
            "a`b.txt",
            "@everyone.md",
            "a](url).md",
        ] {
            assert!(upload_text(name, b"text").is_err(), "{name:?}");
        }
        for bytes in [&b""[..], b"\n \t", b"\x00", b"hello\x1b", b"\xff\xfe"] {
            assert!(upload_text("readable.txt", bytes).is_err());
        }
        assert!(upload_text("huge.txt", &vec![b'x'; 256 * 1024 + 1]).is_err());
        assert!(upload_text(&format!("{}.md", "Đ".repeat(77)), b"text").is_ok());
        assert!(upload_text(&format!("{}.md", "Đ".repeat(78)), b"text").is_err());
    }

    fn documents(entries: &[(&str, &str)]) -> Documents {
        entries
            .iter()
            .enumerate()
            .map(|(i, &(name, text))| {
                (
                    name.to_owned(),
                    Document::new(name, 2, i as u64 + 10, text.as_bytes()).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn pdf_sources_keep_the_original_name_and_cite_lines_of_extracted_markdown() {
        let name = "Thí nghiệm.PDF";
        let docs = documents(&[
            (
                name,
                "# Seminar\n\nThe aurora results were published on Friday.",
            ),
            ("Thí nghiệm.md", "A different report."),
        ]);
        let hits = search(&docs, 7, "aurora");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.starts_with("# Seminar\n"));
        let mut answer = "Friday [[doc:K1]].".to_owned();
        assert!(append_citations(&mut answer, &hits, "aurora"));
        assert!(answer
            .contains("[Thí nghiệm.PDF, Markdown line 3](https://discord.com/channels/7/2/10)"));
        assert!(upload_text(name, b"%PDF-1.7\nraw PDF data\n%%EOF").is_err());
    }

    #[test]
    fn ranks_specific_passages_and_ignores_unrelated_questions() {
        let docs = documents(&[
            (
                "social.md",
                "The picnic is in September.\n\n# Board games\nWe meet on Sunday.",
            ),
            (
                "meetups.txt",
                "The picnic picnic picnic.\n\nThe lantern picnic starts at 6 pm.",
            ),
        ]);
        let hits = search(&docs, 42, "When is the LANTERN picnic?");
        assert_eq!(hits[0].name, "meetups.txt");
        assert_eq!(hits[0].line, 3);
        assert_eq!(hits[0].text, "The lantern picnic starts at 6 pm.");
        assert_eq!(hits[0].url, "https://discord.com/channels/42/2/11");
        assert!(search(&docs, 42, "What is the capital of Ireland?").is_empty());
        assert!(search(&docs, 42, "the is WHAT!").is_empty());
        assert!(search(&docs, 42, "pic").is_empty());
        assert!(search(&docs, 42, "Board games")[0].text.contains("Sunday"));
    }

    #[test]
    fn numbered_rules_have_their_own_source_lines() {
        let text = "# Nội quy\n8: Muốn được vào kênh NSFW thì tạo ticket.\nCần trên 18 tuổi.\n10: Trò chuyện 18+ mời vào nsfw-chat.\n15: Điều khoản khác.";
        for file in ["server_rule.md", "policies.txt"] {
            let docs = documents(&[(file, text)]);
            let hits = search(&docs, 1, "ticket");
            assert_eq!((hits[0].line, hits[0].last_line), (2, 3));
            assert!(!hits[0].text.contains("10:"));
            let hits = search(&docs, 1, "Trò chuyện");
            assert_eq!((hits[0].line, hits[0].last_line), (4, 4));
            assert!(!hits[0].text.contains("15:"));
        }
    }

    #[test]
    fn older_numbered_files_and_notes_still_load_at_the_passage_limit() {
        for (name, limit, note) in [
            ("rules.md", MAX_PASSAGES, false),
            ("qa-7.md", MAX_NOTE_PASSAGES, true),
        ] {
            let text = (1..=limit + 1)
                .map(|i| format!("{i}: item\n"))
                .collect::<String>();
            let saved = json!({"channel_id":2, "message_id":7, "note":note, "text":text});
            let doc = Document::restore(name, &saved).unwrap();
            assert!(doc.index.passages.len() <= limit);
            assert_eq!(doc.index.passages.last().unwrap().last_line, limit + 1);
            assert_eq!(doc.text, text);
        }
    }

    #[test]
    fn a_community_faq_keeps_adjacent_questions_with_their_own_answers() {
        for name in ["faq.md", "faq.txt"] {
            let docs = documents(&[(name,
                "Q: How do I get verified?\nA: Visit the welcome desk.\nQ: Where do I park?\n\nA: Use the east lot.\nQuestion: When is lunch?\nAnswer: At noon.")]);
            for (query, number, line, answer) in [
                ("verified", 1, 2, "welcome desk"),
                ("park", 2, 5, "east lot"),
                ("lunch", 3, 7, "At noon"),
            ] {
                let hits = search(&docs, 8, query);
                assert_eq!(hits.len(), 1);
                let hit = &hits[0];
                assert_eq!(hit.passage, number);
                assert_eq!(hit.line, line);
                assert_eq!(hit.last_line, line);
                assert!(hit.text.contains(query) && hit.text.contains(answer));
                assert_eq!(hit.text.lines().count(), 2);
            }
        }
        let docs = documents(&[(
            "faq.csv",
            "topic,answer\nQ: lunch,at noon\nQ: parking,side lot",
        )]);
        assert_eq!(search(&docs, 1, "lunch")[0].passages, 1);
    }

    #[test]
    fn a_topic_at_the_end_of_a_long_question_can_match() {
        let docs = documents(&[("guide.md", "Lantern meets on Fridays.")]);
        let question = "After the last few weeks of planning with friends, I'm trying to fit \
            all my activities around practice, exams, travel, chores, lessons, work, reading, \
            family, rest, volunteering, errands, lunch, dinner, sports, art, music and school. \
            Which day should I set aside for the Lantern group?";
        let hits = search(&docs, 1, question);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "Lantern meets on Fridays.");
    }

    #[test]
    fn duplicate_passages_leave_room_for_other_relevant_details() {
        let docs = documents(&[
            (
                "a.txt",
                "Lantern schedule\n\nLantern schedule\n\nLantern schedule",
            ),
            ("b.txt", "Lantern room"),
        ]);
        let hits = search(&docs, 1, "Lantern");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].text, "Lantern schedule");
        assert_eq!(hits[1].text, "Lantern room");
    }

    #[test]
    fn matches_file_titles_and_returns_only_a_bounded_set_in_stable_order() {
        let docs = documents(&[
            ("rules.md", "Respect each other."),
            ("b.txt", "Orchid two"),
            ("a.txt", "Orchid one"),
            ("c.txt", "Orchid three"),
            ("d.txt", "Orchid four"),
            ("e.txt", "Orchid five"),
        ]);
        assert_eq!(search(&docs, 1, "our rules")[0].text, "Respect each other.");
        let hits = search(&docs, 1, "orchid");
        assert_eq!(
            hits.iter().map(|hit| hit.name.as_str()).collect::<Vec<_>>(),
            ["a.txt", "b.txt", "c.txt"]
        );
    }

    #[test]
    fn evidence_limits_unique_passages_and_keeps_repeated_ids_stable() {
        let text = (1..=14)
            .map(|n| format!("Orchid {n}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let docs = documents(&[("orchids.md", &text)]);
        let doc = &docs["orchids.md"];
        let mut evidence = Evidence::new(1, vec![doc.hit(1, "orchids.md", 0)], Topic::General);
        for start in [0, 5, 10] {
            evidence.count_call().unwrap();
            let hits = (start..(start + 5).min(14))
                .map(|n| doc.hit(1, "orchids.md", n))
                .collect::<Vec<_>>();
            let data = evidence.record(json!({"results":hits})).unwrap();
            assert_eq!(data["results"][0]["id"], format!("K{}", start + 1));
            if start == 10 {
                assert_eq!(data["truncated"], true);
                assert_eq!(data["results"].as_array().unwrap().len(), 2);
            }
        }
        assert_eq!(evidence.hits.len(), 12);
        assert!(evidence.count_call().is_err());
        let mut fresh = Evidence::new(1, vec![], Topic::General);
        for _ in 0..4 {
            fresh.count_call().unwrap();
        }
        assert!(fresh.count_call().is_err());
    }

    #[tokio::test]
    async fn a_source_id_cannot_resolve_to_two_different_publications() {
        let temp = TempDir::new("duplicate-id");
        let store = Store::new(temp.0.clone());
        store
            .publish(1, 2, 3, "guide.md".into(), b"Original".to_vec())
            .await
            .unwrap();
        for name in ["other.md", "guide.md"] {
            assert!(store
                .publish(1, 2, 3, name.into(), b"Different".to_vec())
                .await
                .is_err());
        }
        let data = store
            .call(
                "rag_read",
                &json!({"guild_id":1,"source_id":"3","passage":1}),
            )
            .await
            .unwrap();
        assert_eq!(data["results"][0]["text"], "Original");
        fs::write(
            temp.0.join("2.json"),
            r#"{
            "alpha.md":{"text":"First","channel_id":2,"message_id":3},
            "second.md":{"text":"Conflict","channel_id":2,"message_id":3},
            "z.md":{"text":"Last","channel_id":2,"message_id":4}
        }"#,
        )
        .unwrap();
        let data = store
            .call("rag_sources", &json!({"guild_id":2}))
            .await
            .unwrap();
        let sources = data["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 2);
        assert_ne!(sources[0]["source_id"], sources[1]["source_id"]);
    }

    #[tokio::test]
    async fn removing_a_document_discards_incomplete_vector_caches() {
        let temp = TempDir::new("stale-vector-file");
        let store = Store::new(temp.0.clone());
        store
            .publish(1, 2, 3, "guide.md".into(), b"Original".to_vec())
            .await
            .unwrap();
        let partial = temp.0.join("1.3.vectors.tmp");
        fs::write(&partial, b"interrupted cache write").unwrap();
        store.remove(1, "guide.md".into()).await.unwrap();
        assert!(!partial.exists());
    }

    #[test]
    fn a_single_csv_record_and_standalone_markdown_titles_are_searchable() {
        let docs = documents(&[
            ("rooms.csv", "Lantern,305\r\n"),
            ("dates.md", "# Check-in on Monday\n\n# Picnic on Friday"),
        ]);
        let hits = search(&docs, 1, "Lantern");
        assert_eq!(hits[0].text, "Lantern,305");
        assert_eq!(hits[0].line, 1);
        assert_eq!(search(&docs, 1, "Monday")[0].line, 1);
        assert_eq!(search(&docs, 1, "Picnic")[0].line, 3);
    }

    #[test]
    fn named_rules_need_a_citation_to_the_corresponding_item() {
        let docs = documents(&[("rules.md", "# Server rules\n**8:** Access.\n10. Chat.")]);
        let doc = &docs["rules.md"];
        let evidence = Evidence::new(
            1,
            vec![doc.hit(1, "rules.md", 1), doc.hit(1, "rules.md", 0)],
            Topic::Posting,
        );
        for (answer, ok) in [
            ("**Mục 10** [[doc:K1]]. Mục 8 [[doc:K2]].", true),
            ("Rule #8 [[doc:K2]].", true),
            ("Chat here [[doc:K1]].", true),
            ("Mục 15 [[doc:K1]].", false),
            ("Mục 10 [[doc:K2]]. Điều 8 [[doc:K1]].", false),
            ("Mục 10 [[doc:K0]].", false),
            ("Mục 8 [[doc:K99]].", false),
            ("Mục 8 chưa có nguồn.", false),
        ] {
            assert_eq!(
                evidence.cite(&mut answer.to_owned(), "Where?"),
                ok,
                "{answer}"
            );
        }
    }

    #[test]
    fn invalid_citations_cannot_leave_an_empty_chat_reply() {
        let mut answer = " [[doc:K9]] ".to_owned();
        append_citations(&mut answer, &[], "What are our hours?");
        assert!(!answer.trim().is_empty());
        assert!(!answer.contains("[[doc:"));
        let mut no_caption = String::new();
        append_citations(&mut no_caption, &[], "Make a chart");
        assert!(no_caption.is_empty());
    }

    #[test]
    fn long_lines_and_csv_rows_keep_unicode_and_the_matching_source() {
        let body = format!(
            "{}\n\n{} HỌP NHÓM vào thứ bảy",
            "cũ ".repeat(3000),
            "🥳".repeat(3100)
        );
        let csv = format!(
            "Name,Room\r\n{}Lantern,304\r\n",
            "Other,212\r\n".repeat(200)
        );
        let docs = documents(&[("gặp.md", &body), ("rooms.csv", &csv)]);
        let hits = search(&docs, 1, "Họp nhóm vào lúc nào?");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.ends_with("HỌP NHÓM vào thứ bảy"));
        assert!(hits[0].text.chars().count() <= 1200);
        let hits = search(&docs, 1, "Lantern");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.starts_with("Name,Room\n"));
        assert!(hits[0].text.contains("Lantern,304"));
        assert!(hits[0].text.chars().count() <= 1200);
    }

    #[test]
    fn generic_discord_words_and_shared_headers_do_not_drown_out_the_answer() {
        for (rows, location) in [(200, "line 202"), (210, "lines 202–212")] {
            let csv = format!("Event,Room\n{}Lantern,304\n", "Other,212\n".repeat(rows));
            let docs = documents(&[
                ("welcome.txt", "Hello! Welcome to our Discord server."),
                ("locations.csv", &csv),
            ]);
            assert!(search(&docs, 1, "Tell me about the server telescope").is_empty());
            let hits = search(&docs, 1, "Which room is the Lantern event in?");
            assert_eq!(hits.len(), 1);
            assert!(hits[0].text.contains("Lantern,304"));
            let mut answer = "Room 304. [[doc:K1]]".to_owned();
            append_citations(&mut answer, &hits, "Which room is the Lantern event in?");
            assert!(answer.contains(&format!(
                "[locations.csv, {location}](https://discord.com/channels/1/2/11)"
            )));
        }
    }

    #[test]
    fn only_valid_citations_link_to_their_original_upload_once() {
        let docs = documents(&[("a.md", "Orchid one"), ("b.md", "Orchid two")]);
        let hits = search(&docs, 7, "Orchid");
        let mut answer = "Two. [[doc:K2]] [[doc:K2]] [[doc:K5]]".to_owned();
        append_citations(&mut answer, &hits, "Orchid");
        assert!(answer.starts_with("Two. [K2] [K2]\n"));
        assert!(!answer.contains("[[doc:"));
        assert_eq!(
            answer
                .matches("https://discord.com/channels/7/2/11")
                .count(),
            1
        );
        assert!(answer.contains("b.md, line 1"));
        assert!(!answer.contains("a.md") && !answer.contains("[K5]"));
        let mut unknown = "No matching documents. [[doc:K1]]".to_owned();
        append_citations(&mut unknown, &[], "unknown");
        assert_eq!(unknown, "No matching documents.");
    }

    #[test]
    fn a_title_and_nested_markdown_sections_keep_their_context() {
        let docs = documents(&[
            (
                "guide.md",
                "# Newcomers\n\n## First visit\nMeet the hosts.\n\n## Follow-up\nTalk to Alex.",
            ),
            ("faq.txt", "A different topic."),
        ]);
        let hits = search(&docs, 1, "Newcomers");
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|hit| hit.text.contains("# Newcomers")));
        assert!(hits
            .iter()
            .any(|hit| hit.text.contains("First visit\nMeet the hosts")));
    }

    pub(super) struct TempDir(pub(super) PathBuf);

    impl TempDir {
        pub(super) fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("knowsphere-rag-{}-{name}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn publications_are_guild_scoped_replaceable_and_removable_across_restart() {
        let temp = TempDir::new("lifecycle");
        let store = Store::new(temp.0.clone());
        assert!(store.retrieve(1, "orchid").await.unwrap().is_none());
        for (guild, text) in [(1, "Orchid in June"), (2, "Orchid in May")] {
            store
                .publish(guild, 3, 4, "events.md".into(), text.as_bytes().to_vec())
                .await
                .unwrap();
        }
        let store = Store::new(temp.0.clone());
        assert!(store.list(1).await.unwrap().contains("events.md"));
        assert!(!store.list(1).await.unwrap().contains("Orchid"));
        let hits = store.retrieve(1, "Orchid").await.unwrap().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "Orchid in June");
        store
            .publish(1, 5, 6, "events.md".into(), b"Tulips in July".to_vec())
            .await
            .unwrap();
        assert!(store
            .retrieve(1, "orchid")
            .await
            .unwrap()
            .unwrap()
            .is_empty());
        assert_eq!(
            store.retrieve(1, "Tulips").await.unwrap().unwrap()[0].url,
            "https://discord.com/channels/1/5/6"
        );
        assert!(store.remove(3, "events.md".into()).await.is_err());
        store.remove(1, "events.md".into()).await.unwrap();
        let store = Store::new(temp.0.clone());
        assert!(store
            .retrieve(1, "Tulips")
            .await
            .unwrap()
            .unwrap()
            .is_empty());
        assert_eq!(
            store.retrieve(2, "Orchid").await.unwrap().unwrap()[0].text,
            "Orchid in May"
        );
        assert!(!temp.0.join("1.json.tmp").exists());
    }

    #[tokio::test]
    async fn idle_libraries_are_evicted_and_reloaded_without_losing_publications() {
        let temp = TempDir::new("eviction");
        let store = Store::new(temp.0.clone());
        store
            .publish(1, 2, 3, "guide.md".into(), b"Orchid".to_vec())
            .await
            .unwrap();
        for guild in 2..=25 {
            assert!(store.retrieve(guild, "Orchid").await.unwrap().is_none());
        }
        assert!(store.guilds.lock().await.len() <= 16);
        assert_eq!(
            store.retrieve(1, "Orchid").await.unwrap().unwrap()[0].text,
            "Orchid"
        );
    }

    #[tokio::test]
    async fn a_failed_read_is_not_cached_as_an_empty_guild() {
        let temp = TempDir::new("failed-read");
        let root = temp.0.join("documents");
        fs::write(&root, b"temporary obstruction").unwrap();
        let store = Store::new(root.clone());
        assert!(store.retrieve(1, "Orchid").await.is_err());
        fs::remove_file(&root).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("1.json"),
            r#"{"events.md":{"channel_id":2,"message_id":3,"text":"Orchid"}}"#,
        )
        .unwrap();
        assert!(store.list(1).await.unwrap().contains("events.md"));
    }

    #[test]
    fn unrelated_answers_do_not_credit_a_document_for_a_shared_word() {
        let docs = documents(&[("events.md", "Rehearsal time is Friday.")]);
        let hits = search(&docs, 1, "What time is it in Tokyo?");
        let mut answer = "The current time in Tokyo is 15:00.".to_owned();
        append_citations(&mut answer, &hits, "What time is it in Tokyo?");
        assert_eq!(answer, "The current time in Tokyo is 15:00.");
    }

    #[test]
    fn ordinary_code_and_spreadsheet_references_survive_citation_rendering() {
        let mut text = "Try `values[K1]` or the spreadsheet cell [K23].".to_owned();
        append_citations(&mut text, &[], "Which entry?");
        assert_eq!(text, "Try `values[K1]` or the spreadsheet cell [K23].");
    }

    #[tokio::test]
    async fn failed_saves_and_bad_uploads_leave_the_previous_index_intact() {
        let temp = TempDir::new("rollback");
        let store = Store::new(temp.0.clone());
        store
            .publish(1, 3, 6, "guide.txt".into(), b"Original".to_vec())
            .await
            .unwrap();
        assert!(store
            .publish(1, 3, 6, "guide.txt".into(), vec![255])
            .await
            .is_err());
        fs::create_dir(temp.0.join("1.json.tmp")).unwrap();
        assert!(store
            .publish(1, 3, 7, "guide.txt".into(), b"Revised".to_vec())
            .await
            .is_err());
        assert!(store.remove(1, "guide.txt".into()).await.is_err());
        assert!(store
            .publish(1, 3, 8, "new.txt".into(), b"New".to_vec())
            .await
            .is_err());
        assert!(!store.list(1).await.unwrap().contains("new.txt"));
        assert_eq!(
            store.retrieve(1, "Original").await.unwrap().unwrap()[0].text,
            "Original"
        );
    }

    #[tokio::test]
    async fn concurrent_writers_keep_each_other_and_validate_every_row_on_reload() {
        let temp = TempDir::new("concurrent");
        let store = Store::new(temp.0.clone());
        let (a, b) = tokio::join!(
            store.publish(1, 2, 3, "alpha.md".into(), b"First".to_vec()),
            store.publish(1, 2, 4, "beta.md".into(), b"Second".to_vec()),
        );
        a.unwrap();
        b.unwrap();
        let store = Store::new(temp.0.clone());
        let list = store.list(1).await.unwrap();
        assert!(list.contains("alpha.md") && list.contains("beta.md"));
        fs::write(
            temp.0.join("2.json"),
            r#"{
            "ok.csv":{"text":"Who\nAnna","channel_id":2,"message_id":3},
            "no.md":{"text":"Anna","channel_id":0,"message_id":3},
            "bad.exe":{"text":"Anna","channel_id":2,"message_id":4},
            "empty.md":{}
        }"#,
        )
        .unwrap();
        let hits = store.retrieve(2, "Anna").await.unwrap().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "ok.csv");
    }

    #[tokio::test]
    async fn community_notes_have_separate_capacity_and_identical_reposts_share_a_source() {
        let temp = TempDir::new("community-notes");
        let store = Store::new(temp.0.clone());
        for id in 1..=16 {
            store
                .publish(1, 2, id, format!("guide{id}.md"), b"Shared".to_vec())
                .await
                .unwrap();
        }
        for id in 20..84 {
            let text = format!("Q: When is session {id}?\nA: At noon.");
            store.publish_note(1, 3, id, text).await.unwrap();
        }
        let store = Store::new(temp.0.clone());
        let list = store.list(1).await.unwrap();
        assert!(list.contains("guide16.md") && list.contains("qa-83.md"));
        assert_eq!(list.lines().count(), 81);
        let repeated = store
            .publish_note(1, 4, 85, "Q: When is session 20?\nA: At noon.".into())
            .await
            .unwrap();
        assert!(repeated.contains("qa-20.md"));
        assert_eq!(store.list(1).await.unwrap(), list);
        assert!(store
            .publish_note(1, 3, 86, "Another".into())
            .await
            .is_err());
        assert!(store
            .publish(1, 2, 87, "extra.txt".into(), b"More".to_vec())
            .await
            .is_err());
        store.remove(1, "qa-20.md".into()).await.unwrap();
        assert!(store
            .publish_note(1, 3, 88, "A".repeat(4097))
            .await
            .is_err());
        assert!(store
            .publish_note(1, 3, 88, "x\n\n".repeat(33))
            .await
            .is_err());
        store.publish_note(1, 3, 88, "Orchid".into()).await.unwrap();
        let hits = store.retrieve(1, "Orchid").await.unwrap().unwrap();
        assert_eq!(hits[0].url, "https://discord.com/channels/1/3/88");
        assert_eq!(hits[0].name, "qa-88.md");
        assert!(store.retrieve(2, "Orchid").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn document_limit_allows_replacing_an_existing_file() {
        let temp = TempDir::new("capacity");
        let store = Store::new(temp.0.clone());
        for id in 1..=16 {
            store
                .publish(1, 2, id, format!("{id}.txt"), b"Hello".to_vec())
                .await
                .unwrap();
        }
        assert!(store
            .publish(1, 2, 17, "17.txt".into(), b"Overflow".to_vec())
            .await
            .is_err());
        store
            .publish(1, 2, 17, "1.txt".into(), b"Replacement".to_vec())
            .await
            .unwrap();
        assert_eq!(
            store.retrieve(1, "Replacement").await.unwrap().unwrap()[0].name,
            "1.txt"
        );
    }
}
