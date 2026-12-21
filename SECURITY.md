# Security policy

## Supported versions

Only the latest release receives security fixes.

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub's
[private vulnerability reporting](https://github.com/luismiguelopes/oxipar/security/advisories/new),
not in a public issue. Include the oxipar version, the platform, and if possible a
PAR2 set or a command line that shows the problem.

You can expect an acknowledgement within a week. Once a fix is released, the
advisory is published with credit to the reporter, unless they prefer otherwise.

## Scope

oxipar reads PAR2 files that may come from untrusted sources, and `repair` writes
files whose names come from those PAR2 files. Of particular interest:

- A PAR2 file that makes `verify` or `repair` read or write outside the base
  directory (stored names are checked: absolute paths, `..`, and on Windows drive
  prefixes, `:`, reserved characters and device names are refused).
- A PAR2 file that makes oxipar crash, hang, or use unbounded memory.
- `repair` changing or deleting a file in a way other than the documented ones
  (backups `name.1`, `name.2`, ..., `-i`, `-p`).

The parser is fuzzed (`fuzz/`). `unsafe` code is limited to one module
(`crates/oxipar-core/src/simd.rs`), and can be left out with
`--no-default-features`.
