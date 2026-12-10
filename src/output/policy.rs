/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Lazy-eligibility policy: classify each module as passing or failing, then
//! compute the eager-load guard set every passing module carries.

use std::collections::hash_map::Entry;

use dashmap::DashMap;
use itertools::Itertools;
use petgraph::Direction;
use pyrefly_python::module_name::ModuleName;
use rayon::prelude::*;
use starlark_map::small_set::SmallSet;

use crate::cache::CachedModule;
use crate::cache::CachedReExport;
use crate::cache::CachedSafety;
use crate::cache::ResolvedCache;
use crate::csr_graph::CsrGraph;
use crate::errors::ErrorKind;
use crate::errors::ErrorMetadata;
use crate::exports::Exports;
use crate::graph::Graph;
use crate::hasher::AHashMap;
use crate::hasher::AHashSet;
use crate::hasher::HashMapExt;
use crate::imports::ImportGraph;
use crate::module_safety::SafetyResult;
use crate::output::LifeGuardOutput;
use crate::output::diagnostics::AnalysisSummary;
use crate::project::SafetyMap;
use crate::project::SideEffectMap;
use crate::runner::Options;
use crate::tracing::time;
use crate::traits::ModuleNameExt;

pub struct LifeGuardAnalysis {
    pub output: LifeGuardOutput,
    pub summary: AnalysisSummary,
}

/// Result of classifying modules from the safety map into passing/failing.
#[derive(Default)]
struct ClassifiedModules {
    failing_modules: SmallSet<ModuleName>,
    passing_modules: SmallSet<ModuleName>,
    load_imports_eagerly: SmallSet<ModuleName>,
    implicit_imports: AHashMap<ModuleName, Vec<ModuleName>>,
    aggregated_errors: AHashMap<(ErrorKind, ErrorMetadata), usize>,
    /// Some module calls `os.chroot`, so the program must not defer any import.
    enters_chroot: bool,
    /// Thrift-generated modules, whose own imports never gate them.
    thrift_generated: AHashSet<ModuleName>,
}

/// The source and cached representations intentionally use the same classification rules:
/// regular errors make a module fail, while eager-import overrides are tracked independently.
struct ModuleStatus {
    is_safe: bool,
    load_eagerly: bool,
    is_thrift_generated: bool,
}

