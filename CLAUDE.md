# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

NUMRuster is a Rust port of the Go application NUMParser 1.12. It runs on the same Linux, Windows, macOS, FreeBSD and Android platforms. One process scrapes the Rutor tracker, matches torrents to TMDB, builds Gemini-generated film collections, and serves search plus release files over HTTP. `README.md` (in Russian) is the user-facing reference for settings, endpoints and schedules.

`AGENTS.md` is the shorter, tool-neutral contributor guide. Keep the two files consistent when commands or conventions change.

## Commands

Requires Rust 1.98+ and a C compiler. `build-all.sh` also needs Zig, `cargo-zigbuild`, the Android NDK, `rust-src` and Clang; see `README.md`.

```bash
cargo build --locked
./scripts/check.sh                               # rustfmt, Clippy (-D warnings), tests, JS syntax, optional jsdom UI tests
cargo test --locked --test pipeline              # one integration test file
cargo test --locked --test pipeline full_scan    # one test by name substring
cargo test --locked --lib store::                # unit tests of one module
cargo bench --locked --bench catalog             # offline; NUMRUSTER_BENCH_ROWS sets the size
./build.sh                                       # native release ZIP and SHA-256 in dist/
./build-all.sh [PLATFORM...]                     # cross-compile all platforms, or only the named ones
python3 scripts/smoke.py target/release/numruster  # real TCP on 127.0.0.1, no external APIs
```

Running the binary without a mode flag immediately starts all jobs against the live tracker, TMDB and Gemini, and spends API quota. For local work use `cargo run --locked -- --data-dir DIR --serve-only`, or `--check-config` to validate settings only. With `domain` set, `--serve-only` still requests a certificate. Every mode requires the TMDB key, and also the Gemini key unless `collections` is `false`.

Releases are built by `.github/workflows/release.yml` when a `v*` tag is pushed, or manually for an existing tag. The tag must equal `v` plus the version in `Cargo.toml`. The platform list comes from `build-all.sh --list`. `.github/workflows/audit.yml` checks `Cargo.lock` and jQuery for known vulnerabilities on every push to `master`, on pull requests and weekly.

`web/public/js/jquery.min.js` is the unmodified official file, so its hash can be compared with the jQuery CDN.

## Architecture

`main.rs` parses the CLI and opens `Jobs`, which owns the `Store` and the web `App`. The HTTP server and the scheduler run side by side in one `select!`; jobs themselves run strictly one after another.

Data flow of a job (`Jobs::process` in `src/jobs.rs`):

1. `scan.rs` (only `releases`) walks 11 tracker categories concurrently, with pages sequential within each. `parser/` turns HTML into `Torrent` rows, and `Store::save_page` commits each page together with its resume cursor.
2. `Jobs::refresh` drains changed rows from the store and swaps in a new `Arc<Catalog>` through a `watch` channel.
3. `releases::Publisher` selects rows from that snapshot, resolves them with `Tmdb::resolve`, and writes the release files. `releases/filters.rs` limits films and series by year and rating. `releases/kinopoisk.rs` builds the `kp_*_id.json` files, and `collections.rs` adds the Gemini collections with covers from `cover/`. Both are further `impl Publisher` blocks.
4. A second refresh picks up newly discovered IDs, then `export::save_catalog` writes `rutor.ls`.

Key design points:

