# Changelog

All notable changes to this project are documented in this file. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html). The `oxipar`
tool and the `oxipar-core` library share one version number.

## [Unreleased]

## [0.2.5] - 2026-12-30

### Added

- Windows: create, verify and repair from Explorer, with a right click on a file or folder, or
  with "Send to" for several. `oxipar explorer install` adds the actions for the current user,
  without administrator rights, `oxipar explorer remove` removes them.

## [0.2.4] - 2026-12-27

### Added

- macOS: create, verify and repair from Finder, with a right click on files or folders, a
  progress window and a Stop button. `oxipar finder install` adds the two Quick Actions
  for the current user, `oxipar finder remove` removes them.
- Library: `on_disk_path`, the path of a file with its name spelled as in its directory.

### Fixed

- On macOS, the recovery volumes were not found when the name of the `.par2` file was given
  with its accents, or its case, written otherwise than on the disk.

## [0.2.3] - 2026-12-25

### Changed

- Faster `repair` where the disk is slow or many small files are damaged: rebuilt files are
  flushed to disk while they are written and checked, several at once, not afterwards one
  by one. As before, no file is replaced before everything is on the disk.

### Fixed

- On Linux and macOS, SIGTERM (`kill`, a shutdown) and closing the terminal clean up as
  Ctrl-C does, instead of leaving incomplete PAR2 files or temporary files behind.

## [0.2.2] - 2026-12-25

### Changed

- Faster `repair`: rebuilt files are checked slice by slice on all threads (MD5 and
  CRC32, as `verify` does), not by the MD5 of the whole file on one thread. Files without
  slice checksums are still checked by that MD5.
- A contradictory set, whose slice checksums match a file but whose whole-file MD5 does
  not, is now repaired. `verify` already accepted such a file.

## [0.2.1] - 2026-12-24

### Changed

- `create` uses less CPU time: it no longer computes a second MD5 of every slice that
  was never used. The files it writes are the same.
- Faster creation on Apple silicon, with a NEON encoder kernel: on an Apple M1, about 30%
  less time at 10% redundancy and 10% less at 20%. It adds one `unsafe` call, in the same
  module as the AVX2 one. The files are the same.

## [0.2.0] - 2026-12-23

### Changed (library, breaking)

- `create_set`, `verify_set`, `repair_set`, `load_files` and `load_with_volumes` take
  a `&Job` as their last argument. Pass `&Job::new()` when it is not needed.
- The error types have a `Cancelled` variant.
- Report structs and most error and status enums are `#[non_exhaustive]`, so that they
  can grow without breaking callers.
- The encoder, GF(2^16) arithmetic, hashing and volume layout modules are private:
  `encoder`, `gf16`, `hashing`, `recovery`, and with them `RecoveryEncoder`,
  `FileHasher`, `FileHashes`, `hash_reader`, `NewFile` and `IndexSet::new`.
- `CreateError::NotAFile` and `CreateError::InvalidOutputName` replace two uses of
  `CreateError::InvalidName`.
- `load_with_volumes` reads the files in parallel, like `load_files`.

### Added

- A progress bar for `create`, `verify` and `repair`, with an estimate of the time
  left in each stage. Only when standard error is a terminal, and not with `-q`.
- Ctrl-C cleans up: no partial recovery files or temporary files are left behind, and
  no original file is touched. A second Ctrl-C exits at once.
- `oxipar-core`: progress and cancellation with `Job`. Another thread can read the
  current stage and its progress, or cancel; the operation then removes the files it
  created and leaves the others as they were.
- `SourceInfo::path`: the real path of a loaded file.

### Fixed

- PAR2 files whose path is not valid UTF-8 can be used for repair, and `-p` deletes
  them.

## [0.1.2] - 2026-12-22

### Fixed

- `repair` destroyed an existing file called `name.oxipar-tmp`. Temporary files now
  always get a free name, and only files created by the same run are deleted.
- When a file could not be moved into place at the end of a repair, intact renamed
  files could be left under a temporary name, which the next repair overwrote. They
  now go back to where they were.

## [0.1.1] - 2026-12-22

### Fixed

- Creating or repairing large sets could push the machine into swap and take several
  times longer than it should. The default memory limit is now 1 GiB, or less on
  machines short of memory, instead of half of the physical memory.
- `-m` is now respected: `create` used about twice the limit, and the input buffers
  were not counted.
- Sets with large slices (tens of megabytes) are encoded faster: input slices are
  always processed in batches large enough to make up for going through the recovery
  data in memory.
- `RecoveryEncoder` users: input buffers can now exceed 32 MiB for slices over 2 MiB.
- A memory limit of a few bytes with slices smaller than 256 bytes no longer panics.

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

[Unreleased]: https://github.com/luismiguelopes/oxipar/compare/v0.2.5...HEAD
[0.2.5]: https://github.com/luismiguelopes/oxipar/compare/v0.2.4...v0.2.5
[0.2.4]: https://github.com/luismiguelopes/oxipar/compare/v0.2.3...v0.2.4
[0.2.3]: https://github.com/luismiguelopes/oxipar/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/luismiguelopes/oxipar/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/luismiguelopes/oxipar/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/luismiguelopes/oxipar/compare/v0.1.2...v0.2.0
[0.1.2]: https://github.com/luismiguelopes/oxipar/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/luismiguelopes/oxipar/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/luismiguelopes/oxipar/releases/tag/v0.1.0