#[derive(Clone, Copy)]
enum ReExports<'a> {
    Whole(&'a Exports),
    Cached(&'a [CachedReExport]),
}

enum SideEffects<'a> {
    Whole(&'a SideEffectMap),
    Cached(&'a [CachedModule]),
}

/// Facts consumed by lazy-import policy generation, retaining the source
/// representation where materializing a common form would require cloning.
struct ResolvedProgram<'a> {
    classified: ClassifiedModules,
    import_graph: ImportGraph,
    re_exports: ReExports<'a>,
    package_definitions: &'a [ModuleName],
    side_effects: SideEffects<'a>,
}

impl<'a> ResolvedProgram<'a> {
    fn from_whole_program(
        safety_map: SafetyMap,
        mut import_graph: ImportGraph,
        exports: &'a Exports,
        side_effect_imports: &'a SideEffectMap,
    ) -> Self {
        import_graph.resolve_missing_to_known();
        let classified = classify_modules(safety_map);
        Self {
            classified,
            import_graph,
            re_exports: ReExports::Whole(exports),
            package_definitions: exports.package_definitions(),
            side_effects: SideEffects::Whole(side_effect_imports),
        }
    }

    fn from_cache(cache: &'a ResolvedCache) -> Self {
        let (classified, import_graph) = rayon::join(
            || classify_cached_modules(cache.modules(), cache.graph_only_stubs()),
            || cache.build_import_graph(),
        );
        Self {
            classified,
            import_graph,
            re_exports: ReExports::Cached(cache.re_exports()),
            package_definitions: cache.package_definitions(),
            side_effects: SideEffects::Cached(cache.modules()),
        }
    }
}

impl ClassifiedModules {
    fn record_status(&mut self, module: ModuleName, status: ModuleStatus) {
        if status.is_safe {
            self.passing_modules.insert(module);
        } else {
            self.failing_modules.insert(module);
        }
        if status.load_eagerly {
            self.load_imports_eagerly.insert(module);
        }
        if status.is_thrift_generated {
            self.thrift_generated.insert(module);
        }
    }

    fn record_implicit_imports(&mut self, module: ModuleName, imports: Vec<ModuleName>) {
        if !imports.is_empty() {
            self.implicit_imports.insert(module, imports);
        }
    }

    fn record_errors(&mut self, errors: impl IntoIterator<Item = (ErrorKind, ErrorMetadata)>) {
        for error in errors.into_iter().collect::<AHashSet<_>>() {
            if error.0 == ErrorKind::ChrootCall {
                self.enters_chroot = true;
            }
            *self.aggregated_errors.entry(error).or_insert(0) += 1;
        }
    }
}

/// Iterate the safety map and classify each module as passing or failing.
/// Also collects load_imports_eagerly, implicit imports, and aggregated error counts.
fn classify_modules(safety_map: SafetyMap) -> ClassifiedModules {
    let mut result = ClassifiedModules::default();

    for (module_name, safety_result) in safety_map {
        // Skip modules that failed analysis
        let module_safety = match safety_result {
            SafetyResult::Ok(safety) => safety,
            SafetyResult::AnalysisError(_) => {
                result.failing_modules.insert(module_name);
                continue;
            }
        };

        result.record_status(
            module_name,
            ModuleStatus {
                is_safe: module_safety.is_safe(),
                load_eagerly: module_safety.should_load_imports_eagerly(),
                is_thrift_generated: module_safety.is_thrift_generated,
            },
        );
        result.record_implicit_imports(module_name, module_safety.implicit_imports);
        result.record_errors(
            module_safety
                .errors
                .into_iter()
                .chain(module_safety.force_imports_eager_overrides)
                .map(|error| (error.kind, error.metadata)),
        );
    }

    result
}

fn classify_cached_modules(
    modules: &[CachedModule],
    graph_only_stubs: &AHashSet<ModuleName>,
) -> ClassifiedModules {
    let mut result = ClassifiedModules::default();

    for module in modules {
        if graph_only_stubs.contains(&module.name) {
            continue;
        }
        let safety = match &module.safety {
            CachedSafety::Ok(safety) => safety,
            CachedSafety::AnalysisError { .. } => {
                result.failing_modules.insert(module.name);
                continue;
            }
        };

        result.record_status(
            module.name,
            ModuleStatus {
                is_safe: safety.errors.is_empty(),
                load_eagerly: !safety.force_imports_eager_overrides.is_empty(),
                is_thrift_generated: safety.is_thrift_generated,
            },
        );
        result.record_implicit_imports(module.name, safety.implicit_imports.clone());
        result.record_errors(
            safety
                .errors
                .iter()
                .chain(&safety.force_imports_eager_overrides)
                .map(|error| (error.kind, ErrorMetadata::from(error.metadata.as_str()))),
        );
    }

    result
}

/// Build a map from module -> set of source modules for its re-exports that are failing.
/// Follows re-export chains transitively so that multi-hop re-exports (A→B→C where C is
/// failing) are correctly attributed.
fn build_re_export_map(
    exports: &Exports,
    failing_modules: &SmallSet<ModuleName>,
) -> AHashMap<ModuleName, AHashSet<ModuleName>> {
    let mut map: AHashMap<ModuleName, AHashSet<ModuleName>> = AHashMap::new();
    for (module, _, (imported, _range)) in exports.get_re_exports() {
        let source_module = match exports.resolve_transitive(imported) {
            Some(resolved) => resolved.module,
            None => continue,
        };
        if failing_modules.contains(&source_module) {
            map.entry(module).or_default().insert(source_module);
        }
    }
    map
}

/// Build the re-export map from cached re-export data.
/// Follows re-export chains transitively, matching the non-cached path.
fn build_re_export_map_from_cache(
    re_exports: &[CachedReExport],
    failing_modules: &SmallSet<ModuleName>,
) -> AHashMap<ModuleName, AHashSet<ModuleName>> {
    let chain: AHashMap<(ModuleName, &str), u32> = re_exports
        .iter()
        .enumerate()
        .map(|(i, r)| ((r.exported_module, r.exported_attr.as_str()), i as u32))
        .collect();
    let next: Vec<Option<u32>> = re_exports
        .par_iter()
        .map(|r| {
            chain
                .get(&(r.imported_module, r.imported_attr.as_str()))
                .copied()
        })
        .collect();
    drop(chain);

    // Where each chain ends: the module its last hop imports from, or `None` when it
    // runs into a cycle. Each re-export is walked once; a walk stops at a resolved one.
    #[derive(Clone, Copy)]
    enum Source {
        Unresolved,
        OnPath,
        Resolved(Option<ModuleName>),
    }
    let mut sources = vec![Source::Unresolved; re_exports.len()];
    let mut path = Vec::new();
    for start in 0..re_exports.len() {
        let mut cur = start;
        let result = loop {
            match sources[cur] {
                Source::Resolved(result) => break result,
                Source::OnPath => break None,
                Source::Unresolved => {}
            }
            sources[cur] = Source::OnPath;
            path.push(cur);
            match next[cur] {
                Some(n) => cur = n as usize,
                None => break Some(re_exports[cur].imported_module),
            }
        };
        for i in path.drain(..) {
            sources[i] = Source::Resolved(result);
        }
    }

    let mut map: AHashMap<ModuleName, AHashSet<ModuleName>> = AHashMap::new();
    for (re_export, source) in re_exports.iter().zip(&sources) {
        if let Source::Resolved(Some(source)) = *source
            && failing_modules.contains(&source)
        {
            map.entry(re_export.exported_module)
                .or_default()
                .insert(source);
        }
    }
    map
}

/// Build the lazy_eligible dict by scanning the import graph, handling cycles,
/// and adding implicit imports.
fn build_lazy_eligible(
    import_graph: &ImportGraph,
    implicit_parents: &AHashMap<ModuleName, Vec<ModuleName>>,
    classified: &ClassifiedModules,
    re_export_map: &AHashMap<ModuleName, AHashSet<ModuleName>>,
    all_cycles: &[Vec<ModuleName>],
) -> DashMap<ModuleName, SmallSet<ModuleName>> {
    let lazy_eligible: DashMap<ModuleName, SmallSet<ModuleName>> = DashMap::new();

    // Build a set of cycle members so we can identify children of cycle modules
    // during the parallel iteration below.
    let cycle_module_set: AHashSet<ModuleName> = all_cycles.iter().flatten().cloned().collect();

    // Compute the lazy_eligible dict by scanning the import graph. Also identify missing modules.
    // We also need to check the source module for any re-exports imported.
    //
    // Simultaneously, collect children of cycle modules into a DashMap so we can
    // propagate cycle deps without a separate iteration pass.
    let cycle_children: DashMap<ModuleName, Vec<ModuleName>> = DashMap::new();
    import_graph.modules_par_iter().for_each(|module_name| {
        // Record if this module is a direct child of a cycle module
        if let Some(parent) = module_name.parent() {
            if cycle_module_set.contains(&parent) {
                cycle_children.entry(parent).or_default().push(*module_name);
            }
        }

        if classified.passing_modules.contains(module_name) {
            let mut failing_imported_modules: SmallSet<ModuleName> = SmallSet::new();

            // Generated thrift code imports what it uses, and thrift rejects include cycles
            let own_imports_gate = !classified.thrift_generated.contains(module_name);
            for imported_module in import_graph
                .get_imports(module_name)
                .filter(|_| own_imports_gate)
            {
                // Check if directly failing
                if classified.failing_modules.contains(imported_module) {
                    failing_imported_modules.insert(*imported_module);
                }
                // Check if this module has re-exports from failing modules
                if let Some(source_modules) = re_export_map.get(imported_module) {
                    failing_imported_modules.extend(source_modules.iter().copied());
                }
            }

            // Modules without python source code are marked as missing; by default,
            // these should be included in the list of "failing modules".
            if own_imports_gate && let Some(missing) = import_graph.get_missing_imports(module_name)
            {
                for missing_module in missing {
                    failing_imported_modules.insert(*missing_module);
                }
            }
            // Importing a module runs every package above it; past the direct parent, which
            // `add_cycle_deps` covers, keep it eager until any such cycle member has run.
            failing_imported_modules.extend(
                module_name
                    .iter_parents()
                    .skip(1)
                    .map(|(ancestor, _)| ancestor)
                    .filter(|ancestor| cycle_module_set.contains(ancestor)),
            );
            lazy_eligible.insert(*module_name, failing_imported_modules);
        }
    });

    let cycle_ctx = CycleDepsContext {
        import_graph,
        implicit_parents,
        lazy_eligible: &lazy_eligible,
        passing_modules: &classified.passing_modules,
        cycle_children: &cycle_children,
    };
    add_cycle_deps(all_cycles, &cycle_ctx);
    add_cycle_entry_guards(all_cycles, &cycle_ctx);

    // Guard each consumer with its implicit imports, then also guard the provider
    // path so the import is loaded before the consumer's body references it.
    for (module_name, implicit_imports_set) in &classified.implicit_imports {
        if classified.passing_modules.contains(module_name) {
            lazy_eligible
                .entry(*module_name)
                .or_default()
                .extend(implicit_imports_set.iter().copied());
        }
    }
    time("  Propagating implicit imports", || {
        propagate_implicit_imports_along_chains(import_graph, classified, &lazy_eligible)
    });

    lazy_eligible
}

/// Per-worker BFS state sized to the graph, reset after each target.
struct ChainScratch {
    /// Hops to the target plus one; zero is unreached.
    hops: Vec<u32>,
    is_consumer: Vec<bool>,
    touched: Vec<u32>,
}

impl ChainScratch {
    fn new(num_nodes: usize) -> Self {
        Self {
            hops: vec![0; num_nodes],
            is_consumer: vec![false; num_nodes],
            touched: Vec::new(),
        }
    }

    fn hops(&self, ix: u32) -> Option<u32> {
        self.hops[ix as usize].checked_sub(1)
    }

    /// Hops from each transitive importer of `target` down to its direct importers, at zero.
    /// Stops once every consumer is reached: chains only descend, so nothing beyond is on one.
    fn fill(&mut self, importers: &CsrGraph, target: u32, consumers: &[u32]) {
        let mut unreached = 0;
        for &c in consumers {
            if !std::mem::replace(&mut self.is_consumer[c as usize], true) {
                unreached += 1;
            }
        }
        let mut frontier: Vec<u32> = importers.neighbors(target).to_vec();
        let mut depth = 1;
        while !frontier.is_empty() && unreached > 0 {
            let mut next = Vec::new();
            for m in frontier {
                if self.hops[m as usize] != 0 {
                    continue;
                }
                self.hops[m as usize] = depth;
                self.touched.push(m);
                if self.is_consumer[m as usize] {
                    unreached -= 1;
                }
                next.extend(
                    importers
                        .neighbors(m)
                        .iter()
                        .filter(|&&n| self.hops[n as usize] == 0),
                );
            }
            frontier = next;
            depth += 1;
        }
        for &c in consumers {
            self.is_consumer[c as usize] = false;
        }
    }

    fn reset(&mut self) {
        for m in self.touched.drain(..) {
            self.hops[m as usize] = 0;
        }
    }
}

/// Guard the passing modules on one chain `consumer -> ... -> target` with `target`.
/// `target` guards itself: without that the last hop stays lazy.
fn propagate_implicit_imports_along_chains(
    import_graph: &ImportGraph,
    classified: &ClassifiedModules,
    lazy_eligible: &DashMap<ModuleName, SmallSet<ModuleName>>,
) {
    // Group by target so each is walked once, not once per consumer. Failing consumers
    // count too: they load eagerly, but the imports that provide `target` can still defer.
    let mut consumers_by_target: AHashMap<ModuleName, Vec<ModuleName>> = AHashMap::new();
    for (consumer, targets) in &classified.implicit_imports {
        for target in targets {
            consumers_by_target
                .entry(*target)
                .or_default()
                .push(*consumer);
        }
    }

    let graph = &import_graph.graph;
    let imports = graph.csr(Direction::Outgoing);
    let importers = graph.csr(Direction::Incoming);
    // Scratch is sized to the graph and `for_each_init` builds one per split, so keep splits coarse.
    let targets: Vec<(&ModuleName, &Vec<ModuleName>)> = consumers_by_target.iter().collect();
    targets.par_iter().with_min_len(256).for_each_init(
        || ChainScratch::new(imports.num_nodes()),
        |scratch, &(target, consumers)| {
            if classified.passing_modules.contains(target) {
                lazy_eligible.entry(*target).or_default().insert(*target);
            }
            // Outside the graph there is no edge, so no chain to guard.
            let Some(target_ix) = graph.index_of(target) else {
                return;
            };
            // A consumer that imports `target` itself needs no chain.
            let needs_chain: Vec<u32> = consumers
                .iter()
                .filter_map(|c| graph.index_of(c))
                .filter(|&c| !imports.neighbors(c).contains(&target_ix))
                .collect();
            scratch.fill(&importers, target_ix, &needs_chain);
            for &consumer in &needs_chain {
                guard_shortest_chain(ChainGuard {
                    graph,
                    imports: &imports,
                    scratch,
                    consumer,
                    target,
                    classified,
                    lazy_eligible,
                });
            }
            scratch.reset();
        },
    );
}

struct ChainGuard<'a> {
    graph: &'a Graph,
    imports: &'a CsrGraph,
    scratch: &'a ChainScratch,
    consumer: u32,
    target: &'a ModuleName,
    classified: &'a ClassifiedModules,
    lazy_eligible: &'a DashMap<ModuleName, SmallSet<ModuleName>>,
}

