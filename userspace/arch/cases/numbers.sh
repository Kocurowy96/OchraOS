# SPDX-License-Identifier: MIT OR Apache-2.0
# Arithmetic with programs: expr, factor, numfmt, test, seq, printf, dates.

expr 3 + 4 \* 2; expr length "hello"; expr substr hello 2 3; expr index hello l; expr abc : 'a\(.\)c'
expr 5 / 0; echo "$?"; expr 0; echo "$?"; expr 99999999999999999999 + 1
factor 1 97 360 1000000007 18446744073709551557 340282366920938463463374607431768211457
numfmt --to=iec 1048576 123456789; numfmt --from=si 5K 2M; numfmt --grouping 1234567; numfmt --to=si --suffix=B 1500
/usr/bin/test 3 -gt 2; echo "$?"; /usr/bin/test a = b; echo "$?"; /usr/bin/[ -d /tmp ]; echo "$?"; /usr/bin/[ 1; echo "$?"
/usr/bin/printf '%d %s %.3f %x %c\n' 42 text 3.14159 255 z; /usr/bin/printf '%b' 'a\nb\n'; /usr/bin/printf '%q\n' "a b"
/usr/bin/echo -e 'a\tb\x41'; /usr/bin/echo -n none; /usr/bin/echo
date -d '2026-12-24 18:30:00 UTC' '+%Y-%m-%d %H:%M:%S %A %j %s %U'; date -u -d @0; date -d '2024-02-28 +2 days' +%F
TZ=Europe/Warsaw date -d '2026-07-01 12:00 UTC' '+%H:%M %Z'; TZ=UTC-5 date -d @86400 '+%F %T'
date -d nonsense; echo "$?"; [ "$(date +%Y)" -ge 2026 ] && echo "a year that makes sense"
true; echo $?; /usr/bin/true; echo $?; /usr/bin/false; echo $?
yes no | head -n 2; seq 1000000 | tail -n 1
