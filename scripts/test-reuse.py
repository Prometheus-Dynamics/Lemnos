#!/usr/bin/env python3
"""The gate's workspace tests, reused per package by content: a package whose tests passed with
exactly these inputs is not run again.

    test-reuse.py plan <metadata.json> <cache dir> <out dir>
        Writes into <out dir>:
          keys     "<package>\\t<key>" for every workspace package
          run      the packages whose key has no green record in <cache dir>, one per line
          reused   the others
          allow    "<package>\\t<absolute path>" for every package: what its tests may read inside
                   the repository (lemnos-test-inputs applies it with Landlock)
    test-reuse.py mark <out dir> <cache dir>
        Records every package in <out dir>/run as green under its key.
    test-reuse.py compiled <messages.json> <metadata.json>
        Fails, naming them, when a build read a repository file outside the package's inputs (an
        include_str! of an undeclared file): those are inputs too and must be declared.

A package's key is a SHA-256 over: the files that set the build's configuration and the
environment that changes what rustc makes (as scripts/features-cache.py has them); the toolchain;
this script, the launcher and the test configuration; every file of every workspace package its
tests can build from (normal, build and its own dev-dependencies); and every file under the
repository paths it declares in testing/test-inputs.toml. The launcher refuses its tests any
other read inside the repository, so nothing else can change their result.
"""

import bisect
import hashlib
import importlib.util
import json
import os
import subprocess
import sys
import tomllib

ROOT = os.getcwd()
INPUTS = "testing/test-inputs.toml"
# Read by every package's tests and builds (cargo's own configuration), and in every key already.
ALWAYS = ["Cargo.toml", "Cargo.lock", ".cargo", "rust-toolchain.toml"]
# The reuse machinery itself: a change to any of it runs everything again.
OWN = ["scripts/test-reuse.py", "scripts/features-cache.py", "testing/crates/test-inputs",
       "backends/linux-sys/src/landlock.rs", "testing/test-reuse", INPUTS]

_spec = importlib.util.spec_from_file_location("features_cache", "scripts/features-cache.py")
fc = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(fc)


def declared():
    with open(INPUTS, "rb") as f:
        table = tomllib.load(f)
    for package, paths in table.items():
        if not isinstance(paths, list) or not all(isinstance(p, str) for p in paths):
            sys.exit(f"test-reuse.py: {INPUTS}: {package} must be a list of paths")
        for p in paths:
            if os.path.isabs(p) or ".." in p.split("/") or not os.path.exists(p):
                sys.exit(f"test-reuse.py: {INPUTS}: {package}: {p!r} is not a repository path")
    return table


def file_hashes():
    """Every file in the worktree that git would see, sorted, with a hash of its content: the
    index's blob id for a tracked file as committed, the content's SHA-256 for one changed or
    untracked (a deleted tracked file is left out)."""
    staged = subprocess.run(["git", "ls-files", "-s", "-z"], capture_output=True, check=True).stdout
    hashes = {}
    for entry in staged.decode().split("\0"):
        if entry:
            meta, path = entry.split("\t", 1)
            hashes[path] = meta.split()[1]
    changed = subprocess.run(["git", "ls-files", "-z", "-m", "-o", "-d", "--exclude-standard"],
                             capture_output=True, check=True).stdout.decode().split("\0")
    for path in filter(None, changed):
        if os.path.isfile(path):
            with open(path, "rb") as f:
                hashes[path] = hashlib.sha256(f.read()).hexdigest()
        else:
            hashes.pop(path, None)
    paths = sorted(hashes)
    return paths, hashes


def under(index, prefixes):
    """The (path, hash) pairs of every file at or under each repository-relative prefix."""
    paths, hashes = index
    out = set()
    for prefix in prefixes:
        if prefix in hashes:
            out.add(prefix)
            continue
        start = prefix.rstrip("/") + "/"
        i = bisect.bisect_left(paths, start)
        while i < len(paths) and paths[i].startswith(start):
            out.add(paths[i])
            i += 1
    return [(p, hashes[p]) for p in sorted(out)]


def feed(h, pairs):
    for path, digest in pairs:
        h.update(f"{path}\0{digest}\0".encode())


