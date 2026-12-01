//! Research notes from two web searches on the chat endpoint.

use serde_json::{json, Value};
use std::collections::HashSet;

const MAX_QUESTION_CHARS: usize = 300;
const MAX_CITED: usize = 8;

pub struct Request {
    pub question: String,
    pub queries: [String; 2],
}

pub fn parse(arguments: &Value) -> Result<Request, String> {
    let object = arguments
        .as_object()
        .ok_or("Research tool arguments must be an object")?;
    if object
        .keys()
        .any(|key| key != "question" && key != "queries")
    {
        return Err("Unknown research tool argument".into());
    }
    Ok(Request {
        question: parse_question(arguments)?,
        queries: two_queries(arguments)?,
    })
}

pub fn merge(question: &str, outcomes: [Result<Value, String>; 2]) -> Result<Value, String> {
    let (findings, errors) = split_outcomes(outcomes);
    if findings.is_empty() {
        return Err(errors
            .into_iter()
            .next()
            .unwrap_or_else(|| "Web search returned no sources.".into()));
    }
    let mut result = json!({
        "question": question,
        "source": "OpenAI web search",
        "findings": findings
    });
    if errors.is_empty() {
        return Ok(result);
    }
    result["errors"] = json!(errors);
    Ok(result)
}

pub fn cited_sources(result: &Value) -> Vec<(String, String)> {
    let mut items: Vec<_> = result["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|finding| finding["results"].as_array())
        .flatten()
        .collect();
    items.sort_by_key(|item| item["cited"] != true);
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter_map(crate::web_search::source_link)
        .filter(|(_, url)| seen.insert(url.clone()))
        .take(MAX_CITED)
        .collect()
}

fn parse_question(arguments: &Value) -> Result<String, String> {
    let question = arguments
        .get("question")
        .and_then(Value::as_str)
        .ok_or("Missing question")?;
    let question = question.trim();
    if question.chars().count() < 2
        || question.chars().count() > MAX_QUESTION_CHARS
        || question.chars().any(char::is_control)
    {
        return Err("Provide a research question of 2 through 300 characters.".into());
    }
    Ok(question.to_owned())
}

fn two_queries(arguments: &Value) -> Result<[String; 2], String> {
    let queries = arguments
        .get("queries")
        .and_then(Value::as_array)
        .ok_or("Missing queries")?;
    if queries.len() != 2 {
        return Err("Provide exactly two search queries.".into());
    }
    let first = one_query(&queries[0])?;
    let second = one_query(&queries[1])?;
    if first == second {
        return Err("Provide two different search queries.".into());
    }
    Ok([first, second])
}

fn one_query(value: &Value) -> Result<String, String> {
    let query = value.as_str().ok_or("Each search query must be text")?;
    crate::web_search::parse_query(&json!({ "query": query }))
}

fn split_outcomes(outcomes: [Result<Value, String>; 2]) -> (Vec<Value>, Vec<String>) {
    let mut findings = Vec::new();
    let mut errors = Vec::new();
    for outcome in outcomes {
        match outcome.and_then(|value| finding_from_search(&value)) {
            Ok(finding) => findings.push(finding),
            Err(error) => errors.push(error),
        }
    }
    (findings, errors)
}

fn finding_from_search(value: &Value) -> Result<Value, String> {
    let results = https_results(value.get("results"));
    if results.is_empty() {
        return Err("Web search returned no sources.".into());
    }
    Ok(json!({
        "query": value.get("query").and_then(Value::as_str).unwrap_or("").trim(),
        "summary": value.get("summary").and_then(Value::as_str).unwrap_or("").trim(),
        "results": results
    }))
}

fn https_results(results: Option<&Value>) -> Vec<Value> {
    results
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(https_result).collect())
        .unwrap_or_default()
}

