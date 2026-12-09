/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Discover Python source files under a directory tree by seeding with every
//! `.py` file whose path components are valid Python identifiers and then
//! following imports transitively (optionally into a site-packages directory).
//!
//! Shared by the `gen-source-db` and `run-tree` subcommands.

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use itertools::Itertools;
use ruff_python_ast::Stmt;
use ruff_python_ast::statement_visitor::StatementVisitor;
use ruff_python_ast::statement_visitor::walk_stmt;
use ruff_python_parser::ParseOptions;
use serde::Deserialize;
use walkdir::WalkDir;

use crate::pyrefly::sys_info::PythonVersion;
use crate::runner::to_ruff_version;
use crate::source_map::RawSourceMap;
use crate::source_map::SourceMap;
use crate::source_map::is_python_file;
use crate::source_map::is_valid_python_identifier;
use crate::source_map::resolve_source_map;

#[derive(Deserialize)]
struct PyprojectToml {
    lifeguard: Option<LifeguardConfig>,
    tool: Option<ToolTables>,
    project: Option<ProjectTable>,
}

/// Only `site_packages`; the rest of `[project]` belongs to the packaging standard.
#[derive(Deserialize)]
struct ProjectTable {
    site_packages: Option<String>,
}

#[derive(Deserialize)]
struct ToolTables {
    lifeguard: Option<LifeguardConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LifeguardConfig {
    site_packages: Option<String>,
}

impl PyprojectToml {
    /// `site_packages` from `[tool.lifeguard]` (or the legacy top-level `[lifeguard]`),
    /// falling back to `[project]`.
    fn into_site_packages(self) -> Result<Option<String>> {
        let lifeguard = match (self.lifeguard, self.tool.and_then(|t| t.lifeguard)) {
            (Some(_), Some(_)) => bail!(
                "pyproject.toml has both [lifeguard] and [tool.lifeguard]; keep only [tool.lifeguard]"
            ),
            (legacy, tool) => tool.or(legacy),
        };
        Ok(lifeguard
            .and_then(|l| l.site_packages)
            .or_else(|| self.project.and_then(|p| p.site_packages)))
    }
}

fn build_source_db_key(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy())
        .join("/")
}

/// Try to resolve a dotted module name to a .py file under the given root.
/// Returns the first match found, checking:
///   root/a/b/c.py
///   root/a/b/c/__init__.py
fn resolve_module(root: &Path, parts: &[&str]) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    for part in parts {
        path.push(part);
    }

    // Try as a .py file
    let mut py_path = path.clone();
    py_path.set_extension("py");
    if py_path.is_file() {
        return Some(py_path);
    }

    // Try as a package (__init__.py)
    let init_path = path.join("__init__.py");
    if init_path.is_file() {
        return Some(init_path);
    }

    None
}

/// The `__init__.py` of every package above `file` within `root`, outermost first: Python
/// runs each of them before the module itself.
fn parent_package_inits(root: &Path, file: &Path) -> Vec<PathBuf> {
    let package_dir = if file.file_name().is_some_and(|name| name == "__init__.py") {
        file.parent().and_then(Path::parent)
    } else {
        file.parent()
    };
    let mut inits: Vec<PathBuf> = package_dir
        .into_iter()
        .flat_map(Path::ancestors)
        .take_while(|dir| *dir != root && dir.starts_with(root))
        .map(|dir| dir.join("__init__.py"))
        .filter(|init| init.is_file())
        .collect();
    inits.reverse();
    inits
}

/// Try to resolve a dotted module name against multiple roots.
/// Also tries progressively shorter prefixes (for `from foo.bar import baz`
/// where baz is a name inside foo/bar.py, not a submodule).
fn resolve_import(roots: &[&Path], module: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = module.split('.').collect();

    // Try full path first, then progressively shorter prefixes
    for len in (1..=parts.len()).rev() {
        let prefix = &parts[..len];
        for root in roots {
            if let Some(path) = resolve_module(root, prefix) {
                return Some(path);
            }
        }
    }

    None
}

/// Compute the package name for a Python file given its path relative to a root.
/// The package is always the parent directory, dotted
/// (e.g. `sqlalchemy/sql/__init__.py` → `sqlalchemy.sql`,
/// `sqlalchemy/sql/schema.py` → `sqlalchemy.sql`).
fn package_from_rel_path(rel_path: &Path) -> Option<String> {
    let parts: Vec<&str> = rel_path
        .parent()?
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("."))
    }
}