/// Each step lands exactly one hop lower, so the walk reaches a direct importer of
/// `target` even through a cycle. Ties go to the lower module name, for reproducibility.
fn guard_shortest_chain(ctx: ChainGuard<'_>) {
    let mut current = ctx.consumer;
    while let Some((hops, next_name, next)) = ctx
        .imports
        .neighbors(current)
        .iter()
        .filter_map(|&m| {
            let hops = ctx.scratch.hops(m)?;
            Some((hops, *ctx.graph.name_at(m), m))
        })
        .min()
    {
        if ctx.classified.passing_modules.contains(&next_name) {
            ctx.lazy_eligible
                .entry(next_name)
                .or_default()
                .insert(*ctx.target);
        }
        if hops == 0 {
            return;
        }
        current = next;
    }
}

impl LifeGuardAnalysis {
    pub fn from_whole_program(
        safety_map: SafetyMap,
        import_graph: ImportGraph,
        exports: &Exports,
        side_effect_imports: &SideEffectMap,
        options: &Options,
    ) -> Self {
        let program = ResolvedProgram::from_whole_program(
            safety_map,
            import_graph,
            exports,
            side_effect_imports,
        );
        Self::from_resolved_program(program, options)
    }

    /// Build a LifeGuardAnalysis from pre-computed library caches.
    /// This is the "reduce" step: no per-file analysis happens here.
    pub fn from_resolved_cache(cache: &ResolvedCache, options: &Options) -> Self {
        Self::from_resolved_program(ResolvedProgram::from_cache(cache), options)
    }

