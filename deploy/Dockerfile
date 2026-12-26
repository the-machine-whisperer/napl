FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo build --release --locked -p napl-sync-api

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --create-home napl
COPY --from=build /src/target/release/napl-sync-api /usr/local/bin/napl-sync-api
USER napl
EXPOSE 8787
ENTRYPOINT ["napl-sync-api"]
CMD ["serve", "--listen", "0.0.0.0:8787"]
