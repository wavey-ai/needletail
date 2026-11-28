# Qualification and benchmark tooling

The Python in this repository is legacy tooling. It provisions and exercises
temporary test meshes, runs benchmark and test fixtures, and collects or
reports their results. The historical chart renderers live alongside their
[benchmark evidence](../docs/real-world-tests/evidence/2026-11-24-transport-comparison/).
The [Operations preview](../mission-control/README.md#documentation-and-qualification-preview)
uses Python to serve fixtures locally. Existing commands retain their paths so
recorded runs and fixtures remain reproducible.

The original Operations installer and its fixture are under
`legacy/operations-installer/`. Use the [Rust Operations installer](../deploy/README.md#operations-discovery)
when provisioning a host.

The Rust production services and browser applications are built from `src/`,
`crates/`, `mission-control/src/`, and `player/src/`. Use Rust for new
production code. Keep the legacy tooling out of production artifacts and
service startup paths.