    fn from_resolved_program(program: ResolvedProgram<'_>, options: &Options) -> Self {
        let ResolvedProgram {
            classified,
            import_graph,
            re_exports,
            package_definitions,
            side_effects,
        } = program;
        let enters_chroot = classified.enters_chroot;
        let source_modules: AHashSet<ModuleName> = classified
            .passing_modules
            .iter()
            .chain(&classified.failing_modules)
            .copied()
            .collect();
        let ((implicit_parents, all_cycles), re_export_map) = rayon::join(
            || {
                let implicit_parents = import_graph.implicit_parent_imports();
                let cycles = collect_cycles(&import_graph, &implicit_parents, &source_modules);
                (implicit_parents, cycles)
            },
            || match re_exports {
                ReExports::Whole(exports) => {
                    build_re_export_map(exports, &classified.failing_modules)
                }
                ReExports::Cached(re_exports) => {
                    build_re_export_map_from_cache(re_exports, &classified.failing_modules)
                }
            },
        );
        let lazy_eligible = build_lazy_eligible(
            &import_graph,
            &implicit_parents,
            &classified,
            &re_export_map,
            &all_cycles,
        );
        let thrift_generated = classified.thrift_generated;

        let verbose = options.verbose_output_path.is_some();
        let output = if verbose {
            LifeGuardOutput {
                load_imports_eagerly: classified.load_imports_eagerly,
                lazy_eligible,
                lazy_ineligible: SmallSet::new(),
                sorted_output: options.sorted_output,
                implicit_imports: Some(classified.implicit_imports),
                import_cycles: Some(all_cycles),
            }
        } else {
            LifeGuardOutput {
                load_imports_eagerly: classified.load_imports_eagerly,
                lazy_eligible,
                lazy_ineligible: SmallSet::new(),
                sorted_output: options.sorted_output,
                implicit_imports: None,
                import_cycles: None,
            }
        };

        let mut analysis = Self {
            output,
            summary: AnalysisSummary {
                failing_modules: classified.failing_modules,
                passing_modules: classified.passing_modules,
                aggregated_errors: classified.aggregated_errors,
            },
        };
        match side_effects {
            SideEffects::Whole(imports) => {
                analysis.propagate_side_effect_imports(imports, &thrift_generated)
            }
            SideEffects::Cached(modules) => {
                analysis.propagate_cached_side_effect_imports(modules, &thrift_generated)
            }
        }
        // After side-effect propagation, which can add a key back.
        for module in shadowed_submodules(re_exports, package_definitions, &import_graph) {
            analysis.output.lazy_eligible.remove(&module);
        }
        if enters_chroot {
            analysis.output.lazy_eligible.clear();
        }
        // After every removal from `lazy_eligible`.
        analysis.output.lazy_ineligible = source_modules
            .into_iter()
            .filter(|module| !analysis.output.lazy_eligible.contains_key(module))
            .collect();
        analysis
    }

    /// Propagate side-effect imports: if module A has an unused import of module B,
    /// and B is a passing module with non-empty failing deps, add B to A's failing
    /// deps so B is eagerly imported.
    fn propagate_side_effect_imports(
        &mut self,
        side_effect_imports: &SideEffectMap,
        thrift_generated: &AHashSet<ModuleName>,
    ) {
        let has_failing_deps = self.modules_with_failing_deps();

        side_effect_imports
            .par_iter()
            .filter(|(module_name, _)| !thrift_generated.contains(*module_name))
            .for_each(|(module_name, se_imports)| {
                self.propagate_side_effect_entry(*module_name, se_imports, &has_failing_deps);
            });
    }

    fn propagate_cached_side_effect_imports(
        &mut self,
        modules: &[CachedModule],
        thrift_generated: &AHashSet<ModuleName>,
    ) {
        let has_failing_deps = self.modules_with_failing_deps();
        modules
            .par_iter()
            .filter(|module| !thrift_generated.contains(&module.name))
            .for_each(|module| {
                self.propagate_side_effect_entry(
                    module.name,
                    &module.side_effect_imports,
                    &has_failing_deps,
                );
            });
    }

    fn modules_with_failing_deps(&self) -> AHashSet<ModuleName> {
        self.output
            .lazy_eligible
            .iter()
            .filter_map(|entry| (!entry.value().is_empty()).then(|| *entry.key()))
            .collect()
    }

    fn propagate_side_effect_entry(
        &self,
        module: ModuleName,
        imports: &AHashSet<ModuleName>,
        has_failing_deps: &AHashSet<ModuleName>,
    ) {
        // Most modules have no side-effect imports. Check both conditions before
        // taking a `lazy_eligible` shard lock to avoid needless contention.
        if imports.is_empty() || !self.summary.passing_modules.contains(&module) {
            return;
        }
        self.output.lazy_eligible.entry(module).or_default().extend(
            imports
                .iter()
                .filter(|import| has_failing_deps.contains(*import))
                .copied(),
        );
    }

    pub fn get_report(&self) -> String {
        self.summary.report(self.output.load_imports_eagerly.len())
    }

    pub fn print_diagnostics(&self) {
        self.summary.print_diagnostics();
    }
}

/// Submodules their own package rebinds, as `from .driver import driver` or `driver = ...`
/// do: a deferred `import pkg.driver` binds the submodule over that attribute, so these
/// never defer.
fn shadowed_submodules(
    re_exports: ReExports,
    package_definitions: &[ModuleName],
    import_graph: &ImportGraph,
) -> AHashSet<ModuleName> {
    // Keyed by (package, name) so re-exports probe without interning `package.name`.
    let submodules: AHashMap<(ModuleName, &str), ModuleName> = import_graph
        .modules_par_iter()
        .filter_map(|module| {
            let (package, attr) = module.as_str().rsplit_once('.')?;
            Some(((ModuleName::from_str(package), attr), *module))
        })
        .collect();
    let submodule = |module: ModuleName, attr: &str| submodules.get(&(module, attr)).copied();
    let mut shadowed: AHashSet<ModuleName> = match re_exports {
        ReExports::Whole(exports) => exports
            .par_re_exports()
            .filter_map(|(module, attr, _)| submodule(module, attr))
            .collect(),
        ReExports::Cached(re_exports) => re_exports
            .par_iter()
            .filter_map(|r| submodule(r.exported_module, &r.exported_attr))
            .collect(),
    };
    shadowed.extend(
        package_definitions
            .iter()
            .filter(|name| import_graph.contains(name)),
    );
    shadowed
}

