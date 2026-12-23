/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use pyrefly_python::module_name::ModuleName;
use rayon::prelude::*;
use ruff_python_ast::name::Name;

use crate::hasher::AHashMap;
use crate::hasher::HashMapExt;
use crate::traits::ModuleNameExt;

#[derive(Debug, Clone, PartialEq)]
pub enum FieldKind {
    ClassVar,
    InstanceMethod,
    ClassMethod,
    StaticMethod,
    Property,
    PropertySetter,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub kind: FieldKind,
    pub name: Name,
}

#[derive(Debug, Clone)]
pub struct Class {
    pub module: ModuleName,
    pub name: ModuleName,
    pub decorators: Vec<ModuleName>,
    pub bases: Vec<ModuleName>,
    pub metaclass: Option<ModuleName>,
    pub fields: Vec<Field>,
    // We should mark a class unsafe if we cannot resolve one of its bases or its metaclass
    pub has_unknown_base: bool,
    pub has_unknown_metaclass: bool,
}

impl Class {
    pub fn empty(module: ModuleName) -> Self {
        Self {
            module,
            name: ModuleName::empty(),
            decorators: vec![],
            bases: vec![],
            metaclass: None,
            fields: vec![],
            has_unknown_base: false,
            has_unknown_metaclass: false,
        }
    }

    pub fn get_field(&self, name: &Name) -> Option<&Field> {
        self.fields.iter().find(|f| f.name == *name)
    }

    /// Whether this body defines `name` with a `def`, and if so whether any is a property.
    /// Skipping assignments makes a rare false unsafe: the reduce would need every class's.
    pub fn binding(&self, name: &Name) -> Option<bool> {
        let mut fields = self
            .fields
            .iter()
            .filter(|f| f.name == *name && f.kind != FieldKind::ClassVar)
            .peekable();
        fields.peek()?;
        Some(fields.any(|f| f.kind == FieldKind::Property))
    }
}

#[derive(Debug, Clone)]
pub struct ClassTable {
    table: AHashMap<ModuleName, Class>,
}

impl ClassTable {
    pub fn empty() -> Self {
        Self {
            table: AHashMap::new(),
        }
    }

    pub fn new(table: AHashMap<ModuleName, Class>) -> Self {
        Self { table }
    }

