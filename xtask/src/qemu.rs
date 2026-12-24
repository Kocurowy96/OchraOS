// SPDX-License-Identifier: MIT OR Apache-2.0

//! Boots the image in QEMU with OVMF.
//!
//! OVMF is UEFI firmware for virtual machines (part of the EDK II project). It comes as two
//! files: CODE (the firmware itself, read-only) and VARS (the UEFI variable store, e.g. boot
//! order). VARS is writable, so we give QEMU our own copy instead of the system one.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use crate::disk::Disks;
use crate::{Result, step};

/// Where distributions install OVMF, as (CODE, VARS) pairs. The first pair that exists is used.
/// Set `OVMF_CODE` and `OVMF_VARS` to use other files.
const OVMF_LOCATIONS: &[(&str, &str)] = &[
    // Arch Linux, Garuda
    (
        "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
        "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
    ),
    // Debian, Ubuntu (and the GitHub Actions runners)
    (
        "/usr/share/OVMF/OVMF_CODE_4M.fd",
        "/usr/share/OVMF/OVMF_VARS_4M.fd",
    ),
    // Fedora
    (
        "/usr/share/edk2/ovmf/OVMF_CODE.fd",
        "/usr/share/edk2/ovmf/OVMF_VARS.fd",
    ),
];

/// Boots the image with a window and the serial port connected to this terminal.
pub fn run(image: &Path, disks: &Disks) -> Result<()> {
    let mut qemu = command(image, disks)?;
    qemu.args(["-serial", "stdio"]);
    step("starting QEMU (close the window or press Ctrl+C to stop)");
    crate::run(&mut qemu)
}

/// How QEMU runs the guest's code here: `kvm` (on the CPU itself) if QEMU can use it,
/// otherwise `tcg` (plain emulation: works everywhere, but many times slower).
/// `OCHRA_ACCEL=tcg` asks for emulation even with KVM.
pub fn accelerator() -> Result<&'static str> {
    static FOUND: OnceLock<&str> = OnceLock::new();
    if let Some(found) = FOUND.get() {
        return Ok(found);
    }
    let found = match std::env::var("OCHRA_ACCEL").as_deref() {
        Ok("kvm") => "kvm",
        Ok("tcg") => "tcg",
        Ok(other) => return Err(format!("OCHRA_ACCEL is {other:?}, not kvm or tcg").into()),
        Err(_) if kvm_works()? => "kvm",
        Err(_) => "tcg",
    };
    step(&format!("QEMU accelerator: {found}"));
    Ok(FOUND.get_or_init(|| found))
}

/// Tries it: QEMU with an empty machine and only KVM allowed starts, and is told to quit, or
/// fails at once. That `/dev/kvm` exists would not be enough.
fn kvm_works() -> Result<bool> {
    let mut qemu = Command::new("qemu-system-x86_64")
        .args(["-machine", "none", "-accel", "kvm", "-nodefaults"])
        .args(["-display", "none", "-monitor", "stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot start qemu-system-x86_64: {error}"))?;
    // If QEMU has already given up, nobody reads this: no error of ours.
    let _ = qemu
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(b"quit\n");
    Ok(qemu.wait()?.success())
}

/// The machine every boot gets, without disks: `memory` as QEMU's `-m` takes it. `image` is
/// the boot image; the copy of the UEFI variables goes next to it.
pub fn machine(image: &Path, memory: &str) -> Result<Command> {
    let (code, vars) = find_ovmf()?;
    let vars_copy = image.with_file_name("ovmf-vars.fd");
    std::fs::copy(&vars, &vars_copy)?;

    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args(["-machine", "q35", "-m", memory])
        // `max`: every CPU feature the accelerator can offer (we will want SMEP/SMAP later).
        // `+invtsc`: a TSC with a constant rate, as on real CPUs for many years; `max` leaves
        // it out under KVM (it stops live migration), and the monotonic clock would then
        // only move in 10 ms ticks.
        .args(["-cpu", "max,+invtsc"])
        // Four cores, so SMP code always runs on more than one.
        .args(["-smp", "4"])
        // Only one, so that it is certain which one it is ([`accelerator`]).
        .args(["-accel", accelerator()?])
        .arg("-drive")
        .arg(pflash(&code, true))
        .arg("-drive")
        .arg(pflash(&vars_copy, false))
        // A triple fault resets the machine; stop instead of looping through boot forever.
        .arg("-no-reboot");
    Ok(qemu)
}