/// Collect import cycles as lists of module names, filtered to source modules only.
fn collect_cycles(
    import_graph: &ImportGraph,
    implicit_parents: &AHashMap<ModuleName, Vec<ModuleName>>,
    source_modules: &AHashSet<ModuleName>,
) -> Vec<Vec<ModuleName>> {
    import_graph
        .graph
        .find_cycles(implicit_parents)
        .into_iter()
        .filter_map(|cycle| {
            let members: Vec<ModuleName> = import_graph
                .graph
                .cycle_names(&cycle)
                .filter(|m| source_modules.contains(m))
                .collect();
            (!members.is_empty()).then_some(members)
        })
        .collect()
}

/// Shared context for cycle dependency propagation.
struct CycleDepsContext<'a> {
    import_graph: &'a ImportGraph,
    /// Packages a module's imports run first; can close a cycle. May repeat direct imports.
    implicit_parents: &'a AHashMap<ModuleName, Vec<ModuleName>>,
    lazy_eligible: &'a DashMap<ModuleName, SmallSet<ModuleName>>,
    passing_modules: &'a SmallSet<ModuleName>,
    cycle_children: &'a DashMap<ModuleName, Vec<ModuleName>>,
}

/// Add cycle dependencies to the lazy_eligible dict and propagate to child modules.
/// For each module in a cycle, only its direct and implicit parent imports that are also in
/// the cycle are added as lazy_eligible deps, rather than all cycle members.
/// Only passing modules are added to the lazy_eligible dict.
///
/// Propagation to children is needed because CPython's `from X import Y` lazy_eligible check
/// constructs "X.Y" and checks that against the lazy_eligible dict. If X has cycle deps but
/// X.Y doesn't, the import would be incorrectly marked as lazy.
fn add_cycle_deps(all_cycles: &[Vec<ModuleName>], ctx: &CycleDepsContext) {
    for cycle_modules in all_cycles {
        let cycle_set: AHashSet<ModuleName> = cycle_modules.iter().cloned().collect();
        for module_name in cycle_modules {
            if !ctx.passing_modules.contains(module_name) {
                // A failing member always loads eagerly, but its children are checked on their
                // own; keep them eager until it has run.
                propagate_to_children(ctx, module_name, &SmallSet::from_iter([*module_name]));
                continue;
            }
            let cycle_imports: SmallSet<ModuleName> = ctx
                .import_graph
                .get_imports(module_name)
                .chain(ctx.implicit_parents.get(module_name).into_iter().flatten())
                .filter(|m| *m != module_name && cycle_set.contains(m))
                .cloned()
                .collect();

            if !cycle_imports.is_empty() {
                ctx.lazy_eligible
                    .entry(*module_name)
                    .or_default()
                    .extend(cycle_imports.iter().cloned());
                propagate_to_children(ctx, module_name, &cycle_imports);
            }
        }
    }
}

/// Give each passing direct child of a cycle member the member's deps. A child that is one of
/// them gets the member instead: it cannot load before its package, and must not guard itself.
fn propagate_to_children(
    ctx: &CycleDepsContext,
    module_name: &ModuleName,
    deps: &SmallSet<ModuleName>,
) {
    let Some(children) = ctx.cycle_children.get(module_name) else {
        return;
    };
    for child in children.value() {
        if ctx.passing_modules.contains(child) {
            ctx.lazy_eligible.entry(*child).or_default().extend(
                deps.iter()
                    .map(|dep| if dep == child { *module_name } else { *dep }),
            );
        }
    }
}

/// Some cycles only initialize correctly if entered from a specific member, and deferring an
/// import can move which module runs first. When outsiders enter through 2+ members, keep
/// each eager until its entry has run.
fn add_cycle_entry_guards(all_cycles: &[Vec<ModuleName>], ctx: &CycleDepsContext) {
    let mut implicit_importers: AHashMap<ModuleName, Vec<ModuleName>> = AHashMap::new();
    for (from, parents) in ctx.implicit_parents {
        for parent in parents {
            implicit_importers.entry(*parent).or_default().push(*from);
        }
    }
    all_cycles.par_iter().for_each(|cycle| {
        let members: AHashSet<ModuleName> = cycle.iter().copied().collect();
        let member_names: AHashMap<&str, ModuleName> =
            cycle.iter().map(|m| (m.as_str(), *m)).collect();
        let mut entries: AHashMap<ModuleName, SmallSet<ModuleName>> = AHashMap::new();
        for member in cycle {
            let entry =
                outermost_member_ancestor(member.as_str(), &member_names).unwrap_or(*member);
            let importers = ctx
                .import_graph
                .get_importers(member)
                .chain(implicit_importers.get(member).into_iter().flatten());
            for importer in importers {
                match entries.entry(*importer) {
                    Entry::Occupied(mut seen) => {
                        seen.get_mut().insert(entry);
                    }
                    Entry::Vacant(new) => {
                        // A member's descendant only runs after that member, so it never enters first.
                        if !members.contains(importer)
                            && outermost_member_ancestor(importer.as_str(), &member_names).is_none()
                        {
                            new.insert(SmallSet::new()).insert(entry);
                        }
                    }
                }
            }
        }
        if entries.values().flatten().all_equal() {
            return;
        }
        for (importer, entry_members) in entries {
            if ctx.passing_modules.contains(&importer) {
                ctx.lazy_eligible
                    .entry(importer)
                    .or_default()
                    .extend(entry_members);
            }
        }
    });
}

/// The outermost member among `module`'s packages: importing `module` runs it first. Matches
/// name prefixes because `iter_parents` interns every parent, which dominated this pass.
fn outermost_member_ancestor(
    module: &str,
    member_names: &AHashMap<&str, ModuleName>,
) -> Option<ModuleName> {
    module
        .match_indices('.')
        .find_map(|(i, _)| member_names.get(&module[..i]).copied())
}

#[cfg(test)]
mod tests {
    use ruff_python_ast::name::Name;
    use ruff_text_size::TextRange;
    use ruff_text_size::TextSize;

