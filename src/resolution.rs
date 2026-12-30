/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use pyrefly_python::module_name::ModuleName;
use rayon::prelude::*;
use ruff_text_size::TextRange;

use crate::cache::CONSTRUCTOR_METHODS;
use crate::effects::ArgSlot;
use crate::effects::ImportedArgs;
use crate::effects::MAX_ARGS;
use crate::errors::ErrorKind;
use crate::errors::SafetyError;
use crate::hasher::AHashMap;
use crate::hasher::AHashSet;
use crate::hasher::HashSetExt;
use crate::hasher::union_larger;
use crate::module_safety::ForwardedParam;
use crate::module_safety::FunctionSafety;
use crate::module_safety::FunctionSafetyInfo;
use crate::module_safety::MutatedParam;
use crate::module_safety::MutationCandidate;
use crate::module_safety::MutationCandidateSite;
use crate::module_safety::SubclassCandidate;
use crate::names::enclosing_module;
use crate::names::enclosing_module_str;
use crate::traits::ModuleNameExt;

pub(crate) struct ResolutionOutcome {
    pub promoted: Vec<(ModuleName, String)>,
    pub globally_safe: AHashSet<String>,
}

/// The name an error contributes to the promotion index, or `None` if it
/// contributes nothing.
///
/// Only a bare name is indexed: a qualified one resolves through its module's
/// safety map instead, so putting it in the global index would let a same-named
/// function in an unrelated module clear it. The trailing `()` is stripped
/// because error metadata renders a call as `pkg.mod.f()` while the index is
/// keyed on the name alone; metadata that is already a plain name passes
/// through untouched.
pub(crate) fn unqualified_index_key(metadata: &str) -> Option<&str> {
    let name = metadata.trim_end_matches("()");
    (!name.contains('.')).then_some(name)
}

/// An error for each candidate inheriting, through re-exports, from an attribute of an
/// instance: `pool.Base` hides whatever class-creation hook its factory installs.
///
/// `bases` is `Some` for every known class, leaves included. `module_kind` is `Some` for
/// every known module, `true` only for analyzed source. A name something imports from, or
/// its owner binds by import ([`binds_import`]), counts as a stub module, so native
/// extensions and modules missing from the source DB are not instances.
pub(crate) fn unknown_class_creation_errors<'a>(
    candidates: &'a [SubclassCandidate],
    bases: impl Fn(&ModuleName) -> Option<&'a [ModuleName]> + 'a,
    alias: impl Fn(&ModuleName) -> Option<ModuleName> + 'a,
    module_kind: impl Fn(&ModuleName) -> Option<bool> + 'a,
) -> impl Iterator<Item = SafetyError> + 'a {
    let mut seen = AHashSet::new();
    let mut stack = Vec::new();
    candidates.iter().filter_map(move |candidate| {
        seen.clear();
        stack.clear();
        stack.extend(bases(&candidate.class).into_iter().flatten().copied());
        let unknown = loop {
            let Some(base) = stack.pop() else {
                break false;
            };
            let base = canonical_base(base, &bases, &alias);
            if !seen.insert(base) {
                continue;
            }
            match bases(&base) {
                Some(parents) => stack.extend(parents.iter().copied()),
                None if is_instance_attribute(&base, &bases, &module_kind) => break true,
                None => {}
            }
        };
        unknown.then(|| candidate_error(ErrorKind::UnknownClassCreation, candidate))
    })
}

/// Follows re-exports until `base` names a class or stops moving, for at most 32 hops.
///
/// Stops once a target extends the name it replaced (`pkg.main` -> `pkg.main.main`): the
/// prefix is then a module path, and re-applying its alias would grow the name forever.
fn canonical_base<'a>(
    mut base: ModuleName,
    bases: impl Fn(&ModuleName) -> Option<&'a [ModuleName]>,
    alias: impl Fn(&ModuleName) -> Option<ModuleName>,
) -> ModuleName {
    for _ in 0..32 {
        if bases(&base).is_some() {
            break;
        }
        let Some((offset, target)) = std::iter::once((base, base.as_str().len()))
            .chain(base.iter_parents())
            .find_map(|(prefix, offset)| Some((offset, alias(&prefix)?)))
        else {
            break;
        };
        let next = match base.as_str().get(offset + 1..) {
            Some(suffix) => target.append_str(suffix),
            None => target,
        };
        let extends = next == base || base.is_ancestor_of(&next);
        base = next;
        if extends {
            break;
        }
    }
    base
}

/// `pkg.value.Base` where `pkg.value` is neither a module nor a class and the nearest known
/// module above it is analyzed source.
fn is_instance_attribute<'a>(
    base: &ModuleName,
    bases: impl Fn(&ModuleName) -> Option<&'a [ModuleName]>,
    module_kind: impl Fn(&ModuleName) -> Option<bool>,
) -> bool {
    base.parent().is_some_and(|receiver| {
        module_kind(&receiver).is_none()
            && bases(&receiver).is_none()
            && receiver
                .iter_parents()
                .find_map(|(module, _)| module_kind(&module))
                .unwrap_or(false)
    })
}

