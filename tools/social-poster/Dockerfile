# Build:  docker build -t social-poster tools/social-poster
# Run:    docker run -d --name social-poster -v "$PWD/data:/data" \
#           -p 127.0.0.1:8787:8787 --env-file .env social-poster
# Then:   docker logs social-poster   # prints the UI link with its token
# Behind Tailscale or another proxy: set SOCIAL_POSTER_PASSWORD and
# SOCIAL_POSTER_PUBLIC_HOST in .env instead (see the README).
#
# /data holds poster.toml, posts.toml, the state and token files, and uploads.
# Keep the port published on 127.0.0.1 only: the UI can post as you.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home /data poster
COPY --from=build /src/target/release/social-poster /usr/local/bin/social-poster
USER poster
WORKDIR /data
VOLUME /data
EXPOSE 8787
ENTRYPOINT ["social-poster"]
# Inside the container it must listen on all interfaces; -p 127.0.0.1:... keeps it local.
CMD ["serve", "--listen", "0.0.0.0:8787"]
