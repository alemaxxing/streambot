FROM rust:1-bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked \
 && strip target/release/streambot

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates passwd \
 && rm -rf /var/lib/apt/lists/* \
 && sed -i -e 's/^UID_MIN.*/UID_MIN 100/' -e 's/^UID_MAX.*/UID_MAX 65534/' /etc/login.defs \
 && groupadd --gid 65532 streambot \
 && useradd --uid 65532 --gid 65532 --home-dir /data --no-create-home --shell /usr/sbin/nologin streambot \
 && mkdir -p /data \
 && chown streambot:streambot /data
COPY --from=build /src/target/release/streambot /usr/local/bin/streambot
USER streambot
WORKDIR /data
VOLUME /data
EXPOSE 1935 8080 5004/udp
# Ingest and the dashboard bind every interface.
# Set STREAMBOT_INGEST_KEY and STREAMBOT_DASHBOARD_TOKEN or the process exits.
ENV STREAMBOT_LISTEN=0.0.0.0:1935 \
    STREAMBOT_HTTP=0.0.0.0:8080 \
    STREAMBOT_WHIP_UDP=0.0.0.0:5004 \
    STREAMBOT_DATA_DIR=/data
ENTRYPOINT ["streambot"]
