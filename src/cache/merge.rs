/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Combining artifacts.
//!
//! One module can be compiled into several libraries, so a reduce over N caches
//! sees N records for it. This is where those records are coalesced, and where
//! records a library does not own are dropped. Nothing here resolves anything:
//! a merge answers "what do the caches jointly say", not "is it safe".

use std::collections::hash_map::Entry;
use std::hash::Hash;

use pyrefly_python::module_name::ModuleName;
use rayon::prelude::*;

use crate::cache::CachedModule;
use crate::cache::CachedModuleSafety;
use crate::cache::CachedReExport;
use crate::cache::CachedSafety;
use crate::cache::ConstructorCallees;
use crate::cache::LibraryCache;
use crate::cache::reduce::MergedClassFacts;
use crate::errors::SafetyError;
use crate::hasher::AHashMap;
use crate::hasher::AHashSet;
use crate::hasher::HashMapExt;
use crate::hasher::HashSetExt;
use crate::module_safety::FunctionSafetyInfo;
use crate::module_safety::SafetyResult;
use crate::mro::ClassHierarchy;
use crate::traits::ModuleNameExt;

impl LibraryCache {
    /// Propagate function_safety entries through re-exports and assigned aliases.
    /// If module B re-exports `foo` from module C, and C has
    /// function_safety["foo"] = Safe, then B should also get that entry.
    #[doc(hidden)]
    pub fn propagate_re_export_safety(&mut self) {
        let module_index: AHashMap<ModuleName, usize> = self
            .modules
            .iter()
            .enumerate()
            .map(|(i, m)| (m.name, i))
            .collect();

        // Worklist over the re-export edges: when an edge changes its
        // destination verdict, only edges reading from that destination can
        // need reprocessing. Merge is monotone, so this reaches the same
        // fixpoint as rescanning every edge each round while revisiting far
        // fewer. Edges are moved out so they can be read while `self.modules` is
        // mutated (disjoint fields), then restored at the end.
        let re_exports = std::mem::take(&mut self.exports.re_exports);
        let assigned_aliases = std::mem::take(&mut self.exports.assigned_aliases);
        let edges: Vec<&CachedReExport> = re_exports.iter().chain(&assigned_aliases).collect();

        // Maps a source `(module, attr)` to the edges that read from it.
        //
        // One entry per distinct source symbol (~4.8 edges/source).
        let mut dependents: AHashMap<(ModuleName, &str), Vec<u32>> =
            AHashMap::with_capacity(edges.len() / 4);
        for (i, re) in edges.iter().enumerate() {
            dependents
                .entry((re.imported_module, re.imported_attr.as_str()))
                .or_default()
                .push(i as u32);
        }

        let mut queued = vec![true; edges.len()];
        let mut worklist: Vec<u32> = (0..edges.len() as u32).collect();

        while let Some(i) = worklist.pop() {
            queued[i as usize] = false;
            let re = edges[i as usize];

            let Some(&src_idx) = module_index.get(&re.imported_module) else {
                continue;
            };
            let Some(&dst_idx) = module_index.get(&re.exported_module) else {
                continue;
            };

            // The re-exported symbol inherits the union of its source's concerns.
            // Cross-module edges borrow source and destination disjointly and merge
            // by reference; a rare self-re-export clones to avoid the aliasing.
            let dest_changed = if src_idx == dst_idx {
                let Some(safety) = self.modules[src_idx]
                    .function_safety
                    .get(re.imported_attr.as_str())
                    .cloned()
                else {
                    continue;
                };
                merge_function_safety_entry_ref(
                    &mut self.modules[dst_idx].function_safety,
                    &re.exported_attr,
                    &safety,
                )
            } else {
                let [src_mod, dst_mod] = self
                    .modules
                    .get_disjoint_mut([src_idx, dst_idx])
                    .expect("src_idx and dst_idx are distinct, in-bounds module indices");
                let Some(src_info) = src_mod.function_safety.get(re.imported_attr.as_str()) else {
                    continue;
                };
                merge_function_safety_entry_ref(
                    &mut dst_mod.function_safety,
                    &re.exported_attr,
                    src_info,
                )
            };

            // Only edges reading from this destination can now change; re-queue them.
            if dest_changed
                && let Some(deps) = dependents.get(&(re.exported_module, re.exported_attr.as_str()))
            {
                for &j in deps {
                    if !queued[j as usize] {
                        queued[j as usize] = true;
                        worklist.push(j);
                    }
                }
            }
        }

        // `dependents` and `edges` borrow the edges; drop them before moving them back.
        drop(dependents);
        drop(edges);
        self.exports.re_exports = re_exports;
        self.exports.assigned_aliases = assigned_aliases;
    }
}

