# SPDX-License-Identifier: MIT OR Apache-2.0
# The programs of coreutils that make, copy, move and describe files.

mkdir -p tree/deep/er -m 755; mkdir -v single; mkdir single; echo "$?"; rmdir -v single; rmdir tree; echo "$?"
rmdir -p tree/deep/er; ls
mkdir tree; echo content > tree/file; ln -s file tree/link; ln tree/file tree/hard; mkfifo tree/fifo; mkdir tree/sub
touch -d '2020-01-02 03:04:05.123456789 UTC' tree/file; touch -r tree/file tree/sub; touch -h -d @1000 tree/link
stat -c '%n %F %s %a %A %h %U %G %u %g %b %B %o' tree/file tree/link tree/fifo tree/hard; stat -c '%n %F %a %h' tree/sub
stat -c '%y %Y %x' tree/file; stat -L -c %F tree/link; stat -c '%N' tree/link
cp tree/file copy; cp -v copy copy2; cp -p tree/file kept; stat -c '%y %a' kept
cp -r tree tree2; ls -R tree2 | sort; cp -a tree tree3; stat -c '%F %y' tree3/link tree3/sub tree3/hard; stat -c %h tree3/file
cp -l copy linked; stat -c %h copy; cp -s "$PWD/copy" symbolic; readlink symbolic
cp -n kept copy; cp -u kept copy; cp -b kept copy; ls; cp --reflink=auto copy re; cp --sparse=always copy sp; cp nothing x; echo "$?"
cp -r tree tree/inside; echo "$?"
mv -v copy moved; mv moved tree; mv -t tree copy2 kept; ls tree; mv tree renamed; mv -n renamed/file renamed/hard; mv missing x; echo "$?"
mv --exchange renamed/kept renamed/moved; echo "exchange $?"
ln -s nowhere dangling; ls -l dangling | cut -c1-10; cat dangling; echo "$?"; readlink dangling; readlink -f dangling
ln -sf elsewhere dangling; readlink dangling; ln renamed renamed2; echo "$?"; link renamed/file by-link; unlink by-link; ls by-link; echo "$?"
realpath renamed/../renamed/sub; realpath --relative-to=/usr/lib /usr/bin/ls; realpath -e nothing; echo "$?"
chmod 640 renamed/file; stat -c %a renamed/file; chmod u+x,g-r,o=w renamed/file; stat -c %A renamed/file; chmod -R a+rX renamed
chmod 7777 renamed/sub; stat -c '%a %A' renamed/sub; chmod --reference=renamed/file renamed/sub; stat -c %a renamed/sub
chown 0:0 renamed/file; echo "$?"; chgrp root renamed/file; echo "$?"
truncate -s 10000 sparse; stat -c '%s %b' sparse; truncate -s +5 sparse; truncate -s '<100' sparse; stat -c %s sparse
install -D -m 700 renamed/file bin/program; stat -c '%a %n' bin/program; install -d a/b/c; ls a
echo secret > hidden; shred -u -n 1 hidden; ls hidden; echo "$?"
f=$(mktemp); [ -f "$f" ] && stat -c '%a %s' "$f"; rm "$f"; d=$(mktemp -d here.XXXX); [ -d "$d" ] && echo "${#d}"; rm -r "$d"
mktemp -u template; echo "$?"; mknod node p; stat -c %F node; mknod node p; echo "$?"
touch old new; touch -d yesterday old; [ new -nt old ] && echo newer; touch -c not-made; ls not-made; echo "$?"
rm renamed; echo "$?"; rm -v renamed/hard; rm -rf renamed tree2 tree3; rm -f nothing; echo "$?"; ls -1; dircolors -b | head -n 1 | cut -c1-20
basename /a/b/c.txt .txt; dirname /a/b/c.txt; pathchk 'good/name'; echo "$?"; pathchk -p 'bad name*'; echo "$?"
