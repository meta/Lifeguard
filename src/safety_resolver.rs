/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Answering "is this callee safe?" against merged facts.
//!
//! The reduce clears an error when the merge can show its callee safe, and
//! promotes a function when everything it was waiting on resolves. Both ask the
//! same question of the same data, and the answer depends on three choices this
//! module owns: which module set a qualified name resolves against, whether an
//! unqualified name may fall back to a same-named function elsewhere, and
//! whether a class method may be inherited rather than defined.
//!
//! Those choices are easy to get subtly wrong -- refusing the MRO along with the
//! unqualified fallback strands every cross-library inherited call, and letting
//! an own verdict fall through to a base clears an override on its parent -- so
//! they live together rather than beside the cache schema.

use dashmap::DashMap;
use pyrefly_python::module_name::ModuleName;

use crate::cache::CONSTRUCTOR_METHODS;
use crate::cache::MergedConstructorCallees;
use crate::errors::ErrorKind;
use crate::errors::SafetyError;
use crate::hasher::AHashMap;
use crate::hasher::AHashSet;
use crate::hasher::FixedState;
use crate::module_safety::FunctionSafety;
use crate::module_safety::FunctionSafetyInfo;
use crate::mro::ClassHierarchy;
use crate::mro::for_each_nearest;
use crate::names::enclosing_module;
use crate::traits::ModuleNameExt;

/// Whether `local_name` is cached `Safe` in `fs`.
/// Inherited methods resolve up the class MRO in the resolver
/// (`SafetyResolver::mro_method_verdict`).
fn lookup_in_safety_map(local_name: &str, fs: &AHashMap<String, FunctionSafetyInfo>) -> bool {
    fs.get(local_name)
        .is_some_and(|info| info.verdict.is_safe())
}

/// Whether an unqualified decorator name is verified safe, memoized.
///
/// The answer is "safe given *these* modules and *these* verdicts", which is why
/// the map holds both and hands out the resolver itself: a resolver over other
/// facts has no way to reach this cache. `scan_unqualified_decorator_safe` reads
/// both, so pinning only the module set would leave the same sharing bug one
/// level down.
pub(crate) struct DecoratorVerdictMap<'a> {
    modules: &'a AHashSet<ModuleName>,
    by_module: &'a AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    entries: DashMap<String, bool, FixedState>,
}

impl<'a> DecoratorVerdictMap<'a> {
    pub(crate) fn new(
        modules: &'a AHashSet<ModuleName>,
        by_module: &'a AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    ) -> Self {
        Self {
            modules,
            by_module,
            entries: DashMap::default(),
        }
    }

    /// A resolver over the facts these verdicts were computed from, memoising
    /// its unqualified decorator lookups here.
    ///
    /// The map hands out the resolver rather than being attached to one, so a
    /// resolver over different facts cannot reach this cache. `globally_safe`
    /// is the caller's, because the decorator scan never consults it.
    pub(crate) fn resolver(&'a self, globally_safe: &'a AHashSet<String>) -> SafetyResolver<'a> {
        let mut resolver =
            SafetyResolver::with_safe_index(self.modules, self.by_module, globally_safe);
        resolver.decorator_verdicts = Some(self);
        resolver
    }
}

/// What each `Class.method` inherits, memoized: one lookup can run up to 64
/// linearizations. It answers from the facts it holds, whichever resolver asks.
pub(crate) struct InheritedVerdictMap<'a> {
    hierarchy: &'a ClassHierarchy,
    /// Every module in the merge, which ancestors resolve against.
    modules: &'a AHashSet<ModuleName>,
    by_module: &'a AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    entries: DashMap<(ModuleName, String), Inherited, FixedState>,
}

impl<'a> InheritedVerdictMap<'a> {
    pub(crate) fn new(
        hierarchy: &'a ClassHierarchy,
        modules: &'a AHashSet<ModuleName>,
        by_module: &'a AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    ) -> Self {
        Self {
            hierarchy,
            modules,
            by_module,
            entries: DashMap::default(),
        }
    }

    fn get(&self, class_fqn: ModuleName, method: &str) -> Inherited {
        let key = (class_fqn, method.to_owned());
        if let Some(inherited) = self.entries.get(&key) {
            return *inherited;
        }
        let inherited = self.resolve(class_fqn, method);
        self.entries.insert(key, inherited);
        inherited
    }

    /// Resolve `method` up each MRO `class_fqn` may have, to the first ancestor, in C3
    /// method resolution order, that defines an exact `Base.method` entry (and past one
    /// only some definitions of its class have, to the next), and join every definition
    /// found. `class_fqn` itself is skipped — its own method is the caller's.
    fn resolve(&self, class_fqn: ModuleName, method: &str) -> Inherited {
        let defines = |ancestor: &ModuleName| {
            let candidate = ancestor.append_str(method);
            let (bmod, blocal) = split_at_module_in(self.modules, candidate.as_str())?;
            let verdict = self.by_module.get(&bmod)?.get(blocal)?.verdict;
            Some((verdict, self.hierarchy.is_partial_member(&bmod, blocal)))
        };
        let mut verdict: Option<Inherited> = None;
        let mut join = |found: Option<FunctionSafety>| {
            let found = Inherited::from(found);
            verdict = Some(verdict.map_or(found, |seen| seen.join(found)));
        };
        self.hierarchy.for_each_linearization(&class_fqn, |mro| {
            for_each_nearest(&mro[1..], defines, &mut join);
        });
        verdict.unwrap_or(Inherited::Undefined)
    }
}