impl LibraryCache {
    /// Merge dependency caches into this cache.
    /// When the same module appears in multiple caches (a .py file can belong
    /// to more than one python_library), module data is merged:
    /// - imports / side_effect_imports: union
    /// - missing_imports: intersection (only truly missing if unresolved everywhere)
    /// - safety: most conservative (most errors)
    pub fn merge_dep_caches(&mut self, dep_caches: Vec<LibraryCache>) -> MergedClassFacts {
        let caches: Vec<&LibraryCache> = std::iter::once(&*self).chain(&dep_caches).collect();
        let mut merged = MergedClassFacts {
            partial: partial_definitions(&caches),
            ..MergedClassFacts::default()
        };
        let extra_modules: usize = dep_caches.iter().map(|d| d.modules.len()).sum();
        self.modules.reserve(extra_modules);

        // Split each dep cache into its modules and its re-export batch.
        let mut re_export_batches: Vec<Vec<CachedReExport>> =
            Vec::with_capacity(dep_caches.len() + 1);
        re_export_batches.push(std::mem::take(&mut self.exports.re_exports));
        for dep in dep_caches {
            self.modules.extend(dep.modules);
            re_export_batches.push(dep.exports.re_exports);
            merged.class_bases.fold(dep.class_bases);
            fold_metaclasses(&mut merged.class_metaclasses, dep.class_metaclasses);
            fold_constructor_callees(&mut merged.constructor_callees, dep.constructor_callees);
            self.class_properties.extend(dep.class_properties);
            self.exports.return_types.extend(dep.exports.return_types);
            self.package_definitions.extend(dep.package_definitions);
            self.exports
                .assigned_aliases
                .extend(dep.exports.assigned_aliases);
        }

        // `sort_and_dedup` below keeps one record per exported `(module, attr)`.
        let total_re_exports = re_export_batches.iter().map(Vec::len).sum();
        let mut re_exports = Vec::with_capacity(total_re_exports);
        for batch in re_export_batches {
            re_exports.extend(batch);
        }
        self.exports.re_exports = re_exports;

        // The module sort+coalesce and the re-export sort are independent (disjoint
        // fields), so run them concurrently instead of back to back.
        let modules = &mut self.modules;
        let exports = &mut self.exports;
        rayon::join(
            || {
                modules.par_sort_by_key(|m| m.name);
                Self::merge_duplicate_modules(modules);
            },
            || exports.sort_and_dedup(),
        );

        merged
    }

    /// Merge consecutive modules with the same name (assumes sorted by name).
    fn merge_duplicate_modules(modules: &mut Vec<CachedModule>) {
        if modules.len() < 2 {
            return;
        }

        let mut write = 0;
        for read in 1..modules.len() {
            if modules[write].name == modules[read].name {
                let name = modules[read].name;
                let other = std::mem::replace(&mut modules[read], CachedModule::empty(name));
                modules[write].merge(other);
            } else {
                write += 1;
                if write != read {
                    modules.swap(write, read);
                }
            }
        }
        modules.truncate(write + 1);
    }
}

/// What only some definitions of a class declare, over the modules more than one cache has.
/// A record that only re-exports `Class` is not a definition.
#[derive(Default)]
pub(crate) struct PartialDefinitions {
    /// Module -> its `Class.member` keys.
    pub(crate) members: AHashMap<ModuleName, AHashSet<String>>,
    /// Classes only some definitions give a metaclass.
    pub(crate) metaclasses: AHashSet<ModuleName>,
}

