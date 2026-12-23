# Build from the repository root: docker build -f rust/Dockerfile -t p2s-control:rust .
FROM node:22-alpine AS web
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev --no-audit --no-fund

FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev g++
WORKDIR /src
COPY rust/Cargo.toml rust/Cargo.lock ./
# Compile the dependencies first, so a source change does not rebuild them.
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
  && cargo build --release --locked && rm -r src
COPY rust/src ./src
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

FROM alpine:3.23
RUN apk add --no-cache ffmpeg \
  && adduser -D -u 1000 app \
  && mkdir -p /app/data /app/camera && chown app:app /app/data /app/camera
WORKDIR /app
COPY --from=build /src/target/release/p2s-control /usr/local/bin/p2s-control
COPY --from=web /app/node_modules/three/build/three.module.js /app/node_modules/three/build/three.core.js node_modules/three/build/
COPY server/views/index.html server/views/index.html
COPY public public
USER app
EXPOSE 3080
HEALTHCHECK --interval=30s --timeout=4s --start-period=10s --retries=3 CMD wget -qO /dev/null http://127.0.0.1:3080/api/v1/health
CMD ["p2s-control"]