/// The merged per-function verdicts plus the module set they resolve against —
/// shared context for reduce-time error clearing and promotion.
///
/// A qualified name (`mod.sub.func`) is split at its longest module prefix and
/// looked up there; an unqualified name (`helper`) uses `globally_safe` if
/// present, else scans `modules`.
#[derive(Clone, Copy)]
pub(crate) struct SafetyResolver<'a> {
    modules: &'a AHashSet<ModuleName>,
    by_module: &'a AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    /// `Some` enables O(1) unqualified lookups; `None` scans `modules`.
    globally_safe: Option<&'a AHashSet<String>>,
    /// Caches `scan_unqualified_decorator_safe` by name, so its O(modules) scan
    /// runs once per distinct decorator instead of once per call site.
    decorator_verdicts: Option<&'a DecoratorVerdictMap<'a>>,
    /// Enables MRO resolution of inherited `Class.method` calls when there is no
    /// exact method verdict.
    inherited: Option<&'a InheritedVerdictMap<'a>>,
    /// Map-phase-resolved constructor callees, keyed by class FQN. When present
    /// for a class, these replace re-deriving its constructor method set.
    constructor_callees: Option<&'a AHashMap<ModuleName, MergedConstructorCallees>>,
    /// Re-export alias -> what it imports, so a decorator named through an alias
    /// is checked where its nested functions are defined.
    reexport_targets: Option<&'a ReExportTargets<'a>>,
    /// Bundled stubs injected into the merge for their import graph only: present,
    /// but carrying no verdicts, so a missing verdict there says nothing.
    graph_only_stubs: Option<&'a AHashSet<ModuleName>>,
}

/// The merged class and re-export facts every reduce-time resolver answers over.
#[derive(Clone, Copy)]
pub(crate) struct MergedFacts<'a> {
    pub(crate) inherited: &'a InheritedVerdictMap<'a>,
    pub(crate) constructor_callees: &'a AHashMap<ModuleName, MergedConstructorCallees>,
    pub(crate) reexport_targets: &'a ReExportTargets<'a>,
}

