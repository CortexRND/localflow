"""`lf` — command-line control for localflow.

Talks to the running localflow server over HTTP; `lf serve` / `lf dictate`
run the components themselves.
"""

import json
import subprocess
import sys
import time
from dataclasses import asdict, replace
from datetime import datetime
from pathlib import Path
from urllib.parse import quote

import click
import requests
from rich.console import Console
from rich.live import Live
from rich.panel import Panel
from rich.progress import (
    BarColumn,
    Progress,
    TaskProgressColumn,
    TextColumn,
    TimeRemainingColumn,
)
from rich.table import Table
from rich.text import Text

from localflow import api as api_logic
from localflow import desktop_launch, perf_ledger, provider_keys
from localflow import recall as recall_module
from localflow.apitoken import read as read_api_token
from localflow.config import (
    apply_config_update,
    config_field,
    config_toml,
    legacy_config_path,
    load_config,
    migrate_legacy,
    save_config,
    valid_config_keys,
)
from localflow.config import config_path as resolved_config_path
from localflow.dictionary import DictionaryError, DictionaryStore
from localflow.dispatch import (
    APPROVE_FROM,
    QUEUE_PATH,
    REJECT_FROM,
    STATUSES,
    PromptQueue,
    StatusConflict,
    dispatch,
    orca_available,
)
from localflow.history import HistoryStore
from localflow.hub_route import DEFAULT_PAGE, HUB_PAGES, canonical_page
from localflow.platform import current
from localflow.platform.base import PASTE_METHODS
from localflow.providers import registry
from localflow.providers.factory import build_llm
from localflow.secrets import SecretsUnavailable, delete_secret, get_secret, set_secret
from localflow.server_url import configured_base_url
from localflow.weblaunch import open_web_ui

console = Console()
_config = load_config()
BASE = configured_base_url(_config)
_START_SERVER_HINT = (
    "open [bold]LocalFlow.app[/bold] (it starts the server) or run: [bold]lf serve[/bold]"
)


def _history_store() -> HistoryStore:
    return HistoryStore(enabled=load_config().history_enabled)


def _auth_headers() -> dict[str, str]:
    token = read_api_token()
    return {"X-Localflow-Token": token} if token else {}


def _get(path: str, timeout: float = 5) -> dict:
    try:
        resp = requests.get(BASE + path, headers=_auth_headers(), timeout=timeout)
        resp.raise_for_status()
        return resp.json()
    except requests.ConnectionError:
        console.print(f"[red]server not running[/red] — {_START_SERVER_HINT}")
        sys.exit(1)


def _post(path: str, json: dict | None = None) -> dict:
    try:
        resp = requests.post(BASE + path, json=json, headers=_auth_headers(), timeout=600)
    except requests.ConnectionError:
        console.print(f"[red]server not running[/red] — {_START_SERVER_HINT}")
        sys.exit(1)
    if not resp.ok:
        try:
            detail = resp.json().get("detail", resp.reason)
        except Exception:  # noqa: BLE001 - non-JSON error body; fall back to the reason
            detail = resp.reason
        console.print(f"[red]error:[/red] {detail}")
        sys.exit(1)
    return resp.json()


def _error_detail(resp) -> str:
    try:
        return resp.json().get("detail", resp.reason)
    except Exception:  # noqa: BLE001 - non-JSON error body; fall back to the reason
        return resp.reason


def _put(path: str, json: dict | None = None) -> dict:
    try:
        resp = requests.put(BASE + path, json=json, headers=_auth_headers(), timeout=30)
    except requests.ConnectionError:
        console.print(f"[red]server not running[/red] — {_START_SERVER_HINT}")
        sys.exit(1)
    if not resp.ok:
        console.print(f"[red]error:[/red] {_error_detail(resp)}")
        sys.exit(1)
    return resp.json()


@click.group()
def cli() -> None:
    """localflow: local dictation + meeting transcription to Obsidian.

    Most features live in the LocalFlow app (`lf hub`).
    """


@cli.command("dictation")
@click.argument("action", type=click.Choice(["on", "off", "status"]))
def dictation_command(action: str) -> None:
    """Enable, disable or inspect dictation without quitting LocalFlow."""
    config = load_config()
    if action != "status":
        config = replace(config, dictation_enabled=action == "on")
        save_config(config)
    click.echo(f"Dictation: {'on' if config.dictation_enabled else 'off'}")


@cli.group("keys")
def keys_group() -> None:
    """Import and inspect inference provider keys in Keychain."""


@keys_group.command("list")
def keys_list() -> None:
    """Show masked provider key status."""
    for preset in provider_keys.PRESETS:
        status = provider_keys.key_status(preset.id)
        value = status["masked_value"] or ("No key" if preset.needs_key else "No key needed")
        click.echo(f"{preset.label}: {value}")


@keys_group.command("import")
@click.option("--file", "file_path", type=click.Path(exists=True, dir_okay=False, path_type=Path))
@click.option("--yes", is_flag=True, help="Save all discovered keys without prompting.")
def keys_import(file_path: Path | None, yes: bool) -> None:
    """Scan environment and an optional .env or shell profile; confirm before saving."""
    try:
        candidates = provider_keys.detect_imports(file_path)
    except (OSError, UnicodeError):
        raise click.ClickException("Unable to read the selected key file") from None
    if not candidates:
        click.echo("No keys found")
        return
    confirmed = []
    for candidate in candidates:
        preset = provider_keys.get_preset(candidate.provider_id)
        click.echo(f"{preset.label}: {candidate.masked_value} ({candidate.source})")
        if yes or click.confirm("Save this key?", default=False):
            confirmed.append(candidate)
    try:
        provider_keys.save_imports(confirmed)
    except SecretsUnavailable:
        raise click.ClickException("Unable to save keys; check Keychain access") from None
    click.echo(f"Saved {len(confirmed)} key(s)")


@cli.group()
def config() -> None:
    """Inspect and edit localflow configuration."""


@config.command("path")
def config_path_command() -> None:
    """Print the resolved v2 path and legacy-file status."""
    path = resolved_config_path()
    legacy = legacy_config_path()
    click.echo(f"path: {path}")
    click.echo(f"legacy: {'exists' if legacy.exists() else 'missing'} ({legacy})")


@config.command("show")
def config_show() -> None:
    """Print the v2 TOML that would be written for the current config."""
    click.echo(config_toml(load_config()), nl=False)


@config.command("get")
@click.argument("section_key")
def config_get(section_key: str) -> None:
    """Print SECTION.KEY."""
    try:
        _section, field_name = config_field(section_key)
    except KeyError:
        raise click.ClickException(
            f"unknown config key {section_key!r}; valid keys: "
            + ", ".join(valid_config_keys())
        )
    value = getattr(load_config(), field_name)
    if isinstance(value, (list, bool)):
        output = json.dumps(value)
    else:
        output = "" if value is None else str(value)
    click.echo(output)


def _coerce_config_value(current: object, raw: str) -> object:
    if isinstance(current, bool):
        if raw.lower() not in ("true", "false"):
            raise click.ClickException("boolean values must be true or false")
        return raw.lower() == "true"
    if isinstance(current, int) and not isinstance(current, bool):
        try:
            return int(raw)
        except ValueError as exc:
            raise click.ClickException(f"invalid integer: {raw!r}") from exc
    if isinstance(current, float):
        try:
            return float(raw)
        except ValueError as exc:
            raise click.ClickException(f"invalid float: {raw!r}") from exc
    if isinstance(current, list):
        return [item.strip() for item in raw.split(",") if item.strip()]
    if current is None:
        return raw or None
    return raw


@config.command("set")
@click.argument("section_key")
@click.argument("raw_value")
def config_set(section_key: str, raw_value: str) -> None:
    """Set SECTION.KEY to VALUE and write the v2 config."""
    try:
        section, field_name = config_field(section_key)
    except KeyError:
        raise click.ClickException(
            f"unknown config key {section_key!r}; valid keys: "
            + ", ".join(valid_config_keys())
        )
    if section_key == "paste.method" and raw_value not in PASTE_METHODS:
        raise click.ClickException(
            f"invalid paste method {raw_value!r}; valid methods: "
            + ", ".join(PASTE_METHODS)
        )
    current = load_config()
    key = section_key.split(".", 1)[1]
    value = _coerce_config_value(getattr(current, field_name), raw_value)
    updated = apply_config_update(current, {section: {key: value}})
    path = save_config(updated)
    click.echo(f"saved {path}")


@config.command("migrate")
def config_migrate_command() -> None:
    """Force migration of the legacy flat config file."""
    migrated = migrate_legacy()
    if migrated is None:
        click.echo("no legacy config found")
    else:
        click.echo(f"migrated legacy config to {resolved_config_path()}")


@cli.group("dict")
def dictionary() -> None:
    """Manage personal vocabulary and transcription corrections."""


@cli.group("history", invoke_without_command=True)
@click.option("--limit", type=click.IntRange(min=1, max=1000), default=50)
@click.option("--search", default=None)
@click.pass_context
def history_cli(ctx, limit: int, search: str | None) -> None:
    """Search and manage local dictation history."""
    if ctx.invoked_subcommand is None:
        _show_history(_history_store().recent(limit=limit, query=search))


def _show_history(entries: list[dict]) -> None:
    if not entries:
        click.echo("No history entries.")
        return
    table = Table("ID", "When", "Kind", "App", "Status", "Text")
    for entry in entries:
        when = datetime.fromtimestamp(entry["ts"]).strftime("%Y-%m-%d %H:%M")
        table.add_row(
            str(entry["id"]),
            when,
            entry["kind"],
            entry["app_name"] or "Unknown",
            entry["status"],
            (entry["final_text"] or entry["raw_text"] or "").replace("\n", " ")[:80],
        )
    console.print(table)


@history_cli.command("list", hidden=True)
@click.option("--limit", type=click.IntRange(min=1, max=1000), default=20)
def history_list(limit: int) -> None:
    _show_history(_history_store().recent(limit=limit))


