//! Private stdio client for Microsoft's MarkItDown MCP server.

use super::{McpRead, McpWrite, Transport, RPC_TIMEOUT};
use crate::{forum, rag};
use serde_json::{json, Value};
use std::env;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::time::timeout;

// The server may return the Markdown twice (text and structuredContent),
// with JSON escaping. Bound the wire response before allocating a full line.
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const UNAVAILABLE: &str = "MarkItDown MCP is unavailable. Ask the bot operator to check its installation or attach a Markdown file.";
const FAILED: &str =
    "I couldn't convert this PDF. Try an unlocked, text-based PDF or a Markdown file.";
const TOO_LARGE: &str = "The converted Markdown exceeds 256 KiB. Split the PDF into smaller files.";

pub(super) async fn convert(pdf: Vec<u8>) -> Result<String, String> {
    if pdf.len() as u64 > forum::MAX_PDF_BYTES {
        return Err("Attach a PDF up to 8 MiB.".into());
    }
    if !pdf.starts_with(b"%PDF-")
        || !pdf[pdf.len().saturating_sub(1024)..]
            .windows(5)
            .any(|s| s == b"%%EOF")
    {
        return Err(
            "This attachment doesn't look like a complete PDF. Please export it again.".into(),
        );
    }

    // Each import gets a short-lived process. Never forward bot credentials,
    // Discord URLs, filenames, or caller-selected paths to the converter.
    static SLOT: Semaphore = Semaphore::const_new(1);
    let _permit = SLOT
        .try_acquire()
        .map_err(|_| "A PDF is already being converted. Please try again shortly.")?;
    let program = env::var_os("RAG_MARKITDOWN_MCP")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "markitdown-mcp".into());
    let mut command = Command::new(program);
    command.env_clear();
    for name in ["PATH", "SYSTEMROOT", "TEMP", "TMP", "TMPDIR"] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut child = command
        .env("PYTHONUTF8", "1")
        .env("PYTHONSAFEPATH", "1")
        .env("MARKITDOWN_ENABLE_PLUGINS", "false")
        .env("OPENBLAS_NUM_THREADS", "1")
        .env("OMP_NUM_THREADS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            eprintln!("MarkItDown MCP failed to start: {}", error.kind());
            UNAVAILABLE
        })?;
    let stdin = child.stdin.take().ok_or(UNAVAILABLE)?;
    let stdout = child.stdout.take().ok_or(UNAVAILABLE)?;
    let result = timeout(
        RPC_TIMEOUT,
        convert_stdio(Box::new(stdin), Box::new(stdout), pdf),
    )
    .await;
    // Closing stdin ends the stdio session. Reap a stuck converter promptly.
    if result.is_err() || timeout(Duration::from_secs(1), child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
    result.map_err(|_| {
        eprintln!("MarkItDown MCP conversion timed out.");
        "PDF conversion timed out. Try a smaller PDF or a Markdown file."
    })?
}

async fn convert_stdio(stdin: McpWrite, stdout: McpRead, pdf: Vec<u8>) -> Result<String, String> {
    let mut transport = Transport {
        _child: None,
        stdin,
        stdout: BufReader::new(Box::new(stdout.take(MAX_RESPONSE_BYTES))),
        next_id: 0,
    };
    transport.initialize().await.map_err(|_| {
        eprintln!("MarkItDown MCP initialization failed. Check the installed versions.");
        UNAVAILABLE
    })?;
    let uri = tokio::task::spawn_blocking(move || forum::data_url("application/pdf", &pdf))
        .await
        .map_err(|_| FAILED)?;
    let response = transport
        .request(
            "tools/call",
            json!({
                "name":"convert_to_markdown", "arguments":{"uri":uri}
            }),
        )
        .await
        .map_err(|_| {
            eprintln!("MarkItDown MCP tool request failed.");
            FAILED
        })?;
    markdown(&response)
}

