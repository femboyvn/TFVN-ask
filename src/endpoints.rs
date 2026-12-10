//! Ordered chat endpoints and the retry walk across them.

use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use std::env;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};

const MAX_ENDPOINTS: usize = 8;
const MAX_MODELS_PER_ENDPOINT: usize = 64;
const MAX_CHAT_ATTEMPTS: usize = 4;
const MAX_PROVIDER_CHARS: usize = 40;
const MAX_MODEL_CHARS: usize = 128;
const MAX_FORUM_TAGS: usize = 20;
const MAX_FORUM_TAG_CHARS: usize = 20;
const OPENAI_ENDPOINT_NAME: &str = "openai";

pub struct Attempt {
    pub provider: String,
    pub model: String,
    pub url: String,
    pub api_key: String,
}

impl Attempt {
    pub fn label(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

struct Endpoint {
    name: String,
    url: String,
    api_key: String,
    models: Vec<String>,
}

pub struct EndpointSet {
    endpoints: Vec<Endpoint>,
    image_api_key: Option<String>,
    default_model: String,
    /// `provider/model` used after the requested model fails. When absent, the
    /// walk continues through the other configured models.
    fallback_model: Option<(String, String)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ModelWakeError {
    Unknown,
    Unavailable,
    Ambiguous,
}

impl ModelWakeError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Unknown | Self::Unavailable => {
                "I couldn't find that model in the configured list."
            }
            Self::Ambiguous => "That name matches more than one configured model.",
        }
    }
}

