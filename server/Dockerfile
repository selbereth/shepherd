FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
# The dashboard is compiled into the binary.
COPY static static
RUN cargo build --release --locked

FROM debian:bookworm-slim
# ca-certificates: HTTPS feed downloads and alerts, SMTP over STARTTLS.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /srv
COPY --from=build /src/target/release/shepherd /usr/local/bin/shepherd
COPY entrypoint.sh /entrypoint.sh
ENV SHEPHERD_DATA=/data PUID=1000 PGID=1000
VOLUME /data
HEALTHCHECK --interval=30s --timeout=10s CMD ["shepherd", "healthcheck"]
ENTRYPOINT ["/entrypoint.sh"]
CMD ["shepherd"]
