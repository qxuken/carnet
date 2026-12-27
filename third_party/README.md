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

## Font discovery

The fontdb adapter exposes 0.24's types and feature flags to kui's 0.23
callers. This uses the same database as Carnet's SVG renderer and removes
the dependency on ttf-parser. Remove it once kui accepts fontdb 0.24 or
later.

## Wayland window titles

The MIT-licensed [sctk-adwaita 0.10.1](https://github.com/PolyMeilex/sctk-adwaita/tree/d5f343c45c04d4a026db57f76760819b7325db00)
frame keeps the Smithay 0.19 interfaces required by winit 0.30. The
title font configuration, preferences, renderer and renderer tests come
from [sctk-adwaita 0.11.1](https://github.com/PolyMeilex/sctk-adwaita/tree/ea5939eca352d39fd0b7b9160fb2633da4bc6cc7/src/title).
The manifest accepts the `ab_glyph` feature name requested by winit.
The frame always constructs the Skrifa renderer, which uses the system
title font and falls back to Carnet's bundled [Inter](../assets/fonts/Inter-OFL.txt).
This avoids owned_ttf_parser and ttf-parser.

Remove the local frame once winit can select an upstream renderer without
these dependencies. Run `cargo test --locked -p sctk-adwaita` on Linux
and check client-side titles at different scales.

After removing a patch, delete its directory, refresh the affected
lockfiles and run `cargo audit --deny warnings` in each workspace.
