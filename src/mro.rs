/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! C3 linearization of class hierarchies, matching CPython's method resolution
//! order. Reduce-time inherited-method resolution needs the same order the
//! runtime would use: a naive depth-first walk can, in diamond hierarchies,
//! attribute a method to a shared ancestor that C3 would have shadowed by a
//! right-hand branch, silently picking the wrong verdict.

use pyrefly_python::module_name::ModuleName;

use crate::hasher::AHashMap;
use crate::hasher::AHashSet;
use crate::hasher::HashMapExt;

/// The C3 linearization (method resolution order) of `class_fqn`, most-derived
/// first (starting with `class_fqn` itself). `class_bases` maps a class FQN to
/// its direct base FQNs; a class absent from the map (or with no bases) is a
/// leaf. Bases outside the analyzed set simply behave as leaves.
///
/// Robust to malformed input: import cycles are broken by a per-path guard, and
/// an inconsistent hierarchy (one with no valid C3 order — which CPython would
/// reject at class creation) still terminates by forcing progress rather than
/// looping.
pub fn c3_linearize(
    class_bases: &AHashMap<ModuleName, Vec<ModuleName>>,
    class_fqn: &ModuleName,
) -> Vec<ModuleName> {
    let bases_of = |class: ModuleName| class_bases.get(&class).map(Vec::as_slice);
    linearize(&bases_of, *class_fqn, &mut AHashMap::new(), &mut Vec::new())
}

/// Class FQN -> direct base FQNs, where a class that libraries define with different
/// base lists maps to their union and also keeps each list.
#[derive(Default)]
pub struct ClassHierarchy {
    pub bases: AHashMap<ModuleName, Vec<ModuleName>>,
    pub variants: AHashMap<ModuleName, Vec<Vec<ModuleName>>>,
    /// Module -> the `Class.member` keys only some definitions of their class define.
    pub partial_members: AHashMap<ModuleName, AHashSet<String>>,
    /// Classes only some of whose definitions declare a metaclass.
    pub partial_metaclasses: AHashSet<ModuleName>,
}

impl From<AHashMap<ModuleName, Vec<ModuleName>>> for ClassHierarchy {
    fn from(bases: AHashMap<ModuleName, Vec<ModuleName>>) -> Self {
        Self {
            bases,
            ..Self::default()
        }
    }
}

impl ClassHierarchy {
    /// Visit every C3 order `class_fqn` may have: one per combination of base lists of
    /// the differently defined classes on its MRO, so a nearest-definition lookup sees
    /// every variant. Past `MAX_ORDERS` combinations, any ancestor or none may be the nearest.
    pub fn for_each_linearization(
        &self,
        class_fqn: &ModuleName,
        mut visit: impl FnMut(&[ModuleName]),
    ) {
        let mro = c3_linearize(&self.bases, class_fqn);
        if self.variants.is_empty() {
            return visit(&mro);
        }
        let conflicted: Vec<(ModuleName, &[Vec<ModuleName>])> = mro
            .iter()
            .filter_map(|class| Some((*class, self.variants.get(class)?.as_slice())))
            .collect();
        if conflicted.is_empty() {
            return visit(&mro);
        }
        let orders = conflicted
            .iter()
            .try_fold(1usize, |orders, (_, lists)| orders.checked_mul(lists.len()))
            .filter(|&orders| orders <= MAX_ORDERS);
        let Some(orders) = orders else {
            visit(&[*class_fqn]);
            for ancestor in &mro[1..] {
                visit(&[*class_fqn, *ancestor]);
            }
            return;
        };
        for order in 0..orders {
            let mut rest = order;
            let chosen: Vec<(ModuleName, &[ModuleName])> = conflicted
                .iter()
                .map(|(class, lists)| {
                    let list = &lists[rest % lists.len()];
                    rest /= lists.len();
                    (*class, list.as_slice())
                })
                .collect();
            let bases_of = |class: ModuleName| match chosen.iter().find(|(c, _)| *c == class) {
                Some((_, list)) => Some(*list),
                None => self.bases.get(&class).map(Vec::as_slice),
            };
            visit(&linearize(
                &bases_of,
                *class_fqn,
                &mut AHashMap::new(),
                &mut Vec::new(),
            ));
        }
    }

    /// Whether only some definitions of `module`.`key`'s class define it.
    pub fn is_partial_member(&self, module: &ModuleName, key: &str) -> bool {
        self.partial_members
            .get(module)
            .is_some_and(|keys| keys.contains(key))
    }
}