/// A forum tag. `name` is the Discord label, at most 20 characters.
/// `label` is the full `provider/model` sent to the chat endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForumModelTag {
    pub name: String,
    pub label: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointsFile {
    endpoints: Vec<EndpointConfig>,
    image_generation: Option<ImageGenerationConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageGenerationConfig {
    api_key_env: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointConfig {
    name: String,
    base_url: String,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    models: Vec<String>,
}

impl EndpointSet {
    pub fn load(extra_models: Option<&str>) -> Result<Self, String> {
        if let Some(path) = configured_path()? {
            let mut set = Self::load_file(&path)?;
            set.select_default_from_env()?;
            set.select_fallback_from_env()?;
            return Ok(set);
        }
        let default_path = Path::new("endpoints.json");
        if default_path.is_file() {
            let mut set = Self::load_file(default_path)?;
            set.select_default_from_env()?;
            set.select_fallback_from_env()?;
            return Ok(set);
        }
        let mut set = Self::from_process_env(extra_models)?;
        set.select_fallback_from_env()?;
        Ok(set)
    }

    pub fn default_model(&self) -> &str {
        &self.default_model
    }

    pub fn image_api_key(&self) -> Option<&str> {
        self.image_api_key.as_deref()
    }

    pub fn default_label(&self) -> String {
        self.attempts(&self.default_model)
            .first()
            .map(Attempt::label)
            .unwrap_or_else(|| self.default_model.clone())
    }

    /// One configured `provider/model` pair. A locked chat does not walk other endpoints.
    pub fn pinned_attempt(&self, label: &str) -> Result<Attempt, String> {
        let Some((provider, model)) = label.split_once('/') else {
            return Err("A locked model must be provider/model.".into());
        };
        if provider.is_empty() || model.is_empty() {
            return Err("A locked model must be provider/model.".into());
        }
        let Some(endpoint) = self.endpoint_named(provider) else {
            return Err(format!(
                "Locked model provider {provider} is not configured."
            ));
        };
        let Some(configured) = endpoint
            .models
            .iter()
            .find(|candidate| candidate.eq_ignore_ascii_case(model))
        else {
            return Err(format!(
                "Locked model {label} is not listed on that endpoint."
            ));
        };
        Ok(endpoint.attempt(configured))
    }

    /// The same model on every other endpoint that lists it.
    /// A locked chat uses this only after that pair returns an empty completion.
    pub fn same_model_on_other_endpoints(&self, label: &str) -> Vec<Attempt> {
        let Some((provider, model)) = label.split_once('/') else {
            return Vec::new();
        };
        if provider.is_empty() || model.is_empty() {
            return Vec::new();
        }
        let mut attempts = Vec::new();
        for endpoint in &self.endpoints {
            if endpoint.name.eq_ignore_ascii_case(provider) {
                continue;
            }
            if let Some(configured) = endpoint
                .models
                .iter()
                .find(|candidate| candidate.eq_ignore_ascii_case(model))
            {
                attempts.push(endpoint.attempt(configured));
            }
        }
        attempts
    }

    pub fn describe(&self) -> String {
        self.attempts(&self.default_model)
            .iter()
            .map(Attempt::label)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Every configured `provider/model` pair, in endpoint order.
    pub fn model_choices(&self) -> Vec<(String, String)> {
        let mut choices = Vec::new();
        for endpoint in &self.endpoints {
            for model in &endpoint.models {
                let label = format!("{}/{}", endpoint.name, model);
                choices.push((label.clone(), label));
            }
        }
        choices
    }

    pub fn resolve_model_wake(&self, name: &str) -> Result<String, ModelWakeError> {
        if name.contains('/') {
            if let Ok(attempt) = self.pinned_attempt(name) {
                return Ok(attempt.label());
            }
        }

        let pairs = self
            .endpoints
            .iter()
            .flat_map(|endpoint| endpoint.models.iter().map(|model| (&endpoint.name, model)));
        if let Some((provider, model)) = pairs
            .clone()
            .find(|(_, model)| model.eq_ignore_ascii_case(name))
        {
            return Ok(format!("{provider}/{model}"));
        }

        let words = model_name_words(name);
        let alias = match words.as_str() {
            "gpt astra 6" | "gpt 6 astra" => Some("gpt-6-astra"),
            "6 lunar" | "6 luna" | "luna 6" | "lunar 6" | "gpt 6 luna" | "gpt 6 lunar" => {
                Some("gpt-6-luna")
            }
            _ => None,
        };
        let mut matches = pairs.filter(|(_, model)| {
            alias.is_some_and(|alias| model.eq_ignore_ascii_case(alias))
                || model_name_words(model) == words
        });
        let Some((provider, model)) = matches.next() else {
            return Err(if alias.is_some() {
                ModelWakeError::Unavailable
            } else {
                ModelWakeError::Unknown
            });
        };
        if matches.any(|(_, other)| !other.eq_ignore_ascii_case(model)) {
            return Err(ModelWakeError::Ambiguous);
        }
        Ok(format!("{provider}/{model}"))
    }

    /// One Discord tag per endpoint that lists each model, in that model order.
    /// The Discord name is `provider/model`, shortened to at most 20 characters.
    /// The stored label keeps the full model id.
    pub fn forum_tags(&self, models: &[String]) -> Result<Vec<ForumModelTag>, String> {
        let mut tags = Vec::new();
        let mut used_names = Vec::new();
        for model in models {
            let canonical = self.resolve_forum_model(model)?;
            let mut found = false;
            for endpoint in &self.endpoints {
                let Some(configured) = endpoint.models.iter().find(|candidate| {
                    normalize_model_key(candidate) == normalize_model_key(&canonical)
                }) else {
                    continue;
                };
                found = true;
                let name = discord_tag_name(&endpoint.name, configured, &used_names)?;
                used_names.push(name.clone());
                tags.push(ForumModelTag {
                    name,
                    label: format!("{}/{}", endpoint.name, configured),
                });
            }
            if !found {
                return Err(format!(
                    "Forum model {model:?} is not listed on any endpoint."
                ));
            }
        }
        if tags.is_empty() {
            return Err("At least one forum model is required.".into());
        }
        if tags.len() > MAX_FORUM_TAGS {
            return Err(format!(
                "A Discord forum supports at most {MAX_FORUM_TAGS} model tags."
            ));
        }
        Ok(tags)
    }

    /// Exact catalog model, ignoring case and treating `.` like `-`.
    /// A unique longer id matches when it continues past the requested name
    /// with a hyphen, so `claude-haiku-4.5` can select one dated id.
    fn resolve_forum_model(&self, requested: &str) -> Result<String, String> {
        let requested_key = normalize_model_key(requested);
        let mut exact = Vec::new();
        let mut extended = Vec::new();
        for endpoint in &self.endpoints {
            for configured in &endpoint.models {
                let configured_key = normalize_model_key(configured);
                let bucket = if configured_key == requested_key {
                    &mut exact
                } else if configured_key.starts_with(&format!("{requested_key}-")) {
                    &mut extended
                } else {
                    continue;
                };
                if !bucket
                    .iter()
                    .any(|known: &String| normalize_model_key(known) == configured_key)
                {
                    bucket.push(configured.clone());
                }
            }
        }
        let matches = if !exact.is_empty() { exact } else { extended };
        match matches.as_slice() {
            [model] => Ok(model.clone()),
            [] => Err(format!(
                "Forum model {requested:?} is not listed on any endpoint."
            )),
            _ => Err(format!(
                "Forum model {requested:?} matches more than one configured model."
            )),
        }
    }

    /// Preferred model first, on each endpoint that lists it, then the other
    /// configured models. At most four attempts. An unknown model is sent to
    /// each endpoint before those fallbacks. `FALLBACK_MODEL` replaces that
    /// other-model walk with one `provider/model` pair.
    ///
    /// A `provider/model` choice tries that pair first. If it is not the
    /// OpenAI endpoint, failure continues on the endpoint named `openai`
    /// (or the first endpoint when that name is absent): the same model, then
    /// that endpoint's other models. `FALLBACK_MODEL` replaces those other
    /// models. Other providers are not tried.
    pub fn attempts(&self, model: &str) -> Vec<Attempt> {
        if let Some((provider, model_id)) = model.split_once('/') {
            if !model_id.is_empty() && self.endpoint_named(provider).is_some() {
                return self.attempts_for_provider(provider, model_id);
            }
        }
        self.attempts_for_model(model)
    }

    fn attempts_for_model(&self, model: &str) -> Vec<Attempt> {
        let mut attempts = Vec::new();
        if self.push_exact_models(&mut attempts, model) {
            return attempts;
        }
        if attempts.is_empty() && self.push_unknown_models(&mut attempts, model) {
            return attempts;
        }
        if self.fallback_model.is_some() {
            self.push_configured_fallback(&mut attempts);
            return attempts;
        }
        self.push_other_models(&mut attempts, model);
        attempts
    }

    fn push_exact_models(&self, attempts: &mut Vec<Attempt>, model: &str) -> bool {
        for endpoint in &self.endpoints {
            for configured in &endpoint.models {
                if configured.eq_ignore_ascii_case(model) {
                    attempts.push(endpoint.attempt(configured));
                    if attempts.len() == MAX_CHAT_ATTEMPTS {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn push_unknown_models(&self, attempts: &mut Vec<Attempt>, model: &str) -> bool {
        for endpoint in &self.endpoints {
            attempts.push(endpoint.attempt_model(model));
            if attempts.len() == MAX_CHAT_ATTEMPTS {
                return true;
            }
        }
        false
    }

    fn push_other_models(&self, attempts: &mut Vec<Attempt>, model: &str) {
        for endpoint in &self.endpoints {
            for configured in &endpoint.models {
                if configured.eq_ignore_ascii_case(model) {
                    continue;
                }
                attempts.push(endpoint.attempt(configured));
                if attempts.len() == MAX_CHAT_ATTEMPTS {
                    return;
                }
            }
        }
    }

    fn attempts_for_provider(&self, provider: &str, model: &str) -> Vec<Attempt> {
        let mut attempts = Vec::new();
        if let Some(endpoint) = self.endpoint_named(provider) {
            self.push_model_attempt(&mut attempts, endpoint, model, true);
        }
        let fallback = self.fallback_endpoint();
        let on_fallback = attempts
            .first()
            .is_some_and(|attempt| attempt.provider.eq_ignore_ascii_case(&fallback.name));
        if !on_fallback {
            self.push_model_attempt(&mut attempts, fallback, model, false);
        }
        if self.fallback_model.is_some() {
            self.push_configured_fallback(&mut attempts);
            return attempts;
        }
        for configured in &fallback.models {
            if configured.eq_ignore_ascii_case(model) {
                continue;
            }
            if !self.push_attempt(&mut attempts, fallback.attempt(configured)) {
                break;
            }
        }
        attempts
    }

    fn endpoint_named(&self, name: &str) -> Option<&Endpoint> {
        self.endpoints
            .iter()
            .find(|endpoint| endpoint.name.eq_ignore_ascii_case(name))
    }

    /// The endpoint named `openai`, otherwise the first configured endpoint.
    fn fallback_endpoint(&self) -> &Endpoint {
        self.endpoint_named(OPENAI_ENDPOINT_NAME)
            .unwrap_or(&self.endpoints[0])
    }

    fn push_model_attempt(
        &self,
        attempts: &mut Vec<Attempt>,
        endpoint: &Endpoint,
        model: &str,
        allow_unknown: bool,
    ) -> bool {
        if let Some(configured) = endpoint
            .models
            .iter()
            .find(|candidate| candidate.eq_ignore_ascii_case(model))
        {
            return self.push_attempt(attempts, endpoint.attempt(configured));
        }
        if allow_unknown {
            return self.push_attempt(attempts, endpoint.attempt_model(model));
        }
        true
    }

    fn push_configured_fallback(&self, attempts: &mut Vec<Attempt>) {
        let Some((provider, model)) = self.fallback_model.clone() else {
            return;
        };
        let Some(endpoint) = self.endpoint_named(&provider) else {
            return;
        };
        self.push_model_attempt(attempts, endpoint, &model, false);
    }

    fn push_attempt(&self, attempts: &mut Vec<Attempt>, attempt: Attempt) -> bool {
        let duplicate = attempts.iter().any(|existing| {
            existing.provider.eq_ignore_ascii_case(&attempt.provider)
                && existing.model.eq_ignore_ascii_case(&attempt.model)
        });
        if !duplicate {
            if attempts.len() == MAX_CHAT_ATTEMPTS {
                return false;
            }
            attempts.push(attempt);
        }
        attempts.len() < MAX_CHAT_ATTEMPTS
    }

    fn load_file(path: &Path) -> Result<Self, String> {
        let bytes = fs::read(path).map_err(|error| {
            format!(
                "Could not read endpoints config {}: {error}",
                path.display()
            )
        })?;
        let value = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "Endpoints config is not valid JSON (line {}, column {}).",
                error.line(),
                error.column()
            )
        })?;
        Self::parse(&value, |name| env::var(name).ok())
    }

    fn parse(
        value: &Value,
        mut env_lookup: impl FnMut(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let file: EndpointsFile = serde_json::from_value(value.clone()).map_err(|error| {
            format!(
                "Endpoints config is invalid (line {}, column {}): {error}",
                error.line(),
                error.column()
            )
        })?;
        if file.endpoints.is_empty() {
            return Err("Endpoints config needs at least one endpoint.".into());
        }
        if file.endpoints.len() > MAX_ENDPOINTS {
            return Err(format!("At most {MAX_ENDPOINTS} endpoints are supported."));
        }
        let mut endpoints = Vec::new();
        for config in file.endpoints {
            let endpoint = Endpoint::from_config(config, &mut env_lookup)?;
            if endpoints
                .iter()
                .any(|known: &Endpoint| known.name.eq_ignore_ascii_case(&endpoint.name))
            {
                return Err(format!("Duplicate endpoint name: {}.", endpoint.name));
            }
            endpoints.push(endpoint);
        }
        let default_model = endpoints[0].models[0].clone();
        let image_api_key = file
            .image_generation
            .map(|config| config.resolve_key(&mut env_lookup))
            .transpose()?
            .flatten();
        Ok(Self {
            endpoints,
            image_api_key,
            default_model,
            fallback_model: None,
        })
    }

    fn from_process_env(extra_models: Option<&str>) -> Result<Self, String> {
        let api_key = env::var("OPENAI_API_KEY")
            .unwrap_or_default()
            .trim()
            .to_owned();
        if api_key.is_empty() {
            return Err("Missing OPENAI_API_KEY in the environment.".into());
        }
        let model = match env::var("OPENAI_MODEL") {
            Ok(value) if value.trim().is_empty() => {
                return Err("Missing OPENAI_MODEL in the environment.".into());
            }
            Ok(value) => value.trim().to_owned(),
            Err(_) => "gpt-4o-mini".to_owned(),
        };
        let base = env::var("OPENAI_API_BASE_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                env::var("OPENAI_BASE_URL")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
            })
            .unwrap_or_else(|| "https://api.openai.com/v1".into());
        let provider = env::var("OPENAI_PROVIDER")
            .ok()
            .filter(|value| !value.trim().is_empty());
        Self::from_environment_values(
            &api_key,
            &model,
            base.trim(),
            provider.as_deref().map(str::trim),
            extra_models,
        )
    }

    fn from_environment_values(
        api_key: &str,
        model: &str,
        base_url: &str,
        provider: Option<&str>,
        extra_models: Option<&str>,
    ) -> Result<Self, String> {
        let name = match provider {
            Some(name) => {
                if !valid_provider_name(name) {
                    return Err(
                        "OPENAI_PROVIDER must contain 1 to 40 letters, digits, dots, underscores, or hyphens."
                            .into(),
                    );
                }
                name.to_owned()
            }
            None => provider_name_from_base_url(base_url)?,
        };
        let mut models = vec![validate_model_id(model)?];
        if let Some(extra_models) = extra_models
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            for extra in extra_models
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                let extra = validate_model_id(extra)?;
                if !models
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(&extra))
                {
                    models.push(extra);
                }
            }
        }
        let endpoint = Endpoint::from_config(
            EndpointConfig {
                name,
                base_url: base_url.to_owned(),
                api_key: Some(api_key.to_owned()),
                api_key_env: None,
                models,
            },
            &mut |_| None,
        )?;
        let default_model = endpoint.models[0].clone();
        Ok(Self {
            endpoints: vec![endpoint],
            image_api_key: None,
            default_model,
            fallback_model: None,
        })
    }

    fn select_default_from_env(&mut self) -> Result<(), String> {
        match env::var("OPENAI_MODEL") {
            Ok(value) if value.trim().is_empty() => {
                Err("Missing OPENAI_MODEL in the environment.".into())
            }
            Ok(value) => self.select_default(Some(value.trim())),
            Err(_) => Ok(()),
        }
    }

    fn select_fallback_from_env(&mut self) -> Result<(), String> {
        match env::var("FALLBACK_MODEL") {
            Ok(value) if value.trim().is_empty() => Err("FALLBACK_MODEL is empty.".into()),
            Ok(value) => self.select_fallback(Some(value.trim())),
            Err(_) => Ok(()),
        }
    }

    fn select_fallback(&mut self, value: Option<&str>) -> Result<(), String> {
        let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
            self.fallback_model = None;
            return Ok(());
        };
        let Some((provider, model)) = value.split_once('/') else {
            return Err("FALLBACK_MODEL must be provider/model.".into());
        };
        if provider.is_empty() || model.is_empty() || model.contains('/') {
            return Err("FALLBACK_MODEL must be provider/model.".into());
        }
        let Some(endpoint) = self.endpoint_named(provider) else {
            return Err(format!(
                "FALLBACK_MODEL provider {provider} is not configured."
            ));
        };
        let Some(canonical) = endpoint
            .models
            .iter()
            .find(|candidate| candidate.eq_ignore_ascii_case(model))
        else {
            return Err(format!(
                "FALLBACK_MODEL {provider}/{model} is not listed on that endpoint."
            ));
        };
        self.fallback_model = Some((endpoint.name.clone(), canonical.clone()));
        Ok(())
    }

    fn select_default(&mut self, model: Option<&str>) -> Result<(), String> {
        let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(());
        };
        let Some(canonical) = self.canonical_model(model) else {
            return Err(format!(
                "OPENAI_MODEL {model} is not listed on any endpoint."
            ));
        };
        self.default_model = canonical;
        Ok(())
    }

    fn canonical_model(&self, model: &str) -> Option<String> {
        self.endpoints.iter().find_map(|endpoint| {
            endpoint
                .models
                .iter()
                .find(|candidate| candidate.eq_ignore_ascii_case(model))
                .cloned()
        })
    }
}

