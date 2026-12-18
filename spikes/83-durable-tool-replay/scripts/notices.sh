#!/bin/sh
# Regenerates THIRD_PARTY_NOTICES for spike #83 from its locked metadata:
#   scripts/notices.sh > THIRD_PARTY_NOTICES
# Every external package of Cargo.lock (all targets, dev and build dependencies included),
# then each distinct licence, notice or copying file the packages ship, identical texts once.
set -eu
cd "$(dirname "$0")/.."
meta=$(mktemp)
files=$(mktemp)
trap 'rm -f "$meta" "$files" "$files.pkgs" "$files.bare"' EXIT
cargo metadata --locked --format-version 1 > "$meta"
jq -r '[.packages[] | select(.source != null)] | sort_by(.name, .version) | .[]
  | [.name, .version, (.license // ("see " + (.license_file // "nothing"))),
     (.repository // ("https://crates.io/crates/" + .name)), (.manifest_path | sub("/Cargo.toml$"; ""))]
  | @tsv' "$meta" > "$files.pkgs"
count=$(wc -l < "$files.pkgs" | tr -d ' ')

cat <<EOF
Spike #83 third-party notices
=============================

Spike #83 (spikes/83-durable-tool-replay) is MIT licensed like hex (see LICENSE at the
repository root). It is an experiment, not shipped software; its dependencies keep their
own licences.

The list below holds every external package in spikes/83-durable-tool-replay/Cargo.lock as
resolved by

  cargo metadata --locked --format-version 1 --manifest-path spikes/83-durable-tool-replay/Cargo.toml

including transitive, target-specific, build and dev dependencies: $count packages, all
from crates.io. Licence is the package's SPDX metadata; "upstream" is its repository, or
its crates.io page when it declares none. Where a package offers a choice, hex makes no
election here. Below the list, every LICENCE, LICENSE, COPYING, NOTICE and UNLICENSE file
each package ships at its root is reproduced, identical texts once.

restate-server, the Restate server binary the harness runs, is not a dependency: it is
downloaded by spikes/81-intake-recovery/scripts/fetch-restate-server.sh, never built
into or shipped with hex, and is licensed under the Business Source License 1.1 with
Restate's Additional Use Grant.

rig-loop (spikes/rig-loop, spike #82) is a path dependency of this repository, not an
external package; its own dependencies are listed below.

Regenerate with scripts/notices.sh whenever Cargo.lock changes.

Packages
--------

EOF
while IFS="$(printf '\t')" read -r name version licence upstream dir; do
  printf '%s %s\n  Licence: %s\n  Upstream: %s\n' "$name" "$version" "$licence" "$upstream"
  found=$(find "$dir" -maxdepth 1 -type f \( -iname 'licen[cs]e*' -o -iname 'copying*' -o -iname 'notice*' -o -iname 'unlicense*' \) | sort)
  [ -n "$found" ] || printf '  %s %s (%s)\n' "$name" "$version" "$licence" >> "$files.bare"
  for path in $found; do
    printf '%s\t%s %s: %s\t%s\n' "$(shasum -a 256 "$path" | cut -d' ' -f1)" "$name" "$version" "${path##*/}" "$path"
  done >> "$files"
done < "$files.pkgs"

if [ -s "$files.bare" ]; then
  printf '\nPackages shipping no licence file at their root (their SPDX licence applies):\n\n'
  cat "$files.bare"
fi

printf '\nLicence texts\n-------------\n\nEach text follows the list of packaged files it appears as, byte for byte.\n'
n=0
for sha in $(cut -f1 "$files" | sort -u); do
  n=$((n + 1))
  printf '\n\n==== Text %d ====\n' "$n"
  grep "^$sha" "$files" | cut -f2 | sed 's/^/  /'
  printf '\n'
  cat "$(grep -m1 "^$sha" "$files" | cut -f3)"
done
