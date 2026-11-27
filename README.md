# openhunt-api-rust

Rust rewrite of the openHunt FastAPI backend (`openHunt/api`), targeting Render's
free web service: **0.1 CPU / 512 MB** — where the Python version currently OOMs.

## Contract

Behavior is pinned by specs extracted from the Python source + graphify knowledge graph:

| Spec | Contents |
|---|---|
| `docs/specs/SPEC_API.md` | every endpoint, schemas, aliases, cookies, error bodies |
| `docs/specs/SPEC_DB.md` | final consolidated DDL, migration history, session semantics |
| `docs/specs/SPEC_LOGIC.md` | scoring/signals/roles/CV/discovery algorithms + test vectors |
| `docs/specs/SPEC_INFRA.md` | auth crypto, env vars, AI client, collectors, scheduler, Docker |
| `docs/specs/SPEC_TESTS.md` | behaviors pinned by the Python test suite |

## Stack

- **axum** + **tokio** (2 worker threads for 0.1 CPU)
- **sqlx** (PostgreSQL, rustls) — same schema as the Alembic head; same data works unmodified
- Pure-Rust crypto (`argon2`, `jsonwebtoken`, `sha2`) — no openssl
- `reqwest` (rustls) for collectors / AI / Gmail / Common Crawl

## Memory discipline (512 MB target)

- release profile: `lto=fat`, `codegen-units=1`, `panic=abort`, `strip`
- tokio worker threads = 2; small sqlx pool (bounded, `max 5`)
- upload size caps; streaming/parse-then-drop for PDFs
- no per-request unbounded buffers; JSON payloads parsed streaming via serde
- typical RSS target: < 60 MB (vs ~300+ MB Python baseline)

## Layout

```
src/            axum routes + services (see main.rs module map)
migrations/     sqlx migrations == alembic head state
docs/specs/     behavior contract (source of truth for parity)
```

## Run

```
cargo run --release          # needs DATABASE_URL (Postgres)
cargo test                   # unit tests incl. scorer vectors from Python tests
```
