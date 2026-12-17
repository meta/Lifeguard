#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

"""Sync the bundled stdlib stubs with pyrefly's typeshed, keeping Lifeguard's effects.

Lifeguard follows the typeshed pyrefly bundles (`fbcode/pyrefly/crates/
pyrefly_bundled/third_party/typeshed`, which adds docstrings to upstream).
`stubs/typeshed_metadata.json` records the typeshed commit the stubs were last
synced to. Each stub is three-way merged: the recorded commit is the base, the
new commit is theirs and the Lifeguard stub is ours, so Lifeguard's effect
annotations and additions carry over wherever typeshed left the lines alone.
Where the merge conflicts, the stub is rebuilt from the new typeshed text and
every effect body is moved to the definition with the same qualified name;
whatever cannot be placed is reported for a manual edit.

In an fbsource checkout, with no arguments, it syncs to the commit pyrefly bundles
now, reading both snapshots from source control:

    fbpython resources/scripts/sync_typeshed.py [--commit <typeshed sha>]

Elsewhere, pass both snapshots as directories (each pyrefly's `typeshed/stdlib`):

    resources/scripts/sync_typeshed.py --commit <sha> --base-dir <dir> --new-dir <dir>

Needs `git` on PATH for `git merge-file`, and `sl` for the fbsource mode.
"""

import argparse
import ast
import filecmp
import json
import re
import shutil
import subprocess
import sys
import tempfile
from collections import defaultdict
from pathlib import Path

Definition = ast.FunctionDef | ast.AsyncFunctionDef | ast.ClassDef
Branch = tuple[tuple[str, ...], ...]

LIFEGUARD_STUBS = Path("fbcode/safer_lazy_imports/lifeguard/resources/stubs")
PYREFLY = Path("fbcode/pyrefly/crates/pyrefly_bundled/third_party")
PYREFLY_METADATA = PYREFLY / "typeshed_metadata.json"
PYREFLY_STDLIB = PYREFLY / "typeshed" / "stdlib"


def sl(root: Path, *args: str) -> str:
    return subprocess.run(
        ["sl", *args], cwd=root, check=True, capture_output=True, text=True
    ).stdout


def pyrefly_commit(metadata: str) -> str:
    match = re.search(r"[0-9a-f]{40}", json.loads(metadata)["url"])
    assert match, "pyrefly's typeshed metadata names a commit"
    return match.group(0)


def pyrefly_snapshot(root: Path, commit: str, dest: Path) -> Path:
    """pyrefly's bundled typeshed stdlib at `commit`, from source control history."""
    if pyrefly_commit((root / PYREFLY_METADATA).read_text()) == commit:
        return root / PYREFLY_STDLIB
    for revision in sl(root, "log", "-T", "{node}\n", str(PYREFLY_METADATA)).split():
        if pyrefly_commit(sl(root, "cat", "-r", revision, str(PYREFLY_METADATA))) != commit:
            continue
        sl(root, "archive", "-r", revision, "-I", f"{PYREFLY_STDLIB}/**", str(dest))
        return dest / PYREFLY_STDLIB
    sys.exit(f"pyrefly never bundled typeshed {commit}")


def stub_files(root: Path) -> set[str]:
    return {str(p.relative_to(root)) for p in root.rglob("*.pyi")}


def is_doc(stmt: ast.stmt) -> bool:
    return (
        isinstance(stmt, ast.Expr)
        and isinstance(stmt.value, ast.Constant)
        and isinstance(stmt.value.value, str)
    )


def is_bare(stmt: ast.stmt) -> bool:
    return isinstance(stmt, ast.Pass) or (
        isinstance(stmt, ast.Expr)
        and isinstance(stmt.value, ast.Constant)
        and stmt.value.value is ...
    )


def definitions(tree: ast.Module) -> list[tuple[str, Branch, Definition]]:
    """Every def and class as (qualified name, enclosing `if` branches, node)."""
    found: list[tuple[str, Branch, Definition]] = []

    def walk(body: list[ast.stmt], path: list[str], branch: Branch) -> None:
        for node in body:
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                found.append((".".join(path + [node.name]), branch, node))
            elif isinstance(node, ast.ClassDef):
                found.append((".".join(path + [node.name]), branch, node))
                walk(node.body, path + [node.name], branch)
            elif isinstance(node, ast.If):
                test = ast.dump(node.test)
                walk(node.body, path, branch + (("if", test),))
                walk(node.orelse, path, branch + (("else", test),))

    walk(tree.body, [], ())
    return found


