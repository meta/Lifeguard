/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The two phases that turn merged facts into final verdicts.
//!
//! [`ReduceWorkspace`] holds facts that are merged but unresolved, and
//! [`ResolvedCache`] holds them once cross-library resolution has run. The
//! transition consumes the workspace, which is what keeps the states apart.
//!
//! The `LibraryCache` methods here settle import edges against the merged
//! module set, clear errors the merge has verified, and discharge obligations
//! the map could not close. They stay private to this module so callers cannot
//! resolve a `LibraryCache` in place while retaining its unresolved type.

use std::iter;

use pyrefly_python::module_name::ModuleName;
use rayon::prelude::*;
use ruff_text_size::TextRange;
use tracing::debug;

use crate::cache::MergedConstructorCallees;
use crate::cache::artifact::CONSTRUCTOR_METHODS;
use crate::cache::artifact::CachedExports;
use crate::cache::artifact::CachedModule;
#[cfg(test)]
use crate::cache::artifact::CachedModuleSafety;
use crate::cache::artifact::CachedReExport;
use crate::cache::artifact::CachedReturnType;
use crate::cache::artifact::CachedSafety;
use crate::cache::artifact::LibraryCache;
use crate::cache::main_guard::drop_main_guarded;
use crate::cache::merge::ClassBases;
use crate::cache::merge::PartialDefinitions;
use crate::cache::merge::dedupe_implicit_imports;
use crate::cache::merge::fold_constructor_callees;
use crate::cache::merge::fold_metaclasses;
use crate::cache::merge::merge_class_properties;
use crate::cache::merge::retain_unverified_errors;
use crate::errors::ErrorKind;
use crate::errors::SafetyError;
use crate::hasher::AHashMap;
use crate::hasher::AHashSet;
use crate::hasher::HashMapExt;
use crate::hasher::HashSetExt;
use crate::hasher::union_larger;
use crate::imports::ImportGraph;
use crate::imports::resolve_to_known_module;
use crate::module_safety::FunctionSafety;
use crate::module_safety::FunctionSafetyInfo;
use crate::mro::ClassHierarchy;
use crate::mro::for_each_nearest;
use crate::names::enclosing_module;
use crate::project::METACLASS_CREATION_METHODS;
use crate::pyrefly::sys_info::PythonVersion;
use crate::resolution::NameSearch;
use crate::resolution::ResolutionOutcome;
use crate::resolution::WalkedBases;
use crate::resolution::binds_import;
use crate::resolution::resolve_program;
use crate::resolution::unknown_class_creation_errors;
use crate::resolution::unqualified_index_key;
use crate::runner::warn_unknown_main_module;
use crate::safety_resolver::DecoratorVerdictMap;
use crate::safety_resolver::InheritedVerdictMap;
use crate::safety_resolver::ReExportTargets;
use crate::safety_resolver::SafetyResolver;
use crate::safety_resolver::re_exports_bodiless;
use crate::safety_resolver::reexport_definition;
use crate::traits::ModuleNameExt;

/// One or more libraries merged into a single module universe, with the bundled
/// stub graph injected -- the input to cross-library resolution.
///
/// Holding this type means the facts are merged but *not* resolved.
/// [`Self::resolve`] consumes it, which is what keeps the two states apart.
pub struct ReduceWorkspace {
    cache: LibraryCache,
    graph_only_stubs: AHashSet<ModuleName>,
    artifact_module_count: usize,
    merged: MergedClassFacts,
}

/// Class facts folded together as dependency caches are consumed, so the
/// un-deduplicated concatenation of every dep's entries never exists.
///
/// This is reduce state, not artifact state: a cache read off disk has none of
/// it, and nothing here is ever written back out.
#[derive(Default)]
pub struct MergedClassFacts {
    pub(super) class_bases: ClassBases,
    pub(super) class_metaclasses: AHashMap<ModuleName, Vec<ModuleName>>,
    pub(super) constructor_callees: AHashMap<ModuleName, MergedConstructorCallees>,
    pub(super) partial: PartialDefinitions,
}

/// A reduce workspace after all cross-library semantic resolution has completed.
///
/// This intentionally retains the workspace's cache and stub facts: the
/// distinct type prevents output construction before `resolve` has consumed
/// the mutable workspace and completed semantic resolution.
pub struct ResolvedCache {
    cache: LibraryCache,
    graph_only_stubs: AHashSet<ModuleName>,
}

impl ReduceWorkspace {
    /// Wrap an already merged cache, the graph-only stubs injected into it, and
    /// whatever `merge_dep_caches` folded together on the way. Passing
    /// `MergedClassFacts::default()` is only correct when nothing was merged --
    /// otherwise the folded class facts are silently dropped.
    ///
    /// Only tests want this, so the public door is
    /// [`crate::test_lib::reduce_workspace_from_merged`]; this stays crate-private
    /// so no production caller can skip the stub-set invariant.
    pub(crate) fn from_merged(
        cache: LibraryCache,
        graph_only_stubs: AHashSet<ModuleName>,
        merged: MergedClassFacts,
    ) -> Self {
        let artifact_module_count = cache
            .modules
            .len()
            .checked_sub(graph_only_stubs.len())
            .expect("graph-only stub count should not exceed cached module count");
        Self {
            cache,
            graph_only_stubs,
            artifact_module_count,
            merged,
        }
    }

    /// Prepare a single serialized cache for reduction by injecting bundled stubs.
    pub fn single(cache: LibraryCache, python_version: PythonVersion) -> Self {
        Self::single_with(cache, python_version, MergedClassFacts::default())
    }

    /// `single`, for a cache whose dependencies have already been folded in.
    fn single_with(
        mut cache: LibraryCache,
        python_version: PythonVersion,
        merged: MergedClassFacts,
    ) -> Self {
        let artifact_module_count = cache.modules.len();
        let graph_only_stubs = cache.inject_bundled_stub_graph(python_version);
        Self {
            cache,
            graph_only_stubs,
            artifact_module_count,
            merged,
        }
    }

    /// Merge a nonempty set of serialized caches and inject bundled stubs.
    pub fn merge(
        mut caches: Vec<LibraryCache>,
        python_version: PythonVersion,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(!caches.is_empty(), "cannot reduce an empty cache set");
        let mut cache = caches.swap_remove(0);
        let merged = if caches.is_empty() {
            MergedClassFacts::default()
        } else {
            cache.merge_dep_caches(caches)
        };
        Ok(Self::single_with(cache, python_version, merged))
    }

    /// The bundled stubs injected as graph-only nodes when this workspace was
    /// built. They are part of the merged graph but carry no verdict.
    pub fn graph_only_stubs(&self) -> &AHashSet<ModuleName> {
        &self.graph_only_stubs
    }

    /// Return the total number of modules, including injected bundled stubs.
    pub fn module_count(&self) -> usize {
        self.cache.modules.len()
    }

    /// Return the number of modules contributed by serialized cache artifacts.
    pub fn artifact_module_count(&self) -> usize {
        self.artifact_module_count
    }