impl ImageGenerationConfig {
    fn resolve_key(
        self,
        env_lookup: &mut impl FnMut(&str) -> Option<String>,
    ) -> Result<Option<String>, String> {
        let name = self.api_key_env.trim();
        if !valid_env_name(name) {
            return Err("image_generation needs a valid api_key_env name.".into());
        }
        let key = env_lookup(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if key.is_none() {
            eprintln!("Image generation is disabled because its API key is missing.");
        }
        Ok(key)
    }
}

impl Endpoint {
    fn from_config(
        config: EndpointConfig,
        env_lookup: &mut impl FnMut(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let name = config.name.trim();
        if !valid_provider_name(name) {
            return Err(
                "Endpoint name must contain 1 to 40 letters, digits, dots, underscores, or hyphens."
                    .into(),
            );
        }
        let api_key = resolve_api_key(name, config.api_key, config.api_key_env, env_lookup)?;
        if config.models.is_empty() {
            return Err(format!("Endpoint {name} needs at least one model."));
        }
        if config.models.len() > MAX_MODELS_PER_ENDPOINT {
            return Err(format!(
                "Endpoint {name} lists more than {MAX_MODELS_PER_ENDPOINT} models."
            ));
        }
        let mut models = Vec::new();
        for model in config.models {
            let model = validate_model_id(model.trim())?;
            if models
                .iter()
                .any(|known: &String| known.eq_ignore_ascii_case(&model))
            {
                return Err(format!("Duplicate model {model} on endpoint {name}."));
            }
            models.push(model);
        }
        Ok(Self {
            name: name.to_owned(),
            url: chat_completions_url(name, config.base_url.trim())?,
            api_key,
            models,
        })
    }

    fn attempt(&self, model: &str) -> Attempt {
        self.attempt_model(model)
    }

    fn attempt_model(&self, model: &str) -> Attempt {
        Attempt {
            provider: self.name.clone(),
            model: model.to_owned(),
            url: self.url.clone(),
            api_key: self.api_key.clone(),
        }
    }
}

/// Tries each attempt until one returns `Ok`.
/// The successful label is `provider/model`.
pub async fn retry_in_order<T, F, Fut>(
    attempts: Vec<Attempt>,
    mut call: F,
) -> Result<(T, String), String>
where
    F: FnMut(Attempt) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    if attempts.is_empty() {
        return Err("No chat endpoint is configured.".into());
    }
    let several = attempts.len() > 1;
    let mut last_error = String::new();
    for attempt in attempts {
        let label = attempt.label();
        match call(attempt).await {
            Ok(value) => return Ok((value, label)),
            Err(error) => {
                eprintln!("Chat attempt {label} failed: {error}");
                last_error = error;
            }
        }
    }
    if several {
        Err(format!(
            "Every configured endpoint failed. Last error: {last_error}"
        ))
    } else {
        Err(last_error)
    }
}

#[cfg(test)]
pub fn set_for_test(base_url: &str, model: &str) -> EndpointSet {
    set_for_test_endpoints(&[("local", base_url, &[model])])
}

#[cfg(test)]
pub fn set_for_test_endpoints(config: &[(&str, &str, &[&str])]) -> EndpointSet {
    let endpoints: Vec<_> = config
        .iter()
        .map(|(name, base_url, models)| {
            serde_json::json!({
                "name": name,
                "base_url": base_url,
                "api_key": "test-key",
                "models": models
            })
        })
        .collect();
    EndpointSet::parse(&serde_json::json!({"endpoints": endpoints}), |_| None)
        .expect("test endpoint set")
}

pub fn append_provider_label(text: &str, label: &str) -> String {
    let text = text.trim_end();
    if text.is_empty() {
        label.to_owned()
    } else {
        format!("{text}\n\n{label}")
    }
}

fn configured_path() -> Result<Option<PathBuf>, String> {
    match env::var("ENDPOINTS_CONFIG") {
        Ok(value) if value.trim().is_empty() => Err("ENDPOINTS_CONFIG is empty.".into()),
        Ok(value) => Ok(Some(PathBuf::from(value.trim()))),
        Err(_) => Ok(None),
    }
}

fn resolve_api_key(
    name: &str,
    api_key: Option<String>,
    api_key_env: Option<String>,
    env_lookup: &mut impl FnMut(&str) -> Option<String>,
) -> Result<String, String> {
    let api_key = api_key
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let api_key_env = api_key_env
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    match (api_key, api_key_env) {
        (Some(_), Some(_)) => Err(format!(
            "Endpoint {name} must set only one of api_key or api_key_env."
        )),
        (None, None) => Err(format!("Endpoint {name} needs an api_key or api_key_env.")),
        (Some(api_key), None) => Ok(api_key),
        (None, Some(variable)) => {
            if !valid_env_name(&variable) {
                return Err(format!("Endpoint {name} has an invalid api_key_env name."));
            }
            let value = env_lookup(&variable)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    format!("Environment variable {variable} is missing for endpoint {name}.")
                })?;
            Ok(value)
        }
    }
}

