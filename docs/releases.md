# Releases

## Channels

| Channel | What it is | Cadence |
| --- | --- | --- |
| Stable (default) | rolling, but as tested snapshots: Arch packages + OchraOS components frozen into an image and verified | every 2–4 weeks |
| Beta | candidate for the next Stable | weekly |
| Nightly | automatic CI build, may break | daily |

No LTS or LTSC for now: Arch does not keep old package versions, so LTS would mean an own
frozen repository and years of security backports. Reconsider if a community forms.

## Versioning

`year.quarter.number`, SemVer-compatible, so versions sort themselves and Beta/Nightly are
pre-releases of the next Stable:

- Stable: `2027.1.3`, displayed as "OchraOS Hematyt (Stable 2027.1.3)"
- Beta: `2027.2.0-beta.4+a1b2c3d`
- Nightly: `2027.2.0-nightly.20270415.1830+a1b2c3d`

The part after `+` is the short Git commit hash. The build machine goes into build metadata
(`/etc/os-release`), not into the version, to keep builds reproducible.

Kernel and components have their own SemVer versions (`0.x` until the first Stable).

## Release pipeline

No release is built only in one place: CI builds it, the owner builds it again, and the
two must agree before the owner's offline key signs it.

1. **CI builds** the release from its tag: the ISO, the artwork that goes with it (boot
   splash and the release's images, `docs/branding.md`) and `SHA256SUMS`, and puts them
   into a **draft** release. A draft is not public.
2. **The owner rebuilds it locally** from the same commit. The build is reproducible
   (`docs/security.md`, "Supply chain"), so every hash must equal the one in `SHA256SUMS`;
   any difference stops the release until it is explained and fixed.
3. **The owner signs `SHA256SUMS`** with the offline release key (Ed25519, minisign style)
   and adds the signature to the draft.
4. **Publish**, by hand.

Rules:
- A reproducible build is required for Stable and Beta: a release whose local rebuild does
  not match is not published.
- CI never publishes Stable or Beta by itself; it only makes the draft.
- Nightly is the exception: CI builds it, signs `SHA256SUMS` with the Nightly key (a weaker
  key kept in CI's secrets) and publishes it as a pre-release. A compromised CI can forge a
  Nightly build, never a Stable or Beta one.

## What a release contains

From stage 7 on, each built from the same packages (`docs/architecture.md`, "Editions"):

| File | For |
| --- | --- |
| ISO | trying and installing, with the signed system image of the desktop |
| system images of the desktop and the server, each with its manifest | A/B updates (`docs/updates.md`) |
| disk image of the server | virtual machines; the only one before stage 7, from the end of stage 5 |
| base image | the `ochraos` container, and the start of all others |

The rules of the pipeline hold for all of them. Each image has to be built twice and signed, so
there are as few as possible: no A/B image for the minimal edition.

## Codenames

One codename per quarter: first iron minerals (Hematyt, Magnetyt, Limonit, Goethyt, Syderyt…),
then elements of the periodic table. The mascot names (Bursztyn, Selenit, Tanzanit) are never
used as codenames.

## Easter egg wheel

At each new codename the release script spins a wheel (seeded from the version number, so the
draw is verifiable): 1 in 4 chance of a new easter egg. If the release falls on a holiday, the
easter egg refers to it. Easter eggs never go into Ochra Guard or the installer.

## Transparency

Tests and benchmarks (e.g. games on the RTX 4060) are public and reproducible.
