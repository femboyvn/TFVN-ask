//! Bundle a /plan session into one Markdown attachment.

use crate::export;
use serde_json::{json, Map, Value};

const MAX_ROAST_CHARS: usize = 300;

pub struct RoastPreset {
    pub number: u8,
    pub label: &'static str,
    pub instruction: &'static str,
}

const PRESETS: &[RoastPreset] = &[
    RoastPreset {
        number: 1,
        label: "The goal",
        instruction: "The outcome they want.",
    },
    RoastPreset {
        number: 2,
        label: "The steps",
        instruction: "The actions to take.",
    },
    RoastPreset {
        number: 3,
        label: "Time and limits",
        instruction: "When it happens, and the limits they named.",
    },
    RoastPreset {
        number: 4,
        label: "Who is involved",
        instruction: "The people they named.",
    },
];

pub struct RoastMode {
    pub heading: String,
    pub note: String,
}

pub fn menu_options() -> Vec<(String, String)> {
    let mut options = PRESETS
        .iter()
        .map(|preset| {
            (
                format!("{}. {}", preset.number, preset.label),
                preset.number.to_string(),
            )
        })
        .collect::<Vec<_>>();
    options.push(("Custom".to_owned(), "custom".to_owned()));
    options
}

pub fn accepts_argument(key: &str) -> bool {
    matches!(key, "filename" | "intention" | "steps" | "roast")
}

pub const CUSTOM_CHOICE_LABEL: &str = "Custom — type your own";
const MAX_ASK_OPTIONS: usize = 8;
const MAX_QUESTION_CHARS: usize = 300;
const MAX_OPTION_CHARS: usize = 75;

/// A planning question whose choices the bot numbers, then ends with custom input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanAsk {
    pub question: String,
    pub options: Vec<String>,
}

pub fn ask(arguments: &Value) -> Result<Value, String> {
    let object = arguments
        .as_object()
        .ok_or("Plan ask arguments must be an object")?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "question" | "options"))
    {
        return Err("Unknown plan ask argument".into());
    }
    let question = ask_text(object.get("question"), "question", MAX_QUESTION_CHARS)?;
    let Some(options) = object.get("options") else {
        return Err("Missing plan options".into());
    };
    let Some(options) = options.as_array() else {
        return Err("Plan options must be a list".into());
    };
    if options.is_empty() || options.len() > MAX_ASK_OPTIONS {
        return Err(format!("Offer 1 to {MAX_ASK_OPTIONS} choices."));
    }
    let mut choices = Vec::with_capacity(options.len());
    for option in options {
        let text = ask_text(Some(option), "choice", MAX_OPTION_CHARS)?;
        if choices
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(&text))
        {
            return Err("Choices must be different.".into());
        }
        choices.push(text);
    }
    Ok(json!({
        "choices_attached": true,
        "question": question,
        "options": choices,
    }))
}

pub fn attached_ask(value: &Value) -> Option<PlanAsk> {
    if value.get("choices_attached").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let question = value.get("question").and_then(Value::as_str)?.to_owned();
    let options = value
        .get("options")
        .and_then(Value::as_array)?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    if options.is_empty() {
        return None;
    }
    Some(PlanAsk { question, options })
}

pub fn choice_lines(options: &[String]) -> Vec<String> {
    let mut lines = Vec::with_capacity(options.len() + 1);
    for (index, option) in options.iter().enumerate() {
        lines.push(format!("{}: {option}", index + 1));
    }
    lines.push(format!("{}: {CUSTOM_CHOICE_LABEL}", options.len() + 1));
    lines
}

pub fn choice_text(question: &str, options: &[String]) -> String {
    let mut parts = Vec::new();
    let question = question.trim();
    if !question.is_empty() {
        parts.push(question.to_owned());
    }
    parts.push(choice_lines(options).join("\n"));
    parts.join("\n\n")
}

