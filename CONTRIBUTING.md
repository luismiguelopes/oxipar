# Contributing to oxipar

Bug reports, compatibility problems with other PAR2 tools, and pull requests are
welcome. For security problems, see [SECURITY.md](SECURITY.md).

## Reporting a bug

The issue form asks for the oxipar version (`oxipar --version`), the platform, the
command line, and its output. For a verification or repair problem, the output of
`par2 verify` on the same set helps a lot. If you can, attach a small set that shows
the problem.

## Building and testing

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test --workspace --no-default-features   # without the only unsafe module
```

Run the tests in the foreground: the Ctrl-C tests fail when the shell starts them as a
background job, because SIGINT is then ignored.

Tests that compare oxipar with par2cmdline are skipped when `par2` is not on the
`PATH`. With it installed, the slow differential tests run random cases against it:

```sh
OXIPAR_CROSSVAL_CASES=500 cargo test --release -p oxipar --test crossval -- --ignored
```

The parser has a fuzz target (needs nightly and `cargo-fuzz`):

```sh
cargo +nightly fuzz run parse_packets
```

`scripts/bench.sh` and `scripts/bench-repair.sh` compare speed with par2cmdline
(and par2cmdline-turbo or ParPar, when installed). See
[docs/performance.md](docs/performance.md).

## Issues and pull requests

- Every change goes through a pull request, the maintainer's included. Nothing is
  pushed directly to `main`.
- Open an issue first for new features, changes in behaviour, and anything that needs
  a decision. A small fix can go straight to a pull request.
- One subject per pull request, linked to its issue (`Closes #123`).
- It is merged once CI is green. The macOS arm64 job sometimes fails after 15 minutes
  because GitHub has no free machine ("The job was not acquired by Runner"): that is
  not a test failure, and `rerun.yml` runs the job again by itself, up to 10 attempts.

## Releasing (maintainer)

1. A pull request with the version in `Cargo.toml` (twice) and `Cargo.lock`, and the
   `Unreleased` section of the changelog renamed to the version, with its link.
2. After merging, push the tag `vX.Y.Z`: `release.yml` builds the binaries and creates
   a draft release.
3. Check the draft and publish it: `homebrew.yml` then updates the Homebrew tap.
4. `cargo publish --workspace`.

## Guidelines

- Compatibility with par2cmdline comes first: for the same files and options,
  created files must stay byte-identical (except for the Creator packet), and
  verification must reach the same verdict and exit code. Any deliberate difference
  is documented in the README.
- par2cmdline is GPL-licensed and oxipar is MIT/Apache-2.0: do not copy or port its
  code. Its behaviour can be observed by running it; notes on the specification and
  on observed behaviour are in [docs/spec-notes.md](docs/spec-notes.md).
- `unsafe` is only allowed in `crates/oxipar-core/src/simd.rs`, behind the `simd`
  feature, with a `// SAFETY:` comment on every block. Changes that need more
  should be discussed in an issue first.
- New behaviour needs tests; damage scenarios should be checked against par2cmdline
  where it applies.
- Add a line to the `Unreleased` section of [CHANGELOG.md](CHANGELOG.md).

## License

Unless you explicitly state otherwise, any contribution intentionally submitted for
inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual
licensed under the MIT and Apache-2.0 licenses, without any additional terms or
conditions.
