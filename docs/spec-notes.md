# PAR 2.0 specification notes

Source: *Parity Volume Set Specification 2.0* (Nahas, Clements, Nettle, Gallagher,
2003-05-11), read from
<https://parchive.github.io/doc/Parity%20Volume%20Set%20Specification%20v2.0.html>.

This is a working summary for implementers. The spec is the normative text. Where these
notes rely on observed `par2cmdline` behaviour instead of the spec, they say so explicitly
("**observed**", par2cmdline 2.0.0, fixtures in `tests/fixtures/`).

## Conventions

- All integers are unsigned and little-endian: `u32` (4 bytes) or `u64` (8 bytes).
- Every field starts on a 4-byte boundary, and every packet length is a multiple of 4.
  Corruption can break alignment, so a reader must not rely on it when re-synchronising.
- Strings are **not** null-terminated. Their length is implied by the packet length.
  To reach 4-byte alignment, 1–3 zero bytes may be appended (the spec says "2 bytes"
  for Unicode strings). A reader strips trailing NUL bytes.
- "MD5" is the 16-byte MD5 digest. The spec does not say how `MD5-16k` treats files
  shorter than 16 KiB. The practical reading, used by par2cmdline, is the MD5 of the
  whole (short) file.

## Packet header (64 bytes)

| Offset | Size | Type      | Field |
|-------:|-----:|-----------|-------|
| 0      | 8    | bytes     | Magic: `P A R 2 \0 P K T` |
| 8      | 8    | u64       | Length of the **whole** packet, header included. Multiple of 4, minimum 64. |
| 16     | 16   | MD5       | Packet hash: MD5 of bytes `[32, length)`, i.e. Recovery Set ID + type + body |
| 32     | 16   | MD5       | Recovery Set ID |
| 48     | 16   | bytes     | Packet type |
| 64     | len−64 | bytes   | Body (multiple of 4) |

The spec ignores packets that fail the MD5 check. It also ignores packets whose type the
client does not understand.

## Core packet types (every client must understand these)

Type strings are exactly 16 bytes and NUL-padded:

| Packet   | Type bytes |
|----------|------------|
| Main     | `PAR 2.0\0Main\0\0\0\0` |
| FileDesc | `PAR 2.0\0FileDesc` |
| IFSC     | `PAR 2.0\0IFSC\0\0\0\0` |
| RecvSlic | `PAR 2.0\0RecvSlic` |
| Creator  | `PAR 2.0\0Creator\0` |

### Main

| Offset | Size | Type | Field |
|-------:|-----:|------|-------|
| 0  | 8    | u64      | Slice size (multiple of 4) |
| 8  | 4    | u32      | Number of files in the recovery set (N) |
| 12 | 16·N | MD5[N]   | File IDs of the recovery set, sorted |
| 12+16·N | 16·M | MD5[M] | File IDs of the non-recovery set, sorted |

- No count field exists for M. It is `(body_len − 12 − 16·N) / 16`.
- The order of file IDs fixes the order of input slices for the Reed-Solomon constants.
- **Recovery Set ID = MD5(Main packet body)** (observed and spec-consistent).

### File Description (FileDesc)

| Offset | Size | Type | Field |
|-------:|-----:|------|-------|
| 0  | 16 | MD5  | File ID |
| 16 | 16 | MD5  | MD5 of the entire file |
| 32 | 16 | MD5  | MD5 of the first 16 KiB of the file |
| 48 | 8  | u64  | File length in bytes |
| 56 | ?  | ASCII| File name, `/` as directory separator, NUL-padded to a multiple of 4 |

- **File ID = MD5(MD5-16k ‖ length(u64 LE) ‖ name)**, i.e. body bytes `[32, 56)` followed
  by the name **without** its NUL padding (observed: the padded variant does not match).
- Observed: par2cmdline pads `small.txt` (9 bytes) to 12 and leaves `part.bin`
  (8 bytes) unpadded, so the padding is 0–3 bytes.

### Input File Slice Checksum (IFSC)

| Offset | Size | Type | Field |
|-------:|-----:|------|-------|
| 0  | 16   | MD5 | File ID |
| 16 | 20·K | records | `{ MD5 (16), CRC32 (4, u32) }` per slice, in slice order |

