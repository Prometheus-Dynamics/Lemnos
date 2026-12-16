#!/usr/bin/env python3
"""Refuses a write to standard error that does not go through `lemnos_linux_sys::stderr::line`.

The daemon's lines carry the monotonic stamp, and stay whole beside a forked helper's, only when
they are written by that one writer (backends/linux-sys/src/stderr.rs). A line written any other
way comes out unstamped, and through `std::io::stderr` it can wait on a lock a forked child
inherited. So this check fails on any Rust source under backends/, engine/, drivers/ or
service/lemnosd/src that, outside test code:

  - uses eprintln!, eprint! or dbg!;
  - names io::stderr() (or std::io::stderr()) or STDERR_FILENO;
  - writes to descriptor 2 with a raw write call.

Test code is exempt: files under a tests/, examples/ or benches/ directory (programs of their own,
not the daemon), files named tests.rs or *_tests.rs, and any
item marked #[cfg(test)] (its whole braced body). The writer itself is exempt. Comments are not
read.

Usage: check-stderr-writers.py [PATH...]. With no path it checks the tracked files under the four
roots (`git ls-files`). `--self-test` runs its own cases on planted text.
"""

import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOTS = ("backends/", "engine/", "drivers/", "service/lemnosd/src/")
WRITER = "backends/linux-sys/src/stderr.rs"
FORBIDDEN = [
    (re.compile(r"\beprintln!"), "eprintln!"),
    (re.compile(r"\beprint!"), "eprint!"),
    (re.compile(r"\bdbg!"), "dbg!"),
    (re.compile(r"\bio::stderr\s*\("), "io::stderr()"),
    (re.compile(r"\bSTDERR_FILENO\b"), "STDERR_FILENO"),
    (re.compile(r"\bwrite\s*\(\s*2\s*,"), "a raw write to descriptor 2"),
]
CFG_TEST = re.compile(r"#\[cfg\((test|all\(test\b[^\]]*|any\([^\]]*\btest\b[^\]]*)\)\]")
STRINGS = re.compile(r'"(?:\\.|[^"\\])*"' + r"|'(?:\\.|[^'\\])'")


def is_test_path(path: str) -> bool:
    name = Path(path).name
    wrapped = "/" + path
    return (
        any(f"/{d}/" in wrapped for d in ("tests", "examples", "benches"))
        or name == "tests.rs"
        or name.endswith("_tests.rs")
    )


def code_of(line: str) -> str:
    """The line without string and char literals and without its comment."""
    line = STRINGS.sub('""', line)
    cut = line.find("//")
    return line if cut < 0 else line[:cut]


def findings(path: str, text: str) -> list[str]:
    if path == WRITER or is_test_path(path):
        return []
    out = []
    skip_depth = None  # brace depth while inside a #[cfg(test)] item
    pending = False  # a #[cfg(test)] was read; its item starts at the next code
    depth = 0
    for number, raw in enumerate(text.splitlines(), 1):
        code = code_of(raw)
        if skip_depth is None and CFG_TEST.search(code):
            pending = True
            code = CFG_TEST.sub("", code)
        if skip_depth is None and not pending:
            for pattern, what in FORBIDDEN:
                if pattern.search(code):
                    out.append(f"{path}:{number}: {what} outside stderr::line: {raw.strip()}")
        for ch in code:
            if ch == "{":
                if pending:
                    skip_depth = depth
                    pending = False
                depth += 1
            elif ch == "}":
                depth -= 1
                if skip_depth is not None and depth == skip_depth:
                    skip_depth = None
            elif ch == ";" and pending:
                # A bodiless item (`mod tests;`, a `use`): only it was test code.
                pending = False
    return out


def tracked() -> list[str]:
    listed = subprocess.run(
        ["git", "ls-files", "--", *ROOTS], capture_output=True, text=True, check=True
    ).stdout.split()
    return [p for p in listed if p.endswith(".rs")]


def check(paths: list[str]) -> int:
    bad = []
    for path in paths:
        bad += findings(path, Path(path).read_text(encoding="utf-8", errors="replace"))
    for line in bad:
        print(line)
    if bad:
        print(f"check-stderr-writers: {len(bad)} write(s) to stderr outside stderr::line")
        return 1
    print(f"check-stderr-writers: ok ({len(paths)} files)")
    return 0


def self_test() -> int:
    cases = [
        ("backends/x/src/a.rs", 'fn f() { eprintln!("x"); }', 1),
        ("backends/x/src/a.rs", 'fn f() { let _ = writeln!(io::stderr(), "x"); }', 1),
        ("backends/x/src/a.rs", 'fn f() { let _ = writeln!(std::io::stderr(), "x"); }', 1),
        ("engine/x/src/a.rs", "fn f() { dbg!(1); }", 1),
        ("drivers/x/src/a.rs", "fn f() { unsafe { libc::write(2, p, n) }; }", 1),
        ("service/lemnosd/src/a.rs", "fn f() { let fd = libc::STDERR_FILENO; }", 1),
        ("service/lemnosd/src/a.rs", 'fn f() { lemnos_linux_sys::stderr::line("x"); }', 0),
        ("backends/x/src/a.rs", '// eprintln!("in a comment")\nfn f() {}', 0),
        ("backends/x/src/a.rs", 'fn f() { let s = "eprintln!(x)"; }', 0),
        ("backends/x/src/a.rs", '#[cfg(test)]\nmod tests {\n    fn t() { eprintln!("x"); }\n}\nfn g() {}', 0),
        ("backends/x/src/a.rs", '#[cfg(test)]\nmod tests {\n    fn t() { let c = \'{\'; }\n}\nfn g() { eprint!("x"); }', 1),
        ("backends/x/src/a.rs", '#[cfg(test)]\nmod tests;\nfn g() { eprintln!("x"); }', 1),
        ("backends/x/tests/a.rs", 'fn f() { eprintln!("x"); }', 0),
        ("backends/x/src/boot_tests.rs", 'fn f() { eprintln!("x"); }', 0),
        ("drivers/x/examples/probe.rs", 'fn main() { eprintln!("x"); }', 0),
        ("drivers/x/src/examples.rs", 'fn f() { eprintln!("x"); }', 1),
        (WRITER, "fn f() { libc::write(2, p, n); }", 0),
    ]
    failed = 0
    for path, text, want in cases:
        got = len(findings(path, text))
        if got != want:
            failed += 1
            print(f"FAIL {path}: {text!r}: {got} findings, want {want}")
    # The checker reads files by path, as the gate runs it.
    with tempfile.TemporaryDirectory() as tmp:
        planted = Path(tmp, "a.rs")
        planted.write_text('fn f() { eprintln!("x"); }\n')
        if check([str(planted)]) != 1:
            failed += 1
            print("FAIL a planted file with eprintln! passed")
    print(f"check-stderr-writers self-test: {len(cases) + 1 - failed} passed, {failed} failed")
    return 1 if failed else 0


def main() -> int:
    args = sys.argv[1:]
    if args == ["--self-test"]:
        return self_test()
    if not args:
        return check(tracked())
    paths = []
    for arg in args:
        p = Path(arg)
        paths += [str(f) for f in sorted(p.rglob("*.rs"))] if p.is_dir() else [arg]
    return check(paths)


if __name__ == "__main__":
    sys.exit(main())
