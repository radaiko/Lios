# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked

# Claude Code, unmodified, from Anthropic's own installer. Bump the version to update it.
FROM debian:bookworm-slim AS claude
ARG CLAUDE_CODE_VERSION=2.1.358
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL https://claude.ai/install.sh -o /tmp/install.sh \
    && bash /tmp/install.sh "$CLAUDE_CODE_VERSION" \
    && cp -L /root/.local/bin/claude /claude

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=claude /claude /usr/local/bin/claude
COPY --from=build /src/target/release/lios-server /usr/local/bin/lios-server
USER 65532:65532
ENV LIOS_BIND=0.0.0.0:8080 \
    LIOS_DB_PATH=/data/lios.db
VOLUME ["/data"]
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/lios-server"]
