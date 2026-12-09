/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(test)]
mod tests {

    use lifeguard::test_lib::*;

    const WALDO: &str = r#"
        import foo.qux.baz
    "#;
    const FOO_INIT: &str = r#"
    "#;
    const FOO_BAR: &str = r#"
        Bar = "Bar"
    "#;
    const FOO_QUX_BAZ: &str = r#"
        def fn(seconds):
            def wrap(f):
                return f
            return wrap
    "#;

    fn check_main(main: &str, implicit: Vec<&str>) {
        let modules = vec![
            ("__main__", main),
            ("waldo", WALDO),
            ("foo.__init__", FOO_INIT),
            ("foo.bar", FOO_BAR),
            ("foo.qux.baz", FOO_QUX_BAZ),
        ];
        check_errors_and_implicit_imports(modules, vec![("__main__", implicit)]);
    }

    /// Control: access stops at the submodule itself.
    #[test]
    fn test_attribute_access_stopping_at_submodule() {
        check_main(
            r#"
            import foo.bar
            import waldo

            BAZ = foo.qux.baz
        "#,
            vec!["foo.qux", "foo.qux.baz"],
        );
    }

    /// Control: plain call through the unimported submodule.
    #[test]
    fn test_attribute_call_on_unimported_submodule() {
        check_main(
            r#"
            import foo.bar
            import waldo

            VALUE = foo.qux.baz.fn(3600)
        "#,
            vec!["foo.qux", "foo.qux.baz"],
        );
    }

    /// Decorator on a module-level function. The decorator expression is not
    /// routed through the generic expression walk, so the chain must be
    /// recorded by `check_decorators` itself.
    #[test]
    fn test_decorator_on_module_level_function() {
        check_main(
            r#"
            import foo.bar
            import waldo

            @foo.qux.baz.fn(3600)
            def handler():
                pass
        "#,
            vec!["foo.qux.baz"],
        );
    }

    /// The mattermost shape: decorator on a method inside a class body. The
    /// class body executes at import time, so the chain must resolve then.
    #[test]
    fn test_decorator_on_method_in_class_body() {
        check_main(
            r#"
            import foo.bar
            import waldo

            class Handler:
                @foo.qux.baz.fn(3600)
                def run(self):
                    pass
        "#,
            vec!["foo.qux.baz"],
        );
    }

    fn check_test_module(code: &str, implicit: Vec<&str>) {
        let modules = vec![
            ("test_cli", code),
            ("pkg.__init__", ""),
            ("pkg.cli", "def main():\n    pass\n"),
            ("other", "X = 1"),
        ];
        check_errors_and_implicit_imports(modules, vec![("test_cli", implicit)]);
    }

    /// A deferred import first read inside a `sys.stdout` patch loads with the mock installed.
    #[test]
    fn test_import_read_inside_stdout_patch() {
        check_test_module(
            r#"
            from unittest import mock
            from pkg import cli

            def test_help():
                with mock.patch("sys.stdout"):
                    cli.main()
        "#,
            vec!["pkg", "pkg.cli"],
        );
    }

    #[test]
    fn test_import_read_inside_patch_decorator() {
        check_test_module(
            r#"
            from unittest.mock import patch
            from pkg import cli

            @patch("sys.stderr")  # E: unknown-decorator-call
            def test_help(stderr):
                cli.main()
        "#,
            vec!["pkg", "pkg.cli"],
        );
    }

    #[test]
    fn test_import_read_inside_environ_and_redirect_windows() {
        for window in [
            "mock.patch.dict(os.environ, {\"A\": \"1\"})",
            "mock.patch.object(sys, \"meta_path\", [])",
            "contextlib.redirect_stdout(io.StringIO())",
            "mock.patch.object(sys, \"argv\", [\"prog\"])",
            "mock.patch(target=\"sys.stdout\")",
            "mock.patch.dict(\"os.environ\", {})",
        ] {
            let code = format!(
                r#"
            import contextlib
            import io
            import os
            import sys
            from unittest import mock
            from pkg import cli

            def test_help():
                with {window}:
                    cli.main()
        "#
            );
            check_test_module(&code, vec!["pkg", "pkg.cli"]);
        }
    }

    /// A from-imported function is not a module: only its module is recorded.
    #[test]
    fn test_from_imported_function_records_its_module() {
        check_test_module(
            r#"
            from unittest import mock
            from pkg.cli import main

            def test_help():
                with mock.patch("sys.stdout"):
                    main()
        "#,
            vec!["pkg.cli"],
        );
    }