/// Whether `imports` bind `attr` in their importer: `import attr` or `from pkg import attr`.
pub(crate) fn binds_import<'a>(
    mut imports: impl Iterator<Item = &'a ModuleName>,
    attr: &str,
) -> bool {
    imports.any(|import| {
        import
            .as_str()
            .strip_suffix(attr)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
}

fn candidate_error(kind: ErrorKind, candidate: &SubclassCandidate) -> SafetyError {
    let error = SafetyError::new(kind, candidate.class.as_str().to_owned(), candidate.range);
    if candidate.from_main_guard {
        error.from_main_guard()
    } else {
        error
    }
}

/// Each walked base, with the modules whose `__subclasses__()` call names it.
#[derive(Default)]
pub(crate) struct WalkedBases(AHashMap<ModuleName, AHashSet<ModuleName>>);

impl WalkedBases {
    /// Records the bases `module`'s overrides walk, returning whether there were any.
    pub(crate) fn record<'a>(
        &mut self,
        module: ModuleName,
        overrides: impl IntoIterator<Item = &'a SafetyError>,
    ) -> bool {
        let mut walks = false;
        for base in overrides.into_iter().filter_map(walked_base) {
            self.0.entry(base).or_default().insert(module);
            walks = true;
        }
        walks
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Rename each walked base to `definition_of(base)`, as class bases are renamed, so
    /// a walk of `pkg.Base` matches a subclass of the class it re-exports.
    pub(crate) fn rename_bases(self, definition_of: impl Fn(ModuleName) -> ModuleName) -> Self {
        let mut renamed: AHashMap<ModuleName, AHashSet<ModuleName>> = AHashMap::default();
        for (base, walkers) in self.0 {
            renamed
                .entry(definition_of(base))
                .or_default()
                .extend(walkers);
        }
        Self(renamed)
    }

    /// An error for each of `module`'s candidates inheriting from a base walked by a module
    /// that neither is nor `imports` it; a walker's own imports are already eager.
    pub(crate) fn registration_errors<'a>(
        &'a self,
        module: ModuleName,
        candidates: &'a [SubclassCandidate],
        class_bases: &'a AHashMap<ModuleName, Vec<ModuleName>>,
        imports: impl Fn(&ModuleName, &ModuleName) -> bool + 'a,
    ) -> impl Iterator<Item = SafetyError> + 'a {
        let walked_elsewhere = move |base: &ModuleName| {
            self.0.get(base).is_some_and(|walkers| {
                walkers
                    .iter()
                    .any(|walker| *walker != module && !imports(walker, &module))
            })
        };
        candidates
            .iter()
            .filter(move |candidate| {
                !self.is_empty() && inherits_from(class_bases, &candidate.class, &walked_elsewhere)
            })
            .map(|candidate| candidate_error(ErrorKind::SubclassRegistration, candidate))
    }
}

fn walked_base(error: &SafetyError) -> Option<ModuleName> {
    if error.kind != ErrorKind::SubclassesAccess {
        return None;
    }
    let base = error.metadata.as_str().strip_suffix(".__subclasses__")?;
    Some(ModuleName::from_str(base))
}

fn inherits_from(
    class_bases: &AHashMap<ModuleName, Vec<ModuleName>>,
    class: &ModuleName,
    is_target: impl Fn(&ModuleName) -> bool,
) -> bool {
    let mut seen = AHashSet::new();
    let mut stack: Vec<ModuleName> = class_bases
        .get(class)
        .into_iter()
        .flatten()
        .copied()
        .collect();
    while let Some(base) = stack.pop() {
        if is_target(&base) {
            return true;
        }
        if seen.insert(base)
            && let Some(bases) = class_bases.get(&base)
        {
            stack.extend(bases.iter().copied());
        }
    }
    false
}

/// Run the cross-library semantic resolution phases in their canonical order.
pub(crate) fn resolve_program<'a>(
    module_names: &AHashSet<ModuleName>,
    function_safety: &mut AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    candidates: impl Iterator<Item = (ModuleName, &'a [MutationCandidate])>,
    forwarded: impl Iterator<Item = (ModuleName, &'a [ForwardedParam])>,
    mut needed_unqualified: AHashSet<String>,
    search: NameSearch<'_>,
    bodiless: &Bodiless,
    mut module_scope_error: impl FnMut(ModuleName, String, TextRange),
) -> ResolutionOutcome {
    // Before the candidates: a confirmed forwarding is what makes an
    // intermediate function a mutator, and candidates read that as frozen.
    propagate_forwarded_params(forwarded, module_names, function_safety);
    apply_mutation_candidates(
        candidates,
        module_names,
        function_safety,
        |module, metadata, range| {
            if let Some(name) = unqualified_index_key(&metadata) {
                needed_unqualified.insert(name.to_owned());
            }
            module_scope_error(module, metadata, range);
        },
    );
    let (promoted, globally_safe) = promote_fixpoint(
        module_names,
        function_safety,
        needed_unqualified,
        search,
        bodiless,
    );
    ResolutionOutcome {
        promoted,
        globally_safe,
    }
}

/// Whether `module`.`local` names something with no body to run, though it has
/// no verdict of its own: the reduce's re-exports of a module no library provides.
pub(crate) type Bodiless<'a> = dyn Fn(ModuleName, &str) -> bool + Sync + 'a;

/// Get a function's safety info from the nested module -> name map.
pub(crate) fn get_function_safety<'a>(
    map: &'a AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    module: &ModuleName,
    name: &str,
) -> Option<&'a FunctionSafetyInfo> {
    map.get(module)?.get(name)
}

