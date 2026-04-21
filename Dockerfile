ARG ALPINE_VERSION=3.20
ARG BWRAP_REF=main

# default to GCS for cloudrun build use this flag to switch to s3 backed storage
# docker build -t badwater-scratch-sandboxed . --build-arg STORAGE=storage-s3
# run with env passed in 
# sudo docker run \
#  -e AWS_ACCESS_KEY_ID=your_access_key_id \
#  -e AWS_SECRET_ACCESS_KEY=your_secret_access_key \
#  -e S3_BASE_URL=https://e19d2acbb9d226e2ac6671a0ed5161f5.r2.cloudflarestorage.com \
#  -e S3_BUCKET=badwater-wasm-store \
#  -e S3_REGION=auto \
#  -p 8080:8080 --privileged \
#  badwater-scratch-sandboxed
ARG STORAGE=storage-gcs

# Stage 1: Build the static binary
FROM rust:latest AS runtime-builder

# Re-declare so it's in scope for this stage.
ARG STORAGE=storage-gcs

# Install musl toolchain
RUN apt-get update && apt-get install -y musl-tools && rm -rf /var/lib/apt/lists/*

# Add musl target
RUN rustup target add x86_64-unknown-linux-musl

WORKDIR /build

# Copy project files
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY wit ./wit

# Build static binary with size optimizations.
# STORAGE selects the backend compiled in: storage-gcs (default) or storage-s3.
RUN cargo build --release --target x86_64-unknown-linux-musl \
    --no-default-features --features "${STORAGE}"

# Verify it is actually static before proceeding
RUN ldd target/x86_64-unknown-linux-musl/release/badwater-dispatcher \
    2>&1 | grep -q "statically linked" && \
    echo "✓ Static binary confirmed" || \
    (echo "✗ Binary is NOT static — aborting" && exit 1)

RUN ldd target/x86_64-unknown-linux-musl/release/badwater-runner \
    2>&1 | grep -q "statically linked" && \
    echo "✓ Static binary confirmed" || \
    (echo "✗ Binary is NOT static — aborting" && exit 1)

# Strip debug symbols
RUN strip target/x86_64-unknown-linux-musl/release/badwater-dispatcher
RUN strip target/x86_64-unknown-linux-musl/release/badwater-runner

# Show final size
RUN ls -lh target/x86_64-unknown-linux-musl/release/badwater-dispatcher
RUN ls -lh target/x86_64-unknown-linux-musl/release/badwater-runner

# ---------- build stage ----------

FROM alpine:${ALPINE_VERSION} AS bwrap-builder
ARG BWRAP_REF

RUN apk add --no-cache \
        build-base \
        meson \
        ninja \
        pkgconf \
        git \
        linux-headers \
        libcap-dev \
        libcap-static \
        bash \
        file

WORKDIR /src
RUN git clone --depth=1 --branch "${BWRAP_REF}" \
        https://github.com/containers/bubblewrap.git .

RUN meson setup _builddir \
        --prefer-static \
        --default-library=static \
        -Dc_args=-fPIE \
        -Dc_link_args=-static-pie \
        -Dselinux=disabled \
        -Dman=disabled \
        -Dtests=false \
        --buildtype=release \
    && meson compile -C _builddir \
    && strip --strip-all _builddir/bwrap

# Sanity checks: must be a static-pie ELF with no dynamic deps, stripped.
RUN file _builddir/bwrap | tee /tmp/file.txt \
    && grep -q "static-pie linked" /tmp/file.txt \
    && grep -q "stripped" /tmp/file.txt \
    && ! ldd _builddir/bwrap 2>/dev/null | grep -q "=>"

RUN mkdir -p /out && cp _builddir/bwrap /out/bwrap

FROM alpine:3.20 AS dirprep
RUN mkdir -p /rootfs/tmp /rootfs/proc /rootfs/dev /rootfs/etc

# Stage 2: FROM scratch — nothing but the binary
FROM scratch

COPY --from=dirprep /rootfs /

COPY --from=runtime-builder \
    /build/target/x86_64-unknown-linux-musl/release/badwater-dispatcher \
    /badwater-dispatcher

COPY --from=runtime-builder \
    /build/target/x86_64-unknown-linux-musl/release/badwater-runner \
    /badwater-runner

COPY --from=bwrap-builder /out/bwrap /bwrap

COPY healthcheck_wasip2.wasm /healthcheck_wasip2.wasm

EXPOSE 8080

ENTRYPOINT ["/badwater-dispatcher"]