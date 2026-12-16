//! `speakers status|download|list|enroll|rename|forget|export`: speaker-label
//! model management and enrolled voiceprint commands. Every voiceprint command
//! goes through the local server, the single writer of the registry. Raw audio
//! uploads and the export only go to a loopback server, never through an
//! environment proxy, and never follow a redirect. Model downloads verify
//! pinned sizes and SHA-256 digests into the Hugging Face hub cache layout.

use std::{
    fs,
    io::{Read, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use lf_core::{config, symbols::pycompat as py};
use lf_diarize::models::{self as diar_models, DiarModel, DIAR_MODELS};
use lf_meetings::speakers::{self as data, bundle};
use reqwest::Method;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::args::SpeakersCommand;
use crate::cmd_meeting::{self, answer, connected, error_detail, segment, send, Errors};
use crate::cmd_status::{client_host, TOKEN_HEADER};
use crate::pyfmt::value_str;
use crate::richfmt::Console;
use crate::{usage, CliError, Io};

/// `cli.MAX_ENROLL_UPLOAD_BYTES` (= the server's upload cap).
const MAX_ENROLL_UPLOAD_BYTES: u64 = 25 * 1024 * 1024;

/// `click.echo(f"error: {message}", err=True); sys.exit(1)`.
fn exit_with<T>(io: &mut Io<'_>, message: &str) -> Result<T> {
    writeln!(io.err, "error: {message}")?;
    Err(CliError::Exit(1).into())
}

pub(crate) fn run(command: SpeakersCommand, io: &mut Io<'_>) -> Result<()> {
    let console = Console::detect();
    match command {
        SpeakersCommand::Status { json } => status(json, io),
        SpeakersCommand::Download => download(io),
        SpeakersCommand::List { json } => {
            let out = send(
                io,
                &console,
                Method::GET,
                "/api/speakers",
                None,
                Errors::Stderr,
            )?;
            if json {
                writeln!(io.out, "{}", py::json_dumps(&out, None, true))?;
                return Ok(());
            }
            let current = match out.get("embedder") {
                Some(embedder) => embedder.as_str().map(str::to_owned),
                None => {
                    let config = config::load_config()?;
                    data::registry::embedder_id_for_backend(
                        config.field_str("diarization_backend").unwrap_or_default(),
                    )
                    .map(str::to_owned)
                }
            };
            let rows = out["speakers"].as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                writeln!(io.out, "no enrolled speakers")?;
                return Ok(());
            }
            for s in rows {
                let mut line = format!(
                    "{}\t{}\t{}\t{}",
                    value_str(&s["name"]),
                    value_str(&s["samples"]),
                    value_str(&s["created"]),
                    value_str(&s["model_id"])
                );
                if s["model_id"].as_str() != current.as_deref() {
                    line.push_str("\tneeds re-enrollment (different voice model)");
                }
                writeln!(io.out, "{line}")?;
            }
            Ok(())
        }
        SpeakersCommand::Enroll {
            name,
            meeting_id,
            speaker_id,
            file,
            record,
        } => {
            let sources = [meeting_id.is_some(), file.is_some(), record.is_some()];
            if sources.iter().filter(|&&s| s).count() != 1 {
                return usage("use exactly one of --from-meeting, --file or --record");
            }
            if meeting_id.is_some() != speaker_id.is_some() {
                return usage("--speaker goes with --from-meeting (and is required by it)");
            }
            if let Some(file) = &file {
                // click.Path(exists=True, dir_okay=False)
                if !file.exists() {
                    return usage(format!(
                        "Invalid value for '--file': File {} does not exist.",
                        py::repr_str(&file.to_string_lossy())
                    ));
                }
                if file.is_dir() {
                    return usage(format!(
                        "Invalid value for '--file': File {} is a directory.",
                        py::repr_str(&file.to_string_lossy())
                    ));
                }
            }
            let out = if let Some(meeting_id) = meeting_id {
                let body =
                    json!({"name": name, "meeting_id": meeting_id, "speaker_id": speaker_id});
                cmd_meeting::mutate(io, &console, Method::POST, "/api/speakers", Some(&body))?
            } else {
                // Refuse a remote server before reading or recording any audio.
                let base = local_base(io)?;
                let (audio, filename) = match (&file, record) {
                    (Some(file), _) => {
                        if std::fs::metadata(file)?.len() > MAX_ENROLL_UPLOAD_BYTES {
                            exit_with(io, "audio file is larger than 25 MB")?;
                        }
                        let name = file
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "audio".into());
                        (std::fs::read(file)?, name)
                    }
                    (None, Some(seconds)) => (record_voice(io, seconds)?, "recording.wav".into()),
                    (None, None) => unreachable!("one source was checked above"),
                };
                let form = Form::new(&name, &filename, audio);
                local_send(
                    io,
                    &console,
                    &base,
                    Method::POST,
                    "/api/speakers",
                    Some(form),
                )?
                .1
            };
            writeln!(io.out, "enrolled {}", value_str(&out["name"]))?;
            Ok(())
        }
        SpeakersCommand::Rename { old, new } => {
            let path = format!("/api/speakers/{}", segment(&old, "NAME_OR_ID")?);
            let body = json!({"name": new});
            let out = cmd_meeting::mutate(io, &console, Method::PATCH, &path, Some(&body))?;
            writeln!(io.out, "renamed to {}", value_str(&out["name"]))?;
            Ok(())
        }
        SpeakersCommand::Forget { name_or_id, all } => {
            if all == name_or_id.is_some() {
                return usage("pass a NAME_OR_ID or --all");
            }
            // Only --all may address the bulk `DELETE /api/speakers`.
            let path = match &name_or_id {
                Some(reference) => format!("/api/speakers/{}", segment(reference, "NAME_OR_ID")?),
                None => "/api/speakers".into(),
            };
            let out = cmd_meeting::mutate(io, &console, Method::DELETE, &path, None)?;
            let forgotten = out.get("forgotten").cloned().unwrap_or(json!(0));
            writeln!(io.out, "forgot {} speaker(s)", value_str(&forgotten))?;
            Ok(())
        }
        SpeakersCommand::Export { directory } => export(io, &console, &directory),
    }
}

