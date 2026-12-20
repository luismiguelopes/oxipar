# Test fixtures

All `.par2` files here were generated with **par2cmdline 2.0.0**. They are not
hand-crafted. The input data is deterministic, so the fixtures can be regenerated.

## `basic/`

Three input files, 4096-byte slices, 10% redundancy (2 recovery slices), 2 volumes:

- `random.bin`: 50 000 pseudo-random bytes (13 slices, the last one partial)
- `sub/notes.txt`: 300 text lines in a subdirectory (16 090 bytes)
- `small.txt`: 14 bytes (a single, mostly padding slice)

```sh
cd tests/fixtures/basic
par2 create -r10 -s4096 -n2 basic.par2 random.bin sub/notes.txt small.txt
```

Also in `basic/`, the same inputs with 12 recovery slices in par2cmdline's default
(variable) layout: 1 + 2 + 4 + 5 slices, with the critical packets interleaved:

```sh
par2 create -s4096 -c12 c12.par2 random.bin sub/notes.txt small.txt
```

## `withempty/`

An empty file next to two small ones, 1024-byte slices, 50% redundancy. par2cmdline
leaves `empty.dat` out of the set entirely.

```sh
cd tests/fixtures/withempty
head -c 3000 ../basic/random.bin > part.bin
cp ../basic/small.txt . && : > empty.dat
par2 create -r50 -s1024 -n2 withempty.par2 small.txt empty.dat part.bin
```

## `unicode/`

Non-ASCII names (an accented name in a subdirectory and an emoji), which makes
par2cmdline add Unicode Filename (`UniFileN`) packets. par2cmdline 2.0.0 hashes
2 files in parallel by default, so the order of those packets changes from run to
run. `-T1` makes it follow the command line:

```sh
cd tests/fixtures/unicode
par2 create -T1 -s1024 -c3 unicode.par2 "ünï 😀.bin" plain.txt "pasta/ação.txt"
```

## Regenerating the input data

```sh
python3 -c '
import random
r = random.Random(20261220)
open("random.bin","wb").write(bytes(r.getrandbits(8) for _ in range(50_000)))
open("sub/notes.txt","w").write("".join(f"line {i}: the quick brown fox jumps over the lazy dog\n" for i in range(300)))
open("small.txt","w").write("hello, oxipar\n")
'
```

Every `.par2` file must pass `par2 verify` against the data next to it.
