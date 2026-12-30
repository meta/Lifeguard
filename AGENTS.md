# AGENTS.md

Lifeguard is a performance-driven Rust implementation of the Safer Lazy Imports analyzer
for Python: it decides which modules can be lazily imported without triggering import-time
side effects.

## Build and Test Commands

`./test.py` runs format, lint, test and build. Skip a step with `--no-fmt` /
`--no-lint` / `--no-test` / `--no-build`; under Sandcastle the last two are skipped
because CI schedules each directly. Its cargo mode is for open-source checkouts and
never runs here — just don't break it when editing the script.

One test file, optionally one test: `buck2 test //safer_lazy_imports/lifeguard/tests:<file> -- <test_name>`
(each `tests/<file>.rs` is its own target).

Always add `@fbcode//mode/opt`; dev mode is ~10x slower over large targets.

```bash
buck2 run @fbcode//mode/opt //safer_lazy_imports/lifeguard:lifeguard -- --target <target>
```

The four standard targets, smallest to largest, are the ServiceLab CI benchmark set;
`optimize-lifeguard` covers benchmarking against them:

```
//eden/fs/cli:edenfsctl
//aps_models/ads/gmp:launcher_with_publish
//admarket/baseline_management_service/tests:test_convert_helpers
fbcode//confucius/server/ads_rea:ads_rea_server
```

To drive the analyzer directly, build the source DB first and pass it positionally.
Prepend `RUST_LOG=trace RUST_BACKTRACE=1` for logs and backtraces.

```bash
buck2 bxl fbcode//buck2/prelude/python/sourcedb/classic.bxl:build -- --target <target>
buck2 run @fbcode//mode/opt //safer_lazy_imports/lifeguard/src:analyzer -- <db> <out>
```

### Subcommands

`analyze` is the default (`src/main.rs`), so the positional form above needs no
subcommand. Each subcommand below has a module under `src/commands/`.

| Subcommand | Purpose |
|------------|---------|
| `analyze` | Whole-program analysis of a source DB (default) |
| `analyze-library` | Map: one library → `.bin` cache |
| `analyze-binary` | Reduce: merge caches → final output |
| `compare-paths` | Whole-program vs incremental parity (CI gate) |
| `check-cache-coverage` | Deployed per-library caches cover the whole source DB (CI gate) |
| `show-effects` | Dump the effects of one `.py`/`.pyi` |
| `msgpack-to-json` | Convert a `--output-format msgpack` analysis to JSON |
| `run-tree` | Analyze a directory tree, no Buck |
| `gen-source-db` | Generate a source DB from a directory tree |

### Skills

`debug-lifeguard` for a module that breaks under lazy imports though marked safe;
`conformance-lifeguard` to raise a target's conformance; `optimize-lifeguard` to
benchmark; `test-incremental-lifeguard` for map/reduce runs and parity.

## Diff Standards

### Scope

- One diff, one piece of functionality. Cap diff size at hundreds of lines, not
  thousands.
- Split refactors from behaviour changes.
- Update the markdown files in lockstep with any large change.

### Test first

Test driven development: write the failing test, watch it fail, then fix it. A test
already green before your change proves nothing.

### Comments

- Two lines at most, for a non-obvious invariant or external constraint; nothing that
  restates the signature or the test name.
- Never comment about the change itself ("previously we…"); that goes in the summary.

### Before committing

1. `arc lint -a`, then `arc lint -a -e extra`: `-e extra` adds RUSTFIX and
   RUSTUNUSEDDEPS but replaces the default linters rather than adding to them
2. `./test.py` if you touched `src/`, `tests/`, `resources/`, or `Cargo.toml`; skip for
   docs-only changes
3. Agents: `/code-review --fix`, then `/simplify`

### Prove the verdicts didn't move

Required for any refactor or perf change. Both report per-module disagreement against one
source DB; a non-zero count is a behaviour change to justify or fix.

| Check | Command |
|-------|---------|
| No module flipped safe/unsafe vs parent | `buck2 run //safer_lazy_imports/lifeguard/scripts:check_diff -- --target medium` |
| Whole-program and incremental still agree | `./scripts/check_path_parity.sh <target>` |

Report the counts and whether they moved. A pre-existing failure needs the parent's
number next to it, not the divergent module list. When parity fails, `--explain <module>`
shows that module's verdict on each path.

### Back performance claims

Complexity for *measured* performance is fine: back it up with numbers in the test plan.
Methodology lives in `optimize-lifeguard`: opt build, both sides, one host, median and
range of 6+ runs, instructions retired rather than wall time. Removing real work is worth
landing even when the benchmark doesn't move — just don't claim a number. Report a small
before/after table or one line per metric, say plainly when a win is inside host
variance, and never paste run-by-run numbers.