/// `speakers status`: local and offline (no server).
fn status(as_json: bool, io: &mut Io<'_>) -> Result<()> {
    let config = config::load_config()?;
    let info = data::diarization_status(&lf_stt::model_storage::hf_hub_cache(None), &config);
    if as_json {
        writeln!(io.out, "{}", py::json_dumps(&info, None, true))?;
        return Ok(());
    }
    if info["models_ready"] == true {
        writeln!(io.out, "models: ready")?;
    } else {
        writeln!(io.out, "models: not ready — {}", value_str(&info["reason"]))?;
    }
    for model in info["models"].as_array().into_iter().flatten() {
        let state = if model["ready"] == true {
            "verified".to_string()
        } else {
            value_str(&model["reason"])
        };
        writeln!(io.out, "{}: {state}", value_str(&model["id"]))?;
    }
    let installed = if info["extra_installed"] == true {
        "installed"
    } else {
        "not installed"
    };
    writeln!(io.out, "runtime (sherpa-onnx): {installed}")?;
    for name in data::FLAG_NAMES {
        writeln!(io.out, "{name}: {}", info[name] == true)?;
    }
    if info["models_ready"] != true {
        writeln!(io.out, "download: run `lf speakers download`")?;
    }
    Ok(())
}

/// `speakers download`: download and verify all pinned diarization models into
/// the Hugging Face hub cache layout.
fn download(io: &mut Io<'_>) -> Result<()> {
    let cache = lf_stt::model_storage::hf_hub_cache(None);
    let endpoint = std::env::var("HF_ENDPOINT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://huggingface.co".to_string());
    if let Err(error) = download_models(&cache, &endpoint, &DIAR_MODELS, io) {
        return exit_with(io, &error);
    }
    Ok(())
}

fn hf_offline_mode() -> bool {
    let value = std::env::var_os("HF_HUB_OFFLINE")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("TRANSFORMERS_OFFLINE"));
    value.is_some_and(|value| {
        matches!(
            value.to_string_lossy().to_uppercase().as_str(),
            "1" | "ON" | "YES" | "TRUE"
        )
    })
}

