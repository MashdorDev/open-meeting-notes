FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
COPY --from=build /src/target/release/omn-sync /usr/local/bin/omn-sync
ENV OMN_SYNC_DATA=/data OMN_SYNC_ADDR=0.0.0.0:8787
VOLUME /data
EXPOSE 8787
ENTRYPOINT ["omn-sync"]
CMD ["serve"]
