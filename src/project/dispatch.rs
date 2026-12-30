/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Syntactic call candidates and resolved callable, MRO, and constructor dispatch.

use pyrefly_python::module_name::ModuleName;
use rayon::prelude::*;
use ruff_python_ast::name::Name;

use crate::cache::CONSTRUCTOR_METHODS;
use crate::cache::ConstructorCallees;
use crate::cache::constructor_mask_bits;
use crate::class::Class;
use crate::class::ClassTable;
use crate::class::FieldKind;
use crate::effects::Effect;
use crate::effects::EffectKind;
use crate::hasher::AHashMap;
use crate::mro::c3_linearize;
use crate::project::info::ProjectInfo;
use crate::traits::ModuleNameExt;

/// What reading an attribute on an instance of a class runs, found through its class bodies.
#[derive(Debug, PartialEq)]
pub(super) enum ClassAttr {
    /// The first class body in the MRO binding it has a property: this getter runs.
    Getter(ModuleName),
    /// The first binding is not a property, or no class body in the MRO binds it.
    NoGetter,
    /// The MRO reaches a base this project cannot see before any body binds it.
    Unseen,
}

/// What `type.__call__` runs on the metaclass when a `class` statement creates a class.
pub(crate) const METACLASS_CREATION_METHODS: [&str; 2] = ["__new__", "__init__"];

/// The functions a constructor call to `cls_name` may dispatch to, in the
/// order `check_constructor_call` checks them: `CONSTRUCTOR_METHODS` on the
/// metaclass (if the class has one), then the same set on the class itself.
/// Mirrors the candidate set `ConstructorCallees` masks, so the direct and
/// cache-backed paths dispatch to the same callees. Names are syntactic;
/// `ProjectInfo::constructor_methods` resolves them through the MRO.
/// TODO: `iter_callees` still uses the syntactic names.
fn constructor_method_names(
    cls_name: ModuleName,
    classes: &ClassTable,
) -> impl Iterator<Item = ModuleName> {
    let metaclass = classes.lookup(&cls_name).and_then(|cls| cls.metaclass);
    metaclass
        .into_iter()
        .flat_map(|mcls| CONSTRUCTOR_METHODS.map(|method| mcls.append_str(method)))
        .chain(CONSTRUCTOR_METHODS.map(|method| cls_name.append_str(method)))
}

/// The method `name` calls and its kind: its class's own definition, else the
/// nearest one along the MRO, following a re-exported class to its definition.
fn lookup_method<'c>(
    name: ModuleName,
    classes: &'c ClassTable,
    class_bases: &AHashMap<ModuleName, Vec<ModuleName>>,
    re_exports: &AHashMap<ModuleName, ModuleName>,
) -> Option<(ModuleName, &'c FieldKind)> {
    let (class, leaf) = name.split_attr()?;
    let (class, cls, aliased) = match classes.lookup(&class) {
        Some(cls) => (class, cls, false),
        None => {
            let target = *re_exports.get(&class)?;
            (target, classes.lookup(&target)?, true)
        }
    };
    if let Some(field) = cls.get_field(&leaf) {
        let method = if aliased { class.append(&leaf) } else { name };
        return Some((method, &field.kind));
    }
    lookup_inherited_method(class, &leaf, classes, class_bases)
}

/// The nearest definition of `leaf` along `class`'s MRO, skipping `class`'s own.
fn lookup_inherited_method<'c>(
    class: ModuleName,
    leaf: &Name,
    classes: &'c ClassTable,
    class_bases: &AHashMap<ModuleName, Vec<ModuleName>>,
) -> Option<(ModuleName, &'c FieldKind)> {
    // c3_linearize allocates, so skip classes without bases as `resolve_inherited` does.
    if !class_bases.contains_key(&class) {
        return None;
    }
    c3_linearize(class_bases, &class)
        .into_iter()
        .skip(1)
        .find_map(|base| {
            let kind = &classes.lookup(&base)?.get_field(leaf)?.kind;
            Some((base.append(leaf), kind))
        })
}