/// Mutable counterpart used when resolution commits a verdict transition.
fn get_function_safety_mut<'a>(
    map: &'a mut AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    module: &ModuleName,
    name: &str,
) -> Option<&'a mut FunctionSafetyInfo> {
    map.get_mut(module)?.get_mut(name)
}

/// The merged module set, keyed by name as a string.
///
/// Avoids interning every module ancestor when trying to resolve a name.
struct ModuleView<'a> {
    /// Every merged module, mapping to `None` where the module has no
    /// verdicts. The key set is the module set, and [`ModuleView::split`]
    /// stops at the first ancestor it finds there, so dropping the
    /// verdict-less keys would let the walk run past a real module and answer
    /// from a shorter one instead.
    modules: AHashMap<&'a str, Option<&'a AHashMap<String, FunctionSafetyInfo>>>,
}

/// A name split at its longest ancestor that names a module.
#[derive(Clone, Copy)]
struct Split<'v, 'n> {
    /// That ancestor's verdicts, `None` where it has none.
    verdicts: Option<&'v AHashMap<String, FunctionSafetyInfo>>,
    /// The rest of the name, past the ancestor and its dot.
    local: &'n str,
}

impl<'a> ModuleView<'a> {
    fn new(
        module_names: &'a AHashSet<ModuleName>,
        function_safety: &'a AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    ) -> Self {
        Self {
            modules: module_names
                .iter()
                .map(|module| (module.as_str(), function_safety.get(module)))
                .collect(),
        }
    }

    /// The verdicts of `name` itself, if `name` is one of the merged modules.
    fn get(&self, name: &str) -> Option<Option<&'a AHashMap<String, FunctionSafetyInfo>>> {
        self.modules.get(name).copied()
    }

    /// Strict ancestors only, longest first, matching `ModuleName::iter_parents`:
    /// a `name` that is itself a module does not split.
    fn split<'n>(&self, name: &'n str) -> Option<Split<'a, 'n>> {
        let mut end = name.len();
        while let Some(pos) = name[..end].rfind('.') {
            end = pos;
            if let Some(verdicts) = self.get(&name[..pos]) {
                return Some(Split {
                    verdicts,
                    local: &name[pos + 1..],
                });
            }
        }
        None
    }

    /// The verdicts for `name`: the entry held by its longest module ancestor.
    fn lookup_callee(&self, name: &str) -> Option<&'a FunctionSafetyInfo> {
        let split = self.split(name)?;
        split.verdicts?.get(split.local)
    }
}

/// The argument slots a forwarded parameter occupies, expressed as the matcher
/// the imported-argument path already uses. A parameter reaches one slot, except
/// a `*param` expansion, which reaches every positional slot from its own
/// position onward.
fn slot_as_args(slot: &ArgSlot) -> ImportedArgs {
    let mut args = ImportedArgs::default();
    match slot {
        // Past the bitset there is no exact slot left to name, so fall back to
        // the same lower-bound match an expansion uses.
        ArgSlot::Positional(idx) if *idx < MAX_ARGS => args.unsafe_arg_indices = 1u64 << idx,
        ArgSlot::Positional(idx) => args.unsafe_args_expansion_min = Some(*idx),
        ArgSlot::Keyword(name) => args.unsafe_keyword_names = vec![*name],
        ArgSlot::StarExpansion(start) => args.unsafe_args_expansion_min = Some(*start),
    }
    args
}

/// What a forwarding record can still contribute.
#[derive(PartialEq)]
enum Forwarding {
    /// The callee mutates the slot, so the forwarding function mutates its own
    /// parameter too.
    Mutates,
    /// The callee is known but does not mutate the slot yet. A later pass may
    /// extend it.
    Pending,
    /// No merged module defines the callee, so nothing will ever extend it and
    /// no later pass can change this answer.
    Unresolvable,
}

/// Whether the callee mutates the parameter the forwarding lands in, and if not,
/// whether anything could still change that.
fn classify_forwarding(
    forwarded: &ForwardedParam,
    view: &ModuleView<'_>,
    buf: &mut String,
) -> Forwarding {
    let slot = slot_as_args(&forwarded.slot);
    let (mutates, resolved_any) =
        mutated_arg_reaches(&forwarded.callee, forwarded.arg_offset, &slot, view, buf);
    if mutates {
        Forwarding::Mutates
    } else if resolved_any {
        Forwarding::Pending
    } else {
        Forwarding::Unresolvable
    }
}

