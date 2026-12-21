# Changelog

All notable changes to this project are documented in this file. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html). The `oxipar`
tool and the `oxipar-core` library share one version number.

## [Unreleased]

## [0.1.0] - 2026-12-21

First release.

### Command-line tool (`oxipar`)

- `create`: index file and recovery volumes, byte-identical to par2cmdline's for the
  same files and options (except for the Creator packet). Options `-s`, `-b`, `-r`,
  `-c`, `-f`, `-u`, `-n`, `-l`, `-R`, `-L`, `-a`, `-B`, `-m`, `-t`, `-q`, `-v`,
  `@FILE` and `@` (file names from a list or from standard input).
- `verify`: finds slices at any offset (moved, shifted, renamed, in other files),
  with par2cmdline's verdicts and exit codes. Options `-B`, `-t`, `-O`, `-p`,
  `--full-hash`, extra files.
- `repair`: restores damaged, missing, renamed and swapped files; damaged files are
  kept as `name.1`, `name.2`, ...; rebuilt files are checked against their MD5
  before any rename. Options `-i` (no backup), `-p` (purge), `-m` (memory limit,
  multi-pass), `-O`.
- `inspect`: shows the contents of a PAR2 set and any damaged packets.

### Library (`oxipar-core`)

- PAR2 packet parser for damaged input (resynchronisation on the packet magic,
  MD5 check of every packet), recovery-set loading with volume discovery.
- `create_set`, `verify_set`, `repair_set`.
- Multi-threaded, cache-blocked Reed-Solomon encoder over GF(2^16), with an AVX2
  build chosen at run time (`simd` feature, on by default; the only `unsafe` code).
- Memory limit for creation and repair: the work is split into passes over byte
  ranges of the slices.

[Unreleased]: https://github.com/luismiguelopes/oxipar/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/luismiguelopes/oxipar/releases/tag/v0.1.0
