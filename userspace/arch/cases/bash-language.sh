# SPDX-License-Identifier: MIT OR Apache-2.0
# What bash does by itself: expansions, arithmetic, arrays, patterns, functions, control flow.

text="The quick brown fox"
echo "${#text} ${text:4:5} ${text: -3} ${text/quick/slow} ${text//o/0} ${text^^} ${text,,}"
echo "${text%% *} ${text##* } ${text#* } ${text% *}"
echo "${missing:-default} ${missing:+never} ${text:+set}"
(echo "${missing:?is not set}")
echo {a..e} {1..10..3} {x,y}{1,2} {01..03}
echo $((7 / 2)) $((-7 % 3)) $((2 ** 40)) $((0x1f + 017)) $((1 << 5 | 3)) $((5 > 3 ? 10 : 20))
echo $((9223372036854775807 + 1))
i=5; echo $((i++ + ++i)) $i
list=(one two "three four" five)
echo "${#list[@]} ${list[2]} ${list[@]:1:2} ${!list[@]}"
list+=(six); unset 'list[0]'; echo "${list[*]} / ${!list[*]}"
declare -A map=([red]=1 [green]=2 [blue]=3)
for key in $(printf '%s\n' "${!map[@]}" | sort); do echo "$key=${map[$key]}"; done
declare -i number=5; number+=3; echo "$number"
declare -n name=text; echo "${name:0:3}"
declare -r constant=1; (constant=2); echo "$?"
declare -p list map number | sort
printf '%05d|%-6s|%6s|%x|%o|%e|%q|%b\n' 42 ab cd 255 8 1234.5 "a b'c" 'x\ty'
printf -v variable '%03d' 7; echo "$variable"
shopt -s extglob nullglob
touch a1 a2 b1 .hidden "with space"
echo * ; echo a? [!a]* @(a1|b1) !(a*) ; echo none*; shopt -s dotglob; echo *
[[ foobar =~ ^(foo)(b.)r$ ]] && echo "${BASH_REMATCH[@]}"
[[ abc < abd && ! -e nothing && -f a1 && a1 -ef a1 ]] && echo "conditions"
case fox in f*x) echo first ;;& *o*) echo second ;; *) echo never ;; esac
factorial() { local n=$1; ((n <= 1)) && { echo 1; return; }; echo $((n * $(factorial $((n - 1))))); }
factorial 12
for ((n = 0; n < 5; n++)); do ((n == 1)) && continue; ((n == 4)) && break; echo -n "$n "; done; echo
while getopts "ab:c" option -a -b value -c; do echo "$option ${OPTARG-}"; done
set -- one two three; shift; echo "$# $* $1"
IFS=: read -r first rest <<< "a:b:c"; echo "$first $rest"
mapfile -t lines < <(seq 3); echo "${lines[@]}"
echo "$(< /etc/arch-release)" "$(echo nested $(echo deeply))"
eval 'echo "from $((1 + 1)) evals"'
trap 'echo "leaving $?"' EXIT
set -o pipefail; false | true; echo "pipefail $?"
(set -e; false; echo never); echo "set -e $?"
(set -u; echo "$nothing") 2> /dev/null; echo "set -u $?"
exit 3
