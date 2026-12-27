FROM rust:1.96.0-slim-bookworm AS builder

ENV CARGO_BUILD_JOBS=1 \
    CARGO_INCREMENTAL=0 \
    CARGO_TERM_COLOR=never

WORKDIR /app

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
COPY xtask ./xtask
COPY benchmarks ./benchmarks
COPY fixtures/validation ./fixtures/validation
COPY schemas ./schemas

RUN cargo test --locked -p docsight-worker --test cgroup_pressure --no-run \
    && cargo build --locked --release -p docsight-cli --bin docsight \
    && mkdir -p /out \
    && set -- $(find /app/target/debug/deps -maxdepth 1 -type f -perm -111 -name 'cgroup_pressure-*' ! -name '*.d' ! -name '*.rlib' ! -name '*.so' | sort) \
    && test "$#" -eq 1 \
    && cp "$1" /out/cgroup_pressure_test \
    && test -x /app/target/release/docsight \
    && cp /app/target/release/docsight /out/docsight

FROM debian:12-slim AS runtime

WORKDIR /opt/docsight

COPY --from=builder /out/cgroup_pressure_test /opt/docsight/cgroup_pressure_test
COPY --from=builder /out/docsight /opt/docsight/docsight
COPY fixtures/validation /opt/docsight/fixtures/validation

ENV DOCSIGHT_EXPECT_CGROUP_V2_LIMIT=1 \
    DOCSIGHT_EXPECT_PSI=1 \
    DOCSIGHT_CONTAINER_BIN=/opt/docsight/docsight \
    DOCSIGHT_FIXTURES_DIR=/opt/docsight/fixtures/validation

ENTRYPOINT ["/opt/docsight/cgroup_pressure_test", "--test-threads=1", "--nocapture"]