fn chat_completions_url(name: &str, base: &str) -> Result<String, String> {
    let base = base.trim().trim_end_matches('/');
    let parsed =
        Url::parse(base).map_err(|_| format!("Endpoint {name} has an invalid base_url."))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!("Endpoint {name} needs an http or https base_url."));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "Endpoint {name} base_url must not include credentials."
        ));
    }
    if base.ends_with("/chat/completions") {
        Ok(base.to_owned())
    } else {
        Ok(format!("{base}/chat/completions"))
    }
}

fn provider_name_from_base_url(base: &str) -> Result<String, String> {
    let parsed =
        Url::parse(base.trim()).map_err(|_| "OPENAI_API_BASE_URL is invalid.".to_owned())?;
    let Some(host) = parsed.host_str() else {
        return Err("OPENAI_API_BASE_URL is invalid.".into());
    };
    let name = if host
        .chars()
        .all(|character| character.is_ascii_digit() || matches!(character, '.' | ':'))
    {
        host.replace(['.', ':'], "-")
    } else {
        host.split('.')
            .find(|label| !matches!(*label, "api" | "www"))
            .unwrap_or(host)
            .to_owned()
    };
    if valid_provider_name(&name) {
        Ok(name)
    } else {
        Ok("openai".to_owned())
    }
}

fn validate_model_id(model: &str) -> Result<String, String> {
    if valid_model_id(model) {
        Ok(model.to_owned())
    } else {
        Err(format!(
            "Model ids must contain 1 to {MAX_MODEL_CHARS} visible ASCII characters without spaces: {model:?}"
        ))
    }
}

fn valid_provider_name(name: &str) -> bool {
    let count = name.chars().count();
    (1..=MAX_PROVIDER_CHARS).contains(&count)
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        })
}

