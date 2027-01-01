#!/bin/sh
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# The first program the kernel starts (/init, also /sbin/init): a script for BusyBox's shell,
# which the kernel runs through the `#!` line. It starts from the initramfs, or from the
# root disk when the kernel mounted one (`root=`, docs/vfs.md). It checks that the shell works (each check prints one line that
# `cargo xtask test` looks for), then starts an interactive shell on the console, again and
# again: init must never exit (the kernel panics if it does, as Linux does).
#
# The shell runs in a session of its own with the console as its controlling terminal
# (`setsid -c`), as getty would set up a login: that is what job control needs. The kernel
# never gives /dev/console to a session by itself.

echo "init: running as process $$"

# Interactive shells on the console, one after another, forever.
start_shells() {
    while true; do
        echo "init: starting a shell"
        setsid -c /bin/sh
        echo "init: the shell exited with status $?"
    done
}

# The line of /proc/mounts for `/` (read by the shell itself: BusyBox here has no grep).
root_mount() {
    while read -r source target rest; do
        if [ "$target" = / ]; then
            echo "$source $target $rest"
        fi
    done < /proc/mounts
}

# Started from the root disk (the kernel mounted it as /dev/root): check that root, then
# the shell. The checks below are for the boot from the initramfs.
root=$(root_mount)
case $root in
/dev/root\ *)
    echo "init: root $root"
    /bin/hello
    echo "init: /bin/hello from the root disk exited with status $?"
    # The kernel's own mounts moved onto the new root.
    targets=""
    while read -r source target rest; do
        targets="$targets$target "
    done < /proc/mounts
    echo "init: mounted on $targets"
    case $root in
    *" rw,"*)
        echo "written by init from the root disk" > /written-at-boot
        sync
        echo "init: wrote $(wc -c < /written-at-boot) bytes to the root disk"
        ;;
    *)
        if ! touch /written-at-boot 2> /dev/null; then
            echo "init: the root disk is read-only"
        fi
        ;;
    esac
    echo "init: checks done"
    start_shells
    ;;
esac

/bin/hello
echo "init: /bin/hello exited with status $?"

# Pipes between separate programs (fork, execve, pipe, wait4).
echo "init: pipeline $(echo ochra | cat | tr a-z A-Z)"
echo "init: counted $(seq 1 5 | wc -l) lines"

# Arithmetic, loops and functions inside the shell.
square() {
    echo $(($1 * $1))
}
total=0
for number in 1 2 3; do
    total=$((total + $(square "$number")))
done
echo "init: sum of squares $total"

# Exit statuses, a subshell, a job in the background.
false
echo "init: false gave $?"
(exit 7)
echo "init: subshell gave $?"
(exit 9) &
wait $!
echo "init: background job gave $?"

# Signals: a trap runs on the shell's own signal; a killed child reports its signal.
trap 'echo "init: trap ran for USR1"' USR1
kill -USR1 $$
# `yes` writes forever; when `head` has its lines and exits, SIGPIPE ends `yes`.
echo "init: $(yes ochra | head -n 3 | tr '\n' ' ')from yes"
cat <<EOF
init: here-document with $((6 * 7))
EOF

# Files: a redirect into /tmp, directories, a move, a glob (getdents64), removal.
cd /tmp
echo ochra > note
mkdir -p tree/branch
mv note tree/branch/
ln -s branch/note tree/link
echo "init: files $(cat tree/link) $(echo tree/*) $(ls tree/branch)"
rm -r tree
echo "init: /tmp holds $(ls -a /tmp | wc -l) entries again"
cd /

# Numbers of processes that are used again. (It checks its own results, and leaves pid_max as it was.)
/checks/numbers

# What a user may keep in sockets. (The same: it leaves the limits as they were.)
/checks/sockets

# What a program that wants to be taken for the kernel looks like in the log.
/checks/logname

# Disks, when the test disks of `cargo xtask` are there: the partitions the kernel found, the
# block device files (/checks/blockdev checks its own results), the ext4 and EROFS
# filesystems on them mounted (/checks/ext4 and /checks/erofs, the same), and the pattern partition of every test disk (NVMe and
# SATA) read whole through /dev, whose checksums xtask compares with the disk image.
if [ -e /dev/nvme0n1p1 ]; then
    cat /proc/partitions
    /checks/blockdev
    /checks/ext4
    /checks/erofs
    # The same filesystem on the foreign SATA disk through BusyBox's mount, which retries
    # read-only after EACCES (the kernel never writes that disk), and lists the mounts from
    # /proc/mounts.
    mkdir /tmp/mnt
    mount -t ext4 /dev/sdc3 /tmp/mnt
    mount
    echo "init: mounted $(cat /tmp/mnt/htree/target), $(ls /tmp/mnt/htree/many | wc -l) files"
    umount /tmp/mnt && rmdir /tmp/mnt
    # The two writable filesystems changed in every way the kernel can (xtask checks them
    # with e2fsprogs after the boot), and everything on the disks before the shell starts.
    # Only when the kernel command line asks for it, as the `boot` test does: the other tests
    # stop QEMU at any moment, which may be in the middle of a write.
    # (`cat`, not the shell's `read`: after a trap has run, as for USR1 above, BusyBox 1.38's
    # `read` spins forever, on Linux too.)
    case " $(cat /proc/cmdline) " in
    *" ochra.checks=write "*)
        /checks/write /dev/nvme2n1 ext4
        /checks/write /dev/sde ext2
        ;;
    esac
    sync
    for partition in nvme0n1p1 nvme1n1p1 sdb1 sdc1; do
        set -- $(dd if=/dev/$partition bs=65536 2>/dev/null | sha256sum)
        echo "init: $partition sha256 $1"
    done
fi

echo "init: checks done"
start_shells