/// `(module, attr)` a module re-exports -> the `(module, attr)` it imports.
pub(crate) type ReExportTargets<'a> = AHashMap<(ModuleName, &'a str), (ModuleName, &'a str)>;

impl<'a> SafetyResolver<'a> {
    /// No prebuilt indices — the unqualified fallback scans `modules`.
    pub(crate) fn new(
        modules: &'a AHashSet<ModuleName>,
        by_module: &'a AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    ) -> Self {
        SafetyResolver {
            modules,
            by_module,
            globally_safe: None,
            decorator_verdicts: None,
            inherited: None,
            constructor_callees: None,
            reexport_targets: None,
            graph_only_stubs: None,
        }
    }

    /// Backed by the prebuilt globally-safe index for O(1) unqualified lookups.
    pub(crate) fn with_safe_index(
        modules: &'a AHashSet<ModuleName>,
        by_module: &'a AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
        globally_safe: &'a AHashSet<String>,
    ) -> Self {
        SafetyResolver {
            modules,
            by_module,
            globally_safe: Some(globally_safe),
            decorator_verdicts: None,
            inherited: None,
            constructor_callees: None,
            reexport_targets: None,
            graph_only_stubs: None,
        }
    }

    /// Attach every merged fact the reduce answers over. The reduce and the specs in
    /// `tests/specs` both build their resolvers through this, so they cannot diverge.
    pub(crate) fn with_merged_facts(self, facts: MergedFacts<'a>) -> Self {
        let MergedFacts {
            inherited,
            constructor_callees,
            reexport_targets,
        } = facts;
        self.with_inherited(inherited)
            .with_constructor_callees(constructor_callees)
            .with_reexport_targets(reexport_targets)
    }

    pub(crate) fn with_inherited(mut self, inherited: &'a InheritedVerdictMap<'a>) -> Self {
        self.inherited = Some(inherited);
        self
    }

    /// Attach the map phase's resolved constructor callees.
    pub(crate) fn with_constructor_callees(
        mut self,
        constructor_callees: &'a AHashMap<ModuleName, MergedConstructorCallees>,
    ) -> Self {
        self.constructor_callees = Some(constructor_callees);
        self
    }

    /// Whether `module`.`local` is a re-export with a recorded target.
    pub(crate) fn is_reexport(&self, module: ModuleName, local: &str) -> bool {
        self.reexport_targets
            .is_some_and(|targets| targets.contains_key(&(module, local)))
    }

    pub(crate) fn with_reexport_targets(mut self, targets: &'a ReExportTargets<'a>) -> Self {
        self.reexport_targets = Some(targets);
        self
    }

    pub(crate) fn with_graph_only_stubs(mut self, stubs: &'a AHashSet<ModuleName>) -> Self {
        self.graph_only_stubs = Some(stubs);
        self
    }

    /// Where `module`.`local` is defined: the end of its re-export chain, or the
    /// name itself.
    fn reexport_definition<'n>(&self, module: ModuleName, local: &'n str) -> (ModuleName, &'n str)
    where
        'a: 'n,
    {
        match self.reexport_targets {
            Some(targets) => reexport_definition(targets, module, local),
            None => (module, local),
        }
    }

    /// What `local` = `Class.method` (or `Outer.Inner.method`) inherits; see
    /// [`InheritedVerdictMap::resolve`].
    fn mro_method_verdict(&self, module: &ModuleName, local: &str) -> Inherited {
        let Some(inherited) = self.inherited else {
            return Inherited::Undefined;
        };
        let Some((class_local, method)) = local.rsplit_once('.') else {
            return Inherited::Undefined;
        };
        inherited.get(module.append_str(class_local), method)
    }

    /// Whether `module`.`local`'s own `verdict` clears, together with the inherited one
    /// when only some definitions of its class define it.
    fn own_verdict_clears(
        &self,
        verdict: FunctionSafety,
        module: &ModuleName,
        local: &str,
    ) -> bool {
        verdict.is_safe()
            && (!self.is_partial(module, local) || self.mro_method_verdict(module, local).is_safe())
    }

    /// Whether only some definitions of `module`.`local`'s class define it.
    fn is_partial(&self, module: &ModuleName, local: &str) -> bool {
        self.inherited
            .is_some_and(|inherited| inherited.hierarchy.is_partial_member(module, local))
    }

    /// The longest prefix of `func_name` naming a module in `self.modules`,
    /// paired with the remaining local name; `None` if unqualified.
    pub(crate) fn split_at_module<'n>(&self, func_name: &'n str) -> Option<(ModuleName, &'n str)> {
        split_at_module_in(self.modules, func_name)
    }

    /// Whether an unqualified name is verified safe: the index when present,
    /// else a scan of `modules`.
    pub(crate) fn unqualified_safe(&self, func_name: &str) -> bool {
        if let Some(index) = self.globally_safe {
            return index.contains(func_name);
        }
        self.modules
            .iter()
            .filter_map(|m| self.by_module.get(m))
            .filter_map(|fs| fs.get(func_name))
            .any(|info| info.verdict.is_safe())
    }

    /// `module`'s own verdict for `local`, or `None` when it has no such entry.
    /// The MRO must only be walked when the class itself does not define the method.
    pub(crate) fn own_verdict(&self, module: &ModuleName, local: &str) -> Option<FunctionSafety> {
        Some(self.by_module.get(module)?.get(local)?.verdict)
    }

    /// Whether `module`.`local` is verified safe: its own entry when it has one,
    /// otherwise where it is defined, or what every MRO of its class inherits.
    fn qualified_safe(&self, module: &ModuleName, local: &str) -> bool {
        if let Some(verdict) = self.own_verdict(module, local) {
            return self.own_verdict_clears(verdict, module, local);
        }
        let (target_module, target_local) = self.reexport_definition(*module, local);
        if let Some(verdict) = self.own_verdict(&target_module, target_local) {
            return self.own_verdict_clears(verdict, &target_module, target_local);
        }
        match self.mro_method_verdict(&target_module, target_local) {
            Inherited::Undefined => {
                self.reexports_non_definition((*module, local), (target_module, target_local))
            }
            inherited => inherited.is_safe(),
        }
    }

    /// Whether `written` re-exports something that is not a function or class, which
    /// whole-program treats as running no body. A chain cut short ends on a re-export.
    fn reexports_non_definition(
        &self,
        written: (ModuleName, &str),
        target: (ModuleName, &str),
    ) -> bool {
        target != written
            && !self.is_reexport(target.0, target.1)
            && !self
                .graph_only_stubs
                .is_some_and(|stubs| stubs.contains(&target.0))
    }

    /// Whether a plain function call is found and verified `Safe`.
    pub(crate) fn is_call_verified_safe(&self, func_name: &str) -> bool {
        match self.split_at_module(func_name) {
            Some((module, local)) => self.qualified_safe(&module, local),
            None => self.unqualified_safe(func_name),
        }
    }

    /// Like `is_call_verified_safe`, but an unqualified name never clears. An
    /// `Unknown*` call target means `func_name` is a best-effort textual name
    /// rather than a proven callee, so it must not clear on a same-named safe
    /// function in some resolved module (or in the global index). A qualified
    /// name is specific enough to trust, and clears exactly as it would for a
    /// resolved call, inherited methods included.
    fn is_call_verified_safe_no_unqualified(&self, func_name: &str) -> bool {
        self.split_at_module(func_name)
            .is_some_and(|(module, local)| self.qualified_safe(&module, local))
    }

    /// Whether `module` declares `local` decorator-verified-safe, once any
    /// re-export has been followed to where it is defined.
    fn decorator_safe_at(&self, module: &ModuleName, local: &str) -> bool {
        self.by_module
            .get(module)
            .is_some_and(|fs| lookup_decorator_in_safety_map(local, fs))
    }

    /// [`Self::decorator_safe_at`] the end of `module`.`local`'s re-export chain,
    /// passing a re-export of a non-definition as [`Self::qualified_safe`] does.
    fn qualified_decorator_safe(&self, module: &ModuleName, local: &str) -> bool {
        let target = self.reexport_definition(*module, local);
        let non_definition = self.own_verdict(module, local).is_none()
            && self.own_verdict(&target.0, target.1).is_none()
            && self.mro_method_verdict(&target.0, target.1) == Inherited::Undefined
            && self.reexports_non_definition((*module, local), target);
        // An inherited decorator never clears here, so one only some definitions have does not.
        non_definition
            || (self.decorator_safe_at(&target.0, target.1)
                && !self.is_partial(&target.0, target.1))
    }

    /// `is_decorator_call_verified_safe` restricted to a qualified name, for the
    /// same reason `is_call_verified_safe_no_unqualified` exists: an unbound
    /// short name has no proven callee to verify.
    fn is_decorator_call_verified_safe_no_unqualified(&self, func_name: &str) -> bool {
        self.split_at_module(func_name)
            .is_some_and(|(module, local)| self.qualified_decorator_safe(&module, local))
    }

    /// Whether a parameterized-decorator call is safe: the factory AND every
    /// immediate nested function must be `Safe`, since the factory runs its
    /// returned wrapper at decoration time. Never consults `globally_safe`
    /// (own-verdict only).
    pub(crate) fn is_decorator_call_verified_safe(&self, func_name: &str) -> bool {
        // A qualified name names a callee, so its own verdict is the answer and
        // the unqualified fallback below must not rescue a `false`.
        if let Some((module, local)) = self.split_at_module(func_name) {
            return self.qualified_decorator_safe(&module, local);
        }
        let Some(cache) = self.decorator_verdicts else {
            return self.scan_unqualified_decorator_safe(func_name);
        };
        if let Some(cached) = cache.entries.get(func_name) {
            return *cached;
        }
        let result = self.scan_unqualified_decorator_safe(func_name);
        cache.entries.insert(func_name.to_owned(), result);
        result
    }

    /// Whether any module has `func_name` as a decorator-verified-safe function.
    /// O(modules); callers should memoize by name (see `decorator_verdicts`).
    fn scan_unqualified_decorator_safe(&self, func_name: &str) -> bool {
        self.modules.iter().any(|module| {
            let (module, local) = self.reexport_definition(*module, func_name);
            self.decorator_safe_at(&module, local)
        })
    }

    /// Whether every callee a constructor call on `class_fqn` dispatches to
    /// clears for a call from `caller_module`. `None` when no record applies,
    /// or when one names no callee -- `all` over nothing is vacuously true, so
    /// an empty record would clear rather than abstain.
    ///
    /// Decided per callee rather than over their union: `UnsafeIfImported` is
    /// relative to the module defining the *callee*, and for an inherited or
    /// metaclass constructor that is not the module defining the class.
    fn recorded_constructor_clears_all(
        &self,
        class_fqn: &ModuleName,
        caller_module: &ModuleName,
    ) -> Option<bool> {
        let recorded = self.constructor_callees?.get(class_fqn)?;
        if recorded.is_empty() {
            return None;
        }
        let derived = recorded
            .iter(*class_fqn)
            .map(|(owner, method)| (owner, self.callee_verdict(&owner, method)));
        let extra = recorded
            .extra
            .iter()
            .map(|callee| (*callee, self.recorded_callee_verdict(callee)));
        Some(
            derived
                .chain(extra)
                .all(|(owner, verdict)| self.callee_verdict_clears(verdict, caller_module, &owner)),
        )
    }

    /// The verdict of a callee recorded by its full FQN, resolved the same way
    /// `callee_verdict` resolves a derived one.
    fn recorded_callee_verdict(&self, callee: &ModuleName) -> FunctionSafety {
        self.split_at_module(callee.as_str())
            .map_or(FunctionSafety::Unsafe, |(module, local)| {
                self.method_callee_verdict(&module, local)
            })
    }

    /// A recorded callee's verdict, treating one that no longer resolves as
    /// `Unsafe`: the map phase saw it run, so losing sight of it is not evidence
    /// that it is safe. The callee's own FQN is never built as a `ModuleName`,
    /// since interning it would outlive the lookup.
    fn callee_verdict(&self, owner: &ModuleName, method: &str) -> FunctionSafety {
        self.split_at_module(owner.as_str())
            .map_or(FunctionSafety::Unsafe, |(module, local)| {
                self.method_callee_verdict(&module, &format!("{local}.{method}"))
            })
    }

    /// `module`.`key`'s verdict as a recorded callee, `Unsafe` without an entry. One only
    /// some definitions of its class have also carries what the others inherit.
    fn method_callee_verdict(&self, module: &ModuleName, key: &str) -> FunctionSafety {
        let Some(verdict) = self.own_verdict(module, key) else {
            return FunctionSafety::Unsafe;
        };
        if !self.is_partial(module, key) {
            return verdict;
        }
        match self.mro_method_verdict(module, key) {
            // Judged against the class's module, an inherited `UnsafeIfImported` could clear
            // in it, though the ancestor defining it is elsewhere.
            Inherited::Defined(inherited) if inherited.has(FunctionSafety::UnsafeIfImported) => {
                verdict | inherited | FunctionSafety::Unsafe
            }
            Inherited::Defined(inherited) => verdict | inherited,
            // Where no analyzed ancestor defines it, the others run `object`'s or `type`'s.
            Inherited::Undefined => verdict,
            Inherited::Partly => FunctionSafety::Unsafe,
        }
    }

    /// Whether one callee's verdict lets the call clear. `UnsafeIfImported`
    /// means safe only within the module that defines that callee, so it clears
    /// only when the caller is that module.
    fn callee_verdict_clears(
        &self,
        verdict: FunctionSafety,
        caller_module: &ModuleName,
        callee_owner: &ModuleName,
    ) -> bool {
        if verdict == FunctionSafety::Safe {
            return true;
        }
        // Matching any ancestor package would let the importing module clear it
        // too, which is the opposite of what the verdict means.
        verdict == FunctionSafety::UnsafeIfImported
            && self
                .split_at_module(callee_owner.as_str())
                .is_some_and(|(defining, _)| &defining == caller_module)
    }

    /// Dispatch a cached error to the right verified-safe check, on the two
    /// properties that pick it: whether the call form also runs a returned
    /// wrapper, and whether the callee was bound to anything.
    pub(crate) fn is_error_verified_safe(&self, error: &SafetyError) -> bool {
        // The callee `metadata` may render with trailing `()` suffixes.
        let func_name = error.metadata.as_str().trim_end_matches("()");
        // Both fields, to guard against a stale artifact pairing them wrongly:
        // the kind and the flag travel separately through the cache.
        let parameterized_decorator = error.parameterized_decorator && error.is_decorator_call();

        match (error.kind, parameterized_decorator) {
            // Parameterized decorator without a proven binding.
            (ErrorKind::UnknownDecoratorCall, true) => {
                self.is_decorator_call_verified_safe_no_unqualified(func_name)
            }
            // The returned wrapper runs at decoration time too.
            (_, true) => self.is_decorator_call_verified_safe(func_name),
            // Nothing bound the callee, so do not treat the name as qualified.
            // `UnknownObject` belongs here for the same reason, and is not even a
            // call: it is an attribute access on a name the map could not resolve.
            (
                ErrorKind::UnknownFunctionCall
                | ErrorKind::UnknownMethodCall
                | ErrorKind::UnknownDecoratorCall
                | ErrorKind::UnknownObject,
                false,
            ) => self.is_call_verified_safe_no_unqualified(func_name),
            (_, false) => self.is_call_verified_safe(func_name),
        }
    }

    /// `Some(cleared)` when `error` is a call to a class with recorded
    /// constructor callees, `None` when no record applies and the general path
    /// decides.
    ///
    /// The recorded callees decide in both directions, overriding the class's
    /// aggregate verdict.
    ///
    /// `Unknown*` kinds are included because they are what the map emits
    /// for a class it could not bind. Resolved via an exact match on a
    /// recorded class FQN, so an unbound short name still cannot clear here.
    pub(crate) fn recorded_constructor_clears(
        &self,
        caller: ModuleName,
        error: &SafetyError,
    ) -> Option<bool> {
        match error.kind {
            ErrorKind::UnsafeFunctionCall
            | ErrorKind::UnknownFunctionCall
            | ErrorKind::UnsafeDecoratorCall
            | ErrorKind::UnknownDecoratorCall => {
                let func_name = error.metadata.as_str().trim_end_matches("()");
                let fqn = ModuleName::from_str(func_name);
                self.recorded_constructor_clears_all(&fqn, &caller)
            }
            _ => None,
        }
    }
}

