FROM rust:1.95.0-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY migrations/ migrations/
COPY src/ src/
COPY web/ web/
RUN cargo build --release --locked --jobs 4

FROM debian:bookworm-slim
COPY --from=builder /build/target/release/comet /usr/local/bin/comet
USER 65534:65534
CMD ["/usr/local/bin/comet", "serve"]