@history_cli.command("search", hidden=True)
@click.argument("query")
@click.option("--limit", type=click.IntRange(min=1, max=1000), default=100)
def history_search(query: str, limit: int) -> None:
    _show_history(_history_store().recent(query=query, limit=limit))


def _history_entry(entry_id: str) -> dict:
    store = _history_store()
    if entry_id == "last":
        rows = store.recent(limit=1)
        entry = rows[0] if rows else None
    else:
        try:
            entry = store.get(int(entry_id))
        except ValueError as exc:
            raise click.ClickException(f"invalid history entry {entry_id!r}") from exc
    if entry is None:
        raise click.ClickException(f"history entry {entry_id} not found")
    return entry


@history_cli.command("copy", hidden=True)
@click.argument("entry_id")
def history_copy(entry_id: str) -> None:
    import pyperclip

    pyperclip.copy(_history_entry(entry_id)["final_text"] or "")
    click.echo("Copied final text.")


@history_cli.command("raw")
@click.argument("entry_id")
def history_raw(entry_id: str) -> None:
    import pyperclip

    pyperclip.copy(_history_entry(entry_id)["raw_text"] or "")
    click.echo("Copied raw transcript.")


class _NoSpeechModel(click.ClickException):
    exit_code = 3


def _transcribe_history_json(entry_id: str, data_dir: Path) -> None:
    """LocalFlow Preview's Retry with this app's model: print the result as one
    JSON line and change nothing (the window saves it to its own history).
    Exits 3 when the configured model isn't cached (run offline, it never
    downloads)."""
    from huggingface_hub.errors import LocalEntryNotFoundError

    from localflow.app import transcribe_history_entry
    from localflow.hotphrases import HotPhraseStore

    config = load_config()
    store = HistoryStore(data_dir / "history.sqlite", data_dir / "clips")
    try:
        entry = store.get(int(entry_id))
    except ValueError as exc:
        raise click.ClickException(f"invalid history entry {entry_id!r}") from exc
    if entry is None:
        raise click.ClickException(f"history entry {entry_id} not found")
    try:
        entry, raw_text, text = transcribe_history_entry(
            entry["id"], store, config,
            dictionary_store=DictionaryStore(data_dir / "dictionary.json"),
            hot_phrases=HotPhraseStore(data_dir / "hot_phrases.json"),
        )
    except LocalEntryNotFoundError as exc:  # offline (HF_HUB_OFFLINE) and not cached
        raise _NoSpeechModel(f"the {config.model_size} speech model isn't downloaded") from exc
    except (OSError, ValueError, RuntimeError) as exc:
        raise click.ClickException(str(exc)) from exc
    # `ts` as text: the window compares it exactly with its own row.
    click.echo(json.dumps({
        "id": entry["id"], "ts": repr(entry["ts"]), "raw_text": raw_text, "final_text": text,
    }))


@history_cli.command("retry")
@click.argument("entry_id")
@click.option("--json", "as_json", is_flag=True, hidden=True)
@click.option("--data-dir", type=click.Path(file_okay=False, path_type=Path), hidden=True)
def history_retry(entry_id: str, as_json: bool, data_dir: Path | None) -> None:
    from localflow.app import retry_history_entry

    if as_json:
        from localflow.history import history_dir

        _transcribe_history_json(entry_id, data_dir or history_dir())
        return
    store = _history_store()
    try:
        text = retry_history_entry(_history_entry(entry_id)["id"], store)
    except (OSError, ValueError, RuntimeError) as exc:
        raise click.ClickException(str(exc)) from exc
    if not text:
        raise click.ClickException("retry produced no text")
    import pyperclip

    pyperclip.copy(text)
    click.echo("Retried dictation and copied the result.")


@history_cli.command("delete")
@click.argument("entry_id")
def history_delete(entry_id: str) -> None:
    entry = _history_entry(entry_id)
    if not _history_store().delete(entry["id"]):
        raise click.ClickException(f"history entry {entry_id} not found")
    click.echo(f"Deleted history entry {entry['id']}.")


@history_cli.command("clear")
@click.option("--yes", is_flag=True, help="Skip the confirmation prompt.")
def history_clear(yes: bool) -> None:
    if not yes:
        click.confirm("Delete all history entries and stored clips?", abort=True)
    count = _history_store().clear()
    click.echo(f"Cleared {count} history entries.")


@cli.command("stats", hidden=True)
def stats_command() -> None:
    stats = _history_store().stats()
    click.echo(f"Dictations: {stats['total_dictations']}")
    click.echo(f"Words: {stats['total_words']}")
    click.echo(f"Average WPM: {stats['avg_wpm']:.1f}")
    click.echo(f"Words today: {stats['words_today']}")
    click.echo(f"Words this week: {stats['words_7d']}")
    click.echo(f"Current streak: {stats['current_streak_days']} days")
    click.echo(f"Longest streak: {stats['longest_streak_days']} days")
    if stats["top_apps"]:
        click.echo(
            "Top apps: "
            + ", ".join(f"{name} ({count})" for name, count in stats["top_apps"])
        )


@cli.command("perf")
@click.option(
    "--window",
    type=click.Choice(list(perf_ledger.WINDOWS)),
    default=perf_ledger.DEFAULT_WINDOW,
    help="Time window to summarize.",
)
@click.option("--json", "as_json", is_flag=True, help="Print the raw summary JSON.")
@click.option("--clear", is_flag=True, help="Delete the local perf ledger.")
def perf_command(window: str, as_json: bool, clear: bool) -> None:
    """Show local speed metrics from the perf ledger."""
    ledger = perf_ledger.PerfLedger()
    if clear:
        try:
            ledger.clear()
        except OSError as exc:
            raise click.ClickException(f"could not clear the perf ledger: {exc}") from exc
        click.echo("Cleared the perf ledger.")
        return
    summary = perf_ledger.summarize(ledger, window=window)
    if as_json:
        click.echo(json.dumps(summary, indent=2))
        return
    for line in perf_ledger.render_summary(summary):
        click.echo(line)


@cli.command("hub")
@click.option(
    "--page",
    # Case-insensitive ("settings", "hot phrases"); Click hands back the
    # canonical page name, which is all the Hub ever receives.
    type=click.Choice(HUB_PAGES, case_sensitive=False),
    default=DEFAULT_PAGE,
    show_default=True,
    help="Hub page to open.",
)
@desktop_launch.ui_options
@click.pass_context
def hub_command(ctx, page: str, ui_gpui: bool, ui_legacy: bool) -> None:
    """Open the native history and settings hub."""
    flag = desktop_launch.flag_choice(ui_gpui, ui_legacy)
    page = canonical_page(page) or DEFAULT_PAGE
    # Bare `lf hub` sends no page to LocalFlow Preview (opened only once
    # LocalFlow is set up, so never its first-run wizard); the legacy Hub
    # always gets the canonical page.
    explicit = ctx.get_parameter_source("page") is not click.core.ParameterSource.DEFAULT
    desktop_launch.launch(
        flag,
        lambda: subprocess.Popen([sys.executable, "-m", "localflow.hub_window", "--page", page]),
        page=page if explicit else None,
    )


def _tweak_agent():
    """Seam for tests: the Settings agent `lf tweak` uses."""
    from localflow.settings_agent import SettingsAgent

    return SettingsAgent()


@cli.command("tweak")
@click.argument("request", required=False)
@click.option("--yes", "-y", is_flag=True, help="Apply without asking for confirmation.")
@click.option("--undo", "undo_last", is_flag=True, help="Undo the last applied tweak.")
def tweak(request: str | None, yes: bool, undo_last: bool) -> None:
    """Change settings in plain words with a local model, e.g. lf tweak "turn off sounds".

    Shows a preview first; nothing changes until you confirm (or pass --yes).
    Runs on this computer through Ollama, whatever cloud provider is active.
    """
    from localflow.settings_agent import SettingsAgentError, safe_text

    if undo_last:
        if request is not None:
            raise click.UsageError("use either a request or --undo, not both")
        if yes:
            raise click.UsageError("--yes only applies to a request")
        try:
            result = _tweak_agent().undo()
        except SettingsAgentError as exc:
            raise click.ClickException(safe_text(str(exc))) from None
        for line in result.reverted:
            click.echo(f"  {safe_text(line)}")
        click.echo(safe_text(result.message))
        return
    if request is None or not request.strip():
        raise click.UsageError('say what to change, e.g. lf tweak "turn off sounds"')
    agent = _tweak_agent()
    try:
        proposal = agent.propose(request)
    except SettingsAgentError as exc:
        raise click.ClickException(safe_text(str(exc))) from None
    # The complete preview is printed even with --yes; every line is rebuilt
    # from validated data and escaped (settings_agent.safe_text).
    click.echo(f"Preview (runs on your computer with {safe_text(proposal.model, 120)}):")
    for change in proposal.changes:
        click.echo(f"  {change.line()}")
    for warning in proposal.warnings:
        click.echo(f"  WARNING: {warning}")
    for note in proposal.rejected:
        click.echo(f"  skipped: {safe_text(note)}")
    if not yes and not click.confirm("Apply these changes?", default=False):
        click.echo("Nothing changed.")
        return
    try:
        result = agent.apply(proposal.changes)
    except SettingsAgentError as exc:
        raise click.ClickException(safe_text(str(exc))) from None
    click.echo(safe_text(result.message))
    if result.applied:
        click.echo("Undo with: lf tweak --undo")


@dictionary.command("list", hidden=True)
def dictionary_list() -> None:
    entries = DictionaryStore().list()
    if not entries["words"] and not entries["replacements"]:
        click.echo("No dictionary entries.")
        return
    for word in entries["words"]:
        click.echo(f"word: {word}")
    for pair in entries["replacements"]:
        click.echo(f"{pair['from']} -> {pair['to']}")


