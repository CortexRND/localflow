# LocalFlow Rust HTTP server

`cargo run -p lf -- serve` binds the configured host/port (defaults
`127.0.0.1:8756`). Override with `--host` / `--port`.

The token comes from `lf_core::apitoken::load()`. Startup never creates or
rotates it. With no existing token, only `/healthz` and `/favicon.ico` bypass
authentication; restart after provisioning the token. Pass `X-Localflow-Token`
or the `token` query parameter; a nonempty header takes precedence. Auth uses
the decoded request path, independent of `Host` (including hostile hosts
containing `/?` or `/#`). Rejections return 401 on loopback `Host` and 403
otherwise; a valid token works regardless of `Host`. There are no CORS
exemptions.

The legacy browser Web HTML UI (`/`, `/settings`, `/api/launch-code`) has been
retired; `lf-server` is a pure REST API server.

## Core routes

| Routes | Implementation |
| --- | --- |
| `/healthz` | Unauthenticated health check (`{"ok": true}`) |
| `/api/config` GET/PUT | Config JSON, validation, atomic TOML save, local-only key protection, and restart-required field order |
| `/api/status` | Server status; loaded/autostart fields supplied by runtime backend |
| `/api/providers/llm`, `/api/providers/stt` | Built-in metadata; STT availability supplied by runtime backend |
| `/api/models`, `/api/test/llm` | STT catalogs/aliases and real Rust LLM clients, including endpoint-bound key protection |
| `/api/secrets` GET, `/api/secrets/{name}` PUT | Boolean status only, OS keychain writes, endpoint-bound activation slots |
| `/api/perf` GET | `?window=24h\|7d\|30d` (default `7d`, else 400) summary of the local perf ledger (`LOCALFLOW_PERF_LEDGER`) |
| `/api/autostart` GET/POST | Status via backend; POST validates boolean then delegates |
| `/api/speakers*`, `/api/meetings/{id}/speakers*`, `/api/diarization/status` | Speaker recognition and voiceprint routes |
| `/docs`, `/redoc`, `/docs/oauth2-redirect`, `/openapi.json` | Embedded token-gated API documentation and OpenAPI schema |

## Runtime integration

Implement `backend::Backend`, then pass it to
`ServerState::load_with_backend(Arc::new(backend))` and serve `router(state)`
with axum. `ServerState::new(config, token, backend)` provides an isolated
in-memory auth scope for tests. Blocking storage/provider/network operations run
in Tokio's blocking pool; slow LLM calls do not hold the config lock or block
health/auth requests.

The backend receives a coherent config snapshot plus the original method,
path, query, headers and body (including multipart boundaries). It owns runtime
validation/lifecycle. `lf-rs serve` links the transcription, meeting, and agent
backends, including recall and prompts. Registered backend routes:

* `/transcribe` (including the 25 MiB `Content-Length` rejection)
* `/meeting/templates`, `/meeting/status`, `/meeting/start`, `/meeting/notes`,
  `/meeting/chat`, `/meeting/stop`, `/meeting/dismiss`
* `/api/recall`, `/prompts`, `/prompts/{entry_id}/approve` and `/reject`
* `/api/autostart` POST
* `/api/agents/*` (when mounted via `ServerState::with_agents`)

Standalone `lf-server` callers that do not supply a backend get
`UnavailableBackend`, which returns HTTP 503 with `{"detail": "..."}`.
Non-upload bodies have an 8 MiB ceiling; chunked multipart bodies have a 26 MiB
ceiling (audio plus framing) before they reach the backend.

## Verification

Run workspace tests including `lf-server`'s in-process and live-HTTP integration
tests:

```sh
cargo test --manifest-path rust/Cargo.toml --locked -p lf-server -p lf
```
