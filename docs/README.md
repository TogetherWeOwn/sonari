# Sonari docs

## Using the API

- [API guide](./user/README.md)
- [Get access](./user/install.md)
- [FAQ](./user/faq.md)
- [API contract](../workers/api/openapi.json)

---

## Working on Sonari

Start with the [development runbook](./operations/00_development.md) and the
[contribution policy](../CONTRIBUTING.md).

Internal docs preserve architectural decisions, trust boundaries, conventions, and cross-cutting
traps that the source alone does not explain. Most code changes do not need an internal
documentation update. Follow the [documentation rules](../AGENTS.md#documentation) before adding
anything.

### Internals (in reading order)

- [00 · Glossary](./internals/00_glossary.md)
- [01 · Architecture](./internals/01_architecture.md)
- [15 · Testing](./internals/15_testing.md)
- [17 · Scripts](./internals/17_scripts.md)

### Runbooks

- [00 · Development and local builds](./operations/00_development.md)
- [03 · Release](./operations/03_release.md)
- [04 · Launch alerts](./operations/04_launch-alerts.md)
- [05 · Smoke canary](./operations/05_smoke-canary.md)
- [06 · Cost metrics](./operations/06_cost-metrics.md)
- [07 · Production cost baseline (2026-12-05)](./operations/07_production-cost-baseline-2026-12-05.md)
- [08 · Key rotation](./operations/08_key-rotation.md)
- [09 · Fixture load test](./operations/09_load-test.md)
- [10 · Rehearsal callback](./operations/10_rehearsal-callback.md)