fn ask_text(value: Option<&Value>, field: &str, max_chars: usize) -> Result<String, String> {
    let Some(value) = value else {
        return Err(format!("Missing plan {field}"));
    };
    let Some(text) = value.as_str() else {
        return Err(format!("Plan {field} must be text"));
    };
    let text = text.trim();
    if text.is_empty() || text.chars().count() > max_chars {
        return Err(format!("Plan {field} must be 1 to {max_chars} characters"));
    }
    if text.chars().any(|ch| ch.is_control()) {
        return Err(format!("Plan {field} cannot include control characters"));
    }
    Ok(text.to_owned())
}

/// The line stored on the plan message after a menu pick.
pub fn confirmation(choice: &str, custom: Option<&str>) -> Result<String, String> {
    if choice == "custom" {
        let wording = custom.unwrap_or("").trim();
        if wording.is_empty() {
            return Err("Custom needs the member's own wording.".into());
        }
        let mode = resolve_roast(&format!("custom — {wording}"))?;
        let shown = if mode.note.is_empty() {
            mode.heading
        } else {
            mode.note
        };
        return Ok(format!("custom — {shown}"));
    }
    Ok(resolve_roast(choice)?.heading)
}

/// Validate a plan request and bundle the stated intention and steps into one Markdown file.
pub fn build(arguments: &Value) -> Result<Value, String> {
    let object = arguments
        .as_object()
        .ok_or("Plan arguments must be an object")?;
    if object.keys().any(|key| !accepts_argument(key)) {
        return Err("Unknown plan argument".into());
    }
    let filename = match object.get("filename") {
        Some(Value::String(name)) => name.as_str(),
        Some(_) => return Err("Plan filename must be text".into()),
        None => return Err("Missing plan filename".into()),
    };
    let intention = required_text(object, "intention")?;
    let steps = required_text(object, "steps")?;
    let roast = match object.get("roast") {
        Some(Value::String(text)) => resolve_roast(text)?,
        Some(_) => return Err("Plan roast must be text".into()),
        None => return Err("Missing plan roast".into()),
    };
    let focus = if roast.note.is_empty() {
        roast.heading.clone()
    } else {
        format!("{}\n\n{}", roast.heading, roast.note)
    };
    let markdown = format!(
        "# Plan\n\n## Intention\n\n{intention}\n\n## Focus\n\n{focus}\n\n## Steps\n\n{steps}\n"
    );
    let mut file = export::build(&json!({
        "filename": filename,
        "parts": [{"kind": "markdown", "body": markdown}]
    }))?;
    if let Some(object) = file.as_object_mut() {
        object.insert("intention".into(), json!(intention));
        object.insert("roast".into(), json!(roast.heading));
    }
    Ok(file)
}

fn resolve_roast(raw: &str) -> Result<RoastMode, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(roast_choice_error());
    }
    if raw.chars().count() > MAX_ROAST_CHARS {
        return Err(format!(
            "Plan roast must be 1 through {MAX_ROAST_CHARS} characters"
        ));
    }
    if has_control(raw) {
        return Err("Plan roast cannot include control characters".into());
    }
    if let Some(preset) = preset_from_token(raw) {
        return Ok(RoastMode {
            heading: format!("{}. {}", preset.number, preset.label),
            note: preset.instruction.to_owned(),
        });
    }
    if raw.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(format!(
            "Choices are 1 through {}, or the member's own wording.",
            PRESETS.len()
        ));
    }
    if raw.eq_ignore_ascii_case("custom") {
        return Err("Custom needs the member's own wording.".into());
    }
    let wording = strip_custom_prefix(raw).unwrap_or(raw).trim();
    if wording.is_empty() {
        return Err("Custom needs the member's own wording.".into());
    }
    Ok(RoastMode {
        heading: wording.to_owned(),
        note: String::new(),
    })
}

fn roast_choice_error() -> String {
    format!(
        "Ask what they need: 1 through {}, or their own wording.",
        PRESETS.len()
    )
}

fn preset_from_token(raw: &str) -> Option<&'static RoastPreset> {
    if let Ok(number) = raw.parse::<u8>() {
        return PRESETS.iter().find(|preset| preset.number == number);
    }
    let (number, label) = raw.split_once(". ")?;
    let number = number.parse::<u8>().ok()?;
    let preset = PRESETS.iter().find(|preset| preset.number == number)?;
    preset
        .label
        .eq_ignore_ascii_case(label.trim())
        .then_some(preset)
}

