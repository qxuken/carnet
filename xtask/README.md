# Carnet tooling

From the repository root, run `cargo xtask --help`. Each task has its own
`--help`. The alias builds the locked, standalone [Rust workspace](Cargo.toml).
It also works in the release workflow's sparse checkout with just
`.cargo/config.toml`, `rust-toolchain.toml` and `xtask/`. Tasks that build Carnet need the full tree.

| Command | Use |
|---|---|
| `cargo xtask web build` | Build wasm, stage public assets, run Vite and compress the output. Run `npm ci --prefix web` first. |
| `cargo xtask web dev` | Start Vite after running the wasm task. |
| `cargo xtask web check` | Check Svelte and TypeScript. |
| `cargo xtask web test` | Run Vitest. Pass a path to select tests. |
| `cargo xtask web wasm` | Regenerate the viewer bindings with the pinned wasm-bindgen CLI. |
| `cargo xtask web bundle` | Run Vite and compression with previously built bindings. |
| `cargo xtask web compress [DIRECTORY]` | Generate gzip files and Brotli files when the brotli executable is installed. |
| `cargo xtask web fonts` | Generate WOFF2 fonts and copy licenses. Set `PYTHON` to an interpreter with fontTools and Brotli. |
| `cargo xtask icons` | Render the PNG and ICO assets with resvg and ImageMagick, plus ICNS on macOS. Both asset generators accept `--output DIR`. |
| `cargo xtask perf record NOTE OUTPUT [MODE] [SECONDS] [BINARY]` | Capture one macOS Instruments run and analyze it. Use a fresh output directory. |
| `cargo xtask perf analyze ROOT` | Compare saved traces or use `--single-case` for one capture and optional performance thresholds. |
| `cargo xtask package mac` | Build the Apple silicon app and DMG on macOS. |
| `cargo xtask package windows` | Build the x64 installer and portable ZIP. Cross-builds use cargo-xwin, LLVM and Docker. |
| `cargo xtask package linux [--arch x64\|arm64\|both]` | Build Linux archives in Docker, including the end-user installer. |
| `cargo xtask package all` | Build all three platforms from macOS. |
| `cargo xtask package verify` | Validate the five release files and write `dist/SHA256SUMS`. Accepts `--directory` and `--version`. |
| `cargo xtask package setup` | Provision the disposable Debian build container used by Docker and release CI. |
| `cargo xtask ci tested-tree WORKFLOW [PATHS]...` | Check whether a merge can reuse a recent successful test run. |
| `cargo xtask ci check-tag` | Resolve the current release tag and require the tested commit before changing a draft. |
| `cargo xtask ci release-mac start` and `join ID` | Dispatch and supervise the signed Mac job in GitHub Actions. These commands can start real builds. |
| `cargo xtask test backup [SUITES]...` | Run all backup tests or select `alerts`, `retention`, `continuity`, `restore-guard`, `vault` or `backup`. |
| `cargo xtask test browser [--storage]` | Run the Playwright offline drill. Add storage to rehearse full disaster recovery. |
| `cargo xtask backup --help` | List archive operations, including `capture`, `verify`, `drill`, `restore` and `rotate`. |

The npm commands in `web/` use the same Rust tasks. Use `--` to pass flags
through to Vite, svelte-check or Vitest, e.g. `cargo xtask web dev -- --host localhost`.
See [CONTRIBUTING](../CONTRIBUTING.md) for platform tools,
browser setup and test services. The runner builds the server with the
features required by the drill and keeps a private copy for the run so a
parallel workspace build cannot change it between launches. Set
`CARNET_TEST_BINARY` to reuse a particular
server executable. The runner looks for Playwright in the configured Cargo
target directory's `browser-tests/node_modules`, then in the default
`target/browser-tests/node_modules` and the existing `NODE_PATH`.
The `alerts` and `retention` suites also work in a sparse tooling checkout
with a prebuilt runner and Python.

## Clean checkout and release checks

