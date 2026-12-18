# Workspace verification image. Build from the parent checkout with submodules.
ARG RUST_IMAGE=rust:1.100.1-trixie
FROM ${RUST_IMAGE}
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential ca-certificates clang cmake libclang-dev libssl-dev \
    libuv1-dev pkg-config python3 zlib1g-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace
COPY . .
RUN test -s libuwebsockets-sys/uWebSockets/uSockets/src/libusockets.h \
    && cargo fetch --locked \
    && cargo fetch --manifest-path libuwebsockets-sys/Cargo.toml
RUN --network=none sh scripts/verify-release.sh
