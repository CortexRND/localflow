use std::env;
use std::io::IsTerminal;

use anyhow::Result;
use lf_core::config;
use lf_providers::pyfmt::py_repr;
use lf_server::api::{self, STT_IDS};
use lf_stt::{factory, model_storage, setup_downloads};
use serde_json::json;

use crate::args::{SttCommand, SttDevice};
#[cfg(test)]
use crate::richfmt::effective_width;
use crate::richfmt::{console_width, legacy_windows_console, Console};
use crate::{fail, outln, pyfmt, CliError, Io};

pub fn run(command: SttCommand, io: &mut Io<'_>) -> Result<()> {
    match command {
        SttCommand::List { json } => list(json, io),
        SttCommand::Use {
            provider,
            model,
            device,
        } => select(&provider, model, device, io),
        SttCommand::Download { model_id } => download(&model_id, io),
    }
}

fn unknown_provider(provider: &str, ids: &[&str]) -> String {
    py_repr(&format!(
        "unknown STT provider {}; valid ids: {}",
        py_repr(provider),
        ids.join(", ")
    ))
}

fn provider_ids() -> Vec<&'static str> {
    let mut ids = STT_IDS.to_vec();
    ids.sort_unstable();
    ids
}

fn provider_available(id: &str) -> bool {
    (id != "mlx-whisper" || cfg!(all(target_os = "macos", target_arch = "aarch64")))
        && factory::backend_available(id)
}

fn list(json_output: bool, io: &mut Io<'_>) -> Result<()> {
    let config = config::load_config()?;
    let provider = api::resolve_stt_provider(config.field_str("stt_backend").unwrap_or("auto"));
    let ids = provider_ids();
    let providers = ids
        .iter()
        .map(|&id| {
            json!({
                "id": id,
                "offline": true,
                "available": provider_available(id),
            })
        })
        .collect::<Vec<_>>();
    let mut selected = if STT_IDS.contains(&provider) {
        api::models(&config, "stt", provider, None)
    } else {
        json!({"models": [], "error": unknown_provider(provider, &ids)})
    };
    if json_output {
        let result = json!({
            "providers": providers,
            "models": selected["models"].take(),
            "error": selected["error"].take(),
        });
        return outln!(io.out, "{}", pyfmt::json_dumps(&result));
    }
    for provider in providers {
        let id = provider["id"].as_str().unwrap_or_default();
        let state = if provider["available"] == true {
            "available"
        } else {
            "unavailable"
        };
        outln!(io.out, "{id}: {state}")?;
    }
    if let Some(models) = selected["models"].as_array() {
        for model in models {
            let id = model["id"].as_str().unwrap_or_default();
            let label = model["label"].as_str().unwrap_or_default();
            outln!(io.out, "{id}: {label}")?;
        }
    }
    if let Some(error) = selected["error"].as_str().filter(|s| !s.is_empty()) {
        let console = Console::detect();
        write!(
            io.out,
            "{}",
            console.markup(&format!("[red]error:[/red] {error}"))
        )?;
    }
    Ok(())
}

fn select(provider: &str, model: Option<String>, device: SttDevice, io: &mut Io<'_>) -> Result<()> {
    let selected = api::resolve_stt_provider(provider);
    let ids = provider_ids();
    if !ids.contains(&selected) {
        return fail(unknown_provider(selected, &ids));
    }
    let config = config::load_config()?;
    let updated = config::apply_config_update(
        &config,
        &json!({"stt": {
            "provider": if provider == "mlx" { selected } else { provider },
            "model": model.as_deref().filter(|s| !s.is_empty()).or_else(|| config.field_str("model_size")),
            "device": match device {
                SttDevice::Auto => "auto",
                SttDevice::Cpu => "cpu",
                SttDevice::Cuda => "cuda",
            },
        }}),
    )?;
    outln!(
        io.out,
        "saved {}",
        config::save_config(&updated, None)?.display()
    )
}

