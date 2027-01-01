# Updates, A/B slots and recovery

How a system in Stable mode updates itself, comes back from an update that does not start, and is
repaired. Stage 7; nothing of this exists yet. Install modes: `docs/architecture.md`. Keys:
`docs/security.md`.

## The disk

| Partition | Content | Encrypted |
| --- | --- | --- |
| ESP (FAT32) | `ochra-boot`; for each slot and for both copies of the rescue system: Limine, its configuration, the kernel, the initramfs, a signed manifest; the boot record | no |
| Recovery | the tools of a small rescue system, in two copies, and one clean system image | no |
| System A, System B | a signed EROFS image each, read-only | no: it is public, and signed |
| Data | `/home`, `/var`, changes to `/etc` | yes, by default |

Classic has one system partition with everything, encrypted by default, instead of the last three.
The installer makes the recovery partition in every mode.

The firmware reads only FAT, so what it starts has to be on the ESP; the slots' partitions hold
only the system image.

## Starting a slot: `ochra-boot`

Limine cannot do what A/B needs (looked up in 12.11.1, the version we build). It counts no
attempts, and when the hash of a file is wrong it stops with a panic, and waits for a key at best,
instead of going on to the next entry. So `ochra-boot` comes in two steps:

1. **A small program before Limine** (needed for A/B, so a part of stage 7). It picks the slot,
   lowers its counter, checks its files and starts the Limine of that slot. No menu.
2. **The full boot picker** (`docs/architecture.md`), which takes Limine's place. Later.

A start, step by step:

1. The firmware starts `ochra-boot`.
2. It reads the boot record and the manifests, and takes the preferred slot if that one has
   attempts left.
3. It takes one attempt from the counter and writes the record, *before* anything of the slot runs.
4. It checks the slot (below). A missing file or a wrong signature: the other slot, at once.
5. It starts the slot's Limine, which starts the kernel.
6. `ochra-init` sets the counter back to 3 once the system has started: the login screen is up (on
   a server: the console login, and SSH if it is on) and has been for 30 seconds.

After three failed attempts the other slot is the preferred one, and the one that failed is marked
as **failed** in the boot record, until it is written anew or has started well after all. The system
then says so at login: which version did not start, which one runs, and where the log is. The
version that failed is not offered again by itself.

A new version may have changed files on the data partition that the old one cannot read. So changes
of their format wait until the new slot has proved itself, or stay readable for the old one.

### What is checked, and by whom

Each slot has a **manifest**, signed with the release key (Ed25519): the version, the security
version (see "No way back"), the hash of every file on the ESP, and the root hash of the system
image.

| What | Checked by | When it is wrong |
| --- | --- | --- |
| `ochra-boot` itself | the firmware, if Secure Boot is on | the firmware does not start it |
| the slot's Limine | `ochra-boot` by the manifest; with Secure Boot also the firmware, in `LoadImage` | the other slot |
| Limine's configuration, kernel, initramfs | `ochra-boot` by the manifest, before Limine runs; Limine again, by the hashes in its configuration | the other slot |
| the system image | the kernel, each block as it is read | the computer restarts, which costs the attempt |

- **Is `LoadImage` enough?** Only for Limine itself. With Secure Boot on, `LoadImage` refuses a
  program with a bad signature with an error (`EFI_ACCESS_DENIED`, or `EFI_SECURITY_VIOLATION`,
  after which the image has to be unloaded), so `ochra-boot` can go on to the other slot. But the
  kernel and the initramfs are only files to the firmware, and it is Limine that would find them
  wrong, and panic. So `ochra-boot` checks all of them first. What is left for Limine's panic is a
  disk that gives something else the second time, and then the attempt is already counted.
- **The file that is checked is the one that runs.** `ochra-boot` reads Limine into memory once,
  checks it there, and gives `LoadImage` that copy together with its path. Limine needs the path to
  find the `limine.conf` next to it.
- **The system image is too large to be read at every start:** 5 GB take about 10 seconds from a
  SATA disk. It carries a tree of hashes, one for each block of 4 KiB, as Linux's dm-verity. The
  manifest has the one at the top, and the kernel checks each block on the way there when it is
  first read. The tree adds 0.8 % to the image. `ochra-boot` checks only that the partition holds
  the image that the manifest names.
- **The configuration is the same on every computer,** because its hash is signed. So it names no
  disk: the kernel looks for the partition whose tree has the root hash that it was given.
- **With Secure Boot off** the firmware checks nothing, and `ochra-boot` checks the slot all the
  same, with the public key that is built into it. That finds damage, a half-written update and an
  image that is not ours. It does not stop somebody who can write to the ESP: they can put another
  `ochra-boot` there. Only Secure Boot can prevent that.

