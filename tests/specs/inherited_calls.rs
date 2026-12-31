/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A module can ship in several libraries with different contents, and which library's copy
//! is loaded at runtime is unknown. A qualified call or decorator clears only if the name
//! resolves to a safe definition whichever copy of each class is loaded, checked over every
//! small combination of a method only some copies define, the class's linearizations, and a
//! re-export of it.

#[cfg(test)]
mod tests {
    use lifeguard::hasher::AHashMap;
    use lifeguard::hasher::AHashSet;
    use lifeguard::module_safety::FunctionSafety;
    use lifeguard::module_safety::FunctionSafetyInfo;
    use lifeguard::mro::ClassHierarchy;
    use lifeguard::pyrefly::module_name::ModuleName;
    use lifeguard::test_lib::SpecFacts;

    /// An ancestor's `m`: its verdict and whether only some copies of its class define it.
    #[derive(Clone, Copy, Debug)]
    struct Def {
        verdict: FunctionSafety,
        partial: bool,
    }

    /// `Base.m` itself, and whether its nested function is safe, which a decorator also needs.
    #[derive(Clone, Copy, Debug)]
    struct Own {
        verdict: FunctionSafety,
        partial: bool,
        nested_safe: bool,
    }

    impl Own {
        fn decorator_safe(&self) -> bool {
            self.verdict == FunctionSafety::Safe && self.nested_safe
        }
    }

    type Order = Vec<Option<Def>>;

    const VERDICTS: [FunctionSafety; 2] = [FunctionSafety::Safe, FunctionSafety::Unsafe];

    fn defs() -> Vec<Option<Def>> {
        let mut defs = vec![None];
        for verdict in VERDICTS {
            for partial in [true, false] {
                defs.push(Some(Def { verdict, partial }));
            }
        }
        defs
    }

    fn owns() -> Vec<Option<Own>> {
        let mut owns = vec![None];
        for verdict in VERDICTS {
            for partial in [true, false] {
                for nested_safe in [true, false] {
                    owns.push(Some(Own {
                        verdict,
                        partial,
                        nested_safe,
                    }));
                }
            }
        }
        owns
    }

    /// No order, or one or two orders, each of up to two ancestors.
    fn order_sets() -> Vec<Vec<Order>> {
        let lists: Vec<Order> = std::iter::once(vec![])
            .chain(defs().into_iter().map(|d| vec![d]))
            .chain(
                defs()
                    .into_iter()
                    .flat_map(|a| defs().into_iter().map(move |b| vec![a, b])),
            )
            .collect();
        let mut sets = vec![vec![]];
        sets.extend(lists.iter().map(|list| vec![list.clone()]));
        for a in &lists {
            for b in &lists {
                sets.push(vec![a.clone(), b.clone()]);
            }
        }
        sets
    }

    /// Each copy's ancestors along `order`: a partial `m` is present or absent.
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

    /// What each copy's lookup of `Base.m` finds: `Some((verdict, from_own))`, or `None`.
    fn outcomes(own: Option<Own>, orders: &[Order]) -> Vec<Option<(FunctionSafety, bool)>> {
        let inherited: Vec<_> = if orders.is_empty() {
            vec![None]
        } else {
            orders
                .iter()
                .flat_map(|order| worlds(order))
                .map(|world| {
                    world
                        .into_iter()
                        .flatten()
                        .next()
                        .map(|d| (d.verdict, false))
                })
                .collect()
        };
        match own {
            None => inherited,
            Some(o) if o.partial => std::iter::once(Some((o.verdict, true)))
                .chain(inherited)
                .collect(),
            Some(o) => vec![Some((o.verdict, true))],
        }
    }

    fn call_spec(own: Option<Own>, orders: &[Order], reexported: bool) -> bool {
        let found = outcomes(own, orders);
        found
            .iter()
            .all(|o| o.is_some_and(|(v, _)| v == FunctionSafety::Safe))
            || (found.iter().all(Option::is_none) && reexported)
    }

    fn decorator_spec(own: Option<Own>, orders: &[Order], reexported: bool) -> bool {
        let found = outcomes(own, orders);
        let own_safe = own.is_some_and(|o| o.decorator_safe());
        found
            .iter()
            .all(|o| o.is_some_and(|(_, from_own)| from_own && own_safe))
            || (found.iter().all(Option::is_none) && reexported)
    }

