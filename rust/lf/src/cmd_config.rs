//! `config path|show|get|set|migrate` (localflow/cli.py `config` group).

use anyhow::Result;
use lf_core::config::{self, MigrationOutcome};
use serde_json::{json, Value};

use crate::args::ConfigCommand;
use crate::pyfmt::{self, py_strip};
use crate::{fail, outln, Io};

pub(crate) fn run(command: ConfigCommand, io: &mut Io<'_>) -> Result<()> {
    match command {
        ConfigCommand::Path => path(io),
        ConfigCommand::Show => show(io),
        ConfigCommand::Get { section_key: None } => show(io),
        ConfigCommand::Get {
            section_key: Some(key),
        } => get(&key, io),
        ConfigCommand::Set {
            section_key,
            raw_value,
        } => set(&section_key, &raw_value, io),
        ConfigCommand::Migrate => migrate(io),
    }
}

fn path(io: &mut Io<'_>) -> Result<()> {
    let legacy = config::try_legacy_config_path()?;
    outln!(io.out, "path: {}", config::try_config_path()?.display())?;
    let state = if legacy.exists() { "exists" } else { "missing" };
    outln!(io.out, "legacy: {state} ({})", legacy.display())
}

fn show(io: &mut Io<'_>) -> Result<()> {
    let text = config::config_toml(&config::load_config()?)?;
    write!(io.out, "{text}")?;
    Ok(())
}

/// `(section, file_key, field_name)` for a dotted key, or the Python error.
fn resolve_key(section_key: &str) -> Result<(String, String, String)> {
    match config::config_field(section_key) {
        Some((section, field_name)) => {
            let key = section_key
                .split_once('.')
                .map(|(_, key)| key.to_string())
                .unwrap_or_default();
            Ok((section.to_string(), key, field_name.to_string()))
        }
        None => fail(format!(
            "unknown config key {}; valid keys: {}",
            pyfmt::str_repr(section_key),
            config::valid_config_keys().join(", ")
        )),
    }
}

/// lf-core keeps a non-finite float as `{"$__float__": "nan" | "inf" | "-inf"}`
/// (see the `lf_core::config` module docs); `save_config` writes the bare token.
const FLOAT_MARKER: &str = "$__float__";

/// The token of a non-finite float marker, which is also Python's `str()`.
fn non_finite_token(value: &Value) -> Option<&str> {
    let marker = value.as_object().filter(|object| object.len() == 1)?;
    marker
        .get(FLOAT_MARKER)?
        .as_str()
        .filter(|token| matches!(*token, "nan" | "inf" | "-inf"))
}

/// Render a field value the way `lf config get` does: JSON for lists and
/// booleans, nothing for None, `str()` otherwise.
pub(crate) fn get_text(value: &Value) -> String {
    if let Some(token) = non_finite_token(value) {
        return token.to_string();
    }
    match value {
        Value::Array(_) | Value::Bool(_) => pyfmt::json_dumps(value),
        Value::Null => String::new(),
        other => pyfmt::value_str(other),
    }
}

fn get(section_key: &str, io: &mut Io<'_>) -> Result<()> {
    let (_, _, field_name) = resolve_key(section_key)?;
    let loaded = config::load_config()?;
    let value = loaded
        .fields
        .get(&field_name)
        .cloned()
        .unwrap_or(Value::Null);
    outln!(io.out, "{}", get_text(&value))
}

/// Digits with optional single underscores between digits, as Python's
/// `int()`/`float()` accept them; returns the digits without underscores.
fn digits_with_underscores(text: &str) -> Option<String> {
    if text.is_empty() || text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        return None;
    }
    if !text.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    Some(text.replace('_', ""))
}

/// Python `int(raw)` for base-10 text (ASCII digits) within the i64 range
/// TOML can store.
pub(crate) fn parse_py_int(raw: &str) -> Option<i64> {
    let text = py_strip(raw);
    let (sign, body) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text.strip_prefix('+').unwrap_or(text)),
    };
    let digits = digits_with_underscores(body)?;
    format!("{sign}{digits}").parse().ok()
}