/// Visit each definition a lookup along `mro` may stop at, then `None` if it may run off
/// the end. `find`'s `true` marks one only some of its class's definitions have.
pub fn for_each_nearest<T>(
    mro: &[ModuleName],
    mut find: impl FnMut(&ModuleName) -> Option<(T, bool)>,
    mut visit: impl FnMut(Option<T>),
) {
    for class in mro {
        if let Some((found, partial)) = find(class) {
            visit(Some(found));
            if !partial {
                return;
            }
        }
    }
    visit(None);
}

/// Combinations of base lists `ClassHierarchy::for_each_linearization` enumerates.
const MAX_ORDERS: usize = 64;

fn linearize<'b>(
    bases_of: &impl Fn(ModuleName) -> Option<&'b [ModuleName]>,
    class: ModuleName,
    memo: &mut AHashMap<ModuleName, Vec<ModuleName>>,
    on_path: &mut Vec<ModuleName>,
) -> Vec<ModuleName> {
    if let Some(cached) = memo.get(&class) {
        return cached.clone();
    }
    // A class already on the current recursion path is an inheritance cycle;
    // stop descending so linearization terminates.
    if on_path.contains(&class) {
        return vec![class];
    }
    let bases = match bases_of(class) {
        Some(bases) if !bases.is_empty() => bases,
        _ => return vec![class],
    };

    on_path.push(class);
    let mut sequences: Vec<Vec<ModuleName>> = bases
        .iter()
        .map(|base| linearize(bases_of, *base, memo, on_path))
        .collect();
    on_path.pop();
    sequences.push(bases.to_vec());

    let mut result = vec![class];
    for candidate in c3_merge(sequences) {
        if !result.contains(&candidate) {
            result.push(candidate);
        }
    }
    memo.insert(class, result.clone());
    result
}

