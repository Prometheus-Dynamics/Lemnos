#!/bin/sh
# Regenerates the threaded-xz fixtures in this directory from a fixed recipe, with the xz and
# openssl found on PATH (the fixtures were made with xz 5.8.2):
#
#   sh make-fixtures.sh [OUT_DIR]          OUT_DIR defaults to this directory
#
# Written here: threaded-recipe-64m.img.xz, blocks-8192.img.xz, blocks-8193.img.xz,
# threaded-record.xz, multi-block.img.xz and multi-block-signed.img.xz. The tests never run xz or
# openssl.
#
# Not written here: threaded-64m.img.xz, gaia-multi-block-unsigned.img.xz and
# gaia-multi-block-signed.img.xz, which the image builder made from its own raw images. Their
# sha256s are checked below. The raw images are not in the repository.
# gaia-multi-block-*.img.xz were dumped by the image builder (`gaia-flash-image` at rev 74509393,
# test `a_multi_block_image_is_read_back_whole_unsigned_and_signed`).
set -eu
DIR=$(cd "$(dirname "$0")" && pwd)
OUT=${1:-$DIR}
PYTHON=${PYTHON:-python3}
# The image builder's command, in one place. Thread counts 2 and up give the same bytes; -T1 gives
# a different (single-thread) layout with no sized block headers, so do not use it.
XZ_CMD="xz -6 --check=crc64 --block-size=64MiB -T2"

echo "xz: $(xz --version | head -1)"
check_builder_fixture() { # $1 = filename, $2 = expected sha256
  if [ -f "$DIR/$1" ]; then
    got=$(sha256sum "$DIR/$1" | cut -d' ' -f1)
    [ "$got" = "$2" ] || { echo "$1: sha256 $got, expected $2" >&2; exit 1; }
  fi
}
check_builder_fixture threaded-64m.img.xz 87de9f1d5b4f15861242925106a7661459fa614b1a9e0f450ce8ea747d1deff0
check_builder_fixture gaia-multi-block-unsigned.img.xz b667d9daee141482d2e58e479f70a427eab014234487b05b48244997596a7ef6
check_builder_fixture gaia-multi-block-signed.img.xz 19e0511907b2b1e668c04daa630f4613cbaf39b4fc9bf12eedfdeab6d1aa11b9

TMP=$(mktemp -d "${TMPDIR:-/tmp}/make-fixtures.XXXXXX")
trap 'rm -rf "$TMP"' EXIT

# The recipe's image: 160 MiB in 32 units of 5 MiB. Zeros, except: unit 6 is one repeated text
# line, and units 3, 4 and 20 start with a 16 KiB chunk of hash-chain bytes (not compressible).
# Unit 4 repeats unit 3's chunk 5 MiB later, so a match reaches back past 1 MiB of dictionary.
$PYTHON -I - "$TMP/recipe.img" <<'PY'
import hashlib, sys
MIB = 1 << 20
def chain(seed, n):
    out, h = bytearray(), seed
    while len(out) < n:
        h = hashlib.sha256(h).digest()
        out += h
    return bytes(out[:n])
