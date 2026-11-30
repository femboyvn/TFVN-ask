//! Numbered formula images for a Discord reply.
//!
//! The reply text keeps a mention such as `[Formula 1]` or `[Công thức 1]`.
//! A fixed matplotlib script draws each formula. The TeX is data, never code.

use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const MAX_LINES: usize = 12;
const MAX_LINE_CHARS: usize = 300;
const MAX_PNG_BYTES: usize = 1_500_000;
const DRAW_TIMEOUT: Duration = Duration::from_secs(20);
const FORMULA_SCRIPT: &str = include_str!("formula.py");
const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
const DRAW_FAILED: &str = "Could not draw the formula.";

static DRAW_SEQ: AtomicU64 = AtomicU64::new(0);

struct Span {
    start: usize,
    end: usize,
    lines: Vec<String>,
}

pub struct FormulaPiece {
    pub filename: String,
    pub label: String,
    pub lines: Vec<String>,
    original: String,
}

/// Replace formulas with numbered mentions. `room` is how many images can still be attached.
pub fn rewrite(text: &str, room: usize) -> (String, Vec<FormulaPiece>) {
    let spans = find_formulas(text);
    let word = label_word(&prose_without(text, &spans));
    let mut rewritten = String::new();
    let mut pieces = Vec::new();
    let mut cursor = 0;
    for span in spans {
        rewritten.push_str(&text[cursor..span.start]);
        if pieces.len() < room {
            let number = pieces.len() + 1;
            let label = format!("{word} {number}");
            let mention = format!("[{label}]");
            pieces.push(FormulaPiece {
                filename: format!("formula-{number}.png"),
                label,
                lines: span.lines,
                original: text[span.start..span.end].to_owned(),
            });
            rewritten.push_str(&mention);
        } else {
            rewritten.push_str(&text[span.start..span.end]);
        }
        cursor = span.end;
    }
    rewritten.push_str(&text[cursor..]);
    (rewritten, pieces)
}

/// Draw the images for `rewrite`. A formula matplotlib rejects stays as TeX and takes no number.
pub async fn attach(text: &str, room: usize) -> (String, Vec<(String, Vec<u8>)>) {
    let (rewritten, pieces) = rewrite(text, room);
    if pieces.is_empty() {
        return (rewritten, Vec::new());
    }
    let mut drawn = Vec::new();
    let mut failed = Vec::new();
    for piece in &pieces {
        match draw_formula(&piece.lines, &piece.label).await {
            Ok(bytes) => drawn.push((piece.original.clone(), bytes)),
            Err(error) => {
                eprintln!("Formula image failed: {error}");
                failed.push(piece.original.clone());
            }
        }
    }
    if failed.is_empty() {
        let files = pieces
            .iter()
            .zip(drawn)
            .map(|(piece, (_, bytes))| (piece.filename.clone(), bytes))
            .collect();
        return (rewritten, files);
    }
    attach_without(text, room, &failed, &drawn)
}

fn attach_without(
    text: &str,
    room: usize,
    failed: &[String],
    drawn: &[(String, Vec<u8>)],
) -> (String, Vec<(String, Vec<u8>)>) {
    let (masked, tokens) = mask_originals(text, failed);
    let (rewritten, pieces) = rewrite(&masked, room);
    let mut files = Vec::new();
    for piece in pieces {
        let Some((_, bytes)) = drawn
            .iter()
            .find(|(original, _)| original == &piece.original)
        else {
            continue;
        };
        files.push((piece.filename, bytes.clone()));
    }
    (unmask(&rewritten, &tokens), files)
}

fn mask_originals(text: &str, failed: &[String]) -> (String, Vec<(String, String)>) {
    let mut masked = text.to_owned();
    let mut tokens = Vec::new();
    for (index, original) in failed.iter().enumerate() {
        let token = format!("\u{E000}{index}\u{E000}");
        if let Some(pos) = masked.find(original) {
            masked.replace_range(pos..pos + original.len(), &token);
            tokens.push((token, original.clone()));
        }
    }
    (masked, tokens)
}

