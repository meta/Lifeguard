/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use clap::Parser;
    use lifeguard::commands::read_msgpack;
    use lifeguard::commands::run_tree::RunTreeArgs;
    use lifeguard::commands::run_tree::run;
    use lifeguard::commands::show_effects;
    use lifeguard::commands::show_effects::ShowEffectsArgs;
    use lifeguard::test_lib::populate_temp_dir;
    use serde_json::Value;

    #[test]
    fn test_run_tree_resolves_cli_site_packages() {
        let tmp = populate_temp_dir(&[
            ("proj/main.py", "import foo\n"),
            ("sp/foo/__init__.py", ""),
            ("sp/bar/__init__.py", ""),
        ]);
        let proj = tmp.path().join("proj");
        let sp = tmp.path().join("sp");
        let output = tmp.path().join("out.json");

        let args = RunTreeArgs::try_parse_from([
            "run-tree",
            proj.to_str().unwrap(),
            output.to_str().unwrap(),
            "--site-packages",
            sp.to_str().unwrap(),
            "--sorted-output",
        ])
        .unwrap();
        run(args).unwrap();

        let content = fs::read_to_string(&output).unwrap();
        let value: Value = serde_json::from_str(&content).unwrap();
        let modules: BTreeSet<&str> = value["LAZY_ELIGIBLE"]
            .as_object()
            .expect("LAZY_ELIGIBLE object in output JSON")
            .keys()
            .map(|s| s.as_str())
            .collect();
        // `foo` appears only because --site-packages caused its resolution.
        // `bar` doesn't.
        assert_eq!(modules, BTreeSet::from(["main", "foo"]));
    }

    /// JSON unless the invocation asks for MessagePack, which decodes to the same structure.
    #[test]
    fn test_output_format_is_chosen_at_invocation() {
        let tmp = populate_temp_dir(&[("proj/main.py", "import foo\n"), ("proj/foo.py", "")]);
        let proj = tmp.path().join("proj");
        let analyze = |name: &str, format: &[&str]| {
            let output = tmp.path().join(name);
            let mut argv = vec![
                "run-tree",
                proj.to_str().unwrap(),
                output.to_str().unwrap(),
                "--sorted-output",
            ];
            argv.extend(format);
            run(RunTreeArgs::try_parse_from(argv).unwrap()).unwrap();
            output
        };

        let json = fs::read(analyze("out.json", &[])).unwrap();
        assert_eq!(json.first(), Some(&b'{'), "JSON by default");
        let json: Value = serde_json::from_slice(&json).unwrap();
        let msgpack = analyze("out.msgpack", &["--output-format", "msgpack"]);
        assert_eq!(read_msgpack(&msgpack).unwrap(), json);
        assert!(json["LAZY_ELIGIBLE"]["main"].is_array());
    }

    /// `collections` binds `abc` itself from 3.13 (gh-125245); before that, reading
    /// `collections.abc` needs something to have imported the submodule.
    #[test]
    fn test_collections_abc_is_an_attribute_from_3_13() {
        let implicit_imports = |version: &str| {
            let tmp = populate_temp_dir(&[(
                "proj/m.py",
                "import collections\nx = collections.abc.Mapping\n",
            )]);
            let proj = tmp.path().join("proj");
            let output = tmp.path().join("out.json");
            let verbose = tmp.path().join("verbose.txt");
            let args = RunTreeArgs::try_parse_from([
                "run-tree",
                proj.to_str().unwrap(),
                output.to_str().unwrap(),
                "--verbose-output",
                verbose.to_str().unwrap(),
                "--python-version",
                version,
            ])
            .unwrap();
            run(args).unwrap();
            let value: Value = serde_json::from_str(&fs::read_to_string(&output).unwrap()).unwrap();
            value["IMPLICIT_IMPORTS"]["m"].clone()
        };
        assert_eq!(
            implicit_imports("3.12"),
            serde_json::json!(["collections.abc"])
        );
        assert_eq!(implicit_imports("3.13"), Value::Null, "3.13 binds `abc`");
        assert_eq!(implicit_imports("3.14"), Value::Null, "3.14 binds `abc`");
    }

    #[test]
    fn test_run_tree_keeps_non_utf8_module_eager() {
        let tmp = populate_temp_dir(&[("proj/user.py", "import enc\n")]);
        let proj = tmp.path().join("proj");
        fs::write(
            proj.join("enc.py"),
            b"# -*- coding: shift_jis -*-\nimport os\nx = \"\x83\x5c\"; os.chdir(\"/\") #\"\n",
        )
        .unwrap();
        let output = tmp.path().join("out.json");

        let args = RunTreeArgs::try_parse_from([
            "run-tree",
            proj.to_str().unwrap(),
            output.to_str().unwrap(),
        ])
        .unwrap();
        run(args).unwrap();

        let value: Value = serde_json::from_str(&fs::read_to_string(&output).unwrap()).unwrap();
        let lazy_eligible = value["LAZY_ELIGIBLE"]
            .as_object()
            .expect("LAZY_ELIGIBLE object in output JSON");
        assert!(!lazy_eligible.contains_key("enc"), "{lazy_eligible:?}");
        assert_eq!(lazy_eligible["user"], serde_json::json!(["enc"]));
    }

    #[test]
    fn test_run_tree_survives_deeply_nested_expression() {
        // 9,000 terms nest the AST 9,000 deep; CPython 3.12 and 3.14 both compile it.
        let deep = format!(
            "import os\nx = {}\nos.chdir('/')\n",
            ["1"; 9000].join(" + ")
        );
        let tmp = populate_temp_dir(&[("proj/user.py", "import deep\n"), ("proj/deep.py", &deep)]);
        let output = tmp.path().join("out.json");

        let args = RunTreeArgs::try_parse_from([
            "run-tree",
            tmp.path().join("proj").to_str().unwrap(),
            output.to_str().unwrap(),
        ])
        .unwrap();
        run(args).unwrap();

        let value: Value = serde_json::from_str(&fs::read_to_string(&output).unwrap()).unwrap();
        assert_eq!(value["LAZY_ELIGIBLE"]["user"], serde_json::json!(["deep"]));
    }

    #[test]
    fn test_show_effects_rejects_non_python_file() {
        let tmp = populate_temp_dir(&[("module.txt", "x = 1\n")]);
        let path = tmp.path().join("module.txt");
        let args =
            ShowEffectsArgs::try_parse_from(["show-effects", path.to_str().unwrap()]).unwrap();
        assert!(show_effects::run(args).is_err());
    }
}
