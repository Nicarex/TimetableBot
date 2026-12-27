FROM docker.io/library/rust:1.99.1@sha256:3ddd9771c00ed2c214d75ba497ad28691ebeaf2279476068dd191cf39b4be033 AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN cargo build --locked --release && strip target/release/timetablebot

FROM docker.io/library/debian:trixie-slim@sha256:110eb7328fd5fe79e6ffe98b9049db1d444f645f6978f5b3575aefdf998d4dea
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    ca-certificates libssl3t64 tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o 10001 -g 10001 /data
COPY --from=builder /build/target/release/timetablebot /usr/local/bin/
ENV TIMETABLE_DATA_DIR=/data TZ=Europe/Moscow
USER 10001:10001
WORKDIR /data
ENTRYPOINT ["/usr/local/bin/timetablebot"]
