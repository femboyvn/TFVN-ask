//! Optional, operator-configured local embeddings. No chatbot credentials are used.

use super::{Document, Library, Store, Topic};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::json;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

const MAX_DIM: usize = 4096;
const BATCH: usize = 16;
const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const BACKOFF: Duration = Duration::from_secs(30);

enum RequestError {
    Rejected,
    Unavailable,
}

pub(super) struct Endpoint {
    http: Client,
    url: Url,
    model: String,
    pub min_similarity: f32,
    cooldown: Mutex<Option<Instant>>,
    workers: Semaphore,
}

impl Endpoint {
    pub fn from_env() -> Result<Option<Self>, &'static str> {
        let url = std::env::var("RAG_EMBEDDING_URL").unwrap_or_default();
        let model = std::env::var("RAG_EMBEDDING_MODEL").unwrap_or_default();
        if url.trim().is_empty() && model.trim().is_empty() {
            return Ok(None);
        }
        let floor = std::env::var("RAG_MIN_SIMILARITY")
            .unwrap_or_else(|_| "0.6".into())
            .parse::<f32>()
            .map_err(|_| "RAG_MIN_SIMILARITY must be a number.")?;
        Self::new(url.trim(), model.trim(), floor).map(Some)
    }

    fn new(address: &str, model: &str, min_similarity: f32) -> Result<Self, &'static str> {
        let url = Url::parse(address).map_err(|_| "Invalid RAG_EMBEDDING_URL.")?;
        let host = url.host_str().unwrap_or_default();
        let local = host == "localhost"
            || match host.trim_matches(['[', ']']).parse::<IpAddr>() {
                Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private(),
                Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unique_local(),
                Err(_) => false,
            };
        if !local
            || !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("Use a local embedding URL without credentials, a query or a fragment.");
        }
        if model.trim().is_empty()
            || model.chars().count() > 128
            || model.chars().any(char::is_control)
        {
            return Err("Set RAG_EMBEDDING_MODEL to a local model name.");
        }
        if !(0.0..=1.0).contains(&min_similarity) || min_similarity == 0.0 {
            return Err("RAG_MIN_SIMILARITY must be above 0 and at most 1.");
        }
        // Keep local document data off the general HTTP client's proxy and redirect paths.
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(1))
            .resolve("localhost", std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
            .build()
            .map_err(|_| "Could not initialize the local embedding client.")?;
        Ok(Self {
            http,
            url,
            model: model.to_owned(),
            min_similarity,
            cooldown: Mutex::new(None),
            workers: Semaphore::new(2),
        })
    }

    fn available(&self) -> bool {
        self.cooldown
            .lock()
            .is_ok_and(|until| until.is_none_or(|t| Instant::now() >= t))
    }

    async fn embed(&self, input: &[String], timeout: Duration) -> Result<Vec<Vec<f32>>, ()> {
        if !self.available() {
            return Err(());
        }
        match self.request(input, timeout).await {
            Ok(vectors) => Ok(vectors),
            Err(RequestError::Rejected) => Err(()),
            Err(RequestError::Unavailable) => {
                if let Ok(mut until) = self.cooldown.lock() {
                    *until = Some(Instant::now() + BACKOFF);
                }
                eprintln!(
                    "Local embedding request failed. Using keyword search during retry backoff."
                );
                Err(())
            }
        }
    }

    async fn request(
        &self,
        input: &[String],
        timeout: Duration,
    ) -> Result<Vec<Vec<f32>>, RequestError> {
        let mut response = self
            .http
            .post(self.url.clone())
            .json(&json!({"model":self.model,"input":input}))
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| RequestError::Unavailable)?;
        if matches!(response.status().as_u16(), 400 | 413 | 422) {
            return Err(RequestError::Rejected);
        }
        if !response.status().is_success() {
            return Err(RequestError::Unavailable);
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_RESPONSE as u64)
        {
            return Err(RequestError::Rejected);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| RequestError::Unavailable)?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE {
                return Err(RequestError::Rejected);
            }
            bytes.extend_from_slice(&chunk);
        }
        decode(&bytes, input.len()).map_err(|_| RequestError::Rejected)
    }

    pub async fn query(&self, query: &str) -> Option<Vec<f32>> {
        self.embed(&[query.to_owned()], Duration::from_secs(2))
            .await
            .ok()?
            .pop()
    }

    async fn index(&self, cache: &WeakLibrary, name: &str) -> Result<Vec<Vec<f32>>, ()> {
        let _slot = self.workers.acquire().await.map_err(|_| ())?;
        // Waiting jobs hold only an upload name. Copy text only for an active worker.
        let input: Vec<_> = {
            let cache = cache.upgrade().ok_or(())?;
            let guard = cache.lock().await;
            let doc = guard.as_ref().and_then(|l| l.docs.get(name)).ok_or(())?;
            if doc.semantic.task.as_ref().map(JoinHandle::id) != Some(tokio::task::id()) {
                return Err(());
            }
            doc.index
                .passages
                .iter()
                .map(|p| format!("{name}\n{}", p.text))
                .collect()
        };
        let mut vectors: Vec<Vec<f32>> = Vec::with_capacity(input.len());
        for batch in input.chunks(BATCH) {
            let rows = self.embed(batch, Duration::from_secs(10)).await?;
            if vectors
                .first()
                .is_some_and(|first| first.len() != rows[0].len())
            {
                return Err(());
            }
            vectors.extend(rows);
        }
        Ok(vectors)
    }
}