- K = `(body_len − 16) / 20` = `ceil(file_length / slice_size)`.
- The last slice is zero-padded to the full slice size before hashing (observed: both
  the MD5 and the CRC32 of the last slice of `random.bin` match only with padding).
- CRC32 is the Ethernet/PKZIP CRC (reflected polynomial `0xEDB88320`, init and final
  XOR `0xFFFFFFFF`). Observed: matches Python's `zlib.crc32`.

### Recovery Slice (RecvSlic)

| Offset | Size | Type | Field |
|-------:|-----:|------|-------|
| 0 | 4 | u32 | Exponent |
| 4 | slice size | bytes | Recovery data |

### Creator

| Offset | Size | Type | Field |
|-------:|-----:|------|-------|
| 0 | ? | ASCII | Client identification, not NUL-terminated (but NUL-padded) |

- Every PAR2 file must contain a Creator packet. A client that cannot process a set
  must show this text to the user.
- Observed: `Created by par2cmdline version 2.0.0.` followed by 3 NUL bytes.

## Optional packets (Appendix A, not parsed in Phase 1)

| Packet | Type bytes | Body |
|--------|------------|------|
| Unicode filename | `PAR 2.0\0UniFileN` | File ID (16) + Unicode name |
| ASCII comment    | `PAR 2.0\0CommASCI` | ASCII text |
| Unicode comment  | `PAR 2.0\0CommUni\0` | MD5 of the ASCII comment packet (16) + Unicode text |
| Input file slice | `PAR 2.0\0FileSlic` | File ID (16) + slice index (u64) + data |
| Recovery file slice checksum | `PAR 2.0\0RFSC\0\0\0\0` | File ID (16) + `{MD5, CRC32, exponent u32}`[K] |
| Packed main      | `PAR 2.0\0PkdMain\0` | subslice size (u64) + slice size (u64) + N (u32) + IDs |
| Packed recovery slice | `PAR 2.0\0PkdRecvS` | exponent (u32) + data |

Type strings that do not begin with `PAR ` belong to applications.

## Galois field and recovery (needed in Phase 3)

- GF(2^16) with generator polynomial `0x1100B` (x^16 + x^12 + x^3 + x + 1).
- Slice data is processed as 16-bit little-endian words (inferred, not stated).
- Input slices are numbered across files in Main file-ID order, then slice order within
  each file. Input slice *i* gets constant `c_i = 2^n_i`, where `n_i` is the *i*-th
  integer `n ≥ 1` such that `n % 3 != 0 && n % 5 != 0 && n % 17 != 0 && n % 257 != 0`.
  The first constants are 2, 4, 16, 128, 256, 2048, 8192, 16384, 4107, 32856, 17132.
- Recovery word for exponent `e`: `R_e = Σ_i c_i^e · D_i` (sum = XOR).
- A partial last slice is treated as zero-padded.
- There are at most 32768 input slices.

## Placement, duplicates and file naming

- Packets may appear in any order, in any file, and may be repeated. Repeating the
  critical packets (Main, FileDesc, IFSC, Creator) in every volume is recommended.
- Packets from a different Recovery Set ID belong to a different set.
- The spec names recovery volumes `name.volXX-YY.par2`. par2cmdline (observed) uses
  `name.volXX+YY.par2`, where `XX` is the first exponent and `YY` is the **count** of
  recovery slices. Exponents are zero-padded to the same width only when needed
  (`basic.vol0+1.par2`).
- The index file is `name.par2` and holds no recovery slices.

## Recovery volume layout (observed, par2cmdline 2.0.0)

The spec says nothing about how recovery slices are spread over files. These rules
were derived by comparing the output of par2cmdline for many option combinations
(76 volume files, see the Phase 3 notes). oxipar reproduces them byte for byte.

- **Count from `-r P`:** `round(input_slices * P / 100)`, i.e.
  `(input_slices * P + 50) / 100`, and at least 1 when `P > 0`.
- **Default (variable) scheme:** the files hold 1, 2, 4, 8, … slices, and the last
  file takes whatever is left (12 → 1, 2, 4, 5).
