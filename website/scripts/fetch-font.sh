#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# Downloads Roboto Flex (SIL Open Font License 1.1) from the pinned upstream release, checks
# SHA-256 and puts the variable font and the licence text into static/fonts/. The font is
# served from our own site, so visitors never talk to a font CDN. Nothing downloaded here is
# committed (see .gitignore).
set -euo pipefail

FONT_TAG="3.200"
ZIP_SHA256="6b2b14e11308c7d3e8388b623cf740c46b872e7519198e0cff8062e52b75239b"
OFL_SHA256="454ec26838f2b8f2e2588e759dd3742577e0d305d3359a7b81c86641fcab7d21"
# The file name has brackets, which unzip would read as a pattern, so Python unpacks it.
TTF_IN_ZIP="roboto-flex-fonts/fonts/variable/RobotoFlex[GRAD,XOPQ,XTRA,YOPQ,YTAS,YTDE,YTFI,YTLC,YTUC,opsz,slnt,wdth,wght].ttf"

here="$(cd "$(dirname "$0")/.." && pwd)"
out="$here/static/fonts"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$out"

repo="https://github.com/googlefonts/roboto-flex"
curl --fail --silent --show-error --location --output "$work/fonts.zip" \
  "$repo/releases/download/$FONT_TAG/roboto-flex-fonts.zip"
echo "$ZIP_SHA256  $work/fonts.zip" | sha256sum --check --strict -
curl --fail --silent --show-error --location --output "$work/OFL.txt" \
  "https://raw.githubusercontent.com/googlefonts/roboto-flex/$FONT_TAG/OFL.txt"
echo "$OFL_SHA256  $work/OFL.txt" | sha256sum --check --strict -

python3 -I - "$work/fonts.zip" "$TTF_IN_ZIP" "$out/RobotoFlex.ttf" <<'PY'
import sys, zipfile
zip_path, member, target = sys.argv[1:]
with zipfile.ZipFile(zip_path) as z, open(target, "wb") as f:
    f.write(z.read(member))
PY
cp "$work/OFL.txt" "$out/OFL.txt"
echo "font ready: $out/RobotoFlex.ttf"