fn unmask(text: &str, tokens: &[(String, String)]) -> String {
    let mut out = text.to_owned();
    for (token, original) in tokens {
        out = out.replace(token, original);
    }
    out
}

fn label_word(prose: &str) -> &'static str {
    if prose.chars().any(vietnamese_letter) {
        "Công thức"
    } else {
        "Formula"
    }
}

fn vietnamese_letter(ch: char) -> bool {
    matches!(
        ch,
        'đ' | 'Đ'
            | 'ă'
            | 'Ă'
            | 'ơ'
            | 'Ơ'
            | 'ư'
            | 'Ư'
            | 'ắ'
            | 'ằ'
            | 'ẳ'
            | 'ẵ'
            | 'ặ'
            | 'Ắ'
            | 'Ằ'
            | 'Ẳ'
            | 'Ẵ'
            | 'Ặ'
            | 'ớ'
            | 'ờ'
            | 'ở'
            | 'ỡ'
            | 'ợ'
            | 'Ớ'
            | 'Ờ'
            | 'Ở'
            | 'Ỡ'
            | 'Ợ'
            | 'ứ'
            | 'ừ'
            | 'ử'
            | 'ữ'
            | 'ự'
            | 'Ứ'
            | 'Ừ'
            | 'Ử'
            | 'Ữ'
            | 'Ự'
    )
}

fn prose_without(text: &str, spans: &[Span]) -> String {
    let mut prose = String::new();
    let mut cursor = 0;
    for span in spans {
        prose.push_str(&text[cursor..span.start]);
        cursor = span.end;
    }
    prose.push_str(&text[cursor..]);
    prose
}

fn find_formulas(text: &str) -> Vec<Span> {
    let protected = code_ranges(text);
    let mut spans = Vec::new();
    let mut index = 0;
    while index < text.len() {
        if let Some(end) = covering_code(&protected, index) {
            index = end;
            continue;
        }
        if let Some(span) = match_formula(text, index) {
            index = span.end;
            spans.push(span);
            continue;
        }
        index += utf8_len(text, index);
    }
    spans
}

fn code_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < text.len() {
        if let Some(end) = fenced_end(text, index) {
            ranges.push((index, end));
            index = end;
            continue;
        }
        if let Some(end) = inline_code_end(text, index) {
            ranges.push((index, end));
            index = end;
            continue;
        }
        index += utf8_len(text, index);
    }
    ranges
}

fn fenced_end(text: &str, index: usize) -> Option<usize> {
    let rest = text.get(index..)?;
    let fence = if rest.starts_with("```") {
        "```"
    } else if rest.starts_with("~~~") {
        "~~~"
    } else {
        return None;
    };
    let after = index + fence.len();
    Some(match text.get(after..).and_then(|tail| tail.find(fence)) {
        Some(close) => after + close + fence.len(),
        None => text.len(),
    })
}

fn inline_code_end(text: &str, index: usize) -> Option<usize> {
    let rest = text.get(index..)?;
    if !rest.starts_with('`') || rest.starts_with("``") {
        return None;
    }
    let close = rest[1..].find('`')?;
    if rest[1..1 + close].contains('\n') {
        return None;
    }
    Some(index + close + 2)
}

fn covering_code(ranges: &[(usize, usize)], index: usize) -> Option<usize> {
    ranges
        .iter()
        .find(|(start, end)| index >= *start && index < *end)
        .map(|(_, end)| *end)
}

fn match_formula(text: &str, index: usize) -> Option<Span> {
    if escaped(text, index) {
        return None;
    }
    match_double_dollar(text, index)
        .or_else(|| match_wrapped(text, index, "\\[", "\\]"))
        .or_else(|| match_wrapped(text, index, "\\(", "\\)"))
        .or_else(|| match_env(text, index))
        .or_else(|| match_single_dollar(text, index))
}

fn match_double_dollar(text: &str, index: usize) -> Option<Span> {
    let rest = text.get(index..)?;
    if !rest.starts_with("$$") {
        return None;
    }
    let close = rest[2..].find("$$")?;
    span_from(text, index, index + 2 + close + 2, &rest[2..2 + close])
}