fn build_download_client(endpoint: &str) -> Result<reqwest::blocking::Client, String> {
    let is_loopback = reqwest::Url::parse(endpoint)
        .ok()
        .and_then(|url| url.host_str().map(loopback_host))
        .unwrap_or(false);
    let mut builder = reqwest::blocking::Client::builder().timeout(Duration::from_secs(600));
    if is_loopback {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|error| format!("could not initialize HTTP client: {error}"))
}

fn download_models(
    cache: &Path,
    endpoint: &str,
    models: &[DiarModel],
    io: &mut Io<'_>,
) -> Result<(), String> {
    let endpoint = endpoint.trim_end_matches('/');
    let mut client: Option<reqwest::blocking::Client> = None;
    let token = std::env::var("HF_TOKEN")
        .ok()
        .filter(|value| !value.is_empty());

    for model in models {
        if let Ok(path) = diar_models::verified_path(cache, model) {
            let _ = writeln!(
                io.out,
                "{}: already downloaded ({})",
                model.id,
                path.display()
            );
            continue;
        }
        if hf_offline_mode() {
            return Err(format!(
                "cannot download {}: HF_HUB_OFFLINE is enabled",
                model.id
            ));
        }
        let http = match &client {
            Some(http) => http,
            None => client.insert(build_download_client(endpoint)?),
        };
        let url = format!(
            "{endpoint}/{}/resolve/{}/{}",
            model.repo, model.revision, model.filename
        );
        let folder = diar_models::repo_folder(cache, model);
        let blobs = folder.join("blobs");
        let snapshot_dir = folder.join("snapshots").join(model.revision);
        fs::create_dir_all(&blobs)
            .map_err(|error| format!("could not create {}: {error}", blobs.display()))?;
        fs::create_dir_all(&snapshot_dir)
            .map_err(|error| format!("could not create {}: {error}", snapshot_dir.display()))?;

        let mut request = http.get(&url);
        if let Some(token) = &token {
            request = request.bearer_auth(token);
        }
        let mut response = request
            .send()
            .map_err(|error| format!("download failed for {}: {error}", model.id))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "download failed for {}: HTTP {} for {url}",
                model.id,
                status.as_u16()
            ));
        }

        let mut temporary = tempfile::NamedTempFile::new_in(&blobs)
            .map_err(|error| format!("could not create temp file for {}: {error}", model.id))?;
        let mut digest = Sha256::new();
        let mut written = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = response
                .read(&mut buffer)
                .map_err(|error| format!("download interrupted for {}: {error}", model.id))?;
            if read == 0 {
                break;
            }
            written = written
                .checked_add(read as u64)
                .ok_or_else(|| format!("download size overflow for {}", model.id))?;
            if written > model.size_bytes {
                return Err(format!(
                    "{} size mismatch: expected {} bytes, received more than {} bytes",
                    model.filename, model.size_bytes, model.size_bytes
                ));
            }
            temporary
                .write_all(&buffer[..read])
                .map_err(|error| format!("could not write {}: {error}", model.filename))?;
            digest.update(&buffer[..read]);
        }
        if written != model.size_bytes {
            return Err(format!(
                "{} size mismatch: expected {} bytes, got {written} bytes",
                model.filename, model.size_bytes
            ));
        }
        let hex: String = digest
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if hex != model.sha256 {
            return Err(format!(
                "{} SHA-256 mismatch: expected {}, got {hex}",
                model.filename, model.sha256
            ));
        }
        temporary
            .as_file()
            .sync_all()
            .map_err(|error| format!("could not sync {}: {error}", model.filename))?;

        let blob = blobs.join(model.sha256);
        temporary
            .persist(&blob)
            .map_err(|error| format!("could not save {}: {}", blob.display(), error.error))?;

        let pointer = diar_models::model_path(cache, model);
        link_snapshot_blob(&blob, &pointer, model.sha256)
            .map_err(|error| format!("could not link {}: {error}", pointer.display()))?;

        let verified = diar_models::verified_path(cache, model)?;
        let _ = writeln!(io.out, "{}: downloaded ({})", model.id, verified.display());
    }
    Ok(())
}

