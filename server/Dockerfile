# Builds the server as one static binary, then ships only that binary (image ~10 MB).
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
# Dependencies first, in their own layer: changing the code doesn't rebuild them.
COPY Cargo.toml Cargo.lock build.rs ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked && rm -rf src
COPY migrations migrations
COPY src src
RUN touch src/main.rs && cargo test --release --locked && cargo build --release --locked

FROM scratch
COPY --from=build /src/target/release/block_server /block_server
USER 65534
EXPOSE 7350
ENTRYPOINT ["/block_server"]