@dictionary.command("add", hidden=True)
@click.argument("word", required=False)
@click.option("--from", "source")
@click.option("--to", "target")
def dictionary_add(word: str | None, source: str | None, target: str | None) -> None:
    if word is not None and (source is not None or target is not None):
        raise click.UsageError("use a word or --from/--to, not both")
    store = DictionaryStore()
    try:
        if word is not None and source is None and target is None:
            added = store.add_word(word)
            label = f"word: {word.strip()}"
        elif word is None and source is not None and target is not None:
            added = store.add_replacement(source, target)
            label = f"{source.strip()} -> {target.strip()}"
        else:
            raise click.UsageError("provide a word or both --from and --to")
    except DictionaryError as exc:
        raise click.ClickException(str(exc)) from exc
    click.echo(f"{'added' if added else 'already exists'}: {label}")


@dictionary.command("remove", hidden=True)
@click.argument("word_or_from")
def dictionary_remove(word_or_from: str) -> None:
    if not DictionaryStore().remove(word_or_from):
        raise click.ClickException(f"dictionary entry not found: {word_or_from}")
    click.echo(f"removed: {word_or_from}")


@dictionary.command("import")
@click.argument(
    "file_path",
    type=click.Path(exists=True, dir_okay=False, path_type=Path),
)
def dictionary_import(file_path: Path) -> None:
    try:
        counts = DictionaryStore().import_file(file_path)
    except (DictionaryError, OSError) as exc:
        raise click.ClickException(str(exc)) from exc
    click.echo(
        "added {added}; skipped_duplicate {skipped_duplicate}; "
        "skipped_invalid {skipped_invalid}".format(**counts)
    )


@cli.group(hidden=True)
def secret() -> None:
    """Manage provider API-key secrets."""


@secret.command("set")
@click.argument("name")
def secret_set(name: str) -> None:
    """Prompt for and store NAME in the keyring."""
    value = click.prompt("secret", hide_input=True)
    try:
        set_secret(name, value)
    except SecretsUnavailable as exc:
        raise click.ClickException(str(exc)) from exc
    click.echo(f"stored {name}")


@secret.command("unset")
@click.argument("name")
def secret_unset(name: str) -> None:
    """Delete NAME from the keyring."""
    try:
        delete_secret(name)
    except SecretsUnavailable as exc:
        raise click.ClickException(str(exc)) from exc
    click.echo(f"removed {name}")


@secret.command("status")
def secret_status() -> None:
    """Show whether each supported secret is configured."""
    for name in ("llm_api_key", "fireworks_api_key"):
        state = "configured" if get_secret(name) else "not configured"
        click.echo(f"{name}: {state}")


def _flatten_status(value: dict, prefix: str = ""):
    for key, item in value.items():
        name = f"{prefix}.{key}" if prefix else key
        if isinstance(item, dict):
            yield from _flatten_status(item, name)
        else:
            yield name, item


@cli.command()
@click.option("--json", "json_output", is_flag=True, help="Print JSON.")
def status(json_output: bool) -> None:
    """Show localflow status."""
    result = api_logic.status(load_config(), current(), False)
    try:
        result["meeting"] = _get("/meeting/status", timeout=2)
    except (SystemExit, requests.RequestException, ValueError):
        result["meeting"] = {"server": "down"}
    if json_output:
        click.echo(json.dumps(result))
        return
    for key, value in _flatten_status(result):
        click.echo(f"{key}: {value}")


@cli.group()
def stt() -> None:
    """Inspect and select speech-to-text providers."""


@stt.command("list", hidden=True)
@click.option("--json", "json_output", is_flag=True, help="Print JSON.")
def stt_list(json_output: bool) -> None:
    """List STT providers and models."""
    config = load_config()
    providers = api_logic.stt_providers()
    error = None
    selected = api_logic.resolve_stt_provider(config.stt_backend)
    try:
        models = [
            asdict(model)
            for model in registry.stt_provider_class(selected)().list_models()
        ]
    except Exception as exc:  # noqa: BLE001
        models = []
        error = str(exc)
    result = {"providers": providers, "models": models, "error": error}
    if json_output:
        click.echo(json.dumps(result))
        return
    for provider in providers:
        state = "available" if provider["available"] else "unavailable"
        click.echo(f"{provider['id']}: {state}")
    for model in models:
        click.echo(f"{model['id']}: {model.get('label', '')}")
    if error:
        console.print(f"[red]error:[/red] {error}")


@stt.command("use", hidden=True)
@click.argument("provider")
@click.argument("model", required=False)
@click.option("--device", type=click.Choice(("auto", "cpu", "cuda")), default="auto")
def stt_use(provider: str, model: str | None, device: str) -> None:
    """Select an STT provider, optional MODEL, and DEVICE."""
    selected = api_logic.resolve_stt_provider(provider)
    try:
        registry.stt_provider_class(selected)
    except KeyError as exc:
        raise click.ClickException(str(exc)) from exc
    config = load_config()
    provider_id = "mlx-whisper" if provider == "mlx" else provider
    updated = apply_config_update(
        config,
        {
            "stt": {
                "provider": provider_id,
                "model": model or config.model_size,
                "device": device,
            }
        },
    )
    click.echo(f"saved {save_config(updated)}")


@stt.command("download")
@click.argument("model_id")
def stt_download(model_id: str) -> None:
    """Download a catalog speech model without selecting it."""
    _download_stt_model(model_id)


@cli.group()
def llm() -> None:
    """Inspect and select language-model providers."""


@llm.command("list", hidden=True)
@click.option("--provider", default=None)
@click.option("--base-url", default=None)
@click.option("--json", "json_output", is_flag=True, help="Print JSON.")
def llm_list(
    provider: str | None, base_url: str | None, json_output: bool
) -> None:
    """List models from an LLM provider."""
    config = load_config()
    selected = provider or config.llm_provider
    selected_config = replace(
        config,
        llm_provider=selected,
        llm_base_url=base_url or config.llm_base_url,
    )
    try:
        models = [
            asdict(model) for model in build_llm(selected_config, timeout=10).list_models()
        ]
    except Exception as exc:  # noqa: BLE001
        if json_output:
            click.echo(json.dumps({"models": [], "error": str(exc)}))
        else:
            console.print(f"[red]error:[/red] {exc}")
        raise click.exceptions.Exit(1)
    result = {"models": models, "error": None}
    if json_output:
        click.echo(json.dumps(result))
    else:
        for model in models:
            click.echo(f"{model['id']}: {model.get('label', '')}")


@llm.command("use", hidden=True)
@click.argument("provider")
@click.option("--base-url", default=None)
@click.option("--model", "model_name", default=None)
def llm_use(provider: str, base_url: str | None, model_name: str | None) -> None:
    """Select an LLM provider and optional endpoint or model."""
    if provider not in registry.list_llm_ids():
        raise click.ClickException(f"unknown LLM provider: {provider}")
    config = load_config()
    values = {"provider": provider}
    if base_url is not None:
        values["base_url"] = base_url
    if model_name is not None:
        values["model"] = model_name
    updated = apply_config_update(config, {"llm": values})
    click.echo(f"saved {save_config(updated)}")


@llm.command("test")
@click.option("--provider", default=None)
@click.option("--base-url", default=None)
@click.option("--model", "model_name", default=None)
def llm_test(
    provider: str | None, base_url: str | None, model_name: str | None
) -> None:
    """Test connectivity to an LLM provider."""
    result = api_logic.test_llm(load_config(), provider, base_url, model_name)
    if result["ok"]:
        console.print(f"[green]ok[/green] {result['detail'] or 'reachable'}")
        return
    console.print(f"[red]{result['detail']}[/red]")
    raise click.exceptions.Exit(1)


@llm.command("pull")
@click.argument("tag")
def llm_pull(tag: str) -> None:
    """Pull an Ollama model tag."""
    _pull_ollama_model(tag)


@cli.command("recall", hidden=True)
@click.argument("question")
@click.option("--since", default=None, help="today, yesterday, 7d, 30d or YYYY-MM-DD.")
@click.option("--k", type=click.IntRange(min=1, max=20), default=8, show_default=True,
              help="Passages to retrieve.")
@click.option("--no-llm", is_flag=True, help="Only show the ranked matching passages.")
@click.option("--json", "as_json", is_flag=True, help="Machine-readable output.")
def recall_cmd(question: str, since: str | None, k: int, no_llm: bool, as_json: bool) -> None:
    """Ask a question across your dictations, meeting transcripts and notes."""
    if not question.strip():
        raise click.UsageError("question is empty")
    try:
        recall_module.parse_since(since)
    except ValueError as exc:
        raise click.BadParameter(str(exc), param_hint="--since") from exc
    config = load_config()
    kwargs = {
        "store": _history_store() if config.history_enabled else None,
        "vault_path": config.vault_path,
        "notes_folder": config.notes_folder,
        "logs_folder": config.logs_folder,
        "k": k,
        "since": since,
        "cite_speakers": bool(config.speaker_diarization),
    }
    if no_llm:
        result = recall_module.search(question, **kwargs)
    else:
        with console.status("searching your history…"):
            result = recall_module.recall(question, llm=build_llm(config), **kwargs)
    if as_json:
        click.echo(json.dumps(result.to_dict(), indent=2, ensure_ascii=False))
        return
    if result.answer:
        console.print(Text(result.answer))
    elif not no_llm:
        console.print("[yellow]LLM unavailable — showing matching passages only.[/yellow]")
    if not result.citations:
        if not result.answer:
            console.print(recall_module.NO_ANSWER)
        return
    console.print("\n[bold]Sources[/bold]")
    for c in result.citations:
        console.print(Text(_format_recall_source(c)))


def _format_recall_source(c: dict) -> str:
    when = ""
    if c["when"]:
        when = datetime.fromisoformat(c["when"]).strftime("%a %b %d %H:%M") + " · "
    label = c["source"] + (f" · {c['title']}" if c["title"] else "")
    return f"[{c['n']}] {when}{label} — \"{c['snippet']}\""


@cli.group()
def meeting() -> None:
    """Control meeting transcription sessions."""