fn link_snapshot_blob(blob: &Path, pointer: &Path, sha256: &str) -> std::io::Result<()> {
    if fs::symlink_metadata(pointer).is_ok() {
        fs::remove_file(pointer)?;
    }
    #[cfg(unix)]
    {
        let _ = blob;
        std::os::unix::fs::symlink(format!("../../blobs/{sha256}"), pointer)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(format!("..\\..\\blobs\\{sha256}"), pointer)
            .or_else(|_| fs::hard_link(blob, pointer))
            .or_else(|_| fs::copy(blob, pointer).map(|_| ()))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = sha256;
        fs::hard_link(blob, pointer).or_else(|_| fs::copy(blob, pointer).map(|_| ()))
    }
}

/// The URL's host is `localhost` or a loopback IP literal.
fn loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// `_local_base`: the server URL when the configured server is on this
/// computer (`localhost` becomes the `127.0.0.1` literal); else exit 1.
fn local_base(io: &mut Io<'_>) -> Result<String> {
    const REMOTE: &str = "voice audio and exports only go to a LocalFlow server on this \
                          computer (server_host is not a loopback address)";
    if let Some(url) = io.server_url.clone() {
        let local = reqwest::Url::parse(&url)
            .ok()
            .and_then(|u| u.host_str().map(loopback_host))
            .unwrap_or(false);
        if !local {
            exit_with(io, REMOTE)?;
        }
        return Ok(url);
    }
    let config = config::load_config()?;
    let mut host = client_host(config.fields.get("server_host").unwrap_or(&Value::Null));
    if host.eq_ignore_ascii_case("localhost") {
        host = "127.0.0.1".into();
    }
    if !host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        exit_with(io, REMOTE)?;
    }
    Ok(crate::cmd_status::base_url(
        &json!(host),
        config.fields.get("server_port").unwrap_or(&Value::Null),
    ))
}

/// A `multipart/form-data` body with a `name` field and one `file` upload,
/// as `requests` sends `data={"name": …}, files={"file": (…)}`.
struct Form {
    boundary: String,
    body: Vec<u8>,
}
impl Form {
    fn new(name: &str, filename: &str, data: Vec<u8>) -> Self {
        let boundary = lf_core::compact_uuid_v4();
        // HTML5 form escaping of the quoted file name (as urllib3 does).
        let filename = filename
            .replace('"', "%22")
            .replace('\r', "%0D")
            .replace('\n', "%0A");
        let mut body = Vec::with_capacity(data.len() + 512);
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\n{name}\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
                 Content-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        Self { boundary, body }
    }
}

/// `_local_send`: no environment proxy, no redirects (a 3xx is refused).
fn local_send(
    io: &mut Io<'_>,
    console: &Console,
    base: &str,
    method: Method,
    path: &str,
    form: Option<Form>,
) -> Result<(Vec<u8>, Value)> {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(600))
        .build()?;
    let mut request = client.request(method, format!("{base}{path}"));
    if let Some(token) = cmd_meeting::token()? {
        request = request.header(TOKEN_HEADER, token);
    }
    if let Some(form) = form {
        request = request
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={}", form.boundary),
            )
            .body(form.body);
    }
    let response = connected(io, console, request.send())?;
    let status = response.status();
    cmd_meeting::refuse_redirect(io, console, status)?;
    let is_json = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|t| t.starts_with("application/json"));
    // Bounded: a valid export is at most 64 MiB.
    let mut body = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(response, bundle::MAX_EXPORT_BYTES as u64 + 1),
        &mut body,
    )?;
    if !status.is_success() {
        let detail = error_detail(status, &String::from_utf8_lossy(&body));
        write!(
            io.out,
            "{}",
            console.markup(&format!("[red]error:[/red] {detail}"))
        )?;
        return Err(CliError::Exit(1).into());
    }
    let value = if is_json {
        answer(
            io,
            console,
            status,
            &String::from_utf8_lossy(&body),
            Errors::Console,
        )?
    } else {
        Value::Null
    };
    Ok((body, value))
}