### Where the counter is

| | EFI variable | File on the ESP |
| --- | --- | --- |
| A power cut while it is written | the firmware has to cope; most do | two copies, each with a serial number and a checksum, written in turn: at worst the older one counts |
| Wear | flash memory of the mainboard, which cannot be replaced; two small writes at each start are far below what it stands | the SSD; does not matter |
| Firmware with faults | known: memory that fills up, variables that are lost | only needs to write a file |
| Virtual machines | often forgotten when the machine is moved or copied | goes with the disk |
| The kernel needs | the firmware's runtime services, which we do not have | writing to FAT, which updates need anyway |

**Plan: a file on the ESP**, `EFI/ochra/boot-record`. It has its full size from the start and is
overwritten in place, so FAT's own tables do not change. The counter is no secret: who changes it
can only choose between two slots that are both signed.

### When the computer hangs

The counter helps only if somebody restarts the computer.

| Where it hangs | Who restarts it |
| --- | --- |
| `ochra-boot` | the firmware's watchdog: 5 minutes by the UEFI specification, `ochra-boot` sets it to one |
| Limine, and the kernel's first steps | nobody by default: **Limine switches the firmware's watchdog off** when it starts, and the firmware itself does so when the kernel takes over. Only a hardware watchdog that `ochra-boot` has started goes on |
| The kernel, on a panic | the kernel, after the crash screen was up for a while. (Today it halts) |
| The kernel, without a panic | the hardware watchdog, which the kernel takes over from `ochra-boot` |
| Programs | `ochra-init`: if the system has not started in time, it restarts the computer |

- PC chipsets have a hardware watchdog (Intel's TCO, AMD's FCH); the ACPI table WDAT describes it
  on some machines. It needs a driver in `ochra-boot` and one in the kernel, for two or three kinds.
- Some firmware locks it, and some machines have none. Then the person who holds the power button
  restarts it. That works as well: the attempt was counted before the start.
- While somebody types the password of the disk, nothing is late: the watchdog is kept quiet there.
  Shutting down at that question gives the attempt back.

### Plan B: systemd-boot

If `ochra-boot` turns out to be too much work, systemd-boot can stand before Limine. It counts
attempts already.

| | `ochra-boot`, step 1 | systemd-boot |
| --- | --- | --- |
| Attempts | a record with two copies | in the file name of the entry (`ochra-a+3.conf`); it is renamed before the start, and without a counter once the start was good |
| Signatures with Secure Boot off | checked | not checked |
| Kernel and initramfs before Limine runs | checked | not checked: Limine's panic stays, and costs a restart by hand |
| No way back to an old version | the security version | sorts by version, but refuses nothing |
| Hangs | hardware watchdog planned | to be checked |
| Work | ours to write and to keep | exists, widely used, LGPL-2.1-or-later |

EFI Boot Guard (Siemens) is worth a look as well: a small program for A/B updates that starts a
hardware watchdog before the kernel. Decide at the start of stage 7, after a small trial.

## No way back to an old version

A signature is good for ever, also that of an old version with a known hole. Who can write to the
disk could put one back.

- Every manifest has a **security version**, a number of its own. It goes up only when a release
  closes a hole that makes older ones unsafe to start. (The number of the release would not do:
  who goes from Beta back to Stable gets a lower one.)
- The computer remembers the **lowest one allowed**, and `ochra-boot` starts nothing below it:

  > lowest allowed = the lowest security version of slot A, slot B and recovery

  `ochra-boot` works it out at each start, and it only ever goes up. So it goes up when the last of
  the three has the new one, and never locks out what the computer may need to fall back to.
  Recovery counts with the oldest of its parts. While its image is not valid, or the manifest of a
  slot cannot be read, nothing goes up.
- It is kept in a counter of the TPM, if there is one; otherwise in an EFI variable that only
  programs started by the firmware can change, not the running system (without the attribute for
  runtime access). With Secure Boot off neither stops somebody who can start a program of their own.

**Ordinary updates** leave the security version as it is, and the previous version stays on the
other slot until the next update.

**A critical fix** raises it. The version with the hole must not wait on the other slot until the
next update:

1. The fix goes to the slot that is not in use, and the computer starts from it.
2. After the first good start, recovery is refreshed (below).
3. After three good starts, the fix is copied to the second slot too. On a server, which may run for
   months, seven days of good work after the first good start do as well, whichever comes first.
   (Seven is a first guess.)