/// Python `float(raw)`: `inf`, `infinity` and `nan` in any case with an
/// optional sign, and a literal too large for a double is an infinity.
pub(crate) fn parse_py_float(raw: &str) -> std::result::Result<f64, &'static str> {
    let text = py_strip(raw);
    let unsigned = text
        .strip_prefix('-')
        .or_else(|| text.strip_prefix('+'))
        .unwrap_or(text);
    match unsigned.to_ascii_lowercase().as_str() {
        "inf" | "infinity" if text.starts_with('-') => return Ok(f64::NEG_INFINITY),
        "inf" | "infinity" => return Ok(f64::INFINITY),
        "nan" => return Ok(f64::NAN),
        _ => {}
    }
    // Split mantissa / exponent and validate underscores per digit group.
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(index) => (&unsigned[..index], Some(&unsigned[index + 1..])),
        None => (unsigned, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (mantissa, None),
    };
    let whole = if whole.is_empty() {
        String::new()
    } else {
        digits_with_underscores(whole).ok_or("invalid")?
    };
    let fraction = match fraction {
        Some("") => Some(String::new()),
        Some(part) => Some(digits_with_underscores(part).ok_or("invalid")?),
        None => None,
    };
    if whole.is_empty() && fraction.as_deref().unwrap_or("").is_empty() {
        return Err("invalid");
    }
    let exponent = match exponent {
        Some(part) => {
            let (sign, body) = match part.strip_prefix('-') {
                Some(rest) => ("-", rest),
                None => ("", part.strip_prefix('+').unwrap_or(part)),
            };
            Some(format!(
                "{sign}{}",
                digits_with_underscores(body).ok_or("invalid")?
            ))
        }
        None => None,
    };
    let sign = if text.starts_with('-') { "-" } else { "" };
    let mut normalized = format!("{sign}{}", if whole.is_empty() { "0" } else { &whole });
    if let Some(fraction) = fraction {
        normalized.push('.');
        normalized.push_str(if fraction.is_empty() { "0" } else { &fraction });
    }
    if let Some(exponent) = exponent {
        normalized.push('e');
        normalized.push_str(&exponent);
    }
    normalized.parse().map_err(|_| "invalid")
}

/// `float(raw)` as lf-core stores a float: a JSON number, or the marker for a
/// non-finite value.
fn coerce_float(raw: &str) -> Result<Value> {
    let Ok(value) = parse_py_float(raw) else {
        return fail(format!("invalid float: {}", pyfmt::str_repr(raw)));
    };
    if let Some(number) = serde_json::Number::from_f64(value) {
        return Ok(Value::Number(number));
    }
    let token = if value.is_nan() {
        "nan"
    } else if value > 0.0 {
        "inf"
    } else {
        "-inf"
    };
    Ok(json!({ FLOAT_MARKER: token }))
}

/// `localflow.cli._coerce_config_value`: read RAW as the type of the key's
/// current value.
pub(crate) fn coerce_value(current: &Value, raw: &str) -> Result<Value> {
    match current {
        Value::Bool(_) => match raw.to_lowercase().as_str() {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => fail("boolean values must be true or false"),
        },
        Value::Number(number) if number.is_i64() || number.is_u64() => match parse_py_int(raw) {
            Some(value) => Ok(json!(value)),
            None => fail(format!("invalid integer: {}", pyfmt::str_repr(raw))),
        },
        Value::Number(_) => coerce_float(raw),
        Value::Object(_) if non_finite_token(current).is_some() => coerce_float(raw),
        Value::Array(_) => Ok(Value::Array(
            raw.split(',')
                .map(py_strip)
                .filter(|item| !item.is_empty())
                .map(|item| Value::String(item.to_string()))
                .collect(),
        )),
        Value::Null => Ok(if raw.is_empty() {
            Value::Null
        } else {
            Value::String(raw.to_string())
        }),
        _ => Ok(Value::String(raw.to_string())),
    }
}

fn set(section_key: &str, raw_value: &str, io: &mut Io<'_>) -> Result<()> {
    let (section, key, field_name) = resolve_key(section_key)?;
    if section_key == "paste.method" && !config::PASTE_METHODS.contains(&raw_value) {
        return fail(format!(
            "invalid paste method {}; valid methods: {}",
            pyfmt::str_repr(raw_value),
            config::PASTE_METHODS.join(", ")
        ));
    }
    let current = config::load_config()?;
    let existing = current
        .fields
        .get(&field_name)
        .cloned()
        .unwrap_or(Value::Null);
    let value = coerce_value(&existing, raw_value)?;
    let mut values = serde_json::Map::new();
    values.insert(key, value);
    let mut update = serde_json::Map::new();
    update.insert(section, Value::Object(values));
    let updated = config::apply_config_update(&current, &Value::Object(update))?;
    let saved = config::save_config(&updated, None)?;
    outln!(io.out, "saved {}", saved.display())
}