def toolchain():
    out = []
    for cmd in (["rustc", "-vV"], ["cargo", "nextest", "--version"]):
        out.append(subprocess.run(cmd, capture_output=True, text=True, check=True).stdout)
    return "".join(out)


def plan(meta_path, cache, out):
    meta = json.load(open(meta_path))
    table = declared()
    names = {p["name"] for p in meta["packages"] if p["source"] is None}
    unknown = sorted(set(table) - names)
    if unknown:
        sys.exit(f"test-reuse.py: {INPUTS} names packages the workspace does not have: {unknown}")
    index = file_hashes()
    base = hashlib.sha256()
    base.update(toolchain().encode())
    feed(base, under(index, OWN + ALWAYS))
    for k in sorted(os.environ):
        if fc.ENV.match(k):
            base.update(f"{k}={os.environ[k]}\0".encode())
    os.makedirs(out, exist_ok=True)
    keys, run, reused, allow = [], [], [], []
    for name in sorted(names):
        dirs = fc.closure(meta, name, True)
        extra = [os.path.join(ROOT, p) for p in table.get(name, [])]
        h = base.copy()
        feed(h, under(index, [os.path.relpath(d, ROOT) for d in dirs] + table.get(name, [])))
        key = h.hexdigest()
        keys.append(f"{name}\t{key}")
        (reused if os.path.exists(os.path.join(cache, name, key)) else run).append(name)
        for p in dirs + extra + [os.path.join(ROOT, p) for p in ALWAYS]:
            allow.append(f"{name}\t{p}")
    if not keys:
        sys.exit("test-reuse.py: the workspace has no package")
    for file, lines in (("keys", keys), ("run", run), ("reused", reused), ("allow", allow)):
        with open(os.path.join(out, file), "w") as f:
            f.write("".join(l + "\n" for l in lines))


def mark(out, cache):
    keys = dict(l.rstrip("\n").split("\t") for l in open(os.path.join(out, "keys")))
    for name in (l.strip() for l in open(os.path.join(out, "run"))):
        if not name:
            continue
        os.makedirs(os.path.join(cache, name), exist_ok=True)
        open(os.path.join(cache, name, keys[name]), "w").close()


def compiled(messages, meta_path):
    meta = json.load(open(meta_path))
    table = declared()
    by_id = {p["id"]: p["name"] for p in meta["packages"] if p["source"] is None}
    bad = []
    for line in open(messages):
        try:
            m = json.loads(line)
        except ValueError:
            continue
        name = by_id.get(m.get("package_id"))
        if m.get("reason") != "compiler-artifact" or name is None:
            continue
        allowed = [d + os.sep for d in fc.closure(meta, name, True)]
        allowed += [os.path.join(ROOT, p) for p in table.get(name, [])]
        allowed += [os.path.join(ROOT, p) for p in ALWAYS]
        for f in m.get("filenames", []):
            for src in depinfo(f):
                if src.startswith(ROOT + os.sep) and not src.startswith(tuple(allowed)):
                    bad.append(f"{name}: {os.path.relpath(src, ROOT)}")
    if bad:
        print("test-reuse.py: builds read repository files their package does not declare in "
              f"{INPUTS}:", file=sys.stderr)
        for b in sorted(set(bad)):
            print(f"  {b}", file=sys.stderr)
        sys.exit(1)


def depinfo(artifact):
    import re
    d, name = os.path.split(artifact)
    stem = re.sub(r"\.(rlib|rmeta|so|a|dylib)$", "", name)
    stem = stem[3:] if stem.startswith("lib") and stem != name else stem
    dep = os.path.join(d, stem + ".d")
    if not os.path.exists(dep):
        return []
    text = open(dep).read().replace("\\\n", " ")
    first = text.split("\n", 1)[0]
    out = []
    for src in re.split(r"(?<!\\) ", first.split(": ", 1)[-1]):
        src = src.replace("\\ ", " ").strip()
        if src:
            out.append(os.path.normpath(os.path.join(ROOT, src)))
    return out


def main():
    args = sys.argv[1:]
    if len(args) == 4 and args[0] == "plan":
        plan(*args[1:])
    elif len(args) == 3 and args[0] == "mark":
        mark(*args[1:])
    elif len(args) == 3 and args[0] == "compiled":
        compiled(*args[1:])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