/// Resolve a relative import to an absolute module name.
/// `level` is the number of leading dots, `module` is the part after the dots (if any),
/// and `package` is the current file's package.
fn resolve_relative_import(level: u32, module: Option<&str>, package: &str) -> Option<String> {
    let parts: Vec<&str> = package.split('.').collect();
    // level=1 means current package, level=2 means parent, etc.
    let keep = parts.len().checked_sub(level.saturating_sub(1) as usize)?;
    if keep == 0 {
        return module.map(|m| m.to_string());
    }
    let base = parts[..keep].join(".");
    match module {
        Some(m) => Some(format!("{}.{}", base, m)),
        None => Some(base),
    }
}

/// Extract dotted module names from import statements in Python source.
/// If `package` is provided, relative imports are resolved against it.
fn extract_imports(
    source: &str,
    package: Option<&str>,
    python_version: PythonVersion,
) -> Vec<String> {
    let ruff_version = to_ruff_version(&python_version);
    let options =
        ParseOptions::from(ruff_python_ast::PySourceType::Python).with_target_version(ruff_version);
    let parsed = ruff_python_parser::parse_unchecked(source, options);
    let module = match parsed.into_syntax() {
        ruff_python_ast::Mod::Module(m) => m,
        _ => return Vec::new(),
    };

    let mut collector = ImportCollector {
        package,
        imports: Vec::new(),
    };
    collector.visit_body(&module.body);
    collector.imports
}

/// Collects the dotted module names an import statement can load, at any nesting depth.
struct ImportCollector<'p> {
    /// The file's package, against which relative imports are resolved.
    package: Option<&'p str>,
    imports: Vec<String>,
}

impl<'a> StatementVisitor<'a> for ImportCollector<'_> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::Import(import) => {
                for alias in &import.names {
                    self.imports.push(alias.name.to_string());
                }
            }
            Stmt::ImportFrom(import_from) => {
                if import_from.level > 0 {
                    // Resolve relative import if we have a package context
                    let Some(pkg) = self.package else {
                        return;
                    };
                    let base = resolve_relative_import(
                        import_from.level,
                        import_from.module.as_ref().map(|m| m.as_str()),
                        pkg,
                    );
                    let Some(base) = base else {
                        return;
                    };
                    for alias in &import_from.names {
                        self.imports.push(format!("{}.{}", base, alias.name));
                    }
                    self.imports.push(base);
                    return;
                }
                if let Some(module) = &import_from.module {
                    let module_str = module.to_string();
                    // Also check if any imported name is itself a submodule
                    // e.g. `from foo import bar` where foo/bar.py exists
                    for alias in &import_from.names {
                        self.imports.push(format!("{}.{}", module_str, alias.name));
                    }
                    self.imports.push(module_str);
                }
            }
            _ => walk_stmt(self, stmt),
        }
    }
}

fn load_site_packages(input_dir: &Path) -> Result<Option<PathBuf>> {
    let pyproject_path = input_dir.join("pyproject.toml");
    if !pyproject_path.is_file() {
        return Ok(None);
    }

    let content = std::fs::read_to_string(&pyproject_path)
        .with_context(|| format!("Failed to read {}", pyproject_path.display()))?;
    let pyproject: PyprojectToml = toml::from_str(&content)
        .with_context(|| format!("Failed to parse {}", pyproject_path.display()))?;

    let site_packages = pyproject
        .into_site_packages()
        .with_context(|| format!("Invalid {}", pyproject_path.display()))?;
    let sp_str = match site_packages {
        Some(s) => s,
        None => return Ok(None),
    };

    let sp_path = Path::new(&sp_str);
    let sp_path = if sp_path.is_absolute() {
        sp_path.to_path_buf()
    } else {
        input_dir.join(sp_path)
    };

    let sp_path = sp_path
        .canonicalize()
        .with_context(|| format!("site_packages path not found: {}", sp_path.display()))?;

    Ok(Some(sp_path))
}

