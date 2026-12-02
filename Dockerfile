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
# not package CM, so it is built from its author's releases. Every download is
# pinned by checksum, and the signatures must come from the author's key,
# pinned by fingerprint (Andreas Enge <andreas.enge@inria.fr>), so a changed
# file on the server fails the build. Upgrading means updating all of them.
FROM docker.io/library/debian:trixie-slim AS cm
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential ca-certificates gnupg \
        libgmp-dev libmpfr-dev libmpc-dev libflint-dev libpari-dev zlib1g-dev
ADD --checksum=sha256:dae0bf8d40b5e3cbb64b3c98fbcf48857f983b8bf811f761a206ebae75f040a8 \
    https://www.multiprecision.org/downloads/enge.gpg /src/
ADD --checksum=sha256:9da9b3614c0a3e00e6ed2b82fc935d1c838d97074dc59cb388f8fafbe3db8594 \
    https://www.multiprecision.org/downloads/mpfrcx-0.6.3.tar.gz /src/
ADD --checksum=sha256:324adfd8fb094fc23a4b2cb2dddbf760354491d717fee83e683e58f7380f8bc5 \
    https://www.multiprecision.org/downloads/mpfrcx-0.6.3.tar.gz.asc /src/
ADD --checksum=sha256:c6fb97620b0aa1ada3b44aa242cb1801cbefe76dfc54a92065520c3519a16d7e \
    https://www.multiprecision.org/downloads/cm-0.4.4.tar.gz /src/
ADD --checksum=sha256:f4592013098dda7f2ad5d82f3cb6d308fc36145d6fc3c1919a26d60ce3dc1057 \
    https://www.multiprecision.org/downloads/cm-0.4.4.tar.gz.asc /src/
WORKDIR /src
ARG ENGE_FPR=AD17A21EF8AED8F1CC02DBD9F7D5C9BF765C61E3
RUN gpg -q --import enge.gpg \
    && for f in mpfrcx-0.6.3.tar.gz cm-0.4.4.tar.gz; do \
        gpg -q --status-fd 1 --verify "$f.asc" "$f" | grep -q "^\[GNUPG:\] VALIDSIG .* $ENGE_FPR\$" \
            || { echo "$f is not signed by $ENGE_FPR"; exit 1; }; \
    done \
    && tar xzf mpfrcx-0.6.3.tar.gz && tar xzf cm-0.4.4.tar.gz \
    && (cd mpfrcx-0.6.3 && ./configure -q && make -s -j"$(nproc)" && make -s install) \
    && (cd cm-0.4.4 && ./configure -q --with-flint=/usr && make -s -j"$(nproc)" && make -s install)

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
