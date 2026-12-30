#!/bin/sh
# 本地打包，不访问 GitHub。每个平台的 CI 目录保留独立的许可证清单。
set -eu
umask 022
tag=$1
artifacts=$2
out=$3
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
if [ -z "$version" ] || [ "$tag" != "v$version" ]; then echo "标签与 Cargo.toml 不符" >&2; exit 1; fi
mkdir "$out"
awk -v header="## $tag" '
    $0 == header { found=1; next }
    found && /^## / { exit }
    found && NF { body=1 }
    found { print }
    END { if (!body) exit 1 }
' CHANGELOG.md > "$out/notes.md"
cp LICENSE "$out/"
for arch in amd64 arm64 armv7; do
    name="aria2b-linux-$arch"
    path="$artifacts/$name"
    # 仅校验与预期文件名完全一致的一行。
    (cd "$path" && [ "$(sha256sum "$name")" = "$(cat "$name.sha256")" ])
    install -m 755 "$path/$name" "$out/$name"
    cp "$path/build-$arch.txt" "$out/"
    cp "$path/$name.sha256" "$out/"
    test -s "$path/licenses/crates.txt"
    mkdir -p "$out/licenses/$arch"
    cp -r "$path/licenses/." "$out/licenses/$arch/"
done
(
    cd "$out"
    tar --sort=name --mode=u=rwX,go=rX --mtime=@0 --owner=0 --group=0 --numeric-owner -czf licenses.tar.gz licenses
    sha256sum aria2b-linux-amd64 aria2b-linux-arm64 aria2b-linux-armv7 build-*.txt LICENSE licenses.tar.gz > SHA256SUMS
    sha256sum -c SHA256SUMS
)