fn model_name_words(name: &str) -> String {
    name.split(|c: char| c.is_whitespace() || matches!(c, '-' | '_'))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn normalize_model_key(model: &str) -> String {
    model
        .chars()
        .map(|character| {
            if character == '.' {
                '-'
            } else {
                character.to_ascii_lowercase()
            }
        })
        .collect()
}

/// Discord tag names stop at 20 characters. Prefer the full model id, then a
/// leading word shared with the provider, then a trailing date. A hyphenated
/// provider can keep only the part after the first hyphen. Later attempts
/// remove hyphens and leading model words, then cut the name and add a number
/// so two models do not share a tag.
fn discord_tag_name(provider: &str, model: &str, used: &[String]) -> Result<String, String> {
    for candidate in tag_name_candidates(provider, model) {
        if candidate.chars().count() > MAX_FORUM_TAG_CHARS {
            continue;
        }
        if used
            .iter()
            .any(|known| known.eq_ignore_ascii_case(&candidate))
        {
            continue;
        }
        return Ok(candidate);
    }
    Err(format!(
        "Forum model tag for {provider}/{model} must contain 1 to {MAX_FORUM_TAG_CHARS} characters."
    ))
}

fn tag_name_candidates(provider: &str, model: &str) -> Vec<String> {
    let providers = provider_forms(provider);
    let forms = model_forms(provider, model);
    let mut tags = Vec::new();
    push_provider_model_tags(&mut tags, &providers, &forms);
    push_compact_model_tags(&mut tags, &providers, &forms);
    push_dropped_model_tags(&mut tags, &providers, &dropped_model_forms(&forms));
    push_truncated_tags(&mut tags, &providers, model);
    tags
}

fn push_provider_model_tags(tags: &mut Vec<String>, providers: &[String], forms: &[String]) {
    for name in providers {
        for form in forms {
            push_tag(tags, name, form);
        }
    }
}

fn push_compact_model_tags(tags: &mut Vec<String>, providers: &[String], forms: &[String]) {
    for name in providers {
        for form in forms {
            let compact = compact_model(form);
            if compact != *form {
                push_tag(tags, name, &compact);
            }
        }
    }
}

fn dropped_model_forms(forms: &[String]) -> Vec<String> {
    let mut dropped = Vec::new();
    for form in forms {
        for shorter in drop_leading_tokens(form) {
            push_unique(&mut dropped, shorter);
        }
    }
    dropped
}

fn push_dropped_model_tags(tags: &mut Vec<String>, providers: &[String], dropped: &[String]) {
    for form in dropped {
        for name in providers {
            push_tag(tags, name, form);
        }
        let compact = compact_model(form);
        if compact != *form {
            for name in providers {
                push_tag(tags, name, &compact);
            }
        }
    }
}

fn push_truncated_tags(tags: &mut Vec<String>, providers: &[String], model: &str) {
    for name in providers {
        push_truncated(tags, name, model);
    }
}

/// Full name, then the part after the first hyphen, then the part before it.
/// `openai-pro` and `openai-plus` share a head and differ in the tail.
fn provider_forms(provider: &str) -> Vec<String> {
    let mut forms = Vec::new();
    push_unique(&mut forms, provider.to_owned());
    if let Some((head, tail)) = provider.split_once('-') {
        if !tail.is_empty() {
            push_unique(&mut forms, tail.to_owned());
        }
        if !head.is_empty() {
            push_unique(&mut forms, head.to_owned());
        }
    }
    if provider.chars().count() > 12 {
        let short: String = provider.chars().take(12).collect();
        let short = short.trim_end_matches(['-', '_', '.']);
        if !short.is_empty() {
            push_unique(&mut forms, short.to_owned());
        }
    }
    forms
}

fn model_forms(provider: &str, model: &str) -> Vec<String> {
    let mut forms = Vec::new();
    push_unique(&mut forms, model.to_owned());
    if let Some(head) = provider.split('-').next().filter(|head| !head.is_empty()) {
        if let Some(rest) = strip_leading_token(model, head) {
            push_unique(&mut forms, rest);
        }
    }
    let base = forms.clone();
    for item in base {
        let mut current = item;
        while let Some(shorter) = strip_trailing_date(&current) {
            push_unique(&mut forms, shorter.clone());
            current = shorter;
        }
    }
    forms
}

fn compact_model(model: &str) -> String {
    model
        .chars()
        .filter(|character| !matches!(character, '-' | '_'))
        .collect()
}

fn drop_leading_tokens(model: &str) -> Vec<String> {
    let mut forms = Vec::new();
    let mut current = model;
    while let Some((_, tail)) = current.split_once('-') {
        if tail.is_empty()
            || !tail
                .chars()
                .any(|character| !matches!(character, '-' | '_' | '.'))
        {
            break;
        }
        forms.push(tail.to_owned());
        current = tail;
    }
    forms
}

fn push_tag(tags: &mut Vec<String>, provider: &str, model: &str) {
    if provider.is_empty() || model.is_empty() {
        return;
    }
    push_unique(tags, format!("{provider}/{model}"));
}

fn push_unique(tags: &mut Vec<String>, tag: String) {
    if tag.is_empty() || tags.iter().any(|known| known.eq_ignore_ascii_case(&tag)) {
        return;
    }
    tags.push(tag);
}

fn push_truncated(tags: &mut Vec<String>, provider: &str, model: &str) {
    let prefix = provider.chars().count() + 1;
    if prefix >= MAX_FORUM_TAG_CHARS {
        return;
    }
    let budget = MAX_FORUM_TAG_CHARS - prefix;
    let clip = |count: usize| -> String {
        let mut body: String = model.chars().take(count).collect();
        while body
            .chars()
            .last()
            .is_some_and(|character| matches!(character, '-' | '_' | '.'))
        {
            body.pop();
        }
        body
    };
    let body = clip(budget);
    if !body.is_empty() {
        push_tag(tags, provider, &body);
    }
    for number in 2..100u32 {
        let mark = format!("-{number}");
        let mark_len = mark.chars().count();
        if budget <= mark_len {
            break;
        }
        let body = clip(budget - mark_len);
        if body.is_empty() {
            continue;
        }
        push_tag(tags, provider, &format!("{body}{mark}"));
    }
}

fn strip_leading_token(model: &str, head: &str) -> Option<String> {
    let model_key = model.to_ascii_lowercase();
    let head_key = head.to_ascii_lowercase();
    if model_key.len() <= head_key.len() || !model_key.starts_with(&head_key) {
        return None;
    }
    let rest = model[head_key.len()..].trim_start_matches(['-', '.', '_']);
    if rest.is_empty() {
        None
    } else {
        Some(rest.to_owned())
    }
}

fn strip_trailing_date(model: &str) -> Option<String> {
    strip_compact_date(model).or_else(|| strip_calendar_date(model))
}

fn strip_compact_date(model: &str) -> Option<String> {
    let (body, date) = model.rsplit_once('-')?;
    if !body.is_empty()
        && date.len() == 8
        && date.chars().all(|character| character.is_ascii_digit())
    {
        Some(body.to_owned())
    } else {
        None
    }
}

fn strip_calendar_date(model: &str) -> Option<String> {
    let (rest, day) = model.rsplit_once('-')?;
    let (rest, month) = rest.rsplit_once('-')?;
    let (body, year) = rest.rsplit_once('-')?;
    if body.is_empty()
        || year.len() != 4
        || month.len() != 2
        || day.len() != 2
        || !year.chars().all(|character| character.is_ascii_digit())
        || !month.chars().all(|character| character.is_ascii_digit())
        || !day.chars().all(|character| character.is_ascii_digit())
    {
        return None;
    }
    Some(body.to_owned())
}

fn valid_model_id(model: &str) -> bool {
    let count = model.chars().count();
    (1..=MAX_MODEL_CHARS).contains(&count)
        && model.chars().all(|character| {
            character.is_ascii()
                && !character.is_ascii_control()
                && !character.is_ascii_whitespace()
                && !matches!(character, '@' | '<' | '>' | '`')
        })
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_uppercase() || first == '_' => {}
        _ => return false,
    }
    (1..=64).contains(&name.len())
        && chars.all(|character| {
            character.is_ascii_uppercase() || character.is_ascii_digit() || character == '_'
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sample_config() -> Value {
        json!({
            "endpoints": [
                {
                    "name": "primary",
                    "base_url": "https://primary.example/v1",
                    "api_key": "primary-key",
                    "models": ["claude-opus-5-5", "gpt-4o-mini"]
                },
                {
                    "name": "backup",
                    "base_url": "https://backup.example/v1/chat/completions",
                    "api_key_env": "BACKUP_API_KEY",
                    "models": ["claude-opus-5-5", "llama-backup"]
                }
            ]
        })
    }

    fn expect_err<T>(result: Result<T, String>) -> String {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(error) => error,
        }
    }

    fn sample_set() -> EndpointSet {
        EndpointSet::parse(&sample_config(), |name| {
            (name == "BACKUP_API_KEY").then(|| "backup-key".to_owned())
        })
        .unwrap()
    }

    #[test]
    fn image_generation_uses_its_own_optional_key() {
        let mut config = sample_config();
        let load = |config: &Value, image_key: Option<&str>| {
            EndpointSet::parse(config, |name| match name {
                "BACKUP_API_KEY" => Some("backup-key".to_owned()),
                "OPENAI_IMAGE_API_KEY" => image_key.map(str::to_owned),
                _ => None,
            })
            .unwrap()
        };
        assert!(load(&config, Some("image-key")).image_api_key().is_none());
        config["image_generation"] = json!({"api_key_env": "OPENAI_IMAGE_API_KEY"});
        assert!(load(&config, None).image_api_key().is_none());
        assert!(load(&config, Some(" ")).image_api_key().is_none());
        let configured = load(&config, Some(" image-key "));
        assert_eq!(configured.image_api_key(), Some("image-key"));
        assert_eq!(configured.default_label(), "primary/claude-opus-5-5");
    }

    #[test]
    fn model_wake_resolves_aliases_in_configured_provider_order() {
        let mut config = sample_config();
        config["endpoints"][0]["name"] = json!("openai-pro");
        config["endpoints"][0]["models"] = json!(["gpt-6-astra", "gpt-5.5", "gpt-5_5"]);
        config["endpoints"][1]["name"] = json!("openai-plus");
        config["endpoints"][1]["models"] = json!(["gpt-6-astra", "gpt-5-5"]);
        let set = EndpointSet::parse(&config, |_| Some("backup-key".into())).unwrap();

        for name in ["gpt astra 6", "gpt 6 ASTRA", "gpt-6-astra"] {
            assert_eq!(
                set.resolve_model_wake(name).unwrap(),
                "openai-pro/gpt-6-astra"
            );
        }
        assert_eq!(
            set.resolve_model_wake("OPENAI-PLUS/GPT-6-ASTRA").unwrap(),
            "openai-plus/gpt-6-astra"
        );
        assert_eq!(
            set.resolve_model_wake("gpt 5.5").unwrap(),
            "openai-pro/gpt-5.5"
        );
        assert_eq!(
            set.resolve_model_wake("gpt-5-5").unwrap(),
            "openai-plus/gpt-5-5"
        );
        assert_eq!(
            set.resolve_model_wake("gpt 5 5"),
            Err(ModelWakeError::Ambiguous)
        );
        for name in ["missing", "openai-pro/missing", "openai-plus/gpt 6 astra"] {
            assert_eq!(set.resolve_model_wake(name), Err(ModelWakeError::Unknown));
        }
    }

    #[test]
    fn model_wake_rejects_an_alias_that_matches_two_configured_ids() {
        let set = set_for_test_endpoints(&[(
            "local",
            "https://models.example/v1",
            &["gpt-6-astra", "gpt-astra-6"],
        )]);
        assert_eq!(
            set.resolve_model_wake("gpt astra 6"),
            Err(ModelWakeError::Ambiguous)
        );
        assert_eq!(
            set.resolve_model_wake("gpt-astra-6").unwrap(),
            "local/gpt-astra-6"
        );
    }

    #[test]
    fn model_wake_accepts_configured_namespaced_model_ids() {
        let set = set_for_test("https://models.example/v1", "vendor/demo");
        for name in ["vendor/demo", "local/vendor/demo"] {
            let label = set.resolve_model_wake(name).unwrap();
            assert_eq!(label, "local/vendor/demo");
            assert_eq!(set.pinned_attempt(&label).unwrap().model, "vendor/demo");
        }
    }

    #[test]
    fn orders_the_preferred_model_before_fallbacks() {
        let set = sample_set();
        let attempts = set.attempts("claude-opus-5-5");
        let labels: Vec<_> = attempts.iter().map(Attempt::label).collect();
        assert_eq!(
            labels,
            [
                "primary/claude-opus-5-5",
                "backup/claude-opus-5-5",
                "primary/gpt-4o-mini",
                "backup/llama-backup"
            ]
        );
        assert_eq!(
            attempts[0].url,
            "https://primary.example/v1/chat/completions"
        );
        assert_eq!(
            attempts[1].url,
            "https://backup.example/v1/chat/completions"
        );
        assert_eq!(attempts[0].api_key, "primary-key");
        assert_eq!(attempts[1].api_key, "backup-key");
        assert_eq!(set.default_label(), "primary/claude-opus-5-5");
    }

    #[test]
    fn unknown_model_is_tried_on_each_endpoint_first() {
        let set = sample_set();
        let labels: Vec<_> = set
            .attempts("CLAUDE-OPUS-5-5")
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(labels[0], "primary/claude-opus-5-5");
        let labels: Vec<_> = set
            .attempts("forum-only")
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(
            labels,
            [
                "primary/forum-only",
                "backup/forum-only",
                "primary/claude-opus-5-5",
                "primary/gpt-4o-mini"
            ]
        );
    }

    #[test]
    fn caps_attempts_and_rejects_bad_configs() {
        let mut wide = sample_config();
        wide["endpoints"][0]["models"] =
            json!(["one", "two", "three", "four", "five", "six", "seven", "eight"]);
        let set = EndpointSet::parse(&wide, |name| {
            (name == "BACKUP_API_KEY").then(|| "backup-key".to_owned())
        })
        .unwrap();
        assert_eq!(set.attempts("one").len(), MAX_CHAT_ATTEMPTS);
        let mut crowded = sample_config();
        crowded["endpoints"][0]["models"] = json!((0..MAX_MODELS_PER_ENDPOINT)
            .map(|index| format!("m{index}"))
            .collect::<Vec<_>>());
        EndpointSet::parse(&crowded, |name| {
            (name == "BACKUP_API_KEY").then(|| "backup-key".to_owned())
        })
        .unwrap();
        crowded["endpoints"][0]["models"] = json!((0..=MAX_MODELS_PER_ENDPOINT)
            .map(|index| format!("m{index}"))
            .collect::<Vec<_>>());
        assert!(expect_err(EndpointSet::parse(&crowded, |_| None)).contains("more than"));

        let missing_key = json!({
            "endpoints": [{"name": "openai", "base_url": "https://api.openai.com/v1", "models": ["gpt-4o-mini"]}]
        });
        assert!(expect_err(EndpointSet::parse(&missing_key, |_| None)).contains("api_key"));
        let both_keys = json!({
            "endpoints": [{
                "name": "openai",
                "base_url": "https://api.openai.com/v1",
                "api_key": "inline",
                "api_key_env": "OPENAI_API_KEY",
                "models": ["gpt-4o-mini"]
            }]
        });
        assert!(
            expect_err(EndpointSet::parse(&both_keys, |_| Some("env-key".into())))
                .contains("only one")
        );
        let credentials = json!({
            "endpoints": [{
                "name": "openai",
                "base_url": "https://user:secret@api.openai.com/v1",
                "api_key": "inline",
                "models": ["gpt-4o-mini"]
            }]
        });
        assert!(expect_err(EndpointSet::parse(&credentials, |_| None)).contains("credentials"));
        let duplicate = json!({
            "endpoints": [
                {"name": "openai", "base_url": "https://api.openai.com/v1", "api_key": "a", "models": ["gpt-4o-mini"]},
                {"name": "OpenAI", "base_url": "https://example.com/v1", "api_key": "b", "models": ["gpt-4o-mini"]}
            ]
        });
        assert!(expect_err(EndpointSet::parse(&duplicate, |_| None)).contains("Duplicate endpoint"));
        let bad_model = json!({
            "endpoints": [{
                "name": "openai",
                "base_url": "https://api.openai.com/v1",
                "api_key": "inline",
                "models": ["bad model"]
            }]
        });
        assert!(EndpointSet::parse(&bad_model, |_| None).is_err());
        assert!(EndpointSet::parse(&json!([]), |_| None).is_err());
    }

    #[test]
    fn env_fallback_uses_the_host_as_the_provider_name() {
        let set = EndpointSet::from_environment_values(
            "test-key",
            "claude-opus-5-5",
            "https://api.aixingialaire.shop/v1/",
            None,
            Some("gpt-4o-mini, claude-opus-5-5"),
        )
        .unwrap();
        assert_eq!(set.default_model(), "claude-opus-5-5");
        let labels: Vec<_> = set
            .attempts(set.default_model())
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(
            labels,
            ["aixingialaire/claude-opus-5-5", "aixingialaire/gpt-4o-mini"]
        );
        assert_eq!(
            provider_name_from_base_url("https://api.openai.com/v1").unwrap(),
            "openai"
        );
        assert_eq!(
            provider_name_from_base_url("https://openrouter.ai/api/v1").unwrap(),
            "openrouter"
        );
        assert_eq!(
            provider_name_from_base_url("http://127.0.0.1:8080/v1").unwrap(),
            "127-0-0-1"
        );
        let named = EndpointSet::from_environment_values(
            "test-key",
            "gpt-4o-mini",
            "https://api.openai.com/v1",
            Some("gateway"),
            None,
        )
        .unwrap();
        assert_eq!(named.default_label(), "gateway/gpt-4o-mini");
        assert_eq!(
            named.forum_tags(&["gpt-4o-mini".into()]).unwrap(),
            [ForumModelTag {
                name: "gateway/gpt-4o-mini".into(),
                label: "gateway/gpt-4o-mini".into(),
            }]
        );
    }

    fn openai_and_backup() -> EndpointSet {
        EndpointSet::parse(
            &json!({
                "endpoints": [
                    {
                        "name": "openai",
                        "base_url": "https://api.openai.com/v1",
                        "api_key": "openai-key",
                        "models": ["gpt-4o-mini", "gpt-4o"]
                    },
                    {
                        "name": "backup",
                        "base_url": "https://backup.example/v1",
                        "api_key": "backup-key",
                        "models": ["gpt-4o-mini", "extra"]
                    }
                ]
            }),
            |_| None,
        )
        .unwrap()
    }

    #[test]
    fn forum_tags_are_provider_and_model() {
        let set = openai_and_backup();
        assert_eq!(
            set.forum_tags(&["extra".into(), "gpt-4o-mini".into()])
                .unwrap(),
            [
                ForumModelTag {
                    name: "backup/extra".into(),
                    label: "backup/extra".into(),
                },
                ForumModelTag {
                    name: "openai/gpt-4o-mini".into(),
                    label: "openai/gpt-4o-mini".into(),
                },
                ForumModelTag {
                    name: "backup/gpt-4o-mini".into(),
                    label: "backup/gpt-4o-mini".into(),
                },
            ]
        );
        assert!(set.forum_tags(&["missing".into()]).is_err());
        let long = EndpointSet::parse(
            &json!({
                "endpoints": [{
                    "name": "backup",
                    "base_url": "https://backup.example/v1",
                    "api_key": "backup-key",
                    "models": ["claude-opus-5-5"]
                }]
            }),
            |_| None,
        )
        .unwrap();
        assert_eq!(
            long.forum_tags(&["claude-opus-5-5".into()]).unwrap(),
            [ForumModelTag {
                name: "backup/claudeopus55".into(),
                label: "backup/claude-opus-5-5".into(),
            }]
        );
    }

    #[test]
    fn long_provider_tags_keep_a_readable_name_and_the_full_model() {
        let set = EndpointSet::parse(
            &json!({
                "endpoints": [
                    {
                        "name": "openai-pro",
                        "base_url": "https://pro.example/v1",
                        "api_key": "pro-key",
                        "models": [
                            "gpt-5.2-pro",
                            "gpt-5.2-2025-12-11",
                            "gpt-5.2-pro-2025-12-11",
                            "codex-auto-review",
                            "gpt-4o-audio-preview",
                            "gpt-4o-realtime-preview"
                        ]
                    },
                    {
                        "name": "openai-plus",
                        "base_url": "https://plus.example/v1",
                        "api_key": "plus-key",
                        "models": [
                            "gpt-5.2-pro",
                            "gpt-5.2-2025-12-11",
                            "codex-auto-review",
                            "gpt-4o-audio-preview",
                            "gpt-4o-realtime-preview"
                        ]
                    }
                ]
            }),
            |_| None,
        )
        .unwrap();
        let tags = set
            .forum_tags(&[
                "gpt-5.2-pro".into(),
                "gpt-5.2-2025-12-11".into(),
                "gpt-5.2-pro-2025-12-11".into(),
                "codex-auto-review".into(),
                "gpt-4o-audio-preview".into(),
                "gpt-4o-realtime-preview".into(),
            ])
            .unwrap();
        let names: Vec<_> = tags.iter().map(|tag| tag.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "pro/gpt-5.2-pro",
                "plus/gpt-5.2-pro",
                "openai-pro/gpt-5.2",
                "openai-plus/gpt-5.2",
                "openai/gpt-5.2-pro",
                "pro/codexautoreview",
                "plus/codexautoreview",
                "pro/4o-audio-preview",
                "plus/4oaudiopreview",
                "pro/realtime-preview",
                "plus/realtimepreview",
            ]
        );
        assert!(names.iter().all(|name| name.chars().count() <= 20));
        assert_eq!(tags[4].label, "openai-pro/gpt-5.2-pro-2025-12-11");
        assert_eq!(tags[0].label, "openai-pro/gpt-5.2-pro");
    }

    #[test]
    fn clipped_forum_tags_stay_unique() {
        let first = format!("{}1suffix", "a".repeat(13));
        let second = format!("{}2suffix", "a".repeat(13));
        let set = EndpointSet::parse(
            &json!({
                "endpoints": [{
                    "name": "backup",
                    "base_url": "https://backup.example/v1",
                    "api_key": "backup-key",
                    "models": [first, second]
                }]
            }),
            |_| None,
        )
        .unwrap();
        let tags = set.forum_tags(&[first.clone(), second.clone()]).unwrap();
        assert_eq!(tags[0].name, format!("backup/{}", "a".repeat(13)));
        assert_eq!(tags[1].name, format!("backup/{}-2", "a".repeat(11)));
        assert_eq!(tags[0].label, format!("backup/{first}"));
        assert_eq!(tags[1].label, format!("backup/{second}"));
        assert!(tags.iter().all(|tag| tag.name.chars().count() <= 20));
        assert_ne!(
            tags[0].name.to_ascii_lowercase(),
            tags[1].name.to_ascii_lowercase()
        );
    }

    #[test]
    fn long_forum_tags_keep_a_short_name_and_the_full_model() {
        let set = EndpointSet::parse(
            &json!({
                "endpoints": [
                    {
                        "name": "claude",
                        "base_url": "https://claude.example/v1",
                        "api_key": "claude-key",
                        "models": [
                            "claude-opus-5-5",
                            "claude-haiku-4-5-20251001",
                            "claude-opus-4-8"
                        ]
                    },
                    {
                        "name": "claude-max",
                        "base_url": "https://max.example/v1",
                        "api_key": "max-key",
                        "models": ["claude-opus-5-5"]
                    }
                ]
            }),
            |_| None,
        )
        .unwrap();
        assert_eq!(
            set.forum_tags(&[
                "claude-opus-4.8".into(),
                "claude-haiku-4.5".into(),
                "claude-opus-5-5".into(),
            ])
            .unwrap(),
            [
                ForumModelTag {
                    name: "claude/opus-4-8".into(),
                    label: "claude/claude-opus-4-8".into(),
                },
                ForumModelTag {
                    name: "claude/haiku-4-5".into(),
                    label: "claude/claude-haiku-4-5-20251001".into(),
                },
                ForumModelTag {
                    name: "claude/opus-5-5".into(),
                    label: "claude/claude-opus-5-5".into(),
                },
                ForumModelTag {
                    name: "claude-max/opus-5-5".into(),
                    label: "claude-max/claude-opus-5-5".into(),
                },
            ]
        );
    }

    #[test]
    fn a_backup_tag_falls_back_to_the_openai_endpoint() {
        let set = openai_and_backup();
        let labels: Vec<_> = set
            .attempts("backup/extra")
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(
            labels,
            ["backup/extra", "openai/gpt-4o-mini", "openai/gpt-4o"]
        );
        let labels: Vec<_> = set
            .attempts("BACKUP/GPT-4o-mini")
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(
            labels,
            ["backup/gpt-4o-mini", "openai/gpt-4o-mini", "openai/gpt-4o"]
        );
        let labels: Vec<_> = set
            .attempts("openai/gpt-4o-mini")
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(labels, ["openai/gpt-4o-mini", "openai/gpt-4o"]);
        let choices = openai_and_backup().model_choices();
        assert_eq!(
            choices.first().map(|(name, _)| name.as_str()),
            Some("openai/gpt-4o-mini")
        );
        assert!(choices.iter().any(|(name, _)| name == "backup/extra"));
        let labels: Vec<_> = sample_set()
            .attempts("backup/llama-backup")
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(
            labels,
            [
                "backup/llama-backup",
                "primary/claude-opus-5-5",
                "primary/gpt-4o-mini"
            ]
        );
    }

    #[test]
    fn pinned_attempt_is_one_configured_pair() {
        let set = sample_set();
        let attempt = set.pinned_attempt("backup/claude-opus-5-5").unwrap();
        assert_eq!(attempt.label(), "backup/claude-opus-5-5");
        let labels: Vec<_> = set
            .same_model_on_other_endpoints("primary/claude-opus-5-5")
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(labels, ["backup/claude-opus-5-5"]);
        assert!(set
            .same_model_on_other_endpoints("backup/llama-backup")
            .is_empty());
        assert!(set
            .same_model_on_other_endpoints("claude-opus-5-5")
            .is_empty());
        assert!(set.pinned_attempt("claude-opus-5-5").is_err());
        assert!(set.pinned_attempt("missing/claude-opus-5-5").is_err());
        assert!(set.pinned_attempt("backup/missing").is_err());
        assert!(set.pinned_attempt("backup/").is_err());
    }

    #[test]
    fn fallback_model_replaces_the_other_model_walk() {
        let mut set = openai_and_backup();
        set.select_fallback(Some("OpenAI/GPT-4o")).unwrap();
        let labels: Vec<_> = set
            .attempts("backup/extra")
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(labels, ["backup/extra", "openai/gpt-4o"]);
        let labels: Vec<_> = set
            .attempts("gpt-4o-mini")
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(
            labels,
            ["openai/gpt-4o-mini", "backup/gpt-4o-mini", "openai/gpt-4o"]
        );
        let labels: Vec<_> = set
            .attempts("openai/gpt-4o")
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(labels, ["openai/gpt-4o"]);
        assert!(set.select_fallback(Some("openai/missing")).is_err());
        assert!(set.select_fallback(Some("gpt-4o")).is_err());
        set.select_fallback(None).unwrap();
        let labels: Vec<_> = set
            .attempts("backup/extra")
            .iter()
            .map(Attempt::label)
            .collect();
        assert_eq!(
            labels,
            ["backup/extra", "openai/gpt-4o-mini", "openai/gpt-4o"]
        );
    }

    #[test]
    fn default_model_must_be_listed_on_an_endpoint() {
        let mut set = sample_set();
        set.select_default(Some("LLAMA-BACKUP")).unwrap();
        assert_eq!(set.default_model(), "llama-backup");
        assert_eq!(
            set.describe().split(", ").next().unwrap(),
            "backup/llama-backup"
        );
        assert!(set.select_default(Some("missing-model")).is_err());
    }

    #[test]
    fn appends_the_provider_and_model_on_their_own_line() {
        assert_eq!(
            append_provider_label("Hello\n", "openai/gpt-4o-mini"),
            "Hello\n\nopenai/gpt-4o-mini"
        );
        assert_eq!(
            append_provider_label("  ", "openai/gpt-4o-mini"),
            "openai/gpt-4o-mini"
        );
    }

    #[test]
    fn reads_a_config_file_without_echoing_its_contents() {
        let path =
            std::env::temp_dir().join(format!("knowsphere-{}-endpoints.json", std::process::id()));
        fs::write(
            &path,
            "{ \"endpoints\": [ { \"name\": \"openai\", \"base_url\": \"https://api.openai.com/v1\", \"api_key\": \"file-key\", \"models\": [\"gpt-4o-mini\"] } ] }\n",
        )
        .unwrap();
        let loaded = EndpointSet::load_file(&path);
        let _ = fs::remove_file(&path);
        let set = loaded.unwrap();
        assert_eq!(set.default_label(), "openai/gpt-4o-mini");
        assert_eq!(set.attempts("gpt-4o-mini")[0].api_key, "file-key");
        let missing = expect_err(EndpointSet::load_file(Path::new(
            "endpoints-does-not-exist.json",
        )));
        assert!(missing.contains("Could not read endpoints config"));
        assert!(!missing.contains("file-key"));
    }

    #[tokio::test]
    async fn retries_until_an_attempt_succeeds() {
        let attempts = sample_set().attempts("claude-opus-5-5");
        let calls = AtomicUsize::new(0);
        let (value, label) = retry_in_order(attempts, |attempt| {
            let count = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if count == 0 {
                    Err("The AI endpoint timed out. Please try again.".into())
                } else {
                    Ok(attempt.label())
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(label, "backup/claude-opus-5-5");
        assert_eq!(value, label);

        let failure = retry_in_order(sample_set().attempts("gpt-4o-mini"), |attempt| {
            let label = attempt.label();
            async move { Err::<String, String>(format!("{label} unavailable")) }
        })
        .await
        .unwrap_err();
        assert!(failure.starts_with("Every configured endpoint failed."));
        assert!(failure.contains("Last error: backup/llama-backup unavailable"));

        let single = EndpointSet::from_environment_values(
            "test-key",
            "gpt-4o-mini",
            "https://api.openai.com/v1",
            None,
            None,
        )
        .unwrap();
        let failure = retry_in_order(single.attempts("gpt-4o-mini"), |_attempt| async {
            Err::<String, String>(
                "The AI endpoint returned HTTP 404. Check the endpoint URL and model name.".into(),
            )
        })
        .await
        .unwrap_err();
        assert_eq!(
            failure,
            "The AI endpoint returned HTTP 404. Check the endpoint URL and model name."
        );
        assert_eq!(
            retry_in_order(Vec::<Attempt>::new(), |_| async { Ok::<(), String>(()) })
                .await
                .unwrap_err(),
            "No chat endpoint is configured."
        );
    }

    #[test]
    fn config_files_and_tag_names_reject_bad_values() {
        let directory =
            std::env::temp_dir().join(format!("knowsphere-endpoints-{}-dir", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).unwrap();
        assert!(EndpointSet::load_file(&directory).is_err());
        let broken = directory.join("broken.json");
        fs::write(&broken, b"{").unwrap();
        assert!(expect_err(EndpointSet::load_file(&broken)).contains("JSON"));
        let file = directory.join("ok.json");
        fs::write(
            &file,
            r#"{"endpoints":[{"name":"local","base_url":"http://127.0.0.1:9/v1","api_key":"test-key","models":["demo","demo"]}]}"#,
        )
        .unwrap();
        assert!(expect_err(EndpointSet::load_file(&file)).contains("Duplicate model"));
        fs::write(
            &file,
            r#"{"endpoints":[{"name":"local","base_url":"ftp://127.0.0.1/v1","api_key":"test-key","models":["demo"]}]}"#,
        )
        .unwrap();
        assert!(expect_err(EndpointSet::load_file(&file)).contains("http or https"));
        fs::write(
            &file,
            r#"{"endpoints":[{"name":"local","base_url":"https://127.0.0.1/v1","api_key_env":"not a name","models":["demo"]}]}"#,
        )
        .unwrap();
        assert!(expect_err(EndpointSet::load_file(&file)).contains("api_key_env"));
        fs::write(
            &file,
            r#"{"endpoints":[{"name":"local","base_url":"https://127.0.0.1/v1","api_key_env":"MISSING_ENDPOINT_KEY","models":["demo"]}]}"#,
        )
        .unwrap();
        assert!(expect_err(EndpointSet::load_file(&file)).contains("missing"));
        fs::write(
            &file,
            r#"{"endpoints":[{"name":"","base_url":"https://127.0.0.1/v1","api_key":"test-key","models":[]}]}"#,
        )
        .unwrap();
        assert!(EndpointSet::load_file(&file).is_err());
        let _ = fs::remove_dir_all(&directory);

        assert!(discord_tag_name(&"-".repeat(20), "m", &[]).is_err());
        assert!(provider_forms("openai-pro-gateway-extra").len() > 1);
        assert!(drop_leading_tokens("a-").is_empty());
        assert!(strip_leading_token("openai", "openai").is_none());
        assert!(chat_completions_url("local", "not a url").is_err());
        assert!(provider_name_from_base_url("not a url").is_err());
        assert!(!valid_env_name("1BAD"));
        assert_eq!(
            expect_err(EndpointSet::from_environment_values(
                "test-key",
                "gpt-4o-mini",
                "https://api.openai.com/v1",
                Some("bad name"),
                None,
            )),
            "OPENAI_PROVIDER must contain 1 to 40 letters, digits, dots, underscores, or hyphens."
        );
        let _set = set_for_test("http://127.0.0.1:9/v1", "demo");
        assert_eq!(_set.default_model(), "demo");
    }

    #[test]
    fn process_environment_reports_a_missing_key_and_an_empty_path() {
        let _restore_key = RestoreEnv::capture("OPENAI_API_KEY");
        let _restore_model = RestoreEnv::capture("OPENAI_MODEL");
        let _restore_config = RestoreEnv::capture("ENDPOINTS_CONFIG");
        // SAFETY: RestoreEnv puts the captured values back when this test ends.
        unsafe {
            env::set_var("OPENAI_API_KEY", "");
            env::remove_var("OPENAI_MODEL");
        }
        assert!(expect_err(EndpointSet::from_process_env(None)).contains("OPENAI_API_KEY"));
        // SAFETY: RestoreEnv puts the captured values back when this test ends.
        unsafe {
            env::set_var("OPENAI_API_KEY", "test-key");
            env::set_var("OPENAI_MODEL", " ");
        }
        assert!(expect_err(EndpointSet::from_process_env(None)).contains("OPENAI_MODEL"));
        // SAFETY: RestoreEnv puts the captured values back when this test ends.
        unsafe { env::set_var("ENDPOINTS_CONFIG", " ") };
        assert!(configured_path().unwrap_err().contains("empty"));
        // SAFETY: RestoreEnv puts the captured values back when this test ends.
        unsafe { env::set_var("ENDPOINTS_CONFIG", "/tmp/knowsphere-endpoints-test.json") };
        assert!(configured_path().unwrap().is_some());
    }

    struct RestoreEnv {
        name: &'static str,
        value: Option<String>,
    }

    impl RestoreEnv {
        fn capture(name: &'static str) -> Self {
            Self {
                name,
                value: env::var(name).ok(),
            }
        }
    }

    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            // SAFETY: this puts back the value captured before the test changed it.
            unsafe {
                match self.value.take() {
                    Some(value) => env::set_var(self.name, value),
                    None => env::remove_var(self.name),
                }
            }
        }
    }
}