/// The QEMU command line shared by `run` and `test`: the machine with all test disks.
pub fn command(image: &Path, disks: &Disks) -> Result<Command> {
    let mut qemu = machine(image, "256M")?;
    // The test disks as two NVMe controllers. The first is QEMU's own (vendor 1b36) and
    // gets the fresh, writable copy for this boot. The second says it is Intel's
    // (`use-intel-id`), so the kernel must treat it as a real disk and never write to it
    // (`docs/security.md`). It allows only 16 KiB per command (`mdts=2`: 2^2 pages), so the
    // kernel's splitting of larger transfers is tested too. It is read-only for good: the
    // firmware (OVMF) repairs a damaged primary GPT header from the backup when it can
    // write, before the kernel ever sees it; its failed attempt shows up as "aio failed" on
    // QEMU's error output.
    let drives = [
        (0, &disks.boot.disk, "", ""),
        (1, &disks.damaged, ",readonly=on", ",mdts=2,use-intel-id=on"),
    ];
    for (index, disk, drive_options, device_options) in drives {
        qemu.arg("-drive")
            .arg(format!(
                "if=none,id=nvme{index},format=raw{drive_options},file={}",
                disk.display()
            ))
            .arg("-device")
            .arg(format!(
                "nvme,id=nvmectl{index},serial=OCHRA-DISK-{index},drive=nvme{index}{device_options}"
            ));
    }
    // The large disk (`disk::BIG_SECTORS`) as the second namespace of the second
    // controller, read-only like the first.
    qemu.arg("-drive")
        .arg(format!(
            "if=none,id=nvme1n2,format=raw,readonly=on,file={}",
            disks.big_nvme.display()
        ))
        .args(["-device", "nvme-ns,drive=nvme1n2,bus=nvmectl1,nsid=2"]);
    // A third controller, QEMU's own (so writable), with the filesystems of the boot test
    // (`written.rs`): the ext4 one `/checks/write` changes as namespace 1, the one marked
    // read-only as namespace 2; and the EROFS one (`erofs.rs`) as namespace 3.
    qemu.arg("-drive")
        .arg(format!(
            "if=none,id=nvme2,format=raw,file={}",
            disks.write_ext4.disk.display()
        ))
        .args([
            "-device",
            "nvme,id=nvmectl2,serial=OCHRA-DISK-2,drive=nvme2",
            "-drive",
        ])
        .arg(format!(
            "if=none,id=nvme2n2,format=raw,file={}",
            disks.marked.disk.display()
        ))
        .args([
            "-device",
            "nvme-ns,drive=nvme2n2,bus=nvmectl2,nsid=2",
            "-drive",
        ])
        .arg(format!(
            "if=none,id=nvme2n3,format=raw,file={}",
            disks.erofs.disk.display()
        ))
        .args(["-device", "nvme-ns,drive=nvme2n3,bus=nvmectl2,nsid=3"]);
    // The q35 machine's own SATA controller (ICH9 AHCI): the boot image on port 0, the
    // firmware boots from it; the test disks on ports 1 and 2, the large disk on port 3,
    // and the ext2 filesystem `/checks/write` changes on port 4. The models of ports 1 and
    // 4 are QEMU's own, so the kernel may write to them; the others' are not, so it must
    // not, and as QEMU's SATA disks cannot be read-only, xtask checks afterwards that it
    // did not.
    let sata = [
        (0, image, "QEMU HARDDISK", "OCHRA-BOOT"),
        (1, &disks.sata.disk, "QEMU HARDDISK", "OCHRA-SATA-1"),
        (
            2,
            &disks.sata_foreign.disk,
            "OCHRA FOREIGN DISK",
            "OCHRA-SATA-2",
        ),
        (3, &disks.big_sata, "OCHRA BIG DISK", "OCHRA-SATA-3"),
        (4, &disks.write_ext2.disk, "QEMU HARDDISK", "OCHRA-SATA-4"),
    ];
    for (port, disk, model, serial) in sata {
        qemu.arg("-drive")
            .arg(format!(
                "if=none,id=sata{port},format=raw,file={}",
                disk.display()
            ))
            .arg("-device")
            .arg(format!(
                "ide-hd,bus=ide.{port},drive=sata{port},model={model},serial={serial}"
            ));
    }
    Ok(qemu)
}

fn pflash(file: &Path, read_only: bool) -> String {
    let read_only = if read_only { "on" } else { "off" };
    format!(
        "if=pflash,format=raw,readonly={read_only},file={}",
        file.display()
    )
}

fn find_ovmf() -> Result<(PathBuf, PathBuf)> {
    if let (Ok(code), Ok(vars)) = (std::env::var("OVMF_CODE"), std::env::var("OVMF_VARS")) {
        return Ok((code.into(), vars.into()));
    }
    OVMF_LOCATIONS
        .iter()
        .map(|(code, vars)| (PathBuf::from(code), PathBuf::from(vars)))
        .find(|(code, vars)| code.exists() && vars.exists())
        .ok_or_else(|| "OVMF not found; install it or set OVMF_CODE and OVMF_VARS".into())
}
