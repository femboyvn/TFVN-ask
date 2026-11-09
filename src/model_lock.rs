//! The `provider/model` pair chosen for one guild chat or forum post.

use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const STATE_PATH: &str = ".knownsphere_model_locks.json";
const MAX_PROVIDER_CHARS: usize = 40;
const MAX_MODEL_CHARS: usize = 128;

pub struct ModelLocks {
    path: PathBuf,
    entries: Mutex<BTreeMap<String, String>>,
}

impl ModelLocks {
    pub fn load() -> Self {
        Self::open(PathBuf::from(STATE_PATH))
    }

    #[cfg(test)]
    pub fn open_for_test(path: PathBuf) -> Self {
        Self::open(path)
    }

    fn open(path: PathBuf) -> Self {
        let entries = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(data)) => data
                    .into_iter()
                    .filter_map(|(key, value)| {
                        let label = value.as_str()?;
                        if is_lock_key(&key) && is_lock_label(label) {
                            Some((key, label.to_owned()))
                        } else {
                            None
                        }
                    })
                    .collect(),
                Ok(_) => {
                    eprintln!("Could not load {}: expected an object", path.display());
                    BTreeMap::new()
                }
                Err(error) => {
                    eprintln!("Could not load {}: {error}", path.display());
                    BTreeMap::new()
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => {
                eprintln!("Could not load {}: {error}", path.display());
                BTreeMap::new()
            }
        };
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.lock().get(key).cloned()
    }

    /// Stores the pair that answered. A failed chat call does not come here.
    pub fn remember(&self, key: &str, label: &str) -> io::Result<()> {
        if !is_lock_key(key) || !is_lock_label(label) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid model lock",
            ));
        }
        let mut entries = self.lock();
        if entries.get(key).is_some_and(|current| current == label) {
            return Ok(());
        }
        let previous = entries.insert(key.to_owned(), label.to_owned());
        if let Err(error) = save_json(&self.path, &entries) {
            match previous {
                Some(old) => {
                    entries.insert(key.to_owned(), old);
                }
                None => {
                    entries.remove(key);
                }
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn clear(&self, key: &str) -> io::Result<()> {
        let mut entries = self.lock();
        let Some(previous) = entries.remove(key) else {
            return Ok(());
        };
        if let Err(error) = save_json(&self.path, &entries) {
            entries.insert(key.to_owned(), previous);
            return Err(error);
        }
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, String>> {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

pub fn guild_key(guild: u64, channel: u64, user: u64) -> String {
    format!("{guild}:{channel}:{user}")
}

pub fn forum_key(thread: u64) -> String {
    format!("forum:{thread}")
}

/// Override wins, then the stored pair, then the first-question default.
/// Only a `provider/model` label counts. A bare model name is ignored.
pub fn chat_model_label<'a>(
    locked: Option<&'a str>,
    override_model: Option<&'a str>,
    default_label: &'a str,
) -> &'a str {
    preferred_label(locked, override_model).unwrap_or(default_label)
}

pub fn preferred_label<'a>(
    locked: Option<&'a str>,
    override_model: Option<&'a str>,
) -> Option<&'a str> {
    slash_label(override_model).or_else(|| slash_label(locked))
}

fn slash_label(label: Option<&str>) -> Option<&str> {
    label.filter(|label| is_lock_label(label))
}

fn is_lock_key(key: &str) -> bool {
    if let Some(id) = key.strip_prefix("forum:") {
        return is_snowflake(id);
    }
    let mut parts = key.split(':');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(guild), Some(channel), Some(user), None) => {
            is_snowflake(guild) && is_snowflake(channel) && is_snowflake(user)
        }
        _ => false,
    }
}

