/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A module can ship in several libraries with different contents, and which library's copy
//! is loaded at runtime is unknown. A constructor call's recorded callees clear only if what
//! it runs clears whichever copy of the class is loaded, checked over every small combination
//! of a constructor only some copies define and what the others inherit. A copy whose lookup
//! finds nothing runs `object`'s.

#[cfg(test)]
mod tests {
    use lifeguard::cache::ConstructorCallees;
    use lifeguard::cache::own_constructor_bit;
    use lifeguard::hasher::AHashMap;
    use lifeguard::hasher::AHashSet;
    use lifeguard::module_safety::FunctionSafety;
    use lifeguard::module_safety::FunctionSafetyInfo;
    use lifeguard::mro::ClassHierarchy;
    use lifeguard::pyrefly::module_name::ModuleName;
    use lifeguard::test_lib::SpecFacts;

    /// One class's `__init__`: its verdict, whether only some copies define it, and whether
    /// it is defined in the calling module.
    #[derive(Clone, Copy, Debug)]
    struct Def {
        verdict: FunctionSafety,
        partial: bool,
        in_caller: bool,
    }

    type Order = Vec<Option<Def>>;

    const VERDICTS: [FunctionSafety; 3] = [
        FunctionSafety::Safe,
        FunctionSafety::UnsafeIfImported,
        FunctionSafety::Unsafe,
    ];

    fn defs() -> Vec<Option<Def>> {
        let mut defs = vec![None];
        for verdict in VERDICTS {
            for partial in [true, false] {
                for in_caller in [true, false] {
                    defs.push(Some(Def {
                        verdict,
                        partial,
                        in_caller,
                    }));
                }
            }
        }
        defs
    }

    /// No order, one order of up to two ancestors, or two orders of up to one each.
    fn order_sets() -> Vec<Vec<Order>> {
        let short: Vec<Order> = std::iter::once(vec![])
            .chain(defs().into_iter().map(|d| vec![d]))
            .collect();
        let long = defs()
            .into_iter()
            .flat_map(|a| defs().into_iter().map(move |b| vec![a, b]));
        let mut sets = vec![vec![]];
        sets.extend(short.iter().cloned().chain(long).map(|order| vec![order]));
        for a in &short {
            for b in &short {
                sets.push(vec![a.clone(), b.clone()]);
            }
        }
        sets
    }

    fn clears(def: &Def) -> bool {
        def.verdict == FunctionSafety::Safe
            || (def.verdict == FunctionSafety::UnsafeIfImported && def.in_caller)
    }

    /// Each copy's ancestors along `order`: a partial `__init__` is present or absent.
    fn worlds(order: &[Option<Def>]) -> Vec<Vec<Option<Def>>> {
        order.iter().fold(vec![vec![]], |worlds, slot| {
            let here = match slot {
                Some(d) if d.partial => vec![Some(*d), None],
                slot => vec![*slot],
            };
            worlds
                .iter()
                .flat_map(|w| {
                    here.iter().map(move |h| {
                        let mut w = w.clone();
                        w.push(*h);
                        w
                    })
                })
                .collect()
        })
    }

    fn spec(own: Option<Def>, orders: &[Order]) -> bool {
        let Some(own) = own else {
            return false;
        };
        if !own.partial {
            return clears(&own);
        }
        let inherited: Vec<Option<Def>> = if orders.is_empty() {
            vec![None]
        } else {
            orders
                .iter()
                .flat_map(|order| worlds(order))
                .map(|world| world.into_iter().flatten().next())
                .collect()
        };
        clears(&own) && inherited.iter().flatten().all(clears)
    }

