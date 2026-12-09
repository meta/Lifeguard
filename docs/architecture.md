# Architecture

### Analysis Pipeline

The pipeline is orchestrated through `runner::process_source_map()` (shared by `commands/analyze.rs` and `commands/run_tree.rs`):

1. **Load sources** - Parse the source DB JSON, load stubs, build `Sources` (`source_map.rs`)
2. **Build import graph + exports** - Extract import relationships and module exports in a single pass (`ImportGraph::make_with_exports`)
3. **Analyze modules** - Parallel per-module analysis to detect side effects (`project::run_analysis`)
4. **Generate output** - Compute import chains and safety verdicts (`LifeGuardAnalysis::from_whole_program`)

AST parsing is on-demand — modules are parsed as needed during import graph construction and analysis, avoiding holding all ASTs in memory at once.

### Thread pool

Build machines run many analyzer actions at once, so `analyze` and `analyze-library` size the global rayon pool from the workload instead of taking one thread per core. Both size it right after the source DB is read, before any parallel work:

- `analyze`: one thread per 512 modules, between 8 and 64, never more than the host has.
- `analyze-library`: one thread per 64 modules (own sources plus ~200 reached stubs), never more than the host has.

Setting `RAYON_NUM_THREADS` skips the sizing, so benchmarks can sweep pool widths.

### How It Fits Together

- `source_map.rs` loads the source DB and provides the `ModuleProvider` trait for on-demand parsing. Entries with a dot in a path component (`a.b/c.py`) are skipped, since no import reaches them, and equal-priority ties resolve by path
- `imports.rs` builds the `ImportGraph` and collects `Exports` in a single pass over all modules
- `project.rs` exposes the whole-project analysis API; `project/analysis.rs` dispatches parallel per-module analysis and finalizes safety, `project/builder.rs` constructs immutable `ProjectInfo` facts, and the other `project/` submodules compute imports and safety verdicts
- `output/policy.rs` walks the import graph to build the final `LifeGuardOutput` (lazy_eligible dict, lazy_ineligible set, load_imports_eagerly set)

### Project dependency layers

Arrows mean “depends on”; imports and cross-module `ProjectInfo` helper calls both count.
The facade only declares modules and re-exports the public API.

```text
analysis → builder, call_graph, safety, dispatch, mutations, implicit_imports, info, state, types
builder → mutations, info, types
call_graph → calls, dispatch, info, state
safety → calls, mutations, info, state, types
calls → mutations, dispatch, info, state
mutations → dispatch, info, types
dispatch → info
info → types
state → types
implicit_imports → types
types → leaf model types
```

Existing leaf utilities (`class`, `effects`, `module_safety`, `names`, `mro`, etc.) are
omitted. `ProjectInfo::new` is implemented in `builder`, while its data type lives in
`info`. Call-graph fixtures use analysis and builder setup; production scheduling does
not depend on construction.

`dispatch` keeps syntactic constructor/argument candidates separate from resolved
callable/MRO lookup. Constructor verdicts use the resolved side: each `__new__`,
`__init__` and `__post_init__` is looked up through the MRO, so a subclass runs the one it
inherits; within one library only, since the map phase cannot see a base in another.
`analysis::finalize_safety_map` consumes the store's tuple and moves
callable verdicts into module-local maps only for incremental output, resolving cached
mutated parameters there. Whole-program resolution precedes eager diagnostics and does
not embed these callable maps in output. The `function_safety` map remains shared with
scheduling, evaluation, and whole-program resolution; module records are private.

### Incremental (map/reduce) Analysis

The pipeline above analyzes a program's whole transitive source DB in one pass. The same
verdicts can also be produced incrementally, so that editing one library does not force a
re-analysis of everything:

- **Map** — `analyze-library` analyzes a single library against its own sources and writes a binary cache file.
- **Reduce** — `analyze-binary` merges the per-library caches, resolves cross-library
  function safety, and emits the same final output.

