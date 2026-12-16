//! Hot-command rules: validation, conflict checks, CRUD, and deterministic matcher.
//! Port of `localflow/agents/hotcommands.py` and `localflow/agents/rules.py`.
//!
//! Utterance grammar:
//!     utterance := TRIGGER [ ("in" | "on") REPO_ALIAS ] [ "to" ] PROMPT

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use lf_core::config::Config;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::models::{new_short_id, utc_now, AgentError};
use crate::store::HotCommandStore;

pub const MAX_RULES: usize = 32;
pub const MIN_TRIGGER_WORDS: usize = 2;
pub const MAX_TRIGGER_WORDS: usize = 6;
pub const MAX_TRIGGER_CHARS: usize = 60;
pub const MAX_TEMPLATE_CHARS: usize = 20_000;
pub const MAX_MIN_WORDS: i64 = 50;

static PROVIDER_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_.-]{0,39}$").expect("valid regex"));
static PROFILE_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{8}$").expect("valid regex"));
static REPO_ALIAS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9 _-]{0,39}$").expect("valid regex"));

const RULE_FIELDS: &[&str] = &[
    "trigger",
    "provider",
    "profile",
    "repo",
    "prompt_template",
    "min_prompt_words",
    "enabled",
];

/// Lowercase words separated by single spaces; matches `[^\W_]+` (Unicode alnum).
pub fn normalize(text: &str) -> String {
    tokens(text).join(" ")
}

/// Apply dictionary replacements and optional spoken-punctuation formatting
/// to a hot-command prompt (shared by `/api/agents/hot-commands/test` and
/// live dictation handoff).
pub fn format_prompt_text(
    text: &str,
    replacements: &[(String, String)],
    spoken_punctuation: bool,
) -> String {
    let replaced = lf_core::dictionary::apply_replacements(text, replacements);
    if spoken_punctuation {
        lf_core::formatting::apply_spoken_formatting(&replaced)
    } else {
        replaced
    }
}

/// Extract word tokens matching `[^\W_]+` lowercased.
pub fn tokens(text: &str) -> Vec<String> {
    word_spans(text).into_iter().map(|(w, _)| w).collect()
}

/// `(lowercased_word, byte_start_in_original_text)` for each `[^\W_]+` run.
fn word_spans(text: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            out.push((text[s..idx].to_lowercase(), s));
        }
    }
    if let Some(s) = start {
        out.push((text[s..].to_lowercase(), s));
    }
    out
}

pub fn parse_repos(entries: &[String]) -> BTreeMap<String, String> {
    let mut repos = BTreeMap::new();
    for entry in entries {
        let Some((alias, path)) = entry.split_once('=') else {
            continue;
        };
        let alias = alias.trim();
        let path = path.trim();
        if REPO_ALIAS_RE.is_match(alias) && !path.is_empty() {
            repos.insert(alias.to_string(), path.to_string());
        }
    }
    repos
}

pub fn config_repos(config: &Config) -> BTreeMap<String, String> {
    let entries = config.field_str_list("agent_repos").unwrap_or_default();
    parse_repos(&entries)
}

