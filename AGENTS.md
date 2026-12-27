# Repository Guidelines

## Project Structure & Module Organization
Use `src/bot/` for Telegram routing, commands, handlers and middleware.
`src/services/` handles model requests, recap generation, delivery, rate
limiting and scheduling. Keep SQL access in `src/db/`, Redis keys and state
in `src/redis/`, health checks in `src/http/`, locale bundles in `locales/`,
bootstrap SQL in `migrations/{postgres,sqlite}/` and integration tests in
`tests/`. Record decisions in `docs/adr/` and parity evidence in `docs/parity/`.

## Go v1.2.0 migration

Use the final Telegram source and tests at Go
`91184ab4773e1590b38fc306e952f373da90c6eb`. Read the migration plan,
[ADR 0002](docs/adr/0002-go-v1-2-parity.md), the
[deviation register](docs/parity/go-parity-deviations.md) and the
[progress record](docs/parity/go-v1.2-progress.md) before changing parity
behavior. The older rich-recap ledger and ADR 0001 describe Go `02aee8c`.
Keep the Go checkout and research materials read-only. Slack, Discord and
web summarization are excluded. Preserve the legacy feedback callback.

## Build, Test, and Development Commands
Use Rust 1.99.1 with the committed lockfile. Run `cargo check --locked` for
a compile check and `cargo build --locked` to build. For each phase gate,
configure disposable loopback services as described in [README](README.md).
Set `IB_TEST_REDIS_PORT`, `IB_TEST_PG_PORT`, `IB_TEST_PG_PASSWORD`,
`IB_TEST_MTP_ARCHIVE` and `IB_REQUIRE_SERVICES=1`. The MTProto loopback
test builds only the local peer using a disposable Go archive as described
in the README. Run all three checks on the same revision.

```sh
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --no-fail-fast
```

Do not run the bot from the checkout. During parity work, use the plan's
guarded live launcher only for authorized test-bot scenarios. For offline
exercises use isolated directories, synthetic settings and fake endpoints.
Keep local PostgreSQL port 5432 and Redis port 6379 untouched.

## Coding Style & Naming Conventions
Target Rust 2024 idioms and keep indentation at four spaces. Use `snake_case` for modules, files, and functions, `CamelCase` for structs and enums, and clear command-oriented names such as `handle_recap` or `set_rates_per_day`. Prefer `anyhow::Result` for fallible flows and `tracing` for logs. Keep SQL in `sqlx::query` or `query_as::<_, T>` form so Postgres and SQLite remain compatible.

## Testing Guidelines
Place integration tests in `tests/*_tests.rs` and shared service fixtures in
`tests/support/`. Port the relevant Go regression test before implementation.
For persistence, cover explicit SQLite and disposable PostgreSQL initialized
by Rust and by the pinned Go schema. Exercise failures and concurrent updates
using deterministic synchronization. Never silently skip a required service.
Record any superseded assertion and its evidence in the progress record.
Retain equivalent negative coverage when changing a previous design decision.

## Commit & Pull Request Guidelines
Keep commits small and signed. Use English Conventional Commit subjects
of at most 50 characters and verify each signature with
`git verify-commit HEAD`. Check the intended diff for secrets, unrelated
changes and weakened tests. Keep migration commits local. Update `README.md`
and the relevant parity records for behavior changes. Include test evidence
and document configuration, locale and schema changes without private data.

## Security & Configuration Tips
Use only `.env.example` as a configuration reference. Document new runtime
variables there and in `README.md`. Keep secrets and private artifacts out
of tests, logs and commits. Maintain compatible PostgreSQL and SQLite
bootstrap files while preserving Go's ability to write shared PostgreSQL
tables. Never operate on production services during parity work.

## Agent skills

### Issue tracker

Issues are tracked as GitHub Issues on `zeta987/insights-bot-telegram-rs` via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

The five canonical triage roles use their default label strings (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `CONTEXT.md` + `docs/adr/` at the repo root. See `docs/agents/domain.md`.
