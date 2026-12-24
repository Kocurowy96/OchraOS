# SPDX-License-Identifier: MIT OR Apache-2.0
# The programs of coreutils that work on text.

seq 1 20 > numbers
printf 'pear 3\napple 10\nfig 2\napple 9\n' > fruit
head -n 3 numbers; head -c 5 numbers; tail -n 2 numbers; tail -c 6 numbers; tail -n +19 numbers
head -n -18 numbers; tac fruit
sort fruit; sort -k2,2n fruit; sort -r -u -k1,1 fruit; sort -c fruit; echo "sorted? $?"
printf '1.10\n1.9\n1.2\n' | sort -V; printf '1K\n1M\n1G\n5\n' | sort -h; printf 'Mar\nJan\nFeb\n' | sort -M
sort fruit | cut -d' ' -f1 | uniq -c; printf 'a\na\nb\n' | uniq -u; printf 'a\na\nb\n' | uniq -d
cut -c2-4 fruit; cut -d' ' -f2 --output-delimiter=: fruit; paste -s -d+ numbers; paste -d' ' numbers numbers | tail -n 1
tr a-z A-Z < fruit; tr -d 0-9 < fruit; tr -s p < fruit; tr -cd '[:digit:]\n' < fruit
wc fruit; wc -l -w -c -m -L fruit numbers
nl fruit; nl -ba -w3 -s: fruit; cat -n -E fruit; cat -A <<< $'tab\there'
expand -t 4 <<< $'a\tb'; unexpand -a -t 4 <<< 'a   b       c'; fold -w 7 <<< "a line that is folded"
fold -s -w 10 <<< "a line folded at spaces"; fmt -w 20 <<< "some words that fmt puts into lines of at most twenty columns"
pr -t -3 -l 7 numbers; pr -h title -l 20 -D date fruit
join <(sort -k1,1 fruit) <(printf 'apple red\nfig green\n'); comm <(printf 'a\nb\n') <(printf 'b\nc\n')
tsort <<< "a b b c a d"; ptx -w 40 <<< "a permuted index"; shuf -i 1-10 --random-source=/usr/bin/bash | sort -n | tr '\n' ' '; echo
shuf -e same same same -n 2
od -A x -t x1z -v <<< "some bytes"; od -t d4 -N 8 /usr/bin/bash; od -c <<< $'a\tb'
seq 1 0.5 3; seq -w 8 11; seq -s, 5; seq -f 'n%03g' 2
split -l 7 numbers part-; ls part-*; cat part-* | cksum; split -n 3 -d numbers piece-; wc -c piece-*
csplit -s numbers 5 '/12/' '{0}'; wc -l xx*
echo "a b" | tee copy1 copy2; cat copy1 copy2; tail -q -n 1 copy1 copy2
seq 200000 | sort -R | sort -n | cksum; seq 200000 | sort --parallel=4 -S 1M -r | cksum
seq 100000 | tac | sort -s -k1,1n | tail -n 1
