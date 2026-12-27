# Temporary Cargo patches

The root manifest selects these packages with `[patch.crates-io]`.
The separate fuzz workspace needs only the postcard patch.
See [AccessKit](accesskit/README.md) for the Unix accessibility adapter.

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

After removing a patch, delete its directory, refresh the affected
lockfiles and run `cargo audit --deny warnings` in each workspace.