    use super::*;
    use crate::errors::SafetyError;
    use crate::exports::Attribute;
    use crate::module_safety::ModuleSafety;
    fn mn(s: &str) -> ModuleName {
        ModuleName::from_str(s)
    }

    fn make_error(kind: ErrorKind, metadata: &str, offset: u32) -> SafetyError {
        SafetyError::new(
            kind,
            metadata.to_string(),
            TextRange::new(TextSize::new(offset), TextSize::new(offset + 1)),
        )
    }

    // ---- classify_modules tests ----

    #[test]
    fn test_classify_modules_passing() {
        let safety_map: SafetyMap = DashMap::new();
        safety_map.insert(mn("foo"), SafetyResult::Ok(ModuleSafety::new()));
        safety_map.insert(mn("bar"), SafetyResult::Ok(ModuleSafety::new()));

        let result = classify_modules(safety_map);
        assert_eq!(result.passing_modules.len(), 2);
        assert_eq!(result.failing_modules.len(), 0);
        assert!(result.load_imports_eagerly.is_empty());
    }

    #[test]
    fn test_classify_modules_failing() {
        let safety_map: SafetyMap = DashMap::new();
        let mut safety = ModuleSafety::new();
        safety.add_error(make_error(ErrorKind::UnsafeFunctionCall, "some_func()", 0));
        safety_map.insert(mn("bad"), SafetyResult::Ok(safety));

        let result = classify_modules(safety_map);
        assert_eq!(result.failing_modules.len(), 1);
        assert!(result.failing_modules.contains(&mn("bad")));
        assert_eq!(result.passing_modules.len(), 0);
    }

    #[test]
    fn test_classify_modules_analysis_error() {
        let safety_map: SafetyMap = DashMap::new();
        safety_map.insert(
            mn("broken"),
            SafetyResult::AnalysisError(anyhow::anyhow!("parse failed")),
        );
        safety_map.insert(mn("good"), SafetyResult::Ok(ModuleSafety::new()));

        let result = classify_modules(safety_map);
        assert!(result.failing_modules.contains(&mn("broken")));
        assert!(result.passing_modules.contains(&mn("good")));
        assert_eq!(result.aggregated_errors.len(), 0);
    }

    #[test]
    fn test_classify_modules_load_imports_eagerly() {
        let safety_map: SafetyMap = DashMap::new();
        let mut safety = ModuleSafety::new();
        safety.add_force_import_override(make_error(ErrorKind::ExecCall, "exec()", 0));
        safety_map.insert(mn("exec_mod"), SafetyResult::Ok(safety));

        let result = classify_modules(safety_map);
        assert!(result.load_imports_eagerly.contains(&mn("exec_mod")));
    }

    #[test]
    fn test_classify_modules_aggregated_errors() {
        let safety_map: SafetyMap = DashMap::new();

        let mut s1 = ModuleSafety::new();
        s1.add_error(make_error(ErrorKind::UnsafeFunctionCall, "f()", 0));
        safety_map.insert(mn("a"), SafetyResult::Ok(s1));

        let mut s2 = ModuleSafety::new();
        s2.add_error(make_error(ErrorKind::UnsafeFunctionCall, "f()", 10));
        safety_map.insert(mn("b"), SafetyResult::Ok(s2));

        let result = classify_modules(safety_map);
        let key = (
            ErrorKind::UnsafeFunctionCall,
            "f()".parse::<ErrorMetadata>().unwrap(),
        );
        assert_eq!(result.aggregated_errors[&key], 2);
    }

    // ---- build_lazy_eligible / cycle propagation tests ----

    #[test]
    fn test_shortest_chain_descends_through_an_import_cycle() {
        // `a` and `b` import each other on the way to `leaf`.
        let mut import_graph = ImportGraph::new();
        for m in ["consumer", "a", "b", "leaf"] {
            import_graph.graph.add_node(&mn(m));
        }
        import_graph.graph.add_edge(&mn("consumer"), &mn("a"));
        import_graph.graph.add_edge(&mn("a"), &mn("b"));
        import_graph.graph.add_edge(&mn("b"), &mn("a"));
        import_graph.graph.add_edge(&mn("b"), &mn("leaf"));

        let mut classified = ClassifiedModules {
            failing_modules: SmallSet::new(),
            passing_modules: SmallSet::new(),
            load_imports_eagerly: SmallSet::new(),
            implicit_imports: AHashMap::new(),
            aggregated_errors: AHashMap::new(),
            enters_chroot: false,
            ..Default::default()
        };
        for m in ["consumer", "a", "b", "leaf"] {
            classified.passing_modules.insert(mn(m));
        }
        classified
            .implicit_imports
            .insert(mn("consumer"), vec![mn("leaf")]);

        let lazy_eligible = build_lazy_eligible(
            &import_graph,
            &AHashMap::new(),
            &classified,
            &AHashMap::new(),
            &Vec::<Vec<ModuleName>>::new(),
        );

        for m in ["a", "b"] {
            assert!(
                lazy_eligible.get(&mn(m)).unwrap().contains(&mn("leaf")),
                "{m} is on the chain to leaf and should be guarded"
            );
        }
    }

    #[test]
    fn test_consumer_that_imports_the_target_guards_no_route() {
        // `consumer` imports `leaf` itself, so `route` needs no guard on its behalf.
        let mut import_graph = ImportGraph::new();
        for m in ["consumer", "route", "leaf"] {
            import_graph.graph.add_node(&mn(m));
        }
        import_graph.graph.add_edge(&mn("consumer"), &mn("leaf"));
        import_graph.graph.add_edge(&mn("consumer"), &mn("route"));
        import_graph.graph.add_edge(&mn("route"), &mn("leaf"));

        let mut classified = ClassifiedModules {
            failing_modules: SmallSet::new(),
            passing_modules: SmallSet::new(),
            load_imports_eagerly: SmallSet::new(),
            implicit_imports: AHashMap::new(),
            aggregated_errors: AHashMap::new(),
            enters_chroot: false,
            ..Default::default()
        };
        for m in ["consumer", "route", "leaf"] {
            classified.passing_modules.insert(mn(m));
        }
        classified
            .implicit_imports
            .insert(mn("consumer"), vec![mn("leaf")]);

        let lazy_eligible = build_lazy_eligible(
            &import_graph,
            &AHashMap::new(),
            &classified,
            &AHashMap::new(),
            &Vec::<Vec<ModuleName>>::new(),
        );

        assert!(
            lazy_eligible
                .get(&mn("leaf"))
                .unwrap()
                .contains(&mn("leaf")),
            "the target still guards itself so its first import is eager"
        );
        assert!(
            !lazy_eligible
                .get(&mn("route"))
                .unwrap()
                .contains(&mn("leaf")),
            "route is a second way in and should stay lazy"
        );
    }

