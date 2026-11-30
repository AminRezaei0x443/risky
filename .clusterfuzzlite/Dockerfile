# Build environment for ClusterFuzzLite (see .github/workflows/cflite.yml).
FROM gcr.io/oss-fuzz-base/base-builder-rust
# The seed corpora are built from RISC-V fixtures: a riscv64 target for rustc
# and objcopy for extracting text sections.
RUN apt-get update && apt-get install -y --no-install-recommends binutils-riscv64-linux-gnu zip \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add riscv64imac-unknown-none-elf
COPY . $SRC/risky
WORKDIR $SRC/risky
COPY .clusterfuzzlite/build.sh $SRC/