/// Number of implicit leading parameters (the receiver) a call to a method of
/// `kind` skips, or `None` when `kind` is not callable as a method.
fn receiver_offset(kind: &FieldKind, bound: bool) -> Option<usize> {
    match kind {
        FieldKind::StaticMethod => Some(0),
        FieldKind::ClassMethod => Some(1),
        FieldKind::InstanceMethod => Some(usize::from(bound)),
        _ => None,
    }
}

/// Yield each `(callee, arg_offset)` a call binds to: the function(s) whose
/// parameters the call's explicit arguments map to, paired with the number of
/// implicit leading parameters (the receiver) to skip. The call's name is
/// resolved through `re_exports` first, so an alias of a class reaches its constructor.
pub(super) fn iter_callees<'a>(
    eff: &'a Effect,
    classes: &'a ClassTable,
    class_bases: &AHashMap<ModuleName, Vec<ModuleName>>,
    re_exports: &AHashMap<ModuleName, ModuleName>,
) -> impl Iterator<Item = (ModuleName, usize)> + 'a {
    let name = re_exports.get(&eff.name).copied().unwrap_or(eff.name);
    let is_method = matches!(
        eff.kind,
        EffectKind::MethodCall | EffectKind::UnboundMethodCall | EffectKind::SuperMethodCall
    );
    let is_constructor = !is_method && classes.contains(&name);

    // Constructor calls dispatch to each constructor method (offset 1); empty
    // for non-constructor calls.
    let constructors = is_constructor
        .then(|| constructor_method_names(name, classes))
        .into_iter()
        .flatten()
        .map(|method| (method, 1));

    let method = match eff.kind {
        _ if is_constructor => None,
        // A `super()` call is recorded under the caller's own method; lookup starts above it.
        EffectKind::SuperMethodCall => name
            .split_attr()
            .and_then(|(class, leaf)| lookup_inherited_method(class, &leaf, classes, class_bases)),
        _ => lookup_method(name, classes, class_bases, re_exports),
    };
    let name = method.map_or(name, |(method, _)| method);
    let offset_of = |bound| method.and_then(|(_, kind)| receiver_offset(kind, bound));

    // Method / plain function calls resolve to a single callee at one or two
    // offsets; empty for constructor calls.
    let (offset, extra_offset) = match eff.kind {
        _ if is_constructor => (None, None),
        // A `super()` call is bound.
        EffectKind::MethodCall | EffectKind::SuperMethodCall => match offset_of(true) {
            Some(offset) => (Some(offset), None),
            // Unknown kind (e.g. a builtin / third-party class): assume an
            // implicit receiver, as bound calls usually have one.
            None => (Some(1), None),
        },
        EffectKind::UnboundMethodCall => match offset_of(false) {
            Some(offset) => (Some(offset), None),
            // Unknown kind: the receiver may be explicit (0) or implicit (1), so
            // consider both to avoid missing a mutated parameter.
            None => (Some(0), Some(1)),
        },
        _ => (Some(offset_of(false).unwrap_or(0)), None),
    };
    let single = offset
        .into_iter()
        .chain(extra_offset)
        .map(move |offset| (name, offset));

    constructors.chain(single)
}

impl ProjectInfo {
    pub(super) fn contains_callable(&self, name: &ModuleName) -> bool {
        if self.functions.contains_key(name) || self.classes.contains(name) {
            return true;
        }
        let call_name = self.methods.get(name).copied().unwrap_or(*name);
        if self.functions.contains_key(&call_name) || self.classes.contains(&call_name) {
            true
        } else {
            self.re_exports.contains_key(&call_name)
        }
    }

