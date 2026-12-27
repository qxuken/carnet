# Temporary AccessKit Unix patch

[RUSTSEC-2026-0724](https://rustsec.org/advisories/RUSTSEC-2026-0724.html)
requires zbus 6.9.0 or later. The released AccessKit Unix adapter and its
AT-SPI dependencies require zbus 5. Carnet patches `accesskit_unix`
through `kui-native` and `accesskit_winit` to keep Unix accessibility enabled.
The Linux Secret Service store uses the same zbus through
`zbus-secret-service-keyring-store` 2.

## Source and changes

These are the sources of `accesskit_unix` 0.24.2 and
`accesskit_atspi_common` 0.21.2 from crates.io, both from
[AccessKit 6d0a5fe](https://github.com/AccessKit/accesskit/tree/6d0a5fef47a2b4a4395b8689eb6db9d35874f7f8/adapters).
The original MIT and Apache-2.0 licenses are included here.

- Both manifests use standalone package metadata and pin the same revision
  of [AT-SPI's zbus 6 port](https://github.com/odilia-app/atspi/pull/391).
  The Unix adapter depends on the local translation layer by path.
- Wire types and derives come from zbus 6. The adapter uses the typed
  AT-SPI object reference for `Embed`. A successful new interface
  registration now returns `None`.
- zbus drives its own connections. The adapter keeps its event loop and
  drops the old executor wrapper and manual connection polling.

## Verification and removal

Run these from the workspace root on Linux to test both excluded crates
against the workspace lockfile.

```sh
cargo test --locked -p accesskit_atspi_common -p accesskit_unix
cargo tree --locked -i zbus
cargo audit
```

Once `accesskit_winit` resolves a released adapter with a patched zbus,
remove the workspace patch, its `exclude` entry and this directory.
Refresh the lockfile and confirm the Linux dependency tree and audit
still contain no affected zbus version.