The map phase cannot see other libraries, so a call it could not resolve is recorded as a
candidate rather than a verdict; the reduce phase resolves those against the merged program
(`ErrorKind::could_be_caused_by_missing_import` marks the kinds that can be false positives
without dependencies). Two calls that whole-program would treat as running no body are
deferred the same way: a `super()` call no visible ancestor answers, recorded once per base
outside the library, and a call through a re-export whose source the library does not
define. Both paths follow a module-scope alias bound once (`frozen = define`, or a
`functools.partial` of it binding only literal keywords) to what it names, as they follow
an import; the cache carries these edges beside the re-exports. Because the two paths can
drift, `compare-paths`
(`commands/compare_paths.rs`) runs both against one source DB in a single process and fails
when they disagree on more modules than `--max-divergent-modules` allows.

#### `__main__` guards, and where the two paths do not yet meet

An `if __name__ == "__main__"` body runs in exactly one module of a binary. The map cannot
know which, since the same library serves many binaries, so it analyzes the body and records
its source range; `ReduceWorkspace::resolve` drops what those ranges produced for every module
that is not `--main-module`. The whole-program path reaches the same place differently, by
pruning the branch out of the AST in `AnalysisConfig::lg_pruned_if_branches`.

Those two readings agree only on facts that carry a `TextRange`: errors, eager-loading
overrides, and mutation/property candidates. AST pruning also removes things the reduce has no
range to filter on — import edges (`imports.rs`), implicit and side-effect imports, and the
bindings in `pyrefly/definitions.rs`. A guarded `import` of a failing module in a non-entry
module therefore survives on the incremental path and not on the whole-program one. The
direction is fail-safe (the incremental path keeps more, so its verdicts are the conservative
ones), but it is a real divergence, and on large targets it is the dominant one: with
`--main-module` set, `launcher_with_publish` goes from 569 divergent modules to 4937. Closing
it means carrying guard-derived edges in the cache for the reduce to drop.

### Key Modules

**Analysis core**:
- `source_analyzer.rs` - Main analysis engine for `.py` files, side-effect detection
- `source_analyzer/patch_window.rs` - Module-level imports first read inside a patch window (`mock.patch("sys.stdout")`, `redirect_stdout`), recorded as implicit imports
- `stub_analyzer.rs` - Analyzer for `.pyi` stub files, parses effect annotations
- `analyzer.rs` - Dispatches a module to the source or stub analyzer (`AnalyzedModule`)
- `project.rs` - Declares the project submodules and re-exports the analysis API
- `project/analysis.rs` - Parallel per-module analysis, project-wide safety orchestration, and consuming verdict projection (`run_analysis`, `collect_errors_from_project`, `finalize_safety_map`)
- `project/types.rs` - Shared map aliases, execution mode, and analysis output; re-exported unchanged through `project.rs`
- `project/implicit_imports.rs` - Implicit-import computation and side-effect import detection
- `project/info.rs` - Immutable project facts and enclosing-module name lookup
- `project/builder.rs` - Effect/class/function merging, re-export collection, nested-function indexing, and derived mutation computation (`ProjectInfo::new`)
- `project/dispatch.rs` - Syntactic constructor candidates, receiver offsets, callable/MRO dispatch, constructor recording, and call-graph target lookup
- `project/call_graph.rs` - Call graph construction, cycle marking, and dependency-ordered verdict precomputation through the evaluator
- `project/calls.rs` - Call-site safety checks, mutation diagnostics (`check_call_params`), and recursive effect traversal
- `project/mutations.rs` - Immutable mutation queries, parameter-mutation fixpoints, and deferred cross-library candidates; no evaluator or verdict storage dependency
- `project/safety.rs` - Eager-scope diagnostics and whole-program resolution
- `project/state.rs` - Concurrent records and updates; `into_parts` returns owned module/callable maps without fact lookup or final projection
- `module_info.rs` - Combined DefinitionTable + ClassTable construction (single AST pass optimization)
- `mro.rs` - C3 linearization, so an inherited method resolves to the same definition CPython would pick; bases and metaclasses named through a re-export (`class L(pkg.Base)`) are first renamed to the class they re-export, in `project/builder.rs` and in the reduce

**Pipeline orchestration**:
- `runner.rs` - Shared pipeline orchestration used by the analysis subcommands

