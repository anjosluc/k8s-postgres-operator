# Multi-stage: the release binary needs the Rust toolchain, the runtime does not.
# rustls-tls everywhere means no OpenSSL is linked, so the distroless cc base is
# enough (it ships glibc and libgcc, which is all the binary needs).
FROM rust:1-bookworm AS builder

WORKDIR /app

# Cargo layer: only the manifests change on a dependency bump.
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY examples ./examples

# --locked: CI must fail if Cargo.lock drifted from Cargo.toml.
RUN cargo build --release --locked

FROM gcr.io/distroless/cc-debian12:nonroot

COPY --from=builder /app/target/release/postgres-operator /usr/local/bin/postgres-operator

EXPOSE 8080

USER nonroot:nonroot

ENTRYPOINT ["/usr/local/bin/postgres-operator"]