@meeting.command("start")
@click.option("--title", "-t", default="Meeting", help="Note title.")
@click.option("--category", "-c", default="", help="Zoom/Teams/... (default: auto-detected).")
def meeting_start(title: str, category: str) -> None:
    """Start transcribing a meeting. Without --title the notes are named from
    the meeting when it stops; a given --title (even "Meeting") is kept."""
    source = click.get_current_context().get_parameter_source("title")
    explicit = source is not None and source != click.core.ParameterSource.DEFAULT
    out = _post("/meeting/start", {
        "title": title, "category": category, "auto_title": not explicit,
    })
    console.print(f"[green]●[/green] transcribing — category [bold]{out['category']}[/bold]. "
                  f"Stop with: [bold]lf meeting stop[/bold]")


@meeting.command("stop")
def meeting_stop() -> None:
    """Stop, summarize, and write notes to the vault."""
    with console.status("summarizing and writing notes…"):
        out = _post("/meeting/stop")
    console.print(f"[green]saved[/green] ({out['segments']} segments)")
    console.print(f"  notes: {out['notes_path']}")
    console.print(f"  log:   {out['log_path']}")


@meeting.command("dismiss")
def meeting_dismiss() -> None:
    """Dismiss the current meeting-detected banner."""
    _post("/meeting/dismiss")
    console.print("dismissed")


def _meeting_id_or_last(meeting_id: str | None) -> str:
    if meeting_id:
        return meeting_id
    try:
        last = _get("/meeting/status").get("last_saved") or {}
    except requests.HTTPError as exc:
        click.echo(f"error: {_error_detail(exc.response)}", err=True)
        sys.exit(1)
    if not last.get("meeting_id"):
        click.echo("error: no saved meeting with speaker labels — pass a meeting ID", err=True)
        sys.exit(1)
    return last["meeting_id"]


def _echo_speakers(out: dict) -> None:
    click.echo(f"meeting {out['meeting_id']}")
    for s in out["speakers"]:
        click.echo(f"{s['id']}\t{s['label']}\t{float(s['seconds']):.1f}s\t{s['source']}")


def _id_and_pair(args: tuple[str, ...], usage: str) -> tuple[str | None, str, str]:
    if len(args) == 2:
        return None, args[0], args[1]
    if len(args) == 3:
        return args[0], args[1], args[2]
    raise click.UsageError(f"expected {usage}")


@meeting.command("speakers", hidden=True)
@click.argument("meeting_id", required=False)
def meeting_speakers(meeting_id: str | None) -> None:
    """Show a saved meeting's speakers (default: the last saved meeting)."""
    mid = _meeting_id_or_last(meeting_id)
    try:
        out = _get(f"/api/meetings/{quote(mid, safe='')}/speakers")
    except requests.HTTPError as exc:
        click.echo(f"error: {_error_detail(exc.response)}", err=True)
        sys.exit(1)
    _echo_speakers(out)


@meeting.command("rename-speaker", hidden=True)
@click.argument("args", nargs=-1, required=True, metavar="[ID] SPEAKER NAME")
def meeting_rename_speaker(args: tuple[str, ...]) -> None:
    """Rename a speaker in a saved meeting's transcript."""
    mid, sid, name = _id_and_pair(args, "[ID] SPEAKER NAME")
    mid = _meeting_id_or_last(mid)
    out = _put(f"/api/meetings/{quote(mid, safe='')}/speakers/{quote(sid, safe='')}",
               {"name": name})
    _echo_speakers(out)


@meeting.command("merge-speakers", hidden=True)
@click.argument("args", nargs=-1, required=True, metavar="[ID] FROM INTO")
def meeting_merge_speakers(args: tuple[str, ...]) -> None:
    """Merge one speaker of a saved meeting into another."""
    mid, frm, into = _id_and_pair(args, "[ID] FROM INTO")
    mid = _meeting_id_or_last(mid)
    out = _post(f"/api/meetings/{quote(mid, safe='')}/speakers/merge",
                {"from": frm, "into": into})
    _echo_speakers(out)


def _render(st: dict) -> Panel:
    body = Text()
    if st["detected"] and not st.get("session"):
        body.append(f"⚑ meeting detected ({st['platform'] or '?'}) — lf meeting start\n\n",
                    style="bold yellow")
    session = st.get("session")
    if session:
        body.append(f"● {session['title']}", style="bold red")
        body.append(f"  {session['seconds'] // 60}m{session['seconds'] % 60:02d}s · "
                    f"{session['segment_count']} segments\n\n", style="dim")
        for seg in session["segments"]:
            body.append(f"[{seg['stamp']}] ", style="cyan")
            body.append(seg["text"] + "\n")
        if not session["segments"]:
            body.append("(listening — first segment lands after ~30s)\n", style="dim")
    else:
        mic = "mic in use" if st["mic_busy"] else "idle"
        body.append(f"no session · {mic}\n", style="dim")
        if st.get("last_saved"):
            body.append(f"last saved: {st['last_saved']['notes_path']}\n", style="green")
    state = "watching" if st["watching"] else "watcher off"
    return Panel(body, title=f"localflow — {state}", border_style="grey50")


@cli.command(hidden=True)
def watch() -> None:
    """Live dashboard: detection state and rolling transcript. Ctrl+C exits."""
    with Live(_render(_get("/meeting/status")), refresh_per_second=1, console=console) as live:
        while True:
            time.sleep(3)
            try:
                live.update(_render(_get("/meeting/status")))
            except SystemExit:
                raise
            except Exception:  # noqa: BLE001, S110 - best-effort, must not abort the command
                pass


@cli.command(hidden=True)
@click.option("--limit", "-n", default=10, help="How many recent notes to list.")
def notes(limit: int) -> None:
    """List recent meeting notes in the vault."""
    root = Path(_config.vault_path).expanduser() / _config.notes_folder
    if not root.exists():
        console.print(f"[dim]no notes yet ({root})[/dim]")
        return
    files = sorted(root.rglob("*.md"), key=lambda p: p.stat().st_mtime, reverse=True)[:limit]
    if not files:
        console.print(f"[dim]no notes yet ({root})[/dim]")
        return
    table = Table(box=None, header_style="dim")
    table.add_column("modified")
    table.add_column("category")
    table.add_column("note")
    for f in files:
        mtime = datetime.fromtimestamp(f.stat().st_mtime).strftime("%m-%d %H:%M")
        table.add_row(mtime, f.parent.name, str(f))
    console.print(table)


@cli.command("open")
@click.argument("query", nargs=-1, required=True)
def open_note(query: tuple[str, ...]) -> None:
    """Open the newest note matching QUERY words in Obsidian/default app."""
    root = Path(_config.vault_path).expanduser() / _config.notes_folder
    words = [w.lower() for w in query]
    matches = [
        f for f in root.rglob("*.md")
        if all(w in f.name.lower() for w in words)
    ]
    if not matches:
        console.print("[red]no match[/red]")
        sys.exit(1)
    newest = max(matches, key=lambda p: p.stat().st_mtime)
    current().open_path(str(newest))
    console.print(f"opened {newest.name}")


_STATUS_STYLE = {
    "pending": "yellow",
    "approved": "cyan",
    "dispatched": "green",
    "rejected": "dim",
    "failed": "red",
}


def _status(status: str) -> str:
    style = _STATUS_STYLE.get(status, "white")
    return f"[{style}]{status}[/{style}]"


def _resolve(queue: PromptQueue, prompt_id: str) -> dict:
    """Queue entry for PROMPT_ID, or exit 1 with a message."""
    entry = queue.get(prompt_id)
    if entry is None:
        console.print(f"[red]unknown prompt[/red] {prompt_id} — list them with: [bold]lf prompts list[/bold]")
        sys.exit(1)
    return entry


@cli.group()
def prompts() -> None:
    """Review work prompts from meetings and dispatch them to Orca."""


@prompts.command("list", hidden=True)
@click.option("--status", "-s", default=None, type=click.Choice(STATUSES),
              help="Only show prompts with this status.")
def prompts_list(status: str | None) -> None:
    """List queued work prompts."""
    entries = PromptQueue().list(status=status)
    if not entries:
        what = f"no {status} prompts" if status else "no prompts queued"
        console.print(f"[dim]{what} ({QUEUE_PATH})[/dim]")
        return
    table = Table(box=None, header_style="dim")
    table.add_column("id")
    table.add_column("status")
    table.add_column("title")
    table.add_column("meeting")
    table.add_column("created")
    for e in entries:
        table.add_row(
            e["id"],
            _status(e["status"]),
            e["title"],
            e.get("meeting") or "",
            e.get("created") or "",
        )
    console.print(table)


@prompts.command("show", hidden=True)
@click.argument("prompt_id")
def prompts_show(prompt_id: str) -> None:
    """Print the full text of prompt PROMPT_ID."""
    entry = _resolve(PromptQueue(), prompt_id)
    path = Path(entry["path"]).expanduser()
    if not path.exists():
        console.print(f"[red]prompt file missing[/red] {path}")
        sys.exit(1)
    console.print(f"[dim]{path}[/dim]")
    if entry["status"] == "dispatched":
        console.print(f"[green]dispatched[/green] to worktree [bold]{entry.get('worktree') or '?'}[/bold]")
        handle = entry.get("handle") or ""
        if handle:
            console.print(f"  follow it with: [bold]orca terminal read --terminal {handle} --json[/bold]")
        else:
            console.print("  [dim]no terminal handle recorded[/dim]")
    console.print()
    console.print(path.read_text())


@prompts.command("approve", hidden=True)
@click.argument("ids", nargs=-1, required=True)
def prompts_approve(ids: tuple[str, ...]) -> None:
    """Approve prompts IDS for dispatch (retries a failed one, clearing its error)."""
    _set_reviewed(ids, "approved", APPROVE_FROM)


@prompts.command("reject", hidden=True)
@click.argument("ids", nargs=-1, required=True)
def prompts_reject(ids: tuple[str, ...]) -> None:
    """Reject prompts IDS (pending or failed) so they are never dispatched."""
    _set_reviewed(ids, "rejected", REJECT_FROM)


