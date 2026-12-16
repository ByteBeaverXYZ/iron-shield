FROM rust:1.100.0-bookworm AS builder
WORKDIR /app
COPY . .
ARG IRON_SHIELD_GIT_SHA
ENV IRON_SHIELD_GIT_SHA=${IRON_SHIELD_GIT_SHA}
RUN cargo build --release --locked

FROM debian:bookworm-slim
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3 && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/iron_shield ./iron_shield
EXPOSE 3000
CMD ["/app/iron_shield"]