    /// Create with pre-allocated capacity
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            table: AHashMap::with_capacity(capacity),
        }
    }

    /// Consume the ClassTable and return the underlying map.
    pub fn into_inner(self) -> AHashMap<ModuleName, Class> {
        self.table
    }

    pub fn contains(&self, name: &ModuleName) -> bool {
        self.table.contains_key(name)
    }

    pub fn lookup(&self, name: &ModuleName) -> Option<&Class> {
        self.table.get(name)
    }

    pub fn lookup_str(&self, name: &str) -> Option<&Class> {
        self.table.get(&ModuleName::from_str(name))
    }

    pub(crate) fn par_keys(&self) -> impl ParallelIterator<Item = &ModuleName> {
        self.table.par_iter().map(|(k, _)| k)
    }

    /// Class FQN -> its base-class FQNs, for classes that declare bases. Used by
    /// the reduce step to resolve inherited `Class.method` calls up the MRO.
    pub fn base_edges(&self) -> Vec<(ModuleName, Vec<ModuleName>)> {
        self.table
            .iter()
            .filter(|(_, class)| !class.bases.is_empty())
            .map(|(name, class)| (*name, class.bases.clone()))
            .collect()
    }

    /// Every class FQN with its bases, leaves included, so the reduce can tell a class
    /// from an instance attribute.
    pub(crate) fn par_class_edges(
        &self,
    ) -> impl ParallelIterator<Item = (ModuleName, Vec<ModuleName>)> {
        self.table
            .par_iter()
            .map(|(name, class)| (*name, class.bases.clone()))
    }

    /// Rename each base and metaclass to `definition_of(name)`, e.g. a package re-export
    /// to the class it re-exports.
    pub(crate) fn rename_supers(&mut self, definition_of: impl Fn(ModuleName) -> ModuleName) {
        for class in self.table.values_mut() {
            for base in &mut class.bases {
                *base = definition_of(*base);
            }
            if let Some(metaclass) = &mut class.metaclass {
                *metaclass = definition_of(*metaclass);
            }
        }
    }

    /// Class FQN -> its declared metaclass FQN, for classes that declare one.
    pub fn metaclass_edges(&self) -> Vec<(ModuleName, ModuleName)> {
        self.table
            .iter()
            .filter_map(|(name, class)| Some((*name, class.metaclass?)))
            .collect()
    }

    /// Class FQN -> the names of its property fields.
    /// The reduce needs this to tell whether an attribute access on a
    /// newly resolved class runs a getter.
    pub fn property_edges(&self) -> Vec<(ModuleName, Vec<String>)> {
        self.table
            .iter()
            .filter_map(|(name, class)| {
                let properties: Vec<String> = class
                    .fields
                    .iter()
                    .filter(|field| matches!(field.kind, FieldKind::Property))
                    .map(|field| field.name.to_string())
                    .collect();
                (!properties.is_empty()).then_some((*name, properties))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AnalysisConfig;
    use crate::module_info::build_definitions_and_classes;
    use crate::module_parser::parse_source;

    pub fn make_class_table(code: &str) -> ClassTable {
        let mod_name = ModuleName::from_str("test");
        let parsed_module = parse_source(code, mod_name, false);
        let config = AnalysisConfig::default();
        let (_definitions, classes) = build_definitions_and_classes(&parsed_module, &config);
        classes
    }

    #[test]
    fn test_nested_class_base_ignores_later_attribute() {
        let code = r#"
class B:
    pass

class Outer:
    class Inner(B):
        pass

    class B:
        pass
"#;
        let cls_table = make_class_table(code);
        let cls = cls_table.lookup_str("test.Outer.Inner").unwrap();
        assert_eq!(cls.bases, vec![ModuleName::from_str("test.B")]);
    }

    #[test]
    fn test_nested_class_base_uses_earlier_attribute() {
        let code = r#"
class B:
    pass

class Outer:
    class B:
        pass

    class Inner(B):
        pass
"#;
        let cls_table = make_class_table(code);
        let cls = cls_table.lookup_str("test.Outer.Inner").unwrap();
        assert_eq!(cls.bases, vec![ModuleName::from_str("test.Outer.B")]);
    }

    #[test]
    fn test_aliased_from_import_base_resolves_to_its_original_name() {
        let code = r#"
from m import B as Alias, Meta as M

class A(Alias, metaclass=M):
    pass
"#;
        let cls_table = make_class_table(code);
        let cls = cls_table.lookup_str("test.A").unwrap();
        assert_eq!(cls.bases, vec![ModuleName::from_str("m.B")]);
        assert_eq!(cls.metaclass, Some(ModuleName::from_str("m.Meta")));
    }

    #[test]
    fn test_aliased_module_import_base_resolves_through_the_module() {
        let code = r#"
import m.sub as s

class A(s.B):
    pass
"#;
        let cls_table = make_class_table(code);
        let cls = cls_table.lookup_str("test.A").unwrap();
        assert_eq!(cls.bases, vec![ModuleName::from_str("m.sub.B")]);
    }

    #[test]
    fn test_basic() {
        let code = r#"
class B:
    pass

class C:
    pass

class A(B, metaclass=C):
    x = 10

    def f(self):
        pass

    @classmethod
    def g(self):
        pass

    @staticmethod
    def h(self):
        pass
"#;
        let cls_table = make_class_table(code);
        let cls = cls_table.lookup_str("test.A").unwrap();
        assert_eq!(cls.name, ModuleName::from_str("A"));
        assert_eq!(cls.bases, vec![ModuleName::from_str("test.B")]);
        assert_eq!(cls.metaclass, Some(ModuleName::from_str("test.C")));
        assert_eq!(
            cls.fields[0],
            Field {
                kind: FieldKind::ClassVar,
                name: "x".into()
            }
        );
        assert_eq!(
            cls.fields[1],
            Field {
                kind: FieldKind::InstanceMethod,
                name: "f".into()
            }
        );
        assert_eq!(
            cls.fields[2],
            Field {
                kind: FieldKind::ClassMethod,
                name: "g".into()
            }
        );
        assert_eq!(
            cls.fields[3],
            Field {
                kind: FieldKind::StaticMethod,
                name: "h".into()
            }
        );
    }

    #[test]
    fn test_properties() {
        let code = r#"
class A:
    @property
    def x(self):
        pass

    @x.setter
    def x(self, value):
        pass
"#;
        let cls_table = make_class_table(code);
        let cls = cls_table.lookup_str("test.A").unwrap();
        assert_eq!(
            cls.fields[0],
            Field {
                kind: FieldKind::Property,
                name: "x".into()
            }
        );
        assert_eq!(
            cls.fields[1],
            Field {
                kind: FieldKind::PropertySetter,
                name: "x".into()
            }
        );
    }
}