def _set_reviewed(ids: tuple[str, ...], status: str, from_statuses: tuple[str, ...]) -> None:
    """Move prompts in FROM_STATUSES to STATUS; anything else is refused.

    Re-approving a failed prompt clears the residue of the failed attempt so it
    dispatches clean.
    """
    queue = PromptQueue()
    approvable = " or ".join(from_statuses)
    refused = False
    for prompt_id in ids:
        entry = _resolve(queue, prompt_id)
        if entry["status"] not in from_statuses:
            console.print(f"[red]{prompt_id}[/red] is {_status(entry['status'])} — "
                          f"only {approvable} prompts can be {status}; skipped")
            refused = True
            continue
        # Compare-and-set on the status we just read: the server can approve or
        # dispatch the same entry between the read above and this write.
        # A rejected failure keeps its error as the record of what went wrong.
        clear = (
            {"error": "", "worktree": "", "handle": ""}
            if entry["status"] == "failed" and status == "approved" else {}
        )
        try:
            queue.set_status(prompt_id, status, expect=from_statuses, **clear)
        except StatusConflict as conflict:
            console.print(f"[red]{prompt_id}[/red] changed to {_status(conflict.current)} "
                          f"while it was being {status} — not touched")
            refused = True
            continue
        console.print(f"{_status(status)} {prompt_id}  {entry['title']}")
    if refused:
        sys.exit(1)


@prompts.command("dispatch")
@click.argument("ids", nargs=-1)
@click.option("--all", "all_", is_flag=True, help="Dispatch every approved prompt.")
@click.option("--repo", default="", help="Orca repo selector (default: config.orca_repo).")
@click.option("--agent", default="", help="Agent to run (default: config.orca_agent).")
@click.option("--dry-run", is_flag=True, help="Show what would be dispatched; change nothing.")
def prompts_dispatch(ids: tuple[str, ...], all_: bool, repo: str, agent: str, dry_run: bool) -> None:
    """Dispatch approved prompts IDS (or --all) to Orca worktrees."""
    target_repo = repo or _config.orca_repo
    if not target_repo:
        console.print("[red]no repo configured[/red] — set [bold]orca_repo[/bold] in ~/.localflow.toml "
                      "or pass [bold]--repo[/bold]")
        console.print("  find the selector with: [bold]orca repo list --json[/bold]")
        sys.exit(1)
    target_agent = agent or _config.orca_agent

    queue = PromptQueue()
    if all_ and ids:
        console.print("[red]pass ids or --all, not both[/red]")
        sys.exit(1)
    if all_:
        entries = queue.list(status="approved")
    elif ids:
        entries = [_resolve(queue, i) for i in ids]
        unapproved = [e for e in entries if e["status"] != "approved"]
        if unapproved:
            for e in unapproved:
                console.print(f"[red]{e['id']}[/red] is {_status(e['status'])}, not approved — "
                              f"approve it with: [bold]lf prompts approve {e['id']}[/bold]")
            sys.exit(1)
    else:
        console.print("[red]nothing selected[/red] — pass ids or [bold]--all[/bold]")
        sys.exit(1)

    if not entries:
        console.print("[dim]no approved prompts to dispatch[/dim]")
        return

    if dry_run:
        table = Table(box=None, header_style="dim")
        table.add_column("id")
        table.add_column("title")
        table.add_column("repo")
        table.add_column("agent")
        for e in entries:
            table.add_row(e["id"], e["title"], target_repo, target_agent)
        console.print(table)
        console.print(f"[dim]dry run — {len(entries)} prompt(s) would be dispatched[/dim]")
        return

    ready, reason = orca_available()
    if not ready:
        console.print(f"[red]orca unavailable:[/red] {reason}")
        console.print("  start the app with: [bold]orca open[/bold], then retry — prompts stay approved")
        sys.exit(1)

    dispatched = 0
    conflicts = 0
    for e in entries:
        result = dispatch(e, target_repo, target_agent)
        # Each write compare-and-sets on "approved": if the server dispatched this
        # entry while orca was working, we must not overwrite its record.
        if result.get("ok"):
            worktree = result.get("worktree")
            try:
                queue.set_status(e["id"], "dispatched", expect=("approved",), worktree=worktree,
                                 handle=result.get("handle", ""), repo=target_repo)
            except StatusConflict as conflict:
                console.print(f"[yellow]dispatched but not recorded[/yellow] {e['id']}  {e['title']} → "
                              f"{worktree} (queue moved to {_status(conflict.current)} meanwhile)")
                conflicts += 1
                continue
            console.print(f"[green]dispatched[/green] {e['id']}  {e['title']} → {worktree}")
            dispatched += 1
        else:
            error = result.get("error", "unknown error")
            try:
                queue.set_status(e["id"], "failed", expect=("approved",), error=error)
            except StatusConflict as conflict:
                console.print(f"[red]failed[/red] {e['id']}  {e['title']}: {error} "
                              f"(not recorded — queue moved to {_status(conflict.current)})")
                conflicts += 1
                continue
            console.print(f"[red]failed[/red] {e['id']}  {e['title']}: {error}")
    failures = len(entries) - dispatched - conflicts
    summary = f"\n{dispatched} dispatched, {failures} failed"
    if conflicts:
        summary += f", {conflicts} raced (see above)"
    console.print(summary)
    if failures or conflicts:
        sys.exit(1)


@cli.command()
def serve() -> None:
    """Run the localflow server (UI at /, meeting API, transcription)."""
    from localflow.server import main as server_main
    server_main()


@cli.command()
def dictate() -> None:
    """Run push-to-talk dictation (same as the `localflow` command)."""
    from localflow.app import main as app_main
    app_main()


@cli.command("mcp")
def mcp_command() -> None:
    """Run the MCP server for agents (stdio)."""
    from localflow.mcp_server import main as mcp_main
    mcp_main()


@cli.command(hidden=True)
def ui() -> None:
    """Open the web UI in the default browser."""
    open_web_ui(BASE, "/settings", opener=current().open_path)


@cli.command("token")
def token_command() -> None:
    """Print the API token (for a phone bookmark or an iOS Shortcut)."""
    token = read_api_token()
    if not token:
        console.print(
            "[red]no API token yet[/red] — start the server once: "
            "open [bold]LocalFlow.app[/bold] or run [bold]lf serve[/bold]"
        )
        sys.exit(1)
    click.echo(token)


@cli.group(invoke_without_command=True, hidden=True)
@desktop_launch.ui_options
def phrases(ui_gpui: bool, ui_legacy: bool) -> None:
    """Manage hot phrases (no subcommand = open the Hub's Hot Phrases page)."""
    ctx = click.get_current_context()
    if ctx.invoked_subcommand is not None:
        return
    desktop_launch.launch(
        desktop_launch.flag_choice(ui_gpui, ui_legacy), _open_legacy_phrases, page="Hot Phrases"
    )


def _open_legacy_phrases() -> None:
    try:
        from localflow.phrases_window import main as window_main

        window_main()
    except ImportError as exc:
        if "tkinter" not in str(exc) and "_tkinter" not in str(exc):
            raise
        minor = sys.version_info[:2]
        console.print("[red]tkinter is not available[/red] in this Python — install it:")
        if sys.platform == "darwin":
            console.print(f"  brew install python-tk@{minor[0]}.{minor[1]}")
        else:
            console.print("  sudo apt install python3-tk")
        sys.exit(1)


@phrases.command("install-app")
def phrases_install_app() -> None:
    """Optional alias: a .app that opens the Hub on Hot Phrases."""
    from localflow.appbundle import install_app
    path = install_app()
    console.print(f"[green]installed[/green] {path}")
    console.print("open it from Spotlight/Launchpad or `open " + str(path) + "`")


@phrases.command("uninstall-app")
def phrases_uninstall_app() -> None:
    """Remove the hot phrases .app bundle."""
    from localflow.appbundle import uninstall_app
    if uninstall_app():
        console.print("[green]uninstalled[/green]")
    else:
        console.print("[dim]not installed[/dim]")


def _stt_model(model_id: str):
    from localflow.models import STT_MODELS

    return next((model for model in STT_MODELS if model.id == model_id), None)


def _progress(title: str, operation):
    with Progress(
        TextColumn("{task.description}"),
        BarColumn(),
        TaskProgressColumn(),
        TextColumn("{task.fields[detail]}"),
        TimeRemainingColumn(),
        console=console,
    ) as progress:
        task = progress.add_task(title, total=100, detail="")

        def update(done, total, detail=""):
            if total:
                progress.update(task, completed=done, total=total, detail=detail)
            else:
                progress.update(task, detail=detail)

        return operation(update)


def _download_stt_cli(model) -> None:
    from localflow.models import download_stt, friendly_download_error

    try:
        _progress(
            f"Downloading {model.id}",
            lambda update: download_stt(
                model,
                lambda done, total: update(
                    done, total, f"{done / 1_000_000:.0f}/{total / 1_000_000:.0f} MB"
                ),
            ),
        )
    except Exception as exc:
        raise click.ClickException(friendly_download_error(exc)) from exc
    console.print(f"[green]downloaded[/green] {model.id}")


def _require_stt_runtime(model) -> None:
    from localflow.models import runtime_available

    extra = {"mlx-whisper": "mlx", "parakeet": "parakeet"}.get(model.backend)
    if extra and not runtime_available(model.backend):
        raise click.ClickException(
            f"install the runtime: pip install -e '.[{extra}]'"
        )


def _pull_llm_cli(tag: str, client) -> None:
    from localflow.models import friendly_download_error

    try:
        _progress(
            f"Downloading {tag}",
            lambda update: client.pull(
                tag, lambda done, total, status: update(done, total, status)
            ),
        )
    except Exception as exc:
        raise click.ClickException(friendly_download_error(exc)) from exc
    console.print(f"[green]downloaded[/green] {tag}")


def _download_stt_model(model_id: str):
    from localflow.models import detect_hardware

    model = _stt_model(model_id)
    if model is None:
        raise click.ClickException(f"unknown speech model: {model_id}")
    _require_stt_runtime(model)
    if model.apple_silicon_only and not detect_hardware().apple_silicon:
        raise click.ClickException(f"{model_id} is only available on Apple Silicon.")
    _download_stt_cli(model)
    return model


