# syntax=docker/dockerfile:1
FROM rust:1-slim AS build
WORKDIR /src
# Dependencies first, so a source-only change reuses the cached layer.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
    && cargo build --release && rm -rf src
COPY src ./src
COPY migrations ./migrations
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

FROM debian:stable-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -u 1000 -m app && mkdir /data && chown app /data
COPY --from=build /src/target/release/goodboydosebot /usr/local/bin/goodboydosebot
USER app
ENV DATABASE_PATH=sqlite:/data/goodboydosebot.db BACKUP_DIR=/data/backup
VOLUME /data
ENTRYPOINT ["goodboydosebot"]
