#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# Downloads Roboto Flex (SIL Open Font License 1.1) from the pinned upstream release, checks
# SHA-256, shrinks it to a Latin + Latin Extended woff2 (about 100 kB instead of 1.8 MB) and
# puts that and the licence text into static/fonts/. The font is served from our own site, so
# visitors never talk to a font CDN. Nothing downloaded or generated here is committed (see
# .gitignore). The shrinking tools (fonttools, brotli) are installed into a throwaway
# virtualenv from font-tools-requirements.txt, which pins every file by SHA-256.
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

python3 -I - "$work/fonts.zip" "$TTF_IN_ZIP" "$work/RobotoFlex.ttf" <<'PY'
import sys, zipfile
zip_path, member, target = sys.argv[1:]
with zipfile.ZipFile(zip_path) as z, open(target, "wb") as f:
    f.write(z.read(member))
PY

python3 -m venv "$work/venv"
"$work/venv/bin/pip" install --quiet --disable-pip-version-check --require-hashes \
  --only-binary=:all: --requirement "$here/scripts/font-tools-requirements.txt"

# Keep the two axes the site uses (weight 300-900, optical size 8-144); the other axes of
# Roboto Flex are pinned to their default and dropped.
"$work/venv/bin/fonttools" varLib.instancer "$work/RobotoFlex.ttf" \
  wght=300:900 opsz=8:144 wdth=drop slnt=drop GRAD=drop XOPQ=drop XTRA=drop YOPQ=drop \
  YTAS=drop YTDE=drop YTFI=drop YTLC=drop YTUC=drop --output "$work/instance.ttf"
# Basic Latin, Latin-1, Latin Extended-A/B, Latin Extended Additional, general punctuation
# (dashes, quotes, bullets), the euro sign, arrows and the minus sign.
"$work/venv/bin/pyftsubset" "$work/instance.ttf" \
  --unicodes="U+0020-007E,U+00A0-00FF,U+0100-024F,U+1E00-1EFF,U+2010-2027,U+2030-203A,U+20AC,U+2190-2193,U+2212" \
  --layout-features="kern,liga,calt,ccmp,locl,mark,mkmk" \
  --flavor=woff2 --output-file="$out/RobotoFlex.woff2"
cp "$work/OFL.txt" "$out/OFL.txt"
echo "font ready: $out/RobotoFlex.woff2"
