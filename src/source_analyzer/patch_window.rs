/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Imports first read inside a patch window: a `with` over, or a function or class decorated
//! with, a block that replaces process-wide state (`mock.patch("sys.stdout")`,
//! `redirect_stdout(...)`). Their deferred import would run under the patch.

use pyrefly_python::module_name::ModuleName;
use pyrefly_util::visit::Visit;
use ruff_python_ast::Decorator;
use ruff_python_ast::Expr;
use ruff_python_ast::ExprCall;
use ruff_python_ast::Stmt;

use super::SourceAnalyzer;
use super::string_literal_module;
use crate::hasher::AHashSet;
use crate::module_effects::ModuleEffects;
use crate::traits::ExprExt;
use crate::traits::ModuleNameExt;

/// Process-wide state an import can read while it runs.
const PATCH_WINDOW_TARGETS: &[&str] = &[
    "sys.argv",
    "sys.stdout",
    "sys.stderr",
    "sys.stdin",
    "sys.path",
    "sys.meta_path",
    "sys.path_hooks",
    "os.environ",
];

/// A function of `os.path` (`os.path.dirname`): the module is shared by the whole process.
fn is_os_path_function(name: &str) -> bool {
    name.strip_prefix("os.path.")
        .is_some_and(|attr| !attr.is_empty() && !attr.contains('.'))
}

/// Whether patching `target` replaces process-wide state: a listed target or an `os.path`
/// function, also when reached through another module's binding (`pkg.mod.os.path.dirname`).
fn is_process_wide_target(target: &ModuleName) -> bool {
    let s = target.as_str();
    let is_listed =
        |suffix: &str| PATCH_WINDOW_TARGETS.contains(&suffix) || is_os_path_function(suffix);
    is_listed(s)
        || s.match_indices('.')
            .any(|(dot, _)| is_listed(&s[dot + 1..]))
}

/// The modules `patch`, `patch.object` and `patch.dict` can be imported from.
const PATCH_MODULES: &[&str] = &["unittest.mock", "mock"];

/// The top-level packages every patcher and redirect above comes from.
const PATCHER_PACKAGES: &[&str] = &["unittest", "mock", "contextlib", "contextlib2"];

const REDIRECTS: &[&str] = &[
    "contextlib.redirect_stdout",
    "contextlib.redirect_stderr",
    "contextlib2.redirect_stdout",
    "contextlib2.redirect_stderr",
];

fn is_patcher(name: &ModuleName, method: &str) -> bool {
    PATCH_MODULES.iter().any(|module| {
        name.as_str()
            .strip_prefix(module)
            .and_then(|rest| rest.strip_prefix(".patch"))
            .is_some_and(|rest| rest == method)
    })
}