/// One record's definition of a class: the members it gives it, and whether it names a metaclass.
#[derive(Default)]
struct ClassDefinition<'c> {
    members: AHashSet<&'c str>,
    metaclass: bool,
}

fn partial_definitions(caches: &[&LibraryCache]) -> PartialDefinitions {
    let mut module_records: AHashMap<ModuleName, usize> = AHashMap::new();
    for module in caches.iter().flat_map(|cache| &cache.modules) {
        *module_records.entry(module.name).or_default() += 1;
    }
    // Per module, each defining record's classes.
    let mut definitions: AHashMap<ModuleName, Vec<AHashMap<&str, ClassDefinition<'_>>>> =
        AHashMap::new();
    for cache in caches {
        let duplicated: AHashMap<&str, &CachedModule> = cache
            .modules
            .iter()
            .filter(|module| module_records[&module.name] > 1)
            .map(|module| (module.name.as_str(), module))
            .collect();
        if duplicated.is_empty() {
            continue;
        }
        let module_names: AHashSet<&str> = cache.modules.iter().map(|m| m.name.as_str()).collect();
        let with_metaclass: AHashSet<ModuleName> = cache
            .class_metaclasses
            .iter()
            .map(|(class, _)| *class)
            .collect();
        let mut classes: AHashMap<ModuleName, AHashMap<&str, ClassDefinition<'_>>> =
            AHashMap::new();
        for (class, _) in &cache.class_bases {
            if let Some((module, local)) = owning_module(class.as_str(), &module_names)
                && let Some(record) = duplicated.get(module)
            {
                let definition = classes
                    .entry(record.name)
                    .or_default()
                    .entry(local)
                    .or_default();
                definition.metaclass = with_metaclass.contains(class);
            }
        }
        for (module, mut defined) in classes {
            for key in duplicated[module.as_str()].function_safety.keys() {
                if let Some((class, member)) = key.rsplit_once('.')
                    && let Some(definition) = defined.get_mut(class)
                {
                    definition.members.insert(member);
                }
            }
            definitions.entry(module).or_default().push(defined);
        }
    }

    let mut partial = PartialDefinitions::default();
    for (module, defining) in definitions {
        let mut definers: AHashMap<&str, usize> = AHashMap::new();
        let mut metaclass_givers: AHashMap<&str, usize> = AHashMap::new();
        let mut givers: AHashMap<(&str, &str), usize> = AHashMap::new();
        for (&class, definition) in defining.iter().flatten() {
            *definers.entry(class).or_default() += 1;
            if definition.metaclass {
                *metaclass_givers.entry(class).or_default() += 1;
            }
            for &member in &definition.members {
                *givers.entry((class, member)).or_default() += 1;
            }
        }
        partial.metaclasses.extend(
            metaclass_givers
                .into_iter()
                .filter(|(class, n)| *n < definers[class])
                .map(|(class, _)| module.append_str(class)),
        );
        let members: AHashSet<String> = givers
            .into_iter()
            .filter(|((class, _), n)| *n < definers[class])
            .map(|((class, member), _)| format!("{class}.{member}"))
            .collect();
        if !members.is_empty() {
            partial.members.insert(module, members);
        }
    }
    partial
}

/// The longest prefix of `class` naming one of `modules`, and the class's name within it.
fn owning_module<'n>(class: &'n str, modules: &AHashSet<&str>) -> Option<(&'n str, &'n str)> {
    let mut end = class.len();
    while let Some(dot) = class[..end].rfind('.') {
        if modules.contains(&class[..dot]) {
            return Some((&class[..dot], &class[dot + 1..]));
        }
        end = dot;
    }
    None
}

