# Branding

## Colours

- **Primary:** Pine `#047857` — logo, mascots, default Material seed colour.
- **Secondary:** Ochre `#CC7722` — accents in the logo and in the mascots' fur.
- **Font:** Roboto Flex (OFL).

**Accent colours** (picked in Settings, palette generated from the seed):
Blurple `#635BFF`, Sky `#0EA5E9`, Violet `#7C3AED`, Midnight `#0F172A`, Lagoon `#0891B2`,
Olive `#65A30D`, Sunflower `#FACC15`, Amber `#D97706`, Red `#DC2626`, Deep teal `#0D9488`,
Lavender `#8B5CF6`, Royal blue `#2563EB`, Indigo `#4F46E5`.
Midnight and Sunflower need manual contrast checks.

**Full themes** (hand-tuned palettes with gradients, wallpapers and icons):

| Theme | Colours | Gradient |
| --- | --- | --- |
| Amber at night | `#F59E0B` `#FCD34D` `#1E1B4B` `#312E81` `#0F0F1A` | `#F59E0B` to `#DB2777` |
| Material indigo | `#6750A4` `#D0BCFF` `#FFFBFE` `#625B71` `#1C1B1F` | `#6750A4` to `#D0BCFF` |
| Copper and sea | `#C87533` `#F0B67F` `#E8F1F2` `#1B6B73` `#0D2C35` | `#C87533` to `#1B6B73` |
| Desert sunset | `#E07A5F` `#F2CC8F` `#F4F1DE` `#3D405B` `#81B29A` | `#E07A5F` to `#F2CC8F` |

## Mascots

Three cats based on the owner's cats, each with an ochre accent.
Tazi honours the owner's British Longhair, who passed away at just four years old.

| Mascot | Breed | Accent | Role |
| --- | --- | --- | --- |
| Bursztyn | ginger Maine Coon | ochre fur, pine collar | face of the system: logo, installer, Ochra Welcome |
| Selenit | white Devon Rex | ochre ear tips or collar | developers: Nightly, Beta, SDK, crash screens |
| Tanzanit "Tazi" [R.I.P] | blue British Longhair with a white bib | copper-ochre eyes | Ochra Guard: permission prompts, lock screen |

- Style: **natural proportions, flat vector, seated silhouette** (changed from chibi on
  2026-12-12; the first style was picked from three concept directions on 2026-11-22).
- Sizes follow the breeds, aligned to one shared floor line:

  | Mascot | Breed | Relative size |
  | --- | --- | --- |
  | Bursztyn | Maine Coon | 100% |
  | Tazi | British Longhair | ~85% |
  | Selenit | Devon Rex | ~72% |

- The source of truth is the SVG files in [`art/mascots/`](../art/mascots/); PNG is exported
  from them where needed (bootloader, GitHub avatar, thumbnails). Icons at 16–32 px are
  hand-tuned.
- Artwork licence: CC BY-SA 4.0.

## Boot splash from a template

Status: plan. It is built once the template is in the repository.

- **The template:** `art/templates/boot-splash.svg`, drawn by hand, with three text layers
  that the build fills in:
  - `codename`: the release's codename (`docs/releases.md`);
  - `channel-chip`: a small rounded chip with the channel's name;
  - `hash`: the short commit hash, shown only on Nightly.
- **The build:** `cargo xtask` reads `release.toml` (version, channel, codename), fills in
  the layers and renders the SVG with resvg and Roboto Flex to QOI images, one per common
  screen resolution. They go into the ISO (Limine's boot screen) and into the release's
  assets, next to `SHA256SUMS`, so they are signed with it.
- **Channels:**

  | Channel | Look |
  | --- | --- |
  | Stable | Pine `#047857`, the brand's main colour |
  | Beta | Violet `#7C3AED` |
  | Nightly | Midnight `#0F172A`, with the short commit hash |

- To settle when it is built: resvg becomes an xtask dependency (to be approved then), and
  the font is fetched pinned by its hash, like the other external sources, rather than kept
  in the repository as a binary file.

## fastfetch

- The image ships a fastfetch configuration with an OchraOS logo: Bursztyn in ASCII, in ochre
  and pine.
- Once the project is public, submit the logo upstream to fastfetch, as other distributions do.

## Sound

- First boot after installation: a longer welcome theme.
- Every boot: a short 2–3 s motif, can be turned off.
- Both built from the same 3–4 note motif, reused in other system sounds.