    #[test]
    fn test_build_lazy_eligible_basic() {
        let mut import_graph = ImportGraph::new();
        import_graph.graph.add_node(&mn("safe"));
        import_graph.graph.add_node(&mn("unsafe_mod"));
        import_graph.graph.add_edge(&mn("safe"), &mn("unsafe_mod"));

        let mut classified = ClassifiedModules {
            failing_modules: SmallSet::new(),
            passing_modules: SmallSet::new(),
            load_imports_eagerly: SmallSet::new(),
            implicit_imports: AHashMap::new(),
            aggregated_errors: AHashMap::new(),
            enters_chroot: false,
            ..Default::default()
        };
        classified.passing_modules.insert(mn("safe"));
        classified.failing_modules.insert(mn("unsafe_mod"));

        let re_export_map = AHashMap::new();
        let all_cycles: Vec<Vec<ModuleName>> = vec![];
        let lazy_eligible = build_lazy_eligible(
            &import_graph,
            &AHashMap::new(),
            &classified,
            &re_export_map,
            &all_cycles,
        );

        let entry = lazy_eligible.get(&mn("safe")).unwrap();
        assert!(entry.contains(&mn("unsafe_mod")));
    }

    #[test]
    fn test_cycle_deps_propagate_to_children() {
        // Create a cycle: a -> b -> a
        // And a child module a.child that is passing
        let mut import_graph = ImportGraph::new();
        let a = mn("a");
        let b = mn("b");
        let a_child = mn("a.child");

        import_graph.graph.add_node(&a);
        import_graph.graph.add_node(&b);
        import_graph.graph.add_node(&a_child);
        import_graph.graph.add_edge(&a, &b);
        import_graph.graph.add_edge(&b, &a);

        let mut classified = ClassifiedModules {
            failing_modules: SmallSet::new(),
            passing_modules: SmallSet::new(),
            load_imports_eagerly: SmallSet::new(),
            implicit_imports: AHashMap::new(),
            aggregated_errors: AHashMap::new(),
            enters_chroot: false,
            ..Default::default()
        };
        classified.passing_modules.insert(a);
        classified.passing_modules.insert(b);
        classified.passing_modules.insert(a_child);

        let re_export_map = AHashMap::new();
        let all_cycles = vec![vec![a, b]];
        let lazy_eligible = build_lazy_eligible(
            &import_graph,
            &AHashMap::new(),
            &classified,
            &re_export_map,
            &all_cycles,
        );

        // a should have b as a cycle dep
        let a_deps = lazy_eligible.get(&a).unwrap();
        assert!(a_deps.contains(&b));

        // b should have a as a cycle dep
        let b_deps = lazy_eligible.get(&b).unwrap();
        assert!(b_deps.contains(&a));

        // a.child (child of cycle member a) should also get the cycle deps propagated
        let child_deps = lazy_eligible.get(&a_child).unwrap();
        assert!(child_deps.contains(&b));
    }

    #[test]
    fn test_cycle_deps_skip_self_edges() {
        let mut import_graph = ImportGraph::new();
        let a = mn("a");

        import_graph.graph.add_node(&a);
        import_graph.graph.add_edge(&a, &a);

        let mut classified = ClassifiedModules {
            failing_modules: SmallSet::new(),
            passing_modules: SmallSet::new(),
            load_imports_eagerly: SmallSet::new(),
            implicit_imports: AHashMap::new(),
            aggregated_errors: AHashMap::new(),
            enters_chroot: false,
            ..Default::default()
        };
        classified.passing_modules.insert(a);

        let re_export_map = AHashMap::new();
        let lazy_eligible = build_lazy_eligible(
            &import_graph,
            &AHashMap::new(),
            &classified,
            &re_export_map,
            &[vec![a]],
        );

        let deps = lazy_eligible.get(&a).unwrap();
        assert!(
            !deps.contains(&a),
            "a module should not list itself as a cycle dependency",
        );
    }

    #[test]
    fn test_side_effect_imports_do_not_observe_same_pass_updates() {
        let options = Options {
            sorted_output: true,
            ..Options::default()
        };
        let exports = Exports::empty();

        for iteration in 0..64 {
            let safety_map = SafetyMap::new();
            let mut import_graph = ImportGraph::new();
            let mut side_effect_imports: SideEffectMap = AHashMap::new();
            let mut chains = Vec::new();

            for chain_idx in 0..16 {
                let outer = mn(&format!("outer_{iteration}_{chain_idx}"));
                let middle = mn(&format!("middle_{iteration}_{chain_idx}"));
                let inner = mn(&format!("inner_{iteration}_{chain_idx}"));
                let leaf = mn(&format!("leaf_{iteration}_{chain_idx}"));

                import_graph.graph.add_node(&outer);
                import_graph.graph.add_node(&middle);
                import_graph.graph.add_node(&inner);
                import_graph.graph.add_node(&leaf);
                import_graph.graph.add_edge(&outer, &middle);
                import_graph.graph.add_edge(&middle, &inner);
                import_graph.graph.add_edge(&inner, &leaf);

                safety_map.insert(outer, SafetyResult::Ok(ModuleSafety::new()));
                safety_map.insert(middle, SafetyResult::Ok(ModuleSafety::new()));
                safety_map.insert(inner, SafetyResult::Ok(ModuleSafety::new()));

                let mut failing = ModuleSafety::new();
                failing.add_error(make_error(
                    ErrorKind::UnknownDecoratorCall,
                    "unknown-decorator-call",
                    chain_idx,
                ));
                safety_map.insert(leaf, SafetyResult::Ok(failing));

                side_effect_imports.insert(middle, [inner].into_iter().collect());
                side_effect_imports.insert(outer, [middle].into_iter().collect());
                chains.push((outer, middle, inner));
            }

            let analysis = LifeGuardAnalysis::from_whole_program(
                safety_map,
                import_graph,
                &exports,
                &side_effect_imports,
                &options,
            );

            for (outer, middle, inner) in chains {
                let middle_deps = analysis.output.lazy_eligible.get(&middle).unwrap();
                assert!(
                    middle_deps.contains(&inner),
                    "{middle} should be guarded by {inner}",
                );

                let outer_deps = analysis.output.lazy_eligible.get(&outer).unwrap();
                assert!(
                    !outer_deps.contains(&middle),
                    "{outer} should not observe side-effect deps added to {middle} during the same propagation pass",
                );
            }
        }
    }