fn https_result(item: &Value) -> Option<Value> {
    let url = crate::web_search::https_url(item["source_url"].as_str()?)?;
    let title = item["title"].as_str().unwrap_or(&url);
    Some(json!({ "title": title, "source_url": url, "cited": item["cited"] == true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn searched(query: &str, urls: &[&str]) -> Value {
        json!({
            "query": query,
            "summary": format!("Notes about {query}"),
            "results": urls
                .iter()
                .map(|url| json!({"title": *url, "source_url": *url}))
                .collect::<Vec<_>>()
        })
    }

    #[test]
    fn parse_accepts_two_trimmed_queries() {
        let question = "é".repeat(300);
        let first = "a".repeat(200);
        let second = format!("b{}", "c".repeat(199));
        let parsed = parse(&json!({
            "question": format!("  {question}  "),
            "queries": [format!("  {first}  "), second]
        }))
        .unwrap();
        assert_eq!(parsed.question, question);
        assert_eq!(parsed.queries[0], first);
        assert_eq!(parsed.queries[1].chars().count(), 200);
    }

    #[test]
    fn parse_rejects_bad_arguments() {
        let queries = ["mars color", "mars atmosphere"];
        assert_eq!(
            parse(&json!({"question": "  Why is Mars red?  ", "queries": ["  mars color ", "mars air "]})).unwrap().queries,
            ["mars color", "mars air"]
        );
        assert!(parse(&json!("research")).is_err());
        assert!(parse(&json!([])).is_err());
        assert!(
            parse(&json!({"question": "Why is Mars red?", "queries": queries, "extra": 1}))
                .is_err()
        );
        assert!(parse(&json!({"queries": queries})).is_err());
        assert!(parse(&json!({"question": 1, "queries": queries})).is_err());
        assert!(parse(&json!({"question": " a ", "queries": queries})).is_err());
        assert!(parse(&json!({"question": "a".repeat(301), "queries": queries})).is_err());
        assert!(parse(&json!({"question": "ab\u{1}cd", "queries": queries})).is_err());
        assert!(parse(&json!({"question": "Why is Mars red?", "queries": "mars"})).is_err());
        assert!(
            parse(&json!({"question": "Why is Mars red?", "queries": ["mars color"]})).is_err()
        );
        assert!(parse(&json!({"question": "Why is Mars red?", "queries": ["mars color", "mars air", "mars water"]})).is_err());
        assert!(
            parse(&json!({"question": "Why is Mars red?", "queries": ["mars color", 2]})).is_err()
        );
        assert!(
            parse(&json!({"question": "Why is Mars red?", "queries": ["a", "mars air"]})).is_err()
        );
        assert!(parse(
            &json!({"question": "Why is Mars red?", "queries": ["a".repeat(201), "mars air"]})
        )
        .is_err());
        assert!(parse(
            &json!({"question": "Why is Mars red?", "queries": ["ab\u{1}cd", "mars air"]})
        )
        .is_err());
        assert!(parse(
            &json!({"question": "Why is Mars red?", "queries": ["  mars color  ", "mars color"]})
        )
        .is_err());
    }

    #[test]
    fn merge_keeps_per_query_results_and_caps_unique_links() {
        let first: Vec<_> = (0..5)
            .map(|index| format!("https://example.com/{index}"))
            .collect();
        let second = [
            "https://example.com/4",
            "https://example.com/5",
            "https://example.com/6",
            "https://example.com/7",
            "https://example.com/8",
        ];
        let first_refs: Vec<_> = first.iter().map(String::as_str).collect();
        let merged = merge(
            "Why is Mars red?",
            [
                Ok(searched("mars color", &first_refs)),
                Ok(searched("mars atmosphere", &second)),
            ],
        )
        .unwrap();
        assert!(merged.get("errors").is_none());
        assert_eq!(merged["question"], "Why is Mars red?");
        assert_eq!(merged["source"], "OpenAI web search");
        assert_eq!(
            merged["findings"][1]["results"].as_array().unwrap().len(),
            5
        );
        assert_eq!(
            merged["findings"][1]["results"][0]["source_url"],
            "https://example.com/4"
        );
        let cited = cited_sources(&merged);
        assert_eq!(cited.len(), 8);
        assert_eq!(cited[0].1, "https://example.com/0");
        assert_eq!(cited[7].1, "https://example.com/7");
        assert!(cited.iter().all(|(_, url)| url != "https://example.com/8"));
    }

    #[test]
    fn research_prioritizes_citations_from_both_searches_before_the_footer_limit() {
        let first = searched(
            "first",
            &[
                "https://example.com/a",
                "https://example.com/b",
                "https://example.com/c",
                "https://example.com/d",
                "https://example.com/shared",
            ],
        );
        let annotations: Vec<_> = ["shared", "one", "two", "three", "four"]
            .into_iter()
            .map(|path| json!({"type": "url_citation", "title": path, "url": format!("https://example.com/{path}")}))
            .collect();
        let second = crate::web_search::parse_response(
            &json!({"output": [{"type": "message", "content": [{
                "type": "output_text", "text": "Second finding", "annotations": annotations
            }]}]}),
            "second",
        );
        let merged = merge("both", [Ok(first), second]).unwrap();
        let sources = cited_sources(&merged);
        assert_eq!(sources.len(), 8);
        let titles: Vec<_> = sources.iter().map(|(title, _)| title.as_str()).collect();
        assert_eq!(&titles[..5], ["shared", "one", "two", "three", "four"]);
        assert_eq!(titles[7], "https://example.com/c");
    }

    #[test]
    fn merge_keeps_one_finding_when_the_other_search_fails() {
        let merged = merge(
            "Why is Mars red?",
            [
                Ok(searched("mars color", &["https://example.com/a"])),
                Err("Web search timed out.".into()),
            ],
        )
        .unwrap();
        assert_eq!(merged["findings"].as_array().unwrap().len(), 1);
        assert_eq!(merged["errors"][0], "Web search timed out.");
        let http_only = json!({
            "query": "mars air",
            "summary": "dropped",
            "results": [{"title": "Plain", "source_url": "http://example.com/plain"}]
        });
        let partial = merge(
            "Why is Mars red?",
            [
                Ok(http_only),
                Ok(searched("mars color", &["https://example.com/a"])),
            ],
        )
        .unwrap();
        assert_eq!(partial["errors"][0], "Web search returned no sources.");
        assert_eq!(partial["findings"][0]["query"], "mars color");
    }

    #[test]
    fn merge_returns_the_first_error_when_both_searches_fail() {
        assert_eq!(
            merge(
                "Why is Mars red?",
                [
                    Err("Web search timed out.".into()),
                    Err("Could not reach web search on this endpoint.".into()),
                ],
            )
            .unwrap_err(),
            "Web search timed out."
        );
        let empty = json!({"query": "mars", "summary": "", "results": []});
        assert_eq!(
            merge("Why is Mars red?", [Ok(empty.clone()), Ok(empty)]).unwrap_err(),
            "Web search returned no sources."
        );
    }
}
