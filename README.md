# Sonari

A private Rust API over a music store's catalog, running as one Cloudflare Worker. It serves search and album, track, artist, playlist, label and genre metadata with normalised credits, ISRC/UPC, quality info and cover URLs. The owner's download side adds signed file URLs, tagged downloads and R2 album jobs.

Every path except `/health` needs an API key (`Authorization: Bearer <key>`). The contract is [`workers/api/openapi.json`](./workers/api/openapi.json), also served at `/v1/openapi.json`.

## Documentation

- [API guide](./docs/user/README.md)
- [Architecture](./docs/internals/01_architecture.md)
- [Release runbook](./docs/operations/03_release.md)
- [Key rotation](./docs/operations/08_key-rotation.md)

[All docs](./docs/README.md) has the full list.

## Contributing

We have limited review capacity. Small, focused fixes are the most likely to be merged. Features need an approved discussion first.

- Read [CONTRIBUTING.md](./CONTRIBUTING.md) before you report a bug or open a pull request.
- Put feature requests in [Ideas](https://github.com/TogetherWeOwn/sonari/discussions/categories/ideas).
- Build from source with the [development runbook](./docs/operations/00_development.md#first-checkout). The [architecture overview](./docs/internals/01_architecture.md) explains how it works.

## Licence

Copyright (c) 2026 TWO Gaming LLC. All rights reserved. No licence is granted; see [LICENSE](./LICENSE).
