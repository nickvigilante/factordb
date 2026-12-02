# syntax=docker/dockerfile:1

# Builder and runtime share a Debian release, so the binary's glibc matches.
FROM docker.io/library/rust:1.100-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# The cache mounts are not part of the image, so the binary is copied out in the same step.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
    && cp target/release/factordb /usr/local/bin/factordb

FROM docker.io/library/debian:trixie-slim
# gmp-ecm provides `ecm` for --engine hybrid; ca-certificates lets rustls verify factordb.com.
RUN apt-get update \
    && apt-get install -y --no-install-recommends gmp-ecm ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --user-group --home-dir /data --no-create-home factordb \
    && install -d -o factordb -g factordb /data
COPY --from=build /usr/local/bin/factordb /usr/local/bin/factordb
USER 10001:10001
WORKDIR /data
ENTRYPOINT ["factordb"]
CMD ["--help"]
