//! OpenAI Responses web search for the chat endpoint that is answering this turn.

use crate::endpoints::Attempt;
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const SECOND_SEARCH_GRACE: Duration = Duration::from_secs(5);
const TIMED_OUT: &str = "Web search timed out.";
const MAX_QUERY_CHARS: usize = 200;
const MAX_SUMMARY_CHARS: usize = 800;
const MAX_TITLE_CHARS: usize = 200;
const MAX_RESULTS: usize = 5;

pub fn parse_timeout(seconds: Option<&str>) -> Result<Duration, String> {
    let Some(seconds) = seconds else {
        return Ok(DEFAULT_TIMEOUT);
    };
    seconds
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|seconds| (1..=300).contains(seconds))
        .map(Duration::from_secs)
        .ok_or_else(|| "WEB_SEARCH_TIMEOUT_SECONDS must be a whole number from 1 to 300.".into())
}

pub fn parse_query(arguments: &Value) -> Result<String, String> {
    let object = arguments
        .as_object()
        .ok_or("Web search tool arguments must be an object")?;
    if object.keys().any(|key| key != "query") {
        return Err("Unknown web search tool argument".into());
    }
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .ok_or("Missing query")?;
    let query = query.trim();
    if query.chars().count() < 2
        || query.chars().count() > MAX_QUERY_CHARS
        || query.chars().any(char::is_control)
    {
        return Err("Provide a search query of 2 through 200 characters.".into());
    }
    Ok(query.to_owned())
}

pub fn responses_url(chat_url: &str) -> Result<String, String> {
    let trimmed = chat_url.trim().trim_end_matches('/');
    let Some(base) = trimmed.strip_suffix("/chat/completions") else {
        return Err("Web search is not available on this endpoint.".into());
    };
    if base.is_empty() {
        return Err("Web search is not available on this endpoint.".into());
    }
    Ok(format!("{base}/responses"))
}

pub fn request_body(model: &str, query: &str) -> Value {
    json!({
        "model": model,
        "tools": [{ "type": "web_search", "search_context_size": "low" }],
        "tool_choice": "required",
        "include": ["web_search_call.action.sources"],
        "input": query
    })
}

pub async fn fetch(
    client: &Client,
    attempt: &Attempt,
    query: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let url = responses_url(&attempt.url)?;
    let body = request_body(&attempt.model, query);
    let pending = async {
        let response = client
            .post(&url)
            .bearer_auth(&attempt.api_key)
            .timeout(timeout)
            .json(&body)
            .send()
            .await
            .map_err(request_error)?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err("Web search is not available on this endpoint.".into());
        }
        if !status.is_success() {
            return Err(crate::endpoint_status_error(status));
        }
        let payload = response.json::<Value>().await.map_err(request_error)?;
        parse_response(&payload, query)
    };
    tokio::time::timeout(timeout, pending)
        .await
        .unwrap_or_else(|_| Err(TIMED_OUT.into()))
}

fn request_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        TIMED_OUT.into()
    } else if error.is_decode() {
        "Web search returned invalid data".into()
    } else {
        "Could not reach web search on this endpoint.".into()
    }
}

pub async fn fetch_pair(
    client: &Client,
    attempt: &Attempt,
    queries: &[String; 2],
    timeout: Duration,
) -> [Result<Value, String>; 2] {
    let [left, right] = queries
        .each_ref()
        .map(|query| fetch(client, attempt, query, timeout));
    tokio::pin!(left, right);
    let (first, pending, left_first) = tokio::select! {
        result = &mut left => (result, right, true),
        result = &mut right => (result, left, false),
    };
    // Keep the original deadline on the in-flight request, even during the grace period.
    let second = if first.is_ok() {
        tokio::time::timeout(SECOND_SEARCH_GRACE, pending)
            .await
            .unwrap_or_else(|_| Err(TIMED_OUT.into()))
    } else {
        pending.await
    };
    if left_first {
        [first, second]
    } else {
        [second, first]
    }
}

pub fn parse_response(payload: &Value, query: &str) -> Result<Value, String> {
    let mut summary = String::new();
    let mut results = Vec::new();
    if let Some(output) = payload.get("output").and_then(Value::as_array) {
        for message in output.iter().filter(|item| item["type"] == "message") {
            collect_message(message, &mut summary, &mut results);
        }
        for call in output
            .iter()
            .filter(|item| item["type"] == "web_search_call")
        {
            collect_sources(call.get("action"), &mut results);
        }
    }
    if results.is_empty() {
        return Err("Web search returned no sources.".into());
    }
    Ok(json!({
        "query": query,
        "source": "OpenAI web search",
        "summary": clip(summary.trim(), MAX_SUMMARY_CHARS),
        "results": results
    }))
}