/// Record that `forwarded.function` mutates the parameter it forwards, returning
/// whether that was news.
fn record_mutated_param(
    module: ModuleName,
    forwarded: &ForwardedParam,
    function_safety: &mut AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
) -> bool {
    // A function with a forwarding call but no verdict of its own is safe on its
    // own account; what it forwards is still its caller's problem.
    let info = function_safety
        .entry(module)
        .or_default()
        .entry(forwarded.function.as_str().to_owned())
        .or_insert_with(|| FunctionSafetyInfo::new(FunctionSafety::Safe));
    info.add_mutated_param(&MutatedParam {
        name: forwarded.param,
        position: forwarded.position,
    })
}

/// Finish the parameter-forwarding fixpoint `compute_mutated_params` leaves
/// open: matching a positional slot needs a signature another library holds.
fn propagate_forwarded_params<'a>(
    modules: impl Iterator<Item = (ModuleName, &'a [ForwardedParam])>,
    module_names: &AHashSet<ModuleName>,
    function_safety: &mut AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
) {
    let mut pending: Vec<(ModuleName, &ForwardedParam)> = modules
        .flat_map(|(module, forwarded)| forwarded.iter().map(move |f| (module, f)))
        .collect();

    while !pending.is_empty() {
        // Classified against one frozen state, then applied, so the outcome does
        // not depend on the order the records arrive in.
        let verdicts: Vec<Forwarding> = {
            let view = ModuleView::new(module_names, function_safety);
            pending
                .par_iter()
                .map_init(String::new, |buf, (_, f)| {
                    classify_forwarding(f, &view, buf)
                })
                .collect()
        };

        let mut changed = false;
        for (&(module, f), verdict) in pending.iter().zip(&verdicts) {
            if matches!(verdict, Forwarding::Mutates) {
                changed |= record_mutated_param(module, f, function_safety);
            }
        }
        if !changed {
            return;
        }

        // Dropping the unresolvable ones is what makes the loop affordable: most
        // callees here are names no merged module defines, re-probed every pass.
        pending = pending
            .into_iter()
            .zip(verdicts)
            .filter_map(|(entry, verdict)| matches!(verdict, Forwarding::Pending).then_some(entry))
            .collect();
    }
}

fn apply_confirmed_candidate(
    module: ModuleName,
    candidate: &MutationCandidate,
    function_safety: &mut AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    module_scope_error: &mut impl FnMut(ModuleName, String, TextRange),
) {
    match &candidate.site {
        MutationCandidateSite::ModuleScope { call } => {
            module_scope_error(module, call.as_str().to_owned(), candidate.range);
        }
        MutationCandidateSite::Function { name } => {
            if let Some(info) = get_function_safety_mut(function_safety, &module, name.as_str()) {
                info.verdict.insert(FunctionSafety::Unsafe);
                // The callee is resolved as mutating the imported argument;
                // discharge that missing dependency while retaining `Unsafe`.
                info.missing_dep_callees.remove(&candidate.callee);
                if info.missing_dep_callees.is_empty() {
                    info.verdict.remove(FunctionSafety::UnsafeMissingDep);
                }
            }
        }
    }
}

fn discharge_candidate(
    module: ModuleName,
    candidate: &MutationCandidate,
    function_safety: &mut AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
) {
    let MutationCandidateSite::Function { name } = &candidate.site else {
        return;
    };
    let Some(info) = get_function_safety_mut(function_safety, &module, name.as_str()) else {
        return;
    };

    info.missing_dep_callees.remove(&candidate.callee);
    if !info.verdict.has(FunctionSafety::UnsafeMissingDep) || !info.missing_dep_callees.is_empty() {
        return;
    }

    info.verdict.remove(FunctionSafety::UnsafeMissingDep);
}

/// Resolve cached cross-library mutation candidates against merged function verdicts.
///
/// Confirmed module-scope candidates emit `ImportedVarArgument`; confirmed
/// function candidates become hard `Unsafe`. An unconfirmed candidate is
/// discharged only when its callee is unresolved or verified safe. A resolved
/// non-safe callee must remain in `missing_dep_callees`, otherwise promotion
/// could incorrectly turn its caller safe.
fn apply_mutation_candidates<'a>(
    modules: impl Iterator<Item = (ModuleName, &'a [MutationCandidate])>,
    module_names: &AHashSet<ModuleName>,
    function_safety: &mut AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    mut module_scope_error: impl FnMut(ModuleName, String, TextRange),
) {
    let pairs: Vec<(ModuleName, &MutationCandidate)> = modules
        .flat_map(|(module, candidates)| {
            candidates.iter().map(move |candidate| (module, candidate))
        })
        .collect();

    // Apply in two phases (confirm unsafe, then discharge to safe), so that
    // the result does not depend on the sequence the candidates arrive in.

    // Confirmation reads only `mutated_params`, which this phase never writes,
    // so all candidates can be checked against the same frozen state in parallel.
    let confirmed: Vec<bool> = {
        let view = ModuleView::new(module_names, function_safety);
        pairs
            .par_iter()
            .map_init(String::new, |buf, (_, candidate)| {
                candidate_mutates(candidate, &view, buf)
            })
            .collect()
    };

    for (&(module, candidate), _) in pairs.iter().zip(&confirmed).filter(|(_, c)| **c) {
        apply_confirmed_candidate(module, candidate, function_safety, &mut module_scope_error);
    }

    // Now compute discharges from the confirmed-unsafe set.
    //
    // A resolved non-safe callee still blocks its caller. Only an unresolved or
    // verified-safe callee discharges the dependency. Decided for every candidate
    // against the same state, so one discharge cannot enable another within this
    // pass; `promote_fixpoint` runs straight after and iterates that cascade to a
    // fixpoint.
    let discharges: Vec<bool> = {
        let view = ModuleView::new(module_names, function_safety);
        pairs
            .par_iter()
            .zip(confirmed.par_iter())
            .map(|(&(_, candidate), &confirmed)| {
                !confirmed
                    && matches!(candidate.site, MutationCandidateSite::Function { .. })
                    && !callee_resolves_unsafe(&candidate.callee, &view)
            })
            .collect()
    };

    for (&(module, candidate), _) in pairs.iter().zip(&discharges).filter(|(_, d)| **d) {
        discharge_candidate(module, candidate, function_safety);
    }
}

