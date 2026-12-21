#!/usr/bin/env python3
"""Points the Homebrew formula at a new release.

    scripts/update-formula.py VERSION SHA256SUMS FORMULA

Rewrites every release archive `url` in FORMULA to VERSION, and the `sha256` line
that follows it to the checksum of that archive in SHA256SUMS (the file attached
to the GitHub release). Fails without writing anything if an archive is missing
from SHA256SUMS or the formula has no archive URL.
"""

import re
import sys

URL = re.compile(
    r'^(?P<indent>\s*)url "https://github\.com/luismiguelopes/oxipar/releases/download/'
    r'[^/"]+/oxipar-[^/"]+?-(?P<target>universal-apple-darwin|x86_64-unknown-linux-musl'
    r'|aarch64-unknown-linux-musl)\.tar\.gz"\s*$'
)
SHA = re.compile(r'^(?P<indent>\s*)sha256 "[0-9a-f]{64}"\s*$')


def main() -> int:
    version, sums_path, formula_path = sys.argv[1:4]
    sums = {}
    with open(sums_path, encoding="utf-8") as f:
        for line in f:
            digest, name = line.split()
            sums[name.lstrip("*")] = digest

    with open(formula_path, encoding="utf-8") as f:
        lines = f.read().splitlines(keepends=True)

    pending = None  # archive whose sha256 line comes next
    urls = 0
    for i, line in enumerate(lines):
        if m := URL.match(line):
            name = f"oxipar-{version}-{m['target']}.tar.gz"
            if name not in sums:
                sys.exit(f"{name} is not in {sums_path}")
            lines[i] = (
                f'{m["indent"]}url "https://github.com/luismiguelopes/oxipar/releases/'
                f'download/v{version}/{name}"\n'
            )
            pending = name
            urls += 1
        elif pending and (m := SHA.match(line)):
            lines[i] = f'{m["indent"]}sha256 "{sums[pending]}"\n'
            pending = None
        elif pending and line.strip():
            sys.exit(f"no sha256 line right after the url of {pending}")

    if urls == 0:
        sys.exit(f"no release archive url in {formula_path}")
    if pending:
        sys.exit(f"no sha256 line after the url of {pending}")
    with open(formula_path, "w", encoding="utf-8") as f:
        f.writelines(lines)
    print(f"{formula_path}: {urls} archives now point at {version}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