fn strip_custom_prefix(raw: &str) -> Option<&str> {
    let rest = raw
        .get(.."custom".len())
        .filter(|prefix| prefix.eq_ignore_ascii_case("custom"))
        .map(|_| &raw["custom".len()..])?;
    let rest = rest.trim_start();
    rest.strip_prefix('—')
        .or_else(|| rest.strip_prefix('-'))
        .or_else(|| rest.strip_prefix(':'))
        .map(str::trim)
}

fn has_control(text: &str) -> bool {
    text.chars()
        .any(|ch| ch.is_ascii_control() && !matches!(ch, '\n' | '\r' | '\t'))
}

fn required_text(object: &Map<String, Value>, field: &str) -> Result<String, String> {
    let Some(value) = object.get(field) else {
        return Err(format!("Missing plan {field}"));
    };
    let Some(text) = value.as_str() else {
        return Err(format!("Plan {field} must be text"));
    };
    let text = text.trim();
    if text.is_empty() {
        return Err(if field == "intention" {
            "Ask what the member wants the plan to achieve before writing it.".into()
        } else {
            format!("Plan {field} must not be empty")
        });
    }
    if text
        .chars()
        .any(|ch| ch.is_ascii_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
        return Err(format!("Plan {field} cannot include control characters"));
    }
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_file_contains_the_stated_intention_and_steps() {
        let mut value = build(&json!({
            "filename": "rust-evenings",
            "intention": "Learn Rust on weeknights",
            "roast": "2",
            "steps": "1. Read the book\n2. Write a small tool"
        }))
        .unwrap();
        assert_eq!(value["intention"], "Learn Rust on weeknights");
        assert_eq!(value["roast"], "2. The steps");
        let (filename, bytes) = export::detach_file(&mut value).unwrap().unwrap();
        assert_eq!(filename, "rust-evenings.md");
        assert_eq!(value["file_attached"], true);
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("# Plan\n"));
        assert!(text.contains("## Intention\n\nLearn Rust on weeknights"));
        assert!(text.contains("## Focus\n\n2. The steps\n\nThe actions to take."));
        assert!(text.contains("1. Read the book"));
        assert!(text.contains("2. Write a small tool"));
    }

    #[test]
    fn roast_menu_is_numbered_presets_plus_custom() {
        let options = menu_options();
        assert_eq!(
            options,
            vec![
                ("1. The goal".to_owned(), "1".to_owned()),
                ("2. The steps".to_owned(), "2".to_owned()),
                ("3. Time and limits".to_owned(), "3".to_owned()),
                ("4. Who is involved".to_owned(), "4".to_owned()),
                ("Custom".to_owned(), "custom".to_owned()),
            ]
        );
        assert!(options.len() <= 25);
        assert!(options.iter().all(|(label, value)| {
            let label_len = label.chars().count();
            let value_len = value.chars().count();
            (1..=80).contains(&label_len) && (1..=100).contains(&value_len)
        }));
        assert_eq!(confirmation("4", None).unwrap(), "4. Who is involved");
        assert_eq!(
            confirmation("custom", Some("a packing list")).unwrap(),
            "custom — a packing list"
        );
        assert_eq!(
            confirmation("custom", Some("  ")).unwrap_err(),
            "Custom needs the member's own wording."
        );
    }

    #[test]
    fn roast_accepts_a_preset_a_custom_line_and_rejects_unknown_numbers() {
        let custom = build(&json!({
            "filename": "plan.md",
            "intention": "Ship the bot",
            "roast": "custom — a packing list",
            "steps": "Write the test first"
        }))
        .unwrap();
        assert_eq!(custom["roast"], "a packing list");
        assert_eq!(
            build(&json!({"filename":"plan.md","intention":"Ship","roast":"9","steps":"Write"}))
                .unwrap_err(),
            "Choices are 1 through 4, or the member's own wording."
        );
        assert_eq!(
            build(&json!({"filename":"plan.md","intention":"Ship","roast":"   ","steps":"Write"}))
                .unwrap_err(),
            "Ask what they need: 1 through 4, or their own wording."
        );
        assert_eq!(
            build(&json!({"filename":"plan.md","intention":"Ship","steps":"Write"})).unwrap_err(),
            "Missing plan roast"
        );
    }

    #[test]
    fn plan_rejects_a_missing_intention_and_unknown_fields() {
        assert_eq!(
            build(&json!({"filename":"plan.md","intention":"  ","steps":"Do it"})).unwrap_err(),
            "Ask what the member wants the plan to achieve before writing it."
        );
        assert_eq!(
            build(&json!({"filename":"plan.md","intention":"Learn","steps":"  "})).unwrap_err(),
            "Plan steps must not be empty"
        );
        assert_eq!(
            build(&json!({"filename":"plan.md","goal":"Learn","steps":"Read"})).unwrap_err(),
            "Unknown plan argument"
        );
        assert_eq!(
            build(&json!([])).unwrap_err(),
            "Plan arguments must be an object"
        );
        assert_eq!(
            build(&json!({"intention":"Learn","steps":"Read"})).unwrap_err(),
            "Missing plan filename"
        );
        assert!(
            build(&json!({"filename":"../secret","intention":"Learn","steps":"Read"})).is_err()
        );
        assert_eq!(
            build(&json!({"filename":"plan.md","intention":"Learn","steps":"bad\u{1}"}))
                .unwrap_err(),
            "Plan steps cannot include control characters"
        );
    }

    #[test]
    fn plan_ask_numbers_options_and_adds_custom_input() {
        let value = ask(&json!({
            "question": "Which part first?",
            "options": ["The small tool", "The docs"]
        }))
        .unwrap();
        let parsed = attached_ask(&value).unwrap();
        assert_eq!(
            choice_text(&parsed.question, &parsed.options),
            "Which part first?\n\n1: The small tool\n2: The docs\n3: Custom — type your own"
        );
        assert!(ask(&json!({"question":"Which?","options":["A"],"extra":1})).is_err());
        assert_eq!(
            ask(&json!({"question":"Which?","options":[]})).unwrap_err(),
            "Offer 1 to 8 choices."
        );
        assert_eq!(
            ask(&json!({"question":"Which?","options":["A","a"]})).unwrap_err(),
            "Choices must be different."
        );
        assert!(attached_ask(&json!({"ok":true})).is_none());
        assert!(
            attached_ask(&json!({"choices_attached":true,"question":"Q","options":[]})).is_none()
        );
        assert_eq!(
            ask(&json!({"options":["A"]})).unwrap_err(),
            "Missing plan question"
        );
        assert_eq!(
            ask(&json!({"question":1,"options":["A"]})).unwrap_err(),
            "Plan question must be text"
        );
        assert!(ask(&json!({"question":"Q","options":"A"})).is_err());
        assert!(ask(&json!({"question":"Q","options":["bad\u{1}"]})).is_err());
        assert_eq!(
            confirmation("custom", None).unwrap_err(),
            "Custom needs the member's own wording."
        );
        assert_eq!(
            confirmation("custom", Some("  ")).unwrap_err(),
            "Custom needs the member's own wording."
        );
        assert!(confirmation("1. The goal", None).unwrap().contains("goal"));
        assert!(confirmation("9", None).is_err());
        assert!(confirmation("bad\u{1}", None).is_err());
        assert!(build(&json!({"filename":1,"intention":"go","steps":"walk","roast":"1"})).is_err());
        assert!(
            build(&json!({"filename":"plan.md","intention":"go","steps":"walk","roast":1}))
                .is_err()
        );
        assert!(build(&json!({"filename":"plan.md","steps":"walk","roast":"1"})).is_err());
        assert!(
            build(&json!({"filename":"plan.md","intention":1,"steps":"walk","roast":"1"})).is_err()
        );
        assert_eq!(
            build(&json!({
                "filename":"plan.md",
                "intention":"Ship the small tool",
                "steps":"Write it",
                "roast":"custom — the wording"
            }))
            .unwrap()["roast"],
            "the wording"
        );
    }
}