- **`-u` or `-n N`:** uniform. `total / N` slices per file, and the first
  `total % N` files take one more. Without `-n`, N is the file count the variable
  scheme would produce.
- **Names:** `base.vol{first}+{count}.par2`. `first` is zero-padded to the number of
  digits of the total slice count, and `count` to the digits of the largest count
  (`vol000+01` … `vol063+37` for 100 slices).
- **Packets in a volume with `k` recovery slices:** `floor(log2 k) + 1` copies of the
  critical packets (Main, every FileDesc, every IFSC, cycled in that order),
  interleaved after the recovery packets. Recovery packet `j` is followed by
  critical packets `floor(j*T/k)` to `floor((j+1)*T/k) - 1` of the cycled sequence,
  where `T` is the total number of copies times the packets per copy. The Creator
  packet comes last, once.
- Exponents start at 0 and are consecutive across files.

## Slice size selection (observed, par2cmdline 2.0.0)

- **Explicit `-b N`:** the smallest multiple of 4 for which the per-file slice
  counts add up to at most N.
- **No `-s` and no `-b`:** a *different* rule. The slice size is
  `ceil(total_size / 2000)` rounded up to a multiple of 4. Per-file rounding can then
  exceed 2000 slices (5 files, 311 970 bytes: 156-byte slices, 2002 slices), which
  par2cmdline accepts. An explicit `-b2000` on the same input gives 160 bytes.
- Both rules matched par2cmdline on hundreds of random input sets (Phase 4).

## Unicode Filename packets (observed, par2cmdline 2.0.0)

- par2cmdline writes a `UniFileN` packet for every file whose name is not pure
  ASCII. The body is the File ID followed by the name in UTF-16LE (surrogate pairs
  above the BMP), NUL-padded to 4 bytes. The FileDesc packet still holds the UTF-8
  bytes.
- They are critical packets: written after the IFSC packets in the index file, and
  part of the cycled copies in the volumes (Main, FileDesc…, IFSC…, UniFileN…).
- **Their order is not deterministic.** par2cmdline hashes 2 files in parallel by
  default and writes the UniFileN packets as the files finish. With `-T1` they follow
  the command-line order, which is what oxipar always does.

## Observed par2cmdline 2.0.0 behaviour

- The Main packet comes first in every volume. In `.vol` files the RecvSlic packets come
  first and the critical packets follow.
- FileDesc packets do not follow Main's file-ID order.
- **Empty files are silently dropped.** They get no FileDesc packet and no Main entry,
  not even in the non-recovery set (fixture `tests/fixtures/withempty/`).

## Verification (observed, par2cmdline 2.0.0)

Derived by running `par2 verify` on damaged copies of a set; see the cross-validation
tests in `crates/oxipar/tests/crossval.rs`.

- **Exit codes:** 0 all files correct; 1 repair possible (also when every slice is
  found but a file must be rebuilt, e.g. shifted or extended); 2 repair not
  possible; 3 invalid arguments or no such `.par2`; 4 Main packet missing; 6 when
  every File Description packet is missing.
- **Counting:** "N out of M data blocks available" counts every slice of the
  recovery set found intact anywhere; repair is possible when the missing slices
  are no more than the valid recovery slices loaded.
- **Moved slices are found** at any byte offset, in the file itself, in other files
  of the set and in extra files given on the command line. A file whose whole
  content is another file of the set is reported as "is a match for".
- **Short last slice:** found right after its predecessor, or ending a file, but
  not at its original offset. So a file smaller than one slice that has grown is
  reported as "no data found". oxipar finds it there too.
- **Without IFSC packets** a damaged file contributes no slices; an intact or
  renamed file is still recognised by its full MD5.
- A damaged packet in a volume is skipped; the other packets are still used.

## Repair (observed, par2cmdline 2.0.0)

Derived by running `par2 repair`; see `compare_repair` in
`crates/oxipar/tests/crossval.rs`.

- **Exit codes:** 0 when the repair succeeds, and also when nothing needed
  repairing; 2 when repair is not possible (nothing is changed).
- **Backups:** a damaged file is renamed to `name.1`, or the next free number
  (`.2`, ...), and the repaired file takes its name. Missing directories are
  created.
