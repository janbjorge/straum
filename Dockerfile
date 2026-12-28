# straum as one static binary on musl, in a distroless image that holds
# nothing else: no shell, no package manager, user 65532. The Rust version
# is the one rust-toolchain.toml pins. Images are pinned by digest; a
# platform other than the build machine's builds under emulation.
FROM rust:1.100.1-alpine@sha256:1906bb6dd3d6de828a5b0707f06fb35c1f1de4e79c3bceb0193df54e7caa6d32 AS build
WORKDIR /src
# libpq and its OpenSSL build from C source into the static binary.
# OpenSSL's build runs perl and make.
RUN apk add --no-cache make perl
# The version straum prints, from git; unset, it is Cargo.toml's.
ARG STRAUM_VERSION
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p straum \
    && cp target/release/straum /straum

FROM gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5
# GHCR links the package to the repository through this label, whoever
# pushes the image.
LABEL org.opencontainers.image.source=https://github.com/janbjorge/straum
# The CA bundle of the image, for libpq's sslrootcert=system. By default
# the OpenSSL that is built in looks in a folder of the build machine.
ENV SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
COPY --from=build /straum /straum
EXPOSE 8080
ENTRYPOINT ["/straum"]
CMD ["help"]