fn match_wrapped(text: &str, index: usize, open: &str, close: &str) -> Option<Span> {
    let rest = text.get(index..)?;
    if !rest.starts_with(open) {
        return None;
    }
    let body_at = open.len();
    let end_rel = rest[body_at..].find(close)?;
    let body = &rest[body_at..body_at + end_rel];
    span_from(text, index, index + body_at + end_rel + close.len(), body)
}

fn match_single_dollar(text: &str, index: usize) -> Option<Span> {
    let rest = text.get(index..)?;
    if !rest.starts_with('$') || rest.starts_with("$$") {
        return None;
    }
    let close = rest[1..].find('$')?;
    let body = &rest[1..1 + close];
    if body.contains('\n') || is_price(body) {
        return None;
    }
    span_from(text, index, index + close + 2, body)
}

fn match_env(text: &str, index: usize) -> Option<Span> {
    let rest = text.get(index..)?;
    if !rest.starts_with("\\begin{") {
        return None;
    }
    let name_at = 7;
    let name_end = rest[name_at..].find('}')?;
    let name = &rest[name_at..name_at + name_end];
    if !known_env(name) {
        return None;
    }
    let body_at = index + name_at + name_end + 1;
    let end = matching_end(text, name, body_at)?;
    span_from(
        text,
        index,
        end,
        &text[body_at..end - format!("\\end{{{name}}}").len()],
    )
}

fn matching_end(text: &str, name: &str, from: usize) -> Option<usize> {
    let begin = format!("\\begin{{{name}}}");
    let end = format!("\\end{{{name}}}");
    let mut depth = 1usize;
    let mut index = from;
    while index < text.len() {
        let next_begin = text[index..].find(&begin).map(|rel| index + rel);
        let next_end = text[index..].find(&end).map(|rel| index + rel)?;
        if let Some(start) = next_begin.filter(|start| *start < next_end) {
            depth += 1;
            index = start + begin.len();
            continue;
        }
        depth -= 1;
        if depth == 0 {
            return Some(next_end + end.len());
        }
        index = next_end + end.len();
    }
    None
}

fn span_from(text: &str, start: usize, end: usize, body: &str) -> Option<Span> {
    let lines = math_lines(body);
    if lines.is_empty() || end > text.len() {
        return None;
    }
    Some(Span { start, end, lines })
}

fn math_lines(body: &str) -> Vec<String> {
    let stripped = strip_envs(&strip_braced(&strip_braced(body, "\\label"), "\\tag"));
    let mut lines = Vec::new();
    for piece in stripped.split("\\\\") {
        for row in piece.split(['\n', '\r']) {
            push_math_line(&mut lines, row);
        }
    }
    if lines.is_empty() || lines.len() > MAX_LINES {
        return Vec::new();
    }
    if lines
        .iter()
        .any(|line| line.chars().count() > MAX_LINE_CHARS)
    {
        return Vec::new();
    }
    lines
}

fn push_math_line(lines: &mut Vec<String>, row: &str) {
    let cleaned = adapt_mathtext(&row.replace(['&', '$'], ""));
    if !cleaned.is_empty() {
        lines.push(cleaned);
    }
}

/// Matplotlib mathtext rejects several commands models emit.
/// Rename or drop those so the formula can be drawn.
fn adapt_mathtext(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(pos) = rest.find('\\') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let name_len: usize = after
            .chars()
            .take_while(|ch| ch.is_ascii_alphabetic())
            .map(char::len_utf8)
            .sum();
        if name_len == 0 {
            out.push('\\');
            rest = after;
            continue;
        }
        let name = &after[..name_len];
        if let Some(alias) = command_alias(name) {
            out.push('\\');
            out.push_str(alias);
        } else if !dropped_command(name) {
            out.push('\\');
            out.push_str(name);
        }
        rest = &after[name_len..];
    }
    out.push_str(rest);
    collapse_ws(&out)
}