/// What an inherited method resolves to across every lookup its class's MROs allow.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Inherited {
    /// No lookup reaches a definition.
    Undefined,
    /// Every lookup reaches one; their concerns combined.
    Defined(FunctionSafety),
    /// Only some lookups reach one, so the call cannot be verified.
    Partly,
}

impl From<Option<FunctionSafety>> for Inherited {
    fn from(found: Option<FunctionSafety>) -> Self {
        found.map_or(Inherited::Undefined, Inherited::Defined)
    }
}

impl Inherited {
    /// Two orders' outcomes as one, whichever order they are visited in.
    fn join(self, other: Inherited) -> Inherited {
        match (self, other) {
            (Inherited::Defined(a), Inherited::Defined(b)) => Inherited::Defined(a | b),
            (Inherited::Undefined, Inherited::Undefined) => Inherited::Undefined,
            _ => Inherited::Partly,
        }
    }

    fn is_safe(self) -> bool {
        matches!(self, Inherited::Defined(verdict) if verdict.is_safe())
    }
}

/// The end of `module`.`local`'s re-export chain, or the name itself. Stops at a
/// cycle, which a malformed cache could describe.
pub(crate) fn reexport_definition<'t: 'n, 'n>(
    targets: &ReExportTargets<'t>,
    module: ModuleName,
    local: &'n str,
) -> (ModuleName, &'n str) {
    let targets: &AHashMap<(ModuleName, &'n str), (ModuleName, &'n str)> = targets;
    let Some(&first) = targets.get(&(module, local)) else {
        return (module, local);
    };
    let mut current = first;
    let mut seen = AHashSet::from_iter([(module, local)]);
    while seen.insert(current)
        && let Some(&next) = targets.get(&current)
    {
        current = next;
    }
    current
}

