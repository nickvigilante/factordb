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

# CM's `ecpp` writes primality certificates for `factordb certify`. Debian does
# not package CM, so it is built from its author's signed releases.
FROM docker.io/library/debian:trixie-slim AS cm
ARG MPFRCX_VERSION=0.6.3
ARG CM_VERSION=0.4.4
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential ca-certificates gnupg \
        libgmp-dev libmpfr-dev libmpc-dev libflint-dev libpari-dev zlib1g-dev
ADD https://www.multiprecision.org/downloads/enge.gpg \
    https://www.multiprecision.org/downloads/mpfrcx-${MPFRCX_VERSION}.tar.gz \
    https://www.multiprecision.org/downloads/mpfrcx-${MPFRCX_VERSION}.tar.gz.asc \
    https://www.multiprecision.org/downloads/cm-${CM_VERSION}.tar.gz \
    https://www.multiprecision.org/downloads/cm-${CM_VERSION}.tar.gz.asc \
    /src/
WORKDIR /src
RUN gpg -q --import enge.gpg \
    && gpg -q --verify mpfrcx-${MPFRCX_VERSION}.tar.gz.asc mpfrcx-${MPFRCX_VERSION}.tar.gz \
    && gpg -q --verify cm-${CM_VERSION}.tar.gz.asc cm-${CM_VERSION}.tar.gz \
    && tar xzf mpfrcx-${MPFRCX_VERSION}.tar.gz && tar xzf cm-${CM_VERSION}.tar.gz \
    && (cd mpfrcx-${MPFRCX_VERSION} && ./configure -q && make -s -j"$(nproc)" && make -s install) \
    && (cd cm-${CM_VERSION} && ./configure -q --with-flint=/usr && make -s -j"$(nproc)" && make -s install)

FROM docker.io/library/debian:trixie-slim
# gmp-ecm provides `ecm` for --engine hybrid; the lib* packages are what CM's
# ecpp links against; ca-certificates lets rustls verify factordb.com.
RUN apt-get update \
    && apt-get install -y --no-install-recommends gmp-ecm ca-certificates \
        libgmp10 libmpfr6 libmpc3 libflint19 libpari-gmp-tls9 zlib1g \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --user-group --home-dir /data --no-create-home factordb \
    && install -d -o factordb -g factordb /data
COPY --from=cm /usr/local/lib/libcm.so.1 /usr/local/lib/libmpfrcx.so.1 /usr/local/lib/
COPY --from=cm /usr/local/bin/ecpp /usr/local/bin/ecpp
# ecpp reads its precomputed tables from here at run time.
COPY --from=cm /usr/local/share/cm /usr/local/share/cm
RUN ldconfig
COPY --from=build /usr/local/bin/factordb /usr/local/bin/factordb
USER 10001:10001
WORKDIR /data
ENTRYPOINT ["factordb"]
CMD ["--help"]