/// Whether any argument position in `args` reaches a parameter that `callee`
/// mutates, and whether any of the names probed resolved at all.
///
/// A caller that only confirms a mutation wants the first; one that must tell
/// "resolved and safe" from "did not resolve" needs the second.
fn mutated_arg_reaches(
    callee: &ModuleName,
    arg_offset: usize,
    args: &ImportedArgs,
    view: &ModuleView<'_>,
    buf: &mut String,
) -> (bool, bool) {
    let name = callee.as_str();
    let own = view.split(name);
    let as_module = view.get(name);
    if own.is_none() && as_module.is_none() {
        return (false, false);
    }

    let mut resolved_any = false;
    let mut hit = |info: Option<&FunctionSafetyInfo>, arg_offset: usize| {
        let Some(info) = info else {
            return false;
        };
        resolved_any = true;
        args.hits_any_param(
            info.mutated_params
                .iter()
                .map(|param| (param.name.as_str(), param.position)),
            arg_offset,
        )
    };

    if let Some(split) = own
        && hit(
            split.verdicts.and_then(|fns| fns.get(split.local)),
            arg_offset,
        )
    {
        return (true, true);
    }

    // Probe the constructor methods as well as the callee.
    let (ctor_map, ctor_prefix) = match as_module {
        Some(verdicts) => (verdicts, ""),
        None => {
            let split = own.expect("checked above");
            (split.verdicts, split.local)
        }
    };
    for method in CONSTRUCTOR_METHODS {
        buf.clear();
        if !ctor_prefix.is_empty() {
            buf.push_str(ctor_prefix);
            buf.push('.');
        }
        buf.push_str(method);
        if hit(
            ctor_map.and_then(|fns| fns.get(buf.as_str())),
            arg_offset + 1,
        ) {
            return (true, true);
        }
    }
    (false, resolved_any)
}

/// Whether a candidate feeds imported state into a parameter its callee mutates.
fn candidate_mutates(
    candidate: &MutationCandidate,
    view: &ModuleView<'_>,
    buf: &mut String,
) -> bool {
    mutated_arg_reaches(
        &candidate.callee,
        candidate.arg_offset,
        &candidate.imported_args,
        view,
        buf,
    )
    .0
}

/// Whether a callee resolves to a verdict that must continue blocking its caller.
/// Unresolved callees return false, matching whole-program unresolved-call handling.
fn callee_resolves_unsafe(callee: &ModuleName, view: &ModuleView<'_>) -> bool {
    view.lookup_callee(callee.as_str())
        .is_some_and(|info| !info.verdict.is_safe())
}

/// A promotion candidate's callee, pre-split so fixpoint rounds do not repeat it.
enum ResolvedCallee {
    /// `callee` is `<module>.<local>`.
    Qualified {
        module: ModuleName,
        callee: ModuleName,
    },
    Unqualified(ModuleName),
}

struct PromotionCandidate {
    module: ModuleName,
    name: String,
    /// Verdict without `UnsafeMissingDep`; stable across every fixpoint round.
    base_verdict: FunctionSafety,
    callees: Vec<ResolvedCallee>,
}

/// Search for module prefixes by `ModuleName` (interns) or `&str` (does not).
#[derive(Clone, Copy)]
pub(crate) enum NameSearch<'a> {
    Intern,
    ProbeStr(&'a AHashMap<&'a str, ModuleName>),
}

/// Package a callee with the module it is defined in, or alone when it has none.
fn resolve_callee(callee: ModuleName, module: Option<ModuleName>) -> ResolvedCallee {
    match module {
        Some(module) => ResolvedCallee::Qualified { module, callee },
        None => ResolvedCallee::Unqualified(callee),
    }
}