def _pull_ollama_model(tag: str, config=None) -> None:
    from localflow.models import DownloadError, OllamaClient, friendly_download_error

    config = config or load_config()
    if config.llm_provider != "ollama":
        raise click.ClickException(
            "model downloads are only available for the Ollama provider; change in Settings"
        )
    client = OllamaClient(config.llm_base_url)
    if not client.is_running():
        raise click.ClickException("Ollama is not running; start it with `ollama serve`.")
    try:
        _pull_llm_cli(tag, client)
    except DownloadError as exc:
        raise click.ClickException(friendly_download_error(exc)) from exc


def _use_stt_model(model_id: str, no_download: bool = False) -> Path:
    from localflow.models import detect_hardware, is_stt_downloaded, stt_config

    model = _stt_model(model_id)
    if model is None:
        raise click.ClickException(f"unknown speech model: {model_id}")
    _require_stt_runtime(model)
    if model.apple_silicon_only and not detect_hardware().apple_silicon:
        raise click.ClickException(f"{model_id} is only available on Apple Silicon.")
    if not no_download and not is_stt_downloaded(model):
        _download_stt_cli(model)
    updated = apply_config_update(load_config(), stt_config(model))
    path = save_config(updated)
    console.print(f"[green]selected[/green] {model.id}  ·  {path}")
    return path


def _use_ollama_model(model_id: str, no_download: bool = False) -> Path:
    from localflow.models import (
        LLM_MODELS,
        DownloadError,
        OllamaClient,
        friendly_download_error,
    )

    if model_id not in {entry.id for entry in LLM_MODELS}:
        raise click.ClickException(f"unknown model: {model_id}")
    config = load_config()
    if config.llm_provider != "ollama":
        raise click.ClickException(
            "model selection is only available for the Ollama provider; change in Settings"
        )
    if not no_download:
        client = OllamaClient(config.llm_base_url)
        if not client.is_running():
            raise click.ClickException("Ollama is not running; start it with `ollama serve`.")
        if model_id not in client.installed():
            try:
                _pull_llm_cli(model_id, client)
            except DownloadError as exc:
                raise click.ClickException(friendly_download_error(exc)) from exc
    updated = apply_config_update(
        config, {"llm": {"model": model_id, "cleanup_enabled": True}}
    )
    path = save_config(updated)
    console.print(f"[green]selected[/green] {model_id}  ·  {path}")
    return path


def _setup_cli(
    stt_id: str | None,
    llm_id: str | None,
    yes: bool,
    cleanup_level: str | None = None,
) -> None:
    from localflow.audio import list_input_devices
    from localflow.models import (
        LLM_MODELS,
        DownloadError,
        OllamaClient,
        available_stt_models,
        detect_hardware,
        is_stt_downloaded,
    )
    from localflow.setup_flow import (
        HOTKEY_OPTIONS,
        SetupChoices,
        apply,
        initial_choices,
        run_checks,
        try_dictation,
    )

    cfg = load_config()
    hardware = detect_hardware()
    defaults = initial_choices(cfg, hardware)
    available_models = available_stt_models(hardware)
    if yes:
        chosen_stt = stt_id or defaults.stt_id
        chosen_llm = (defaults.llm_id if llm_id is None else
                      None if llm_id.lower() == "none" else llm_id)
        if cfg.llm_provider != "ollama" and chosen_llm:
            raise click.ClickException(
                "LLM downloads are only available for Ollama; change the provider in Settings"
            )
        model = next((entry for entry in available_models if entry.id == chosen_stt), None)
        if model is None:
            raise click.ClickException(f"speech model is unavailable on this hardware: {chosen_stt}")
        if not is_stt_downloaded(model):
            _download_stt_cli(model)
        if chosen_llm and cfg.llm_provider == "ollama":
            client = OllamaClient(cfg.llm_base_url)
            if not client.is_running():
                raise click.ClickException("Ollama is not running; start it with `ollama serve`.")
            try:
                installed = client.installed()
            except DownloadError as exc:
                raise click.ClickException(str(exc)) from exc
            if chosen_llm not in installed:
                _pull_llm_cli(chosen_llm, client)
        choices = SetupChoices(
            chosen_stt,
            chosen_llm,
            defaults.input_device,
            defaults.hotkey,
            defaults.language,
            defaults.start_on_login,
            cfg.llm_provider,
            cleanup_level or defaults.cleanup_level,
            defaults.paste_last_hotkey,
            defaults.command_hotkey,
            defaults.polish_hotkey,
            defaults.prompt_hotkey,
            defaults.pause_media_while_dictating,
            defaults.max_recording_seconds,
            defaults.llm_fast_id,
        )
        try:
            path = apply(choices)
        except RuntimeError as exc:  # e.g. the native app owns the login agent
            raise click.ClickException(str(exc)) from exc
        console.print(f"[green]setup saved[/green] {path}")
        return

    console.print(f"[bold]Hardware:[/bold] {hardware.ram_gb:.0f} GB RAM · {hardware.free_disk_gb:.0f} GB free")
    console.print("[bold]Checks[/bold]")
    for check in run_checks(cfg):
        badge = "✓" if check.ok else ("?" if check.ok is None else "✗")
        console.print(f"  {badge} {check.label}: {check.detail}")
    stt_table = Table(title="Speech models", box=None)
    stt_table.add_column("id")
    stt_table.add_column("size")
    for model in available_models:
        stt_table.add_row(model.id, f"{model.size_mb:,} MB")
    console.print(stt_table)
    default_stt = stt_id if stt_id is not None else defaults.stt_id
    chosen_stt = click.prompt("Speech model", default=default_stt)
    model = next((entry for entry in available_models if entry.id == chosen_stt), None)
    if model is None:
        raise click.ClickException(f"speech model is unavailable on this hardware: {chosen_stt}")
    if not is_stt_downloaded(model) and click.confirm(f"Download {chosen_stt} now?", default=True):
        _download_stt_cli(model)

    if cfg.llm_provider == "ollama":
        llm_table = Table(title="Cleanup models (or none)", box=None)
        llm_table.add_column("id")
        llm_table.add_column("size")
        for llm_model in LLM_MODELS:
            llm_table.add_row(llm_model.id, f"{llm_model.size_mb:,} MB")
        llm_table.add_row("none", "raw transcript")
        console.print(llm_table)
        default_llm = (llm_id if llm_id is not None else defaults.llm_id) or "none"
        chosen_llm = click.prompt("Cleanup model", default=default_llm)
        if chosen_llm.lower() == "none":
            chosen_llm = None
        elif (chosen_llm not in {item.id for item in LLM_MODELS}
              and chosen_llm != defaults.llm_id):  # the configured model may be off-catalog
            raise click.ClickException(f"unknown cleanup model: {chosen_llm}")
        if chosen_llm:
            client = OllamaClient(cfg.llm_base_url)
            if not client.is_running():
                console.print("Ollama is not running; continue without cleanup or start `ollama serve` and rerun setup.")
                chosen_llm = None
            elif chosen_llm not in client.installed() and click.confirm(f"Download {chosen_llm} now?", default=True):
                _pull_llm_cli(chosen_llm, client)
            elif chosen_llm not in client.installed():
                chosen_llm = None
    else:
        console.print(
            f"LLM provider: {cfg.llm_provider}. Change provider or model in Settings."
        )
        chosen_llm = None

    chosen_cleanup_level = click.prompt(
        "Cleanup level",
        default=cleanup_level or defaults.cleanup_level,
        type=click.Choice(["light", "medium"]),
    )
    devices = ["System default", *list_input_devices()]
    device_default = defaults.input_device if defaults.input_device in devices else "System default"
    device = click.prompt("Microphone", default=device_default, type=click.Choice(devices))
    hotkey = click.prompt(
        "Hotkey",
        default=defaults.hotkey,
        type=click.Choice([value for value, _label in HOTKEY_OPTIONS]),
    )
    hotkey_labels = dict(HOTKEY_OPTIONS)
    console.print(
        Panel(
            "\n".join(
                [
                    f"Hold: {hotkey_labels.get(hotkey, hotkey)}",
                    "Double-tap: lock  ·  Esc: cancel",
                    f"Paste last: {defaults.paste_last_hotkey or 'disabled'}",
                    f"Command: {defaults.command_hotkey or 'disabled'}",
                    f"Polish: {defaults.polish_hotkey or 'disabled'}",
                    f"Prompt: {defaults.prompt_hotkey or 'disabled'}",
                ]
            ),
            title="Your shortcuts",
        )
    )
    pause_media = click.confirm(
        "Pause music while I talk?",
        default=defaults.pause_media_while_dictating,
    )
    language = click.prompt("Language (blank = autodetect)", default=defaults.language or "")
    if click.confirm("Try a five-second dictation now?", default=False):
        from localflow.stt import Transcriber

        transcriber = Transcriber(
            model_size=model.model_size,
            language=language or None,
            backend=model.backend,
        )
        transcript = try_dictation(
            5, "" if device == "System default" else device, transcriber
        )
        console.print(Panel(transcript or "No speech detected.", title="Practice transcript"))
    start_on_login = (
        click.confirm("Start LocalFlow on login?", default=defaults.start_on_login)
        if hardware.system == "Darwin" else False
    )
    choices = SetupChoices(
        chosen_stt, chosen_llm, "" if device == "System default" else device,
        hotkey, language or None, start_on_login, cfg.llm_provider,
        chosen_cleanup_level,
        defaults.paste_last_hotkey,
        defaults.command_hotkey,
        defaults.polish_hotkey,
        defaults.prompt_hotkey,
        pause_media,
        defaults.max_recording_seconds,
        defaults.llm_fast_id,
    )
    try:
        path = apply(choices)
    except RuntimeError as exc:  # e.g. the native app owns the login agent
        raise click.ClickException(str(exc)) from exc
    console.print(f"[green]setup saved[/green] {path}")