4. All three have the new security version now, so the old one is refused from the next start on.

The price: the version from before the fix is gone then, and both slots hold the same one.

## Three copies, and when one may be overwritten

The system is on the disk three times: slot A, slot B and the image in recovery. One rule holds for
everything that writes one of them, be it an update, a critical fix or a refresh of recovery:

> A good copy is overwritten only while the other two are good. A damaged one may always be written.

So a power cut at any moment leaves two good copies, or as many as there were before. **Good** means
all of this:

- it was read from the first block to the last, and agrees with its signed manifest;
- it is not marked as failed. A slot that has used up its attempts counts as damaged, even with a
  correct signature: it may be overwritten, and the other copies cannot rely on it;
- for recovery: it is marked as valid.

That it started once is not enough, as disks lose data silently. The whole copy is read **just
before another one is overwritten**, in the background and with low priority: a result from last
week says nothing about today.

An update therefore waits until an interrupted refresh of recovery is done. Nothing can get stuck:
whatever is damaged may be written first.

The installer is not bound by this, as the USB stick is a good copy of its own.

## Recovery

### When neither slot starts

`ochra-boot` starts the rescue system. It says "No system found" and what was wrong with each slot,
and offers:

| | Stable (A/B) | Btrfs (after stage 8) | Classic |
| --- | --- | --- | --- |
| Repair system: a clean image from recovery, `/home` stays as it is | yes | no | no |
| Restore a snapshot | no | yes | no |
| Install again, keep the files | yes | yes | yes, see `docs/installer.md` |
| Try the slots again, check the disk, terminal, show the log | yes | yes | yes |

If the rescue system does not pass its checks either, `ochra-boot` says so in plain text, and that
a USB stick with OchraOS is needed.

### A clean image that is not old

The image in recovery is refreshed after an update. Otherwise "Repair system" would bring back an
old version, or one that is no longer allowed. **There is one image, not two:** a valid one is
overwritten only while both slots are good, so a power cut in the middle costs the image, but not
the system.

1. Wait for a good start of the new version. Are both slots good? If one is not, a valid image stays
   as it is: it may be needed.
2. Mark the image as **not valid** in the boot record.
3. Write the new one over it. It comes from the slot that has just proved itself, so nothing is
   downloaded.
4. Read it back from the disk and check it against its signed manifest.
5. Mark it as **valid**.

If this is interrupted, the image stays "not valid", and the refresh is done again after the next
good start. "Repair system" uses only a valid image, and checks it once more before it writes.

**The rescue system itself has two copies** (kernel, initramfs, tools), as it is small, and
nothing else can start when both slots fail. The older copy is replaced, checked, and only then
preferred.

### How large it has to be

With images of at most *M*, the slots take 2 × *M*. Recovery takes *M* and half a gigabyte: two
copies of a rescue system of at most 250 MB. So each gigabyte of system image costs three on the
disk:

| Largest image | Recovery | Slots | All but the data (ESP: 1 GB) | Left of 64 GB |
| --- | --- | --- | --- | --- |
| 3 GB | 3.5 GB | 6 GB | 10.5 GB | 53.5 GB |
| 3.5 GB | 4 GB | 7 GB | 12 GB | 52 GB |
| 5 GB | 5.5 GB | 10 GB | 16.5 GB | 47.5 GB |
| 10 GB | 10.5 GB | 20 GB | 31.5 GB | 32.5 GB |

The 4 GB of the prototype are enough for images of up to 3.5 GB, not for its slots of 10 GB.
SteamOS, for comparison, gives each of its two slots 5 GB. The sizes will be set when there is an
image of the desktop to measure.

## What the kernel needs for this

None of it exists, and none is planned before stage 7, except the first:

- writing to FAT (`fs/fat`, for the ESP);
- hashes checked as blocks are read, for the system image;
- a driver for the hardware watchdog;
- a restart after a panic;
- encryption of the data partition.

## Open

- **The ESP of a computer with Windows** has often only 100 MB. Four sets of Limine, kernel and
  initramfs have to fit beside Windows' own files, or OchraOS makes an ESP of its own. Today a
  set is below 5 MB, but it will grow with the drivers.
- **Classic and signatures:** pacman installs the kernel there and the initramfs is made on the
  computer, so no manifest of ours can cover it.
- **The language and the `unsafe` code of `ochra-boot`:** Rust can build for UEFI
  (`x86_64-unknown-uefi`), but calls to the firmware are `unsafe`. Either a small crate of its own
  holds them, as `ochra-frame` does for the kernel, or the `uefi` crate, a new dependency.