def last_line(node: ast.stmt) -> int:
    assert node.end_lineno is not None, "ast.parse sets end positions"
    return node.end_lineno


def end_col(node: ast.stmt) -> int:
    assert node.end_col_offset is not None, "ast.parse sets end positions"
    return node.end_col_offset


def source_of(lines: list[str], node: ast.stmt) -> list[str]:
    """The node's source lines, indented relative to the node's own column."""
    text = lines[node.lineno - 1 : last_line(node)]
    col = len(text[0].encode()[: node.col_offset].decode())
    end = len(lines[last_line(node) - 1].encode()[: end_col(node)].decode())
    text = text[:-1] + [text[-1][:end]]
    # A continuation line inside a bracket may sit left of the statement; keep its text.
    return [text[0][col:]] + [line[col:] if line[:col].isspace() else line.lstrip() for line in text[1:]]


def effects_of(node: Definition, lines: list[str]) -> list[list[str]]:
    """The effect statements in a def's body, or a class body that is one call."""
    body = [s for s in node.body if not is_doc(s)]
    if isinstance(node, ast.ClassDef):
        single_call = (
            len(body) == 1
            and isinstance(body[0], ast.Expr)
            and isinstance(body[0].value, ast.Call)
        )
        return [source_of(lines, body[0])] if single_call else []
    return [source_of(lines, s) for s in body if not is_bare(s)]


def transfer_effects(ours: str, theirs: str) -> tuple[str, list[str]]:
    """`theirs` with every effect body of `ours` moved to the same qualified name."""
    our_lines, their_lines = ours.split("\n"), theirs.split("\n")
    our_defs = definitions(ast.parse(ours))
    their_defs = definitions(ast.parse(theirs))
    by_name = defaultdict(list)
    for index, (name, _, _) in enumerate(their_defs):
        by_name[name].append(index)
    our_by_name = defaultdict(list)
    for index, (name, _, node) in enumerate(our_defs):
        our_by_name[(name, type(node))].append(index)

    placed: dict[int, list[list[str]]] = defaultdict(list)
    lost = []
    for index, (name, branch, node) in enumerate(our_defs):
        effects = effects_of(node, our_lines)
        if not effects:
            continue
        candidates = [
            i for i in by_name.get(name, []) if type(their_defs[i][2]) is type(node)
        ]
        if not candidates:
            lost.append(name)
            continue
        our_same = our_by_name[(name, type(node))]
        # Overloads under the same `if` branch pair up in order; otherwise in file order.
        our_branch = [i for i in our_same if our_defs[i][1] == branch]
        same_branch = [i for i in candidates if their_defs[i][1] == branch]
        if len(same_branch) == len(our_branch):
            targets = [same_branch[our_branch.index(index)]]
        elif same_branch:
            targets = same_branch[:1]
        elif len(candidates) == len(our_same):
            targets = [candidates[our_same.index(index)]]
        else:
            # The `if` structure changed: annotate the first overload in each branch.
            first_per_branch: dict[Branch, int] = {}
            for i in candidates:
                first_per_branch.setdefault(their_defs[i][1], i)
            targets = list(first_per_branch.values())
        for target in targets:
            for effect in effects:
                if effect not in placed[target]:
                    placed[target].append(effect)

    edits = []
    for target, effects in placed.items():
        name, _, node = their_defs[target]
        indent = " " * (node.col_offset + 4)
        body = [s for s in node.body if not is_doc(s)]
        if not body:
            # Only a docstring: the effects go after it, unless it shares the `def` line.
            doc = node.body[0]
            if doc.lineno == node.lineno:
                lost.append(name)
                continue
            lines = [indent + line for effect in effects for line in effect]
            edits.append((last_line(doc), last_line(doc) - 1, lines))
            continue
        if not all(is_bare(s) for s in body):
            # Typeshed gave it a real body (a class with members): nowhere to put a body effect.
            lost.append(name)
            continue
        first, last = body[0], body[-1]
        head = their_lines[first.lineno - 1]
        col = len(head.encode()[: first.col_offset].decode())
        prefix = head[:col]
        tail = their_lines[last_line(last) - 1]
        end = len(tail.encode()[: end_col(last)].decode())
        suffix = tail[end:]
        inline = prefix.strip() != ""
        if inline and len(effects) == 1 and len(effects[0]) == 1:
            replacement = [prefix + effects[0][0] + suffix]
        else:
            # A trailing comment (`# type: ignore[...]`) stays on the `def` line.
            replacement = [prefix.rstrip() + suffix] if inline else []
            for effect in effects:
                replacement.append(indent + effect[0])
                replacement.extend(indent + line if line.strip() else line for line in effect[1:])
        edits.append((first.lineno - 1, last_line(last) - 1, replacement))
    for start, stop, replacement in sorted(edits, reverse=True):
        their_lines[start : stop + 1] = replacement
    result = "\n".join(their_lines)
    ast.parse(result)
    return result, lost