pub fn validate_rule(
    fields: &Map<String, Value>,
    partial: bool,
) -> Result<Map<String, Value>, AgentError> {
    let mut unknown: Vec<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|k| !RULE_FIELDS.contains(k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(AgentError::Validation(format!(
            "unknown field(s): {}",
            unknown.join(", ")
        )));
    }
    if !partial {
        for required in ["trigger", "provider"] {
            if !fields.contains_key(required) {
                return Err(AgentError::Validation(format!("{required} is required")));
            }
        }
    }

    let mut cleaned = Map::new();
    for (name, val) in fields {
        match name.as_str() {
            "trigger" | "provider" | "profile" | "repo" | "prompt_template" => {
                let Some(s) = val.as_str() else {
                    return Err(AgentError::Validation(format!("{name} must be a string")));
                };
                cleaned.insert(name.clone(), Value::String(s.to_string()));
            }
            "min_prompt_words" => {
                if val.is_boolean() || !val.is_i64() {
                    return Err(AgentError::Validation(
                        "min_prompt_words must be an integer".into(),
                    ));
                }
                cleaned.insert(name.clone(), val.clone());
            }
            "enabled" => {
                if !val.is_boolean() {
                    return Err(AgentError::Validation("enabled must be a boolean".into()));
                }
                cleaned.insert(name.clone(), val.clone());
            }
            _ => {}
        }
    }

    if let Some(Value::String(raw_trigger)) = cleaned.get("trigger").cloned() {
        let trigger = raw_trigger.trim().to_string();
        if trigger.chars().count() > MAX_TRIGGER_CHARS {
            return Err(AgentError::Validation(format!(
                "trigger is too long (max {MAX_TRIGGER_CHARS} characters)"
            )));
        }
        let words = tokens(&trigger).len();
        if !(MIN_TRIGGER_WORDS..=MAX_TRIGGER_WORDS).contains(&words) {
            return Err(AgentError::Validation(format!(
                "trigger needs {MIN_TRIGGER_WORDS} to {MAX_TRIGGER_WORDS} words"
            )));
        }
        cleaned.insert("trigger".into(), Value::String(trigger));
    }

    if let Some(Value::String(provider)) = cleaned.get("provider") {
        if !PROVIDER_ID_RE.is_match(provider) {
            return Err(AgentError::Validation(
                "provider is not a valid provider id".into(),
            ));
        }
    }

    if let Some(Value::String(profile)) = cleaned.get("profile") {
        if !profile.is_empty() && !PROFILE_ID_RE.is_match(profile) {
            return Err(AgentError::Validation(
                "profile is not a valid HTTP profile id".into(),
            ));
        }
    }

    if let Some(Value::String(template)) = cleaned.get("prompt_template") {
        if template.trim().is_empty() {
            return Err(AgentError::Validation("prompt_template is empty".into()));
        }
        if template.chars().count() > MAX_TEMPLATE_CHARS {
            return Err(AgentError::Validation(format!(
                "prompt_template is too long (max {MAX_TEMPLATE_CHARS})"
            )));
        }
    }

    if let Some(min_words) = cleaned.get("min_prompt_words").and_then(Value::as_i64) {
        if !(0..=MAX_MIN_WORDS).contains(&min_words) {
            return Err(AgentError::Validation(format!(
                "min_prompt_words must be 0 to {MAX_MIN_WORDS}"
            )));
        }
    }

    Ok(cleaned)
}

fn overlaps(a: &[String], b: &[String]) -> bool {
    let (shorter, longer) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    !shorter.is_empty() && longer.starts_with(shorter)
}

pub fn check_conflicts(
    trigger: &str,
    rules: &[Map<String, Value>],
    hot_phrase_triggers: &[String],
    exclude_id: Option<&str>,
) -> Result<(), AgentError> {
    let trigger_tokens = tokens(trigger);
    for rule in rules {
        if let Some(ex) = exclude_id {
            if rule.get("id").and_then(Value::as_str) == Some(ex) {
                continue;
            }
        }
        let other_raw = rule
            .get("trigger")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let other = tokens(other_raw);
        if overlaps(&trigger_tokens, &other) {
            return Err(AgentError::HotCommandConflict(format!(
                "trigger overlaps the hot command '{other_raw}'"
            )));
        }
    }
    for phrase in hot_phrase_triggers {
        let other = tokens(phrase);
        if overlaps(&trigger_tokens, &other) {
            return Err(AgentError::HotCommandConflict(format!(
                "trigger overlaps the hot phrase '{phrase}'"
            )));
        }
    }
    Ok(())
}

fn check_refs(
    rule: &Map<String, Value>,
    config: &Config,
    known_provider: &dyn Fn(&str) -> bool,
) -> Result<(), AgentError> {
    let provider = rule
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !known_provider(provider) {
        return Err(AgentError::Validation(format!(
            "unknown provider '{provider}'"
        )));
    }
    let profile = rule
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if provider == "http" && profile.is_empty() {
        return Err(AgentError::Validation(
            "an http rule needs a profile".into(),
        ));
    }
    let repo = rule.get("repo").and_then(Value::as_str).unwrap_or_default();
    if !repo.is_empty() && !config_repos(config).contains_key(repo) {
        return Err(AgentError::Validation(format!("unknown repo '{repo}'")));
    }
    Ok(())
}