pub fn cited_sources(result: &Value) -> Vec<(String, String)> {
    result["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(source_link)
        .collect()
}

pub(super) fn source_link(item: &Value) -> Option<(String, String)> {
    let url = item["source_url"].as_str()?;
    let title = item["title"].as_str().unwrap_or(url);
    Some((title.to_owned(), url.to_owned()))
}

fn collect_sources(action: Option<&Value>, results: &mut Vec<Value>) {
    let Some(sources) = action
        .and_then(|action| action.get("sources"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for source in sources {
        collect_source_item(results, source);
    }
}

fn collect_source_item(results: &mut Vec<Value>, item: &Value) {
    if let Some(url) = item.as_str() {
        add_result(results, url, None, false);
        return;
    }
    let Some(url) = item.get("url").and_then(Value::as_str) else {
        return;
    };
    add_result(
        results,
        url,
        item.get("title").and_then(Value::as_str),
        false,
    );
}

fn collect_message(item: &Value, summary: &mut String, results: &mut Vec<Value>) {
    let Some(content) = item.get("content").and_then(Value::as_array) else {
        return;
    };
    for part in content {
        if part.get("type").and_then(Value::as_str) == Some("output_text") {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                push_text(summary, text);
            }
        }
        collect_annotations(part.get("annotations"), results);
    }
}

fn collect_annotations(annotations: Option<&Value>, results: &mut Vec<Value>) {
    let Some(annotations) = annotations.and_then(Value::as_array) else {
        return;
    };
    for annotation in annotations {
        if annotation.get("type").and_then(Value::as_str) != Some("url_citation") {
            continue;
        }
        let Some(url) = annotation.get("url").and_then(Value::as_str) else {
            continue;
        };
        add_result(
            results,
            url,
            annotation.get("title").and_then(Value::as_str),
            true,
        );
    }
}

fn push_text(summary: &mut String, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if !summary.is_empty() {
        summary.push(' ');
    }
    summary.push_str(text);
}

fn add_result(results: &mut Vec<Value>, url: &str, title: Option<&str>, cited: bool) {
    if results.len() >= MAX_RESULTS {
        return;
    }
    let Some(url) = https_url(url) else {
        return;
    };
    if results
        .iter()
        .any(|item| item.get("source_url").and_then(Value::as_str) == Some(url.as_str()))
    {
        return;
    }
    let title = title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(url.as_str());
    results.push(json!({
        "title": clip(title, MAX_TITLE_CHARS),
        "source_url": url,
        "cited": cited
    }));
}

pub(super) fn https_url(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    Some(url.to_string())
}

fn clip(text: &str, max_chars: usize) -> String {
    text.trim().chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_timeout_defaults_to_a_minute_and_accepts_bounded_seconds() {
        assert_eq!(parse_timeout(None).unwrap(), Duration::from_secs(60));
        for (raw, seconds) in [("1", 1), (" 90 ", 90), ("300", 300)] {
            assert_eq!(
                parse_timeout(Some(raw)).unwrap(),
                Duration::from_secs(seconds)
            );
        }
        for raw in ["", "0", "-1", "1.5", "301", "long"] {
            assert!(parse_timeout(Some(raw)).is_err(), "{raw}");
        }
    }

    #[tokio::test]
    async fn a_response_that_stalls_after_the_headers_is_a_timeout() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let attempt = crate::endpoints::set_for_test(&base, "demo")
            .pinned_attempt("local/demo")
            .unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let lookup = fetch(&client, &attempt, "news", Duration::from_millis(200));
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            crate::tests::read_http_request(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{")
                .await
                .unwrap();
            std::future::pending::<()>().await;
        };
        tokio::select! {
            result = lookup => assert_eq!(result.unwrap_err(), "Web search timed out."),
            _ = serve => unreachable!(),
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("ignored search timeout"),
        }
    }

    #[test]
    fn query_accepts_trimmed_text_and_rejects_bad_arguments() {
        assert_eq!(
            parse_query(&json!({"query": "  mars news  "})).unwrap(),
            "mars news"
        );
        assert_eq!(
            parse_query(&json!({"query": "é".repeat(200)}))
                .unwrap()
                .chars()
                .count(),
            200
        );
        assert!(parse_query(&json!({"query": "  a  "})).is_err());
        assert!(parse_query(&json!({"query": "a".repeat(201)})).is_err());
        assert!(parse_query(&json!({"query": "ab\u{1}cd"})).is_err());
        assert!(parse_query(&json!({"query": "mars", "extra": 1})).is_err());
        assert!(parse_query(&json!({})).is_err());
        assert!(parse_query(&json!({"query": 1})).is_err());
        assert!(parse_query(&json!("mars")).is_err());
        assert!(parse_query(&json!([])).is_err());
    }

    #[test]
    fn responses_url_replaces_only_the_completions_suffix() {
        assert_eq!(
            responses_url("https://host/v1/chat/completions").unwrap(),
            "https://host/v1/responses"
        );
        assert_eq!(
            responses_url("https://chat/completions.example/v1/chat/completions/").unwrap(),
            "https://chat/completions.example/v1/responses"
        );
        assert!(responses_url("https://host/v1").is_err());
        assert!(responses_url("https://host/v1/chat/completions/extra").is_err());
    }

    #[test]
    fn request_body_asks_the_endpoint_to_search() {
        let body = request_body("gpt-6-astra", "mars news");
        assert_eq!(body["model"], "gpt-6-astra");
        assert_eq!(body["input"], "mars news");
        assert_eq!(body["tool_choice"], "required");
        assert_eq!(body["tools"][0]["type"], "web_search");
        assert_eq!(body["tools"][0]["search_context_size"], "low");
        assert_eq!(body["include"][0], "web_search_call.action.sources");
    }

    #[test]
    fn response_prioritizes_citations_before_capping_https_links() {
        let payload = json!({"output": [
            {"type": "web_search_call", "action": {"type": "search", "sources": [
                {"url": "https://example.com/a", "title": " Alpha "},
                {"url": "http://example.com/plain", "title": "Dropped"},
                {"url": "https://example.com/a", "title": "Dup"},
                "https://example.com/b",
                {"url": "https://user:secret@example.com/hidden", "title": "Hidden"},
                {"url": "https://example.com/c", "title": "C"},
                {"url": "https://example.com/d", "title": "D"},
                {"url": "https://example.com/e", "title": "E"},
                {"url": "https://example.com/f", "title": "F"}
            ]}},
            {"type": "message", "content": [{
                "type": "output_text",
                "text": "  Mars looks red.  ",
                "annotations": [
                    {"type": "url_citation", "url": "http://example.com/invalid", "title": "Invalid"},
                    {"type": "url_citation", "url": "https://example.com/b", "title": "B"},
                    {"type": "url_citation", "url": "https://nasa.example/why", "title": "NASA"}
                ]
            }]}
        ]});
        let result = parse_response(&payload, "mars").unwrap();
        assert_eq!(result["source"], "OpenAI web search");
        assert_eq!(result["summary"], "Mars looks red.");
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 5);
        assert_eq!(results[0]["title"], "B");
        assert_eq!(results[0]["source_url"], "https://example.com/b");
        assert_eq!(results[1]["title"], "NASA");
        assert_eq!(results[1]["source_url"], "https://nasa.example/why");
        assert_eq!(results[2]["title"], "Alpha");
        assert_eq!(results[4]["source_url"], "https://example.com/d");
        assert!(parse_response(&json!({"output": []}), "mars").is_err());
        assert!(parse_response(&json!({}), "mars").is_err());
        let long = "x".repeat(900);
        let clipped = parse_response(
            &json!({"output": [
                {"type": "message", "content": [{
                    "type": "output_text",
                    "text": long,
                    "annotations": [{"type": "url_citation", "url": "https://example.com/a", "title": "A"}]
                }]}
            ]}),
            "mars",
        )
        .unwrap();
        assert_eq!(clipped["summary"].as_str().unwrap().chars().count(), 800);
        let sources = cited_sources(&result);
        assert_eq!(sources[0].1, "https://example.com/b");
        assert_eq!(sources.len(), 5);
    }

    #[test]
    fn response_returns_consulted_pages_without_a_message() {
        let result = parse_response(
            &json!({"output": [{"type": "web_search_call", "action": {"sources": [
                "http://example.com/invalid", "https://example.com/page"
            ]}}]}),
            "mars",
        )
        .unwrap();
        assert_eq!(result["summary"], "");
        assert_eq!(
            cited_sources(&result),
            [(
                "https://example.com/page".into(),
                "https://example.com/page".into()
            )]
        );
    }
}