- **Search snapshot:** `Catalog` (`src/search.rs`) is an immutable in-memory inverted index over all rows. Search never queries SQLite.
- **Change tracking:** `Store` relies on a TEMP table and triggers on its own connection, so writes made through any other connection never reach the running catalog.
- **Portable dependencies:** the platforms include big-endian and 32-bit MIPS without an FPU. Avoid crates that need system libraries, 64-bit atomics or a TLS library other than `rustls` with `ring`.
- **SQLite** is bundled through `libsqlite3-sys`. The wrapper in `src/store/sqlite.rs` accepts only static SQL and text parameters, and reads only the first column, which must be non-null text.
- **TMDB matching:** `Tmdb::resolve` tries the cached match by hash, then the IMDb ID from the row or tracker page, then a title search within one year. It accepts only an unambiguous candidate. Cached entities are keyed by media kind and ID. Search results are replaced with full details, series are refreshed weekly, and a logo is requested once per title.
- **Outbound HTTP:** everything goes through `Http` (`src/http.rs`), which owns retries and delegates to the `Transport` trait. The real transport, `Network`, adds per-service credentials. Proxies apply only to the tracker and TMDB.
- **Configuration:** `config.yml` is read by a small custom parser for flat scalars, not a YAML library. Precedence is CLI, environment, file, defaults. Each job re-reads it, and each search re-reads the host; a port change needs a restart.
- **Paths:** without `--data-dir`, config and `public/releases/` live in the working directory, while the database, `rutor.ls`, `collections.json`, `aig.key` and hook scripts live next to the executable (`Paths` in `src/files.rs`).
- **Web assets:** `build.rs` embeds `web/public/{css,js,img}` and `src/web.rs` includes the HTML, so frontend edits need a rebuild. New asset file types need a MIME entry in `build.rs`.

## Invariants

- **Go compatibility:** output must match NUMParser 1.12, apart from the additional `poster_path`, `backdrop_path` and `logo` fields and the filters listed in `README.md`. `tests/fixtures/*.go.json` are reference outputs from the Go version, so do not regenerate them from Rust output. Easily broken details are the PascalCase `Torrent` fields with `IMDBID` and `KPID`, `null` for missing `Names`, gzip for `/releases/*.json`, and raw DEFLATE for `rutor.ls`.
- **Keep the last good release:** a failed or empty result must not replace a published file. Write through `files::atomic_write`.
- **Settings are for the local network only:** `local_only` in `src/web.rs` accepts loopback, private and link-local peers and checks `Host` (against DNS rebinding), `Origin` and forwarding headers, while search and releases are public. `host` appears in public output and must never contain credentials.
- **HTTPS access from outside:** `src/https/` serves the same routes on a second port, 8443 by default. `guard` requires a session for everything except the login page and its assets, even for LAN peers, because routers can hide the real address. Settings sent there must go through `hide_secrets`. `httpspassword` is stored in `config.yml`, created on the first start, and no settings API may return or change it. The plain HTTP port must never accept the password.
- **Certificates:** `src/https/certificate.rs` chooses between `--ssl-cert`, Let's Encrypt and self-signed. `acme.rs` passes the tls-alpn-01 challenge through `tls/challenge.pem`, so `--ssl-certgen` works while the server runs. Test ACME changes against Pebble with `ACME_DIRECTORY` and `ACME_CA_FILE`, never against production limits.
- **Never log secrets:** transport errors are deliberately replaced with generic messages because URLs can include proxy credentials.
- The legacy bbolt file `db/numparser.db` must never be modified. Only `--migrate FILE` opens it, read-only, through the reader in `src/migrate/bolt.rs`. The `tests/fixtures/numparser-*.db` files were written by the Go code on little-endian and big-endian CPUs.

## Tests

Tests make no external requests. Integration tests inject `Fake` from `tests/common/mod.rs` through `Http::with_transport`; it maps a `Request` to a `Reply`, and handlers usually panic on unexpected paths. Retry tests use Tokio's paused clock.

## Conventions

- **Markdown:** use one top-level heading per document, title case for section headings, backticks for paths and commands, and two-space indents for nested lists. Check root files for trailing whitespace with `grep -n '[[:blank:]]$' ./*.md`; no output means none.
- **Tests:** name them after observable behavior, such as `rejects_empty_input`, and cover boundary cases. Every bug fix needs a regression test that fails before the fix.
- **Commits:** use short, imperative subjects such as `Document local setup`.
- **Pull requests:** explain the change and its purpose, link related issues, and list the checks run with their results. Include screenshots for visible UI changes.