    // ---- build_re_export_map tests ----

    fn attr(module: &str, name: &str) -> Attribute {
        Attribute::new(mn(module), name)
    }

    #[test]
    fn test_re_export_map_single_hop() {
        // A re-exports Foo from B, B is failing
        let mut exports = Exports::empty();
        exports.insert_re_export(attr("a", "Foo"), attr("b", "Foo"));

        let mut failing = SmallSet::new();
        failing.insert(mn("b"));

        let map = build_re_export_map(&exports, &failing);
        assert!(map[&mn("a")].contains(&mn("b")));
    }

    #[test]
    fn test_re_export_map_three_hops() {
        // A -> B -> C -> D, D is failing
        let mut exports = Exports::empty();
        exports.insert_re_export(attr("a", "Foo"), attr("b", "Foo"));
        exports.insert_re_export(attr("b", "Foo"), attr("c", "Foo"));
        exports.insert_re_export(attr("c", "Foo"), attr("d", "Foo"));

        let mut failing = SmallSet::new();
        failing.insert(mn("d"));

        let map = build_re_export_map(&exports, &failing);
        assert!(map[&mn("a")].contains(&mn("d")));
        assert!(map[&mn("b")].contains(&mn("d")));
        assert!(map[&mn("c")].contains(&mn("d")));
    }

    #[test]
    fn test_re_export_map_no_failing() {
        // A re-exports from B, but B is not failing
        let mut exports = Exports::empty();
        exports.insert_re_export(attr("a", "Foo"), attr("b", "Foo"));

        let failing = SmallSet::new();
        let map = build_re_export_map(&exports, &failing);
        assert!(map.is_empty());
    }

    #[test]
    fn test_re_export_map_cycle() {
        // A -> B -> A (cycle), A is failing
        let mut exports = Exports::empty();
        exports.insert_re_export(attr("a", "Foo"), attr("b", "Foo"));
        exports.insert_re_export(attr("b", "Foo"), attr("a", "Foo"));

        let mut failing = SmallSet::new();
        failing.insert(mn("a"));

        // Should not panic; cycle detection should handle this
        let map = build_re_export_map(&exports, &failing);
        // B re-exports from A which is failing — but the chain B->A->B is a cycle,
        // so resolve_transitive returns None and B is not in the map
        assert!(!map.contains_key(&mn("b")));
    }

    #[test]
    fn test_re_export_map_from_cache_three_hops() {
        let re_exports = vec![
            CachedReExport {
                exported_module: mn("a"),
                exported_attr: Name::new_static("Foo"),
                imported_module: mn("b"),
                imported_attr: Name::new_static("Foo"),
            },
            CachedReExport {
                exported_module: mn("b"),
                exported_attr: Name::new_static("Foo"),
                imported_module: mn("c"),
                imported_attr: Name::new_static("Foo"),
            },
            CachedReExport {
                exported_module: mn("c"),
                exported_attr: Name::new_static("Foo"),
                imported_module: mn("d"),
                imported_attr: Name::new_static("Foo"),
            },
        ];

        let mut failing = SmallSet::new();
        failing.insert(mn("d"));

        let map = build_re_export_map_from_cache(&re_exports, &failing);
        assert!(map[&mn("a")].contains(&mn("d")));
        assert!(map[&mn("b")].contains(&mn("d")));
        assert!(map[&mn("c")].contains(&mn("d")));
    }

    #[test]
    fn test_re_export_map_from_cache_cycle() {
        let re_exports = vec![
            CachedReExport {
                exported_module: mn("a"),
                exported_attr: Name::new_static("Foo"),
                imported_module: mn("b"),
                imported_attr: Name::new_static("Foo"),
            },
            CachedReExport {
                exported_module: mn("b"),
                exported_attr: Name::new_static("Foo"),
                imported_module: mn("a"),
                imported_attr: Name::new_static("Foo"),
            },
        ];

        let mut failing = SmallSet::new();
        failing.insert(mn("a"));

        let map = build_re_export_map_from_cache(&re_exports, &failing);
        assert!(!map.contains_key(&mn("b")));
    }

    #[test]
    fn test_re_export_map_from_cache_chain_into_cycle() {
        let re_export = |exported: &str, imported: &str| CachedReExport {
            exported_module: mn(exported),
            exported_attr: Name::new_static("Foo"),
            imported_module: mn(imported),
            imported_attr: Name::new_static("Foo"),
        };
        // `x` -> `a` <-> `b`; `y` -> `d`, which defines `Foo`.
        let re_exports = vec![
            re_export("x", "a"),
            re_export("a", "b"),
            re_export("b", "a"),
            re_export("y", "d"),
        ];
        let failing = [mn("a"), mn("b"), mn("d")].into_iter().collect();

        let map = build_re_export_map_from_cache(&re_exports, &failing);
        assert!(
            !map.contains_key(&mn("x")),
            "a chain that runs into a cycle has no source"
        );
        assert!(
            map[&mn("y")].contains(&mn("d")),
            "a chain off the cycle still resolves"
        );
    }

    // ---- get_report tests ----

    #[test]
    fn test_get_report_format() {
        let analysis = LifeGuardAnalysis {
            output: LifeGuardOutput::new(true),
            summary: AnalysisSummary {
                failing_modules: {
                    let mut s = SmallSet::new();
                    s.insert(mn("bad"));
                    s
                },
                passing_modules: {
                    let mut s = SmallSet::new();
                    s.insert(mn("good1"));
                    s.insert(mn("good2"));
                    s
                },
                aggregated_errors: {
                    let mut m = AHashMap::new();
                    m.insert(
                        (
                            ErrorKind::UnsafeFunctionCall,
                            "f()".parse::<ErrorMetadata>().unwrap(),
                        ),
                        3,
                    );
                    m
                },
            },
        };

        let report = analysis.get_report();
        assert!(report.contains("66.67 %"));
        assert!(report.contains("Num of failing files: 1"));
        assert!(report.contains("Num of passing files: 2"));
    }
}