fn is_snowflake(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_lock_label(label: &str) -> bool {
    let Some((provider, model)) = label.split_once('/') else {
        return false;
    };
    !provider.is_empty()
        && !model.is_empty()
        && !model.contains('/')
        && provider.chars().count() <= MAX_PROVIDER_CHARS
        && model.chars().count() <= MAX_MODEL_CHARS
        && !label.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn save_json(path: &Path, entries: &BTreeMap<String, String>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut temp = path.as_os_str().to_os_string();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    let mut bytes = serde_json::to_vec_pretty(entries)?;
    bytes.push(b'\n');
    fs::write(&temp, bytes)?;
    fs::rename(temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "knowsphere-model-locks-{}-{name}.json",
            std::process::id()
        ))
    }

    #[test]
    fn remembers_one_chat_and_clears_it() {
        let file = path("round-trip.json");
        let _ = fs::remove_file(&file);
        let locks = ModelLocks::open(file.clone());
        let key = guild_key(1, 10, 2);
        locks.remember(&key, "claude/claude-opus-5-5").unwrap();
        locks
            .remember(&forum_key(9), "openai-pro/gpt-6-astra")
            .unwrap();
        let reopened = ModelLocks::open(file.clone());
        assert_eq!(
            reopened.get(&key).as_deref(),
            Some("claude/claude-opus-5-5")
        );
        assert_eq!(
            reopened.get(&forum_key(9)).as_deref(),
            Some("openai-pro/gpt-6-astra")
        );
        reopened.clear(&key).unwrap();
        let reopened = ModelLocks::open(file.clone());
        assert!(reopened.get(&key).is_none());
        assert_eq!(
            reopened.get(&forum_key(9)).as_deref(),
            Some("openai-pro/gpt-6-astra")
        );
        assert!(reopened.remember("bad", "claude/claude-opus-5-5").is_err());
        assert!(reopened.remember(&key, "claude-opus-5-5").is_err());
        let _ = fs::remove_file(file);
    }

    #[test]
    fn corrupt_file_starts_empty() {
        let file = path("corrupt.json");
        fs::write(&file, b"{").unwrap();
        let locks = ModelLocks::open(file.clone());
        assert!(locks.get(&guild_key(1, 2, 3)).is_none());
        let _ = fs::remove_file(file);
    }

    #[test]
    fn drops_invalid_entries() {
        let file = path("mixed.json");
        fs::write(
            &file,
            r#"{"1:2:3":"claude/claude-opus-5-5","forum:9":"bare","nope":"openai-pro/gpt-6-astra","4:5:6":"has space/model"}"#,
        )
        .unwrap();
        let locks = ModelLocks::open(file.clone());
        assert_eq!(
            locks.get("1:2:3").as_deref(),
            Some("claude/claude-opus-5-5")
        );
        assert!(locks.get("forum:9").is_none());
        assert!(locks.get("nope").is_none());
        assert!(locks.get("4:5:6").is_none());
        let _ = fs::remove_file(file);
    }

    #[test]
    fn chat_model_label_keeps_the_locked_pair() {
        assert_eq!(
            chat_model_label(
                Some("claude/claude-opus-5-5"),
                None,
                "openai-pro/gpt-6-astra"
            ),
            "claude/claude-opus-5-5"
        );
        assert_eq!(
            chat_model_label(
                Some("claude/claude-opus-5-5"),
                Some("openai-pro/gpt-6-astra"),
                "claude/claude-opus-5-5"
            ),
            "openai-pro/gpt-6-astra"
        );
        assert_eq!(
            chat_model_label(Some("claude-opus-5-5"), None, "openai-pro/gpt-6-astra"),
            "openai-pro/gpt-6-astra"
        );
        assert_eq!(
            chat_model_label(None, Some("not a pair"), "claude/claude-opus-5-5"),
            "claude/claude-opus-5-5"
        );
        assert_eq!(
            preferred_label(Some("claude/claude-opus-5-5"), None),
            Some("claude/claude-opus-5-5")
        );
        assert_eq!(preferred_label(None, None), None);
    }

    #[test]
    fn load_ignores_a_bad_file_and_a_failed_save_rolls_back() {
        let _loaded = ModelLocks::load();
        assert!(_loaded.get("not-a-real-key").is_none());

        let array_file = path("array.json");
        fs::write(&array_file, b"[]").unwrap();
        assert!(ModelLocks::open(array_file.clone())
            .get(&guild_key(1, 2, 3))
            .is_none());
        let _ = fs::remove_file(&array_file);

        let directory = path("directory");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).unwrap();
        assert!(ModelLocks::open(directory.clone())
            .get(&guild_key(1, 2, 3))
            .is_none());
        let _ = fs::remove_dir_all(&directory);

        let parent = path("not-a-directory");
        fs::write(&parent, b"x").unwrap();
        let locks = ModelLocks::open(parent.join("locks.json"));
        let key = guild_key(4, 5, 6);
        assert!(locks.remember(&key, "local/demo").is_err());
        assert!(locks.get(&key).is_none());
        locks.clear(&key).unwrap();
        let _ = fs::remove_file(parent);
    }
}