    /// [`crate::runner::warn_unknown_main_module`] against the modules the caches provide;
    /// a graph-only stub was never analyzed, so it does not count.
    pub fn warn_unknown_main_module(&self, main_module: Option<ModuleName>) {
        warn_unknown_main_module(main_module, |name| {
            !self.graph_only_stubs.contains(&name)
                && self.cache.modules.iter().any(|module| module.name == name)
        })
    }

    /// Drop what a `__main__` guard produced, for every module that is not the
    /// one the binary runs as `__main__`.
    ///
    /// Which module that is is known only here, which is why the map keeps the
    /// facts and the reduce discards them. What a guard produced, and what
    /// dropping it means for each kind of fact, is [`super::main_guard`]'s.
    fn apply_main_module(&mut self, main_module: Option<ModuleName>) {
        let Some(main_module) = main_module else {
            return;
        };
        self.cache
            .modules
            .par_iter_mut()
            .filter(|module| module.name != main_module)
            .for_each(|module| {
                drop_main_guarded(module);
            });
    }

    /// Resolve cross-library errors and consume the mutable reduce workspace.
    pub fn resolve(mut self, main_module: Option<ModuleName>) -> ResolvedCache {
        self.apply_main_module(main_module);
        self.cache
            .resolve_cross_library_errors(self.merged, &self.graph_only_stubs);
        ResolvedCache {
            cache: self.cache,
            graph_only_stubs: self.graph_only_stubs,
        }
    }
}

impl ResolvedCache {
    pub(crate) fn resolved_cache(&self) -> &LibraryCache {
        &self.cache
    }

    pub fn modules(&self) -> &[CachedModule] {
        &self.cache.modules
    }

    /// Convenience lookup for tests that inspect resolved cache contents.
    pub fn find_module(&self, name: ModuleName) -> Option<&CachedModule> {
        self.cache.modules.iter().find(|module| module.name == name)
    }

    pub(crate) fn graph_only_stubs(&self) -> &AHashSet<ModuleName> {
        &self.graph_only_stubs
    }

    pub(crate) fn re_exports(&self) -> &[CachedReExport] {
        &self.cache.exports.re_exports
    }

    pub(crate) fn package_definitions(&self) -> &[ModuleName] {
        &self.cache.package_definitions
    }

    pub(crate) fn build_import_graph(&self) -> ImportGraph {
        self.cache.to_import_graph()
    }
}

/// Drop re-exports and assigned aliases whose imported target is itself a module in
/// the merged program, mirroring `Exports::filter_module_re_exports` across libraries.
fn filter_module_re_exports(exports: &mut CachedExports, module_strs: &AHashMap<&str, ModuleName>) {
    let mut target = String::new();
    let mut targets_module = |re: &CachedReExport| {
        target.clear();
        if !re.imported_module.as_str().is_empty() {
            target.push_str(re.imported_module.as_str());
            target.push('.');
        }
        target.push_str(re.imported_attr.as_str());
        module_strs.contains_key(target.as_str())
    };
    exports.re_exports.retain(|re| !targets_module(re));
    exports.assigned_aliases.retain(|re| !targets_module(re));
}

/// Resolve `name` against the merged module set and, when it resolves to a module
/// other than `from`, add it to `imports` as a real edge. Self-edges are skipped
/// to mirror the whole-program builder's `try_add_edge` (which rejects them), so a
/// module resolving a missing or ambiguous submodule import to itself never
/// becomes its own dependency. Returns the resolved target — including a
/// self-resolution, which callers still record for cross-library error clearing —
/// or `None` when `name` does not resolve.
fn resolve_and_add_import_edge(
    imports: &mut AHashSet<ModuleName>,
    from: ModuleName,
    name: &ModuleName,
    module_names: &AHashSet<ModuleName>,
) -> Option<ModuleName> {
    let resolved = resolve_to_known_module(name, module_names)?;
    if resolved != from {
        imports.insert(resolved);
    }
    Some(resolved)
}

/// Where `name` is defined: the end of its re-export chain, or `name` itself.
fn resolve_reexported_name(
    name: ModuleName,
    module_names: &AHashSet<ModuleName>,
    reexport_targets: &ReExportTargets<'_>,
) -> ModuleName {
    let Some((module, local)) = enclosing_module(name.as_str(), |m| module_names.contains(m))
    else {
        return name;
    };
    match reexport_definition(reexport_targets, module, local) {
        (defining, defined) if (defining, defined) != (module, local) => {
            defining.append_str(defined)
        }
        _ => name,
    }
}

/// The merged facts a resolver is built from, threaded together so the two
/// `finalize_resolution` builds differ only in the module set they answer for.
struct ResolutionContext<'a> {
    /// Every module in the merge.
    module_names: &'a AHashSet<ModuleName>,
    /// Module -> the targets its missing and ambiguous imports newly resolved to.
    resolved_by_module: &'a AHashMap<ModuleName, AHashSet<ModuleName>>,
    func_safety_by_module: &'a AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    hierarchy: &'a ClassHierarchy,
    inherited: &'a InheritedVerdictMap<'a>,
    constructor_callees: &'a AHashMap<ModuleName, MergedConstructorCallees>,
    reexport_targets: &'a ReExportTargets<'a>,
    graph_only_stubs: &'a AHashSet<ModuleName>,
}

impl<'a> ResolutionContext<'a> {
    /// A resolver over `modules`, carrying the class facts every build shares.
    fn resolver(
        &self,
        modules: &'a AHashSet<ModuleName>,
        globally_safe: &'a AHashSet<String>,
    ) -> SafetyResolver<'a> {
        SafetyResolver::with_safe_index(modules, self.func_safety_by_module, globally_safe)
            .with_inherited(self.inherited)
            .with_constructor_callees(self.constructor_callees)
            .with_reexport_targets(self.reexport_targets)
            .with_graph_only_stubs(self.graph_only_stubs)
    }
}

/// Hops a re-export chain walk follows before giving up.
///
/// Bounded rather than run to a fixpoint: a malformed cache could describe a
/// re-export cycle, and walks run per candidate over every module in the build.
const MAX_REEXPORT_HOPS: usize = 8;

/// `name`, then each re-export or alias it stands for in turn, ending at the
/// definition or after [`MAX_REEXPORT_HOPS`] hops.
fn reexport_chain<'a>(
    name: ModuleName,
    reexport_targets: &'a ReExportTargets,
) -> impl Iterator<Item = ModuleName> + 'a {
    iter::successors(Some(name), |current| {
        let (module, attr) = current.split_attr()?;
        let &(next_module, next_attr) = reexport_targets.get(&(module, attr.as_str()))?;
        let next = next_module.append_str(next_attr);
        (next != *current).then_some(next)
    })
    .take(MAX_REEXPORT_HOPS + 1)
}

/// The class a call to `receiver` returns, following re-export aliases until a
/// recorded return type is found.
fn resolve_return_class(
    receiver: ModuleName,
    return_classes: &AHashMap<ModuleName, ModuleName>,
    reexport_targets: &ReExportTargets,
) -> Option<ModuleName> {
    reexport_chain(receiver, reexport_targets).find_map(|name| return_classes.get(&name).copied())
}