/// Whether `module`.`local` re-exports a name from a module none of `modules`
/// is: a native extension, say, which whole-program finds no body to run in.
pub(crate) fn re_exports_bodiless(
    targets: &ReExportTargets<'_>,
    modules: &AHashSet<ModuleName>,
    module: ModuleName,
    local: &str,
) -> bool {
    let (defining, defined) = reexport_definition(targets, module, local);
    defining != module
        && !modules.contains(&defining)
        && !modules.contains(&defining.append_str(defined))
}

fn split_at_module_in<'n>(
    modules: &AHashSet<ModuleName>,
    func_name: &'n str,
) -> Option<(ModuleName, &'n str)> {
    enclosing_module(func_name, |m| modules.contains(m))
}

/// Whether a plain function call can be verified as safe using cached
/// per-function safety verdicts from the resolved modules.
#[doc(hidden)]
pub fn is_call_verified_safe(
    func_name: &str,
    resolved_modules: &AHashSet<ModuleName>,
    func_safety_by_module: &AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
) -> bool {
    SafetyResolver::new(resolved_modules, func_safety_by_module).is_call_verified_safe(func_name)
}

/// Whether a decorator is safe: safe itself AND every immediate (one level deep)
/// nested function is safe. For `deco`, `deco.builder` is checked; `deco.b.inner`
/// and `deco_helper` are not.
fn lookup_decorator_in_safety_map(
    local_name: &str,
    fs: &AHashMap<String, FunctionSafetyInfo>,
) -> bool {
    if !lookup_in_safety_map(local_name, fs) {
        return false;
    }
    // A class decorator returns the class, so its constructor methods (not
    // arbitrary nested defs) govern import-time safety; the aggregate-safe
    // factory verdict already reflects them.
    if is_class_like_entry(local_name, fs) {
        return true;
    }
    fs.iter().all(|(name, info)| {
        let is_immediate_child = name
            .strip_prefix(local_name)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|child| !child.contains('.'));
        !is_immediate_child || info.verdict == FunctionSafety::Safe
    })
}

