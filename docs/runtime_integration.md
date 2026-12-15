# Enabling lazy imports at runtime

Run Lifeguard against your program, then pass its output (JSON, or MessagePack with
`--output-format msgpack`) to
`lifeguard.initialize()` before application imports and before
starting threads. Regenerate the analysis whenever the source or dependencies
change.

Install a release of `lifeguard-lazy-imports` that includes runtime integration.
It provides both `lifeguard` and `lifeguard_lazy_imports`, with the same `initialize()` API;
`python -m` runs the analyzer through either name. The unrelated PyPI project
named `lifeguard` is not this distribution and can collide with the short import
name if both are installed.

```python
import lifeguard


def main():
    lifeguard.initialize("lazy-import-analysis.json")
    from myapp.cli import run

    run()


if __name__ == "__main__":
    main()
```

The import inside `main()` runs eagerly. Python 3.15 can defer the subsequent
module-level imports inside `myapp.cli`, subject to the installed filter.

## Requirements and failure behavior

Runtime integration is experimental and requires Python 3.15's PEP 810 APIs.
The standalone analyzer still supports Python 3.12 and newer.

`initialize(path, mode="all")` returns `True` when the filter and requested mode
are installed. `mode="normal"` respects explicit lazy syntax and
`__lazy_modules__` opt-ins without globally deferring ordinary imports. A
successful call replaces any previous filter in that interpreter.

Unsupported Python, an unreadable or malformed analysis, and invalid modes return
`False` and report the reason to stderr on a best-effort basis. Input failures
leave configuration untouched. Installation failures restore the previous mode,
and the previous filter only once the mode is back; otherwise Lifeguard's filter
stays installed so the changed mode never defers imports unchecked. Failures to
restore are also reported. `False` does not mean
that a configuration installed by someone else has been disabled.

`LIFEGUARD_DISABLE_LAZY_IMPORTS=1` makes initialization a silent no-op. It does not
undo a prior successful initialization.

## Filter rules

The interpreter keeps one callback until it is replaced. All threads in that
interpreter share it. A callback error selects eager loading and reports at most
one failure per installation, rather than once per import.

| Condition | Result |
|---|---|
| Anonymous importer or importer in `LOAD_IMPORTS_EAGERLY` | Eager |
| Wildcard import, or `X.name` in `from X import name` is a submodule that is not eligible | Eager |
| `import X` and `X` is not eligible | Eager |
| An uninitialized package named or traversed by the import is not eligible | Eager |
| Immediate parent of dotted `X` is in `LOAD_IMPORTS_EAGERLY` | Eager |
| Otherwise | Lazy |

The analysis must contain both `LAZY_ELIGIBLE` and `LOAD_IMPORTS_EAGERLY`,
including an empty list if there are no importer exclusions. Eligibility requires
a key in `LAZY_ELIGIBLE` whose listed dependencies are all
present in `sys.modules`, non-`None`, and finished initializing. Dependencies are
rechecked on every lookup; removal or replacement does not leave a cached safe
verdict behind. Unknown modules stay eager.

`from X import name` treats `X.name` as an attribute of `X`, needing no verdict of its
own, when `X` is analyzed and `X.name` is not: an analyzed package's submodules were
analyzed with it. Analyzed modules are the keys of `LAZY_ELIGIBLE` plus the list in
`LAZY_INELIGIBLE`. Analyses without `LAZY_INELIGIBLE` cannot tell attributes from
submodules, so every name is checked as a submodule and attribute imports stay eager.
A submodule with neither Python source nor a stub in the analysis, such as an
untyped extension module, is not analyzed and is treated as an attribute.

Configure at startup. Lifeguard serializes its own installations, but the two
interpreter settings are not an atomic operation relative to other imports or
direct calls to the `sys` configuration APIs.

## Inspecting the result

Use `sys.lazy_modules` as a debugging aid, not an exact inventory: it can also
contain attribute names and previously resolved entries. Check `sys.modules`
and whether module code has executed before drawing conclusions.

If a module loads eagerly, check its eligibility, dependency readiness, importer
exclusions, and import shape. The analyzer's `--verbose-output` explains why a
module was excluded; see [load_imports_eagerly.md](load_imports_eagerly.md) for
importer exclusions.
