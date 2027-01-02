FROM rust:1-bookworm AS builder

WORKDIR /app
# The whole workspace: cargo needs every member's manifest and sources.
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
COPY crates/ crates/

RUN cargo build --release --bin steve-assist

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/steve-assist /usr/local/bin/steve-assist

WORKDIR /app
EXPOSE 8080

ENTRYPOINT ["steve-assist"]