@cli.group(invoke_without_command=True)
@click.option("--cli", "cli_mode", is_flag=True, help="Use the terminal wizard.")
@click.option("--yes", is_flag=True, help="Use recommendations without prompts.")
@click.option("--stt", "stt_id", default=None, help="Speech model id for --yes.")
@click.option("--llm", "llm_id", default=None, help="Cleanup model id or none for --yes.")
@click.option(
    "--cleanup-level",
    type=click.Choice(["light", "medium"]),
    default=None,
    help="Cleanup level (light or medium).",
)
@desktop_launch.ui_options
@click.pass_context
def setup(
    ctx,
    cli_mode: bool,
    yes: bool,
    stt_id: str | None,
    llm_id: str | None,
    cleanup_level: str | None,
    ui_gpui: bool,
    ui_legacy: bool,
) -> None:
    """Open the setup window or configure LocalFlow in the terminal."""
    if ctx.invoked_subcommand is not None:
        return
    if yes and not cli_mode:
        raise click.UsageError("--yes requires --cli")
    if yes and stt_id and _stt_model(stt_id) is None:
        raise click.ClickException(f"unknown speech model: {stt_id}")
    if yes and llm_id and llm_id.lower() != "none":
        from localflow.models import LLM_MODELS

        if llm_id not in {model.id for model in LLM_MODELS}:
            raise click.ClickException(f"unknown cleanup model: {llm_id}")
    if cli_mode:
        _setup_cli(stt_id, llm_id, yes, cleanup_level)
        return
    # The window path only: --cli and the subcommands never reach the selector.
    desktop_launch.launch(
        desktop_launch.flag_choice(ui_gpui, ui_legacy), _open_legacy_setup, setup=True
    )


def _open_legacy_setup() -> None:
    from localflow.setup_window import main as window_main

    try:
        window_main()
    except ImportError as exc:
        if "tkinter" not in str(exc) and "_tkinter" not in str(exc):
            raise
        console.print("[red]tkinter is unavailable[/red] — install Python's Tk package and retry.")
        sys.exit(1)


@setup.command("install-app")
def setup_install_app() -> None:
    """Install the setup window as a LocalFlow Setup.app bundle."""
    from localflow.appbundle import (
        MAIN_APP_NAME,
        MAIN_BUNDLE_ID,
        MAIN_MODULE,
        install_app,
    )

    path = install_app(
        name="LocalFlow Setup.app",
        bundle_id="com.cortexrnd.localflow.setup",
        module="localflow.setup_window",
    )
    console.print(f"[green]installed[/green] {path}")
    main_path = install_app(
        name=MAIN_APP_NAME,
        bundle_id=MAIN_BUNDLE_ID,
        module=MAIN_MODULE,
        icon=True,
        full_plist=True,
    )
    console.print(f"[green]installed[/green] {main_path}")


@setup.command("uninstall-app")
def setup_uninstall_app() -> None:
    """Remove the LocalFlow Setup.app and LocalFlow.app bundles."""
    from localflow.appbundle import MAIN_APP_NAME, uninstall_app

    removed = [
        uninstall_app(name="LocalFlow Setup.app"),
        uninstall_app(name=MAIN_APP_NAME),
    ]
    if any(removed):
        console.print("[green]uninstalled[/green]")
    else:
        console.print("[dim]not installed[/dim]")


@cli.group(hidden=True)
def models() -> None:
    """List and manage local speech and cleanup models."""


@models.command("list")
@click.option("--kind", type=click.Choice(["stt", "llm"]), default=None)
def models_list(kind: str | None) -> None:
    from localflow.models import (
        LLM_MODELS,
        OllamaClient,
        available_stt_models,
        current_stt_id,
        detect_hardware,
        is_stt_downloaded,
        recommend,
    )

    cfg = load_config()
    hardware = detect_hardware()
    rec_stt, rec_llm = recommend(hardware)
    table = Table(box=None, header_style="bold")
    table.add_column("id")
    table.add_column("size")
    table.add_column("downloaded / installed")
    table.add_column("selected")
    table.add_column("recommended")
    if kind in (None, "stt"):
        for model in available_stt_models(hardware):
            table.add_row(
                model.id, f"{model.size_mb:,} MB",
                "downloaded" if is_stt_downloaded(model) else "not downloaded",
                "yes" if current_stt_id(cfg) == model.id else "",
                "yes" if rec_stt == model.id else "",
            )
    if kind in (None, "llm"):
        running = cfg.llm_provider == "ollama"
        installed = set()
        if running:
            client = OllamaClient(cfg.llm_base_url)
            running = client.is_running()
            installed = set(client.installed()) if running else set()
        for model in LLM_MODELS:
            table.add_row(
                model.id, f"{model.size_mb:,} MB",
                "managed by Settings" if cfg.llm_provider != "ollama" else
                "installed" if model.id in installed else
                "not installed" if running else "Ollama offline",
                "yes" if cfg.llm_provider == "ollama" and cfg.cleanup_enabled and cfg.llm_model == model.id else "",
                "yes" if rec_llm == model.id else "",
            )
    console.print(table)


@models.command("download")
@click.argument("model_id")
def models_download(model_id: str) -> None:
    model = _stt_model(model_id)
    if model is not None:
        _download_stt_model(model_id)
        return
    from localflow.models import LLM_MODELS

    if model_id not in {entry.id for entry in LLM_MODELS}:
        raise click.ClickException(f"unknown model: {model_id}")
    _pull_ollama_model(model_id)


@models.command("use")
@click.argument("model_id")
@click.option("--no-download", is_flag=True, help="Select the model without downloading it.")
def models_use(model_id: str, no_download: bool) -> None:
    model = _stt_model(model_id)
    if model is not None:
        _use_stt_model(model_id, no_download)
        return
    _use_ollama_model(model_id, no_download)


@cli.command()
def doctor() -> None:
    """Check LocalFlow's machine, audio, and Ollama prerequisites."""
    from localflow.setup_flow import run_checks

    table = Table(box=None)
    table.add_column("status")
    table.add_column("check")
    table.add_column("detail")
    for check in run_checks(load_config()):
        badge = "✓" if check.ok else ("?" if check.ok is None else "✗")
        table.add_row(badge, check.label, check.detail)
    console.print(table)


@cli.command()
def menubar() -> None:
    """Run the macOS menu bar app (mic icon, meeting control)."""
    from localflow.menubar import main as menubar_main
    menubar_main()


@cli.group("speakers", hidden=True)
def speakers() -> None:
    """Speaker labels for meetings: models, status and enrolled voices.

    Enrolled voices need [meetings] speaker_diarization and speaker_recognition on.
    """


@speakers.command("status")
@click.option("--json", "as_json", is_flag=True, help="Print JSON.")
def speakers_status(as_json: bool) -> None:
    """Show whether speaker-label models and the runtime are ready (offline)."""
    from localflow.diarization import models as diar_models

    info = {**diar_models.status(), **diar_models.flags(load_config())}
    if as_json:
        click.echo(json.dumps(info))
        return
    if info["models_ready"]:
        click.echo("models: ready")
    else:
        click.echo(f"models: not ready — {info['reason']}")
    for model in info["models"]:
        click.echo(f"{model['id']}: {'verified' if model['ready'] else model['reason']}")
    installed = "installed" if info["extra_installed"] else "not installed"
    click.echo(f"runtime (sherpa-onnx): {installed}")
    for name in diar_models.FLAG_NAMES:
        click.echo(f"{name}: {'true' if info[name] else 'false'}")


@speakers.command("download")
def speakers_download() -> None:
    """Download and verify the speaker-label models."""
    from localflow.diarization import models as diar_models
    from localflow.models import DownloadCancelled, friendly_download_error

    try:
        _progress(
            "Downloading speaker models",
            lambda update: diar_models.download_diarization_models(
                lambda done, total: update(
                    done, total, f"{done / 1_000_000:.0f}/{total / 1_000_000:.0f} MB"
                ),
            ),
        )
    except DownloadCancelled:
        raise click.Abort() from None
    except Exception as exc:
        raise click.ClickException(friendly_download_error(exc)) from exc
    console.print("[green]downloaded[/green] speaker models")


# ---- enrolled voices (speaker recognition). Every command goes through the local server,
# the single writer of the voiceprint registry. Raw audio uploads and the export use
# _local_send: loopback only, no proxies from the environment, no redirects.

MAX_ENROLL_UPLOAD_BYTES = 25 * 1024 * 1024  # = server.MAX_UPLOAD_BYTES
MAX_RECORD_SECONDS = 300


def _patch(path: str, json: dict | None = None) -> dict:
    try:
        resp = requests.patch(BASE + path, json=json, headers=_auth_headers(), timeout=30)
    except requests.ConnectionError:
        console.print(f"[red]server not running[/red] — {_START_SERVER_HINT}")
        sys.exit(1)
    if not resp.ok:
        console.print(f"[red]error:[/red] {_error_detail(resp)}")
        sys.exit(1)
    return resp.json()


def _delete(path: str) -> dict:
    try:
        resp = requests.delete(BASE + path, headers=_auth_headers(), timeout=60)
    except requests.ConnectionError:
        console.print(f"[red]server not running[/red] — {_START_SERVER_HINT}")
        sys.exit(1)
    if not resp.ok:
        console.print(f"[red]error:[/red] {_error_detail(resp)}")
        sys.exit(1)
    return resp.json()


def _local_base() -> str:
    """The server URL when the configured server is on this computer; else exit."""
    import ipaddress

    from localflow.server_url import base_url, client_host

    config = load_config()
    host = client_host(config.server_host)
    if host.lower() == "localhost":
        # A literal address, so a hosts-file or resolver entry can't send voice data elsewhere.
        host = "127.0.0.1"
    try:
        local = ipaddress.ip_address(host).is_loopback
    except ValueError:
        local = False
    if not local:
        click.echo("error: voice audio and exports only go to a LocalFlow server on this "
                   "computer (server_host is not a loopback address)", err=True)
        sys.exit(1)
    return base_url(host, config.server_port)