/// The `UnsafeMissingDep` functions promotion might clear, with their callees
/// split once by `split` so the fixpoint rounds do not repeat it.
fn collect_promotion_candidates<F>(
    module_names: &AHashSet<ModuleName>,
    function_safety: &AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    split: F,
) -> Vec<PromotionCandidate>
where
    F: Fn(ModuleName) -> ResolvedCallee + Sync,
{
    function_safety
        .par_iter()
        .filter(|(module, _)| module_names.contains(module))
        .flat_map_iter(|(module, functions)| {
            let split = &split;
            functions.iter().filter_map(move |(name, info)| {
                if info.verdict.has(FunctionSafety::UnsafeMissingDep)
                    && !info.verdict.has(FunctionSafety::Unsafe)
                    && !info.missing_dep_callees.is_empty()
                {
                    Some(PromotionCandidate {
                        module: *module,
                        name: name.clone(),
                        base_verdict: info.verdict.without(FunctionSafety::UnsafeMissingDep),
                        callees: info
                            .missing_dep_callees
                            .iter()
                            .map(|callee| split(*callee))
                            .collect(),
                    })
                } else {
                    None
                }
            })
        })
        .collect()
}

/// A callee whose verdict can still change during the fixpoint.
enum LinkedCallee {
    /// Index of another candidate: blocking until it is promoted.
    Candidate(u32),
    Unqualified(ModuleName),
}

/// Fold each candidate's fixed callees into its base verdict and point the rest at
/// candidates. Only candidates are promoted, so a fixed blocking callee rules its caller out.
fn link_candidates(
    candidates: &mut [PromotionCandidate],
    function_safety: &AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    bodiless: &Bodiless,
) -> Vec<Option<(FunctionSafety, Vec<LinkedCallee>)>> {
    let split: Vec<Vec<ResolvedCallee>> = candidates
        .iter_mut()
        .map(|c| std::mem::take(&mut c.callees))
        .collect();
    let index: AHashMap<(ModuleName, &str), u32> = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| ((c.module, c.name.as_str()), i as u32))
        .collect();
    candidates
        .par_iter()
        .zip(split)
        .map(|(candidate, split)| {
            let mut base = candidate.base_verdict;
            let mut callees = Vec::new();
            for callee in split {
                match callee {
                    ResolvedCallee::Qualified { module, callee } => {
                        let local = &callee.as_str()[module.as_str().len() + 1..];
                        if let Some(&other) = index.get(&(module, local)) {
                            callees.push(LinkedCallee::Candidate(other));
                        } else {
                            base.insert(
                                get_function_safety(function_safety, &module, local)
                                    .map(|info| info.verdict)
                                    .or_else(|| {
                                        bodiless(module, local).then_some(FunctionSafety::Safe)
                                    })
                                    .and_then(maybe_non_blocking_verdict)?,
                            );
                        }
                    }
                    ResolvedCallee::Unqualified(name) => {
                        callees.push(LinkedCallee::Unqualified(name));
                    }
                }
            }
            Some((base, callees))
        })
        .collect()
}

fn unqualified_verdict(
    name: &str,
    globally_safe: &AHashSet<String>,
    globally_if_imported: &AHashSet<String>,
) -> Option<FunctionSafety> {
    if globally_safe.contains(name) {
        Some(FunctionSafety::Safe)
    } else if globally_if_imported.contains(name) {
        Some(FunctionSafety::UnsafeIfImported)
    } else {
        None
    }
}