/// Merge `incoming` into `fs[attr]`, inserting a clone if absent. Returns whether
/// the entry changed (so callers can decide whether to reprocess dependents).
/// Borrows `incoming` so the caller need not clone it before a merge that only
/// updates an existing entry (the common re-processing case).
pub(super) fn merge_function_safety_entry_ref(
    fs: &mut AHashMap<String, FunctionSafetyInfo>,
    attr: &str,
    incoming: &FunctionSafetyInfo,
) -> bool {
    match fs.get_mut(attr) {
        Some(existing) => existing.merge_ref(incoming),
        None => {
            fs.insert(attr.to_owned(), incoming.clone());
            true
        }
    }
}
#[doc(hidden)]
/// Keep cached implicit import guards exact. Unlike missing import graph edges,
/// these output values name the submodule access that must be loaded eagerly.
pub fn dedupe_implicit_imports(implicit_imports: &mut Vec<ModuleName>) {
    let mut seen = AHashSet::with_capacity(implicit_imports.len());
    implicit_imports.retain(|imp| seen.insert(*imp));
}
impl CachedModule {
    /// Merge another CachedModule (same name) into this one.
    pub(crate) fn merge(&mut self, other: CachedModule) {
        // Named exhaustively so that a new fact on `CachedModule` is a compile
        // error until it has a merge strategy added.
        let CachedModule {
            name: _,
            safety,
            imports,
            missing_imports,
            ambiguous_imports,
            side_effect_imports,
            function_safety,
            mutation_candidates,
            property_candidates,
            subclass_candidates,
            forwarded_params,
            main_guard,
        } = other;

        self.imports.extend(imports);
        self.missing_imports.retain(|m| missing_imports.contains(m));
        self.main_guard.merge(main_guard);
        self.ambiguous_imports.extend(ambiguous_imports);
        self.side_effect_imports.extend(side_effect_imports);
        self.safety.merge(safety);
        for (name, info) in function_safety {
            match self.function_safety.entry(name) {
                Entry::Occupied(mut entry) => {
                    entry.get_mut().merge(info);
                }
                Entry::Vacant(entry) => {
                    entry.insert(info);
                }
            }
        }
        self.mutation_candidates.extend(mutation_candidates);
        self.mutation_candidates.sort_unstable();
        self.mutation_candidates.dedup();
        self.forwarded_params.extend(forwarded_params);
        self.forwarded_params.sort_unstable();
        self.forwarded_params.dedup();
        self.property_candidates.extend(property_candidates);
        self.property_candidates.sort_unstable();
        self.property_candidates.dedup();
        self.subclass_candidates.extend(subclass_candidates);
        self.subclass_candidates.sort_unstable();
        self.subclass_candidates.dedup();
    }
}

/// Append the items of `other` that `target` does not already hold, in order.
fn extend_deduped<T: Eq + Hash>(target: &mut Vec<T>, other: Vec<T>) {
    // A set of `&T` borrows `target`, so decide first and append second. Hashes
    // as keys would drop a collision; owned keys would clone every element.
    let mut seen: AHashSet<&T> = target.iter().collect();
    let keep: Vec<bool> = other.iter().map(|item| seen.insert(item)).collect();
    drop(seen);
    target.extend(
        other
            .into_iter()
            .zip(keep)
            .filter_map(|(item, keep)| keep.then_some(item)),
    );
}

impl CachedSafety {
    /// Merge another safety result, keeping the more conservative outcome.
    /// AnalysisError always wins. Between two Ok results, keep the union of errors.
    pub(crate) fn merge(&mut self, other: CachedSafety) {
        match (&mut *self, other) {
            // AnalysisError is the most conservative — keep it, and the smaller message
            (
                CachedSafety::AnalysisError { message },
                CachedSafety::AnalysisError { message: other },
            ) => {
                if other < *message {
                    *message = other;
                }
            }
            (CachedSafety::AnalysisError { .. }, _) => {}
            (_, other @ CachedSafety::AnalysisError { .. }) => *self = other,
            // Both Ok: merge errors and overrides
            (CachedSafety::Ok(this), CachedSafety::Ok(other)) => {
                merge_errors(&mut this.errors, other.errors);
                merge_errors(
                    &mut this.force_imports_eager_overrides,
                    other.force_imports_eager_overrides,
                );

                this.implicit_imports.extend(other.implicit_imports);
                this.implicit_imports.sort();
                this.implicit_imports.dedup();
                this.is_thrift_generated &= other.is_thrift_generated;
            }
        }
    }