/// Build the source-DB `build_map` for `input_dir` by seeding with every
/// `.py` file under it (whose path components are valid Python identifiers)
/// and then following imports transitively. If `site_packages_override` is
/// Some, it takes precedence over the `site_packages` entry (`[tool.lifeguard]`, else `[project]`) in
/// `<input_dir>/pyproject.toml`. Imports that resolve under site-packages
/// are included as well. Returns the map (rel-path → abs-path) and the
/// number of seed files (rest came from import-following).
pub fn build_source_db(
    input_dir: &Path,
    site_packages_override: Option<&Path>,
    python_version: PythonVersion,
) -> Result<(BTreeMap<String, String>, usize)> {
    let input_dir = input_dir.canonicalize()?;

    // CLI override wins over pyproject.toml
    let site_packages = match site_packages_override {
        Some(sp) => Some(sp.canonicalize().context("site_packages path not found")?),
        None => load_site_packages(&input_dir)?,
    };
    if let Some(ref sp) = site_packages {
        eprintln!("Using site-packages: {}", sp.display());
    }

    // Build search roots
    let mut roots: Vec<&Path> = vec![&input_dir];
    if let Some(ref sp) = site_packages {
        roots.push(sp);
    }

    let mut build_map = BTreeMap::new();
    let mut queue = VecDeque::new();

    // Seed the queue with all .py files under input_dir, skipping directories
    // and files whose names are not valid Python identifiers.
    for entry in WalkDir::new(&input_dir)
        .into_iter()
        .filter_entry(|e| {
            if !e.file_type().is_dir() {
                return true;
            }
            e.depth() == 0
                || e.file_name()
                    .to_str()
                    .is_some_and(is_valid_python_identifier)
        })
        .filter_map(|e| e.ok())
        .filter(|e| {
            is_python_file(e.path())
                && e.path()
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(is_valid_python_identifier)
        })
    {
        let rel_path = entry
            .path()
            .strip_prefix(&input_dir)
            .context("walked a path outside of input_dir")?;
        add_source(&mut build_map, &mut queue, rel_path, entry.path());
    }

    let seed_count = build_map.len();

    // Process the work queue: parse each file for imports, resolve them, add new files
    while let Some(file_path) = queue.pop_front() {
        let source = match std::fs::read_to_string(&file_path) {
            Ok(s) => s,
            Err(_) => continue,
        };

        // For site_packages files, compute the package so relative imports
        // can be resolved. Project files don't need this: the initial walk
        // already seeds every .py under input_dir, so following their relative
        // imports wouldn't discover anything new.
        let package = site_packages
            .as_ref()
            .and_then(|sp| file_path.strip_prefix(sp).ok())
            .and_then(package_from_rel_path);
        let imports = extract_imports(&source, package.as_deref(), python_version);
        for module_name in imports {
            let Some(resolved) = resolve_import(&roots, &module_name) else {
                continue;
            };
            // Most-specific root first: site_packages may be a subdirectory of input_dir.
            let Some(root) = roots.iter().rev().find(|root| resolved.starts_with(root)) else {
                continue;
            };
            let under_root = |path: &Path| {
                path.strip_prefix(root)
                    .expect("should be under the root it was found in")
                    .to_path_buf()
            };
            // A known module's parent packages were queued with it (or seeded by the walk).
            if build_map.contains_key(&build_source_db_key(&under_root(&resolved))) {
                continue;
            }
            let mut found = parent_package_inits(root, &resolved);
            found.push(resolved);
            for path in found {
                add_source(&mut build_map, &mut queue, &under_root(&path), &path);
            }
        }
    }

    Ok((build_map, seed_count))
}

/// Record the module at `rel_path` unless known, and queue `path` to follow its imports. It is
/// named by its own path: Python imports `pkg/alias.py -> real.py` as a module of its own.
fn add_source(
    build_map: &mut BTreeMap<String, String>,
    queue: &mut VecDeque<PathBuf>,
    rel_path: &Path,
    path: &Path,
) {
    let key = build_source_db_key(rel_path);
    if build_map.contains_key(&key) {
        return;
    }
    // A dangling symlink provides no module.
    let Ok(full_path) = path.canonicalize() else {
        return;
    };
    build_map.insert(key, full_path.to_string_lossy().into_owned());
    queue.push_back(path.to_path_buf());
}

/// Convert a `build_map` (as produced by [`build_source_db`]) into a
/// [`SourceMap`], applying the standard priority resolution (`__init__.py` >
/// `.py`) on duplicates.
pub fn make_source_map(build_map: BTreeMap<String, String>) -> SourceMap {
    let raw: RawSourceMap = build_map
        .into_iter()
        .map(|(k, v)| (k, PathBuf::from(v)))
        .collect();
    resolve_source_map(raw)
}