fn migrate(io: &mut Io<'_>) -> Result<()> {
    match config::migrate_legacy_outcome(None)? {
        MigrationOutcome::MissingSource => outln!(io.out, "no legacy config found"),
        MigrationOutcome::Migrated { target, .. } => {
            outln!(io.out, "migrated legacy config to {}", target.display())
        }
        MigrationOutcome::Deferred { .. } => fail(format!(
            "legacy config not migrated: fireworks_api_key could not be stored in the keyring; \
             {} and {} were left unchanged. Set FIREWORKS_API_KEY in the environment (or fix \
             the keyring) and rerun `lf-rs config migrate`",
            config::try_legacy_config_path()?.display(),
            config::try_config_path()?.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::Arc;

    use lf_core::secrets::{self, FailingKeyring, KeyringBackend};

    use crate::testing::{run_cli, ENV_LOCK};

    /// Sets/removes variables and the keyring override; restores both on drop.
    struct Sandbox {
        saved: Vec<(&'static str, Option<OsString>)>,
        keyring: Option<Option<Arc<dyn KeyringBackend>>>,
        dir: tempfile::TempDir,
    }

    impl Sandbox {
        fn new(keyring: Arc<dyn KeyringBackend>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let names = [
                "HOME",
                "USERPROFILE",
                "LOCALFLOW_CONFIG",
                "FIREWORKS_API_KEY",
                "LOCALFLOW_FIREWORKS_API_KEY",
            ];
            let saved = names
                .iter()
                .map(|name| (*name, std::env::var_os(name)))
                .collect();
            std::fs::create_dir_all(dir.path().join("home")).unwrap();
            std::env::set_var("HOME", dir.path().join("home"));
            std::env::set_var("USERPROFILE", dir.path().join("home"));
            std::env::set_var("LOCALFLOW_CONFIG", dir.path().join("config.toml"));
            std::env::remove_var("FIREWORKS_API_KEY");
            std::env::remove_var("LOCALFLOW_FIREWORKS_API_KEY");
            let previous = secrets::set_keyring_backend(Some(keyring));
            Sandbox {
                saved,
                keyring: Some(previous),
                dir,
            }
        }

        fn legacy(&self) -> std::path::PathBuf {
            self.dir.path().join("home").join(".localflow.toml")
        }

        fn target(&self) -> std::path::PathBuf {
            self.dir.path().join("config.toml")
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            if let Some(previous) = self.keyring.take() {
                secrets::set_keyring_backend(previous);
            }
            secrets::reset_keyring_warning();
            for (name, value) in self.saved.drain(..) {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    #[test]
    fn migrate_reports_deferral_when_keyring_is_unavailable() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let sandbox = Sandbox::new(Arc::new(FailingKeyring("no backend".into())));
        let legacy_text = "fireworks_api_key = \"secret\"\nmodel_size = \"tiny\"\n";
        std::fs::write(sandbox.legacy(), legacy_text).unwrap();

        // No v2 target yet.
        let outcome = run_cli(&["config", "migrate"]);
        assert_eq!(outcome.code, 1, "{}", outcome.err);
        assert!(!outcome.out.contains("migrated"), "{}", outcome.out);
        assert!(outcome.err.starts_with("Error: legacy config not migrated"));
        assert!(outcome.err.contains("rerun"), "{}", outcome.err);
        assert!(!sandbox.target().exists());
        assert_eq!(
            std::fs::read_to_string(sandbox.legacy()).unwrap(),
            legacy_text
        );

        // An older v2 target already exists: still deferred, left unchanged.
        std::env::remove_var("FIREWORKS_API_KEY");
        let existing = "config_version = 2\n\n[stt]\nmodel = \"small\"\n";
        std::fs::write(sandbox.target(), existing).unwrap();
        let outcome = run_cli(&["config", "migrate"]);
        assert_eq!(outcome.code, 1, "{}", outcome.err);
        assert!(!outcome.out.contains("migrated"), "{}", outcome.out);
        assert!(outcome.err.starts_with("Error: legacy config not migrated"));
        assert_eq!(std::fs::read_to_string(sandbox.target()).unwrap(), existing);
        assert_eq!(
            std::fs::read_to_string(sandbox.legacy()).unwrap(),
            legacy_text
        );
    }

    #[test]
    fn migrate_success_and_missing_source_are_unchanged() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let sandbox = Sandbox::new(Arc::new(FailingKeyring("must not be used".into())));
        let missing = run_cli(&["config", "migrate"]);
        assert_eq!(
            (missing.code, missing.out.as_str()),
            (0, "no legacy config found\n")
        );
        assert!(missing.err.is_empty());
        std::fs::write(sandbox.legacy(), "model_size = \"tiny\"\n").unwrap();
        let migrated = run_cli(&["config", "migrate"]);
        assert_eq!(migrated.code, 0, "{}", migrated.err);
        assert_eq!(
            migrated.out,
            format!("migrated legacy config to {}\n", sandbox.target().display())
        );
        assert!(sandbox.target().exists());
        assert!(sandbox.legacy().exists());
    }

    #[test]
    fn coerce_follows_the_current_type() {
        assert_eq!(coerce_value(&json!(true), "FALSE").unwrap(), json!(false));
        assert_eq!(coerce_value(&json!(true), "True").unwrap(), json!(true));
        assert!(coerce_value(&json!(true), "yes").is_err());
        assert_eq!(coerce_value(&json!(1), " 1_200 ").unwrap(), json!(1200));
        assert_eq!(coerce_value(&json!(1), "-7").unwrap(), json!(-7));
        assert!(coerce_value(&json!(1), "1.5").is_err());
        assert!(coerce_value(&json!(1), "").is_err());
        assert!(coerce_value(&json!(1), "1__0").is_err());
        assert_eq!(coerce_value(&json!(-50.0), "-40").unwrap(), json!(-40.0));
        assert_eq!(coerce_value(&json!(-50.0), "1e2").unwrap(), json!(100.0));
        assert_eq!(coerce_value(&json!(-50.0), ".5").unwrap(), json!(0.5));
        assert_eq!(coerce_value(&json!(-50.0), "5.").unwrap(), json!(5.0));
        assert!(coerce_value(&json!(-50.0), "abc").is_err());
        assert_eq!(
            coerce_value(&json!(-50.0), "inf").unwrap(),
            json!({"$__float__": "inf"})
        );
        assert!(coerce_value(&json!(-50.0), ".").is_err());
        assert_eq!(
            coerce_value(&json!(["x"]), " a, ,b ,").unwrap(),
            json!(["a", "b"])
        );
        assert_eq!(coerce_value(&json!(["x"]), "").unwrap(), json!([]));
        assert_eq!(coerce_value(&Value::Null, "").unwrap(), Value::Null);
        assert_eq!(coerce_value(&Value::Null, "en").unwrap(), json!("en"));
        assert_eq!(coerce_value(&json!("s"), "").unwrap(), json!(""));
    }

    #[test]
    fn get_text_matches_python_rendering() {
        assert_eq!(get_text(&json!(["a", "é"])), "[\"a\", \"\\u00e9\"]");
        assert_eq!(get_text(&json!(false)), "false");
        assert_eq!(get_text(&Value::Null), "");
        assert_eq!(get_text(&json!(-50.0)), "-50.0");
        assert_eq!(get_text(&json!(8756)), "8756");
        assert_eq!(get_text(&json!("llama3.2:3b")), "llama3.2:3b");
    }

    /// lf-core's in-memory form of a non-finite float.
    fn non_finite(token: &str) -> Value {
        json!({ "$__float__": token })
    }

    const DBFS: &str = "dictation.silence_threshold_dbfs";

    #[test]
    fn coerce_reads_python_float_spellings_of_non_finite_values() {
        let current = json!(-50.0);
        for (raw, token) in [
            ("-inf", "-inf"),
            ("inf", "inf"),
            ("+inf", "inf"),
            ("Infinity", "inf"),
            (" -INFINITY\t", "-inf"),
            ("nan", "nan"),
            ("-nan", "nan"),
            ("+NaN", "nan"),
            ("1e999", "inf"),
            ("-1e999", "-inf"),
        ] {
            assert_eq!(
                coerce_value(&current, raw).unwrap(),
                non_finite(token),
                "{raw}"
            );
        }
        for raw in [
            "infinit",
            "infinityy",
            "in f",
            "--inf",
            "+-inf",
            "nan1",
            "inf_",
            "i_nf",
            "\u{221e}",
        ] {
            assert_eq!(
                coerce_value(&current, raw).unwrap_err().to_string(),
                format!("invalid float: {}", pyfmt::str_repr(raw))
            );
        }
        // A non-finite current value is a float too.
        for token in ["-inf", "inf", "nan"] {
            let current = non_finite(token);
            assert_eq!(coerce_value(&current, "-40").unwrap(), json!(-40.0));
            assert_eq!(coerce_value(&current, "-INF").unwrap(), non_finite("-inf"));
            assert_eq!(
                coerce_value(&current, "loud").unwrap_err().to_string(),
                "invalid float: 'loud'"
            );
        }
        // Integer, bool and string keys keep their own rules.
        assert_eq!(
            coerce_value(&json!(8756), "inf").unwrap_err().to_string(),
            "invalid integer: 'inf'"
        );
        assert_eq!(
            coerce_value(&json!(true), "nan").unwrap_err().to_string(),
            "boolean values must be true or false"
        );
        assert_eq!(coerce_value(&json!("s"), "-inf").unwrap(), json!("-inf"));
    }

    #[test]
    fn get_text_prints_non_finite_floats_like_python_str() {
        for token in ["-inf", "inf", "nan"] {
            assert_eq!(get_text(&non_finite(token)), token);
        }
    }

    #[test]
    fn set_writes_non_finite_floats_as_bare_toml_tokens() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let sandbox = Sandbox::new(Arc::new(FailingKeyring("must not be used".into())));
        for (raw, token) in [("-inf", "-inf"), ("+Infinity", "inf"), ("NaN", "nan")] {
            std::fs::write(sandbox.target(), "config_version = 2\n").unwrap();
            let saved = run_cli(&["config", "set", "--", DBFS, raw]);
            assert_eq!(saved.code, 0, "{raw}: {}", saved.err);
            assert_eq!(saved.out, format!("saved {}\n", sandbox.target().display()));
            let text = std::fs::read_to_string(sandbox.target())
                .unwrap()
                .replace("\r\n", "\n");
            assert!(
                text.contains(&format!("\nsilence_threshold_dbfs = {token}\n")),
                "{text}"
            );
            let shown = run_cli(&["config", "get", DBFS]);
            assert_eq!((shown.code, shown.out), (0, format!("{token}\n")));
        }
    }

    #[test]
    fn set_replaces_a_non_finite_float_with_a_finite_one() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let sandbox = Sandbox::new(Arc::new(FailingKeyring("must not be used".into())));
        for token in ["-inf", "inf", "nan"] {
            std::fs::write(
                sandbox.target(),
                format!("config_version = 2\n\n[dictation]\nsilence_threshold_dbfs = {token}\n"),
            )
            .unwrap();
            let saved = run_cli(&["config", "set", "--", DBFS, "-40"]);
            assert_eq!(saved.code, 0, "{token}: {}", saved.err);
            let text = std::fs::read_to_string(sandbox.target())
                .unwrap()
                .replace("\r\n", "\n");
            assert!(
                text.contains("\nsilence_threshold_dbfs = -40.0\n"),
                "{text}"
            );
            assert_eq!(run_cli(&["config", "get", DBFS]).out, "-40.0\n");
        }
    }

    #[test]
    fn set_still_refuses_non_finite_text_for_integer_and_bool_keys() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let sandbox = Sandbox::new(Arc::new(FailingKeyring("must not be used".into())));
        let before = "config_version = 2\n";
        std::fs::write(sandbox.target(), before).unwrap();
        for (key, raw, message) in [
            ("server.port", "inf", "Error: invalid integer: 'inf'\n"),
            ("server.port", "-nan", "Error: invalid integer: '-nan'\n"),
            (
                "hotkey.sounds",
                "-inf",
                "Error: boolean values must be true or false\n",
            ),
        ] {
            let refused = run_cli(&["config", "set", "--", key, raw]);
            assert_eq!(
                (refused.code, refused.out.as_str(), refused.err.as_str()),
                (1, "", message),
                "{key} {raw}"
            );
        }
        assert_eq!(std::fs::read_to_string(sandbox.target()).unwrap(), before);
    }
}
