#!/bin/sh
# 从已锁定、已下载的目标依赖中收集再分发声明。不额外安装 cargo 插件。
set -eu
target=$1
out=$2
mkdir -p "$out"
cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "$out/rust-std.html"
cp /usr/share/doc/musl/copyright "$out/musl.txt"
cargo tree --offline --locked --target "$target" --edges normal --prefix none \
    --format '{p} | {l}' > /tmp/aria2b-tree
# 首行是本项目，其许可证已在导出目录根部。去掉 cargo 对重复节点的标记。
sed '1d; s/ (\*)$//' /tmp/aria2b-tree | LC_ALL=C sort -u > /tmp/aria2b-deps
while read -r name version license; do
    printf '\n===== %s %s %s =====\n' "$name" "$version" "$license"
    found=0
    for dir in "$CARGO_HOME"/registry/src/*/"$name-${version#v}"; do
        for file in "$dir"/LICENSE* "$dir"/LICENCE* "$dir"/COPYING* "$dir"/NOTICE*; do
            [ -f "$file" ] || continue
            printf '\n--- %s ---\n' "${file##*/}"
            cat "$file"
            found=1
        done
    done
    if [ "$found" != 1 ]; then
        echo "缺少 $name $version 的许可证，请检查依赖包" >&2
        exit 1
    fi
done < /tmp/aria2b-deps > "$out/crates.txt"