    pub(crate) fn from_safety_result(result: &SafetyResult) -> Self {
        match result {
            SafetyResult::Ok(safety) => CachedSafety::Ok(CachedModuleSafety {
                errors: safety.errors.clone(),
                force_imports_eager_overrides: safety.force_imports_eager_overrides.clone(),
                implicit_imports: {
                    let mut v = safety.implicit_imports.clone();
                    v.sort();
                    v
                },
                is_thrift_generated: safety.is_thrift_generated,
            }),
            SafetyResult::AnalysisError(e) => CachedSafety::AnalysisError {
                message: e.to_string(),
            },
        }
    }
}
pub(crate) fn merge_errors(target: &mut Vec<SafetyError>, other: Vec<SafetyError>) {
    target.extend(other);
    target.sort();
    target.dedup();
}

/// Drop errors on `safety` that `is_verified_safe` confirms are safe, leaving
/// the rest. Returns whether any error was removed.
pub(super) fn retain_unverified_errors(
    safety: &mut CachedModuleSafety,
    mut is_verified_safe: impl FnMut(&SafetyError) -> bool,
) -> bool {
    let before = safety.errors.len();
    safety
        .errors
        .retain(|e| !e.kind.could_be_caused_by_missing_import() || !is_verified_safe(e));
    safety.errors.len() < before
}
/// `(class FQN, bases)` pairs folded across libraries (e.g. a stub and the real module,
/// or overlapping targets).
#[derive(Default)]
pub(crate) struct ClassBases {
    /// The first list recorded for each class.
    first: AHashMap<ModuleName, Vec<ModuleName>>,
    /// Every distinct list of a class recorded with more than one.
    conflicts: AHashMap<ModuleName, Vec<Vec<ModuleName>>>,
}

impl ClassBases {
    pub(super) fn fold(&mut self, entries: Vec<(ModuleName, Vec<ModuleName>)>) {
        self.first.reserve(entries.len());
        for (class_fqn, bases) in entries {
            match self.first.entry(class_fqn) {
                Entry::Vacant(slot) => {
                    slot.insert(bases);
                }
                Entry::Occupied(slot) => {
                    if *slot.get() != bases {
                        self.conflicts
                            .entry(class_fqn)
                            .or_insert_with(|| vec![slot.get().clone()])
                            .push(bases);
                    }
                }
            }
        }
    }

    /// Builds the merged hierarchy, renaming each base to its definition (`definition_of`).
    /// A class recorded with several distinct base lists gets their union as its bases (longest
    /// list first, ties in sorted order) and keeps every list as a variant, so the result does
    /// not depend on the order the libraries were folded in.
    pub(super) fn into_hierarchy(
        self,
        definition_of: impl Fn(ModuleName) -> ModuleName,
    ) -> ClassHierarchy {
        let rename = |bases: &mut Vec<ModuleName>| {
            let mut renamed = false;
            for base in bases.iter_mut() {
                let definition = definition_of(*base);
                renamed |= definition != *base;
                *base = definition;
            }
            // Two libraries can name one base through different re-exports.
            if renamed {
                let mut seen = AHashSet::default();
                bases.retain(|base| seen.insert(*base));
            }
        };
        let Self {
            first: mut bases,
            conflicts,
        } = self;
        bases.values_mut().for_each(rename);
        let mut variants = AHashMap::default();
        for (class_fqn, mut lists) in conflicts {
            lists.iter_mut().for_each(rename);
            lists.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            lists.dedup();
            let mut union: Vec<ModuleName> = Vec::new();
            for list in &lists {
                extend_deduped(&mut union, list.clone());
            }
            bases.insert(class_fqn, union);
            if lists.len() > 1 {
                variants.insert(class_fqn, lists);
            }
        }
        ClassHierarchy {
            bases,
            variants,
            ..ClassHierarchy::default()
        }
    }
}

/// Fold one library's `(class FQN, metaclass)` pairs, keeping every metaclass a class
/// was recorded with: two files can define one class differently.
pub(super) fn fold_metaclasses(
    merged: &mut AHashMap<ModuleName, Vec<ModuleName>>,
    entries: Vec<(ModuleName, ModuleName)>,
) {
    for (class_fqn, metaclass) in entries {
        merged.entry(class_fqn).or_default().push(metaclass);
    }
}

