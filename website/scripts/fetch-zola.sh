#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# Downloads the pinned Zola release into the directory given as $1 (default: .tools) and
# checks its SHA-256 before unpacking. To bump Zola: change both values below, the hash comes
# from downloading the release once and running `sha256sum` on it.
set -euo pipefail

ZOLA_VERSION="0.23.6"
ZOLA_SHA256="8f5132b3522412d04e395e0b25f6d68613ad272a873e54a2b3ebf664873024a4"

dest="${1:-.tools}"
archive="zola-v${ZOLA_VERSION}-x86_64-unknown-linux-gnu.tar.gz"
url="https://github.com/getzola/zola/releases/download/v${ZOLA_VERSION}/${archive}"

mkdir -p "$dest"
curl --fail --silent --show-error --location --output "$dest/$archive" "$url"
echo "${ZOLA_SHA256}  $dest/$archive" | sha256sum --check --strict -
tar -xzf "$dest/$archive" -C "$dest" zola
rm "$dest/$archive"
echo "zola ready: $dest/zola"