/// The `function_safety` entry names of `local_name`'s constructor methods.
fn constructors(local_name: &str) -> impl Iterator<Item = String> + '_ {
    CONSTRUCTOR_METHODS
        .into_iter()
        .map(move |method| format!("{local_name}.{method}"))
}

/// Whether `local_name` names a class: it has a cached `__init__`/`__new__`.
fn is_class_like_entry(local_name: &str, fs: &AHashMap<String, FunctionSafetyInfo>) -> bool {
    constructors(local_name).any(|method| fs.contains_key(&method))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `fold_constructor_callees` drops a record naming no callee, so one cannot
    /// reach this through the reduce. The guard keeps the function right on its
    /// own, where `all` over no callees would otherwise clear vacuously.
    #[test]
    fn a_constructor_record_naming_no_callee_is_inconclusive() {
        let app = ModuleName::from_str("app");
        let class = ModuleName::from_str("app.Sub");
        let by_module = AHashMap::default();
        let modules = AHashSet::from_iter([app]);
        let callees = AHashMap::from_iter([(class, MergedConstructorCallees::default())]);
        let resolver = SafetyResolver::new(&modules, &by_module).with_constructor_callees(&callees);

        assert_eq!(
            resolver.recorded_constructor_clears_all(&class, &app),
            None,
            "an empty record means the map resolved nothing, not that the \
             constructor runs nothing"
        );
    }

    /// The flag and the kind travel separately through the cache, so an artifact
    /// written by another binary could pair them wrongly. The dispatch has to
    /// stay strict on its own rather than trusting the pairing.
    #[test]
    fn a_non_decorator_kind_carrying_the_flag_does_not_take_the_decorator_path() {
        let other = ModuleName::from_str("unrelated");
        let mut fns: AHashMap<String, FunctionSafetyInfo> = AHashMap::default();
        fns.insert(
            "f".to_owned(),
            FunctionSafetyInfo::new(FunctionSafety::Safe),
        );
        let mut by_module: AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>> =
            AHashMap::default();
        by_module.insert(other, fns);

        let modules: AHashSet<ModuleName> = AHashSet::from_iter([other]);
        let resolver = SafetyResolver::new(&modules, &by_module);

        let mut corrupt = SafetyError::new(
            ErrorKind::UnknownFunctionCall,
            "f".to_owned(),
            ruff_text_size::TextRange::default(),
        );
        corrupt.parameterized_decorator = true;
        assert!(
            !resolver.is_error_verified_safe(&corrupt),
            "an unbound call must stay on the no-unqualified path; taking the \
             decorator scan would clear it on a coincidental name"
        );
    }

    /// An unresolved decorator target is a textual name like any other
    /// `Unknown*`, so it must not clear on a same-named safe function
    /// elsewhere. This is the plain `@deco` form; the parameterized one takes
    /// the decorator path and is covered above it in the stack.
    #[test]
    fn an_unparameterized_unknown_decorator_does_not_clear_on_a_coincidental_name() {
        let other = ModuleName::from_str("unrelated");
        let mut fns: AHashMap<String, FunctionSafetyInfo> = AHashMap::default();
        fns.insert(
            "deco".to_owned(),
            FunctionSafetyInfo::new(FunctionSafety::Safe),
        );
        let mut by_module: AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>> =
            AHashMap::default();
        by_module.insert(other, fns);

        let modules: AHashSet<ModuleName> = AHashSet::from_iter([other]);
        let resolver = SafetyResolver::new(&modules, &by_module);

        let unbound = SafetyError::new(
            ErrorKind::UnknownDecoratorCall,
            "deco".to_owned(),
            ruff_text_size::TextRange::default(),
        );
        assert!(
            !resolver.is_error_verified_safe(&unbound),
            "`deco` was never bound to a callee; a same-named safe function in \
             `unrelated` is a coincidence, not evidence"
        );

        // The qualified form names a callee, so it still clears.
        let bound = SafetyError::new(
            ErrorKind::UnknownDecoratorCall,
            "unrelated.deco".to_owned(),
            ruff_text_size::TextRange::default(),
        );
        assert!(resolver.is_error_verified_safe(&bound));
    }

    /// An `Unknown*` target is a textual name, not a proven callee, so it must
    /// not clear on a same-named safe function elsewhere.
    #[test]
    fn an_unqualified_unknown_decorator_call_does_not_clear_on_a_coincidental_name() {
        let other = ModuleName::from_str("unrelated");
        let mut fns: AHashMap<String, FunctionSafetyInfo> = AHashMap::default();
        fns.insert(
            "deco".to_owned(),
            FunctionSafetyInfo::new(FunctionSafety::Safe),
        );
        let mut by_module: AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>> =
            AHashMap::default();
        by_module.insert(other, fns);

        let modules: AHashSet<ModuleName> = AHashSet::from_iter([other]);
        let resolver = SafetyResolver::new(&modules, &by_module);

        let mut unbound = SafetyError::new(
            ErrorKind::UnknownDecoratorCall,
            "deco".to_owned(),
            ruff_text_size::TextRange::default(),
        );
        unbound.parameterized_decorator = true;
        assert!(
            !resolver.is_error_verified_safe(&unbound),
            "`deco` was never bound to a callee; a same-named safe function in \
             `unrelated` is a coincidence, not evidence"
        );

        // The qualified form names a callee, so it still clears.
        let mut bound = SafetyError::new(
            ErrorKind::UnknownDecoratorCall,
            "unrelated.deco".to_owned(),
            ruff_text_size::TextRange::default(),
        );
        bound.parameterized_decorator = true;
        assert!(resolver.is_error_verified_safe(&bound));
    }

    #[test]
    fn an_unqualified_decorator_does_not_clear_on_a_reexport_of_a_non_definition() {
        let m = ModuleName::from_str("m");
        let functools = ModuleName::from_str("functools");
        let by_module = AHashMap::default();
        let modules = AHashSet::from_iter([m]);
        let targets: ReExportTargets = AHashMap::from_iter([((m, "cache"), (functools, "cache"))]);
        let resolver = SafetyResolver::new(&modules, &by_module).with_reexport_targets(&targets);

        assert!(
            !resolver.is_decorator_call_verified_safe("cache"),
            "`m` importing a same-named `cache` says nothing about an unbound `@cache(...)`"
        );
    }

    #[test]
    fn a_local_definition_wins_over_its_reexport() {
        let m = ModuleName::from_str("m");
        let speedups = ModuleName::from_str("_speedups");
        let fns = AHashMap::from_iter([(
            "escape".to_owned(),
            FunctionSafetyInfo::new(FunctionSafety::Unsafe),
        )]);
        let by_module = AHashMap::from_iter([(m, fns)]);
        let modules = AHashSet::from_iter([m]);
        let targets: ReExportTargets = AHashMap::from_iter([((m, "escape"), (speedups, "escape"))]);
        let resolver = SafetyResolver::new(&modules, &by_module).with_reexport_targets(&targets);

        assert!(
            !resolver.is_call_verified_safe("m.escape"),
            "the `except ImportError` fallback `m.escape` is unsafe and whole-program checks it"
        );
    }

    /// No re-export target has a dotted local today, so this keeps the decorator
    /// path from diverging from `qualified_safe` should one ever appear.
    #[test]
    fn a_reexport_of_an_inherited_method_is_not_a_non_definition() {
        let facade = ModuleName::from_str("facade");
        let lib = ModuleName::from_str("lib");
        let lib_fns = AHashMap::from_iter([(
            "BaseRegistry.register".to_owned(),
            FunctionSafetyInfo::new(FunctionSafety::Unsafe),
        )]);
        let by_module = AHashMap::from_iter([(lib, lib_fns)]);
        let modules = AHashSet::from_iter([facade, lib]);
        let class_bases = ClassHierarchy::from(AHashMap::from_iter([(
            ModuleName::from_str("lib.SubRegistry"),
            vec![ModuleName::from_str("lib.BaseRegistry")],
        )]));
        let targets: ReExportTargets =
            AHashMap::from_iter([((facade, "deco"), (lib, "SubRegistry.register"))]);
        let inherited = InheritedVerdictMap::new(&class_bases, &modules, &by_module);
        let resolver = SafetyResolver::new(&modules, &by_module)
            .with_inherited(&inherited)
            .with_reexport_targets(&targets);

        assert!(
            !resolver.is_call_verified_safe("facade.deco"),
            "the call inherits the unsafe `BaseRegistry.register`"
        );
        assert!(
            !resolver.is_decorator_call_verified_safe("facade.deco"),
            "and so must `@facade.deco(...)`: an inherited method is a definition"
        );
    }

    #[test]
    fn an_inherited_method_one_base_list_cannot_reach_is_unverified() {
        let lib = ModuleName::from_str("lib");
        let sub = ModuleName::from_str("sub");
        let by_module = AHashMap::from_iter([
            (
                lib,
                AHashMap::from_iter([(
                    "A.m".to_owned(),
                    FunctionSafetyInfo::new(FunctionSafety::Safe),
                )]),
            ),
            (sub, AHashMap::default()),
        ]);
        let modules = AHashSet::from_iter([lib, sub]);
        let (base, a, external) = (
            ModuleName::from_str("sub.Base"),
            ModuleName::from_str("lib.A"),
            ModuleName::from_str("ext.X"),
        );
        let class_bases = ClassHierarchy {
            bases: AHashMap::from_iter([(base, vec![external, a])]),
            variants: AHashMap::from_iter([(base, vec![vec![external], vec![a]])]),
            ..ClassHierarchy::default()
        };
        let inherited = InheritedVerdictMap::new(&class_bases, &modules, &by_module);
        let resolver = SafetyResolver::new(&modules, &by_module).with_inherited(&inherited);

        assert!(
            !resolver.is_call_verified_safe("sub.Base.m"),
            "under `Base(ext.X)` the method comes from an unanalyzed base"
        );
    }

    #[test]
    fn orders_join_every_concern_in_either_order() {
        let (unsafe_, if_imported) = (
            Inherited::Defined(FunctionSafety::Unsafe),
            Inherited::Defined(FunctionSafety::UnsafeIfImported),
        );
        let both = Inherited::Defined(FunctionSafety::Unsafe | FunctionSafety::UnsafeIfImported);
        assert_eq!(unsafe_.join(if_imported), both);
        assert_eq!(if_imported.join(unsafe_), both);
        assert_eq!(
            unsafe_.join(Inherited::Undefined),
            Inherited::Partly,
            "an order with no definition leaves the call unverified"
        );
    }

    #[test]
    fn a_reexport_of_an_inherited_method_one_base_list_cannot_reach_is_unverified() {
        let (lib, sub, pkg) = (
            ModuleName::from_str("lib"),
            ModuleName::from_str("sub"),
            ModuleName::from_str("pkg"),
        );
        let by_module = AHashMap::from_iter([
            (
                lib,
                AHashMap::from_iter([(
                    "A.m".to_owned(),
                    FunctionSafetyInfo::new(FunctionSafety::Safe),
                )]),
            ),
            (sub, AHashMap::default()),
            (pkg, AHashMap::default()),
        ]);
        let modules = AHashSet::from_iter([lib, sub, pkg]);
        let (base, a, external) = (
            ModuleName::from_str("sub.Base"),
            ModuleName::from_str("lib.A"),
            ModuleName::from_str("ext.X"),
        );
        let class_bases = ClassHierarchy {
            bases: AHashMap::from_iter([(base, vec![external, a])]),
            variants: AHashMap::from_iter([(base, vec![vec![external], vec![a]])]),
            ..ClassHierarchy::default()
        };
        let targets: ReExportTargets<'_> = AHashMap::from_iter([((pkg, "m"), (sub, "Base.m"))]);
        let inherited = InheritedVerdictMap::new(&class_bases, &modules, &by_module);
        let resolver = SafetyResolver::new(&modules, &by_module)
            .with_inherited(&inherited)
            .with_reexport_targets(&targets);

        assert!(
            !resolver.is_call_verified_safe("pkg.m"),
            "`pkg.m` is `Base.m`, a method under `Base(lib.A)`, not a non-definition"
        );
        assert!(
            !resolver.is_decorator_call_verified_safe("pkg.m"),
            "as a decorator too"
        );
    }

    #[test]
    fn a_reexport_chain_that_never_ends_does_not_clear() {
        let a = ModuleName::from_str("a");
        let b = ModuleName::from_str("b");
        let c = ModuleName::from_str("c");
        let by_module = AHashMap::default();
        let modules = AHashSet::from_iter([a, b, c]);
        let targets: ReExportTargets = AHashMap::from_iter([
            ((a, "f"), (b, "f")),
            ((b, "f"), (c, "f")),
            ((c, "f"), (a, "f")),
        ]);
        let resolver = SafetyResolver::new(&modules, &by_module).with_reexport_targets(&targets);

        assert!(
            !resolver.is_call_verified_safe("a.f"),
            "a cycle reaches no definition, so it cannot prove there is no body"
        );
    }

    #[test]
    fn an_inherited_unsafe_if_imported_constructor_does_not_clear_in_the_class_module() {
        let (pkg, bases) = (ModuleName::from_str("pkg"), ModuleName::from_str("bases"));
        let class = ModuleName::from_str("pkg.Base");
        let by_module = AHashMap::from_iter([
            (
                pkg,
                AHashMap::from_iter([(
                    "Base.__init__".to_owned(),
                    FunctionSafetyInfo::new(FunctionSafety::Safe),
                )]),
            ),
            (
                bases,
                AHashMap::from_iter([(
                    "Parent.__init__".to_owned(),
                    FunctionSafetyInfo::new(FunctionSafety::UnsafeIfImported),
                )]),
            ),
        ]);
        let modules = AHashSet::from_iter([pkg, bases]);
        let hierarchy = ClassHierarchy {
            bases: AHashMap::from_iter([(class, vec![ModuleName::from_str("bases.Parent")])]),
            partial_members: AHashMap::from_iter([(
                pkg,
                AHashSet::from_iter(["Base.__init__".to_owned()]),
            )]),
            ..ClassHierarchy::default()
        };
        let mut recorded = MergedConstructorCallees::default();
        recorded.add(crate::cache::ConstructorCallees {
            metaclass: None,
            mask: crate::cache::own_constructor_bit("__init__"),
            extra: vec![],
        });
        let callees = AHashMap::from_iter([(class, recorded)]);
        let inherited = InheritedVerdictMap::new(&hierarchy, &modules, &by_module);
        let resolver = SafetyResolver::new(&modules, &by_module)
            .with_inherited(&inherited)
            .with_constructor_callees(&callees);

        assert_eq!(
            resolver.recorded_constructor_clears_all(&class, &pkg),
            Some(false),
            "the `pkg` without `__init__` runs `bases.Parent.__init__`, which mutates `bases`"
        );
    }
}