### Summary and test plan

Bullets, never prose. When unsure whether a line earns its place, cut it.

- **Summary: 15 lines max.** `## Problem` / `## Change`, plus `## Notes` only for a
  genuine surprise. One to three bullets per section, one line each.
- Say what broke and what you did — not how you found it, what you ruled out, or what
  you rejected.
- **Test plan: 10 lines max** plus at most one small table (~4x4, before/after). One line
  per check: the command, then the verdict. A single pair is a sentence, not a table:
  `instructions +0.09% (spread 0.7%) — inside variance`.
- Paste output only where the number *is* the result (a benchmark median, a divergence
  count), never a passing run's log. Measurements belong in the test plan, not the
  summary.
- Lifeguard is open source (github.com/facebook/Lifeguard, PyPI), so Buck targets,
  internal numbers and T/D numbers go under `Internal:`, between the summary body and
  `Test Plan:`.
- Title `[lifeguard] Imperative summary`, optional tag `[perf]` / `[cleanup]` /
  `[conformance]`.

### Submitting

Draft only (`jf submit -n`), reviewers `#lifeguard` — never put a diff up for review
yourself.

### Reviewing

Check the warnings on every Lifeguard diff you review, not only the failures: most of these
signals never block landing. For a stack, check each diff.

```bash
meta phabricator.diff batch-get --number=D<number> \
    --include=comments,signals,ci-status --signals-status=actionable --output=json
```

- `comments` holds reviewers' comments plus AI review, lint and ServiceLab findings.
- Reproduce an AI finding before acting on it; some are wrong. Fix it, or say why not.
- `lifeguard-path-parity` is only a warning when its base fails too, which can hide a
  regression. Compare the divergent modules with the base's using `compare-paths`.
- For a ServiceLab regression, read the experiment's results and find the diff that costs it.
- Report every warning you leave open, with the reason.

## Architecture

`docs/architecture.md` has the full pipeline, module inventory and rationale.

`runner::process_source_map()` drives the pipeline. ASTs are parsed on demand, never all
held at once.

### Where to make a change

| To change | Touch |
|-----------|-------|
| Detection of a new side effect | `source_analyzer.rs`, plus a kind in `effects.rs` / `errors.rs` |
| A library function's effects | a `.pyi` under `resources/stubs/` |
| A verified pure wrapper → safe | `SAFE_FUNCTIONS_ARRAY` in `manual_override.rs` |
| Cross-module propagation | `project/implicit_imports.rs`, `project/call_graph.rs`, `project/calls.rs`, `project/safety.rs` |
| Project construction/facts | `project/builder.rs`, `project/info.rs` |
| Callable/MRO dispatch | `project/dispatch.rs` |
| Parameter mutation queries | `project/mutations.rs` |
| Verdict storage/finalization | `project/state.rs`, `project/analysis.rs` |
| Shared types/facade | `project/types.rs`, `project.rs` |
| Cross-library resolution (reduce) | `resolution.rs` |
| Inherited-method verdicts | `mro.rs` (C3, matches CPython) |
| Cycle detection | `graph.rs`, `csr_graph.rs` (Tarjan SCC) |
| Scope and name resolution during traversal | `cursor.rs`, `bindings.rs` |
| Cache format | `cache.rs`, `cache_wire.rs` |
| Cache phases (artifact, merge, reduce) | `cache/` |

### Incremental (map/reduce) mode

`analyze` handles a whole transitive source DB in one action. Production gets the same
verdicts incrementally, so editing one library doesn't re-analyze everything:

- **Map** — `analyze-library` analyzes one library into a Buck-cacheable `.bin`
  (`cache.rs`, `cache_wire.rs`). Category `py_lazy_import_library_analysis`.
- **Reduce** — `analyze-binary` merges the caches into the final JSON. Category
  `py_lazy_import_binary_analysis`.

Both paths must agree; `compare-paths` fails when they diverge beyond
`--max-divergent-modules`. Workflow: `test-incremental-lifeguard`.

### Safety Heuristics

Non-obvious calls the analyzer makes deliberately:

