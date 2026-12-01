#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
    echo "usage: bash controls/build.sh h2-956|hyper-repoll NEW_DIRECTORY" >&2
    exit 2
fi
case "$1" in
    h2-956) crate=h2; version=0.4.13 ;;
    hyper-repoll) crate=hyper; version=1.8.1 ;;
    *) echo "unknown control: $1" >&2; exit 2 ;;
esac
variant=$1
mkdir -- "$2"
out=$(cd -- "$2" && pwd)
demo=$(cd -- "$(dirname -- "$0")/.." && pwd)
cd -- "$demo"
cargo fetch --locked
manifest=$(cargo metadata --locked --offline --format-version=1 |
    jq -er --arg crate "$crate" --arg version "$version" \
    '.packages[] | select(.name == $crate and .version == $version) | .manifest_path')
cp -R -- "$(dirname -- "$manifest")" "$out/dep"
mkdir -- "$out/demo"
cp -R -- Cargo.toml Cargo.lock src "$out/demo/"
patch -d "$out/dep" -p1 < "$demo/controls/$variant.patch"
cat >> "$out/demo/Cargo.toml" <<PATCH

[patch.crates-io]
$crate = { path = "../dep" }
PATCH
cd -- "$out/demo"
cargo metadata --offline --format-version=1 > /dev/null
cargo build --release --locked --offline --target-dir "$out/target"
echo "$variant: $out/target/release/hyper-close-comparison"