/// Where the re-export or alias `name` is defined, when it is one.
fn alias_definition(name: ModuleName, reexport_targets: &ReExportTargets) -> Option<ModuleName> {
    reexport_chain(name, reexport_targets)
        .last()
        .filter(|definition| *definition != name)
}

/// Whether `class` has a constructor verdict, which marks it as a class.
fn has_constructor_entry(
    class: ModuleName,
    func_safety: &AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
) -> bool {
    let Some((module, attr)) = class.split_attr() else {
        return false;
    };
    func_safety.get(&module).is_some_and(|fns| {
        CONSTRUCTOR_METHODS
            .iter()
            .any(|method| fns.contains_key(&format!("{attr}.{method}")))
    })
}

/// Point a candidate that calls an alias of a class at the class. Propagation
/// copies the class's entry to the alias but not its constructors, which are
/// what the candidate's arguments reach.
fn follow_candidate_aliases(
    modules: &mut [CachedModule],
    func_safety: &AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    reexport_targets: &ReExportTargets,
) {
    modules
        .par_iter_mut()
        .flat_map(|module| module.mutation_candidates.par_iter_mut())
        .filter(|candidate| !has_constructor_entry(candidate.callee, func_safety))
        .for_each(|candidate| {
            if let Some(class) = alias_definition(candidate.callee, reexport_targets)
                && has_constructor_entry(class, func_safety)
            {
                candidate.callee = class;
            }
        });
}

fn is_resolved_error_verified_safe(
    caller: ModuleName,
    error: &SafetyError,
    whole_program: &SafetyResolver,
    scoped: Option<&SafetyResolver>,
    promotion: &PromotionScope,
) -> bool {
    // A constructor call clears on the class's map-phase-recorded callees, which
    // are whole-program facts. Scoping that check to a module's newly resolved
    // imports would withhold it from every module that resolved nothing new.
    if let Some(cleared) = whole_program.recorded_constructor_clears(caller, error) {
        return cleared;
    }
    let qualified = unqualified_index_key(error.metadata.as_str()).is_none();
    // `UnsafeDecoratorCall` and unqualified callees use whole-program facts
    // Qualified `UnknownDecoratorCall` names an imported callee, so it stays scoped
    if error.kind == ErrorKind::UnsafeDecoratorCall || !qualified {
        return whole_program.is_error_verified_safe(error);
    }
    let unknown_call = matches!(
        error.kind,
        ErrorKind::UnknownFunctionCall | ErrorKind::UnknownDecoratorCall
    );
    let unsafe_call = matches!(
        error.kind,
        ErrorKind::UnsafeFunctionCall | ErrorKind::UnsafeMethodCall
    );
    if (unknown_call || unsafe_call)
        && let Some((module, local)) =
            whole_program.split_at_module(error.metadata.as_str().trim_end_matches("()"))
    {
        // A call through a re-export the map could not follow is left for the reduce,
        // even when the re-exporting module was resolved at map time.
        let deferred_reexport = unknown_call && whole_program.is_reexport(module, local);
        // Own-module callees verify against merged verdicts. A promoted one only
        // does when its promotion rests on this module's newly resolved imports.
        let own_callee = unsafe_call
            && module == caller
            && (!promotion.promoted.contains(&(module, local.to_owned()))
                || promotion.rests_on_resolved(caller, local, whole_program));
        if deferred_reexport || own_callee {
            return whole_program.is_error_verified_safe(error);
        }
    }
    scoped.is_some_and(|scoped| scoped.is_error_verified_safe(error))
}

/// What a promoted own-module callee may clear on: the reduce's promotions, and
/// the modules one caller newly resolved.
struct PromotionScope<'a> {
    promoted: &'a AHashSet<(ModuleName, String)>,
    func_safety_by_module: &'a AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    resolved: Option<&'a AHashSet<ModuleName>>,
}

impl PromotionScope<'_> {
    /// Whether every callee outside `caller` reached through `local`'s own-module
    /// missing-dep chain lies in a module `caller` newly resolved.
    fn rests_on_resolved(
        &self,
        caller: ModuleName,
        local: &str,
        resolver: &SafetyResolver,
    ) -> bool {
        let Some(functions) = self.func_safety_by_module.get(&caller) else {
            return false;
        };
        let mut seen = AHashSet::new();
        let mut stack = vec![local];
        while let Some(name) = stack.pop() {
            if !seen.insert(name) {
                continue;
            }
            let Some(info) = functions.get(name) else {
                return false;
            };
            for callee in &info.missing_dep_callees {
                match resolver.split_at_module(callee.as_str()) {
                    Some((module, own)) if module == caller => stack.push(own),
                    Some((module, _)) if self.resolved.is_some_and(|r| r.contains(&module)) => {}
                    _ => return false,
                }
            }
        }
        true
    }
}

impl LibraryCache {
    /// Resolve ambiguous imports: `from X import Y` where X was in the library
    /// but X.Y was not. If X.Y resolves to a module in the merged set, it's a
    /// submodule — add it as a real import edge.
    /// Returns a map of module → newly resolved targets for downstream error clearing.
    fn resolve_ambiguous_imports(
        &mut self,
        module_names: &AHashSet<ModuleName>,
    ) -> AHashMap<ModuleName, AHashSet<ModuleName>> {
        self.modules
            .par_iter_mut()
            .filter_map(|module| {
                let mut resolved = AHashSet::new();
                for ambiguous in module.ambiguous_imports.drain() {
                    if let Some(target) = resolve_and_add_import_edge(
                        &mut module.imports,
                        module.name,
                        &ambiguous,
                        module_names,
                    ) {
                        resolved.insert(target);
                    }
                }
                (!resolved.is_empty()).then_some((module.name, resolved))
            })
            .collect()
    }

    /// Clear verified errors without borrowing another caller's newly resolved imports
    fn finalize_resolution(&mut self, ctx: &ResolutionContext<'_>, outcome: &ResolutionOutcome) {
        // The map is built from the same facts `ctx.resolver` would use, and
        // hands out the whole-program resolver itself; the per-module scoped
        // resolvers below are over a different module set, so they cannot reach
        // its cache.
        let decorator_verdicts =
            DecoratorVerdictMap::new(ctx.module_names, ctx.func_safety_by_module);
        let whole_program = decorator_verdicts
            .resolver(&outcome.globally_safe)
            .with_inherited(ctx.inherited)
            .with_constructor_callees(ctx.constructor_callees)
            .with_reexport_targets(ctx.reexport_targets)
            .with_graph_only_stubs(ctx.graph_only_stubs);
        let promoted: AHashSet<(ModuleName, String)> = outcome.promoted.iter().cloned().collect();

        self.modules.par_iter_mut().for_each(|module| {
            let caller = module.name;
            let CachedSafety::Ok(ref mut safety) = module.safety else {
                return;
            };
            let resolved = ctx.resolved_by_module.get(&caller);
            let scoped = resolved.map(|resolved| ctx.resolver(resolved, &outcome.globally_safe));
            let promotion = PromotionScope {
                promoted: &promoted,
                func_safety_by_module: ctx.func_safety_by_module,
                resolved,
            };

            retain_unverified_errors(safety, |error| {
                is_resolved_error_verified_safe(
                    caller,
                    error,
                    &whole_program,
                    scoped.as_ref(),
                    &promotion,
                )
            });
        });
        debug!("{} functions promoted", outcome.promoted.len());
    }