    #[test]
    fn test_dotted_import_read_inside_window() {
        check_test_module(
            r#"
            from unittest import mock
            import pkg.cli

            def test_help():
                with mock.patch("sys.stdout"):
                    pkg.cli.main()
        "#,
            vec!["pkg.cli"],
        );
    }

    /// A patch decorating a class covers its methods, not the class body, which runs at import.
    #[test]
    fn test_class_decorator_covers_methods_only() {
        check_test_module(
            r#"
            from unittest import mock
            import other
            from pkg import cli

            @mock.patch("sys.stdout")  # E: unknown-decorator-call
            class HelpTest:
                VALUE = other.X

                def test_help(self, stdout):
                    cli.main()
        "#,
            vec!["pkg", "pkg.cli"],
        );
    }

    /// `os.path` functions are process-wide, including through another module's `os` binding.
    #[test]
    fn test_os_path_patch_opens_a_window() {
        for window in [
            "mock.patch(\"os.path.abspath\")",
            "mock.patch(\"pkg.cli.os.path.dirname\")",
            "mock.patch(\"pkg.cli.sys.stdout\")",
            "mock.patch.object(os.path, \"isabs\")",
        ] {
            let code = format!(
                r#"
            import os
            from unittest import mock
            from pkg import cli

            def test_help():
                with {window}:
                    cli.main()
        "#
            );
            check_test_module(&code, vec!["pkg", "pkg.cli"]);
        }
    }

    /// The patcher and the patched object are matched through their imports, so renames count.
    #[test]
    fn test_renamed_patcher_or_target_opens_a_window() {
        for window in [
            "mock_patch(\"sys.stdout\")",
            "mock_patch.object(system, \"argv\", [])",
            "mock.patch.object(system, \"stdout\")",
            "mock.patch.dict(environ, {})",
            "capture(io.StringIO())",
            "contextlib2.redirect_stderr(io.StringIO())",
        ] {
            let code = format!(
                r#"
            from contextlib import redirect_stdout as capture
            import contextlib2
            import io
            from os import environ
            import sys as system
            from unittest import mock
            from unittest.mock import patch as mock_patch
            from pkg import cli

            def test_help():
                with {window}:
                    cli.main()
        "#
            );
            check_test_module(&code, vec!["pkg", "pkg.cli"]);
        }
    }

    /// Names assigned a patcher or a patched object count like the imports they alias.
    #[test]
    fn test_assigned_alias_of_patcher_or_target_opens_a_window() {
        for window in [
            "patcher(\"sys.stdout\")",
            "mock.patch.object(system, \"stdout\")",
            "mock.patch.dict(env, {})",
        ] {
            let code = format!(
                r#"
            import os
            import sys
            from unittest import mock
            from pkg import cli
            env = os.environ
            patcher = mock.patch
            system = sys

            def test_help():
                with {window}:
                    cli.main()
        "#
            );
            check_test_module(&code, vec!["pkg", "pkg.cli"]);
        }
    }

    /// An application function that shares a patcher's name opens no window.
    #[test]
    fn test_application_function_named_like_a_patcher_is_not_a_window() {
        for (binding, window) in [
            (
                "def redirect_stdout(stream):\n                pass",
                "redirect_stdout(None)",
            ),
            ("from other import patch", "patch(\"sys.stdout\")"),
            ("import other as mock", "mock.patch.object(sys, \"stdout\")"),
            (
                "import other\n            patch = other.patch",
                "patch(\"sys.stdout\")",
            ),
        ] {
            let code = format!(
                r#"
            import sys
            from pkg import cli
            {binding}

            def test_help():
                with {window}:
                    cli.main()
        "#
            );
            check_test_module(&code, vec![]);
        }
    }

    /// Only process-wide state counts: patching an ordinary attribute does not.
    #[test]
    fn test_import_read_inside_attribute_patch_is_not_implicit() {
        check_test_module(
            r#"
            from unittest import mock
            from pkg import cli

            def test_help():
                with mock.patch("pkg.cli.helper"):
                    cli.main()
        "#,
            vec![],
        );
    }

    #[test]
    fn test_import_read_outside_window_is_not_implicit() {
        check_test_module(
            r#"
            from unittest import mock
            from pkg import cli

            def test_help():
                cli.main()
                with mock.patch("sys.stdout"):
                    print("hi")
        "#,
            vec![],
        );
    }
}
