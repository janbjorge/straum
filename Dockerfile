# straum as one static binary on musl, in a distroless image that holds
# nothing else: no shell, no package manager, user 65532. The Rust version
# is the one rust-toolchain.toml pins. Images are pinned by digest; a
# platform other than the build machine's builds under emulation.
FROM rust:1.100.0-alpine@sha256:8d0e82abfdf9a38071e07cabc5afba4ddbe077631a80e4e742a760c38beadc33 AS build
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
