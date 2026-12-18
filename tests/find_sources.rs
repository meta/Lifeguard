/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;

    use lifeguard::find_sources::build_source_db;
    use lifeguard::find_sources::make_source_map;
    use lifeguard::pyrefly::module_name::ModuleName;
    use lifeguard::runner::default_python_version;
    use lifeguard::test_lib::populate_temp_dir;

    fn keys(build_map: &BTreeMap<String, String>) -> BTreeSet<&str> {
        build_map.keys().map(|s| s.as_str()).collect()
    }

    #[test]
    fn test_seeds_py_files_from_input_dir() {
        let tmp = populate_temp_dir(&[("a.py", ""), ("pkg/__init__.py", ""), ("pkg/b.py", "")]);

        let (build_map, seed_count) =
            build_source_db(tmp.path(), None, default_python_version()).unwrap();
        assert_eq!(seed_count, 3, "all three .py files are seeded");
        assert_eq!(
            keys(&build_map),
            BTreeSet::from(["a.py", "pkg/__init__.py", "pkg/b.py"]),
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_symlinked_module_is_named_by_its_link() {
        let tmp = populate_temp_dir(&[("pkg/__init__.py", ""), ("pkg/real.py", "")]);
        std::os::unix::fs::symlink("real.py", tmp.path().join("pkg/alias.py")).unwrap();

        let (build_map, _) = build_source_db(tmp.path(), None, default_python_version()).unwrap();
        assert_eq!(
            keys(&build_map),
            BTreeSet::from(["pkg/__init__.py", "pkg/alias.py", "pkg/real.py"]),
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_out_of_input_dir_is_seeded() {
        let tmp = populate_temp_dir(&[("proj/pkg/__init__.py", ""), ("other/ext.py", "")]);
        let link = tmp.path().join("proj/pkg/ext.py");
        std::os::unix::fs::symlink(tmp.path().join("other/ext.py"), link).unwrap();

        let (build_map, _) =
            build_source_db(&tmp.path().join("proj"), None, default_python_version()).unwrap();
        assert_eq!(
            keys(&build_map),
            BTreeSet::from(["pkg/__init__.py", "pkg/ext.py"])
        );
    }

    #[test]
    fn test_skips_non_identifier_names() {
        let tmp = populate_temp_dir(&[
            ("good.py", ""),
            // Dir whose name is not a valid identifier: skipped wholesale.
            (".venv/bad.py", ""),
            // File whose stem is not a valid identifier: skipped.
            ("2024-migration.py", ""),
        ]);

        let (build_map, _) = build_source_db(tmp.path(), None, default_python_version()).unwrap();
        assert_eq!(keys(&build_map), BTreeSet::from(["good.py"]));
    }

    #[test]
    fn test_follows_imports_into_site_packages() {
        let tmp = populate_temp_dir(&[
            ("proj/main.py", "import foo\n"),
            ("sp/foo/__init__.py", ""),
            // Unreachable from main.py's imports — must not be pulled in.
            ("sp/foo/helper.py", ""),
            ("sp/unused/__init__.py", ""),
        ]);
        let proj = tmp.path().join("proj");
        let sp = tmp.path().join("sp");

        let (build_map, seed_count) =
            build_source_db(&proj, Some(&sp), default_python_version()).unwrap();
        assert_eq!(seed_count, 1, "only main.py is seeded from the project");
        assert_eq!(
            keys(&build_map),
            BTreeSet::from(["main.py", "foo/__init__.py"]),
        );
    }

    #[test]
    fn test_follows_imports_nested_in_blocks_and_definitions() {
        let main = r#"
try:
    import in_try
except ImportError:
    import in_handler
if True:
    from in_if import name
else:
    import in_else
with open(__file__):
    import in_with
for _ in ():
    import in_for

def f():
    import in_def

class C:
    import in_class
"#;
        let tmp = populate_temp_dir(&[
            ("proj/main.py", main),
            ("proj/uses_pkg.py", "if True:\n    import pkg\n"),
            ("sp/in_try.py", ""),
            ("sp/in_handler.py", ""),
            ("sp/in_if.py", ""),
            ("sp/in_else.py", ""),
            ("sp/in_with.py", ""),
            ("sp/in_for.py", ""),
            ("sp/in_def.py", ""),
            ("sp/in_class.py", ""),
            ("sp/pkg/__init__.py", "import pkg.outer\n"),
            ("sp/pkg/outer.py", "def load():\n    from . import inner\n"),
            ("sp/pkg/inner.py", ""),
            ("sp/unused.py", ""),
        ]);
        let proj = tmp.path().join("proj");
        let sp = tmp.path().join("sp");

        let (build_map, _) = build_source_db(&proj, Some(&sp), default_python_version()).unwrap();
        assert_eq!(
            keys(&build_map),
            BTreeSet::from([
                "main.py",
                "uses_pkg.py",
                "in_try.py",
                "in_handler.py",
                "in_if.py",
                "in_else.py",
                "in_with.py",
                "in_for.py",
                "in_def.py",
                "in_class.py",
                "pkg/__init__.py",
                "pkg/outer.py",
                "pkg/inner.py",
            ]),
        );
    }

    #[test]
    fn test_follows_relative_imports_in_site_packages() {
        // pkg/__init__.py uses a relative import to pull in its sibling.
        // Without package-aware relative-import resolution, `helper` would
        // never make it into the build map.
        let tmp = populate_temp_dir(&[
            ("proj/main.py", "import pkg\n"),
            ("sp/pkg/__init__.py", "from . import helper\n"),
            ("sp/pkg/helper.py", ""),
        ]);
        let proj = tmp.path().join("proj");
        let sp = tmp.path().join("sp");

        let (build_map, _) = build_source_db(&proj, Some(&sp), default_python_version()).unwrap();
        assert_eq!(
            keys(&build_map),
            BTreeSet::from(["main.py", "pkg/__init__.py", "pkg/helper.py"]),
        );
    }

    /// Importing a submodule runs every parent package's `__init__` first, so those files and
    /// what they import belong in the build map even when only the submodule is named.
    #[test]
    fn test_follows_parent_packages_of_an_imported_submodule() {
        let tmp = populate_temp_dir(&[
            ("proj/main.py", "import pkg\n"),
            ("sp/pkg/__init__.py", "from .ctx import Ctx\nctx = Ctx()\n"),
            (
                "sp/pkg/ctx.py",
                "from .functions.functions import Special\n",
            ),
            (
                "sp/pkg/functions/__init__.py",
                "from . import functions\nfrom . import zetazeros\n",
            ),
            (
                "sp/pkg/functions/functions.py",
                "class Special:\n    defined = {}\n",
            ),
            (
                "sp/pkg/functions/zetazeros.py",
                "from .functions import Special\n",
            ),
        ]);
        let proj = tmp.path().join("proj");
        let sp = tmp.path().join("sp");

        let (build_map, _) = build_source_db(&proj, Some(&sp), default_python_version()).unwrap();
        assert_eq!(
            keys(&build_map),
            BTreeSet::from([
                "main.py",
                "pkg/__init__.py",
                "pkg/ctx.py",
                "pkg/functions/__init__.py",
                "pkg/functions/functions.py",
                "pkg/functions/zetazeros.py",
            ]),
        );
    }

    /// An absolute import of a deep submodule pulls in each ancestor `__init__` too.
    #[test]
    fn test_follows_ancestor_packages_of_an_absolute_import() {
        let tmp = populate_temp_dir(&[
            ("proj/main.py", "import a.b.c\n"),
            ("sp/a/__init__.py", "import side_a\n"),
            ("sp/a/b/__init__.py", ""),
            ("sp/a/b/c.py", ""),
            ("sp/side_a.py", ""),
        ]);
        let proj = tmp.path().join("proj");
        let sp = tmp.path().join("sp");

        let (build_map, _) = build_source_db(&proj, Some(&sp), default_python_version()).unwrap();
        assert_eq!(
            keys(&build_map),
            BTreeSet::from([
                "main.py",
                "a/__init__.py",
                "a/b/__init__.py",
                "a/b/c.py",
                "side_a.py",
            ]),
        );
    }

    #[test]
    fn test_follows_ancestors_across_a_namespace_package() {
        let tmp = populate_temp_dir(&[
            ("proj/main.py", "import a.ns.c\n"),
            ("sp/a/__init__.py", "import side_a\n"),
            ("sp/a/ns/c.py", ""),
            ("sp/side_a.py", ""),
        ]);
        let proj = tmp.path().join("proj");
        let sp = tmp.path().join("sp");

        let (build_map, _) = build_source_db(&proj, Some(&sp), default_python_version()).unwrap();
        assert_eq!(
            keys(&build_map),
            BTreeSet::from(["main.py", "a/__init__.py", "a/ns/c.py", "side_a.py"]),
        );
    }

    fn build_with_pyproject(pyproject: &str) -> anyhow::Result<BTreeSet<String>> {
        let tmp = populate_temp_dir(&[
            ("proj/pyproject.toml", pyproject),
            ("proj/main.py", "import foo\n"),
            ("sp/foo/__init__.py", ""),
        ]);
        let (build_map, _) =
            build_source_db(&tmp.path().join("proj"), None, default_python_version())?;
        Ok(build_map.into_keys().collect())
    }

    #[test]
    fn test_reads_site_packages_from_tool_lifeguard_table() {
        let keys = build_with_pyproject("[tool.lifeguard]\nsite_packages = \"../sp\"\n").unwrap();
        assert_eq!(
            keys,
            BTreeSet::from(["main.py".to_owned(), "foo/__init__.py".to_owned()]),
            "[tool.lifeguard] site_packages should be followed",
        );
    }

    #[test]
    fn test_reads_site_packages_from_top_level_lifeguard_table() {
        let keys = build_with_pyproject("[lifeguard]\nsite_packages = \"../sp\"\n").unwrap();
        assert!(keys.contains("foo/__init__.py"), "{keys:?}");
    }

    #[test]
    fn test_rejects_both_lifeguard_tables() {
        let err = build_with_pyproject(
            "[lifeguard]\nsite_packages = \"../sp\"\n\n[tool.lifeguard]\nsite_packages = \"../sp\"\n",
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("both [lifeguard] and [tool.lifeguard]"),
            "{err:#}",
        );
    }

    #[test]
    fn test_rejects_unknown_key_in_lifeguard_table() {
        let err =
            build_with_pyproject("[tool.lifeguard]\nsite-packages = \"../sp\"\n").unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown field `site-packages`"),
            "{err:#}"
        );
    }

    #[test]
    fn test_reads_site_packages_from_project_table() {
        let keys =
            build_with_pyproject("[project]\nname = \"app\"\nsite_packages = \"../sp\"\n").unwrap();
        assert!(keys.contains("foo/__init__.py"), "{keys:?}");
    }

    #[test]
    fn test_lifeguard_table_overrides_project_site_packages() {
        let tmp = populate_temp_dir(&[
            (
                "proj/pyproject.toml",
                "[project]\nsite_packages = \"../other\"\n\n[tool.lifeguard]\nsite_packages = \"../sp\"\n",
            ),
            ("proj/main.py", "import foo\nimport bar\n"),
            ("sp/foo/__init__.py", ""),
            ("other/bar/__init__.py", ""),
        ]);
        let (build_map, _) =
            build_source_db(&tmp.path().join("proj"), None, default_python_version()).unwrap();
        let keys: BTreeSet<String> = build_map.into_keys().collect();
        assert_eq!(
            keys,
            BTreeSet::from(["main.py".to_owned(), "foo/__init__.py".to_owned()]),
            "[tool.lifeguard] wins over [project]",
        );
    }

    #[test]
    fn test_ignores_standard_project_keys() {
        let keys = build_with_pyproject("[project]\nname = \"app\"\nversion = \"1.0\"\n").unwrap();
        assert_eq!(keys, BTreeSet::from(["main.py".to_owned()]));
    }

    #[test]
    fn test_ignores_unrelated_tool_tables() {
        let keys = build_with_pyproject("[tool.black]\nline-length = 88\n").unwrap();
        assert_eq!(keys, BTreeSet::from(["main.py".to_owned()]));
    }

    #[test]
    fn test_source_db_module_resolution_is_deterministic() {
        // Python looks for `a.b` at `a/b.py`; a dotted path must not stand in for it, and a tie
        // between two spellings of one path must not depend on hash order.
        for _ in 0..32 {
            let build_map = BTreeMap::from([
                ("a/__init__.py".to_owned(), "/r/a/__init__.py".to_owned()),
                ("a/b.py".to_owned(), "/r/a/b.py".to_owned()),
                ("a.b.py".to_owned(), "/r/a.b.py".to_owned()),
                ("c.d.py".to_owned(), "/r/c.d.py".to_owned()),
                ("e/f/g.py".to_owned(), "/r/e/f/g.py".to_owned()),
                ("e.f/g.py".to_owned(), "/r/e.f/g.py".to_owned()),
                ("h//i.py".to_owned(), "/r/h2/i.py".to_owned()),
                ("h/i.py".to_owned(), "/r/h1/i.py".to_owned()),
            ]);
            let modules = make_source_map(build_map).modules;
            let module = |name| modules.get(&ModuleName::from_str(name));
            assert_eq!(module("a.b").and_then(|p| p.to_str()), Some("/r/a/b.py"));
            assert_eq!(module("c.d"), None);
            assert_eq!(
                module("e.f.g").and_then(|p| p.to_str()),
                Some("/r/e/f/g.py")
            );
            assert_eq!(module("h.i").and_then(|p| p.to_str()), Some("/r/h1/i.py"));
        }
    }
}
