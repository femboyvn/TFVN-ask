//! Research notes from two web searches on the chat endpoint.

use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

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
        "coverage": coverage(&findings),
        "possible_conflicts": possible_conflicts(&findings),
        "findings": findings
    });
    if errors.is_empty() {
        return Ok(result);
    }
    result["errors"] = json!(errors);
    Ok(result)
}

fn coverage(findings: &[Value]) -> Value {
    let mut hosts = HashSet::new();
    let mut cited_queries = 0;
    for finding in findings {
        let mut cited = false;
        for item in finding["results"].as_array().into_iter().flatten() {
            if item["cited"] != true {
                continue;
            }
            cited = true;
            if let Some(host) = item["source_url"]
                .as_str()
                .and_then(|url| reqwest::Url::parse(url).ok())
                .and_then(|url| url.host_str().map(str::to_owned))
            {
                hosts.insert(host.strip_prefix("www.").unwrap_or(&host).to_owned());
            }
        }
        cited_queries += usize::from(cited);
    }
    json!({"successful_queries": findings.len(),"cited_queries":cited_queries,"cited_hosts":hosts.len()})
}

fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

// Compare only like-for-like sentences with a single figure. Different numbers
// are a reason to check scope and dates, never a verdict on which source is right.
fn numeric_claims(summary: &str) -> Vec<(String, String, &str)> {
    static BREAK: OnceLock<Regex> = OnceLock::new();
    static FIGURE: OnceLock<Regex> = OnceLock::new();
    let boundary = BREAK.get_or_init(|| Regex::new(r"[.!?]\s+|[\n。！？]").unwrap());
    let figure = FIGURE.get_or_init(|| Regex::new(r"-?[0-9]+(?:[.,][0-9]+)*").unwrap());
    boundary
        .split(summary)
        .filter_map(|line| {
            let line = line.trim().trim_end_matches(['.', '!', '?']);
            if line.contains("://")
                || line.chars().count() > 200
                || !line.chars().any(char::is_alphabetic)
            {
                return None;
            }
            let mut numbers = figure.find_iter(line);
            let number = numbers.next()?;
            if numbers.next().is_some() {
                return None;
            }
            let pattern = normalized(&figure.replace(line, "#"));
            let raw = number.as_str();
            let value = if raw.contains('.') && !raw.contains(',') {
                raw.trim_end_matches('0').trim_end_matches('.')
            } else {
                raw
            }
            .to_owned();
            Some((pattern, value, line))
        })
        .collect()
}

fn possible_conflicts(findings: &[Value]) -> Vec<Value> {
    let [first, second] = findings else {
        return vec![];
    };
    let left = numeric_claims(first["summary"].as_str().unwrap_or_default());
    let right = numeric_claims(second["summary"].as_str().unwrap_or_default());
    left.iter()
        .filter_map(|(pattern, number, sentence)| {
            // Repeated wording can refer to separate groups in different orders.
            if left.iter().filter(|(key, _, _)| key == pattern).count() != 1 {
                return None;
            }
            let mut candidates = right.iter().filter(|(key, _, _)| key == pattern);
            let (_, other_number, other) = candidates.next()?;
            (candidates.next().is_none() && number != other_number)
                .then(|| json!({"first":sentence, "second":other}))
        })
        .take(3)
        .collect()
}

pub fn quality_note(result: &Value) -> Option<&'static str> {
    let coverage = &result["coverage"];
    if coverage["successful_queries"] == 1 {
        Some("Only one of two searches returned usable sources. Cross-checking was limited.")
    } else if result["possible_conflicts"]
        .as_array()
        .is_some_and(|items| !items.is_empty())
    {
        Some("The search summaries give different figures. Check their dates and definitions before comparing them.")
    } else if coverage["cited_queries"] == 0 {
        Some("The searches listed pages they consulted without citing specific claims.")
    } else if coverage["cited_queries"] == 1 {
        Some("Only one search provided direct citations.")
    } else if coverage["cited_hosts"] == 1 {
        Some("Both searches cite the same website.")
    } else {
        None
    }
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
    if normalized(&first) == normalized(&second) {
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
    let mut results = https_results(value.get("results"));
    // Prefer actual evidence over incidental pages visited during the same search.
    if results.iter().any(|item| item["cited"] == true) {
        results.retain(|item| item["cited"] == true);
    }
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
    fn equivalent_search_queries_do_not_count_as_two_checks() {
        let request =
            json!({"question":"What changed?", "queries":["Transit   News","  transit news "]});
        assert!(parse(&request).is_err());
    }

    #[test]
    fn research_flags_comparable_disagreements_and_keeps_relevant_citations() {
        let mut first = searched(
            "ridership",
            &["https://one.test/report", "https://one.test/unrelated"],
        );
        first["summary"] = json!("Annual ridership rose by 12.5%. The report covers 2026.");
        first["results"][0]["cited"] = json!(true);
        let mut second = searched("ridership audit", &["https://two.test/data"]);
        second["summary"] = json!("Annual ridership rose by 14%. The budget grew by 8%.");
        second["results"][0]["cited"] = json!(true);
        let merged = merge("Ridership growth?", [Ok(first), Ok(second)]).unwrap();
        assert_eq!(merged["coverage"]["cited_hosts"], 2);
        assert_eq!(merged["coverage"]["cited_queries"], 2);
        let conflicts = merged["possible_conflicts"].as_array().unwrap();
        assert_eq!(conflicts.len(), 1);
        assert!(conflicts[0]["first"].as_str().unwrap().contains("12.5%"));
        assert!(conflicts[0]["second"].as_str().unwrap().contains("14%"));
        let sources = cited_sources(&merged);
        assert_eq!(sources.len(), 2);
        assert!(!merged.to_string().contains("unrelated"));
    }

    #[test]
    fn research_reordered_figures_and_decimal_formatting_are_not_a_disagreement() {
        let mut first = searched("first", &["https://example.org/a"]);
        first["summary"] = json!("Capacity is 30. Capacity is 40.");
        let mut second = searched("second", &["https://example.org/b"]);
        second["summary"] = json!("Capacity is 40.0. Capacity is 30.");
        let merged = merge("Capacity?", [Ok(first), Ok(second)]).unwrap();
        assert_eq!(merged["possible_conflicts"], json!([]));
        assert!(quality_note(&merged).unwrap().contains("consulted"));
    }

    #[test]
    fn research_distinguishes_shared_hosts_from_independent_evidence() {
        let mut a = searched("transit", &["https://www.example.org/one"]);
        let mut b = searched("growth", &["https://example.org/two"]);
        a["results"][0]["cited"] = json!(true);
        b["results"][0]["cited"] = json!(true);
        a["summary"] = json!("Passengers increased by 12%.");
        b["summary"] = json!("Fares increased by 18%.");
        let merged = merge("Changes?", [Ok(a), Ok(b)]).unwrap();
        assert_eq!(merged["possible_conflicts"], json!([]));
        assert_eq!(merged["coverage"]["cited_hosts"], 1);
        let limited = merge(
            "Changes?",
            [
                Ok(searched("traffic", &["https://example.org/stats"])),
                Err("Timed out.".into()),
            ],
        )
        .unwrap();
        assert_eq!(limited["coverage"]["successful_queries"], 1);
        assert_eq!(limited["coverage"]["cited_queries"], 0);
        assert_eq!(limited["coverage"]["cited_hosts"], 0);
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
