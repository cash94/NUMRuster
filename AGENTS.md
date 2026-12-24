# Repository Guidelines

NUMRuster is a Rust port of the Go application NUMParser 1.12 for Linux, Windows, macOS, FreeBSD and Android. It scrapes the Rutor tracker, matches torrents to TMDB, builds film collections with Gemini, and serves search and release files over HTTP. `README.md` (in Russian) documents settings, endpoints and schedules.

## Project Structure

- `src/`: application code. `main.rs` is the entry point, `jobs.rs` runs and schedules the work, and `web.rs` serves HTTP. Larger areas have their own directories: `parser/`, `store/`, `releases/` and `cover/`.
- `web/public/`: frontend files. They are embedded in the binary at compile time, so rebuild after editing them.
- `assets/`: voice-over reference lists.
- `tests/`: integration tests, with shared helpers in `tests/common/` and sample inputs in `tests/fixtures/`.
- `benches/`: the offline catalog benchmark.
- `scripts/`: check, smoke test and license notice scripts.

`CLAUDE.md` describes the architecture and data flow in more detail.

## Build, Test, and Development Commands

Building requires Rust 1.98+ and a C compiler. Cross-compilation tools are listed in `README.md`. Run commands from the repository root.

- `cargo build --locked`: debug build.
- `./scripts/check.sh`: formatting, Clippy, tests and JavaScript syntax. Run it before submitting a change.
- `cargo test --locked --test pipeline full_scan`: a single integration test, selected by name.
- `cargo bench --locked --bench catalog`: benchmark.
- `./build.sh`: native release ZIP and checksum in `dist/`.
- `./build-all.sh [PLATFORM...]`: binaries for all or the named platforms.
- Pushing a `v*` tag that matches the version in `Cargo.toml` publishes a release through GitHub Actions.
- `.github/workflows/audit.yml` checks dependencies for known vulnerabilities on pushes to `master`, on pull requests and weekly.
- `python3 scripts/smoke.py target/release/numruster`: smoke test over local TCP, after a release build.
- `cargo run --locked -- --data-dir DIR --serve-only`: local server without background jobs.

Without a mode flag, the binary immediately contacts the live tracker, TMDB and Gemini, and spends API quota. Every mode that starts the application, including `--serve-only` and `--check-config`, requires both API keys to be set.

## Coding Style and Naming

Format Rust code with `cargo fmt --all`. Clippy warnings are errors: `cargo clippy --all-targets --locked -- -D warnings`. Keep `unsafe` code inside the SQLite wrapper `src/store/sqlite.rs`, with a `SAFETY` comment on each block.

In Markdown, use one top-level heading per document, title case for section headings, and backticks for paths and commands. Indent nested list items with two spaces. Run `grep -n '[[:blank:]]$' ./*.md` to find trailing whitespace. No output means no matches.

## Testing Guidelines

Put unit tests in a `tests` module beside the code and integration tests in `tests/`. Tests must not contact external services: inject the `Fake` transport from `tests/common/mod.rs`. No coverage threshold is defined.

Test both typical inputs and boundary cases. Name tests after observable behavior, such as `rejects_empty_input`. For bug fixes, add a regression test that fails before the fix and passes afterward.

The `tests/fixtures/*.go.json` files are reference outputs from NUMParser 1.12. Do not regenerate them from Rust output to make a test pass.

## Compatibility and Security

- Keep JSON field names, file names and compression formats compatible with NUMParser 1.12.
- A failed job must leave the previously published release files intact.
- Settings routes accept connections from the local network only, or through the password-protected HTTPS port in `src/https/`, which never returns stored keys. Search and release files are public.
- Never commit or log API keys or proxy credentials. `config.yml` and `aig.key` are ignored by Git.
- Never modify the legacy database `db/numparser.db`. Only `--migrate FILE` may open it, read-only.

## Commits and Pull Requests

Use short, imperative commit subjects such as `Document local setup`. Run `git diff --cached --check` to check staged changes for whitespace errors.

In each pull request, explain the change and its purpose, link any related issue, and list the checks you ran with their results. Include screenshots for visible UI changes.