- **Renames instead of rebuilds:** a renamed copy given as an extra file, or two
  swapped files, are moved back into place with no recovery data used and no
  backup left behind.
- **Contradictory set** (every slice checksum right, the whole-file MD5 in the FileDesc
  packet wrong): the slices decide. `verify` accepts the file (exit 0), and `repair`
  rebuilds it when it is damaged, missing or renamed (exit 0), with no warning. oxipar does
  the same since 0.2.2. par2cmdline-turbo 1.5.0 calls even the intact file damaged (exit
  1), and its repair ends with exit 5.
- **Recovery slices used:** exactly as many as there are missing slices ("27
  recovery blocks will be used to repair").
- **`-p`:** after a successful repair, or when nothing needed repairing (also
  with `verify -p`), the PAR2 files are deleted, with the backups made by this
  run. Older backups (`name.1` already there) are kept. Nothing is deleted when
  repair is not possible.
- **`-O`:** extra files are used only when they are a whole copy of a file of the
  set; they are not searched for slices. The files of the set are searched as
  usual.
- **`-i`:** damaged files are repaired without a backup. When a file is missing,
  par2cmdline 2.0.0 fails with exit 2 in this mode.

## Creation options (observed, par2cmdline 2.0.0)

- **`-l` (limited volumes):** with `L` the slice count of the largest input file,
  the last `k` volumes hold exactly `L` slices, `k` being the largest number that
  leaves at least `L` slices for the first volumes; those grow 1, 2, 4, ... as
  usual, the last one partial. Example: 30 slices, `L = 7`: 1, 2, 4, 2, 7, 7, 7.
- **Volume names with `-l`:** when the limit changes the layout, the first
  exponent is padded to the width of the last volume's first exponent, not of the
  total (100 slices, `L = 25`: `vol00+01` ... `vol75+25`). Otherwise the names are
  those of the default layout.
- **`-f N`:** exponents start at `N`; names are padded to the width of `N + count`.
- **`-R`:** directories given are searched recursively; without `-R` they are
  ignored. **`-L`:** symbolic links to files are followed; without it they are
  skipped, also when given explicitly. Links to directories are never followed.
- **`--redundancy-size`:** the number of slices it gives is not monotonic in the
  size (2048 bytes: 1 slice; 2184 to 3072: none; 3276: 1), so oxipar leaves it out.

## Ambiguities found in the spec

1. The header MD5 note ("includes the length as if it were appended") is unclear. In
   practice the MD5 covers bytes `[32, length)`.
2. The Recovery Set ID is called "an MD5 Hash of certain values" in one place and the
   MD5 of the Main body in another. Implementations use the Main body.
3. The File ID hash does not say whether the name's NUL padding is included. In
   practice it is not.
4. "16k" is not defined (16 000 or 16 384). **Observed:** it is 16 384 bytes, and a
   shorter file is hashed whole.
5. The sort order of file IDs in Main ("numeric value") gives no byte order.
   **Observed:** par2cmdline sorts them as 16-byte **little-endian** integers (the
   big-endian order does not match `tests/fixtures/basic`). This matters for creation.
6. The recovery exponent is a `u32` field but the text speaks of 16-bit exponents.
7. The byte order of 16-bit words in slice data is not stated.
8. Volume naming: the spec uses `volXX-YY` (exponent range) but par2cmdline uses
   `volXX+YY` (first exponent + count).
9. The spec allows a non-recovery set, but par2cmdline drops empty files instead of
   listing them there.
10. "CRC32 as specified by CCITT" conflicts with "same as Ethernet/PKZIP". The PKZIP
    variant is the one used.
11. The spec gives no rule for conflicting duplicates (two valid packets with the same
    type and file ID but different contents).
12. The spec does not say where a client should look for a file's zero-padded last
    slice once the file has changed. Observed behaviour is above (Verification).
13. The spec says nothing about the case where the chosen recovery slices give a
    singular matrix. With the PAR 2.0 constants `A[e][j] = c_j^e` is not always
    invertible (exponents `e` and `e + 65535` give equal rows, for a start). oxipar
    then picks other exponents one at a time.
