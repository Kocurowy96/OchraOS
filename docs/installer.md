# The installer and Ochra Welcome

What the installer asks and promises, and what is left for the first login. Both belong to stage 7.
How the disk is used and how a broken system is repaired: `docs/updates.md`.

Two clickable prototypes show the steps, the texts and the look:
[`prototypes/installer.html`](prototypes/installer.html) and
[`prototypes/ochra-welcome.html`](prototypes/ochra-welcome.html) (open them in a browser; they load
nothing from the network). They are a pattern, not code to take over: the real applications will
use iced. Where a prototype and the documents differ, the documents are right. Partition sizes, the
battery level, the commands `ochra help` and `ochra motd off`, and the keyboard shortcuts in them
are examples, not decisions.

## The installer

### Steps

1. **Language and accessibility.** On the very first screen, as somebody who needs a screen reader
   or larger text would not reach a later one.
2. **Keyboard and time.** The layout follows the language until the user picks another. The
   question for the disk password at every start uses the same layout.
3. **Purpose:** desktop, server or minimal. There is no list of packages and no choice of a package
   manager (`docs/decisions.md`, 2026-11-21).
4. **Updates:** safe (A/B) or Classic. Minimal has no such question: it is always Classic, as a
   signed image that nobody can change is no place to add things to.
5. **Disk.**
6. **Encryption.**
7. **Account.** The first user is an administrator; root has no password. On a server also SSH.
8. **Summary.**
9. **Installation.**

### Rules

- **Nothing on the disk changes before the summary is confirmed.** The button says what will
  happen ("Erase and install"), not "Next".
- **The signature of the image is checked before the first write.** A damaged USB stick costs
  nobody their data.
- **Both slots are filled at once,** so there is something to go back to from the first day.
- The entry in the firmware's boot menu comes last. Until then the computer starts as before.
- **Windows' partition is never made smaller.** The installer uses free space. If there is none, it
  explains how to make some in Windows, which knows its own files.
- **Erasing a disk that holds anything is never selected beforehand:** not Windows, not another
  system, not a partition with files. The user has to choose it, and to confirm it in the summary.
- **Encryption is on by default.** It covers the data partition (A/B) or the whole system (Classic),
  not the system image, which is public and signed. The installer goes on only after the user has
  confirmed that the recovery key is saved.
- **SSH:** only on a server, only with a key. Without a key it does not start.

### A laptop without its charger

The level alone says little: a worn battery can be empty a few minutes after it showed 40 %. So
without the charger the installation begins only if **all three** hold:

| | At least | Why |
| --- | --- | --- |
| level | 40 % | worn batteries often break down at 20 or 30 % |
| time left under load | 30 minutes | copying takes about five; the highest use seen since the installer started counts, and checking the signature of the image, which comes before the first write, is a load |
| capacity, compared with a new one | 50 % | below that, the other two numbers cannot be trusted |

- No data, or data that make no sense (a capacity of 0, more than 100 %, a battery in use that loses
  nothing): the charger is required.
- Two batteries count together.
- A computer without a battery skips all this.
- The message names the condition that is not met: "The battery would last 12 minutes. 30 are
  needed. Connect the charger."
- If the charger is pulled out during the installation, there is a warning, and it goes on.

The numbers are a first guess, to be checked on old laptops.

### After a power cut

The installer that is started again finds the unfinished installation, and offers to **finish** it
or to **start anew**. (The partitions that it makes have a mark in their names until the end.) It
does not trust a note of how far it came, but looks at what is on the disk.

| Interrupted during | State of the disk | Finish? |
| --- | --- | --- |
| checking the signature | nothing has changed | there is nothing to finish |
| the partition table | the old table or the new one: it exists twice, with checksums | from here; Windows' partition is the same in both |
| encryption and the data partition | no files of the user are on it yet | this step starts again, with **a new recovery key**: the one saved before is worth nothing, and the installer says so |
| copying to slot A, slot B, recovery | each is checked against its manifest | yes: what is complete stays, the rest is copied. Only with the same version on the USB stick, otherwise all three are copied anew |
| the account | perhaps half of it | this step starts again and asks again: the answers were not written down anywhere |
| the ESP, the firmware's boot menu | the computer starts as it did before | this step starts again |

- Finishing needs the disk password, as soon as the data partition is encrypted.
- "Start anew" deletes only the partitions with the mark.
- **Installing again with the files kept** never formats the data partition, so the same table holds
  from the copying on. Slot B is touched only after slot A was checked, so there is always one
  complete system.
- **Classic, installing again:** as long as `/old-system` is there, what there is of the new
  system is deleted and copied once more.

### No disk found

The installer explains the usual reasons, and shows the PCI identification of the storage
controller (such as `8086:467f`), to send to us:

- Intel VMD or RST hides the disk. It can be switched off in the firmware's settings, but Windows
  may not start afterwards unless it was prepared; the installer says so.
- The disk is not connected, or broken: then the firmware does not show it either.
- OchraOS has no driver for the controller.

### OchraOS is already there

**A/B:** "Install again, keep my files".

1. The user unlocks the data partition. Nothing is replaced before that has worked.
2. Both slots, recovery and the files on the ESP are written anew.
3. The data partition is not formatted. Files, accounts and applications stay.
4. If asked for, the system settings are reset: the changes to `/etc` are put aside, not deleted,
   and the accounts stay.

Not together with the purpose "minimal": that is one system which the user changes, not two signed
copies. The installer says so, and what to choose instead: desktop or server to keep the files, or
another disk.

**Classic:** possible, but with less to rely on, as the system and the files are on one partition.

1. Unlock the partition and check its filesystem. If it has errors, the installer stops here.
2. List `/home`: the name, size and time of every file, and how many there are.
3. Check that there is room for the new system next to the old one.
4. Move the old system's directories into one of their own (`/old-system`). Nothing is formatted or
   deleted, and a power cut leaves everything in one of two places.
5. Install the new system, with the users, groups and passwords of the old one.
6. List `/home` again and compare. If anything is missing, the installer says so, and the old
   system can be put back.
7. The old system is deleted only after the new one has started, and the user is asked first.

What does not come back in Classic: packages that the user installed. The installer saves their
list, to install them again.

### Open

- Partition sizes: when there is an image of the desktop (`docs/updates.md`).
- The USB stick would have to carry two images, desktop and server, to install both without a
  network. Or it carries the desktop, and there is a smaller one for servers.

## Ochra Welcome

A window on the desktop after the first login. Every step can be skipped, and everything in it can
be changed later in Settings.

1. **Layout:** taskbar or dock.
2. **Look:** light or dark, a colour or a theme.
3. **Confirming changes:** password, click or hardware key (`docs/security.md`). Who chooses the key
   has to add a second way, for the day when it is lost.
4. **Applications,** with recipes for Windows programs.
5. **Habits:** what starts with the computer, what happens when windows are closed, crash reports.

- There is **one set of keyboard shortcuts,** whatever the layout. More may come later.
- **Nothing starts by itself** unless the user allowed it, even if the program asks for it.
- **Closing the last window ends the application.** This can be switched off.
- **Crash reports are off** until the user turns them on, and each is shown before it is sent.

Servers and the minimal system have no Ochra Welcome. A short text at login (MOTD) takes its place,
and can be switched off.

### Recipes and where programs come from

A program always comes from its maker, never from our servers. Where the maker wants people to sign
in first (Affinity, for example), the recipe opens the official page. When the download is there, it
checks the publisher's signature and installs it. The same goes for programs that cost money.