**AST traversal helpers**:
- `cursor.rs` - Tracks current scope during AST traversal (module → class → function)
- `exceptions.rs` - `try`/`except` handler matching (`TryHandler`) and the enclosing-block stack (`BlockStack`)
- `bindings.rs` - Name resolution across scopes (`BindingsTable`)
- `imports.rs` - Import graph construction and resolution

**Effect tracking**:
- `effects.rs` - Effect types and EffectTable
- `module_effects.rs` - Per-module effect accumulation (`ModuleEffects`)

**Error and formatting**:
- `errors.rs` - Safety error types. These represent incompatibilities with Lazy Imports
- `module_safety.rs` - Per-module safety results (errors, force_imports_eager_overrides, implicit_imports, per-function safety, mutation candidates)
- `format.rs` - Error and expression rendering

**Supporting infrastructure**:
- `source_map.rs` - Buck source DB loading, parallel AST parsing with rayon
- `class.rs` - Class metadata extraction
- `exports.rs` - Module export detection
- `stubs.rs` - Bundled stub file support
- `output.rs` - `LifeGuardOutput` JSON shape and serialization, declares the `output/` submodules
- `output/policy.rs` - `LifeGuardAnalysis` construction: classification plus the lazy-eligibility policy
- `output/diagnostics.rs` - Pass/fail summary report and the verbose per-module writer

**Incremental analysis**:
- `cache.rs` - Declares the cache submodules and re-exports their types and functions
- `cache/artifact.rs` - Per-library cache model (`LibraryCache`, `CachedModule`, `CachedExports`) and construction from analysis results
- `cache/bundled_stubs.rs` - Reconstructs graph-only bundled stub modules omitted from per-library artifacts
- `cache/merge.rs` - Merges library records and propagates facts independent of final safety resolution
- `cache/reduce.rs` - Resolves merged caches into final analysis results
- `cache_wire.rs` - On-disk cache format, read and write
- `resolution.rs` - Function-safety resolution (`resolve_program`); used by the reduce and by the whole-program path in `project/safety.rs`

**Utilities**:
- `builtins.rs` - Builtin function resolution (e.g., `list`, `open`, `eval`)
- `known_functions.rs` - One query surface over stub effects, builtins, and the manual safelist
- `graph.rs` - ModuleName-keyed import graph over `petgraph::DiGraph`; multi-node SCCs only (a self-import is not a cycle)
- `csr_graph.rs` - Compact CSR graph with an allocation-light iterative Tarjan, for million-node graphs: the call graph (a self-loop is recursion, so it counts), and flat import-graph adjacency for the output walks
- `manual_override.rs` - Hardcoded list of functions declared safe (`SAFE_FUNCTIONS_ARRAY`)
- `module_parser.rs` - Module parsing abstraction
- `config.rs` - Analysis configuration (`AnalysisConfig`)
- `hasher.rs` - Fixed-seed hashing, avoiding per-map seed generation for the analyzer's many small maps
- `tracing.rs` - Simple timing utility
- `debug.rs` - Dump helper for the module imports map, and memory reporting
- `traits.rs` - Extension traits bridging lifeguard with pyrefly types
- `find_sources.rs` - Seeds from `.py` files under a directory and follows imports, plus each imported module's parent package `__init__.py` (optionally into site-packages); shared by `run-tree` and `gen-source-db`

**Subcommands** (`src/main.rs` dispatches these; `analyze` is the default):
- `commands/analyze.rs` - Whole-program analysis of a source DB
- `commands/analyze_library.rs` - Map phase: one library to a cache file
- `commands/analyze_binary.rs` - Reduce phase: merge caches into the final output
- `commands/compare_paths.rs` - Whole-program vs incremental parity check
- `commands/run_tree.rs` - Analyze a directory tree without a build system
- `commands/show_effects.rs` - Dump effects for a single Python file
- `commands/gen_source_db.rs` - Generate a source DB from a directory tree

**Local pyrefly forks**:
- `pyrefly/definitions.rs` - Local fork of pyrefly's definitions module (with `LIFEGUARD:` markers)
- `pyrefly/globals.rs` - Local fork of pyrefly's globals module

### Safety Heuristics

