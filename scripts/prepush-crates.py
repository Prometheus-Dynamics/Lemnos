#!/usr/bin/env python3
"""The workspace packages a change reaches: each package with a changed file in its directory, and
every workspace package that depends on one of those, directly or through others, by any kind of
dependency (normal, build or dev). What scripts/prepush.sh lints and tests, so a package whose tests
use a changed one is never left out by a hand-made list.

A changed file in no package's directory reaches none, except the workspace's own build files
(the root Cargo.toml, Cargo.lock, rust-toolchain.toml, .cargo/), which reach every package.

The change is the tree as it is (committed, staged, unstaged and untracked files) against the merge
base of HEAD and BASE.

    prepush-crates.py [BASE]   one package name per line, sorted (BASE: origin/next)
    prepush-crates.py --self-test
"""

import json
import os
import subprocess
import sys

WHOLE = ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "rust-toolchain")
WHOLE_DIRS = (".cargo/",)


def reached(metadata, root, changed):
    """The names of the workspace packages `changed` (paths relative to `root`) reaches."""
    members = set(metadata["workspace_members"])
    packages = [p for p in metadata["packages"] if p["id"] in members]
    dirs = {}
    for package in packages:
        rel = os.path.relpath(os.path.dirname(package["manifest_path"]), root)
        dirs[package["name"]] = "" if rel == "." else rel + "/"
    if any(path in WHOLE or path.startswith(WHOLE_DIRS) for path in changed):
        return sorted(dirs)
    by_dir = {}
    for name, directory in dirs.items():
        by_dir.setdefault(directory, name)
    users = {name: set() for name in dirs}
    for package in packages:
        for dep in package["dependencies"]:
            path = dep.get("path")
            if path is None:
                continue
            rel = os.path.relpath(path, root) + "/"
            target = by_dir.get(rel)
            if target is not None and target != package["name"]:
                users[target].add(package["name"])
    touched = set()
    for path in changed:
        # The deepest package directory holding the file: a package inside another's directory
        # owns its own files.
        owner = max(
            (name for name, directory in dirs.items() if directory and path.startswith(directory)),
            key=lambda name: len(dirs[name]),
            default=None,
        )
        if owner is not None:
            touched.add(owner)
    out, todo = set(touched), list(touched)
    while todo:
        for user in users[todo.pop()]:
            if user not in out:
                out.add(user)
                todo.append(user)
    return sorted(out)


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout


def changed_files(base):
    merge_base = git("merge-base", "HEAD", base).strip()
    files = set(git("diff", "--name-only", merge_base).split("\n"))
    files |= set(git("ls-files", "--others", "--exclude-standard").split("\n"))
    files.discard("")
    return sorted(files)


def self_test():
    root = "/w"

    def package(name, directory, deps):
        return {
            "id": name + "-id",
            "name": name,
            "manifest_path": f"{root}/{directory}/Cargo.toml",
            "dependencies": [
                {"name": d, "path": f"{root}/{p}" if p else None, "kind": k} for d, p, k in deps
            ],
        }

    metadata = {
        "workspace_members": ["hal-id", "host-id", "proof-id", "wire-id", "inner-id", "lone-id"],
        "packages": [
            package("hal", "engine/hal", [("libc", None, None)]),
            package("host", "engine/host", [("hal", "engine/hal", None)]),
            # Through a dev-dependency only: the case a hand-made list missed.
            package("proof", "testing/proof", [("host", "engine/host", "dev")]),
            package("wire", "engine/wire", []),
            # A package inside another's directory.
            package("inner", "engine/wire/inner", [("hal", "engine/hal", "build")]),
            package("lone", "lone", []),
            # Not a member: never named, and its dependencies make nothing reached.
            {
                "id": "outside-id",
                "name": "outside",
                "manifest_path": f"{root}/vendor/outside/Cargo.toml",
                "dependencies": [{"name": "hal", "path": f"{root}/engine/hal", "kind": None}],
            },
        ],
    }
    cases = [
        (["engine/hal/src/lib.rs"], ["hal", "host", "inner", "proof"]),
        (["engine/host/src/host.rs"], ["host", "proof"]),
        (["testing/proof/tests/a.rs"], ["proof"]),
        (["engine/wire/src/ring.rs"], ["wire"]),
        (["engine/wire/inner/src/lib.rs"], ["inner"]),
        (["docs/wire.md", "scripts/gate.sh"], []),
        (["engine/hal-other/x.rs"], []),
        (["Cargo.lock"], ["hal", "host", "inner", "lone", "proof", "wire"]),
        ([".cargo/config.toml"], ["hal", "host", "inner", "lone", "proof", "wire"]),
        (["lone/Cargo.toml", "engine/wire/README.md"], ["lone", "wire"]),
    ]
    failed = 0
    for changed, want in cases:
        got = reached(metadata, root, changed)
        if got != want:
            failed += 1
            print(f"prepush-crates: {changed}: got {got}, want {want}")
    if failed:
        print(f"prepush-crates: self-test FAILED ({failed} of {len(cases)})")
        return 1
    print(f"prepush-crates: self-test passed ({len(cases)} cases)")
    return 0


def main(argv):
    if argv[1:] == ["--self-test"]:
        return self_test()
    if len(argv) > 2:
        print(__doc__.strip())
        return 2
    base = argv[1] if len(argv) == 2 else "origin/next"
    root = git("rev-parse", "--show-toplevel").strip()
    os.chdir(root)
    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--no-deps", "--offline"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    )
    for name in reached(metadata, root, changed_files(base)):
        print(name)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