fn command_alias(name: &str) -> Option<&'static str> {
    const ALIASES: &[(&str, &str)] = &[
        ("text", "mathrm"),
        ("mbox", "mathrm"),
        ("hbox", "mathrm"),
        ("textrm", "mathrm"),
        ("textnormal", "mathrm"),
        ("textsf", "mathrm"),
        ("textbf", "mathbf"),
        ("boldsymbol", "mathbf"),
        ("bm", "mathbf"),
        ("pmb", "mathbf"),
        ("textit", "mathit"),
        ("emph", "mathit"),
        ("texttt", "mathtt"),
        ("tfrac", "frac"),
        ("cfrac", "frac"),
        ("lvert", "vert"),
        ("rvert", "vert"),
        ("lVert", "Vert"),
        ("rVert", "Vert"),
        ("le", "leq"),
        ("ge", "geq"),
        ("implies", "Rightarrow"),
        ("iff", "Leftrightarrow"),
    ];
    ALIASES
        .iter()
        .find(|(from, _)| *from == name)
        .map(|(_, to)| *to)
}

fn dropped_command(name: &str) -> bool {
    matches!(
        name,
        "displaystyle"
            | "textstyle"
            | "scriptstyle"
            | "scriptscriptstyle"
            | "limits"
            | "nolimits"
            | "notag"
            | "nonumber"
            | "allowbreak"
            | "nobreak"
            | "middle"
            | "bigl"
            | "bigr"
            | "Bigl"
            | "Bigr"
            | "biggl"
            | "biggr"
            | "Biggl"
            | "Biggr"
            | "big"
            | "Big"
            | "bigg"
            | "Bigg"
    )
}

fn collapse_ws(text: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(ch);
    }
    out
}

fn strip_envs(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(pos) = earliest_env_token(rest) {
        out.push_str(&rest[..pos]);
        rest = skip_env_token(&rest[pos..]);
    }
    out.push_str(rest);
    out
}

fn earliest_env_token(text: &str) -> Option<usize> {
    let begin = text.find("\\begin{");
    let end = text.find("\\end{");
    match (begin, end) {
        (Some(begin), Some(end)) => Some(begin.min(end)),
        (Some(begin), None) => Some(begin),
        (None, Some(end)) => Some(end),
        (None, None) => None,
    }
}

fn skip_env_token(text: &str) -> &str {
    let Some(start) = text.find('{') else {
        return text;
    };
    let Some(end) = text[start..].find('}') else {
        return "";
    };
    &text[start + end + 1..]
}

fn strip_braced(text: &str, command: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(pos) = rest.find(command) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + command.len()..];
        rest = match braced_end(after) {
            Some(end) => &after[end..],
            None => after,
        };
    }
    out.push_str(rest);
    out
}

fn braced_end(text: &str) -> Option<usize> {
    let trimmed = text.trim_start();
    let skipped = text.len() - trimmed.len();
    if !trimmed.starts_with('{') {
        return Some(skipped);
    }
    let mut depth = 0usize;
    for (offset, ch) in trimmed.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(skipped + offset + ch.len_utf8());
                }
            }
            _ => {}
        }
    }
    None
}

fn known_env(name: &str) -> bool {
    matches!(
        name,
        "array"
            | "darray"
            | "matrix"
            | "pmatrix"
            | "bmatrix"
            | "Bmatrix"
            | "vmatrix"
            | "Vmatrix"
            | "matrix*"
            | "pmatrix*"
            | "bmatrix*"
            | "Bmatrix*"
            | "vmatrix*"
            | "Vmatrix*"
            | "smallmatrix"
            | "subarray"
            | "cases"
            | "dcases"
            | "rcases"
            | "drcases"
            | "align"
            | "align*"
            | "aligned"
            | "split"
            | "gathered"
            | "gather"
            | "gather*"
            | "alignat"
            | "alignat*"
            | "alignedat"
            | "equation"
            | "equation*"
            | "CD"
            | "eqnarray"
            | "eqnarray*"
            | "multline"
            | "multline*"
            | "flalign"
            | "flalign*"
            | "displaymath"
            | "math"
    )
}

fn is_price(body: &str) -> bool {
    let body = body.trim();
    !body.is_empty()
        && body.chars().any(|ch| ch.is_ascii_digit())
        && body
            .chars()
            .all(|ch| ch.is_ascii_digit() || ch == '.' || ch == ',')
}

