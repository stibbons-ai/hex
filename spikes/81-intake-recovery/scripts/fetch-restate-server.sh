#!/bin/sh
# Downloads the pinned restate-server release for this Mac into .tools/, verifying its SHA-256.
set -eu
version=1.8.2
asset=restate-server-aarch64-apple-darwin
sha256=9ba5bad080de79ed80b7b08bde1d639be914ed6886e8fac07ec4d676fe4f410b
[ "$(uname -sm)" = "Darwin arm64" ] || { echo "only aarch64-apple-darwin is pinned" >&2; exit 1; }
cd "$(dirname "$0")/.."
mkdir -p .tools
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
curl -fsSL -o "$tmp/$asset.tar.xz" "https://github.com/restatedev/restate/releases/download/v$version/$asset.tar.xz"
echo "$sha256  $tmp/$asset.tar.xz" | shasum -a 256 -c -
tar -xJf "$tmp/$asset.tar.xz" -C "$tmp"
mv "$tmp/$asset/restate-server" .tools/restate-server
.tools/restate-server --version
