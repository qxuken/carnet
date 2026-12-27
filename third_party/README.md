# Temporary Cargo patches

The root manifest selects these packages with `[patch.crates-io]`.
The separate fuzz workspace needs only the postcard patch.

## Unix accessibility

Carnet uses [Kui's patched AccessKit adapter](https://github.com/qxuken/kui/blob/v0.1.0-alpha.94/third_party/accesskit/README.md#using-kui-from-cratesio)
through a pinned Git revision. This keeps Linux accessibility and the
Secret Service keyring on zbus 6.9 or later. Cargo reads patches only
from the root manifest, so updating kui-native alone does not apply it.

Remove the patch once the released Unix adapter supports a fixed zbus.
Refresh the lockfile and verify that `cargo tree --locked --target
x86_64-unknown-linux-gnu -i zbus` shows only zbus 6.9 or later.

## Postcard

`serde_columnar` 0.3.14 enables postcard's default embedded collections,
which pull in heapless 0.7 and atomic-polyfill. The local crate re-exports
[postcard 1.2.0](https://github.com/jamesmunns/postcard/tree/f02e1047fb7fcab023000aa63ffca06fea44836e)
from the release commit with defaults off. Using a separate Cargo source
keeps the patch from resolving back to itself. Loro uses the standard
library codec. The adapter forwards its features and contains no codec code.

Remove both patches once the columnar dependency stops enabling those
defaults or postcard updates its collections. Run the note history tests
and check both lockfiles for older heapless releases.

After removing the postcard patch, delete its directory, refresh the affected
lockfiles and run `cargo audit --deny warnings` in each workspace.