/// `_inside_vault`: the target (as given or resolved) is the vault or inside
/// it; anything undeterminable counts as inside.
fn inside_vault(target: &Path) -> bool {
    let Ok(config) = config::load_config() else {
        return true;
    };
    let vault = config.field_str("vault_path").unwrap_or_default();
    if vault.is_empty() {
        return false;
    }
    let Ok(vault) = lf_core::home::expand_user(Path::new(vault)) else {
        return true;
    };
    let absolute = |p: &Path| -> Option<PathBuf> {
        if p.is_absolute() {
            Some(p.to_path_buf())
        } else {
            std::env::current_dir().ok().map(|d| d.join(p))
        }
    };
    let resolved = |p: &Path| -> Option<PathBuf> {
        // Python's non-strict resolve: the longest existing ancestor, resolved.
        let p = absolute(p)?;
        let mut existing = p.as_path();
        let mut rest = Vec::new();
        while !existing.exists() {
            rest.push(existing.file_name()?.to_owned());
            existing = existing.parent()?;
        }
        let mut out = std::fs::canonicalize(existing).ok()?;
        out.extend(rest.iter().rev());
        Some(out)
    };
    let (Some(ta), Some(tr), Some(va), Some(vr)) = (
        absolute(target),
        resolved(target),
        absolute(&vault),
        resolved(&vault),
    ) else {
        return true;
    };
    [&ta, &tr]
        .iter()
        .any(|t| [&va, &vr].iter().any(|v| t.starts_with(v)))
}

fn export(io: &mut Io<'_>, console: &Console, directory: &Path) -> Result<()> {
    let target = lf_core::home::expand_user(directory).unwrap_or_else(|_| directory.to_path_buf());
    if inside_vault(&target) {
        return exit_with(io, "don't export voiceprints into the Obsidian vault");
    }
    if target.exists()
        && (!target.is_dir()
            || std::fs::read_dir(&target)
                .map(|mut d| d.next().is_some())
                .unwrap_or(true))
    {
        return exit_with(io, "the export folder must be new or empty");
    }
    let base = local_base(io)?;
    let (zip, _) = local_send(
        io,
        console,
        &base,
        Method::GET,
        "/api/speakers/export",
        None,
    )?;
    match bundle::write_bundle(&zip, &target) {
        Ok((dir, count)) => {
            writeln!(io.out, "exported {count} speaker(s) to {}", dir.display())?;
            writeln!(io.out, "These files are voiceprints. Keep them private.")?;
            Ok(())
        }
        Err(data::RegistryError::Io(_)) => exit_with(io, "could not write"),
        Err(error) => exit_with(io, &error.to_string()),
    }
}

/// `_record_voice`: `seconds` of the configured microphone as a 16-bit PCM
/// mono WAV (16 kHz), held in memory only.
fn record_voice(io: &mut Io<'_>, seconds: u32) -> Result<Vec<u8>> {
    use lf_meetings::{
        system_audio::{CpalSource, SAMPLE_RATE},
        AudioSource,
    };
    use std::sync::{Arc, Mutex};
    let config = config::load_config()?;
    let samples = Arc::new(Mutex::new(Vec::<f32>::new()));
    let sink = samples.clone();
    let mut mic = match CpalSource::microphone_named(config.field_str("input_device")) {
        Ok(mic) => mic,
        Err(error) => return exit_with(io, &format!("could not open the microphone: {error}")),
    };
    if let Err(error) = mic.start(Arc::new(move |audio: Vec<f32>| {
        sink.lock().unwrap_or_else(|e| e.into_inner()).extend(audio)
    })) {
        return exit_with(io, &format!("could not open the microphone: {error}"));
    }
    if io.terminal {
        let _ = writeln!(io.err, "recording {seconds}s — speak normally…");
    }
    std::thread::sleep(Duration::from_secs(u64::from(seconds)));
    let _ = mic.stop();
    drop(mic);
    let audio = std::mem::take(&mut *samples.lock().unwrap_or_else(|e| e.into_inner()));
    if audio.is_empty() {
        exit_with(io, "nothing was recorded")?;
    }
    Ok(wav_bytes(&audio, SAMPLE_RATE))
}