    /// The merged facts for `pkg.Base.m` with `own`, ancestor `k`,`i` being `a{k}{i}.A`, and,
    /// when `reexported`, `facade.m` re-exporting it.
    fn facts(own: Option<Own>, orders: &[Order], reexported: bool) -> SpecFacts {
        let pkg = ModuleName::from_str("pkg");
        let facade = ModuleName::from_str("facade");
        let class = ModuleName::from_str("pkg.Base");
        let mut facts = SpecFacts {
            modules: AHashSet::from_iter([pkg, facade]),
            ..SpecFacts::default()
        };
        if let Some(own) = own {
            let entries = facts.by_module.entry(pkg).or_default();
            entries.insert("Base.m".to_owned(), FunctionSafetyInfo::new(own.verdict));
            let nested = if own.nested_safe {
                FunctionSafety::Safe
            } else {
                FunctionSafety::Unsafe
            };
            entries.insert("Base.m.wrap".to_owned(), FunctionSafetyInfo::new(nested));
            if own.partial {
                facts
                    .hierarchy
                    .partial_members
                    .entry(pkg)
                    .or_default()
                    .insert("Base.m".to_owned());
            }
        }
        let mut lists = Vec::new();
        for (k, order) in orders.iter().enumerate() {
            let mut list = Vec::new();
            for (i, slot) in order.iter().enumerate() {
                let module = ModuleName::from_str(&format!("a{k}{i}"));
                facts.modules.insert(module);
                if let Some(d) = slot {
                    facts
                        .by_module
                        .entry(module)
                        .or_default()
                        .insert("A.m".to_owned(), FunctionSafetyInfo::new(d.verdict));
                    if d.partial {
                        facts
                            .hierarchy
                            .partial_members
                            .entry(module)
                            .or_default()
                            .insert("A.m".to_owned());
                    }
                }
                list.push(ModuleName::from_str(&format!("{module}.A")));
            }
            lists.push(list);
        }
        facts.hierarchy = ClassHierarchy {
            bases: AHashMap::from_iter([(class, lists.concat())]),
            variants: if lists.len() > 1 {
                AHashMap::from_iter([(class, lists)])
            } else {
                AHashMap::default()
            },
            ..std::mem::take(&mut facts.hierarchy)
        };
        if reexported {
            facts.reexports = vec![((facade, "m".to_owned()), (pkg, "Base.m".to_owned()))];
        }
        facts
    }

    #[test]
    fn calls_and_decorators_clear_only_when_every_copy_does() {
        let (mut checked, mut calls_cleared, mut decorators_cleared) = (0, 0, 0);
        for orders in order_sets() {
            for own in owns() {
                for reexported in [false, true] {
                    let facts = facts(own, &orders, reexported);
                    let name = if reexported { "facade.m" } else { "pkg.Base.m" };
                    // With nothing partial, every copy agrees, so the resolver can be exact.
                    let exact = own.is_none_or(|o| !o.partial)
                        && orders.iter().flatten().flatten().all(|d| !d.partial);
                    let (call, call_spec) =
                        (facts.call_clears(name), call_spec(own, &orders, reexported));
                    assert!(
                        !call || call_spec,
                        "`{name}` cleared though a copy runs an unsafe `m`: own {own:?}, orders {orders:?}"
                    );
                    assert!(
                        !exact || call == call_spec,
                        "`{name}` did not clear though every copy runs a safe `m`: own {own:?}, orders {orders:?}"
                    );
                    let (decorator, decorator_spec) = (
                        facts.decorator_call_clears(name),
                        decorator_spec(own, &orders, reexported),
                    );
                    assert!(
                        !decorator || decorator_spec,
                        "`@{name}(...)` cleared though a copy does not verify it: own {own:?}, orders {orders:?}"
                    );
                    assert!(
                        !exact || decorator == decorator_spec,
                        "`@{name}(...)` did not clear though every copy verifies it: own {own:?}, orders {orders:?}"
                    );
                    calls_cleared += usize::from(call);
                    decorators_cleared += usize::from(decorator);
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 993 * 9 * 2, "every case of the grid ran");
        // Pinned: a change here is a change in what the resolver answers. Check which cases
        // moved, then update.
        assert_eq!(
            (calls_cleared, decorators_cleared),
            (4417, 1999),
            "cases that clear (calls, decorators)"
        );
    }
}
