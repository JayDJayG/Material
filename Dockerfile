# syntax=docker/dockerfile:1
FROM rust:1.99-alpine AS sources
RUN apk add --no-cache build-base
ENV CARGO_PROFILE_RELEASE_STRIP=symbols CARGO_BUILD_JOBS=3
WORKDIR /work/Atomik
COPY --from=atomik Cargo.toml Cargo.lock ./
COPY --from=atomik crates ./crates

FROM sources AS inbox-build
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/work/Atomik/target \
    cargo build --quiet --locked --release --bin inbox && cp target/release/inbox /inbox

FROM sources AS material-build
WORKDIR /work/Material
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/work/Material/target \
    cargo build --quiet --locked --release && cp target/release/material /material && \
    mkdir -p /layout/registry /layout/grant /layout/data /layout/comment && chmod 700 /layout/*

FROM scratch AS agent
COPY --from=material-build --chown=65532:65532 /layout/ /
COPY --from=material-build /material /material
USER 65532:65532
ENTRYPOINT ["/material"]
CMD ["agent"]

FROM agent AS gateway
COPY --from=inbox-build /inbox /inbox
CMD ["gateway"]

FROM sources AS supercritical-build
WORKDIR /work/Supercritical
COPY --from=sc Cargo.toml Cargo.lock blueprints.json ./
COPY --from=sc src ./src
# Test the local SDK, not Supercritical's private Git pin. Only the builder's
# manifest/lock change; Cargo retains the locked registry dependencies.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/work/Supercritical/target \
    cargo add --path ../Atomik/crates/worker && \
    cargo build --quiet --locked --release --bin supercritical && cp target/release/supercritical /supercritical

FROM agent AS supercritical
COPY --from=supercritical-build /supercritical /supercritical
CMD ["supercritical"]

# Managed Pi for real inference. The package and its dependencies run no install scripts.
FROM node:24-alpine AS pi
WORKDIR /pi
RUN npm install --quiet --ignore-scripts --omit=dev --no-audit --no-fund \
    @earendil-works/pi-coding-agent@1.3.0

FROM node:24-alpine AS supercritical-live
COPY --from=material-build --chown=65532:65532 /layout/ /
COPY --from=pi /pi /pi
COPY --from=material-build /material /material
COPY --from=supercritical-build /supercritical /supercritical
USER 65532:65532
ENTRYPOINT ["/material"]
CMD ["dispatcher"]