    /// The merged facts for one case: `pkg.Base` with `own`, called from `pkg` when `own` is
    /// in the caller's module, else from `app`; ancestor `k`,`i` is `A{k}{i}`. With
    /// `inherited`, the call constructs `child.Child(pkg.Base)`, which records the same
    /// `__init__` as a callee it inherits.
    fn facts(
        own: Option<Def>,
        orders: &[Order],
        inherited: bool,
    ) -> (SpecFacts, ModuleName, ModuleName) {
        let pkg = ModuleName::from_str("pkg");
        let caller = if own.is_some_and(|o| o.in_caller) {
            pkg
        } else {
            ModuleName::from_str("app")
        };
        let base = ModuleName::from_str("pkg.Base");
        let child = ModuleName::from_str("child.Child");
        let mut facts = SpecFacts {
            modules: AHashSet::from_iter([pkg, caller, ModuleName::from_str("child")]),
            ..SpecFacts::default()
        };
        let mut define = |module: ModuleName, key: String, def: &Def| {
            facts.modules.insert(module);
            facts
                .by_module
                .entry(module)
                .or_default()
                .insert(key.clone(), FunctionSafetyInfo::new(def.verdict));
            if def.partial {
                facts
                    .hierarchy
                    .partial_members
                    .entry(module)
                    .or_default()
                    .insert(key);
            }
        };
        if let Some(own) = &own {
            define(pkg, "Base.__init__".to_owned(), own);
        }
        let mut lists = Vec::new();
        for (k, order) in orders.iter().enumerate() {
            let mut list = Vec::new();
            for (i, slot) in order.iter().enumerate() {
                let name = format!("A{k}{i}");
                let module = match slot {
                    Some(d) if d.in_caller => caller,
                    _ => ModuleName::from_str(&format!("a{k}{i}")),
                };
                if let Some(d) = slot {
                    define(module, format!("{name}.__init__"), d);
                }
                list.push(ModuleName::from_str(&format!("{module}.{name}")));
            }
            lists.push(list);
        }
        facts.hierarchy = ClassHierarchy {
            bases: AHashMap::from_iter([(base, lists.concat()), (child, vec![base])]),
            variants: if lists.len() > 1 {
                AHashMap::from_iter([(base, lists)])
            } else {
                AHashMap::default()
            },
            ..std::mem::take(&mut facts.hierarchy)
        };
        let (class, record) = if inherited {
            let callee = ModuleName::from_str("pkg.Base.__init__");
            (
                child,
                ConstructorCallees {
                    metaclass: None,
                    mask: 0,
                    extra: vec![callee],
                },
            )
        } else {
            (
                base,
                ConstructorCallees {
                    metaclass: None,
                    mask: own_constructor_bit("__init__"),
                    extra: vec![],
                },
            )
        };
        facts.constructor_callees = vec![(class, record)];
        (facts, class, caller)
    }

    #[test]
    fn a_recorded_constructor_clears_only_when_every_copy_does() {
        let mut checked = 0;
        let mut cleared: usize = 0;
        for (orders, inherited) in order_sets()
            .into_iter()
            .flat_map(|orders| [(orders.clone(), false), (orders, true)])
        {
            for own in defs() {
                let (facts, class, caller) = facts(own, &orders, inherited);
                let clears = facts
                    .recorded_constructor_clears(class, caller)
                    .expect("the record names `__init__`");
                let spec = spec(own, &orders);
                assert!(
                    !clears || spec,
                    "cleared though a copy runs a constructor that does not: own {own:?}, orders {orders:?}, inherited {inherited}"
                );
                // Every copy defines it alike, so the resolver can be exact.
                assert!(
                    own.is_some_and(|o| o.partial) || clears == spec,
                    "did not clear though every copy runs a constructor that does: own {own:?}, orders {orders:?}, inherited {inherited}"
                );
                cleared += usize::from(clears);
                checked += 1;
            }
        }
        assert_eq!(checked, 380 * 13 * 2, "every case of the grid ran");
        // Pinned: a change here is a change in what the resolver answers. Check which cases
        // moved, then update.
        assert_eq!(cleared, 2556, "cases that clear");
    }

    #[test]
    fn a_constructor_only_some_copies_define_over_the_builtin_clears() {
        for (in_caller, inherited) in [(true, false), (false, false), (true, true), (false, true)] {
            let own = Some(Def {
                verdict: FunctionSafety::Safe,
                partial: true,
                in_caller,
            });
            let orders = [vec![None]];
            let (facts, class, caller) = facts(own, &orders, inherited);
            assert_eq!(
                facts.recorded_constructor_clears(class, caller),
                Some(true),
                "the copies without `__init__` run `object.__init__`"
            );
        }
    }
}