/// Fold one library's constructor-callee records into a lookup map, unioning any
/// class recorded by more than one library.
pub(super) fn fold_constructor_callees(
    merged: &mut AHashMap<ModuleName, ConstructorCallees>,
    entries: Vec<(ModuleName, ConstructorCallees)>,
) {
    for (class_fqn, recorded) in entries {
        match merged.entry(class_fqn) {
            Entry::Occupied(mut slot) => {
                let combined = std::mem::take(slot.get_mut()).merged_with(recorded);
                if combined.is_empty() {
                    slot.remove();
                } else {
                    slot.insert(combined);
                }
            }
            Entry::Vacant(slot) => {
                if !recorded.is_empty() {
                    slot.insert(recorded);
                }
            }
        }
    }
}
/// Fold accumulated `(class FQN, property names)` pairs into a lookup set,
/// unioning FQNs contributed by more than one library (e.g. a stub and the real
/// module).
pub(super) fn merge_class_properties(
    entries: Vec<(ModuleName, Vec<String>)>,
) -> AHashMap<ModuleName, AHashSet<String>> {
    let mut merged: AHashMap<ModuleName, AHashSet<String>> = AHashMap::with_capacity(entries.len());
    for (class_fqn, properties) in entries {
        merged.entry(class_fqn).or_default().extend(properties);
    }
    merged
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::effects::ArgSlot;
    use crate::module_safety::ForwardedParam;
    use crate::module_safety::FunctionSafety;
    use crate::module_safety::ParamPosition;

    fn forwarded(function: &str, param: &str, callee: &str) -> ForwardedParam {
        ForwardedParam {
            function: ModuleName::from_str(function),
            param: ModuleName::from_str(param),
            position: ParamPosition::Positional(0),
            callee: ModuleName::from_str(callee),
            slot: ArgSlot::Positional(0),
            arg_offset: 0,
            from_main_guard: false,
        }
    }

    /// Two libraries can each hold a copy of the same module; keeping only the
    /// receiver's loses the hop a dropped record would have completed.
    #[test]
    fn two_analysis_errors_keep_the_smaller_message_in_either_order() {
        let failed = |message: &str| CachedSafety::AnalysisError {
            message: message.to_owned(),
        };
        for (first, second) in [("a", "b"), ("b", "a")] {
            let mut merged = failed(first);
            merged.merge(failed(second));
            assert!(
                matches!(&merged, CachedSafety::AnalysisError { message } if message == "a"),
                "merging {first:?} with {second:?} should keep \"a\""
            );
        }
    }

    #[test]
    fn merge_keeps_both_copies_forwarded_params() {
        let name = ModuleName::from_str("pkg.mod");
        let mine = forwarded("forward", "y", "other.sink");
        let theirs = forwarded("relay", "z", "other.drain");

        let mut source = CachedModule::empty(name);
        // `mine` appears on both sides, so this pins the dedup as well as the merge.
        source.forwarded_params = vec![mine.clone(), theirs.clone()];

        let mut merged = CachedModule::empty(name);
        merged.forwarded_params = vec![mine.clone()];
        merged.merge(source);

        let names: Vec<&str> = merged
            .forwarded_params
            .iter()
            .map(|f| f.function.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["forward", "relay"],
            "both copies' records survive, deduplicated, in first-seen order",
        );
    }

    #[test]
    fn merge_class_bases_unions_duplicate_class_fqns() {
        let c = ModuleName::from_str("pkg.mod.C");
        let base_a = ModuleName::from_str("pkg.mod.A");
        let base_b = ModuleName::from_str("pkg.mod.B");

        // Two libraries contribute `pkg.mod.C`: a duplicate base and a new one.
        for (first, second) in [
            (vec![base_a], vec![base_b, base_a]),
            (vec![base_b, base_a], vec![base_a]),
        ] {
            let mut bases = ClassBases::default();
            bases.fold(vec![(c, first)]);
            bases.fold(vec![(c, second)]);

            let hierarchy = bases.into_hierarchy(|base| base);
            assert_eq!(
                hierarchy.bases.get(&c),
                Some(&vec![base_b, base_a]),
                "duplicate FQN base lists union longest first, in either fold order",
            );
            assert_eq!(
                hierarchy.variants.get(&c),
                Some(&vec![vec![base_b, base_a], vec![base_a]]),
                "each list is kept for the lookups that take the nearest definition",
            );
        }
    }

    /// One library shipping `module` with `classes` (those in `with_metaclass` naming a
    /// metaclass) and the function keys `keys`.
    fn library(
        module: &str,
        classes: &[&str],
        with_metaclass: &[&str],
        keys: &[&str],
    ) -> LibraryCache {
        let mut record = CachedModule::empty(ModuleName::from_str(module));
        record.function_safety = keys
            .iter()
            .map(|key| {
                (
                    key.to_string(),
                    FunctionSafetyInfo::new(FunctionSafety::Safe),
                )
            })
            .collect();
        LibraryCache {
            modules: vec![record],
            class_bases: classes
                .iter()
                .map(|c| (ModuleName::from_str(c), vec![]))
                .collect(),
            class_metaclasses: with_metaclass
                .iter()
                .map(|c| (ModuleName::from_str(c), ModuleName::from_str("meta.Quiet")))
                .collect(),
            ..LibraryCache::default()
        }
    }

    #[test]
    fn only_records_defining_a_class_decide_its_partial_members() {
        let overriding = library("pkg", &["pkg.Base"], &[], &["Base.setup"]);
        let inheriting = library("pkg", &["pkg.Base"], &[], &[]);
        let re_exporting = library("pkg", &[], &[], &[]);

        assert!(
            partial_definitions(&[&overriding, &overriding, &re_exporting])
                .members
                .is_empty(),
            "a record re-exporting `Base` does not define a `Base` that could lack `setup`"
        );
        assert_eq!(
            partial_definitions(&[&re_exporting, &inheriting, &overriding]).members,
            AHashMap::from_iter([(
                ModuleName::from_str("pkg"),
                AHashSet::from_iter(["Base.setup".to_owned()])
            )]),
            "one `Base` overrides `setup` and the other inherits it, in any order"
        );
        let other = library("other", &["other.Base"], &[], &[]);
        assert!(
            partial_definitions(&[&overriding, &other])
                .members
                .is_empty(),
            "a class of the same name in another module is another class"
        );
    }

    #[test]
    fn only_records_defining_a_class_decide_its_partial_metaclass() {
        let declaring = library(
            "pkg",
            &["pkg.Base", "pkg.Once"],
            &["pkg.Base", "pkg.Once"],
            &[],
        );
        let inheriting = library("pkg", &["pkg.Base"], &[], &[]);
        let re_exporting = library("pkg", &[], &[], &[]);

        assert_eq!(
            partial_definitions(&[&inheriting, &re_exporting, &declaring]).metaclasses,
            AHashSet::from_iter([ModuleName::from_str("pkg.Base")]),
            "one `Base` names a metaclass and the other does not; `Once` has one definition"
        );
        assert!(
            partial_definitions(&[&declaring, &re_exporting])
                .metaclasses
                .is_empty(),
            "a record re-exporting `Base` does not define a `Base` that could lack a metaclass"
        );
    }

    #[test]
    fn extend_deduped_appends_novel_items_in_order() {
        let mut target = vec![3, 1, 2];
        extend_deduped(&mut target, vec![2, 4, 1, 4, 5]);
        assert_eq!(
            target,
            vec![3, 1, 2, 4, 5],
            "only items absent from target are appended, in the order `other` gave them",
        );
    }

    #[test]
    fn extend_deduped_leaves_existing_duplicates_alone() {
        // `target` is appended to, never rebuilt: deduping it would drop a
        // candidate the caller recorded, changing per-call-site multiplicity.
        let mut target = vec![1, 1, 2];
        extend_deduped(&mut target, vec![2, 3]);
        assert_eq!(target, vec![1, 1, 2, 3], "pre-existing duplicates survive");

        let mut untouched = vec![5, 5];
        extend_deduped(&mut untouched, vec![]);
        assert_eq!(untouched, vec![5, 5], "an empty `other` changes nothing");
    }
}