impl SourceAnalyzer<'_> {
    /// Record the module-level imports first read inside a block that patches process-wide
    /// state, so they load before the block opens.
    pub(super) fn check_patch_windows(&self, output: &mut ModuleEffects) {
        if !self.imports_a_patcher() {
            return;
        }
        for stmt in &self.parsed_module.ast.body {
            self.collect_patch_window_imports(stmt, false, output);
        }
    }

    /// What `x` names through the module's own import bindings, so `import sys as s` still
    /// names `sys` and an application function of the same name names nothing.
    fn imported_name(&self, x: &Expr) -> Option<ModuleName> {
        let res = self.info.resolve(&self.cursor, x)?;
        if !res.is_import() || res.scope != self.info.module_name {
            return None;
        }
        res.qualify_import_access(&x.full_name()?)
    }

    /// Whether `x` opens a window during which process-wide state is replaced:
    /// `patch("sys.stdout")`, `patch.object(sys, "stdout")`, `patch.dict(os.environ, ...)`,
    /// `redirect_stdout(...)`.
    fn opens_patch_window(&self, x: &Expr) -> bool {
        let Expr::Call(ExprCall {
            func, arguments, ..
        }) = x
        else {
            return false;
        };
        let Some(fname) = self.imported_name(func) else {
            return false;
        };
        if REDIRECTS.contains(&fname.as_str()) {
            return true;
        }
        let is_target = |target: ModuleName| is_process_wide_target(&target);
        if is_patcher(&fname, ".object") {
            let attr = arguments
                .find_argument_value("attribute", 1)
                .and_then(string_literal_module);
            return arguments
                .find_argument_value("target", 0)
                .and_then(|e| self.imported_name(e))
                .zip(attr)
                .is_some_and(|(obj, attr)| is_target(obj.concat(&attr)));
        }
        if is_patcher(&fname, ".dict") {
            return arguments
                .find_argument_value("in_dict", 0)
                .and_then(|e| string_literal_module(e).or_else(|| self.imported_name(e)))
                .is_some_and(is_target);
        }
        is_patcher(&fname, "")
            && arguments
                .find_argument_value("target", 0)
                .and_then(string_literal_module)
                .is_some_and(is_target)
    }

    /// Record the module-level imports read inside a patch window: a `with` over one, or a
    /// function or class decorated with one. Their deferred import would run under the patch.
    fn collect_patch_window_imports(&self, x: &Stmt, in_window: bool, output: &mut ModuleEffects) {
        let decorated = |decorators: &[Decorator]| {
            decorators
                .iter()
                .any(|d| self.opens_patch_window(&d.expression))
        };
        // The window's own expressions run before it opens; only what it encloses runs inside.
        // Inside a window `visit` already reaches every nested statement's expressions.
        if in_window {
            self.record_statement_names(x, &mut output.patch_window_imports);
            return;
        }
        let opens = match x {
            Stmt::With(w) => w
                .items
                .iter()
                .any(|i| self.opens_patch_window(&i.context_expr)),
            Stmt::FunctionDef(f) => decorated(&f.decorator_list),
            // A class decorator patches its methods; the class body itself runs at import.
            Stmt::ClassDef(c) if decorated(&c.decorator_list) => {
                for stmt in &c.body {
                    let method = matches!(stmt, Stmt::FunctionDef(_));
                    self.collect_patch_window_imports(stmt, in_window || method, output);
                }
                return;
            }
            _ => false,
        };
        x.recurse(&mut |c| self.collect_patch_window_imports(c, in_window || opens, output));
    }

    /// A window needs a patcher bound by an import, so a module importing none of their
    /// packages skips the second walk.
    fn imports_a_patcher(&self) -> bool {
        let module = self.info.module_name;
        let missing = self
            .import_graph
            .get_missing_imports(&module)
            .into_iter()
            .flatten();
        self.import_graph
            .get_imports(&module)
            .chain(missing)
            .any(|import| PATCHER_PACKAGES.contains(&import.first_component().as_str()))
    }

    /// The modules `x` and every statement nested in it read through module-level imports.
    fn record_statement_names(&self, x: &Stmt, imports: &mut AHashSet<ModuleName>) {
        // `visit` reaches the expressions of every nested statement.
        x.visit(&mut |e: &Expr| self.record_window_names(e, imports));
    }

    fn record_window_names(&self, x: &Expr, imports: &mut AHashSet<ModuleName>) {
        if let Expr::Name(_) = x
            && let Some(res) = self.info.resolve(&self.cursor, x)
            && res.is_import()
            && res.scope == self.info.module_name
        {
            // Resolving `from pkg import name` runs `pkg`, then `pkg.name` when it is a module.
            // Only modules are recorded: a name that never loads would keep its importer eager.
            let module = self.info.module_name;
            let is_module = |m: &ModuleName| {
                self.import_graph.contains(m) || self.import_graph.has_missing_import(&module, m)
            };
            imports.extend(
                res.import_parent()
                    .into_iter()
                    .chain(res.imported_target())
                    .filter(is_module),
            );
        }
        x.recurse(&mut |c| self.record_window_names(c, imports));
    }
}
