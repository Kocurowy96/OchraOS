# SPDX-License-Identifier: MIT OR Apache-2.0
# Programs that ask the system about itself, or start others with something changed.

uname -s -m -o; uname -n; whoami; id -u; id -un; id root; id nobody; id -Gn nobody; id nothing; groups root; tty; echo "$?"
users; who; echo "who $?"; pinky -s; echo "pinky $?"; nproc --all > /dev/null; echo "nproc $?"; [ "$(nproc)" -ge 1 ] && echo processors
hostid | wc -c
pwd; /usr/bin/pwd; cd /usr/lib64; /usr/bin/pwd -L; /usr/bin/pwd -P; cd /tmp/work
env | sort; env -i A=1 /usr/bin/env; env -u HOME /usr/bin/printenv HOME; echo "$?"; printenv LC_ALL PATH; env -C / /usr/bin/pwd; env -S 'B=2 printenv B'
env --default-signal=PIPE --ignore-signal=INT bash -c 'kill -INT $$; echo "not interrupted"'
base=$(nice); echo $(($(nice -n 5 nice) - base)); nice -n 5 nice -n 30 nice
nohup echo "no hang-ups" 2> /dev/null; timeout 5 echo "in time"; timeout 0.1 sleep 5; echo "$?"; { timeout -s KILL 0.1 sleep 5; echo "$?"; } 2> /dev/null
timeout --preserve-status -k 1 0.1 sleep 5; echo "$?"; timeout --foreground 0.1 sleep 5; echo "$?"; timeout 1 no-such; echo "$?"
stdbuf -oL echo "line by line"; (echo a; sleep 0.05; echo b) | stdbuf -i0 cat
sleep 0.01 0.01; echo "$?"; sleep nothing; echo "$?"; kill -l TERM; kill -0 $$; echo "$?"
# On CI's host this is not allowed: Ubuntu's AppArmor profile for bwrap takes all rights from the
# programs in the container, also from root. In OchraOS it must work. (chroot(2) is compared
# with Linux in userspace/tests/chroot_root.c, as the real root.)
result=$(chroot / /usr/bin/echo "same root" 2>&1)
if [[ $result == *"Operation not permitted" && $(uname -v) != OchraOS* ]]; then result="same root"; fi
echo "chroot: $result"; chroot /missing true; echo "chroot $?"
stty -a; echo "stty $?"; getent passwd root; getent group tty; getent hosts localhost; echo "getent $?"
chcon -t type_t /tmp/work; echo "chcon $?"; runcon type_t true; echo "runcon $?"
echo "$SHLVL $UID $EUID $PPID" | wc -w; echo "$BASHPID $$" | wc -w; echo $((RANDOM >= 0)); echo "$OSTYPE $MACHTYPE $HOSTTYPE"
cat /proc/self/comm; readlink /proc/self/exe; tr '\0' ' ' < /proc/self/cmdline; echo; ls /proc/self/fd | wc -l; cat /proc/sys/kernel/ostype
