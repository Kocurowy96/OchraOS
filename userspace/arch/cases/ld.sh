# SPDX-License-Identifier: MIT OR Apache-2.0
# The dynamic linker: which libraries programs need, run directly, preloading, errors.

# (Addresses are left out: they are random.)

. /tests/helpers
ld=/usr/lib/ld-linux-x86-64.so.2
# OchraOS has no vDSO (code of the kernel for programs to call, listed as a library).
$ld --list /usr/bin/bash | excluding linux-vdso | replace ' \(0x[0-9a-f]+\)' ''
ldd /usr/bin/ls | excluding linux-vdso | replace ' \(0x[0-9a-f]+\)' ''
$ld /usr/bin/echo "started by ld.so itself"
$ld --argv0 other-name /usr/bin/bash -c 'echo "$0"'
$ld --verify /usr/bin/ls; echo "ls: $?"
$ld --verify /etc/passwd; echo "passwd: $?"
LD_PRELOAD=/usr/lib/libz.so.1 cat /proc/self/maps | matching 'r-xp.*libz' | wc -l
LD_PRELOAD=/no/such.so echo "still runs"
LD_BIND_NOW=1 echo "bound at the start"
LD_LIBRARY_PATH=/usr/lib echo "with a search path"
LD_SHOW_AUXV=1 /usr/bin/true | matching 'AT_(PAGESZ|PHENT|FLAGS|UID|EUID|GID|EGID|SECURE|EXECFN|PLATFORM|CLKTCK)'
printf 'not a program' > text; chmod +x text
./text; echo "text: $?"
