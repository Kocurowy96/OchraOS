+++
title = "Disks: NVMe, SATA and a hunt for a lost wake-up"
date = 2026-12-12
description = "How a rare boot hang turned out to be two steps done in the wrong order."
+++

Stage 3 is about files and disks. OchraOS now talks to two kinds of disk: NVMe, the modern SSD standard, and SATA, the older one. It reads partition tables, keeps recently used blocks in memory, and names the disks the way Linux does (`/dev/nvme0n1`, `/dev/sda`), with the same device numbers.

**Careful with real data.** For now it writes only to QEMU's virtual disks. The driver refuses to write to anything that doesn't identify itself as one, because a bug in a young driver could eat a real disk. A test proves the refusal: a second virtual disk claims to be someone else's, and the write fails before the device is touched.

**A 2 TiB disk that takes 16 KiB.** To test block numbers beyond four billion, the test machine gets a huge but almost empty disk (a sparse file). Four marker blocks sit far apart. When we deliberately break the driver so that one byte of the block number is dropped, the test fails exactly at the third marker.

**The lost wake-up.** A task that waits for something (a key press, data from a disk) does three things: check whether it has arrived, put its name on a waiting list, go to sleep. If the event lands in the middle of that, nobody wakes the task, and it sleeps forever.

In early December the boot test started hanging now and then, with the shell waiting for nothing, about one boot in eight while the host machine was busy. The first cause was a timer tick that caught a task half way to sleep and left it stuck. Ten days later, a second cause of the same kind showed up: a task signed up on the waiting list before marking itself as sleeping, so a wake-up arriving in between was used up for nothing. Boots on a single CPU hung about 5 times in 13. After the fix: none in 30.

To be sure, we put the old order back on purpose in a new test with four tasks fighting over one lock 3,000 times each. With the old order 7 of 8 boots hung. With the right one, 12 of 12 passed.

Next: ext2 and ext4, and booting from a disk.