/// Promote `UnsafeMissingDep` functions whose callees all become non-blocking,
/// repeating until a round produces no new verdicts.
fn promote_fixpoint(
    module_names: &AHashSet<ModuleName>,
    function_safety: &mut AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    mut needed_unqualified: AHashSet<String>,
    search: NameSearch<'_>,
    bodiless: &Bodiless,
) -> (Vec<(ModuleName, String)>, AHashSet<String>) {
    // The promotion guard is stable: promotion only removes
    // `UnsafeMissingDep`. Precompute candidates and split their callees once.
    let mut candidates: Vec<PromotionCandidate> = match search {
        NameSearch::Intern => {
            collect_promotion_candidates(module_names, function_safety, |callee| {
                resolve_callee(
                    callee,
                    enclosing_module(callee.as_str(), |m| module_names.contains(m))
                        .map(|(module, _)| module),
                )
            })
        }
        NameSearch::ProbeStr(module_strs) => {
            collect_promotion_candidates(module_names, function_safety, |callee| {
                resolve_callee(
                    callee,
                    enclosing_module_str(callee.as_str(), |m| module_strs.get(m).copied())
                        .map(|(module, _)| module),
                )
            })
        }
    };

    // Only names used by unqualified callees or cached errors need a global
    // index; hashing every function name would not affect resolution.
    for candidate in &candidates {
        for callee in &candidate.callees {
            if let ResolvedCallee::Unqualified(name) = callee
                && !needed_unqualified.contains(name.as_str())
            {
                needed_unqualified.insert(name.as_str().to_owned());
            }
        }
    }

    let module_functions: Vec<&AHashMap<String, FunctionSafetyInfo>> = function_safety
        .iter()
        .filter(|(module, _)| module_names.contains(module))
        .map(|(_, functions)| functions)
        .collect();
    let (mut globally_safe, mut globally_if_imported) = module_functions
        .par_iter()
        .fold(
            || (AHashSet::new(), AHashSet::new()),
            |(mut safe, mut if_imported), functions| {
                for (name, info) in *functions {
                    if !needed_unqualified.contains(name.as_str()) {
                        continue;
                    }
                    match info.verdict {
                        FunctionSafety::Safe if !safe.contains(name.as_str()) => {
                            safe.insert(name.clone());
                        }
                        FunctionSafety::UnsafeIfImported
                            if !if_imported.contains(name.as_str()) =>
                        {
                            if_imported.insert(name.clone());
                        }
                        _ => {}
                    }
                }
                (safe, if_imported)
            },
        )
        .reduce(
            || (AHashSet::new(), AHashSet::new()),
            |(safe_a, imported_a), (safe_b, imported_b)| {
                (
                    union_larger(safe_a, safe_b),
                    union_larger(imported_a, imported_b),
                )
            },
        );
    drop(module_functions);

    // Each round reads a frozen start-of-round state in parallel, then commits
    // all promotions together. This matches a full synchronized rescan.
    //
    // NOTE: Every round rescans every live candidate rather than only those the
    // previous round could have unblocked. Linked, a scan is a few array reads per
    // callee; a worklist would also need a name -> waiters index for unqualified callees.
    let linked = link_candidates(&mut candidates, function_safety, bodiless);
    let mut live: Vec<(u32, &(FunctionSafety, Vec<LinkedCallee>))> = linked
        .iter()
        .enumerate()
        .filter_map(|(i, l)| Some((i as u32, l.as_ref()?)))
        .collect();
    let mut promoted_verdicts: Vec<Option<FunctionSafety>> = vec![None; candidates.len()];
    let mut promoted = Vec::new();
    loop {
        // Frozen phase: no promotion in this round observes another from the same round.
        let to_promote: Vec<(u32, FunctionSafety)> =
            live.par_iter()
                .filter_map(|&(index, (base_verdict, callees))| {
                    let mut target = *base_verdict;
                    for callee in callees {
                        target.insert(match callee {
                            LinkedCallee::Candidate(other) => promoted_verdicts[*other as usize]
                                .and_then(maybe_non_blocking_verdict),
                            LinkedCallee::Unqualified(name) => unqualified_verdict(
                                name.as_str(),
                                &globally_safe,
                                &globally_if_imported,
                            ),
                        }?);
                    }
                    Some((index, target))
                })
                .collect();
        if to_promote.is_empty() {
            break;
        }

        // Apply phase: commit verdicts and seed demanded-name indices for the next round.
        for &(index, target) in &to_promote {
            promoted_verdicts[index as usize] = Some(target);
            let candidate = &candidates[index as usize];
            if let Some(info) =
                get_function_safety_mut(function_safety, &candidate.module, &candidate.name)
            {
                info.verdict = target;
                if needed_unqualified.contains(candidate.name.as_str()) {
                    if target.is_safe() {
                        globally_safe.insert(candidate.name.clone());
                    } else if target == FunctionSafety::UnsafeIfImported {
                        // `UnsafeIfImported` is non-blocking only in its defining module;
                        // never seed it into the globally-safe index.
                        globally_if_imported.insert(candidate.name.clone());
                    }
                }
                promoted.push((candidate.module, candidate.name.clone()));
            }
        }
        live.retain(|&(index, _)| promoted_verdicts[index as usize].is_none());
    }
    (promoted, globally_safe)
}