chunk_a = chain(b"lemnos threaded fixture A", 16 << 10)
chunk_b = chain(b"lemnos threaded fixture B", 16 << 10)
text = (b"the first-flash fixture repeats this line\n" * (5 * MIB // 40 + 1))[: 5 * MIB]
with open(sys.argv[1], "wb") as f:
    for i in range(32):
        if i in (3, 4, 20):
            chunk = chunk_b if i == 20 else chunk_a
            f.write(chunk + bytes(5 * MIB - len(chunk)))
        elif i == 6:
            f.write(text)
        else:
            f.write(bytes(5 * MIB))
PY
$XZ_CMD -c "$TMP/recipe.img" > "$OUT/threaded-recipe-64m.img.xz"

# The block-count streams: 64-byte blocks of zeros, check none (the count is what is tested; a
# check adds about 8 bytes a block). 8192 blocks is the largest stream accepted; 8193 is refused.
for n in 8192 8193; do
  head -c $((n * 64)) /dev/zero > "$TMP/zeros-$n.raw"
  xz -6 --check=none --block-size=64 -T2 -c "$TMP/zeros-$n.raw" > "$OUT/blocks-$n.img.xz"
done

# The signature record for the builder's image (the sample's sha256 and size), as the second
# stream. Ed25519 over the first-flash message (tag, version, board, format, size, sha256), seed 7
# repeated 32 times (the test vector's key). The record format is that of drivers/slot-store.
# The check: the same steps reproduce vector-record.bin for small.img, byte for byte.
record() { # $1 = size, $2 = sha256 hex, $3 = out file
  $PYTHON -I - "$1" "$2" "$TMP/msg.bin" <<'PY'
import struct, sys
size, sha = int(sys.argv[1]), bytes.fromhex(sys.argv[2])
board, fmt = b"flash-test", b"disk"
msg = (b"lemnos-first-flash\0" + struct.pack("<I", 1)
       + struct.pack("<I", len(board)) + board
       + struct.pack("<I", len(fmt)) + fmt
       + struct.pack("<Q", size) + sha)
open(sys.argv[3], "wb").write(msg)
PY
  # The seed as PKCS#8 (Ed25519), and its public key.
  printf '302e020100300506032b657004220420' | xxd -r -p > "$TMP/key.der"
  printf '%s' "$(printf '07%.0s' $(seq 32))" | xxd -r -p >> "$TMP/key.der"
  openssl pkey -inform DER -in "$TMP/key.der" -out "$TMP/key.pem" 2>/dev/null
  openssl pkey -in "$TMP/key.pem" -pubout -outform DER 2>/dev/null | tail -c 32 > "$TMP/pub.bin"
  openssl pkeyutl -sign -inkey "$TMP/key.pem" -rawin -in "$TMP/msg.bin" -out "$TMP/sig.bin"
  $PYTHON -I - "$TMP/pub.bin" "$TMP/sig.bin" "$3" <<'PY'
import hashlib, sys
pub, sig = open(sys.argv[1], "rb").read(), open(sys.argv[2], "rb").read()
assert len(pub) == 32 and len(sig) == 64
rec = b"LMNSSIG1" + bytes([1, 0, 0, 0]) + hashlib.sha256(pub).digest() + sig
assert len(rec) == 108
open(sys.argv[3], "wb").write(rec)
PY
}
record 16384 f30a82fe97de9b784dd7b5735958b28dbfa95f94c0ba6d4834b441ab78b65c58 "$TMP/vector.bin"
cmp "$TMP/vector.bin" "$DIR/vector-record.bin" || { echo "the record steps do not reproduce vector-record.bin" >&2; exit 1; }
record 167772160 326c678268e0a2ca05ce03d3c5cc2b0737f6137bb484a53017a998cfd507a16f "$TMP/sample.bin"
xz -0 --check=crc64 -c "$TMP/sample.bin" > "$OUT/threaded-record.xz"

# The multi-block image: one stream of four blocks at 64 MiB (three full blocks and a short
# fourth of 2 MiB + 513 bytes), CRC64, LZMA2 preset 6 (8 MiB dictionary). Each block starts with
# 16 KiB of hash-chain bytes (not compressible); block 1 is all zeros; block 2 has a 1 MiB text
# run after its chain bytes; block 3's last 513 bytes are a text line. The raw image is built here
# and deleted; it is never in the repository.
$PYTHON -I - "$TMP/multi.img" <<'PY'
import hashlib, sys
MIB = 1 << 20
BLOCK = 64 * MIB
def chain(seed, n):
    out, h = bytearray(), seed
    while len(out) < n:
        h = hashlib.sha256(h).digest()
        out += h
    return bytes(out[:n])
line = b"the multi-block fixture repeats this line\n"
with open(sys.argv[1], "wb") as f:
    for block, length in enumerate([BLOCK, BLOCK, BLOCK, 2 * MIB + 513]):
        body = bytearray(length)
        if block != 1:
            body[: 16 << 10] = chain(b"lemnos multi-block fixture %d" % block, 16 << 10)
        if block == 2:
            body[MIB : 2 * MIB] = (line * (MIB // len(line) + 1))[:MIB]
        if block == 3:
            body[-513:] = (line * 13)[:513]
        f.write(body)
PY
$XZ_CMD -c "$TMP/multi.img" > "$OUT/multi-block.img.xz"
MULTI_LEN=$(stat -c %s "$TMP/multi.img")
MULTI_SHA=$(sha256sum "$TMP/multi.img" | cut -d' ' -f1)
echo "multi-block.img.xz: $MULTI_LEN bytes, sha256 $MULTI_SHA"
rm -f "$TMP/multi.img"
# The signed file: the image's stream, then the record for it as a second stream (the same
# Ed25519 seed as the vector and the threaded record).
record "$MULTI_LEN" "$MULTI_SHA" "$TMP/multi-record.bin"
xz -0 --check=crc64 -c "$TMP/multi-record.bin" > "$TMP/multi-record.xz"
cat "$OUT/multi-block.img.xz" "$TMP/multi-record.xz" > "$OUT/multi-block-signed.img.xz"

echo "wrote threaded-recipe-64m.img.xz, blocks-8192.img.xz, blocks-8193.img.xz, threaded-record.xz, multi-block.img.xz, multi-block-signed.img.xz"