#[derive(Deserialize)]
struct Response {
    data: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    index: usize,
    embedding: Vec<f32>,
}

fn decode(bytes: &[u8], count: usize) -> Result<Vec<Vec<f32>>, ()> {
    let mut response: Response = serde_json::from_slice(bytes).map_err(|_| ())?;
    if count == 0 || response.data.len() != count {
        return Err(());
    }
    response.data.sort_unstable_by_key(|row| row.index);
    let width = response.data[0].embedding.len();
    if !(1..=MAX_DIM).contains(&width) {
        return Err(());
    }
    let mut vectors = Vec::with_capacity(count);
    for (i, row) in response.data.into_iter().enumerate() {
        let mut vector = row.embedding;
        let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
        if row.index != i || vector.len() != width || !norm.is_finite() || norm <= 0.0 {
            return Err(());
        }
        for value in &mut vector {
            *value /= norm;
        }
        vectors.push(vector);
    }
    Ok(vectors)
}

#[derive(Default)]
pub(super) struct IndexState {
    pub vectors: Vec<Vec<f32>>,
    task: Option<JoinHandle<()>>,
    failed: Option<Instant>,
    last_mismatch: Option<Instant>,
}

impl IndexState {
    pub fn reserved_bytes(&self, rows: usize) -> usize {
        let width = if self.task.is_some() {
            MAX_DIM
        } else {
            self.vectors.first().map_or(0, Vec::len)
        };
        rows * (width * size_of::<f32>() + size_of::<Vec<f32>>())
    }
}

impl Drop for IndexState {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

fn cache_path(path: &Path, id: u64) -> PathBuf {
    path.with_extension(format!("{id}.vectors"))
}

pub(super) fn discard(path: &Path, id: u64) {
    let cache = cache_path(path, id);
    for file in [cache.with_extension("vectors.tmp"), cache] {
        if let Err(error) = std::fs::remove_file(file) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("Could not remove an obsolete vector cache: {error}");
            }
        }
    }
}

// Cache integrity and invalidation only. The JSON document is authoritative.
// Hash the exact chunk boundaries as well as the model and raw vector bytes.
fn signature(endpoint: &Endpoint, name: &str, doc: &Document, bytes: &[u8]) -> [u8; 8] {
    let mut hash = DefaultHasher::new();
    (
        "v1",
        endpoint.url.as_str(),
        &endpoint.model,
        name,
        doc.message_id,
    )
        .hash(&mut hash);
    for passage in &doc.index.passages {
        passage.text.hash(&mut hash);
    }
    bytes.hash(&mut hash);
    hash.finish().to_le_bytes()
}