Use rustup to pick up the repository's Rust 1.100.1 pin. The tooling
workspace needs no Node or Python to compile. For the production web app,
use Node 24.24.0 and the Brotli CLI to match CI. From the checkout root run

```sh
rustup target add wasm32-unknown-unknown
cargo install --locked wasm-bindgen-cli --version 0.2.129
npm ci --prefix web
cargo xtask web build
cargo xtask web check
cargo xtask web test
```

The CI build separates `web wasm` and `web bundle` so it can run the tests
in between. Both paths stage the bundle beside its destination. An interrupted
build can leave a hidden `.carnet-build-*` directory. A retry uses a fresh
stage. On filesystems without directory exchange, the last build may be
parked at `dist.xtask-previous` during replacement. If the destination is
missing after an interruption, rename the parked directory back to `dist`
or rerun the build. If both exist, inspect them before removing either.

Linux tarballs and Windows portable ZIPs use fixed entry ordering, modes
and timestamps. Identical input files produce identical archives. Release
builds remap checkout, Cargo and Rust paths. Explicit Rust flags, different
SDKs, signing timestamps, notarization and disk image metadata can still
change the bytes of native releases.

Run `cargo xtask package verify` after assembling a single version in
`dist/`. It checks the expected filenames, reads both tarballs and the ZIP
through their checksums, and checks that the DMG and installer are nonempty.
It replaces the checksum file only after all checks pass. Release CI passes
`--version` from the full checkout since the assembly job has a sparse tree.
The checksum file records this build. Keep a trusted copy separately for
later comparisons. Signing and platform installation need separate checks.

## Backup hosts

Use the [backup prerequisites](../crates/carnet-server/README.md#verified-postgresql-and-s3-backups),
[recovery instructions](../docs/RECOVERY.md) and
[immutable storage guide](../docs/IMMUTABLE-BACKUPS.md).
The backup command requires Python 3.10+ on a POSIX host. Its library uses
the standard library and the storage clients described in those guides.

For scheduled jobs, build once in a trusted, fixed checkout. For example,
from `/opt/carnet` with the default target directory, run

```sh
cargo build --locked --release --manifest-path xtask/Cargo.toml
/opt/carnet/xtask/target/release/xtask backup verify /srv/backups/carnet --max-age-hours 36
```

Keep the checkout and its matching Python library at their build location.
Rebuild after updating or relocating it. The [cron example](../packaging/server/carnet-backup.cron.example)
uses this executable directly without a Cargo invocation. Update existing jobs
to use `xtask backup capture` for capture and `xtask backup ACTION` for the
other operations. Archive formats, receipt files and environment settings stay
the same. Keep credentials outside the checkout.

## Reusing the tooling

Keep CLI parsing and dispatch in [main.rs](src/main.rs) and task logic in
the [library](src/lib.rs). Reuse the workspace metadata and process helpers.
Use `build_artifact` to get the executable or library Cargo actually produced.
Compose `web::wasm`, `web::bundle` and `web::compress` independently or run
`web::build` for the whole viewer. Use `perf::single_case` and `perf::comparison`
to get JSON without starting Instruments, and `Limits::accepts` to apply thresholds.

Use `backup::command`, `test::command`, `web::dev`, `web::check` and `web::test`
to construct child processes. These return a `Command` so callers can set the
environment, capture output and keep control of their own process. Pass the
path to the compiled xtask binary to `test::command` for nested operations.
The CLI hands control to these commands on Unix so cancellation reaches
the worker.

[Storage operations](python/carnet_backup) and [browser scenarios](browser)
remain in the runtimes used by their clients. They share a single Rust command
interface. The integration fixtures invoke the already-built runner to test
that interface without recursively compiling it. The Linux tarball's
`install.sh` runs on the recipient's machine without Rust.

```sh
cargo fmt --manifest-path xtask/Cargo.toml --check
cargo test --locked --manifest-path xtask/Cargo.toml
cargo clippy --locked --manifest-path xtask/Cargo.toml --all-targets -- -D warnings
cargo xtask test backup alerts retention
```
