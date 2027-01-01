#!/bin/bash
# check-encryption.sh APP [ALLOWED...]: fails if the app carries encryption that isn't Apple's.
# ALLOWED are names it gives, such as ChaCha20 where only random numbers use it.
set -euo pipefail

[ $# -gt 0 ] || { echo "usage: check-encryption.sh APP [ALLOWED...]" >&2; exit 2; }
python3 - "$@" <<'END'
import pathlib
import re
import sys

APP = pathlib.Path(sys.argv[1])
ALLOWED = sys.argv[2:]
LIBRARIES = ("libcrypto", "libssl", "libgnutls", "libgcrypt", "libnettle", "libhogweed", "libmbed", "libsodium", "libbotan")
AES = bytes.fromhex("637c777bf26b6fc53001672bfed7ab76")
MARKS = {
    "AES's table": [AES, b"".join(byte.to_bytes(4, "little") for byte in AES)],
    "AES's round table": [bytes.fromhex("c66363a5f87c7c84"), bytes.fromhex("a56363c6847c7cf8")],
    "ChaCha20": [b"expand 32-byte k"],
    "rustls": [b"rustls-0.", b"tls13 "],
    "aws-lc": [b"aws-lc-sys-", b"aws_lc_", b"AWS-LC"],
    "ring": [b"/ring-0."],
    "OpenSSL": [b"OpenSSL 1.", b"OpenSSL 3.", b"OpenSSL 4."],
    "FFmpeg's ciphers": [b"_av_rc4_init", b"_av_blowfish_init", b"_av_twofish_init", b"_av_camellia_init",
                         b"_av_cast5_init", b"_av_tea_init", b"_av_xtea_init"],
}
# A round of AES on ARM's chips and on Intel's.
INSTRUCTIONS = re.compile(
    rb"[\x00-\xff][\x48-\x4b]\x28\x4e[\x00-\xff][\x68-\x6b]\x28\x4e"
    rb"|[\x00-\xff][\x58-\x5b]\x28\x4e[\x00-\xff][\x78-\x7b]\x28\x4e"
    rb"|(?:\x66[\x40-\x4f]?\x0f\x38[\xdc\xde].{1,9}?){2}", re.DOTALL)
MAGIC = {bytes.fromhex(magic) for magic in ("cffaedfe", "cafebabe", "cafebabf")}

found = []
checked = 0
for path in sorted(APP.rglob("*")):
    if path.is_symlink() or not path.is_file():
        continue
    content = path.read_bytes()
    if content[:4] not in MAGIC:
        continue
    checked += 1
    if path.name.startswith(LIBRARIES):
        found.append(f"{path.name} is an encryption library")
    # FFmpeg's plain AES makes its tables as it runs, so only what it calls tells.
    if b"Invalid data found when processing input\0" in content and b"_CCCrypt\0" not in content:
        found.append(f"{path.name} has FFmpeg's own AES")
    found += [
        f"{path.name} has {name}"
        for name, marks in MARKS.items()
        if name not in ALLOWED and any(mark in content for mark in marks)
    ]
    if "AES's instructions" not in ALLOWED and INSTRUCTIONS.search(content):
        found.append(f"{path.name} has AES's instructions")
if not checked:
    sys.exit(f"check-encryption.sh: no programs in {APP}")
if found:
    sys.exit("check-encryption.sh: not only Apple's encryption:\n  " + "\n  ".join(found))
print(f"only Apple's encryption in {checked} programs and libraries")
END
