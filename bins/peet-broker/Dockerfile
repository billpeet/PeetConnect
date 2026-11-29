# syntax=docker/dockerfile:1
# PeetConnect broker. Build from the repository root:
#   docker build -f bins/peet-broker/Dockerfile -t peet-broker .
# Run behind a reverse proxy that terminates TLS: port 3340 is the relay, 3341 the directory
# (`/v1`). The database lives in the /data volume. See bins/peet-broker/README.md.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p peet-broker \
    && cp target/release/peet-broker /usr/local/bin/peet-broker

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --home-dir /data --shell /usr/sbin/nologin broker \
    && mkdir /data && chown broker:broker /data
COPY --from=build /usr/local/bin/peet-broker /usr/local/bin/peet-broker
USER broker
ENV PEET_BROKER_DB=/data/broker.db
VOLUME /data
EXPOSE 3340 3341
ENTRYPOINT ["peet-broker"]
CMD ["serve"]
