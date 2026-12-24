# SPDX-License-Identifier: MIT OR Apache-2.0
# Checksums and encodings, also of more data than fits in a pipe.

printf 'some data\n' > data
yes "a line of text to fill a file with" | head -c 5000000 > large
for sum in cksum sum md5sum sha1sum sha224sum sha256sum sha384sum sha512sum b2sum; do
    $sum data; $sum large
done
for kind in sysv bsd crc crc32b md5 sha1 sha256 blake2b sm3; do cksum -a $kind data; done
sha256sum data large > sums; sha256sum -c sums; echo change >> data; sha256sum -c sums; echo "$?"
sha256sum < large; cat large | sha256sum -
base64 data; base32 data; 
base64 -w 0 large | cksum; base64 large | base64 -d | cksum
for kind in --base64url --base32hex --base16 --base2msbf --z85 --base58; do
    head -c 8 data | basenc $kind; head -c 8 data | basenc $kind | basenc $kind -d; echo
done
echo '!!' | base64 -d; echo "$?"
