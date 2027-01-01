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
- It is kept **for this installation,** together with the installation's ID: in the TPM, if there
  is one, as a value that `ochra-boot` writes and then locks until the next restart; otherwise in
  an EFI variable that only programs started by the firmware can see and change, not the running
  system (without the attribute for runtime access). With Secure Boot off neither stops somebody
  who can start a program of their own.
- Not in one of the TPM's *counters*. These never go down, not even when one is deleted and made
  anew. A computer could not be set up with an older version any more, even with an empty disk.
- **The data partition carries the number as well,** protected by its key. A version that is lower
  than that closes it again.

**For an installation that exists the number never goes down.** There is no key, no screen and no
setting for it, not for the owner either. Otherwise somebody with the laptop in their hands could
start an old version with a hole, and wait until the owner types the password of the disk.

**An older version can only begin anew, on erased data.** "Erased" must not mean what the disk
says, as who has the laptop can write to the disk what they like, also put back a copy. So it
hangs on a secret that is not on the disk:

- To open the data partition takes **two things: what the user types, and a secret of this
  installation.** `ochra-boot` keeps the secret next to the number, locked in the same way, and
  hands it only to a version that is not below the number.
- If the version on the disk is lower than any number that `ochra-boot` knows, it stops and says:

  > This is an older version of OchraOS with known holes. It can only start as a new
  > installation. **The files of the installation from 3 March will be lost for good,** unless
  > you have its recovery key. If you have not installed this yourself, switch the computer off,
  > and do not type your password.

- **Nothing happens by one key.** "Switch off" is chosen beforehand, and is what happens by itself
  after a minute. To go on, somebody has to type the word `DELETE`. (Not "hold a key": a firmware
  does not tell reliably that a key is held. And that word is in the same place on the usual Latin
  keyboards, as the firmware does not know the layout.)
- Only then `ochra-boot` **destroys the secret of the old installation,** and after that begins a
  new one with a number, an ID and a secret of its own. From then on the password alone opens
  nothing of the old data, in no version, not even from a copy of the disk.
- `ochra-boot` remembers the old number, and shows the same text, without the question, at every
  start until the system is updated. So the owner sees it, if somebody else has done this.

What is left:

- **The recovery key** opens the data without the secret: that is what it is for. Who types it
  into an old version has to rely on that version closing the data again. Therefore the last
  sentence of the text.
- Who has the laptop can make the data unreadable but for the recovery key. They could break the
  disk as well.
- Without Secure Boot, or without encryption, none of this holds: then who has the laptop reads
  the disk or starts what they like.

### Where the secret is, with a TPM and without

| | TPM 2.0 | No TPM, or only an old TPM 1.2 |
| --- | --- | --- |
| Where the secret and the number are | in the TPM | in an EFI variable, in the memory chip of the firmware |
| A program with root, while the system runs | cannot read the secret: it is locked until the restart | cannot read it: the variable is not visible any more |
| Somebody who changes only the disk | gets nothing | gets nothing |
| Somebody who starts another system on this computer | gets nothing, if the value is tied to what the firmware has started | **can read it,** if the firmware starts that system: with Secure Boot on every signed one, also those with known holes |
| Somebody who opens the computer and has some minutes | gets nothing by simple means | **can read the chip,** as the variable is not encrypted |

So without a TPM the secret helps against a changed disk, and no longer against somebody with the
computer, a screwdriver and time. They still do not have the password; but then it is as strong as
the password alone, which is how it is on most Linux systems today. An old version still cannot be
started for an installation that exists, as long as nobody changes the variable.

Most computers since about 2016 have a TPM 2.0. In some it is switched off in the settings of the
firmware. If there is none, the installer says so in the step "Encryption", and where to look for
it.

### When the recovery key is needed

Whenever the computer has lost its secret, or never had it:

- **after an update of the firmware (BIOS, UEFI), on some computers:** it clears the TPM or the
  EFI variables;
- after the settings of the firmware were reset, or its battery was taken out;
- after the TPM was cleared in the settings ("security chip");
- with a new mainboard;
- with the disk in another computer.

The screen for the disk password says so itself, in place of "wrong password":

  > This computer has lost its part of the key, so your password alone is not enough. Please type
  > your **recovery key**.
  >
  > This is normal after an update or a reset of the firmware (BIOS), with a new mainboard, or when
  > the disk was moved to another computer. **If nothing of this has happened, switch the computer
  > off and type nothing:** somebody may have changed it.

The help has a page with the same list, and with what to do **before** an update of the firmware:
have the recovery key at hand, not on this computer. Where the system makes such an update itself,
it asks for that first.

**What happens then,** for instance with the disk in a new computer:

1. `ochra-boot` does not know this installation. It makes a new secret for it, and hands that to
   the system, marked as new.
2. The user types the recovery key, and the data partition opens.
3. **The number comes back from the data partition.** If this version is lower, it closes the
   partition again and says which version is needed. Otherwise it leaves the number for
   `ochra-boot`, which takes it over at the next start. It takes only a higher one than its own,
   so nobody can lower it in this way.
4. The system asks for a password, the old one or a new one, and makes a new way in from that
   password and the new secret. The old one, which belonged to the lost secret, is removed.
5. From the next start on **the password is enough again.** The recovery key stays as it was.
   Settings can make a new one, which ends the old one.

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

- **The TPM:** the number, which the running system may read; the secret, which it must get only
  from `ochra-boot`, and which should be tied to what the firmware has started, so that no other
  system gets it. To be checked against the specification (`TPM2_NV_WriteLock`,
  `TPM2_NV_ReadLock`, a policy on PCRs), and tried in QEMU with a software TPM. What is tied to
  the firmware's own state is lost with each of its updates, and not only on some computers: how
  strict it can be has to be tried, too.
- **Two installations on one computer,** of which one is older on purpose: by the rule above the
  older one cannot begin without ending the other. Is that wanted?
- **The ESP of a computer with Windows** has often only 100 MB. Four sets of Limine, kernel and
  initramfs have to fit beside Windows' own files, or OchraOS makes an ESP of its own. Today a
  set is below 5 MB, but it will grow with the drivers.
- **Classic and signatures:** pacman installs the kernel there and the initramfs is made on the
  computer, so no manifest of ours can cover it.
- **The language and the `unsafe` code of `ochra-boot`:** Rust can build for UEFI
  (`x86_64-unknown-uefi`), but calls to the firmware are `unsafe`. Either a small crate of its own
  holds them, as `ochra-frame` does for the kernel, or the `uefi` crate, a new dependency.