    /// Turn recorded attribute accesses into errors where the merged facts now
    /// show the receiver's attribute is a property whose getter is not safe.
    ///
    /// This runs after `finalize_resolution` so the getter verdicts it reads are
    /// final and the errors it adds are not then considered for clearing.
    fn resolve_property_candidates(
        &mut self,
        ctx: &ResolutionContext<'_>,
        return_types: &[CachedReturnType],
        outcome: &ResolutionOutcome,
        class_properties: &AHashMap<ModuleName, AHashSet<String>>,
    ) {
        if class_properties.is_empty() {
            return;
        }
        let return_classes: AHashMap<ModuleName, ModuleName> = return_types
            .iter()
            .map(|rt| (rt.function, rt.class))
            .collect();
        // A candidate's receiver names whatever the caller imported, which may be
        // a re-export: `facade.make` where the return type was recorded against
        // `factory.make`. Looking up the alias alone misses, the candidate is
        // dropped, and dropping one is a false-safe -- no error is emitted for a
        // getter that is unsafe.
        let reexport_targets = ctx.reexport_targets;
        let resolver = SafetyResolver::with_safe_index(
            ctx.module_names,
            ctx.func_safety_by_module,
            &outcome.globally_safe,
        );

        self.modules.par_iter_mut().for_each(|module| {
            let candidates = std::mem::take(&mut module.property_candidates);
            let CachedSafety::Ok(ref mut safety) = module.safety else {
                return;
            };
            for candidate in candidates {
                let Some((receiver, attr)) = candidate.attribute.split_attr() else {
                    continue;
                };
                let read_as = resolve_return_class(receiver, &return_classes, reexport_targets)
                    .unwrap_or(receiver);
                let class_fqn = alias_definition(read_as, reexport_targets).unwrap_or(read_as);
                let definition = |class: &ModuleName| {
                    if class.as_str().starts_with("builtins.") {
                        return None;
                    }
                    let field = class.append_str(attr.as_str());
                    let member = resolver.split_at_module(field.as_str());
                    let verdict =
                        member.and_then(|(module, local)| resolver.own_verdict(&module, local));
                    let is_property = class_properties
                        .get(class)
                        .is_some_and(|properties| properties.contains(attr.as_str()));
                    if !is_property && verdict.is_none() {
                        return None;
                    }
                    let partial = member.is_some_and(|(module, local)| {
                        ctx.hierarchy.is_partial_member(&module, local)
                    });
                    Some((
                        is_property && verdict.is_some_and(|verdict| !verdict.is_safe()),
                        partial,
                    ))
                };
                let mut getter_unsafe = false;
                ctx.hierarchy.for_each_linearization(&class_fqn, |mro| {
                    if !getter_unsafe {
                        for_each_nearest(mro, definition, |found| {
                            getter_unsafe |= found.unwrap_or(false);
                        });
                    }
                });
                if getter_unsafe {
                    // Named as read, as whole-program names it.
                    safety.errors.push(SafetyError::new(
                        ErrorKind::UnsafeMethodCall,
                        format!("{}.{attr}", read_as.as_str()),
                        candidate.range,
                    ));
                }
            }
        });
    }

    /// Collect error names that can use the global unqualified fallback; qualified
    /// names resolve through module-specific safety maps instead.
    fn unqualified_error_names(&self) -> AHashSet<String> {
        self.modules
            .par_iter()
            .filter_map(|module| match &module.safety {
                CachedSafety::Ok(safety) => Some(safety),
                CachedSafety::AnalysisError { .. } => None,
            })
            .fold(AHashSet::new, |mut names, safety| {
                for error in &safety.errors {
                    let Some(name) = unqualified_index_key(error.metadata.as_str()) else {
                        continue;
                    };
                    if !names.contains(name) {
                        names.insert(name.to_owned());
                    }
                }
                names
            })
            .reduce(AHashSet::new, union_larger)
    }

    /// Mirrors the whole-program pass, which this library-by-library cache could not run.
    /// Errors for what module-scope `class` statements run: the metaclass's
    /// `__new__` and `__init__` and the nearest inherited `__init_subclass__`.
    /// Any of these may live in a library the map could not see; a callee the
    /// map already reported is not reported twice.
    fn apply_class_creations(
        &mut self,
        ctx: &ResolutionContext<'_>,
        class_metaclasses: &AHashMap<ModuleName, Vec<ModuleName>>,
    ) {
        let hierarchy = ctx.hierarchy;
        // `Some` only when `class` itself defines `method`, with whether only some of its
        // definitions do; inheritance is the caller's.
        let defined = |class: &ModuleName, method: &str| {
            let (module, local) =
                enclosing_module(class.as_str(), |m| ctx.module_names.contains(m))?;
            let key = format!("{local}.{method}");
            let verdict = ctx.func_safety_by_module.get(&module)?.get(&key)?.verdict;
            let partial = hierarchy.is_partial_member(&module, &key);
            Some((
                (module, format!("{}.{key}", module.as_str()), verdict),
                partial,
            ))
        };
        let mut metaclass_callees: AHashMap<ModuleName, Vec<_>> = AHashMap::new();
        for metaclass in class_metaclasses.values().flatten() {
            metaclass_callees.entry(*metaclass).or_insert_with(|| {
                let mut callees = Vec::new();
                hierarchy.for_each_linearization(metaclass, |metaclass_mro| {
                    for method in METACLASS_CREATION_METHODS {
                        let defines = |class: &ModuleName| defined(class, method);
                        for_each_nearest(metaclass_mro, defines, |found| callees.extend(found));
                    }
                });
                callees
            });
        }

        self.modules.par_iter_mut().for_each(|module| {
            let CachedSafety::Ok(ref mut safety) = module.safety else {
                return;
            };
            for candidate in &module.subclass_candidates {
                // A class defined differently in two libraries has an order for each, and
                // any of them may be the one that runs.
                let mut metaclasses = Vec::new();
                let mut init_subclass = Vec::new();
                hierarchy.for_each_linearization(&candidate.class, |class_mro| {
                    let declared = |class: &ModuleName| {
                        let metaclasses = class_metaclasses.get(class)?;
                        Some((metaclasses, hierarchy.partial_metaclasses.contains(class)))
                    };
                    for_each_nearest(class_mro, declared, |found| {
                        metaclasses.extend(found.into_iter().flatten());
                    });
                    let defines = |class: &ModuleName| defined(class, "__init_subclass__");
                    for_each_nearest(&class_mro[1..], defines, |found| {
                        init_subclass.extend(found);
                    });
                });
                metaclasses.sort_unstable();
                metaclasses.dedup();
                let callees = metaclasses
                    .into_iter()
                    .filter_map(|metaclass| metaclass_callees.get(metaclass))
                    .flatten()
                    .cloned()
                    .chain(init_subclass);

                for (owner, callee, verdict) in callees {
                    // `UnsafeIfImported` is non-blocking only in the module defining it.
                    let non_blocking = verdict.is_safe()
                        || (verdict == FunctionSafety::UnsafeIfImported && owner == module.name);
                    if non_blocking || safety.errors.iter().any(|e| e.metadata.as_str() == callee) {
                        continue;
                    }
                    let error =
                        SafetyError::new(ErrorKind::UnsafeFunctionCall, callee, candidate.range);
                    safety.errors.push(if candidate.from_main_guard {
                        error.from_main_guard()
                    } else {
                        error
                    });
                }
            }
        });
    }