fn escaped(text: &str, index: usize) -> bool {
    let mut count = 0usize;
    let mut cursor = index;
    while cursor > 0 && text[..cursor].ends_with('\\') {
        count += 1;
        cursor -= 1;
    }
    count % 2 == 1
}

fn utf8_len(text: &str, index: usize) -> usize {
    text.get(index..)
        .and_then(|rest| rest.chars().next())
        .map(char::len_utf8)
        .unwrap_or(1)
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn draw_formula(lines: &[String], label: &str) -> Result<Vec<u8>, String> {
    let payload = json!({ "lines": lines, "label": label }).to_string();
    let config_dir = TempDir(std::env::temp_dir().join(format!(
        "knowsphere-formula-{}-{}",
        std::process::id(),
        DRAW_SEQ.fetch_add(1, Ordering::Relaxed)
    )));
    std::fs::create_dir_all(&config_dir.0).map_err(|_| DRAW_FAILED.to_owned())?;
    match tokio::time::timeout(DRAW_TIMEOUT, run_renderer(&payload, &config_dir.0)).await {
        Ok(result) => result,
        Err(_) => Err(DRAW_FAILED.into()),
    }
}

async fn run_renderer(payload: &str, config_dir: &Path) -> Result<Vec<u8>, String> {
    let mut child = Command::new("python3")
        .arg("-c")
        .arg(FORMULA_SCRIPT)
        .env("MPLBACKEND", "Agg")
        .env("MPLCONFIGDIR", config_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| DRAW_FAILED.to_owned())?;
    let mut stdin = child.stdin.take().ok_or_else(|| DRAW_FAILED.to_owned())?;
    let mut stdout = child.stdout.take().ok_or_else(|| DRAW_FAILED.to_owned())?;
    let mut stderr = child.stderr.take().ok_or_else(|| DRAW_FAILED.to_owned())?;
    let payload = payload.to_owned();
    let write = async move {
        stdin.write_all(payload.as_bytes()).await?;
        stdin.shutdown().await?;
        Ok::<(), std::io::Error>(())
    };
    let read_out = read_capped(&mut stdout, MAX_PNG_BYTES);
    let read_err = async {
        let CappedRead { bytes, .. } = read_capped(&mut stderr, 8 * 1024).await;
        bytes
    };
    let (written, output, errors) = tokio::join!(write, read_out, read_err);
    let status = child.wait().await.map_err(|_| DRAW_FAILED.to_owned())?;
    if written.is_err() || !status.success() || output.overflow {
        let note = first_note(&errors);
        if !note.is_empty() {
            eprintln!("Formula renderer failed: {note}");
        }
        return Err(DRAW_FAILED.into());
    }
    if output.bytes.len() > MAX_PNG_BYTES || !output.bytes.starts_with(PNG_MAGIC) {
        return Err(DRAW_FAILED.into());
    }
    Ok(output.bytes)
}

struct CappedRead {
    bytes: Vec<u8>,
    overflow: bool,
}

async fn read_capped(reader: &mut (impl AsyncRead + Unpin), limit: usize) -> CappedRead {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut overflow = false;
    while let Ok(count) = reader.read(&mut chunk).await {
        if count == 0 {
            break;
        }
        if bytes.len() >= limit {
            overflow = true;
            continue;
        }
        let room = limit - bytes.len();
        if count > room {
            bytes.extend_from_slice(&chunk[..room]);
            overflow = true;
        } else {
            bytes.extend_from_slice(&chunk[..count]);
        }
    }
    CappedRead { bytes, overflow }
}

fn first_note(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    text.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .chars()
        .take(180)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::rewrite;

    #[test]
    fn inline_tex_becomes_a_numbered_mention() {
        let (text, pieces) = rewrite("energy is $E = mc^2$", 4);
        assert_eq!(text, "energy is [Formula 1]");
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].label, "Formula 1");
        assert_eq!(pieces[0].filename, "formula-1.png");
        assert_eq!(pieces[0].lines, vec!["E = mc^2"]);
    }

    #[test]
    fn vietnamese_prose_uses_cong_thuc() {
        let (text, pieces) = rewrite("Năng lượng là $E = mc^2$.", 4);
        assert_eq!(text, "Năng lượng là [Công thức 1].");
        assert_eq!(pieces[0].label, "Công thức 1");
    }

    #[test]
    fn display_and_inline_are_numbered_in_order() {
        let (text, pieces) = rewrite("See \\[a = b\\] and \\(c\\).", 8);
        assert_eq!(text, "See [Formula 1] and [Formula 2].");
        assert_eq!(pieces[0].lines, vec!["a = b"]);
        assert_eq!(pieces[1].lines, vec!["c"]);
        assert_eq!(pieces[1].filename, "formula-2.png");
    }

    #[test]
    fn equation_and_align_become_lines() {
        let equation = rewrite("\\begin{equation}\nE = mc^2\n\\end{equation}", 2);
        assert_eq!(equation.0, "[Formula 1]");
        assert_eq!(equation.1[0].lines, vec!["E = mc^2"]);
        let align = rewrite("\\begin{align}\na &= b+c \\\\\nd &= e+f\n\\end{align}", 2);
        assert_eq!(align.0, "[Formula 1]");
        assert_eq!(align.1[0].lines, vec!["a = b+c", "d = e+f"]);
    }

    #[test]
    fn code_keeps_its_tex() {
        let fenced = "```\n$E = mc^2$\n```\nThen $E = mc^2$.";
        let (text, pieces) = rewrite(fenced, 4);
        assert_eq!(text, "```\n$E = mc^2$\n```\nThen [Formula 1].");
        assert_eq!(pieces.len(), 1);
        let (inline, pieces) = rewrite("Use `$E = mc^2$` then $E = mc^2$.", 4);
        assert_eq!(inline, "Use `$E = mc^2$` then [Formula 1].");
        assert_eq!(pieces.len(), 1);
    }

    #[test]
    fn a_price_stays_text() {
        let (text, pieces) = rewrite("It costs $12.50 today.", 4);
        assert_eq!(text, "It costs $12.50 today.");
        assert!(pieces.is_empty());
    }

    #[test]
    fn formulas_past_the_attachment_room_stay_tex() {
        let (text, pieces) = rewrite("\\[a = b\\] and \\[c = d\\]", 1);
        assert_eq!(text, "[Formula 1] and \\[c = d\\]");
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].lines, vec!["a = b"]);
    }

    #[test]
    fn text_and_dirac_bars_become_mathtext() {
        let (_, pieces) = rewrite(
            r"Amplitude $\lvert\psi\rangle$ gives $P_{\text{out}} = \lvert\alpha\rvert^2$.",
            4,
        );
        assert_eq!(pieces.len(), 2);
        assert_eq!(pieces[0].lines, vec![r"\vert\psi\rangle"]);
        assert_eq!(
            pieces[1].lines,
            vec![r"P_{\mathrm{out}} = \vert\alpha\vert^2"]
        );
    }

    #[test]
    fn sizing_and_short_relations_become_mathtext() {
        let (_, pieces) = rewrite(
            r"$\displaystyle \bigl(a\bigr) \le b \implies \sum\limits_i a_i$",
            2,
        );
        assert_eq!(pieces[0].lines, vec![r"(a) \leq b \Rightarrow \sum_i a_i"]);
    }

    #[test]
    fn a_newline_inside_display_math_is_its_own_line() {
        let (_, pieces) = rewrite("$$a = b\nc = d$$", 2);
        assert_eq!(pieces[0].lines, vec!["a = b", "c = d"]);
    }

    #[test]
    fn the_draw_script_does_not_execute_the_formula() {
        let script = include_str!("formula.py");
        assert!(script.contains("matplotlib.use(\"Agg\")"));
        assert!(script.contains("color=LABEL_COLOR"));
        assert!(script.contains("LABEL_COLOR = \"#b00020\""));
        assert!(script.contains("sys.stderr.write"));
        assert!(!script.contains("eval("));
        assert!(!script.contains("exec("));
    }
}
