# Optional Linux cgroup v2 and PSI Validation Container

This container image is strictly optional and does not alter local offline builds or tests. It validates `OsPressureProbe`, `MemoryCoordinator`, real heap eviction under Linux cgroup v2 memory caps, `/proc/pressure/memory` PSI parsing, and offline `docsight` CLI execution (`inspect` and `render`) inside an isolated container with no network access.

## Build

Run from the repository root:

```sh
docker build -f docker/linux-memory-pressure/Dockerfile -t docsight-linux-memory-pressure:local .
```

The builder stage uses `rust:1.96.0-slim-bookworm` (matching `rust-toolchain.toml`) with `CARGO_BUILD_JOBS=1` and `CARGO_INCREMENTAL=0` to keep peak builder RAM low.

## Run Offline

Standard 192 MiB cgroup v2 memory cap:

```sh
docker run --rm --network=none --memory=192m --memory-swap=192m --memory-reservation=96m docsight-linux-memory-pressure:local
```

Tighter 128 MiB cgroup v2 memory cap:

```sh
docker run --rm --network=none --memory=128m --memory-swap=128m --memory-reservation=64m docsight-linux-memory-pressure:local
```

The runtime image contains only `/opt/docsight/cgroup_pressure_test`, `/opt/docsight/docsight`, and `/opt/docsight/fixtures/validation`, and runs the compiled Rust test binary directly with no shell, Python, or Node scripts.

## Environment Variables

- `DOCSIGHT_EXPECT_CGROUP_V2_LIMIT=1`: fails closed if live cgroup v2 limits are missing.
- `DOCSIGHT_EXPECT_PSI=1`: fails closed if `/proc/pressure/memory` is unreadable or `psi_some_avg10_millipct` is `None`.
- `DOCSIGHT_CONTAINER_BIN=/opt/docsight/docsight`: runs `--agent inspect` on `sample_headings.docx` and `--agent render --page 1 --dpi 72` on `sample_render.pdf` under the active cgroup limit.
- `DOCSIGHT_FIXTURES_DIR=/opt/docsight/fixtures/validation`: directory containing validation fixtures.
