# SPDX-License-Identifier: MIT OR Apache-2.0
# ls and its relatives, du, df, and dd.

mkdir d; echo 12345 > d/small; head -c 100000 /dev/zero > d/large; ln -s small d/link; touch -d @1700000000 d/* ; touch -h -d @1700000000 d/link d
ls d; ls -l --time-style=long-iso d | tail -n +2; ls -lS d | tail -n +2 | cut -c1-10; ls -r d; ls -F d; ls -m d
ls -1 --color=always d | cat -v; ls -ln --time-style=full-iso d | tail -n +2; ls -lh --time-style=iso d/large; ls -Q d; ls --group-directories-first -a d | sort
ls -d /usr /etc; ls -i d/small | wc -w; ls nothing; echo "$?"; ls /usr/bin | wc -l; ls -U /usr/share/zoneinfo | sort | cksum
dir d; vdir --time-style=+%F d | tail -n +2
du -a --apparent-size -b d | sort; du -s --apparent-size -b /usr/lib/python3.14 | wc -l; du -b --max-depth=0 d/large; du -k d/large
df /tmp | wc -l; df --output=target /tmp /dev; df -a > /dev/null; echo "df $?"; stat -f -c '%T %S' /tmp /proc
dd if=/dev/zero of=zeros bs=4k count=10 2>&1 | head -n 2; dd if=d/large bs=1 skip=99990 2> /dev/null | wc -c
dd if=d/small of=patched conv=ucase,notrunc 2> /dev/null; dd if=/dev/zero of=patched bs=1 seek=2 count=1 conv=notrunc status=none; od -c patched
dd if=/dev/zero of=holes bs=1M seek=5 count=0 status=none; stat -c '%s %b' holes; dd if=d/large of=copied iflag=fullblock oflag=append conv=notrunc bs=64k status=none; cksum < copied
seq 100000 | dd bs=512 conv=sync status=none | wc -c; head -c 1000 /dev/urandom | wc -c; head -c 5 /dev/full | od -c; echo x > /dev/full; echo "full $?"
sync; sync d/small; sync -f d; echo "sync $?"
