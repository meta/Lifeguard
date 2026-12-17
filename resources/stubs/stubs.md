# Stub files for lifeguard

Lifeguard stub files are `.pyi` files with additional effect annotations in
function and method bodies. Since typecheckers read function signatures and
ignore the bodies, this lets us potentially have a common set of stubs for both
types and effects.

Note that lifeguard only uses the pyi files for effects, keyed by the function
name. Type signatures are ignored, and overloads are merged into a single
function definition. In particular, we do not use the annotated return type,
which might lead to unexpected "unknown method call" errors.

Stubs are read at the analyzed Python version (`--python-version`): definitions
under `if sys.version_info >= (3, 15):` exist only when analyzing 3.15 or later.

## Syncing with typeshed

The `stdlib` stubs follow the typeshed pyrefly bundles
(`crates/pyrefly_bundled/third_party/typeshed` in pyrefly), and
`typeshed_metadata.json` records the commit they were last synced to. After
pyrefly updates its copy, run `resources/scripts/sync_typeshed.py`; in an
open-source checkout it reads the `pyrefly` submodule, which needs full history
(`git -C pyrefly fetch --unshallow`). It three-way merges each stub against the
recorded commit, so effect annotations and Lifeguard-only definitions survive
wherever typeshed left those lines alone. It lists the files it had to rebuild
from the new typeshed text, whose Lifeguard-only definitions need checking by
hand, and any effect left without a matching definition. New typeshed
definitions arrive with bare `...` bodies, which count as unknown, so annotate
the ones that matter.

## Third party code

In addition to the builtins and stdlib, we have stubs for a few projects under
`resources/stubs/shared/`. These stub files override the corresponding source
files (see `source_priority` in `source_map.rs` for details), and let us provide
effects directly in cases where the python code is hard to analyse.

## A note on overloads

Since we merge effects from all overloads anyway, we only add the effect
annotations to the first overload the analyzer sees, leaving all the other
overloads as `def f(): ...`. That is not always the first in source order:
`sys.platform` and `sys.version_info` branches are pruned before bodies are read,
so an annotation inside a dead branch is dead too (`shutil.which` is the trap, its
source-first overload is win32-only). This helps keep the stub files more readable,
and makes diffing them against the original typeshed files easier. There is a
helper script, `resources/scripts/normalize_stubs.py`, which will rewrite the stubs
to do this overload merging if needed. It does not recurse into `if` blocks, so a
set under a version or platform guard has to be merged by hand.

An all-bare set is not "no effects". Like a lone `...` it means unknown, so the
whole set is unsafe; purity has to be said out loud with `no_effects()`.

Use `no_effects()` only for a function with no other declared effects; the stub
analyzer rejects combining it with other effect kinds, even across overloads.

## Submodules a package binds

A package that binds one of its own submodules at runtime (`collections` sets
`abc = _collections_abc` from 3.13) needs the binding in its stub, or reading
`pkg.sub` is reported as an implicit import. Write it as an import
(`import _collections_abc as abc`): definitions in a stub do not count as package
bindings, re-exports do. Guard it on the versions that have it.