    /// [`iter_callees`] against this project's classes and aliases.
    pub(super) fn callees<'a>(
        &'a self,
        eff: &'a Effect,
    ) -> impl Iterator<Item = (ModuleName, usize)> + 'a {
        iter_callees(eff, &self.classes, &self.class_bases, &self.re_exports)
    }

    pub(super) fn resolve_callable(&self, name: &ModuleName) -> Option<ModuleName> {
        if self.functions.contains_key(name) || self.classes.contains(name) {
            return Some(*name);
        }
        let call_name = self.methods.get(name).copied().unwrap_or(*name);
        if self.functions.contains_key(&call_name) || self.classes.contains(&call_name) {
            return Some(call_name);
        }
        if let Some(target) = self.re_exports.get(&call_name) {
            // A re-exported name has no effects of its own; its definition does.
            return Some(*target);
        }
        let (class, method) = name.split_attr()?;
        if self.classes.contains(&class) {
            return self.resolve_inherited(&class, method.as_str());
        }
        let target = self.re_exports.get(&class)?;
        if !self.classes.contains(target) {
            return None;
        }
        self.resolve_callable(&target.append(&method))
    }

    pub(super) fn resolve_class_attr(&self, class: ModuleName, attr: &Name) -> ClassAttr {
        self.resolve_class_attr_where(class, attr, |_| true)
    }

    /// The getter reading `attr` on an instance of `class` runs, when every class body the
    /// lookup reads is in `module`: a library's map then sees the same chain.
    pub(super) fn module_local_getter(
        &self,
        class: ModuleName,
        attr: &Name,
        module: &ModuleName,
    ) -> Option<ModuleName> {
        match self.resolve_class_attr_where(class, attr, |body| body.module == *module) {
            ClassAttr::Getter(getter) => Some(getter),
            ClassAttr::NoGetter | ClassAttr::Unseen => None,
        }
    }

    /// What reading `attr` on an instance of `class` finds in C3 order, a body failing
    /// `visible` counting as unseen. A `builtins` base does not define a user getter.
    fn resolve_class_attr_where(
        &self,
        class: ModuleName,
        attr: &Name,
        visible: impl Fn(&Class) -> bool,
    ) -> ClassAttr {
        let class = self.re_exports.get(&class).copied().unwrap_or(class);
        let own = [class];
        for &class in self.mro(&class).unwrap_or(&own) {
            if class.as_str().starts_with("builtins.") {
                continue;
            }
            let Some(body) = self.classes.lookup(&class).filter(|body| visible(body)) else {
                return ClassAttr::Unseen;
            };
            match body.binding(attr) {
                Some(true) => return ClassAttr::Getter(class.append(attr)),
                Some(false) => return ClassAttr::NoGetter,
                None => {}
            }
        }
        ClassAttr::NoGetter
    }

    /// The nearest ancestor's definition of `method`, skipping `class`'s own.
    fn resolve_inherited(&self, class: &ModuleName, method: &str) -> Option<ModuleName> {
        self.mro(class)?
            .iter()
            .skip(1)
            .map(|base| base.append_str(method))
            .find(|candidate| self.contains_callable(candidate))
    }

    /// `class`'s C3 MRO, starting with `class`, or `None` for a class without bases.
    fn mro(&self, class: &ModuleName) -> Option<&[ModuleName]> {
        let mro = self.mros.get(class)?;
        Some(mro.get_or_init(|| c3_linearize(&self.class_bases, class).into()))
    }

    /// The definition an implicit dispatch above `name`'s class runs: `name` is
    /// a method on the class the statement is written in, and lookup starts
    /// above it. Zero-argument `super()` and class creation both dispatch this
    /// way — the latter because `type.__new__` calls
    /// `super().__init_subclass__`.
    pub(super) fn resolve_dispatch_above(&self, name: &ModuleName) -> Option<ModuleName> {
        let (class, method) = name.split_attr()?;
        self.resolve_inherited(&class, method.as_str())
    }

    /// The metaclass a `class` statement calls: the first `metaclass=` declared
    /// along its MRO, which starts with the class itself.
    fn creation_metaclass(&self, class: &ModuleName) -> Option<ModuleName> {
        let Some(mro) = self.mro(class) else {
            return self.classes.lookup(class)?.metaclass;
        };
        mro.iter()
            .find_map(|cls| self.classes.lookup(cls)?.metaclass)
    }

    /// The metaclass methods a `class` statement runs. `name` is the
    /// `<class>.__init_subclass__` a `ClassCreation` effect is recorded under.
    pub(super) fn metaclass_creation_callees(&self, name: &ModuleName) -> Vec<ModuleName> {
        let Some((class, _)) = name.split_attr() else {
            return Vec::new();
        };
        self.creation_metaclass(&class)
            .into_iter()
            .flat_map(|metaclass| {
                METACLASS_CREATION_METHODS
                    .iter()
                    .filter_map(move |method| self.resolve_callable(&metaclass.append_str(method)))
            })
            .collect()
    }

    /// Every class paired with the functions its constructor call dispatches to,
    /// keeping only those that resolve to something this analysis can see. An
    /// entry with no resolvable callee is dropped: reduce must fall back to its
    /// own lookup there rather than read the empty list as "nothing runs".
    pub(super) fn resolved_constructor_callees(&self) -> Vec<(ModuleName, ConstructorCallees)> {
        self.classes
            .par_keys()
            .filter_map(|cls_name| {
                let recorded = self.resolve_constructor_callees(*cls_name);
                (!recorded.is_empty()).then_some((*cls_name, recorded))
            })
            .collect()
    }

    /// Which of `cls_name`'s candidate constructor callees resolve to something
    /// this analysis can see. The metaclass is recorded only when one of its
    /// methods resolved, so an entry never carries a name none of its bits use.
    fn resolve_constructor_callees(&self, cls_name: ModuleName) -> ConstructorCallees {
        let metaclass = self.classes.lookup(&cls_name).and_then(|cls| cls.metaclass);
        let metaclass_mask = metaclass.map_or(0, |mcls| {
            constructor_mask_bits(mcls, 0, &CONSTRUCTOR_METHODS, |m| self.contains_callable(m))
        });
        let own_mask = constructor_mask_bits(
            cls_name,
            CONSTRUCTOR_METHODS.len(),
            &CONSTRUCTOR_METHODS,
            |m| self.contains_callable(m),
        );
        ConstructorCallees {
            metaclass: (metaclass_mask != 0).then_some(metaclass).flatten(),
            mask: metaclass_mask | own_mask,
            extra: self.inherited_constructor_callees(cls_name),
        }
    }

    /// The constructor callees the mask cannot name: the ones a class inherits,
    /// whose owner is neither the class nor its metaclass. `resolve_callable`
    /// walks the MRO, so this names the ancestor that actually defines the
    /// method rather than the first base that mentions it.
    fn inherited_constructor_callees(&self, cls_name: ModuleName) -> Vec<ModuleName> {
        CONSTRUCTOR_METHODS
            .iter()
            .filter_map(|method| {
                let own = cls_name.append_str(method);
                let resolved = self.resolve_callable(&own)?;
                (resolved != own).then_some(resolved)
            })
            .collect()
    }

    /// The functions a constructor call to `cls_name` runs, each resolved through
    /// the MRO, so an inherited `__init__` names the ancestor that defines it.
    pub(super) fn constructor_methods(
        &self,
        cls_name: ModuleName,
    ) -> impl Iterator<Item = ModuleName> {
        constructor_method_names(cls_name, &self.classes)
            .map(|method| self.resolve_callable(&method).unwrap_or(method))
    }
    /// The callee a call effect dispatches to, or `None` when the project view
    /// cannot name one. A `super()` call or a class statement resolves through the
    /// MRO above the name it was recorded under, which is never the callee.
    pub(super) fn call_graph_target(
        &self,
        eff: &Effect,
        is_node: impl Fn(&ModuleName) -> bool,
    ) -> Option<ModuleName> {
        match eff.kind {
            EffectKind::SuperMethodCall | EffectKind::ClassCreation => {
                self.resolve_dispatch_above(&eff.name)
            }
            _ if is_node(&eff.name) => Some(eff.name),
            _ => self.resolve_callable(&eff.name),
        }
    }
}