- **Indexing imported objects**: SAFE (most don't override `__getitem__` unsafely)
- **Recursive calls**: UNSAFE (cannot determine termination)
- **Unresolved calls**: SAFE (most are builtins)
- **Class attribute shadowing an inherited property**: UNSAFE — `obj.value` still checks the
  base's getter when a subclass assigns `value = 1`, a rare false unsafe. Detecting it would
  put every class's assigned names in each library cache, which costs a lot of cache size; a
  method of the same name does shadow, since the reduce sees it through function verdicts
- **`exec()`**: module UNSAFE and added to `load_imports_eagerly` (differs from the
  original analyzer), also when reached through an alias, `builtins.exec` or
  `getattr(builtins, "exec")`
- **Warning filters**: `warnings.filterwarnings` / `simplefilter` with action `"error"`
  (or a non-literal action) is a prohibited call, so the installing module loads
  eagerly; other actions only change what is reported and stay SAFE
- **Logger filters**: `logging.Logger.addFilter` / `removeFilter` is UNSAFE, so the
  installing module loads eagerly; filters on a locally built `Handler` stay SAFE
- **`sys.modules` access**: module added to `load_imports_eagerly` — subscript
  (`sys.modules["x"]`) and method (`sys.modules.setdefault(...)`) access alike depend on
  import ordering that lazy imports disrupts, whether spelled `sys.modules` or through
  `from sys import modules`, `getattr(sys, "modules")` (indexed or with a method called),
  `vars(sys)["modules"]`, `sys.__dict__["modules"]` or `importlib.import_module("sys").modules`
- **`__subclasses__()` call**: module added to `load_imports_eagerly` — matched on the
  attribute name without resolving the receiver, which is usually a parameter. When it
  resolves to a class, a module-scope subclass is UNSAFE (`SubclassRegistration`) unless
  every walker is or imports the subclass's module
- **`builtins.__import__` store**: module added to `load_imports_eagerly` — deferred
  imports resolve through it, so replacing or deleting it re-enters the module. Matched
  through an import binding or a name assigned one (`b = builtins`)
- **Names only in the stub**: module added to `load_imports_eagerly` when the `.pyi` the
  source DB ships beside its `.py` declares public names, none of which the `.py`
  binds — the `.py` is a loader its imports fill. The stub is read for names only; the
  module stays lazy-eligible
- **Import read inside a patch window**: a module-level import first read inside a block
  that replaces process-wide state (`patch`/`patch.object`/`patch.dict` of `sys.argv`,
  `sys.stdout`, `sys.stderr`, `sys.stdin`, `sys.path`, `sys.meta_path`, `sys.path_hooks` or
  `os.environ`, or `redirect_stdout`/`redirect_stderr`, as a `with` or a decorator) becomes
  an implicit import of the reader. The imported module guards itself, so it loads at its
  first import in the binary, before the window opens
- **`os.chroot()` call**: module added to `load_imports_eagerly`, and when any module in
  the program calls it, `lazy_eligible` is emptied so nothing defers — the program's files
  are outside the new root, and which imports run after the call is unknowable

### Output Structure

`LifeGuardOutput` has three components:

1. **`lazy_eligible`** (dict): safe module → the failing dependencies it must load
   eagerly. The primary mechanism.
2. **`load_imports_eagerly`** (set): modules where ALL imports load eagerly, disabling
   lazy behaviour entirely. Only the seven `ErrorKind::requires_eager_loading_imports`
   cases, where the module's own imports must already have run: `CustomFinalizer`
   (custom `__del__`, defined or installed on a class, unpredictable timing), `ExecCall` (negates static analysis),
   `SysModulesAccess` (depends on other imports already being in `sys.modules`),
   `SubclassesAccess` (a class only joins `__subclasses__()` once its module has run),
   `BuiltinsImportOverride` (the replacement re-enters itself), `NamesOnlyInStub` (the
   module's imports are what fill it), `ChrootCall` (imports cannot load after the call;
   it also empties `lazy_eligible` for the whole program).
3. **`lazy_ineligible`** (set): analyzed modules that are not `lazy_eligible` keys, so a
   loader can tell an ineligible submodule in `from X import Y` from an attribute of `X`.

**Key distinction**: to mark a module unsafe it belongs in the `lazy_eligible` *values*,
NOT in `load_imports_eagerly`. Reaching for the latter for general unsafety is the most
common mistake here.

**Submodules a package shadows** (its `__init__` re-exports or defines a same-named binding,
e.g. `from .driver import driver`) never enter `lazy_eligible`: deferring one would bind the lazy
submodule over the package attribute.

**Import cycles** are detected — every member is added to every other member's
`lazy_eligible` set.

## Testing Strategy

Tests live in `tests/`; the harness is `src/test_lib.rs`. Most are a `#[test]` holding
inline Python, with expectations as `# E: <error-kind>` comments (kebab-case) on the line
that should produce them. The assertion is two-way: an expected error that isn't raised
fails, and so does a raised error that wasn't expected.

`CONTRIBUTING.md` has the full helper table: `check` (single module), `check_all` (across
modules), `check_effects` (effects not verdicts), `run_lifeguard_analysis` (output).
