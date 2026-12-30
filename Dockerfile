# 用 Docker Hub 官方 Rust 工具链构建静态文件，使用 --output 导出。
ARG RUST_IMAGE=docker.io/library/rust:latest@sha256:6b610a3d7898d4531aee71ec90b7ac072f128c323e5719af8ff8a97fd1fbe663
FROM --platform=$BUILDPLATFORM ${RUST_IMAGE} AS builder
ARG TARGETOS
ARG TARGETARCH
ARG TARGETVARIANT
ARG BUILDARCH
RUN --mount=type=bind,source=docker,target=/scripts \
    --mount=type=secret,id=ca_bundle,target=/etc/ssl/certs/ca-certificates.crt \
    sh /scripts/musl.sh setup

ARG RUST_IMAGE
ARG RUN_TESTS=0
# 源码、编译中间产物、可选的代理 CA 均不写入镜像层。
RUN --mount=type=bind,target=/work,rw \
    --mount=type=secret,id=ca_bundle,target=/etc/ssl/certs/ca-certificates.crt \
    --mount=type=cache,target=/usr/local/cargo/registry \
    cd /work && sh docker/musl.sh build

FROM scratch AS artifacts
COPY --from=builder /out/ /