pub fn add_rule(
    store: &HotCommandStore,
    body: &Map<String, Value>,
    config: &Config,
    known_provider: &dyn Fn(&str) -> bool,
    hot_phrase_triggers: &[String],
) -> Result<Map<String, Value>, AgentError> {
    let cleaned = validate_rule(body, false)?;
    let mut rule = Map::new();
    rule.insert("profile".into(), Value::String(String::new()));
    rule.insert("repo".into(), Value::String(String::new()));
    rule.insert("prompt_template".into(), Value::String("{prompt}".into()));
    rule.insert("min_prompt_words".into(), Value::from(3));
    rule.insert("enabled".into(), Value::Bool(true));
    for (k, v) in cleaned {
        rule.insert(k, v);
    }
    check_refs(&rule, config, known_provider)?;

    store.mutate(|rules| {
        if rules.len() >= MAX_RULES {
            return Err(AgentError::Validation(format!(
                "at most {MAX_RULES} hot commands"
            )));
        }
        let trigger = rule
            .get("trigger")
            .and_then(Value::as_str)
            .unwrap_or_default();
        check_conflicts(trigger, rules, hot_phrase_triggers, None)?;
        let now = utc_now();
        let mut entry = Map::new();
        entry.insert("id".into(), Value::String(new_short_id()));
        entry.insert("trigger".into(), rule["trigger"].clone());
        entry.insert("provider".into(), rule["provider"].clone());
        entry.insert("profile".into(), rule["profile"].clone());
        entry.insert("repo".into(), rule["repo"].clone());
        entry.insert("prompt_template".into(), rule["prompt_template"].clone());
        entry.insert("min_prompt_words".into(), rule["min_prompt_words"].clone());
        entry.insert("enabled".into(), rule["enabled"].clone());
        entry.insert("created_at".into(), Value::String(now.clone()));
        entry.insert("updated_at".into(), Value::String(now));
        rules.push(entry.clone());
        Ok(entry)
    })
}

pub fn update_rule(
    store: &HotCommandStore,
    rule_id: &str,
    body: &Map<String, Value>,
    config: &Config,
    known_provider: &dyn Fn(&str) -> bool,
    hot_phrase_triggers: &[String],
) -> Result<Map<String, Value>, AgentError> {
    let cleaned = validate_rule(body, true)?;
    store.mutate(|rules| {
        let Some(pos) = rules
            .iter()
            .position(|r| r.get("id").and_then(Value::as_str) == Some(rule_id))
        else {
            return Err(AgentError::NotFound(format!("no hot command {rule_id}")));
        };
        let mut merged = rules[pos].clone();
        for (k, v) in &cleaned {
            merged.insert(k.clone(), v.clone());
        }
        check_refs(&merged, config, known_provider)?;
        if cleaned.contains_key("trigger") {
            let trigger = merged
                .get("trigger")
                .and_then(Value::as_str)
                .unwrap_or_default();
            check_conflicts(trigger, rules, hot_phrase_triggers, Some(rule_id))?;
        }
        for (k, v) in cleaned {
            rules[pos].insert(k, v);
        }
        rules[pos].insert("updated_at".into(), Value::String(utc_now()));
        Ok(rules[pos].clone())
    })
}

pub fn delete_rule(store: &HotCommandStore, rule_id: &str) -> Result<(), AgentError> {
    store.mutate(|rules| {
        let before = rules.len();
        rules.retain(|r| r.get("id").and_then(Value::as_str) != Some(rule_id));
        if rules.len() == before {
            return Err(AgentError::NotFound(format!("no hot command {rule_id}")));
        }
        Ok(())
    })
}

// -- matcher ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotCommandMatch {
    pub rule_id: String,
    pub provider: String,
    pub profile: String,
    pub repo: String,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotCommandResult {
    pub matched: bool,
    pub reason: String,
    pub rule_id: String,
    pub provider: String,
    pub profile: String,
    pub repo: String,
    pub prompt: String,
}

impl HotCommandResult {
    pub fn unmatched(reason: impl Into<String>) -> Self {
        Self {
            matched: false,
            reason: reason.into(),
            rule_id: String::new(),
            provider: String::new(),
            profile: String::new(),
            repo: String::new(),
            prompt: String::new(),
        }
    }

    pub fn to_value(&self) -> Value {
        json!({
            "matched": self.matched,
            "rule_id": self.rule_id,
            "provider": self.provider,
            "profile": self.profile,
            "repo": self.repo,
            "prompt": self.prompt,
            "reason": self.reason,
        })
    }

