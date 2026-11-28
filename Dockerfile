# syntax=docker/dockerfile:1
FROM rust:1.97-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock build.rs ./
COPY migrations/ migrations/
COPY src/ src/
# The generated AWS SDK is large. Limit peak compiler memory on local builders.
ENV CARGO_PROFILE_RELEASE_OPT_LEVEL=2 CARGO_PROFILE_RELEASE_STRIP=symbols
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --locked --release --jobs 2 && install -D target/release/data-storage /out/data-storage

FROM debian:bookworm-slim AS runtime
RUN groupadd --gid 10001 storage \
    && useradd --uid 10001 --gid storage --no-create-home --shell /usr/sbin/nologin storage
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /out/data-storage /usr/local/bin/data-storage
USER 10001:10001
EXPOSE 3000
ENTRYPOINT ["/usr/local/bin/data-storage"]
CMD ["serve"]
