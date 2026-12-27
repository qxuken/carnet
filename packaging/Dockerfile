# Build with the repository as context. Only the standalone task runner
# enters the build image. Its checkout path matches the read-only mount
# used by cargo xtask package linux.
FROM rust:1.100.1-bookworm AS tooling
WORKDIR /src/carnet
COPY xtask/Cargo.toml xtask/Cargo.lock xtask/
COPY xtask/src xtask/src
RUN CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo build --locked --manifest-path xtask/Cargo.toml

# Keep this base and setup command in sync with release.yml's packages job.
FROM rust:1.100.1-bookworm
COPY --from=tooling /src/carnet/xtask/target/debug/xtask /usr/local/bin/carnet-xtask
# The mounted source also has a toolchain file requesting lint components.
# The minimal toolchain already in the image is enough for packaging.
ENV CARNET_BUILD_ENV=1 RUSTUP_TOOLCHAIN=${RUST_VERSION}
RUN carnet-xtask package setup && rm -rf /var/lib/apt/lists/*