def _local_send(method: str, path: str, **kwargs) -> requests.Response:
    session = requests.Session()
    session.trust_env = False  # never route voice data through an environment proxy
    try:
        resp = session.request(method, _local_base() + path, headers=_auth_headers(),
                               timeout=600, allow_redirects=False, **kwargs)
    except requests.ConnectionError:
        console.print(f"[red]server not running[/red] — {_START_SERVER_HINT}")
        sys.exit(1)
    finally:
        session.close()
    if 300 <= resp.status_code < 400:  # .ok is True for 3xx; never follow or accept one
        console.print("[red]error:[/red] the server answered with a redirect; refusing it")
        sys.exit(1)
    if not 200 <= resp.status_code < 300:
        console.print(f"[red]error:[/red] {_error_detail(resp)}")
        sys.exit(1)
    return resp


def _wav_bytes(audio, sample_rate: int) -> bytes:
    """16-bit PCM mono WAV in memory."""
    import io
    import wave

    import numpy as np

    pcm = (np.clip(np.asarray(audio, dtype=np.float32), -1.0, 1.0) * 32767).astype("<i2")
    buf = io.BytesIO()
    with wave.open(buf, "wb") as wav:
        wav.setnchannels(1)
        wav.setsampwidth(2)
        wav.setframerate(int(sample_rate))
        wav.writeframes(pcm.tobytes())
    return buf.getvalue()


def _record_voice(seconds: int) -> bytes:
    from localflow.audio import Recorder

    config = load_config()
    recorder = Recorder(sample_rate=config.sample_rate, device=config.input_device or None)
    recorder.start()
    try:
        with console.status(f"recording {seconds}s — speak normally…"):
            time.sleep(seconds)
    finally:
        audio = recorder.stop()
    if len(audio) == 0:
        click.echo("error: nothing was recorded", err=True)
        sys.exit(1)
    return _wav_bytes(audio, config.sample_rate)


def _inside_vault(target: Path) -> bool:
    vault_path = load_config().vault_path
    if not vault_path:
        return False
    try:
        vault = Path(vault_path).expanduser()
        targets = {target.absolute(), target.resolve()}
        vaults = {vault.absolute(), vault.resolve()}
    except (OSError, RuntimeError, ValueError):
        return True  # can't tell: refuse rather than risk a synced folder
    return any(t == v or t.is_relative_to(v) for t in targets for v in vaults)


@speakers.command("list")
@click.option("--json", "as_json", is_flag=True, help="Print the server JSON (includes ids).")
def speakers_list(as_json: bool) -> None:
    """List enrolled voices: name, samples, enrolled at, voice model."""
    try:
        out = _get("/api/speakers")
    except requests.HTTPError as exc:
        click.echo(f"error: {_error_detail(exc.response)}", err=True)
        sys.exit(1)
    if as_json:
        click.echo(json.dumps(out))
        return
    if "embedder" in out:  # the server's own voice model is authoritative
        current_model = out["embedder"]
    else:
        from localflow.diarization.registry import embedder_id_for_backend

        current_model = embedder_id_for_backend(load_config().diarization_backend)
    rows = out.get("speakers") or []
    if not rows:
        click.echo("no enrolled speakers")
        return
    for s in rows:
        line = f"{s['name']}\t{s['samples']}\t{s['created']}\t{s['model_id']}"
        if s.get("model_id") != current_model:
            line += "\tneeds re-enrollment (different voice model)"
        click.echo(line)


@speakers.command("enroll")
@click.argument("name")
@click.option("--from-meeting", "meeting_id", help="Meeting id (see `lf meeting speakers`).")
@click.option("--speaker", "speaker_id", help="Speaker id in that meeting, e.g. S2.")
@click.option("--file", "audio_file", type=click.Path(exists=True, dir_okay=False,
                                                       path_type=Path),
              help="An audio clip of only this person speaking.")
@click.option("--record", "record_seconds", type=click.IntRange(1, MAX_RECORD_SECONDS),
              help="Record this many seconds from the microphone now.")
def speakers_enroll(name: str, meeting_id: str | None, speaker_id: str | None,
                    audio_file: Path | None, record_seconds: int | None) -> None:
    """Remember a voice under NAME, from one source: a meeting speaker, a file or the mic.

    Audio is sent only to the local server and is not retained there; some M4A/MP4 files
    need a short-lived private temporary copy while they are decoded.
    """
    sources = [meeting_id is not None, audio_file is not None, record_seconds is not None]
    if sum(sources) != 1:
        raise click.UsageError("use exactly one of --from-meeting, --file or --record")
    if (meeting_id is None) != (speaker_id is None):
        raise click.UsageError("--speaker goes with --from-meeting (and is required by it)")
    if meeting_id is not None:
        out = _post("/api/speakers",
                    {"name": name, "meeting_id": meeting_id, "speaker_id": speaker_id})
    else:
        _local_base()  # refuse a remote server before reading or recording any audio
        if audio_file is not None:
            if audio_file.stat().st_size > MAX_ENROLL_UPLOAD_BYTES:
                click.echo("error: audio file is larger than 25 MB", err=True)
                sys.exit(1)
            data, filename = audio_file.read_bytes(), audio_file.name
        else:
            data, filename = _record_voice(record_seconds), "recording.wav"
        out = _local_send("post", "/api/speakers", data={"name": name},
                          files={"file": (filename, data, "application/octet-stream")}).json()
        del data
    click.echo(f"enrolled {out['name']}")


@speakers.command("rename")
@click.argument("old")
@click.argument("new")
def speakers_rename(old: str, new: str) -> None:
    """Rename an enrolled voice (by name or id); applies to later meetings."""
    out = _patch(f"/api/speakers/{quote(old, safe='')}", {"name": new})
    click.echo(f"renamed to {out['name']}")


@speakers.command("forget")
@click.argument("name_or_id", required=False)
@click.option("--all", "forget_all", is_flag=True, help="Forget every enrolled voice.")
def speakers_forget(name_or_id: str | None, forget_all: bool) -> None:
    """Forget an enrolled voice (or --all) and erase stored voice data from every saved
    meeting. Names already written into transcripts are not changed."""
    if forget_all == (name_or_id is not None):
        raise click.UsageError("pass a NAME_OR_ID or --all")
    path = "/api/speakers" if forget_all else f"/api/speakers/{quote(name_or_id, safe='')}"
    out = _delete(path)
    click.echo(f"forgot {out.get('forgotten', 0)} speaker(s)")


@speakers.command("export")
@click.argument("directory", type=click.Path(file_okay=False, path_type=Path))
def speakers_export(directory: Path) -> None:
    """Copy enrolled voices (registry.json + .npy voiceprints) into a new or empty DIRECTORY
    on this computer. Not allowed inside the Obsidian vault (vaults get synced)."""
    target = directory.expanduser()
    if _inside_vault(target):
        click.echo("error: don't export voiceprints into the Obsidian vault", err=True)
        sys.exit(1)
    if target.exists() and (not target.is_dir() or any(target.iterdir())):
        click.echo("error: the export folder must be new or empty", err=True)
        sys.exit(1)
    from localflow.diarization.registry import RegistryError, write_bundle

    resp = _local_send("get", "/api/speakers/export")
    try:
        out_dir, count = write_bundle(resp.content, target)
    except (RegistryError, OSError) as exc:
        click.echo(f"error: {exc if isinstance(exc, RegistryError) else 'could not write'}",
                   err=True)
        sys.exit(1)
    click.echo(f"exported {count} speaker(s) to {out_dir}")
    click.echo("These files are voiceprints. Keep them private.")


@cli.group(hidden=True)
def agent() -> None:
    """Alias of `lf autostart` (launchd LaunchAgent on macOS)."""


def _autostart_install() -> None:
    platform = current()
    try:
        path = platform.autostart_install()
    except (RuntimeError, OSError) as exc:
        console.print(f"[red]error:[/red] {exc}")
        sys.exit(1)
    if platform.name == "darwin":
        console.print(f"[green]installed[/green] {path}")
        console.print("localflow starts on login and relaunches if it crashes; "
                      "a clean exit stays down until next login (KeepAlive).")
    else:
        console.print(f"installed: {path}")
        console.print("localflow will start at login")


def _autostart_uninstall() -> None:
    try:
        current().autostart_uninstall()
    except (RuntimeError, OSError) as exc:
        console.print(f"[red]error:[/red] {exc}")
        sys.exit(1)
    console.print("[green]uninstalled[/green]")


def _autostart_status() -> None:
    try:
        result = current().autostart_status()
    except (RuntimeError, OSError) as exc:
        console.print(f"[red]error:[/red] {exc}")
        sys.exit(1)
    console.print(result)


@agent.command("install")
def agent_install() -> None:
    """Alias of `lf autostart install` (launchd LaunchAgent on macOS)."""
    _autostart_install()


@agent.command("uninstall")
def agent_uninstall() -> None:
    """Alias of `lf autostart uninstall` (launchd LaunchAgent on macOS)."""
    _autostart_uninstall()


@agent.command("status")
def agent_status() -> None:
    """Alias of `lf autostart status` (launchd LaunchAgent on macOS)."""
    _autostart_status()


@cli.group()
def autostart() -> None:
    """Run localflow on login."""


@autostart.command("install")
def autostart_install() -> None:
    """Install autostart for the current platform."""
    _autostart_install()


@autostart.command("uninstall")
def autostart_uninstall() -> None:
    """Remove autostart for the current platform."""
    _autostart_uninstall()


@autostart.command("status")
def autostart_status() -> None:
    """Show current autostart status."""
    _autostart_status()


def _add_agents_group() -> None:
    # `lf agents` (plural): the headless agent launcher. Unrelated to the
    # hidden `lf agent` autostart alias; the two share no subcommand names.
    # Hidden until the launcher has a UI; it works the same either way.
    from localflow.agents.cli import agents as agents_group

    agents_group.hidden = True
    cli.add_command(agents_group)


_add_agents_group()


def main() -> None:
    cli()


if __name__ == "__main__":
    main()
