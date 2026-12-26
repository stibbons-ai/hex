#!/usr/bin/env bash
set -euo pipefail

# Hosted Ubuntu only. No package install, setup-action cache or VM prerequisites.
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
curl -fsSL --max-time 60 https://github.com/oven-sh/bun/releases/download/bun-v1.4.5/bun-linux-x64-baseline.zip -o "$dir/bun.zip"
echo "dcb23a18a1c2fff12d57bcef696dbbb42eb67fde29f43816ecb595459a24c463  $dir/bun.zip" | sha256sum -c -
unzip -q "$dir/bun.zip" -d "$dir"
bun="$dir/bun-linux-x64-baseline/bun"
"$bun" test ./.github/dependencies/policy.test.mjs
"$bun" .github/dependencies/policy.mjs "${BASE:?}" "${HEAD_SHA:?}"