fn markdown(response: &Value) -> Result<String, String> {
    if response.get("isError").is_some_and(|flag| flag != false) {
        return Err(FAILED.into());
    }
    let [item] = response["content"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or(FAILED)?
    else {
        return Err(FAILED.into());
    };
    if item["type"] != "text" {
        return Err(FAILED.into());
    }
    let text = item["text"].as_str().ok_or(FAILED)?;
    if text.len() as u64 > rag::MAX_FILE_BYTES {
        return Err(TOO_LARGE.into());
    }
    // PDF text extraction separates pages with form feeds. Keep the break
    // without relaxing the document store's control-character validation.
    let text = text.replace('\u{c}', "\n\n");
    if text.trim().is_empty() {
        return Err(
            "This PDF has no readable text. Run OCR first or attach a Markdown file.".into(),
        );
    }
    if text.len() as u64 > rag::MAX_FILE_BYTES {
        return Err(TOO_LARGE.into());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn markitdown_receives_only_a_pdf_data_uri_and_preserves_page_breaks() {
        let pdf = b"%PDF-1.7\nexample\n%%EOF";
        let (local, remote) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(local);
        let server = async {
            let (read, mut write) = tokio::io::split(remote);
            let mut incoming = BufReader::new(read).lines();
            for method in ["initialize", "notifications/initialized", "tools/call"] {
                let line = incoming.next_line().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["jsonrpc"], "2.0");
                assert_eq!(request["method"], method);
                let result = match method {
                    "initialize" => {
                        json!({"protocolVersion":request["params"]["protocolVersion"],"capabilities":{"tools":{}}})
                    }
                    "notifications/initialized" => {
                        assert!(request.get("id").is_none());
                        continue;
                    }
                    _ => {
                        assert_eq!(
                            request["params"],
                            json!({
                                "name":"convert_to_markdown",
                                "arguments":{"uri":forum::data_url("application/pdf",pdf)}
                            })
                        );
                        json!({"isError":false,"content":[{"type":"text","text":"# Tổng quan\u{c}Kết quả."}]})
                    }
                };
                let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
                write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        };
        let (text, ()) = tokio::join!(
            convert_stdio(Box::new(write), Box::new(read), pdf.to_vec()),
            server
        );
        assert_eq!(text.unwrap(), "# Tổng quan\n\nKết quả.");
    }

    #[test]
    fn markitdown_rejects_blank_oversized_and_malformed_results_without_echoing_data() {
        for result in [
            json!({"isError":true,"content":[{"type":"text","text":"private diagnostic"}]}),
            json!({"content":[{"type":"image","text":"private diagnostic"}]}),
            json!({"content":[{"type":"text","text":" \n\u{c}\u{c} "}]}),
            json!({"content":[{"type":"text","text":"x".repeat(rag::MAX_FILE_BYTES as usize + 1)}]}),
            json!({"content":[{"type":"text","text":format!("{}\u{c}", "x".repeat(rag::MAX_FILE_BYTES as usize - 1))}]}),
            json!({"content":[]}),
            json!({}),
        ] {
            let error = markdown(&result).unwrap_err();
            assert!(!error.contains("private diagnostic"));
        }
    }

    #[tokio::test]
    async fn markitdown_rejects_mismatched_and_unbounded_replies() {
        let init = json!({
            "jsonrpc":"2.0", "id":1, "result":{"protocolVersion":crate::mcp::PROTOCOL_VERSION}
        });
        let wrong_id = json!({
            "jsonrpc":"2.0", "id":3,
            "result":{"content":[{"type":"text","text":"wrong document"}]}
        });
        let replies = format!("{init}\n{wrong_id}\n").into_bytes();
        let mismatch = convert_stdio(
            Box::new(tokio::io::sink()),
            Box::new(std::io::Cursor::new(replies)),
            vec![],
        )
        .await;
        assert_eq!(mismatch.unwrap_err(), FAILED);

        // Even a valid reply must be rejected if it exceeds the wire limit.
        let padded = tokio::io::repeat(b' ')
            .take(MAX_RESPONSE_BYTES)
            .chain(std::io::Cursor::new(format!("{init}\n").into_bytes()));
        let oversized = convert_stdio(Box::new(tokio::io::sink()), Box::new(padded), vec![]).await;
        assert_eq!(oversized.unwrap_err(), UNAVAILABLE);
    }
}