These are critical design decisions affecting correctness:

- **Indexing imported objects**: Treated as SAFE (most don't override `__getitem__` unsafely)
- **Recursive function calls**: Treated as UNSAFE (cannot determine termination)
- **Unresolved function calls**: Treated as UNSAFE when reached from eager code (reported as `UnknownFunctionCall`)
- **`exec()` calls**: Module marked as UNSAFE and added to load_imports_eagerly set (differs from original analyzer)
- **`sys.modules` access**: Module added to load_imports_eagerly set (subscript access and method calls depend on import ordering that lazy imports disrupts). Some subscript reads are exempted; see [load_imports_eagerly.md](load_imports_eagerly.md).
- **`builtins.__import__` store**: Module added to load_imports_eagerly set (deferred imports resolve through `builtins.__import__`, so replacing or deleting it re-enters the module)
- **Import read inside a patch window**: A module-level import first read inside a block that replaces process-wide state (`patch`/`patch.object`/`patch.dict` of `sys.argv`/`sys.stdout`/`sys.stderr`/`sys.stdin`/`sys.path`/`sys.meta_path`/`sys.path_hooks`/`os.environ`, or `redirect_stdout`/`redirect_stderr`) is recorded as an implicit import of the reader (only modules). The imported module then guards itself, so it loads at its first import in the binary instead of running under the patch
- **Names only in the stub**: A module whose source-DB `.pyi` declares public names, none of which its `.py` binds, is added to load_imports_eagerly set (the `.py` is a loader its imports fill); it stays lazy-eligible

### Output Structure

The analyzer produces a `LifeGuardOutput` with three main components:

1. **`lazy_eligible`** (HashMap): Maps safe modules → set of failing dependencies that must be loaded eagerly
   - This is the primary mechanism for controlling lazy import behavior
   - If module A is safe but imports module B which is unsafe, A maps to {B}
   - The lazy import loader uses this to eagerly load specific imports within otherwise-safe modules

2. **`load_imports_eagerly`** (Set): Modules where ALL imports must be loaded eagerly
   - **This is used for specific corner cases where the module's own imports must have already executed:**
     - `CustomFinalizer` - classes with custom `__del__` implementations (unpredictable execution timing)
     - `ExecCall` - modules that call `exec()` (negates static analysis)
     - `SysModulesAccess` - modules that access `sys.modules` (depends on other imports already being in `sys.modules`)
     - `BuiltinsImportOverride` - modules that store to `builtins.__import__` (deferred imports resolve through it, so replacing or deleting it re-enters the module)
     - `NamesOnlyInStub` - modules whose `.pyi` declares public names, none of which their `.py` binds (the `.py` is a loader its imports fill)
     - `ChrootCall` - modules that call `os.chroot()` (no import can load after it); when any module does, `lazy_eligible` is emptied for the whole program
   - **Do NOT use `load_imports_eagerly` for general "unsafe module" handling** - that's what the `lazy_eligible` dict is for
   - The `load_imports_eagerly` set tells the loader to completely disable lazy import behavior for that module's imports

3. **`lazy_ineligible`** (Set): Analyzed modules that are not keys of `lazy_eligible`
   - Lets a loader tell `from X import Y` of an ineligible submodule `X.Y` from an attribute of an analyzed `X`: an attribute is in neither `lazy_eligible` nor `lazy_ineligible`

**Key distinction**: To mark a third-party module as unsafe for lazy imports, it should appear in the `lazy_eligible` dict values (as a failing dependency), NOT in the `load_imports_eagerly` set.

**Submodules a package shadows**: A submodule whose package re-exports or defines a same-named binding (`from .driver import driver` or `driver = ...` in `pkg/__init__.py`) never enters `lazy_eligible`. A deferred `import pkg.driver` would bind the lazy submodule over the package's attribute. A star import from another library is not expanded on the incremental path, so a shadow it creates is missed there.

**Import cycle handling**: Import cycles are detected and handled — modules in import cycles have all cycle members added to their `lazy_eligible` set. When modules outside a cycle can enter it through more than one member, each of them is also guarded by the member it enters through, so deferring it cannot change which member of the cycle runs first.