/// Keep only verdicts that do not hard-block missing-dependency promotion.
fn maybe_non_blocking_verdict(verdict: FunctionSafety) -> Option<FunctionSafety> {
    match verdict {
        value @ (FunctionSafety::Safe | FunctionSafety::UnsafeIfImported) => Some(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effects::ImportedArgs;
    use crate::module_safety::MutatedParam;
    use crate::module_safety::ParamPosition;

    #[test]
    fn resolution_indexes_new_module_scope_errors_before_promotion() {
        let caller = ModuleName::from_str("caller");
        let dependency = ModuleName::from_str("dependency");
        let mut mutator = FunctionSafetyInfo::new(FunctionSafety::Safe);
        mutator.mutated_params.push(MutatedParam {
            name: ModuleName::from_str("value"),
            position: ParamPosition::Positional(0),
        });
        let mut function_safety = AHashMap::from_iter([
            (
                caller,
                AHashMap::from_iter([(
                    "helper".to_owned(),
                    FunctionSafetyInfo::new(FunctionSafety::Safe),
                )]),
            ),
            (
                dependency,
                AHashMap::from_iter([("mutate".to_owned(), mutator)]),
            ),
        ]);
        let module_names = AHashSet::from_iter([caller, dependency]);
        let candidate = MutationCandidate {
            callee: ModuleName::from_str("dependency.mutate"),
            site: MutationCandidateSite::ModuleScope {
                call: ModuleName::from_str("helper"),
            },
            arg_offset: 0,
            imported_args: ImportedArgs {
                unsafe_arg_indices: 1,
                ..Default::default()
            },
            range: TextRange::default(),
            from_main_guard: false,
        };
        let mut errors = Vec::new();

        let module_strs: AHashMap<&str, ModuleName> =
            module_names.iter().map(|m| (m.as_str(), *m)).collect();
        let outcome = resolve_program(
            &module_names,
            &mut function_safety,
            std::iter::once((caller, std::slice::from_ref(&candidate))),
            std::iter::empty(),
            AHashSet::new(),
            NameSearch::ProbeStr(&module_strs),
            &|_, _| false,
            |module, metadata, _range| errors.push((module, metadata)),
        );

        assert_eq!(errors, vec![(caller, "helper".to_owned())]);
        assert!(outcome.globally_safe.contains("helper"));
    }

    /// The confirmation has to win over the discharge regardless of which
    /// candidate is applied first, to avoid a false-safe.
    #[test]
    fn confirmation_blocks_discharge_in_either_candidate_order() {
        let caller = ModuleName::from_str("caller");
        let dependency = ModuleName::from_str("dependency");

        // `dependency.mutate` mutates its first parameter, so a call passing an
        // imported object to it is confirmed.
        let mut mutator = FunctionSafetyInfo::new(FunctionSafety::Safe);
        mutator.mutated_params.push(MutatedParam {
            name: ModuleName::from_str("value"),
            position: ParamPosition::Positional(0),
        });

        // `caller.helper` is only blocked by its unresolved dependency on it.
        let mut helper = FunctionSafetyInfo::new(FunctionSafety::UnsafeMissingDep);
        helper
            .missing_dep_callees
            .insert(ModuleName::from_str("dependency.mutate"));

        let confirmed_candidate = MutationCandidate {
            callee: ModuleName::from_str("elsewhere.sink"),
            site: MutationCandidateSite::Function {
                name: ModuleName::from_str("mutate"),
            },
            arg_offset: 0,
            imported_args: ImportedArgs {
                unsafe_arg_indices: 1,
                ..Default::default()
            },
            range: TextRange::default(),
            from_main_guard: false,
        };
        // Passes its imported object at index 1, which misses the parameter
        // `dependency.mutate` mutates, so this candidate is not confirmed. The
        // arg has to be tracked: `ImportedArgs::default()` means nothing was
        // tracked at all, which `hits_param` treats as conservatively matching.
        let discharge_candidate = MutationCandidate {
            callee: ModuleName::from_str("dependency.mutate"),
            site: MutationCandidateSite::Function {
                name: ModuleName::from_str("helper"),
            },
            arg_offset: 0,
            imported_args: ImportedArgs {
                unsafe_arg_indices: 0b10,
                ..Default::default()
            },
            range: TextRange::default(),
            from_main_guard: false,
        };

        // `elsewhere.sink` mutates its argument, which is what confirms the first
        // candidate and turns `dependency.mutate` unsafe.
        let sink = ModuleName::from_str("elsewhere");
        let mut sink_info = FunctionSafetyInfo::new(FunctionSafety::Safe);
        sink_info.mutated_params.push(MutatedParam {
            name: ModuleName::from_str("value"),
            position: ParamPosition::Positional(0),
        });

        let resolve_with = |dependency_first: bool| {
            let mut function_safety = AHashMap::from_iter([
                (
                    caller,
                    AHashMap::from_iter([("helper".to_owned(), helper.clone())]),
                ),
                (
                    dependency,
                    AHashMap::from_iter([("mutate".to_owned(), mutator.clone())]),
                ),
                (
                    sink,
                    AHashMap::from_iter([("sink".to_owned(), sink_info.clone())]),
                ),
            ]);
            let module_names = AHashSet::from_iter([caller, dependency, sink]);
            let modules: Vec<(ModuleName, &[MutationCandidate])> = if dependency_first {
                vec![
                    (dependency, std::slice::from_ref(&confirmed_candidate)),
                    (caller, std::slice::from_ref(&discharge_candidate)),
                ]
            } else {
                vec![
                    (caller, std::slice::from_ref(&discharge_candidate)),
                    (dependency, std::slice::from_ref(&confirmed_candidate)),
                ]
            };

            let module_strs: AHashMap<&str, ModuleName> =
                module_names.iter().map(|m| (m.as_str(), *m)).collect();
            resolve_program(
                &module_names,
                &mut function_safety,
                modules.into_iter(),
                std::iter::empty(),
                AHashSet::new(),
                NameSearch::ProbeStr(&module_strs),
                &|_, _| false,
                |_, _, _| {},
            );
            function_safety[&caller]["helper"].clone()
        };

        for dependency_first in [true, false] {
            let helper = resolve_with(dependency_first);
            assert!(
                helper
                    .missing_dep_callees
                    .contains(&ModuleName::from_str("dependency.mutate")),
                "dependency_first={dependency_first}: a callee confirmed unsafe must keep \
                 blocking its caller, got {helper:?}",
            );
        }
    }
}
