<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

# Website — working guide

The project site (Zola), live at https://kocurowy96.github.io/OchraOS after a merge to `main`.
The rules in the root `CLAUDE.md` apply here too (commits, pitstops, English files).

## Commands

```
website/scripts/fetch-zola.sh .tools   # pinned Zola, SHA-256 checked, into website/.tools
website/scripts/fetch-font.sh          # Roboto Flex -> static/fonts/RobotoFlex.woff2 (not committed)
cd website && .tools/zola serve        # live preview
cd website && .tools/zola build        # must print no warnings
cd website && .tools/zola check --skip-external-links
```

## Rules

1. **No requests to third parties from a visitor's browser.** No trackers, analytics, CDNs,
   embeds or web fonts from elsewhere. Everything is served from this site.
2. **No JS frameworks and no npm.** Plain CSS; own JS only if there is no other way, and tiny.
3. **No downloaded binaries in git.** Tools and the font are fetched at build time from pinned
   releases and checked by SHA-256 (`scripts/`). The Python tools that shrink the font are
   pinned with hashes in `scripts/font-tools-requirements.txt`.
4. **Every link and asset goes through `get_url(...)`** (or `base_url`), never a leading `/`:
   the site lives under `/OchraOS`.
5. **Numbers come from `data/status.toml` only**, and only measured ones. Never invent a figure
   or claim ("passing on main", "updates from CI") that the data does not support.
6. **Accessibility:** text contrast at least 4.5:1 in both the light and the dark theme,
   real links and buttons, `alt` or `aria-label` on meaningful images, a visible focus ring,
   and the page must work at 360 px width.
7. **Both themes** follow `prefers-color-scheme`; colours are CSS variables in `style.css`.
8. **Devlog posts** are shown to the owner for approval before they are committed.
9. The mascots' source is `art/mascots/` (linked into `static/mascots`); do not copy them.
10. **Link previews:** `base.html` writes the Open Graph and Twitter card tags. The default image
    is `static/og.png` (1280×640, exported from Affinity by the owner, CC-BY-SA-4.0; a binary
    that is artwork, not a build product, so it is committed). A page or section can use its
    own with `extra.og_image` in its front matter (a path from the site root, or a full URL).
    Keep the PNG under about 300 kB and do not change its size.
11. Pages deploys only from `main` (`.github/workflows/pages.yml`); the owner does the merge.