    pub fn as_match(&self) -> Option<HotCommandMatch> {
        self.matched.then(|| HotCommandMatch {
            rule_id: self.rule_id.clone(),
            provider: self.provider.clone(),
            profile: self.profile.clone(),
            repo: self.repo.clone(),
            prompt: self.prompt.clone(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct CompiledRules {
    rules: Vec<(Vec<String>, Map<String, Value>)>,
    aliases: Vec<(Vec<String>, String)>,
    repos: HashSet<String>,
    default_repo: String,
}

pub fn compile_rules(
    rules: &[Map<String, Value>],
    repos: &BTreeMap<String, String>,
    default_repo: &str,
) -> CompiledRules {
    let mut ordered: Vec<(Vec<String>, Map<String, Value>)> = Vec::new();
    for rule in rules {
        let trigger = rule
            .get("trigger")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let toks = tokens(trigger);
        if toks.len() >= MIN_TRIGGER_WORDS {
            ordered.push((toks, rule.clone()));
        }
    }
    ordered.sort_by(|a, b| {
        b.0.len().cmp(&a.0.len()).then_with(|| {
            b.0.join(" ")
                .chars()
                .count()
                .cmp(&a.0.join(" ").chars().count())
        })
    });

    let mut aliases: Vec<(Vec<String>, String)> = repos
        .keys()
        .filter_map(|alias| {
            let toks = tokens(alias);
            (!toks.is_empty()).then(|| (toks, alias.clone()))
        })
        .collect();
    aliases.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

    CompiledRules {
        rules: ordered,
        aliases,
        repos: repos.keys().cloned().collect(),
        default_repo: default_repo.to_string(),
    }
}

pub fn evaluate(
    text: &str,
    compiled: &CompiledRules,
    transform: Option<&dyn Fn(&str) -> String>,
    known_provider: Option<&dyn Fn(&str) -> bool>,
) -> HotCommandResult {
    if text.is_empty() || compiled.rules.is_empty() {
        return HotCommandResult::unmatched("no_trigger");
    }
    let spans = word_spans(text);
    let words: Vec<&str> = spans.iter().map(|(w, _)| w.as_str()).collect();

    for (trigger, rule) in &compiled.rules {
        if words.len() < trigger.len()
            || !words[..trigger.len()]
                .iter()
                .zip(trigger.iter())
                .all(|(a, b)| *a == b.as_str())
        {
            continue;
        }
        let rule_id = rule
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !rule.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
            return HotCommandResult {
                matched: false,
                reason: "disabled".into(),
                rule_id,
                provider: String::new(),
                profile: String::new(),
                repo: String::new(),
                prompt: String::new(),
            };
        }

        let mut index = trigger.len();
        let mut repo = String::new();
        if index < words.len() && matches!(words[index], "in" | "on") {
            for (alias_tokens, alias) in &compiled.aliases {
                let end = index + 1 + alias_tokens.len();
                if end <= words.len()
                    && words[index + 1..end]
                        .iter()
                        .zip(alias_tokens.iter())
                        .all(|(a, b)| *a == b.as_str())
                {
                    repo = alias.clone();
                    index = end;
                    break;
                }
            }
        }
        if index < words.len() && words[index] == "to" {
            index += 1;
        }
        let raw = if index < spans.len() {
            &text[spans[index].1..]
        } else {
            ""
        };
        let mut prompt = raw
            .trim_start_matches(|c: char| !c.is_alphanumeric())
            .trim()
            .to_string();
        if !prompt.is_empty() {
            if let Some(tf) = transform {
                prompt = tf(&prompt).trim().to_string();
            }
        }

        let template = rule
            .get("prompt_template")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("{prompt}");
        let fixed = !template.contains("{prompt}");
        let min_words = if fixed {
            0usize
        } else {
            rule.get("min_prompt_words")
                .and_then(Value::as_i64)
                .unwrap_or(3)
                .max(0) as usize
        };
        let provider = rule
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let profile = rule
            .get("profile")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        if !fixed && prompt.split_whitespace().count() < min_words.max(1) {
            return HotCommandResult {
                matched: false,
                reason: "too_few_words".into(),
                rule_id,
                provider,
                profile,
                repo: String::new(),
                prompt: String::new(),
            };
        }

        if repo.is_empty() {
            let rule_repo = rule.get("repo").and_then(Value::as_str).unwrap_or_default();
            if !rule_repo.is_empty() {
                repo = rule_repo.to_string();
            } else {
                repo = compiled.default_repo.clone();
            }
        }

        if !repo.is_empty() && !compiled.repos.contains(&repo) {
            return HotCommandResult {
                matched: false,
                reason: "unknown_repo".into(),
                rule_id,
                provider,
                profile,
                repo,
                prompt: String::new(),
            };
        }

        if let Some(check) = known_provider {
            if !check(&provider) {
                return HotCommandResult {
                    matched: false,
                    reason: "unknown_provider".into(),
                    rule_id,
                    provider,
                    profile,
                    repo,
                    prompt: String::new(),
                };
            }
        }

        let final_prompt = if fixed {
            template.to_string()
        } else {
            template.replace("{prompt}", &prompt)
        };
        return HotCommandResult {
            matched: true,
            reason: String::new(),
            rule_id,
            provider,
            profile,
            repo,
            prompt: final_prompt,
        };
    }

    HotCommandResult::unmatched("no_trigger")
}