fn restore(path: &Path, endpoint: &Endpoint, name: &str, doc: &Document) -> Option<Vec<Vec<f32>>> {
    let file = cache_path(path, doc.message_id);
    let rows = doc.index.passages.len();
    if rows == 0 || std::fs::metadata(&file).ok()?.len() > (8 + rows * MAX_DIM * 4) as u64 {
        return None;
    }
    let bytes = std::fs::read(file).ok()?;
    let (checksum, data) = bytes.split_at_checked(8)?;
    let stride = data.len() / rows;
    if stride == 0
        || stride * rows != data.len()
        || !stride.is_multiple_of(4)
        || stride > MAX_DIM * 4
        || checksum != signature(endpoint, name, doc, data)
    {
        return None;
    }
    let mut vectors = Vec::with_capacity(rows);
    for row in data.chunks_exact(stride) {
        let mut vector = Vec::with_capacity(stride / 4);
        for piece in row.chunks_exact(4) {
            vector.push(f32::from_le_bytes(piece.try_into().ok()?));
        }
        let norm = vector.iter().map(|v| v * v).sum::<f32>();
        if !(0.999..=1.001).contains(&norm) {
            return None;
        }
        vectors.push(vector);
    }
    Some(vectors)
}

fn persist(path: &Path, endpoint: &Endpoint, name: &str, doc: &Document) {
    let mut bytes = vec![0; 8];
    for vector in &doc.semantic.vectors {
        for value in vector {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    let checksum = signature(endpoint, name, doc, &bytes[8..]);
    bytes[..8].copy_from_slice(&checksum);
    if let Err(error) = crate::storage::write_atomic(&cache_path(path, doc.message_id), &bytes) {
        eprintln!("Could not persist a vector cache. Search remains available: {error}");
    }
}

type WeakLibrary = Weak<tokio::sync::Mutex<Option<Library>>>;

pub(super) fn load_cache(library: &mut Library, path: &Path, endpoint: &Endpoint) {
    for (name, doc) in &mut library.docs {
        if let Some(vectors) = restore(path, endpoint, name, doc) {
            doc.semantic.vectors = vectors;
        }
    }
}

pub(super) fn enqueue(
    library: &mut Library,
    path: &Path,
    endpoint: &Arc<Endpoint>,
    cache: WeakLibrary,
) {
    if !endpoint.available() {
        return;
    }
    for (name, doc) in &mut library.docs {
        let state = &mut doc.semantic;
        if !state.vectors.is_empty()
            || state.task.is_some()
            || state.failed.is_some_and(|at| at.elapsed() < BACKOFF)
        {
            continue;
        }
        let name = name.clone();
        let path = path.to_owned();
        let endpoint = Arc::clone(endpoint);
        let cache = cache.clone();
        state.task = Some(tokio::spawn(async move {
            let id = tokio::task::id();
            let result = endpoint.index(&cache, &name).await;
            let Some(cache) = cache.upgrade() else {
                return;
            };
            let mut guard = cache.lock_owned().await;
            // Validate the actual job under the guild lock. A reindex can replace
            // this job even if the upload message ID is unchanged.
            let _ = tokio::task::spawn_blocking(move || {
                let Some(doc) = guard.as_mut().and_then(|l| l.docs.get_mut(&name)) else {
                    return;
                };
                if doc.semantic.task.as_ref().map(JoinHandle::id) != Some(id) {
                    return;
                }
                doc.semantic.task = None;
                match result {
                    Ok(rows) => {
                        doc.semantic.vectors = rows;
                        doc.semantic.failed = None;
                        persist(&path, &endpoint, &name, doc);
                    }
                    Err(()) => doc.semantic.failed = Some(Instant::now()),
                }
            })
            .await;
        }));
    }
}

impl Store {
    pub(super) fn with_embeddings(root: PathBuf, endpoint: Endpoint) -> Self {
        Self {
            embeddings: Some(Arc::new(endpoint)),
            ..Self::new(root)
        }
    }

    pub async fn reindex(&self, guild: u64) -> Result<String, String> {
        let enabled = self.embeddings.is_some();
        self.with_documents(guild, move |library, path| {
            if library.docs.is_empty() {
                return Ok("This server has no published documents.".into());
            }
            for (name, doc) in &mut library.docs {
                doc.index = super::build_index(name, &doc.text)?;
                doc.semantic = IndexState::default();
                discard(path, doc.message_id);
            }
            let mut text = "Rebuilt this server's keyword index.".to_owned();
            if enabled {
                text.push_str(" Local embeddings will refresh in the background. Check progress with the status command.");
            }
            Ok(text)
        }).await
    }

    pub async fn status(&self, guild: u64) -> Result<String, String> {
        let endpoint = self.embeddings.clone();
        self.with_documents(guild, move |library, _| {
            let docs = &library.docs;
            let total = docs.len();
            let notes = docs.values().filter(|doc| doc.note).count();
            let passages = docs.values().map(|d| d.index.passages.len()).sum::<usize>();
            let mut message = format!("Keyword search covers {} files, {notes} Q&A notes and {passages} passages.", total - notes);
            if let Some(endpoint) = endpoint {
                let ready = docs.values().filter(|doc| !doc.semantic.vectors.is_empty()).count();
                let kind = if notes == 0 { "files" } else { "sources" };
                message.push_str(&format!(" Local embeddings have {ready} of {total} {kind} ready."));
                if !endpoint.available() || docs.values().any(|d| d.semantic.failed.is_some()) {
                    message.push_str(" Embedding requests failed. Keyword search remains available. Retrying on access after 30 seconds.");
                }
            } else {
                message.push_str(" Local embeddings are off.");
            }
            Ok(message)
        }).await
    }
}

fn semantic_hits(
    library: &Library,
    guild: u64,
    query: &[f32],
    floor: f32,
    topic: Topic,
    source: Option<&str>,
) -> Option<Vec<super::Hit>> {
    let mut scores = Vec::new();
    let mut compatible = false;
    for (name, doc) in &library.docs {
        if source.is_some_and(|s| s != name) {
            continue;
        }
        for (index, row) in doc.semantic.vectors.iter().enumerate() {
            if row.len() != query.len() {
                continue;
            }
            compatible = true;
            let score = row.iter().zip(query).map(|(a, b)| a * b).sum::<f32>();
            if score >= floor && topic.accepts(&doc.index.passages[index].text) {
                scores.push((score, name, doc, index));
            }
        }
    }
    if !compatible {
        return None;
    }
    scores.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut seen = std::collections::BTreeSet::new();
    Some(
        scores
            .into_iter()
            .filter(|(_, _, doc, id)| seen.insert(&doc.index.passages[*id].text))
            .take(24)
            .map(|(_, name, doc, id)| doc.hit(guild, name, id))
            .collect(),
    )
}

// Reciprocal rank fusion combines the two orders without treating BM25
// scores as cosine similarities. Prefer exact words when ranks tie.
fn fuse(words: Vec<super::Hit>, vectors: Vec<super::Hit>, limit: usize) -> Vec<super::Hit> {
    let mut candidates: Vec<(f64, super::Hit)> = Vec::new();
    for list in [words, vectors] {
        for (rank, hit) in list.into_iter().enumerate() {
            let score = 1.0 / (20.0 + rank as f64 + 1.0);
            if let Some((weight, _)) = candidates
                .iter_mut()
                .find(|(_, prev)| prev.source_id == hit.source_id && prev.passage == hit.passage)
            {
                *weight += score;
            } else {
                candidates.push((score, hit));
            }
        }
    }
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut seen = std::collections::BTreeSet::new();
    candidates
        .into_iter()
        .filter(|(_, hit)| seen.insert(hit.text.clone()))
        .take(limit)
        .map(|(_, hit)| hit)
        .collect()
}

impl Store {
    pub(super) async fn search(
        &self,
        guild: u64,
        query: String,
        source: Option<String>,
        limit: usize,
    ) -> Result<serde_json::Value, String> {
        // Release the store lock before HTTP. The final lookup always uses current files.
        let mut embedding = None;
        if let Some(endpoint) = self.embeddings.as_ref().filter(|e| e.available()) {
            let wanted = source.clone();
            let ready = self
                .with_documents(guild, move |library, _| {
                    Ok(library.docs.iter().any(|(name, doc)| {
                        wanted.as_ref().is_none_or(|target| target == name)
                            && !doc.semantic.vectors.is_empty()
                    }))
                })
                .await?;
            if ready {
                embedding = endpoint
                    .query(&query)
                    .await
                    .map(|v| (v, endpoint.min_similarity));
            }
        }
        self.with_documents(guild, move |library, path| {
            let topic = Topic::for_question(&query);
            let dense = embedding.and_then(|(vector, floor)| {
                // The endpoint can change models behind an unchanged alias.
                for doc in library.docs.values_mut() {
                    let state = &mut doc.semantic;
                    if state
                        .vectors
                        .first()
                        .is_some_and(|v| v.len() != vector.len())
                    {
                        state.vectors.clear();
                        discard(path, doc.message_id);
                        if state.last_mismatch.is_some_and(|t| t.elapsed() < BACKOFF) {
                            state.failed = Some(Instant::now());
                        }
                        state.last_mismatch = Some(Instant::now());
                    }
                }
                semantic_hits(library, guild, &vector, floor, topic, source.as_deref())
            });
            let words = super::ranked_hits(
                &library.docs,
                guild,
                &query,
                topic,
                source.as_deref(),
                if dense.is_some() { 24 } else { limit },
            );
            let (mode, results) = match dense {
                Some(hits) => ("hybrid", fuse(words, hits, limit)),
                None => ("keyword", words),
            };
            Ok(json!({"published_before":library.published_before,"mode":mode,"results":results}))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rag::{tests::TempDir, Store};
    use crate::tests::serve_recorded_responses;
    use serde_json::json;

    #[test]
    fn rejects_untrusted_endpoints_and_invalid_embedding_parameters() {
        for url in [
            "http://127.0.0.1:1234/v1/embeddings",
            "http://localhost:8000/embed",
            "https://[::1]/embeddings",
            "http://10.0.0.2:8090/embeddings",
            "http://192.168.55.2:9999/v1/embeddings",
        ] {
            assert!(Endpoint::new(url, "local/model", 0.6).is_ok(), "{url}");
        }
        for url in [
            "file:///tmp/model",
            "http://example.com/embed",
            "https://127.0.0.1.example.org/embed",
            "http://169.254.169.254/",
            "http://127.0.0.1:23/embed?key=no",
            "http://public@localhost/v1/embeddings",
            "http://[::ffff:1.1.1.1]/v1/embeddings",
        ] {
            assert!(Endpoint::new(url, "model", 0.6).is_err(), "{url}");
        }
        for (model, floor) in [
            ("", 0.5),
            ("a\nb", 0.5),
            ("x", f32::NAN),
            ("x", 1.1),
            ("x", -0.1),
        ] {
            assert!(Endpoint::new("http://localhost/embeddings", model, floor).is_err());
        }
    }

    #[test]
    fn response_vectors_follow_input_order_and_malformed_batches_fail_closed() {
        let good = json!({"data":[
            {"index":1,"embedding":[0,42]},
            {"index":0,"embedding":[3,4]}
        ]});
        let vectors = decode(&good.to_string().into_bytes(), 2).unwrap();
        assert_eq!(vectors, [vec![0.6, 0.8], vec![0., 1.]]);
        for data in [
            json!([{"index":1,"embedding":[0,1]}]),
            json!([{"index":0,"embedding":[1]},{"index":0,"embedding":[1]}]),
            json!([{"index":0,"embedding":[1]},{"index":1,"embedding":[1,2]}]),
            json!([{"index":0,"embedding":[0,0]},{"index":1,"embedding":[1,1]}]),
            json!([{"index":0,"embedding":[]},{"index":1,"embedding":[]}]),
            json!([{"index":0,"embedding":"bad"},{"index":1,"embedding":[1]}]),
            json!([{"index":2,"embedding":[1]},{"index":1,"embedding":[1]}]),
        ] {
            assert!(decode(&json!({"data":data}).to_string().into_bytes(), 2).is_err());
        }
    }

    fn batch(vectors: &[[f32; 2]]) -> (u16, String) {
        let data = vectors
            .iter()
            .enumerate()
            .map(|(index, v)| json!({"index":index,"embedding":v}))
            .collect::<Vec<_>>();
        (200, json!({"data":data}).to_string())
    }

    async fn wait_until_ready(store: &Store) {
        wait_for_guild(store, 1).await
    }

    async fn wait_for_guild(store: &Store, guild: u64) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !store
                .status(guild)
                .await
                .unwrap()
                .contains("1 of 1 files ready")
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("indexing did not finish");
    }

    fn local_store(dir: &TempDir, base: &str, model: &str) -> Store {
        let endpoint = Endpoint::new(&format!("{base}/embeddings"), model, 0.65).unwrap();
        Store::with_embeddings(dir.0.clone(), endpoint)
    }

    #[tokio::test]
    async fn hybrid_ranking_favors_shared_evidence_and_respects_thresholds_and_limits() {
        let (base, _) = serve_recorded_responses(vec![
            batch(&[[0., 1.], [0.8, 0.6], [1., 0.], [0.6, 0.8]]),
            batch(&[[1., 0.]]),
            batch(&[[1., 0.]]),
        ])
        .await;
        let dir = TempDir::new("hybrid-ranking");
        let store = local_store(&dir, &base, "tiny");
        store
            .publish(
                1,
                2,
                7,
                "guide.md".into(),
                b"Lantern hours.\n\nLantern bicycle racks.\n\nBike parking.\n\nCoffee machine."
                    .to_vec(),
            )
            .await
            .unwrap();
        wait_until_ready(&store).await;
        for (limit, expected) in [(5, vec![2, 1, 3]), (1, vec![2])] {
            let result = store
                .call(
                    "rag_search",
                    &json!({"guild_id":1,"query":"Lantern cycling","limit":limit}),
                )
                .await
                .unwrap();
            let passages = result["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|hit| hit["passage"].as_u64().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(passages, expected);
        }
    }

    #[tokio::test]
    async fn unrelated_high_similarity_cannot_replace_channel_rules() {
        // The embedding endpoint ranks the narrow restriction highest.
        let (base, mut requests) = serve_recorded_responses(vec![
            batch(&[[0.8, 0.6], [0.7, 0.7], [1., 0.]]),
            batch(&[[1., 0.]]),
        ])
        .await;
        let dir = TempDir::new("hybrid-channel-rules");
        let store = local_store(&dir, &base, "tiny");
        let rules = "1: Kênh NSFW cần xác minh.\n2: Trò chuyện 18+ ở nsfw-chat.\n3: Không dùng quốc kỳ trong hình ảnh khiêu gợi.";
        store
            .publish(1, 2, 7, "rules.md".into(), rules.as_bytes().to_vec())
            .await
            .unwrap();
        wait_until_ready(&store).await;
        let query = "Can I post suggestive pictures in general chat?";
        let result = store
            .call(
                "data-leviathan",
                &json!({"guild_id":1,"query":query,"limit":2}),
            )
            .await
            .unwrap();
        assert_eq!(result["mode"], "hybrid");
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|hit| hit["line"] != 3));
        requests.try_recv().unwrap();
        assert_eq!(requests.try_recv().unwrap()["input"], json!([query]));
    }

    #[tokio::test]
    async fn rejected_input_does_not_disable_semantic_search_for_other_servers() {
        let (base, _) = serve_recorded_responses(vec![
            batch(&[[1., 0.]]),
            batch(&[[0., 1.]]),
            (413, "rejected input".into()),
            batch(&[[0., 1.]]),
        ])
        .await;
        let dir = TempDir::new("embedding-rejected");
        let store = local_store(&dir, &base, "tiny");
        for id in [1, 2] {
            store
                .publish(id, 3, id, "guide.md".into(), b"Bicycles".to_vec())
                .await
                .unwrap();
            wait_for_guild(&store, id).await;
        }
        let first = store
            .call("rag_search", &json!({"guild_id":1,"query":"Bicycles"}))
            .await
            .unwrap();
        assert_eq!(first["mode"], "keyword");
        let second = store
            .call("rag_search", &json!({"guild_id":2,"query":"cycling"}))
            .await
            .unwrap();
        assert_eq!(second["mode"], "hybrid");
        assert_eq!(second["results"][0]["text"], "Bicycles");
    }

    #[tokio::test]
    async fn a_changed_vector_width_refreshes_old_vectors_without_blocking_keyword_answers() {
        let wider = || {
            (
                200,
                json!({"data":[{"index":0,"embedding":[0,0,1]}]}).to_string(),
            )
        };
        let (base, mut requests) =
            serve_recorded_responses(vec![batch(&[[1., 0.]]), wider(), wider(), wider()]).await;
        let dir = TempDir::new("embedding-size");
        let store = local_store(&dir, &base, "tiny");
        store
            .publish(1, 2, 3, "guide.txt".into(), b"Bicycles".to_vec())
            .await
            .unwrap();
        wait_until_ready(&store).await;
        let first = store
            .call("rag_search", &json!({"guild_id":1,"query":"Bicycles"}))
            .await
            .unwrap();
        assert_eq!(first["mode"], "keyword");
        assert_eq!(first["results"][0]["line"], 1);
        wait_until_ready(&store).await;
        let second = store
            .call("rag_search", &json!({"guild_id":1,"query":"cycling"}))
            .await
            .unwrap();
        assert_eq!(second["mode"], "hybrid");
        assert_eq!(second["results"][0]["text"], "Bicycles");
        assert_eq!(std::iter::from_fn(|| requests.try_recv().ok()).count(), 4);
    }

    #[tokio::test]
    async fn stale_index_work_and_removed_documents_cannot_reappear_after_a_slow_response() {
        use crate::tests::{read_model_request, send_model_response};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        let dir = TempDir::new("embedding-race");
        let store = local_store(&dir, &base, "tiny");
        let name = "guide.md";
        tokio::time::timeout(Duration::from_secs(5), async {
            store
                .publish(1, 2, 4, name.into(), b"Old hours".to_vec())
                .await
                .unwrap();
            let mut old = server.accept().await.unwrap().0;
            let _ = read_model_request(&mut old).await.unwrap();
            let hits = store
                .call("rag_search", &json!({"guild_id":1,"query":"hours"}))
                .await
                .unwrap();
            assert_eq!(hits["mode"], "keyword");
            assert_eq!(hits["results"][0]["text"], "Old hours");
            store
                .publish(1, 2, 5, name.into(), b"New location".to_vec())
                .await
                .unwrap();
            let mut new = server.accept().await.unwrap().0;
            assert!(read_model_request(&mut new).await.unwrap()["input"][0]
                .as_str()
                .unwrap()
                .contains("New location"));
            send_model_response(&mut new, 200, &batch(&[[1., 0.]]).1).await;
            wait_until_ready(&store).await;
            send_model_response(&mut old, 200, &batch(&[[0., 1.]]).1).await;
            assert!(!dir.0.join("1.4.vectors").exists());
            let pending_query = async {
                store
                    .call("rag_search", &json!({"guild_id":1,"query":"site"}))
                    .await
                    .unwrap()
            };
            let remove = async {
                let mut socket = server.accept().await.unwrap().0;
                assert_eq!(
                    read_model_request(&mut socket).await.unwrap()["input"],
                    json!(["site"])
                );
                store.remove(1, name.into()).await.unwrap();
                send_model_response(&mut socket, 200, &batch(&[[1., 0.]]).1).await;
            };
            let (result, ()) = tokio::join!(pending_query, remove);
            assert_eq!(result["results"], json!([]));
            assert!(!dir.0.join("1.5.vectors").exists());
        })
        .await
        .expect("network calls must not hold the guild lock");
    }

    #[tokio::test]
    async fn changing_the_model_or_corrupting_a_cache_triggers_a_fresh_index() {
        let (base, mut requests) = serve_recorded_responses(vec![
            batch(&[[1., 0.]]),
            batch(&[[0., 1.]]),
            batch(&[[1., 0.]]),
            batch(&[[1., 0.]]),
        ])
        .await;
        let dir = TempDir::new("embedding-cache");
        let store = local_store(&dir, &base, "first");
        store
            .publish(1, 2, 3, "guide.txt".into(), b"Bicycles".to_vec())
            .await
            .unwrap();
        wait_until_ready(&store).await;
        assert_eq!(requests.try_recv().unwrap()["model"], "first");
        drop(store);
        let store = local_store(&dir, &base, "other");
        wait_until_ready(&store).await;
        assert_eq!(requests.try_recv().unwrap()["model"], "other");
        drop(store);
        std::fs::write(dir.0.join("1.3.vectors"), b"corrupt data").unwrap();
        let store = local_store(&dir, &base, "other");
        wait_until_ready(&store).await;
        assert_eq!(requests.try_recv().unwrap()["model"], "other");
        store.reindex(1).await.unwrap();
        wait_until_ready(&store).await;
        assert_eq!(requests.try_recv().unwrap()["model"], "other");
    }

    #[tokio::test]
    async fn semantic_matches_survive_restart_without_reembedding_and_fail_back_to_bm25() {
        let (base, mut requests) = serve_recorded_responses(vec![
            batch(&[[1., 0.], [0., 1.]]),
            batch(&[[1., 0.]]),
            batch(&[[0., 1.]]),
            (500, "outage".into()),
        ])
        .await;
        let dir = TempDir::new("hybrid");
        let store = local_store(&dir, &base, "tiny");
        store
            .publish(
                1,
                2,
                3,
                "guide.txt".into(),
                b"Bicycles allowed.\n\nCarry an umbrella.".to_vec(),
            )
            .await
            .unwrap();
        wait_until_ready(&store).await;
        let index = requests.try_recv().unwrap();
        assert_eq!(index["model"], "tiny");
        assert_eq!(index["input"].as_array().unwrap().len(), 2);
        assert!(index["input"][0]
            .as_str()
            .unwrap()
            .contains("Bicycles allowed."));
        let result = store
            .call("rag_search", &json!({"guild_id":1,"query":"cycling"}))
            .await
            .unwrap();
        assert_eq!(result["mode"], "hybrid");
        assert_eq!(result["results"][0]["line"], 1);
        assert_eq!(result["results"].as_array().unwrap().len(), 1);
        assert_eq!(requests.try_recv().unwrap()["input"], json!(["cycling"]));
        drop(store);
        let store = local_store(&dir, &base, "tiny");
        let result = store
            .call("rag_search", &json!({"guild_id":1,"query":"rain"}))
            .await
            .unwrap();
        assert_eq!(result["results"][0]["line"], 3);
        assert_eq!(requests.try_recv().unwrap()["input"], json!(["rain"]));
        let fallback = store
            .call("rag_search", &json!({"guild_id":1,"query":"umbrella"}))
            .await
            .unwrap();
        assert_eq!(fallback["mode"], "keyword");
        assert_eq!(fallback["results"][0]["source"], "guide.txt");
        assert_eq!(requests.try_recv().unwrap()["input"], json!(["umbrella"]));
        store
            .call("rag_search", &json!({"guild_id":1,"query":"Bicycles"}))
            .await
            .unwrap();
        assert!(
            requests.try_recv().is_err(),
            "offline provider should be backed off"
        );
        store.remove(1, "guide.txt".into()).await.unwrap();
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
    }
}