    /// Unknown class creations per module, in `self.modules` order. Reads the import
    /// edges as the map phase recorded them, so it must run before import resolution.
    fn unknown_class_creations(
        &self,
        class_bases: &AHashMap<ModuleName, Vec<ModuleName>>,
        exports: &ReExportTargets<'_>,
        modules: &AHashSet<ModuleName>,
        graph_only_stubs: &AHashSet<ModuleName>,
    ) -> Vec<Vec<SafetyError>> {
        let by_name: AHashMap<ModuleName, &CachedModule> = self
            .modules
            .iter()
            .map(|module| (module.name, module))
            .collect();
        let imported_from: AHashSet<ModuleName> = exports
            .par_iter()
            .map(|(_, (module, _))| *module)
            .filter(|module| !modules.contains(module))
            .collect();
        self.modules
            .par_iter()
            .map(|module| {
                unknown_class_creation_errors(
                    &module.subclass_candidates,
                    |name| class_bases.get(name).map(Vec::as_slice),
                    |name| {
                        let (owner, attr) = name.as_str().rsplit_once('.')?;
                        let (target, attr) = exports.get(&(ModuleName::from_str(owner), attr))?;
                        Some(if attr.is_empty() {
                            *target
                        } else {
                            target.append_str(attr)
                        })
                    },
                    |name| {
                        if modules.contains(name) {
                            return Some(!graph_only_stubs.contains(name));
                        }
                        if imported_from.contains(name) {
                            return Some(false);
                        }
                        let (owner, attr) = name.as_str().rsplit_once('.')?;
                        let owner = by_name.get(&ModuleName::from_str(owner))?;
                        let imports = owner
                            .imports
                            .iter()
                            .chain(&owner.missing_imports)
                            .chain(&owner.ambiguous_imports);
                        binds_import(imports, attr).then_some(false)
                    },
                )
                .collect()
            })
            .collect()
    }

    fn apply_subclass_registrations(
        &mut self,
        class_bases: &AHashMap<ModuleName, Vec<ModuleName>>,
        unknown_class_creations: Vec<Vec<SafetyError>>,
        definition_of: impl Fn(ModuleName) -> ModuleName,
    ) {
        let mut walked = WalkedBases::default();
        let mut walker_imports: AHashMap<ModuleName, AHashSet<ModuleName>> = AHashMap::default();
        for module in &self.modules {
            if let CachedSafety::Ok(safety) = &module.safety
                && walked.record(module.name, &safety.force_imports_eager_overrides)
            {
                walker_imports.insert(module.name, module.imports.clone());
            }
        }
        let walked = walked.rename_bases(definition_of);
        self.modules
            .par_iter_mut()
            .zip(unknown_class_creations)
            .for_each(|(module, unknown)| {
                let candidates = std::mem::take(&mut module.subclass_candidates);
                if let CachedSafety::Ok(ref mut safety) = module.safety {
                    safety.errors.extend(unknown);
                    safety.errors.extend(walked.registration_errors(
                        module.name,
                        &candidates,
                        class_bases,
                        |walker, imported| {
                            walker_imports
                                .get(walker)
                                .is_some_and(|imports| imports.contains(imported))
                        },
                    ));
                }
            });
    }

    /// Resolve missing imports against the merged cache and selectively clear
    /// false errors using per-function safety verdicts.
    /// The implicit imports that name something their package binds at module scope.
    /// Sequential: the probe is a few milliseconds, less than waking the thread pool.
    fn package_bound_implicit_imports(
        &self,
        re_exports: &[CachedReExport],
    ) -> AHashSet<ModuleName> {
        let candidates: AHashSet<ModuleName> = self
            .modules
            .iter()
            .filter_map(|module| match &module.safety {
                CachedSafety::Ok(safety) => Some(&safety.implicit_imports),
                _ => None,
            })
            .flatten()
            .copied()
            .collect();
        let mut by_package_str: AHashMap<&str, AHashMap<&str, ModuleName>> = AHashMap::new();
        for candidate in &candidates {
            if let Some((package, attr)) = candidate.as_str().rsplit_once('.') {
                by_package_str
                    .entry(package)
                    .or_default()
                    .insert(attr, *candidate);
            }
        }
        // Interned once per package, so the scan below hashes pointers rather than strings.
        let by_package: AHashMap<ModuleName, AHashMap<&str, ModuleName>> = by_package_str
            .into_iter()
            .map(|(package, attrs)| (ModuleName::from_str(package), attrs))
            .collect();
        re_exports
            .iter()
            .filter_map(|r| {
                by_package
                    .get(&r.exported_module)?
                    .get(r.exported_attr.as_str())
                    .copied()
            })
            .chain(
                self.package_definitions
                    .iter()
                    .filter(|d| candidates.contains(d))
                    .copied(),
            )
            .collect()
    }

