#!/bin/sh
# 在构建机上编译，避免用 QEMU 跑编译器。交叉编译时只模拟运行目标程序。
set -eu

case "$TARGETOS/$TARGETARCH/${TARGETVARIANT:-}" in
    linux/amd64/|linux/amd64/v1)
        name=amd64 machine='Advanced Micro Devices X86-64' target=x86_64-unknown-linux-musl
        cross=x86_64-linux-gnu packages="gcc-x86-64-linux-gnu libc6-dev-amd64-cross" ;;
    linux/arm64/|linux/arm64/v8)
        name=arm64 machine=AArch64 target=aarch64-unknown-linux-musl
        cross=aarch64-linux-gnu packages="gcc-aarch64-linux-gnu libc6-dev-arm64-cross" ;;
    linux/arm/v7)
        name=armv7 machine=ARM target=armv7-unknown-linux-musleabihf
        cross=arm-linux-gnueabihf packages="gcc-arm-linux-gnueabihf libc6-dev-armhf-cross" ;;
    *) echo "不支持的平台 $TARGETOS/$TARGETARCH/${TARGETVARIANT:-}" >&2; exit 1 ;;
esac

runner=
if [ "$TARGETARCH" = "$BUILDARCH" ]; then
    packages=musl-tools
else
    runner="qemu-${cross%%-*}"
    packages="$packages qemu-user"
    # ring 的 C/汇编文件用目标 GCC 编译，最终链接使用 Rust 自带的 musl 和 LLD。
    key=$(echo "$target" | tr - _)
    export "CC_$key=$cross-gcc"
    upper=$(echo "$key" | tr '[:lower:]' '[:upper:]')
    export "CARGO_TARGET_${upper}_LINKER=rust-lld"
    export "CARGO_TARGET_${upper}_RUNNER=$runner"
fi

case "$1" in
    setup)
        apt-get update
        # shellcheck disable=SC2086
        apt-get install -y --no-install-recommends musl $packages
        rm -rf /var/lib/apt/lists/*
        rustup target add "$target"
        ;;
    build)
        rustc -Vv
        cargo -V
        cargo build --release --locked --target "$target"
        if [ "${RUN_TESTS:-0}" = 1 ]; then
            cargo test --release --locked --target "$target"
        fi
        exe="target/$target/release/aria2b"
        actual=$(LC_ALL=C readelf -h "$exe" | sed -n 's/^[[:space:]]*Machine:[[:space:]]*//p')
        [ "$actual" = "$machine" ] || { echo "错误的 ELF 架构 $actual" >&2; exit 1; }
        readelf -l -d "$exe" > /tmp/elf
        if grep -Eq 'INTERP|NEEDED' /tmp/elf; then
            echo "产物依赖动态加载器或共享库" >&2
            exit 1
        fi
        $runner "$exe" -v
        $runner "$exe" -h > /dev/null
        mkdir -p /out
        install -m 755 "$exe" "/out/aria2b-linux-$name"
        cp LICENSE /out/
        sh docker/notices.sh "$target" /out/licenses
        {
            echo "image=$RUST_IMAGE"
            echo "target=$target"
            rustc -Vv
            cargo -V
            sha256sum Cargo.lock
            # shellcheck disable=SC2086
            dpkg-query -W musl $packages
        } > "/out/build-$name.txt"
        cd /out
        sha256sum "aria2b-linux-$name" > "aria2b-linux-$name.sha256"
        ;;
    *) exit 2 ;;
esac
