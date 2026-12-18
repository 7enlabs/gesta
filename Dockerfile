# syntax=docker/dockerfile:1

# Two stages, because the toolchain that builds SQLCipher and OpenSSL is 1.5 GB and the binary is
# 16 MB. The runtime stage carries the binary and nothing else.
#
# The binary links only glibc, libm and libgcc_s, so `cc-debian12` is enough: no shell, no package
# manager, no interpreter, and nothing to patch on a base-image CVE. TLS comes from rustls with
# webpki-roots compiled in, so the image needs no CA bundle either.
#
# Build:  docker build -t gesta .
# Use:    docker run --rm -v "$PWD:/repo" gesta status
FROM rust:1.100-bookworm AS build

WORKDIR /src
COPY . .

# `--locked` so the image builds the dependency set the lockfile names, not whatever resolves today.
RUN cargo build --release --locked --bin gesta && mkdir -p /repo

FROM gcr.io/distroless/cc-debian12:nonroot

COPY --from=build /src/target/release/gesta /usr/local/bin/gesta

# A repository is mounted here; the image itself holds no state. The directory is owned by the
# nonroot user: a mounted repository has to be writable by the process, and a bind mount keeps the
# host directory's ownership, so CI mounts a runner-owned directory into this nonroot container.
# The distroless runtime has no shell, so the directory is created in the build stage and copied
# across with its owner instead of being made here.
COPY --from=build --chown=nonroot:nonroot /repo /repo
WORKDIR /repo

ENTRYPOINT ["/usr/local/bin/gesta"]