    fn resolve_cross_library_errors(
        &mut self,
        merged: MergedClassFacts,
        graph_only_stubs: &AHashSet<ModuleName>,
    ) {
        let module_names: AHashSet<ModuleName> = self.modules.iter().map(|m| m.name).collect();
        let module_strs: AHashMap<&str, ModuleName> =
            module_names.iter().map(|m| (m.as_str(), *m)).collect();
        filter_module_re_exports(&mut self.exports, &module_strs);

        let mut class_bases = merged.class_bases;
        class_bases.fold(std::mem::take(&mut self.class_bases));
        let mut class_metaclasses = merged.class_metaclasses;
        fold_metaclasses(
            &mut class_metaclasses,
            std::mem::take(&mut self.class_metaclasses),
        );
        let mut constructor_callees = merged.constructor_callees;
        fold_constructor_callees(
            &mut constructor_callees,
            std::mem::take(&mut self.constructor_callees),
        );
        let class_properties = merge_class_properties(std::mem::take(&mut self.class_properties));

        self.propagate_re_export_safety();

        // Taken so the borrowed alias index can outlive the `&mut self` calls
        // below; put back once resolution is done.
        let exports = std::mem::take(&mut self.exports);
        let reexport_targets: ReExportTargets<'_> = exports
            .re_exports
            .par_iter()
            .chain(&exports.assigned_aliases)
            .map(|re| {
                (
                    (re.exported_module, re.exported_attr.as_str()),
                    (re.imported_module, re.imported_attr.as_str()),
                )
            })
            .collect();
        // A base or metaclass this library named through another library's
        // re-export: the map could not follow it.
        let definition_of =
            |name: ModuleName| resolve_reexported_name(name, &module_names, &reexport_targets);
        let hierarchy = ClassHierarchy {
            partial_members: merged.partial.members,
            partial_metaclasses: merged.partial.metaclasses,
            ..class_bases.into_hierarchy(definition_of)
        };
        let class_bases = &hierarchy.bases;
        for metaclasses in class_metaclasses.values_mut() {
            for metaclass in metaclasses.iter_mut() {
                *metaclass = definition_of(*metaclass);
            }
            metaclasses.sort_unstable();
            metaclasses.dedup();
        }

        let unknown_class_creations = self.unknown_class_creations(
            class_bases,
            &reexport_targets,
            &module_names,
            graph_only_stubs,
        );
        let ambiguous_resolved = self.resolve_ambiguous_imports(&module_names);

        let mut func_safety_by_module: AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>> =
            self.modules
                .iter_mut()
                .map(|m| (m.name, std::mem::take(&mut m.function_safety)))
                .collect();

        // A library's map only sees its own packages' bindings; the merged cache has all of them.
        let package_bindings = self.package_bound_implicit_imports(&exports.re_exports);
        let inherited = InheritedVerdictMap::new(&hierarchy, &module_names, &func_safety_by_module);
        let resolved_by_module: AHashMap<ModuleName, AHashSet<ModuleName>> = self
            .modules
            .par_iter_mut()
            .filter_map(|module| {
                if let CachedSafety::Ok(ref mut safety) = module.safety {
                    dedupe_implicit_imports(&mut safety.implicit_imports);
                    if !package_bindings.is_empty() {
                        safety
                            .implicit_imports
                            .retain(|imp| !package_bindings.contains(imp));
                    }
                }

                let from_ambiguous = ambiguous_resolved.get(&module.name);

                if module.missing_imports.is_empty() && from_ambiguous.is_none() {
                    return None;
                }

                let mut still_missing: AHashSet<ModuleName> =
                    AHashSet::with_capacity(module.missing_imports.len());
                let mut resolved_modules: AHashSet<ModuleName> =
                    AHashSet::with_capacity(module.missing_imports.len());

                if let Some(from_ambiguous) = from_ambiguous {
                    resolved_modules.extend(from_ambiguous.iter().copied());
                }

                for missing in module.missing_imports.drain() {
                    match resolve_and_add_import_edge(
                        &mut module.imports,
                        module.name,
                        &missing,
                        &module_names,
                    ) {
                        Some(resolved) => {
                            resolved_modules.insert(resolved);
                        }
                        None => {
                            still_missing.insert(missing);
                        }
                    }
                }

                module.missing_imports = still_missing;

                let caller = module.name;
                if let CachedSafety::Ok(ref mut safety) = module.safety {
                    let resolver = SafetyResolver::new(&resolved_modules, &func_safety_by_module)
                        .with_inherited(&inherited)
                        .with_constructor_callees(&constructor_callees)
                        .with_reexport_targets(&reexport_targets)
                        .with_graph_only_stubs(graph_only_stubs);
                    // A recorded constructor callee outranks the class's
                    // aggregate verdict here too, or the error is gone before
                    // `finalize_resolution` ever sees it.
                    retain_unverified_errors(safety, |error| {
                        match resolver.recorded_constructor_clears(caller, error) {
                            Some(cleared) => cleared,
                            None => resolver.is_error_verified_safe(error),
                        }
                    });
                }

                Some((module.name, resolved_modules))
            })
            .collect();

        follow_candidate_aliases(&mut self.modules, &func_safety_by_module, &reexport_targets);
        let needed_unqualified = self.unqualified_error_names();
        let mut module_errors: AHashMap<ModuleName, Vec<(String, TextRange)>> = AHashMap::new();
        let outcome = resolve_program(
            &module_names,
            &mut func_safety_by_module,
            self.modules
                .iter()
                .map(|module| (module.name, module.mutation_candidates.as_slice())),
            self.modules
                .iter()
                .map(|module| (module.name, module.forwarded_params.as_slice())),
            needed_unqualified,
            NameSearch::ProbeStr(&module_strs),
            &|module, local| re_exports_bodiless(&reexport_targets, &module_names, module, local),
            |module_name, metadata, range| {
                module_errors
                    .entry(module_name)
                    .or_default()
                    .push((metadata, range));
            },
        );
        for module in &mut self.modules {
            let Some(errors) = module_errors.get(&module.name) else {
                continue;
            };
            if let CachedSafety::Ok(ref mut safety) = module.safety {
                safety.errors.extend(errors.iter().map(|(metadata, range)| {
                    SafetyError::new(ErrorKind::ImportedVarArgument, metadata.clone(), *range)
                }));
            }
        }
        let inherited = InheritedVerdictMap::new(&hierarchy, &module_names, &func_safety_by_module);
        let ctx = ResolutionContext {
            module_names: &module_names,
            resolved_by_module: &resolved_by_module,
            func_safety_by_module: &func_safety_by_module,
            hierarchy: &hierarchy,
            inherited: &inherited,
            constructor_callees: &constructor_callees,
            reexport_targets: &reexport_targets,
            graph_only_stubs,
        };
        self.apply_class_creations(&ctx, &class_metaclasses);
        self.apply_subclass_registrations(class_bases, unknown_class_creations, |base| {
            resolve_reexported_name(base, &module_names, &reexport_targets)
        });
        self.finalize_resolution(&ctx, &outcome);
        self.resolve_property_candidates(&ctx, &exports.return_types, &outcome, &class_properties);
        drop(reexport_targets);
        self.exports = exports;

        // Return the verdicts taken at the top; resolution needed them in one flat
        // map to do cross-module lookups while `self.modules` was borrowed mutably.
        for module in &mut self.modules {
            if let Some(fs) = func_safety_by_module.remove(&module.name) {
                module.function_safety = fs;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hop whose *imported* attribute contains the join separator. The key
    /// side never does -- an exported attr is one Python identifier -- but 11%
    /// of imported attrs on a large target do, so the name this rebuilds gets
    /// re-split on the next hop and must still land on the right key.
    #[test]
    fn resolve_return_class_follows_a_hop_whose_attr_contains_a_dot() {
        let m = ModuleName::from_str;
        let reexport_targets: AHashMap<(ModuleName, &str), (ModuleName, &str)> = [
            // facade.make -> factory.sub.make, joined from a dotted attr
            ((m("facade"), "make"), (m("factory"), "sub.make")),
            // the rebuilt name must re-split here, at its *last* dot
            ((m("factory.sub"), "make"), (m("real"), "Thing")),
        ]
        .into_iter()
        .collect();
        let return_classes: AHashMap<ModuleName, ModuleName> =
            [(m("real.Thing"), m("real.Widget"))].into_iter().collect();

        assert_eq!(
            resolve_return_class(m("facade.make"), &return_classes, &reexport_targets),
            Some(m("real.Widget")),
            "a dotted imported attr must not break the chain: the rebuilt name splits \
             at its last dot, which is exactly the key the exported side stored",
        );
    }

    #[test]
    fn reduce_workspace_rejects_empty_cache_set() {
        assert!(ReduceWorkspace::merge(Vec::new(), PythonVersion::default()).is_err());
    }

    #[test]
    #[should_panic(expected = "graph-only stub count should not exceed cached module count")]
    fn reduce_workspace_rejects_inconsistent_stub_count() {
        let cache = LibraryCache {
            modules: Vec::new(),
            exports: CachedExports::default(),
            ..Default::default()
        };
        let graph_only_stubs = AHashSet::from_iter([ModuleName::from_str("missing_stub")]);

        ReduceWorkspace::from_merged(cache, graph_only_stubs, MergedClassFacts::default());
    }

    #[test]
    fn mro_resolves_inherited_method_to_base_verdict() {
        let modules: AHashSet<ModuleName> =
            [ModuleName::from_str("base"), ModuleName::from_str("sub")]
                .into_iter()
                .collect();
        let mut by_module: AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>> =
            AHashMap::new();
        by_module.insert(
            ModuleName::from_str("base"),
            [(
                "Base.method".to_owned(),
                FunctionSafetyInfo::new(FunctionSafety::Safe),
            )]
            .into_iter()
            .collect(),
        );
        // `sub.Sub` inherits `method` from `base.Base`; it has no own entry.
        by_module.insert(ModuleName::from_str("sub"), AHashMap::new());
        let class_bases: AHashMap<ModuleName, Vec<ModuleName>> = [(
            ModuleName::from_str("sub.Sub"),
            vec![ModuleName::from_str("base.Base")],
        )]
        .into_iter()
        .collect();

        let class_bases = ClassHierarchy::from(class_bases);
        let inherited = InheritedVerdictMap::new(&class_bases, &modules, &by_module);
        let resolver = SafetyResolver::new(&modules, &by_module).with_inherited(&inherited);
        assert!(
            resolver.is_call_verified_safe("sub.Sub.method"),
            "an inherited method resolves to the defining base's Safe verdict via the MRO",
        );

        let no_mro = SafetyResolver::new(&modules, &by_module);
        assert!(
            !no_mro.is_call_verified_safe("sub.Sub.method"),
            "without MRO data an inherited method is not verified (no class fallback)",
        );
    }

    #[test]
    fn mro_own_unsafe_override_shadows_safe_base() {
        let modules: AHashSet<ModuleName> =
            [ModuleName::from_str("base"), ModuleName::from_str("sub")]
                .into_iter()
                .collect();
        let mut by_module: AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>> =
            AHashMap::new();
        by_module.insert(
            ModuleName::from_str("base"),
            [(
                "Base.method".to_owned(),
                FunctionSafetyInfo::new(FunctionSafety::Safe),
            )]
            .into_iter()
            .collect(),
        );
        // `sub.Sub` overrides the inherited `method` with an `Unsafe` one.
        by_module.insert(
            ModuleName::from_str("sub"),
            [(
                "Sub.method".to_owned(),
                FunctionSafetyInfo::new(FunctionSafety::Unsafe),
            )]
            .into_iter()
            .collect(),
        );
        let class_bases: AHashMap<ModuleName, Vec<ModuleName>> = [(
            ModuleName::from_str("sub.Sub"),
            vec![ModuleName::from_str("base.Base")],
        )]
        .into_iter()
        .collect();

        let class_bases = ClassHierarchy::from(class_bases);
        let inherited = InheritedVerdictMap::new(&class_bases, &modules, &by_module);
        let resolver = SafetyResolver::new(&modules, &by_module).with_inherited(&inherited);
        assert!(
            !resolver.is_call_verified_safe("sub.Sub.method"),
            "an own Unsafe override shadows the base's Safe verdict; the MRO must not be walked",
        );
    }

    #[test]
    fn mro_diamond_prefers_right_branch_override_over_shared_ancestor() {
        let module = ModuleName::from_str("m");
        let modules: AHashSet<ModuleName> = [module].into_iter().collect();
        let mut by_module: AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>> =
            AHashMap::new();
        by_module.insert(
            module,
            [
                (
                    "A.method".to_owned(),
                    FunctionSafetyInfo::new(FunctionSafety::Safe),
                ),
                (
                    "C.method".to_owned(),
                    FunctionSafetyInfo::new(FunctionSafety::Unsafe),
                ),
            ]
            .into_iter()
            .collect(),
        );
        // D(B, C); B(A); C(A). `method` is Safe on the shared ancestor A and
        // overridden Unsafe on the right branch C. C3 MRO of D is [D, B, C, A],
        // so D.method resolves to C (Unsafe); a depth-first walk would wrongly
        // reach A (Safe) first and clear the call.
        let class_bases: AHashMap<ModuleName, Vec<ModuleName>> = [
            (
                ModuleName::from_str("m.D"),
                vec![ModuleName::from_str("m.B"), ModuleName::from_str("m.C")],
            ),
            (
                ModuleName::from_str("m.B"),
                vec![ModuleName::from_str("m.A")],
            ),
            (
                ModuleName::from_str("m.C"),
                vec![ModuleName::from_str("m.A")],
            ),
        ]
        .into_iter()
        .collect();

        let class_bases = ClassHierarchy::from(class_bases);
        let inherited = InheritedVerdictMap::new(&class_bases, &modules, &by_module);
        let resolver = SafetyResolver::new(&modules, &by_module).with_inherited(&inherited);
        assert!(
            !resolver.is_call_verified_safe("m.D.method"),
            "diamond method resolves via C3 to the Unsafe right-branch override, not the Safe ancestor",
        );
    }

    #[test]
    fn every_module_with_new_evidence_is_processed() {
        let module_a = ModuleName::from_str("test.module_a");
        let module_b = ModuleName::from_str("test.module_b");
        let dep_a = ModuleName::from_str("dep_a");
        let dep_b = ModuleName::from_str("dep_b");

        let caller = |name: ModuleName, dep: ModuleName| CachedModule {
            safety: CachedSafety::Ok(CachedModuleSafety {
                errors: vec![SafetyError::new(
                    ErrorKind::UnknownFunctionCall,
                    format!("{}.helper()", dep.as_str()),
                    TextRange::default(),
                )],
                ..Default::default()
            }),
            missing_imports: [dep].into_iter().collect(),
            ..CachedModule::empty(name)
        };
        let dependency = |name: ModuleName| CachedModule {
            function_safety: [(
                "helper".to_owned(),
                FunctionSafetyInfo::new(FunctionSafety::Safe),
            )]
            .into_iter()
            .collect(),
            ..CachedModule::empty(name)
        };

        let mut cache = LibraryCache {
            modules: vec![
                caller(module_a, dep_a),
                caller(module_b, dep_b),
                dependency(dep_a),
                dependency(dep_b),
            ],
            exports: CachedExports::default(),
            ..Default::default()
        };

        cache.resolve_cross_library_errors(MergedClassFacts::default(), &AHashSet::default());

        assert!(
            cache.modules.iter().all(CachedModule::is_safe),
            "every module's verified error should be cleared, got {:?}",
            cache
                .modules
                .iter()
                .map(|m| (m.name.as_str(), m.is_safe()))
                .collect::<Vec<_>>(),
        );
    }

    #[test]
    fn own_module_callee_clears_without_new_imports() {
        // A call to the caller's own module verifies against the merged
        // verdicts, which carry this reduce's resolutions of the caller's own
        // functions: no newly resolved import is needed to clear it. An
        // external callee with no new evidence stays scoped and is kept.
        let module_m = ModuleName::from_str("test.module_m");
        let external = ModuleName::from_str("test.external");

        let caller = CachedModule {
            safety: CachedSafety::Ok(CachedModuleSafety {
                errors: vec![
                    SafetyError::new(
                        ErrorKind::UnsafeFunctionCall,
                        format!("{}.helper()", module_m.as_str()),
                        TextRange::default(),
                    ),
                    SafetyError::new(
                        ErrorKind::UnsafeFunctionCall,
                        format!("{}.helper()", external.as_str()),
                        TextRange::default(),
                    ),
                ],
                ..Default::default()
            }),
            function_safety: [(
                "helper".to_owned(),
                FunctionSafetyInfo::new(FunctionSafety::Safe),
            )]
            .into_iter()
            .collect(),
            ..CachedModule::empty(module_m)
        };
        let dependency = CachedModule {
            function_safety: [(
                "helper".to_owned(),
                FunctionSafetyInfo::new(FunctionSafety::Safe),
            )]
            .into_iter()
            .collect(),
            ..CachedModule::empty(external)
        };

        let mut cache = LibraryCache {
            modules: vec![caller, dependency],
            exports: CachedExports::default(),
            ..Default::default()
        };

        cache.resolve_cross_library_errors(MergedClassFacts::default(), &AHashSet::default());

        let errors = cache
            .modules
            .iter()
            .find(|m| m.name == module_m)
            .and_then(|m| match &m.safety {
                CachedSafety::Ok(safety) => Some(
                    safety
                        .errors
                        .iter()
                        .map(|e| e.metadata.as_str().to_owned())
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .expect("caller module should survive resolution");
        assert_eq!(
            errors,
            vec![format!("{}.helper()", external.as_str())],
            "own-module error should clear, external error should stay"
        );
    }

    #[test]
    fn unbound_own_module_callee_stays_scoped() {
        // An unbound callee never verifies against merged verdicts, even in
        // the caller's own module: only newly resolved imports re-bind it.
        let module_m = ModuleName::from_str("test.module_m");

        let caller = CachedModule {
            safety: CachedSafety::Ok(CachedModuleSafety {
                errors: vec![SafetyError::new(
                    ErrorKind::UnknownFunctionCall,
                    format!("{}.helper()", module_m.as_str()),
                    TextRange::default(),
                )],
                ..Default::default()
            }),
            function_safety: [(
                "helper".to_owned(),
                FunctionSafetyInfo::new(FunctionSafety::Safe),
            )]
            .into_iter()
            .collect(),
            ..CachedModule::empty(module_m)
        };

        let mut cache = LibraryCache {
            modules: vec![caller],
            exports: CachedExports::default(),
            ..Default::default()
        };

        cache.resolve_cross_library_errors(MergedClassFacts::default(), &AHashSet::default());

        assert!(
            !cache.modules.iter().all(CachedModule::is_safe),
            "unbound own-module error should stay without new imports"
        );
    }

    #[test]
    fn promoted_own_module_callee_clears_when_its_chain_stays_in_the_module() {
        // `run` was only blocked on `helper`, a function of the same module that
        // is safe: no other module's verdict was evidence, so nothing need resolve.
        let module_m = ModuleName::from_str("test.module_m");
        let caller = CachedModule {
            safety: CachedSafety::Ok(CachedModuleSafety {
                errors: vec![SafetyError::new(
                    ErrorKind::UnsafeFunctionCall,
                    format!("{}.run()", module_m.as_str()),
                    TextRange::default(),
                )],
                ..Default::default()
            }),
            function_safety: [
                (
                    "run".to_owned(),
                    FunctionSafetyInfo::unsafe_missing_dep(ModuleName::from_str(
                        "test.module_m.helper",
                    )),
                ),
                (
                    "helper".to_owned(),
                    FunctionSafetyInfo::new(FunctionSafety::Safe),
                ),
            ]
            .into_iter()
            .collect(),
            ..CachedModule::empty(module_m)
        };
        let mut cache = LibraryCache {
            modules: vec![caller],
            exports: CachedExports::default(),
            ..Default::default()
        };

        cache.resolve_cross_library_errors(MergedClassFacts::default(), &AHashSet::default());

        assert!(
            cache.modules.iter().all(CachedModule::is_safe),
            "a promotion resting only on the module's own safe functions should clear"
        );
    }

    #[test]
    fn promoted_own_module_callee_stays_scoped() {
        // A callee the reduce promoted verified against cross-module
        // evidence, so its callers stay scoped to newly resolved imports.
        let module_m = ModuleName::from_str("test.module_m");
        let dep = ModuleName::from_str("dep");

        let caller = CachedModule {
            safety: CachedSafety::Ok(CachedModuleSafety {
                errors: vec![SafetyError::new(
                    ErrorKind::UnsafeFunctionCall,
                    format!("{}.helper()", module_m.as_str()),
                    TextRange::default(),
                )],
                ..Default::default()
            }),
            function_safety: [(
                "helper".to_owned(),
                FunctionSafetyInfo::unsafe_missing_dep(ModuleName::from_str("dep.fn")),
            )]
            .into_iter()
            .collect(),
            ..CachedModule::empty(module_m)
        };
        let dependency = CachedModule {
            function_safety: [(
                "fn".to_owned(),
                FunctionSafetyInfo::new(FunctionSafety::Safe),
            )]
            .into_iter()
            .collect(),
            ..CachedModule::empty(dep)
        };

        let mut cache = LibraryCache {
            modules: vec![caller, dependency],
            exports: CachedExports::default(),
            ..Default::default()
        };

        cache.resolve_cross_library_errors(MergedClassFacts::default(), &AHashSet::default());

        let caller = cache
            .modules
            .iter()
            .find(|m| m.name == module_m)
            .expect("caller module should survive resolution");
        assert_eq!(
            caller
                .function_safety
                .get("helper")
                .map(|info| info.verdict),
            Some(FunctionSafety::Safe),
            "helper should have been promoted"
        );
        let CachedSafety::Ok(safety) = &caller.safety else {
            panic!("caller module should be analyzable");
        };
        assert_eq!(
            safety.errors.len(),
            1,
            "promoted-callee error should stay without new imports"
        );
    }
}