fn download(model_id: &str, io: &mut Io<'_>) -> Result<()> {
    let native_target = if let Some(size) = model_id.strip_prefix("mlx-") {
        if model_storage::mlx_repo(size).is_none() {
            return fail(format!("unknown speech model: {model_id}"));
        }
        if !factory::backend_available("mlx-whisper") {
            return fail("mlx-whisper runtime is not compiled into this build.");
        }
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return fail(format!("{model_id} is only available on Apple Silicon."));
        }
        setup_downloads::native_model("whisper-cpp", size).map_err(CliError::Failed)?
    } else if model_id == "parakeet-v2" {
        if !factory::backend_available("parakeet") {
            return fail("parakeet runtime is not compiled into this build.");
        }
        setup_downloads::native_model("parakeet-onnx", "parakeet").map_err(CliError::Failed)?
    } else if let Some(size) = model_id.strip_prefix("fw-") {
        if model_storage::whisper_cpp_file(size).is_none() {
            if model_storage::python_catalog_repo(model_id).is_some() {
                return fail(format!(
                    "{model_id} has no native whisper.cpp model; choose tiny, base, small, medium, large-v3, or large-v3-turbo."
                ));
            }
            return fail(format!("unknown speech model: {model_id}"));
        }
        if !factory::backend_available("whisper-cpp") {
            return fail("whisper-cpp runtime is not compiled into this build.");
        }
        setup_downloads::native_model("whisper-cpp", size).map_err(CliError::Failed)?
    } else {
        return fail(format!("unknown speech model: {model_id}"));
    };
    let endpoint = env::var("HF_ENDPOINT").unwrap_or_else(|_| "https://huggingface.co".into());
    let cache = model_storage::hf_hub_cache(None);
    let mut progress = None;
    let terminal = std::io::stdout().is_terminal();
    let ascii = legacy_windows_console();
    let width = console_width(ascii);
    let on_progress = |done, total| {
        progress = Some((done, total));
        if terminal {
            let _ = write!(
                io.out,
                "\r\x1b[2K{}",
                progress_line(model_id, progress, width, ascii)
            );
            let _ = io.out.flush();
        }
    };
    let result = setup_downloads::download_native_model(
        &native_target,
        &cache,
        &endpoint,
        on_progress,
        ctrl_c(),
    );
    if terminal && progress.is_some() {
        write!(io.out, "\r\x1b[2K")?;
    }
    outln!(
        io.out,
        "{}",
        progress_line(model_id, progress, width, ascii)
    )?;
    if result
        .as_ref()
        .is_err_and(|error| error == setup_downloads::INTERRUPTED)
    {
        outln!(io.err)?;
        outln!(io.err, "Aborted!")?;
        return Err(CliError::Exit(1).into());
    }
    if let Err(error) = result {
        let lower = error.to_lowercase();
        let message: String = if [
            "connect",
            "timed out",
            "network",
            "reconstruction",
            "operation timed out",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
        {
            "Network problem while downloading — check your connection, then Retry.".into()
        } else {
            error
                .lines()
                .next()
                .unwrap_or("DownloadError")
                .trim()
                .chars()
                .take(140)
                .collect()
        };
        return fail(message);
    }
    outln!(io.out, "downloaded {model_id}")
}

/// Resolves on Ctrl+C. The handler is registered on first poll by `stt
/// download`'s transfer, so other commands keep the default Ctrl+C behavior.
/// If registration fails the default handler is still in place and this
/// never resolves.
async fn ctrl_c() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn progress_line(
    model_id: &str,
    progress: Option<(u64, u64)>,
    width: usize,
    ascii: bool,
) -> String {
    let title = format!("Downloading {model_id}");
    let (fraction, detail, remaining) = match progress {
        Some((done, total)) => (
            (done.min(total) as f64) / (total as f64),
            format!(
                "{:.0}/{:.0} MB",
                (done as f64) / 1_000_000.,
                (total as f64) / 1_000_000.
            ),
            if done >= total { "0:00:00" } else { "-:--:--" },
        ),
        None => (0., String::new(), "-:--:--"),
    };
    let width = width
        .saturating_sub(title.len() + detail.len() + 4 + remaining.len() + 4)
        .min(40);
    let half_cells = (fraction * width as f64 * 2.).round_ties_even() as usize;
    let full = half_cells / 2;
    let half = half_cells % 2;
    let (bar, half_bar) = if ascii { ("-", " ") } else { ("━", "╸") };
    let bar = format!(
        "{}{}{}",
        bar.repeat(full),
        half_bar.repeat(half),
        " ".repeat(width - full - half)
    );
    let percent = (fraction * 100.).round_ties_even() as u8;
    format!("{title} {bar} {percent:>3}% {detail} {remaining}")
}

#[cfg(test)]
mod tests {
    use super::{effective_width, progress_line, provider_available, provider_ids};

    #[test]
    fn native_stt_providers_match_compiled_backends() {
        assert_eq!(
            provider_ids(),
            ["faster-whisper", "mlx-whisper", "parakeet"]
        );
        assert_eq!(
            provider_available("faster-whisper"),
            lf_stt::factory::backend_available("faster-whisper")
        );
        assert_eq!(
            provider_available("parakeet"),
            lf_stt::factory::backend_available("parakeet")
        );
        assert_eq!(
            provider_available("mlx-whisper"),
            cfg!(all(target_os = "macos", target_arch = "aarch64"))
                && lf_stt::factory::backend_available("mlx-whisper")
        );
    }

    #[test]
    fn legacy_windows_reserves_last_column_like_rich() {
        assert_eq!(effective_width(Some(80), false), 80);
        assert_eq!(effective_width(None, false), 80);
        assert_eq!(effective_width(Some(80), true), 79);
        assert_eq!(effective_width(None, true), 79);
        assert_eq!(
            progress_line(
                "fw-tiny",
                Some((1, 1)),
                effective_width(Some(80), true),
                true
            ),
            format!("Downloading fw-tiny {} 100% 0/0 MB 0:00:00", "-".repeat(39))
        );
        assert_eq!(
            progress_line(
                "fw-tiny",
                Some((1, 1)),
                effective_width(Some(80), false),
                false
            ),
            format!("Downloading fw-tiny {} 100% 0/0 MB 0:00:00", "━".repeat(40))
        );
    }

    #[test]
    fn progress_bar_uses_rich_ascii_glyphs_on_legacy_windows() {
        let progress = Some((1, 16));
        let rest = " ".repeat(37);
        assert_eq!(
            progress_line("m", progress, 80, false),
            format!("Downloading m ━━╸{rest}   6% 0/0 MB -:--:--")
        );
        assert_eq!(
            progress_line("m", progress, 80, true),
            format!("Downloading m -- {rest}   6% 0/0 MB -:--:--")
        );
    }
}
