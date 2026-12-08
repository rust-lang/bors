FROM rust:1.98.1 AS base

RUN cargo install cargo-chef

FROM node:22 AS frontend

WORKDIR /app/web/frontend
COPY web/frontend/package.json web/frontend/package-lock.json ./
RUN npm ci
COPY web/frontend .
# Outputs to /app/web/assets/vue
RUN npm run build

FROM base AS planner

WORKDIR /app
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM base AS build

WORKDIR /app
COPY --from=planner /app/recipe.json recipe.json

RUN cargo chef cook --release --recipe-path recipe.json

COPY askama.toml .
COPY Cargo.toml .
COPY Cargo.lock .
COPY migrations migrations
COPY .sqlx .sqlx
COPY src src
COPY web web
COPY --from=frontend /app/web/assets/vue web/assets/vue

# Precompress static web assets with gzip to avoid paying for their compression cost at runtime
RUN gzip --keep --best --force --recursive web/assets

ARG GIT_VERSION=unknown
ENV BORS_COMMIT_SHA=${GIT_VERSION}

ARG GITHUB_REPO=rust-lang/bors
ENV BORS_REPOSITORY=${GITHUB_REPO}

RUN BORS_BUILD_TIME=$(date -Iseconds) cargo build --release

FROM ubuntu:24.04 AS runtime

WORKDIR /

# curl is needed for healthcheck
# git is needed for local git operations
# unzip is needed for aws
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y ca-certificates curl git unzip gnupg

RUN curl -fsSL https://awscli.amazonaws.com/v2/install.sh | bash
ENV PATH="$PATH:/root/.local/bin"

COPY --from=build /app/target/release/bors .

EXPOSE 80

HEALTHCHECK --timeout=10s --start-period=10s \
    CMD curl -f http://localhost/health || exit 1

ENTRYPOINT ["./bors"]
