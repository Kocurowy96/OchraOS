# SPDX-License-Identifier: MIT OR Apache-2.0
# The least there is: the shell itself, and a program it starts.

echo "hello from bash $BASH_VERSION"
/usr/bin/echo "hello from coreutils"
seq 3 | tac