def merge_file(ours: Path, base: Path, theirs: Path) -> tuple[str, bool]:
    result = subprocess.run(
        ["git", "merge-file", "-p", str(ours), str(base), str(theirs)],
        capture_output=True,
        text=True,
    )
    return result.stdout, result.returncode == 0


def sync(stdlib: Path, base_dir: Path, new_dir: Path) -> dict[str, list[str]]:
    report = defaultdict(list)
    for rel in sorted(stub_files(base_dir) | stub_files(new_dir) | stub_files(stdlib)):
        ours, base, theirs = stdlib / rel, base_dir / rel, new_dir / rel
        if not base.exists() and not theirs.exists():
            continue  # Lifeguard's own stub.
        if not ours.exists():
            if theirs.exists() and not base.exists():
                ours.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy(theirs, ours)
                report["added"].append(rel)
            continue
        if not theirs.exists():
            if filecmp.cmp(ours, base, shallow=False):
                ours.unlink()
                report["removed"].append(rel)
            else:
                report["removed upstream, kept for its Lifeguard edits"].append(rel)
            continue
        if not base.exists():
            report["added upstream over a Lifeguard stub, kept: reconcile by hand"].append(rel)
            continue
        if filecmp.cmp(base, theirs, shallow=False):
            continue
        if filecmp.cmp(ours, base, shallow=False):
            shutil.copy(theirs, ours)
            continue
        merged, clean = merge_file(ours, base, theirs)
        if clean:
            ours.write_text(merged)
            continue
        rebuilt, lost = transfer_effects(ours.read_text(), theirs.read_text())
        ours.write_text(rebuilt)
        report["rebuilt from typeshed: check its Lifeguard-only edits"].append(rel)
        if lost:
            report["effects with no matching definition"].extend(f"{rel}: {n}" for n in lost)
    return report


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--commit", help="typeshed commit to sync to (default: pyrefly's)")
    parser.add_argument("--base-dir", type=Path, help="typeshed stdlib at the recorded commit")
    parser.add_argument("--new-dir", type=Path, help="typeshed stdlib at --commit")
    args = parser.parse_args()

    local = args.base_dir is not None or args.new_dir is not None
    if local and not (args.base_dir and args.new_dir and args.commit):
        parser.error("--base-dir and --new-dir go together, with --commit")
    root = None if local else Path(sl(Path.cwd(), "root").strip())
    stubs = Path(__file__).resolve().parent.parent / "stubs"
    if not stubs.is_dir():
        assert root, "outside fbsource the script runs from its own checkout"
        stubs = root / LIFEGUARD_STUBS
    metadata_path = stubs / "typeshed_metadata.json"
    metadata = json.loads(metadata_path.read_text())
    commit = args.commit
    if commit is not None and not re.fullmatch(r"[0-9a-f]{40}", commit):
        parser.error("--commit takes a full 40-character typeshed commit hash")
    if commit is None:
        assert root, "local mode requires --commit"
        commit = pyrefly_commit((root / PYREFLY_METADATA).read_text())
    if commit == metadata["commit"]:
        print(f"Already synced to typeshed {commit}.")
        return

    with tempfile.TemporaryDirectory() as tmp:
        if root:
            base_dir = pyrefly_snapshot(root, metadata["commit"], Path(tmp, "base"))
            new_dir = pyrefly_snapshot(root, commit, Path(tmp, "new"))
        else:
            base_dir, new_dir = args.base_dir, args.new_dir
        report = sync(stubs / "stdlib", base_dir, new_dir)
    metadata["commit"] = commit
    metadata_path.write_text(json.dumps(metadata, indent=2) + "\n")
    print(f"Synced to typeshed {commit}.")

    for kind, entries in report.items():
        print(f"{kind} ({len(entries)}):")
        for entry in entries:
            print(f"  {entry}")
    if report.get("effects with no matching definition"):
        sys.exit(1)


if __name__ == "__main__":
    main()
