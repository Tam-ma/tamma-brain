# syntax=docker/dockerfile:1.7
#
# tamma-brain-server: multi-arch (linux/amd64, linux/arm64), non-root,
# distroless runtime. TLS is rustls everywhere: no OpenSSL in the image.
#
# The build stage always runs on the *build* platform and cross-compiles to
# the target with the Debian cross toolchain, so an arm64 image never needs
# QEMU emulation for rustc.
#
#   docker buildx build --platform linux/amd64,linux/arm64 -t tamma-brain-server .
#
# Runtime contract (matches deploy/hetzner/k8s/gateway-deployment.yaml):
# UID/GID 65532, read-only root filesystem, no shell, port 8080,
# `tamma-brain-server healthcheck` probes GET /healthz on loopback.

ARG RUST_IMAGE=rust:1.91-bookworm@sha256:c1e5f19e773b7878c3f7a805dd00a495e747acbdc76fb2337a4ebf0418896b33
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f

FROM --platform=$BUILDPLATFORM ${RUST_IMAGE} AS build
ARG BUILDARCH
ARG TARGETARCH
WORKDIR /src

# Cross toolchain only when the target differs from the build machine. Debian's
# native gcc also provides the triplet-prefixed names used below.
RUN set -eux; \
    case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-gnu; cross="gcc-x86-64-linux-gnu libc6-dev-amd64-cross" ;; \
      arm64) target=aarch64-unknown-linux-gnu; cross="gcc-aarch64-linux-gnu libc6-dev-arm64-cross" ;; \
      *) echo "unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    if [ "$TARGETARCH" != "$BUILDARCH" ]; then \
      apt-get update; \
      apt-get install -y --no-install-recommends $cross; \
      rm -rf /var/lib/apt/lists/*; \
    fi; \
    rustup target add "$target"; \
    echo "$target" > /rust-target

ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    CARGO_TERM_COLOR=never \
    CARGO_INCREMENTAL=0

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN --mount=type=cache,target=/usr/local/cargo/registry,id=cargo-registry,sharing=locked \
    --mount=type=cache,target=/src/target,id=cargo-target-${TARGETARCH},sharing=locked \
    set -eux; \
    target="$(cat /rust-target)"; \
    cargo build --release --locked --target "$target" \
      -p tamma-brain-server --bin tamma-brain-server; \
    mkdir -p /out /state; \
    cp "target/$target/release/tamma-brain-server" /out/

FROM ${RUNTIME_IMAGE}
# Commit the image was built from, reported by GET /version.
ARG GIT_SHA=
ENV TAMMA_BRAIN_GIT_SHA=${GIT_SHA}
COPY --from=build --chown=0:0 --chmod=0555 /out/tamma-brain-server /usr/local/bin/tamma-brain-server
# The gateway's only writable folder: its last verified flow holds document.
COPY --from=build --chown=65532:65532 /state /var/lib/tamma-brain
USER 65532:65532
ENV TAMMA_BRAIN_ADDR=0.0.0.0:8080
EXPOSE 8080
HEALTHCHECK --interval=10s --timeout=3s --start-period=5s --retries=3 \
  CMD ["/usr/local/bin/tamma-brain-server", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/tamma-brain-server"]
