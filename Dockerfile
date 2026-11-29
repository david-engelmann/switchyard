FROM rust:1.91.1-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY bindings ./bindings
COPY src ./src
RUN cargo build --release --locked --bin switchyard \
    && strip /src/target/release/switchyard

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 65532 switchyard \
    && useradd --uid 65532 --gid 65532 --create-home --shell /usr/sbin/nologin switchyard \
    && mkdir -p /work \
    && chown switchyard:switchyard /work
COPY --from=builder /src/target/release/switchyard /usr/local/bin/switchyard
USER 65532:65532
WORKDIR /work
ENTRYPOINT ["switchyard"]