/// `_wav_bytes`: 16-bit PCM mono WAV.
fn wav_bytes(audio: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_len = (audio.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + audio.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for sample in audio {
        out.extend_from_slice(&((sample.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_16_bit_mono_pcm() {
        let wav = wav_bytes(&[0.0, 1.0, -1.0, 2.0], 16_000);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36 + 8);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        let samples: Vec<i16> = wav[44..]
            .chunks(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(samples, [0, 32767, -32767, 32767]);
    }

    #[test]
    fn only_loopback_hosts_are_local() {
        for host in ["127.0.0.1", "localhost", "[::1]", "127.9.9.9"] {
            assert!(loopback_host(host), "{host}");
        }
        for host in ["192.168.1.2", "example.com", "0.0.0.0", "127.1"] {
            assert!(!loopback_host(host), "{host}");
        }
    }

    mod download_tests {
        use std::collections::HashMap;
        use std::io::{BufRead, BufReader, Cursor, Write};
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use std::thread;

        use super::*;
        use crate::testing::FakeClipboard;

        fn sha256_hex(bytes: &[u8]) -> &'static str {
            let hex: String = Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            Box::leak(hex.into_boxed_str())
        }

        fn synthetic_model(id: &'static str, filename: &'static str, bytes: &[u8]) -> DiarModel {
            DiarModel {
                id,
                repo: "org/test-diar",
                revision: "0123456789abcdef0123456789abcdef01234567",
                filename,
                sha256: sha256_hex(bytes),
                size_bytes: bytes.len() as u64,
                label: "Test model",
                licence: "MIT",
                match_threshold: None,
            }
        }

        struct LoopbackHub {
            endpoint: String,
            hits: Arc<AtomicUsize>,
        }

        impl LoopbackHub {
            fn start(routes: HashMap<String, (u16, Vec<u8>)>, expected_requests: usize) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let hits = Arc::new(AtomicUsize::new(0));
                let hits_bg = hits.clone();
                thread::spawn(move || {
                    for _ in 0..expected_requests {
                        let Ok((mut stream, _)) = listener.accept() else {
                            break;
                        };
                        hits_bg.fetch_add(1, Ordering::SeqCst);
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut request_line = String::new();
                        if reader.read_line(&mut request_line).is_err() {
                            break;
                        }
                        // Drain request headers.
                        loop {
                            let mut header = String::new();
                            match reader.read_line(&mut header) {
                                Ok(0) | Err(_) => break,
                                Ok(_) if header == "\r\n" || header == "\n" => break,
                                Ok(_) => {}
                            }
                        }
                        let path = request_line.split_whitespace().nth(1).unwrap_or("");
                        let (code, body) = routes
                            .get(path)
                            .cloned()
                            .unwrap_or_else(|| (404, b"not found".to_vec()));
                        let reason = match code {
                            200 => "OK",
                            404 => "Not Found",
                            500 => "Internal Server Error",
                            _ => "Error",
                        };
                        let response = format!(
                            "HTTP/1.1 {code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    }
                });
                Self {
                    endpoint: format!("http://{addr}"),
                    hits,
                }
            }
        }

        fn run_download(
            cache: &Path,
            endpoint: &str,
            models: &[DiarModel],
        ) -> (Result<(), String>, String) {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let mut input = Cursor::new(Vec::<u8>::new());
            let mut clipboard = FakeClipboard::default();
            let mut io = Io {
                out: &mut out,
                err: &mut err,
                input: &mut input,
                clipboard: &mut clipboard,
                server_url: None,
                terminal: false,
            };
            let result = download_models(cache, endpoint, models, &mut io);
            (result, String::from_utf8(out).unwrap())
        }

        #[test]
        fn download_verifies_creates_hf_layout_and_skips_when_already_verified() {
            let cache = tempfile::tempdir().unwrap();
            let seg_bytes = b"segmentation-onnx-bytes";
            let emb_bytes = b"embedding-onnx-bytes-longer";
            let seg = synthetic_model("seg", "model.onnx", seg_bytes);
            let emb = synthetic_model("emb", "embed.onnx", emb_bytes);
            let models = [seg, emb];

            let mut routes = HashMap::new();
            for (model, bytes) in [(&seg, seg_bytes.as_slice()), (&emb, emb_bytes.as_slice())] {
                routes.insert(
                    format!(
                        "/{}/resolve/{}/{}",
                        model.repo, model.revision, model.filename
                    ),
                    (200, bytes.to_vec()),
                );
            }
            let hub = LoopbackHub::start(routes, 3);

            // First run downloads both models and verifies end-to-end.
            let (res, out) = run_download(cache.path(), &hub.endpoint, &models);
            assert_eq!(res, Ok(()));
            assert_eq!(hub.hits.load(Ordering::SeqCst), 2);
            assert!(out.contains("seg: downloaded"));
            assert!(out.contains("emb: downloaded"));
            for model in &models {
                let verified = diar_models::verified_path(cache.path(), model).unwrap();
                assert_eq!(verified, diar_models::model_path(cache.path(), model));
                #[cfg(unix)]
                {
                    let target = fs::read_link(&verified).unwrap();
                    assert_eq!(
                        target,
                        PathBuf::from(format!("../../blobs/{}", model.sha256))
                    );
                }
            }

            // Second run is idempotent and makes zero HTTP requests.
            let (res, out) = run_download(cache.path(), &hub.endpoint, &models);
            assert_eq!(res, Ok(()));
            assert_eq!(hub.hits.load(Ordering::SeqCst), 2);
            assert!(out.contains("seg: already downloaded"));
            assert!(out.contains("emb: already downloaded"));

            // Corrupting a blob triggers a repair re-download on the next run.
            let seg_blob = diar_models::repo_folder(cache.path(), &seg)
                .join("blobs")
                .join(seg.sha256);
            fs::write(&seg_blob, b"corrupted-bytes-of-diff").unwrap();
            assert!(diar_models::verified_path(cache.path(), &seg).is_err());
            let (res, _) = run_download(cache.path(), &hub.endpoint, &models);
            assert_eq!(res, Ok(()));
            assert_eq!(hub.hits.load(Ordering::SeqCst), 3);
            assert!(diar_models::verified_path(cache.path(), &seg).is_ok());
        }

        #[test]
        fn download_rejects_sha256_mismatch_without_leaving_corrupt_blob() {
            let cache = tempfile::tempdir().unwrap();
            let expected = b"good-weights";
            let model = synthetic_model("seg", "model.onnx", expected);
            let mut routes = HashMap::new();
            routes.insert(
                format!(
                    "/{}/resolve/{}/{}",
                    model.repo, model.revision, model.filename
                ),
                // Same byte length as expected, different SHA-256.
                (200, b"evil-weights".to_vec()),
            );
            let hub = LoopbackHub::start(routes, 1);

            let (res, _) = run_download(cache.path(), &hub.endpoint, &[model]);
            let error = res.unwrap_err();
            assert!(error.contains("SHA-256 mismatch"), "{error}");

            let folder = diar_models::repo_folder(cache.path(), &model);
            let blob = folder.join("blobs").join(model.sha256);
            assert!(!blob.exists(), "corrupt blob must not be persisted");
            assert!(!diar_models::model_path(cache.path(), &model).exists());
            assert_eq!(
                fs::read_dir(folder.join("blobs")).unwrap().count(),
                0,
                "temp file must be removed on failure"
            );
        }

        #[test]
        fn download_reports_http_error_status_and_leaves_no_files() {
            let cache = tempfile::tempdir().unwrap();
            let model = synthetic_model("seg", "model.onnx", b"weights");
            let mut routes = HashMap::new();
            routes.insert(
                format!(
                    "/{}/resolve/{}/{}",
                    model.repo, model.revision, model.filename
                ),
                (500, b"boom".to_vec()),
            );
            let hub = LoopbackHub::start(routes, 1);

            let (res, _) = run_download(cache.path(), &hub.endpoint, &[model]);
            let error = res.unwrap_err();
            assert!(error.contains("HTTP 500"), "{error}");

            let folder = diar_models::repo_folder(cache.path(), &model);
            assert!(!folder.join("blobs").join(model.sha256).exists());
            assert!(!diar_models::model_path(cache.path(), &model).exists());
        }
    }
}