/// Merge base linearizations per the C3 rule: repeatedly take the head of some
/// sequence that appears in no other sequence's tail, removing it from every
/// front. On an inconsistent hierarchy no such head exists; rather than fail we
/// force the first available head so the merge still terminates.
fn c3_merge(mut sequences: Vec<Vec<ModuleName>>) -> Vec<ModuleName> {
    let mut result = Vec::new();
    loop {
        sequences.retain(|seq| !seq.is_empty());
        if sequences.is_empty() {
            return result;
        }

        let head = sequences
            .iter()
            .map(|seq| seq[0])
            .find(|head| !sequences.iter().any(|seq| seq[1..].contains(head)))
            .unwrap_or(sequences[0][0]);

        result.push(head);
        for seq in &mut sequences {
            if seq.first() == Some(&head) {
                seq.remove(0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mn(s: &str) -> ModuleName {
        ModuleName::from_str(s)
    }

    fn bases(pairs: &[(&str, &[&str])]) -> AHashMap<ModuleName, Vec<ModuleName>> {
        pairs
            .iter()
            .map(|(class, bases)| (mn(class), bases.iter().map(|b| mn(b)).collect()))
            .collect()
    }

    #[test]
    fn leaf_class_linearizes_to_itself() {
        let class_bases = bases(&[]);
        assert_eq!(c3_linearize(&class_bases, &mn("A")), vec![mn("A")]);
    }

    #[test]
    fn linear_chain_is_most_derived_first() {
        // C -> B -> A
        let class_bases = bases(&[("C", &["B"]), ("B", &["A"])]);
        assert_eq!(
            c3_linearize(&class_bases, &mn("C")),
            vec![mn("C"), mn("B"), mn("A")],
        );
    }

    #[test]
    fn simple_diamond_orders_branches_before_shared_ancestor() {
        // D(B, C); B -> A; C -> A. C3 = [D, B, C, A].
        // A naive depth-first walk would instead reach A (via B) before C,
        // which is exactly the divergence this module fixes.
        let class_bases = bases(&[("D", &["B", "C"]), ("B", &["A"]), ("C", &["A"])]);
        assert_eq!(
            c3_linearize(&class_bases, &mn("D")),
            vec![mn("D"), mn("B"), mn("C"), mn("A")],
        );
    }

    #[test]
    fn canonical_c3_example() {
        // The example from the Python C3 documentation.
        let class_bases = bases(&[
            ("A", &["O"]),
            ("B", &["O"]),
            ("C", &["O"]),
            ("D", &["O"]),
            ("E", &["O"]),
            ("K1", &["A", "B", "C"]),
            ("K2", &["D", "B", "E"]),
            ("K3", &["D", "A"]),
            ("Z", &["K1", "K2", "K3"]),
        ]);
        assert_eq!(
            c3_linearize(&class_bases, &mn("Z")),
            vec![
                mn("Z"),
                mn("K1"),
                mn("K2"),
                mn("K3"),
                mn("D"),
                mn("A"),
                mn("B"),
                mn("C"),
                mn("E"),
                mn("O"),
            ],
        );
    }

    #[test]
    fn bases_outside_the_map_are_treated_as_leaves() {
        // `external.Base` has no entry; it linearizes to itself and stops.
        let class_bases = bases(&[("sub.Sub", &["external.Base"])]);
        assert_eq!(
            c3_linearize(&class_bases, &mn("sub.Sub")),
            vec![mn("sub.Sub"), mn("external.Base")],
        );
    }

    #[test]
    fn inheritance_cycle_terminates() {
        // A -> B -> A. Must not loop; each class still appears once.
        let class_bases = bases(&[("A", &["B"]), ("B", &["A"])]);
        let mro = c3_linearize(&class_bases, &mn("A"));
        assert!(mro.contains(&mn("A")));
        assert!(mro.contains(&mn("B")));
        assert_eq!(mro.iter().filter(|&&c| c == mn("A")).count(), 1);
    }

    #[test]
    fn a_class_with_two_base_lists_has_an_order_for_each() {
        let hierarchy = ClassHierarchy {
            bases: bases(&[("Sub", &["Base"]), ("Base", &["Calm", "Loud"])]),
            variants: AHashMap::from_iter([(
                mn("Base"),
                vec![vec![mn("Calm"), mn("Loud")], vec![mn("Loud"), mn("Calm")]],
            )]),
            ..ClassHierarchy::default()
        };
        let linearizations = |class: &str| {
            let mut orders = Vec::new();
            hierarchy.for_each_linearization(&mn(class), |mro| orders.push(mro.to_vec()));
            orders
        };
        assert_eq!(
            linearizations("Sub"),
            vec![
                vec![mn("Sub"), mn("Base"), mn("Calm"), mn("Loud")],
                vec![mn("Sub"), mn("Base"), mn("Loud"), mn("Calm")],
            ],
        );
        assert_eq!(
            linearizations("Calm"),
            vec![vec![mn("Calm")]],
            "a class off every conflicted MRO has its one order"
        );
    }

    #[test]
    fn every_combination_of_two_differently_defined_classes_has_an_order() {
        let hierarchy = ClassHierarchy {
            bases: bases(&[("Sub", &["X"]), ("X", &["S", "Y"]), ("Y", &["T", "U"])]),
            variants: AHashMap::from_iter([
                (mn("X"), vec![vec![mn("S"), mn("Y")], vec![mn("Y")]]),
                (mn("Y"), vec![vec![mn("T"), mn("U")], vec![mn("U")]]),
            ]),
            ..ClassHierarchy::default()
        };
        let mut orders = Vec::new();
        hierarchy.for_each_linearization(&mn("Sub"), |mro| orders.push(mro.to_vec()));
        assert!(
            orders.contains(&vec![mn("Sub"), mn("X"), mn("Y"), mn("U")]),
            "the order taking the short list of both classes is missing: {orders:?}"
        );
    }

    #[test]
    fn past_max_orders_any_ancestor_may_be_the_nearest() {
        // A chain of seven classes, each with two base lists: 128 combinations.
        let chain: Vec<ModuleName> = (0..=7).map(|i| mn(&format!("C{i}"))).collect();
        let mut hierarchy = ClassHierarchy::default();
        for i in 0..7 {
            let (next, extra) = (chain[i + 1], mn(&format!("Z{i}")));
            hierarchy.bases.insert(chain[i], vec![extra, next]);
            hierarchy
                .variants
                .insert(chain[i], vec![vec![extra, next], vec![next]]);
        }
        let mro = c3_linearize(&hierarchy.bases, &chain[0]);
        let mut orders = Vec::new();
        hierarchy.for_each_linearization(&chain[0], |order| orders.push(order.to_vec()));
        let expected: Vec<Vec<ModuleName>> = std::iter::once(vec![chain[0]])
            .chain(mro[1..].iter().map(|ancestor| vec![chain[0], *ancestor]))
            .collect();
        assert_eq!(
            orders, expected,
            "each ancestor is offered as the nearest, and so is none"
        );
    }
}
