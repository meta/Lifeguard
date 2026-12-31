/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::borrow::Borrow;
use std::collections::HashSet;
use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use clap::Parser;
use pyrefly_python::module::Module;
use pyrefly_python::module_name::ModuleName;
use rayon::prelude::*;
use tempfile::TempDir;

use crate::analyzer::AnalyzedModule;
use crate::analyzer::analyze;
use crate::cache::CachedModuleSafety;
use crate::cache::CachedSafety;
use crate::cache::ConstructorCallees;
use crate::cache::LibraryCache;
use crate::cache::MergedClassFacts;
use crate::cache::MergedConstructorCallees;
use crate::cache::ReduceWorkspace;
use crate::commands::analyze_binary;
use crate::commands::analyze_binary::AnalyzeBinaryArgs;
use crate::commands::analyze_library;
use crate::commands::analyze_library::AnalyzeLibraryArgs;
use crate::config::AnalysisConfig;
use crate::effects::Effect;
use crate::errors::ErrorKind;
use crate::errors::SafetyError;
use crate::exports::Exports;
use crate::format::ErrorString;
use crate::graph::Graph;
use crate::hasher::AHashMap;
use crate::hasher::AHashSet;
use crate::hasher::HashMapExt;
use crate::hasher::HashSetExt;
use crate::imports::ImportGraph;
use crate::module_effects::ModuleEffects;
use crate::module_parser::ParsedModule;
use crate::module_parser::declared_stub_names;
use crate::module_parser::parse_pyi_with_version;
use crate::module_parser::parse_source_with_version;
use crate::module_safety::FunctionSafetyInfo;
use crate::module_safety::ModuleSafety;
use crate::module_safety::SafetyResult;
use crate::mro::ClassHierarchy;
use crate::output::LifeGuardAnalysis;
use crate::project;
use crate::project::AnalysisMap;
use crate::project::AnalysisOutput;
use crate::project::SafetyMap;
use crate::pyrefly::sys_info::PythonVersion;
use crate::runner::Options;
use crate::runner::default_python_version;
use crate::safety_resolver::InheritedVerdictMap;
use crate::safety_resolver::MergedFacts;
use crate::safety_resolver::ReExportTargets;
use crate::safety_resolver::SafetyResolver;
use crate::source_map::AstResult;
use crate::source_map::ModuleProvider;
use crate::stubs::Stubs;
use crate::traits::AsStr;
use crate::traits::ModuleExt;
use crate::traits::ModuleNameExt;

// ---------------------------------------------------------------------------
// Shared stub state
// ---------------------------------------------------------------------------

/// Strip the indentation common to every line, so a snippet can be indented to
/// line up with the surrounding Rust without being a Python `IndentationError`.
///
/// Line count is preserved, so error line numbers are unaffected.
pub fn dedent(code: &str) -> String {
    let indent = code
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    if indent == 0 {
        return code.to_owned();
    }
    itertools::Itertools::intersperse(
        code.lines().map(|line| line.get(indent..).unwrap_or("")),
        "\n",
    )
    .chain(code.ends_with('\n').then_some("\n"))
    .collect()
}

/// The bundled stubs shared by tests using the default Python version.
pub fn shared_stubs() -> &'static Stubs {
    &versioned_stubs(default_python_version()).stubs
}

/// Leaked so every test in the process borrows one instance per version.
fn versioned_stubs(python_version: PythonVersion) -> &'static TestStubs {
    static STUBS: LazyLock<Mutex<AHashMap<PythonVersion, &'static TestStubs>>> =
        LazyLock::new(Mutex::default);
    let mut stubs = STUBS.lock().unwrap_or_else(|e| e.into_inner());
    stubs
        .entry(python_version)
        .or_insert_with(|| Box::leak(Box::new(TestStubs::new(python_version))))
}

#[derive(Default)]
struct TestStub {
    parsed: OnceLock<ParsedModule>,
    imports: OnceLock<Vec<ModuleName>>,
}

/// The admitted stubs' analyses for one Python version and `__main__` module.
type StubAnalyses = AHashMap<ModuleName, OnceLock<AnalyzedModule>>;
type StubAnalysesKey = (PythonVersion, Option<ModuleName>, Arc<[ModuleName]>);

/// Parsing and import discovery are lazy and versioned, since stubs use
/// `sys.version_info` guards.
struct TestStubs {
    stubs: Stubs,
    config: AnalysisConfig,
    modules: AHashMap<ModuleName, TestStub>,
    top_level_packages: AHashSet<ModuleName>,
    graph_nodes: OnceLock<Graph>,
    analyses: Mutex<AHashMap<StubAnalysesKey, Arc<StubAnalyses>>>,
}

impl TestStubs {
    fn new(version: PythonVersion) -> Self {
        let stubs = Stubs::new_with_version(version);
        let modules: AHashMap<ModuleName, TestStub> = stubs
            .raw_sources_iter()
            .map(|(&name, _)| (name, TestStub::default()))
            .collect();
        let top_level_packages = modules.keys().map(top_level_package).collect();
        Self {
            stubs,
            config: AnalysisConfig::with_python_version(version, None),
            modules,
            top_level_packages,
            graph_nodes: OnceLock::new(),
            analyses: Mutex::default(),
        }
    }

    /// The analyses of the admitted stubs under `config`. A stub's analysis is fixed
    /// by these, since the fixture shares no package with any bundled stub.
    fn analyses(&self, admitted: &Arc<[ModuleName]>, config: &AnalysisConfig) -> Arc<StubAnalyses> {
        let key = (
            config.sys_info.version(),
            config.main_module,
            Arc::clone(admitted),
        );
        let mut analyses = self.analyses.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = || Arc::new(admitted.iter().map(|n| (*n, OnceLock::new())).collect());
        Arc::clone(analyses.entry(key).or_insert_with(fresh))
    }

    fn parse(&self, name: &ModuleName) -> Option<&ParsedModule> {
        let stub = self.modules.get(name)?;
        Some(stub.parsed.get_or_init(|| {
            parse_pyi_with_version(
                self.stubs.get_raw_source(name).expect("known bundled stub"),
                *name,
                self.stubs.is_init(name),
                self.config.sys_info.version(),
            )
        }))
    }

    fn imports(&self, name: &ModuleName) -> &[ModuleName] {
        self.modules[name].imports.get_or_init(|| {
            // A from-import can name either a submodule or an attribute.
            let graph = self.graph_nodes.get_or_init(|| {
                let mut graph = Graph::with_capacity(self.modules.len(), 0);
                for name in self.modules.keys() {
                    graph.add_node(name);
                }
                graph
            });
            let module = self.parse(name).expect("known bundled stub");
            ImportGraph::known_imports(module, graph, &self.config)
        })
    }

    /// Admit each imported stub and its ancestors, then follow stub imports.
    fn reachable(&self, roots: impl Iterator<Item = ModuleName>) -> AHashSet<ModuleName> {
        let mut seen = AHashSet::new();
        let mut queue = Vec::new();

        for root in roots {
            for name in std::iter::once(root).chain(root.iter_parents().map(|(name, _)| name)) {
                if self.modules.contains_key(&name) && seen.insert(name) {
                    queue.push(name);
                }
            }
        }

        while let Some(name) = queue.pop() {
            for &import in self.imports(&name) {
                if seen.insert(import) {
                    queue.push(import);
                }
            }
        }

        // The analyzer consults builtins without following its imports.
        seen.insert(ModuleName::builtins());
        seen
    }
}

fn top_level_package(name: &ModuleName) -> ModuleName {
    let name = name.as_str();
    ModuleName::from_str(name.split_once('.').map_or(name, |(top, _)| top))
}

// ---------------------------------------------------------------------------
// TestSources: in-memory ModuleProvider for tests
// ---------------------------------------------------------------------------

struct TestModule {
    code: String,
    companion_stub: Option<String>,
}

/// A snippet is parsed on every call; a bundled stub's AST is shared by every test.
pub enum TestParsed<'a> {
    Snippet(ParsedModule),
    Bundled(&'a ParsedModule),
}

impl Borrow<ParsedModule> for TestParsed<'_> {
    fn borrow(&self) -> &ParsedModule {
        match self {
            Self::Snippet(module) => module,
            Self::Bundled(module) => module,
        }
    }
}

/// Test implementation of ModuleProvider: in-memory snippets over the bundled stubs.
pub struct TestSources {
    modules: AHashMap<ModuleName, TestModule>,
    stub_modules: AHashSet<ModuleName>,
    parse_errors: AHashSet<ModuleName>,
    names: Vec<ModuleName>,
    /// Modules parsed as an `__init__.py`: every ancestor of a module name.
    packages: AHashSet<ModuleName>,
    python_version: PythonVersion,
    bundled: &'static TestStubs,
    /// The admitted bundled stubs, sorted; `None` when a fixture module shares a
    /// package with a bundled stub, so its stubs' analyses are not reused.
    admitted_stubs: Option<Arc<[ModuleName]>>,
}

impl TestSources {
    pub fn new(modules: &[(&str, &str)]) -> Self {
        Self::new_impl(modules, &[], default_python_version())
    }

    pub fn new_with_version(modules: &[(&str, &str)], python_version: PythonVersion) -> Self {
        Self::new_impl(modules, &[], python_version)
    }

    pub fn new_with_stubs(modules: &[(&str, &str)], stub_names: &[&str]) -> Self {
        Self::new_impl(modules, stub_names, default_python_version())
    }

    fn new_impl(
        modules: &[(&str, &str)],
        stub_names: &[&str],
        python_version: PythonVersion,
    ) -> Self {
        let mut module_map = AHashMap::with_capacity(modules.len());
        let mut names = Vec::with_capacity(modules.len());
        for (name, code) in modules {
            let mod_name = ModuleName::from_str(name);
            let module = TestModule {
                code: dedent(code),
                companion_stub: None,
            };
            if module_map.insert(mod_name, module).is_none() {
                names.push(mod_name);
            }
        }

        let stub_modules: AHashSet<ModuleName> =
            stub_names.iter().map(|n| ModuleName::from_str(n)).collect();

        let mut sources = Self {
            modules: module_map,
            stub_modules,
            parse_errors: AHashSet::new(),
            names,
            packages: AHashSet::new(),
            python_version,
            bundled: versioned_stubs(python_version),
            admitted_stubs: None,
        };
        sources.add_packages_of(sources.names.clone());
        let stubs = sources.referenced_stubs();
        sources.add_packages_of(stubs.iter().copied());
        sources.names.extend(
            stubs
                .into_iter()
                .filter(|name| !sources.modules.contains_key(name)),
        );
        let shadowed = sources
            .modules
            .keys()
            .any(|name| sources.shares_stub_package(name));
        if !shadowed {
            let mut admitted: Vec<ModuleName> = sources
                .names
                .iter()
                .filter(|name| !sources.modules.contains_key(name))
                .copied()
                .collect();
            admitted.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
            sources.admitted_stubs = Some(admitted.into());
        }
        sources
    }

    fn shares_stub_package(&self, name: &ModuleName) -> bool {
        self.bundled
            .top_level_packages
            .contains(&top_level_package(name))
    }

    /// The reusable analyses `name` belongs to, if it is an admitted bundled stub.
    fn stub_analyses(
        &self,
        name: &ModuleName,
        config: &AnalysisConfig,
    ) -> Option<Arc<StubAnalyses>> {
        let admitted = self.admitted_stubs.as_ref()?;
        let bundled = self.is_stub(name) && !self.stub_modules.contains(name);
        bundled.then(|| self.bundled.analyses(admitted, config))
    }

    /// A shard still parses `pkg/__init__.py` as a package when `pkg`'s submodules sit in
    /// another shard, as a real path would.
    fn add_packages_of(&mut self, names: impl IntoIterator<Item = ModuleName>) {
        for name in names {
            self.packages
                .extend(name.iter_parents().map(|(parent, _)| parent));
        }
    }

    /// The stubs the test modules can reach. Resolved by graphing the test
    /// modules on their own: every import that fails to resolve against them is
    /// a candidate stub name.
    fn referenced_stubs(&self) -> AHashSet<ModuleName> {
        let graph = ImportGraph::make(self, &self.bundled.config);
        let unresolved = self.names.iter().flat_map(|name| {
            let missing = graph.get_missing_imports(name).into_iter();
            let ambiguous = graph.get_ambiguous_imports(name).into_iter();
            missing.chain(ambiguous).flatten().copied()
        });
        self.bundled.reachable(unresolved)
    }

    pub fn with_parse_errors(mut self, error_modules: &[&str]) -> Self {
        for name in error_modules {
            let mod_name = ModuleName::from_str(name);
            if !self.names.contains(&mod_name) {
                self.names.push(mod_name);
            }
            if self.shares_stub_package(&mod_name) {
                self.admitted_stubs = None;
            }
            self.parse_errors.insert(mod_name);
        }
        self
    }

    /// Ship each stub as the `.pyi` next to the named module's `.py`.
    pub fn with_companion_stubs(mut self, stubs: &[(&str, &str)]) -> Self {
        for (name, code) in stubs {
            if let Some(module) = self.modules.get_mut(&ModuleName::from_str(name)) {
                module.companion_stub = Some(dedent(code));
            }
        }
        self
    }

    pub fn get_code(&self, name: &ModuleName) -> Option<&str> {
        self.modules.get(name).map(|module| module.code.as_str())
    }
}

impl ModuleProvider for TestSources {
    type Parsed<'a> = TestParsed<'a>;

    fn module_names_iter(&self) -> impl Iterator<Item = &ModuleName> {
        self.names.iter()
    }

    fn module_names_par_iter(&self) -> impl ParallelIterator<Item = &ModuleName> {
        self.names.par_iter()
    }

    fn len(&self) -> usize {
        self.names.len()
    }

    fn parse(&self, name: &ModuleName) -> Option<AstResult<TestParsed<'_>>> {
        if self.parse_errors.contains(name) {
            return Some(AstResult::ParserError(anyhow::anyhow!("parse error")));
        }

        let Some(module) = self.modules.get(name) else {
            return self
                .bundled
                .parse(name)
                .map(|module| AstResult::Ok(TestParsed::Bundled(module)));
        };
        if self.stub_modules.contains(name) {
            let parsed = parse_pyi_with_version(&module.code, *name, false, self.python_version);
            return Some(AstResult::Ok(TestParsed::Snippet(parsed)));
        }
        let is_init = self.packages.contains(name);
        let mut parsed =
            parse_source_with_version(&module.code, *name, is_init, self.python_version);
        parsed.companion_stub_names = module
            .companion_stub
            .as_deref()
            .map(|stub| declared_stub_names(stub, *name, is_init, self.python_version));
        // Ruff recovers from syntax errors and the production read path
        // treats a broken file as missing, so a malformed snippet would
        // otherwise be analyzed as a best-effort AST and quietly assert
        // against behaviour real code never reaches. Use `with_parse_errors`
        // to exercise unparseable modules on purpose.
        assert!(
            parsed.first_syntax_error().is_none(),
            "test snippet for module `{}` does not parse: {}",
            name.as_str(),
            parsed.first_syntax_error().unwrap_or_default(),
        );
        Some(AstResult::Ok(TestParsed::Snippet(parsed)))
    }

    fn is_stub(&self, name: &ModuleName) -> bool {
        if self.stub_modules.contains(name) {
            return true;
        }
        // A module is a stub only if it comes from stubs and is NOT overridden by a test module
        !self.modules.contains_key(name) && self.bundled.modules.contains_key(name)
    }

    fn overrides_source(&self, name: &ModuleName) -> bool {
        self.stub_modules.contains(name) && self.modules.contains_key(name)
    }

    fn stubs(&self) -> &Stubs {
        &self.bundled.stubs
    }

    fn reused_analysis(
        &self,
        name: &ModuleName,
        config: &AnalysisConfig,
    ) -> Option<AnalyzedModule> {
        let analyses = self.stub_analyses(name, config)?;
        analyses.get(name)?.get().cloned()
    }

    fn offer_analysis(
        &self,
        name: &ModuleName,
        config: &AnalysisConfig,
        analysis: &AnalyzedModule,
    ) {
        if let Some(analyses) = self.stub_analyses(name, config)
            && let Some(cell) = analyses.get(name)
        {
            cell.get_or_init(|| analysis.clone());
        }
    }
}

// ---------------------------------------------------------------------------
// Test expectation infrastructure
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExpectedError {
    line_no: usize,
    error: String,
}

#[derive(Clone, Debug)]
pub struct Expectation {
    errors: Vec<ExpectedError>,
}

impl Expectation {
    fn parse_line(&mut self, line_no: usize, mut s: &str) {
        while let Some((prefix, err)) = s.trim().rsplit_once("# E:") {
            self.errors.push(ExpectedError {
                line_no,
                error: err.trim().to_owned(),
            });
            s = prefix.trim_end();
        }
    }

    pub fn parse(s: &str) -> Self {
        let mut res = Self { errors: Vec::new() };
        for (line_no, line) in s.lines().enumerate() {
            res.parse_line(line_no + 1, line)
        }
        res
    }
}

trait ToExpected {
    fn to_expected(&self, mi: &Module) -> ExpectedError;
}

impl ToExpected for SafetyError {
    fn to_expected(&self, mi: &Module) -> ExpectedError {
        ExpectedError {
            line_no: mi.get_line_no(self.range.start()),
            error: self.kind.error_string(),
        }
    }
}

impl ToExpected for Effect {
    fn to_expected(&self, mi: &Module) -> ExpectedError {
        ExpectedError {
            line_no: mi.get_line_no(self.range.start()),
            error: self.kind.error_string(),
        }
    }
}

enum Check {
    Errors,
    Effects,
}

// Parse code for expected error strings, and compare them to the actual results.
// Handles both errors and effects.
fn check_output(
    modules: &[(&str, &str)],
    check: Check,
    implicit_imports: Option<Vec<(&str, Vec<&str>)>>,
) {
    check_output_with_config(modules, check, implicit_imports, AnalysisConfig::default());
}

fn check_output_with_config(
    modules: &[(&str, &str)],
    check: Check,
    implicit_imports: Option<Vec<(&str, Vec<&str>)>>,
    config: AnalysisConfig,
) {
    if let Some(mismatch) = output_mismatch(modules, check, implicit_imports, config) {
        panic!("{mismatch}");
    }
}

/// How the analysis differs from the modules' annotations, or `None` when they
/// agree. Split out from [`check_output_with_config`] so a test over a table of
/// snippets can report every row that fails rather than only the first.
fn output_mismatch(
    modules: &[(&str, &str)],
    check: Check,
    implicit_imports: Option<Vec<(&str, Vec<&str>)>>,
    config: AnalysisConfig,
) -> Option<String> {
    let sources = TestSources::new(modules);
    let (safety_map, effect_map) = match check {
        Check::Errors => (Some(snippet_safety(&sources, &config)), AHashMap::new()),
        Check::Effects => (None, snippet_effects(&sources, &config)),
    };

    for (module_name_str, _) in modules {
        let module_name = ModuleName::from_str(module_name_str);
        let code = sources
            .get_code(&module_name)
            .expect("missing test snippet");
        let module_info = Module::make(module_name_str, code);

        let errs = if let Some(safety_map) = &safety_map {
            let safety_ref = safety_map.get(&module_name).unwrap();
            let module_safety = safety_ref.as_safety().expect("Failed to get module safety");
            if let Some(ref implicit_imports) = implicit_imports {
                check_implicit_imports(
                    &module_name,
                    implicit_imports.to_vec(),
                    module_safety.implicit_imports.clone().into_iter().collect(),
                );
            }
            get_safety_errors(module_safety, &module_info)
        } else {
            get_effects(&effect_map[&module_name], &module_info)
        };
        if let Some(mismatch) = expectation_mismatch(code, &errs) {
            return Some(mismatch);
        }
    }
    None
}

/// The whole-program safety map the error assertions read.
fn snippet_safety(sources: &TestSources, config: &AnalysisConfig) -> SafetyMap {
    let (import_graph, exports, in_scope) = ImportGraph::make_with_exports(sources, config);
    project::run_safety_analysis(sources, &exports, &import_graph, config, &in_scope)
}

/// Each snippet's own effects; the stubs it reaches are not analyzed.
fn snippet_effects(
    sources: &TestSources,
    config: &AnalysisConfig,
) -> AHashMap<ModuleName, ModuleEffects> {
    let (import_graph, exports, _) = ImportGraph::make_with_exports(sources, config);
    sources
        .modules
        .keys()
        .map(|name| {
            let parsed = sources.parse(name).expect("missing test snippet");
            let parsed = parsed.as_parsed().expect("failed to parse test snippet");
            let output = analyze(parsed, &exports, &import_graph, sources.stubs(), config);
            (*name, output.module_effects)
        })
        .collect()
}

/// Compare what the analysis found in a module against the expectations
/// annotated in its source.
fn assert_expectations(code: &str, errs: &[ExpectedError]) {
    if let Some(mismatch) = expectation_mismatch(code, errs) {
        panic!("{mismatch}");
    }
}

/// How the analysis differs from the code's annotations, or `None` when they agree.
fn expectation_mismatch(code: &str, errs: &[ExpectedError]) -> Option<String> {
    let exp = Expectation::parse(code);
    let expected_errs: AHashSet<&ExpectedError> = exp.errors.iter().collect();
    let actual_errs: AHashSet<&ExpectedError> = errs.iter().collect();

    // Take both set differences, {actual} - {expected} and {expected} - {actual}
    let not_asserted: Vec<_> = actual_errs.difference(&expected_errs).collect();
    let not_raised: Vec<_> = expected_errs.difference(&actual_errs).collect();
    (!not_asserted.is_empty() || !not_raised.is_empty())
        .then(|| format!("Not asserted: {not_asserted:?}\nNot raised: {not_raised:?}"))
}

fn get_safety_errors(sft: &ModuleSafety, mi: &Module) -> Vec<ExpectedError> {
    let err = sft.errors.iter().map(|e| e.to_expected(mi));
    let excl = sft
        .force_imports_eager_overrides
        .iter()
        .map(|e| e.to_expected(mi));
    err.chain(excl).collect()
}

fn get_effects(effs: &ModuleEffects, mi: &Module) -> Vec<ExpectedError> {
    effs.effects
        .values()
        .flatten()
        .map(|e| e.to_expected(mi))
        .collect()
}

pub fn check(code: &str) {
    check_output(&[("test", code)], Check::Errors, None);
}

pub fn check_all(modules: Vec<(&str, &str)>) {
    check_output(&modules, Check::Errors, None);
}

/// [`check_all`], with `stub_names` analyzed as `.pyi` stubs. Expectations are
/// only read from the other modules: a stub declares effects rather than
/// executing them, so annotating errors in one is meaningless.
pub fn check_all_with_stubs(modules: Vec<(&str, &str)>, stub_names: &[&str]) {
    let sources = TestSources::new_with_stubs(&modules, stub_names);
    let safety_map = snippet_safety(&sources, &AnalysisConfig::default());
    for (name, _) in modules.iter().filter(|(n, _)| !stub_names.contains(n)) {
        let module_name = ModuleName::from_str(name);
        let code = sources
            .get_code(&module_name)
            .expect("missing test snippet");
        let module_info = Module::make(name, code);
        let safety_ref = safety_map.get(&module_name).unwrap();
        let module_safety = safety_ref.as_safety().expect("Failed to get module safety");
        assert_expectations(code, &get_safety_errors(module_safety, &module_info));
    }
}

pub fn check_errors_and_implicit_imports(
    modules: Vec<(&str, &str)>,
    implicit_imports: Vec<(&str, Vec<&str>)>,
) {
    check_output(&modules, Check::Errors, Some(implicit_imports));
}

pub fn check_effects(code: &str) {
    check_output(&[("test", code)], Check::Effects, None);
}

/// [`check_effects`], reporting the mismatch instead of panicking.
pub fn effects_mismatch(code: &str) -> Option<String> {
    output_mismatch(
        &[("test", code)],
        Check::Effects,
        None,
        AnalysisConfig::default(),
    )
}

pub fn check_effects_as_main(code: &str) {
    let config = AnalysisConfig {
        main_module: Some(ModuleName::from_str("test")),
        ..AnalysisConfig::default()
    };
    check_output_with_config(&[("test", code)], Check::Effects, None, config);
}

pub fn check_effects_not_main(code: &str) {
    let config = AnalysisConfig {
        main_module: Some(ModuleName::from_str("__other__")),
        ..AnalysisConfig::default()
    };
    check_output_with_config(&[("test", code)], Check::Effects, None, config);
}

pub fn check_effects_no_main(code: &str) {
    let config = AnalysisConfig {
        main_module: Some(ModuleName::from_str("")),
        ..AnalysisConfig::default()
    };
    check_output_with_config(&[("test", code)], Check::Effects, None, config);
}

pub fn check_all_effects(modules: Vec<(&str, &str)>) {
    check_output(&modules, Check::Effects, None);
}

pub fn check_implicit_imports(
    module_name: &ModuleName,
    expected_implicit_imports_str_map: Vec<(&str, Vec<&str>)>,
    actual_implicit_imports: AHashSet<ModuleName>,
) {
    let expected_implicit_imports_map: AHashMap<ModuleName, AHashSet<ModuleName>> =
        expected_implicit_imports_str_map
            .into_iter()
            .map(|(k, v)| {
                (
                    ModuleName::from_str(k),
                    module_names(v).into_iter().collect(),
                )
            })
            .collect();
    assert_eq!(
        actual_implicit_imports,
        expected_implicit_imports_map
            .get(module_name)
            .unwrap_or(&AHashSet::new())
            .clone()
    );
}

pub fn check_imports(
    module_effects: ModuleEffects,
    pending_imports: Vec<(&str, Vec<&str>)>,
    called_imports: Vec<(&str, Vec<&str>)>,
) {
    let mut expected_pending_imports: Vec<(ModuleName, Vec<ModuleName>)> = module_effects
        .pending_imports
        .iter()
        .map(|(k, v)| {
            let mut imports = v.iter().cloned().collect::<Vec<_>>();
            imports.sort();
            (k.clone(), imports)
        })
        .collect();
    expected_pending_imports.sort_by_key(|a| a.0);

    let mut expected_called_imports: Vec<(ModuleName, Vec<ModuleName>)> = module_effects
        .called_imports
        .iter()
        .map(|(k, v)| {
            let mut imports = v.iter().cloned().collect::<Vec<_>>();
            imports.sort();
            (k.clone(), imports)
        })
        .collect();
    expected_called_imports.sort_by_key(|a| a.0);

    let called_imports_as_module_names: Vec<(ModuleName, Vec<ModuleName>)> = called_imports
        .iter()
        .map(|(k, v)| {
            (
                ModuleName::from_str(k),
                v.iter().map(|s| ModuleName::from_str(s)).collect(),
            )
        })
        .collect();

    let pending_imports_as_module_names: Vec<(ModuleName, Vec<ModuleName>)> = pending_imports
        .iter()
        .map(|(k, v)| {
            (
                ModuleName::from_str(k),
                v.iter().map(|s| ModuleName::from_str(s)).collect(),
            )
        })
        .collect();

    assert_eq!(pending_imports_as_module_names, expected_pending_imports);
    assert_eq!(called_imports_as_module_names, expected_called_imports);
}

/// Run analysis on a parsed module.
pub fn run_module_analysis(code: &str, parsed_module: &ParsedModule) -> ModuleEffects {
    let exports = Exports::empty();
    let config = AnalysisConfig::default();
    let sources = TestSources::new(&[(parsed_module.name.as_str(), code)]);
    let import_graph = ImportGraph::make(&sources, &config);
    let stubs = sources.stubs();
    analyze(parsed_module, &exports, &import_graph, stubs, &config).module_effects
}

pub fn module_names(names: Vec<&str>) -> Vec<ModuleName> {
    names.iter().map(|s| ModuleName::from_str(s)).collect()
}

// Compares a collection of items that implement .as_str() with a vector of expected strings.
// Uses the name str_keys() to indicate that the strings are expected to be unique.
pub fn assert_str_keys<'a, I, T>(actual: I, expected: Vec<&str>)
where
    I: IntoIterator<Item = &'a T>,
    T: AsStr + 'a,
{
    let a: HashSet<&str> = actual.into_iter().map(|k| k.as_str()).collect();
    let e: HashSet<&str> = expected.into_iter().collect();
    let extra: Vec<_> = a.difference(&e).collect();
    let missing: Vec<_> = e.difference(&a).collect();
    assert!(
        extra.is_empty() && missing.is_empty(),
        "Extra: {:?}\nMissing: {:?}",
        extra,
        missing
    );
}

/// Run the analysis pipeline on a set of modules and return the per-module analysis results.
/// Input is a vector of (module_name, code) pairs.
pub fn analyze_tree(modules: &Vec<(&str, &str)>) -> AnalysisMap {
    let sources = TestSources::new(modules);
    let config = AnalysisConfig::default();
    let (import_graph, exports, in_scope) = ImportGraph::make_with_exports(&sources, &config);
    project::analyze_all(&sources, &exports, &import_graph, &config, &in_scope).0
}

/// Build the import graph for a set of modules.
pub fn build_import_graph(modules: &Vec<(&str, &str)>) -> ImportGraph {
    let sources = TestSources::new(modules);
    ImportGraph::make(&sources, &AnalysisConfig::default())
}

/// Sorted output keeps assertions on the generated JSON stable.
pub fn test_options() -> Options {
    Options {
        sorted_output: true,
        ..Options::default()
    }
}

/// [`test_options`] plus verbose output, which is what makes
/// [`LifeGuardAnalysis`] report `import_cycles`.
pub fn verbose_test_options() -> Options {
    static NEXT_PATH: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    Options {
        verbose_output_path: Some(
            std::env::temp_dir().join(format!("lifeguard_test_{}_{id}", std::process::id())),
        ),
        ..test_options()
    }
}

/// Run the whole-program pipeline over `sources`, returning the analysis output
/// alongside the import graph and exports it was computed from. Use this
/// directly when the test needs to build its own [`TestSources`], for example
/// to inject parse errors.
pub fn run_analysis_on(sources: &TestSources) -> (AnalysisOutput, ImportGraph, Exports) {
    run_analysis_configured(sources, &AnalysisConfig::default())
}

/// [`run_analysis_on`] with the analysis configured from `options`, the way
/// `runner::analyze_whole_program` configures the real whole-program run.
///
/// The parity harness needs this: the incremental side applies `main_module` at
/// reduce time, so a whole-program side pinned to `AnalysisConfig::default()`
/// answers a different question -- it analyzes a `__main__` guard the other
/// path has already filtered out -- and no fixture can exercise the guard
/// through both paths.
fn run_analysis_with_options(
    sources: &TestSources,
    options: &Options,
) -> (AnalysisOutput, ImportGraph, Exports) {
    let config = AnalysisConfig::with_python_version(options.python_version, options.main_module);
    run_analysis_configured(sources, &config)
}

fn run_analysis_configured(
    sources: &TestSources,
    config: &AnalysisConfig,
) -> (AnalysisOutput, ImportGraph, Exports) {
    let (import_graph, exports, in_scope) = ImportGraph::make_with_exports(sources, config);
    let output = project::run_analysis(
        sources,
        &exports,
        &import_graph,
        config,
        project::ExecutionMode::WholeProgram,
        &in_scope,
    );
    (output, import_graph, exports)
}

/// Run the whole pipeline and build the final analysis, the way `main` does.
pub fn run_lifeguard_analysis(modules: &Vec<(&str, &str)>) -> LifeGuardAnalysis {
    run_lifeguard_analysis_with(modules, &test_options())
}

pub fn run_lifeguard_analysis_with(
    modules: &Vec<(&str, &str)>,
    options: &Options,
) -> LifeGuardAnalysis {
    run_lifeguard_analysis_on(&TestSources::new(modules), options)
}

pub fn run_lifeguard_analysis_on(sources: &TestSources, options: &Options) -> LifeGuardAnalysis {
    let (output, import_graph, exports) = run_analysis_on(sources);
    surface_parse_errors(&output);
    LifeGuardAnalysis::from_whole_program(
        output.safety_map,
        import_graph,
        &exports,
        &output.side_effect_imports,
        options,
    )
}

pub fn assert_passing(result: &LifeGuardAnalysis, expected: Vec<&str>) {
    assert_str_keys(&result.summary.passing_modules, expected);
}

pub fn assert_failing(result: &LifeGuardAnalysis, expected: Vec<&str>) {
    assert_str_keys(&result.summary.failing_modules, expected);
}

/// Whether `module` is lazy-eligible but must load `dep` eagerly.
pub fn has_lazy_eligible_dep(result: &LifeGuardAnalysis, module: &str, dep: &str) -> bool {
    result
        .output
        .lazy_eligible
        .get(&ModuleName::from_str(module))
        .is_some_and(|deps| deps.contains(&ModuleName::from_str(dep)))
}

pub fn check_buck_availability() -> bool {
    if Command::new("buck2").output().is_err() {
        eprintln!("buck2 not available");
        return false;
    }
    // Also check we're inside a Buck project. buck2 may be on PATH
    // even when running from the OSS checkout.
    let root = Command::new("buck2").args(["root"]).output();
    match root {
        Ok(o) if o.status.success() => true,
        _ => {
            eprintln!("not in a Buck project, skipping");
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Cross-path parity
// ---------------------------------------------------------------------------

/// How the incremental side of a parity check splits its input.
///
/// Sharding is what distinguishes the two paths in practice: with one shard the
/// map phase still sees every module, so cross-library resolution is never
/// exercised. Splitting the same modules across shards forces the analysis to
/// travel through cached facts, missing-import obligations, and the merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shards(NonZeroUsize);

impl Shards {
    /// Zero shards is not a partition, and `of` would divide by it. Rejected at
    /// construction so the count cannot be zero anywhere downstream; the panic
    /// names the problem rather than surfacing as an arithmetic fault.
    pub fn new(count: usize) -> Self {
        Self(NonZeroUsize::new(count).expect("a parity check needs at least one shard"))
    }

    fn count(self) -> usize {
        self.0.get()
    }

    /// Assign a module to a shard by position. Deterministic, and it interleaves
    /// neighbouring modules into different shards to simulate library boundaries.
    fn of(self, index: usize) -> usize {
        index % self.count()
    }
}

/// Partition `modules` into `shards` groups, preserving relative order within
/// each group. Empty groups are dropped: a library with no sources is a
/// different code path (`LibraryCache::empty`) and not what these tests target.
pub fn partition_modules<'a>(
    modules: &[(&'a str, &'a str)],
    shards: Shards,
) -> Vec<Vec<(&'a str, &'a str)>> {
    let mut groups = vec![Vec::new(); shards.count()];
    for (index, module) in modules.iter().enumerate() {
        groups[shards.of(index)].push(*module);
    }
    groups.retain(|group| !group.is_empty());
    groups
}

/// A fixed-seed pseudo-random source. Property tests have to reproduce exactly
/// from a failure message, so they cannot draw randomness from the environment.
pub struct TestRng(u64);

impl TestRng {
    pub fn new(seed: u64) -> Self {
        // xorshift64 is absorbing at zero, so never seed it there.
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut state = self.0;
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        self.0 = state;
        state
    }

    /// A value in `0..bound`. Panics on an empty range, which is a test bug.
    pub fn below(&mut self, bound: usize) -> usize {
        assert!(bound > 0, "TestRng::below needs a non-empty range");
        (self.next_u64() % bound as u64) as usize
    }
}

/// Randomly assign each module to one of `shards` groups, dropping empties.
/// Unlike [`partition_modules`], group sizes are uneven, which is closer to how
/// real libraries divide a program.
pub fn random_partition<'a>(
    modules: &[(&'a str, &'a str)],
    shards: usize,
    rng: &mut TestRng,
) -> Vec<Vec<(&'a str, &'a str)>> {
    let mut groups = vec![Vec::new(); shards];
    for module in modules {
        let index = rng.below(shards);
        groups[index].push(*module);
    }
    groups.retain(|group| !group.is_empty());
    groups
}

/// How a parity run hands its per-shard caches to the reduce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheDelivery {
    /// Straight from memory.
    InMemory,
    /// Written and read back first, the way Buck delivers them. This is what
    /// makes a parity run also a round-trip test of the wire format.
    Serialized,
}

/// Build one library cache, the way the map phase (`analyze-library`) does.
pub fn build_library_cache(sources: &TestSources) -> LibraryCache {
    let config = AnalysisConfig::default();
    let (import_graph, exports, in_scope) = ImportGraph::make_with_exports(sources, &config);
    let output = project::run_analysis(
        sources,
        &exports,
        &import_graph,
        &config,
        project::ExecutionMode::Incremental,
        &in_scope,
    );
    surface_parse_errors(&output);

    let mut cache = LibraryCache::build(
        &output.safety_map,
        &import_graph,
        &exports,
        &output.side_effect_imports,
    );
    cache.set_class_facts(
        output.class_bases,
        output.class_metaclasses,
        output.class_properties,
    );
    cache.set_constructor_callees(output.constructor_callees);
    cache.set_main_guard_reads(output.main_guard_reads);
    cache
}

/// Per-module errors, keyed by module and rendered as `<kind> <metadata>`.
/// Regular errors and eager-loading overrides are kept apart because they drive
/// different parts of the output.
type ModuleErrors = Vec<(String, Vec<String>, Vec<String>)>;

fn sorted_strings(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values
}

fn module_name_strings<'a>(names: impl IntoIterator<Item = &'a ModuleName>) -> Vec<String> {
    names
        .into_iter()
        .map(|name| name.as_str().to_owned())
        .collect()
}

fn sorted_module_name_strings<'a>(names: impl IntoIterator<Item = &'a ModuleName>) -> Vec<String> {
    sorted_strings(module_name_strings(names))
}

fn surface_parse_errors(output: &AnalysisOutput) {
    for entry in output.parse_errors.iter() {
        output.safety_map.insert(
            *entry.key(),
            SafetyResult::AnalysisError(anyhow::anyhow!("Parse error: {}", entry.value())),
        );
    }
}

trait ErrorLists {
    type Error;

    fn errors(&self) -> &[Self::Error];
    fn overrides(&self) -> &[Self::Error];
}

impl ErrorLists for ModuleSafety {
    type Error = SafetyError;

    fn errors(&self) -> &[SafetyError] {
        &self.errors
    }

    fn overrides(&self) -> &[SafetyError] {
        &self.force_imports_eager_overrides
    }
}

impl ErrorLists for CachedModuleSafety {
    type Error = SafetyError;

    fn errors(&self) -> &[SafetyError] {
        &self.errors
    }

    fn overrides(&self) -> &[SafetyError] {
        &self.force_imports_eager_overrides
    }
}

fn module_errors_entry<S: ErrorLists>(
    name: &ModuleName,
    safety: &S,
    render: impl Fn(&S::Error) -> String,
) -> Option<(String, Vec<String>, Vec<String>)> {
    let errors = sorted_strings(safety.errors().iter().map(&render).collect());
    let overrides = sorted_strings(safety.overrides().iter().map(render).collect());
    (!errors.is_empty() || !overrides.is_empty())
        .then(|| (name.as_str().to_owned(), errors, overrides))
}

/// Render an error for comparison: the fields a cache carries, and only those.
///
/// The source range is absent because it does not survive a cache, so comparing
/// it would make a serialized run differ from an in-memory one on a field
/// neither path can act on.
///
/// `parameterized_decorator` in particular routes reduce-time verification
/// through `is_decorator_call_verified_safe`, which additionally requires the
/// factory's immediate nested functions to be safe -- so a path that lost the
/// flag would verify differently while rendering the same.
fn render_error(error: &SafetyError) -> String {
    let parameterized = if error.parameterized_decorator {
        " parameterized"
    } else {
        ""
    };
    format!(
        "{:?} {}{}",
        error.kind,
        error.metadata.as_str(),
        parameterized
    )
}

/// Per-module errors from the whole-program safety map.
fn whole_program_module_errors(safety_map: &SafetyMap) -> ModuleErrors {
    let mut errors: ModuleErrors = safety_map
        .iter()
        .filter_map(|entry| {
            let safety = entry.value().as_safety()?;
            let render = render_error;
            module_errors_entry(entry.key(), safety, render)
        })
        .collect();
    errors.sort();
    errors
}

/// Per-module errors from a resolved cache, rendered to match
/// [`whole_program_module_errors`].
fn cached_module_errors(cache: &LibraryCache) -> ModuleErrors {
    let mut errors: ModuleErrors = cache
        .modules
        .iter()
        .filter_map(|module| {
            let CachedSafety::Ok(safety) = &module.safety else {
                return None;
            };
            let render = render_error;
            module_errors_entry(&module.name, safety, render)
        })
        .collect();
    errors.sort();
    errors
}

/// One path's result: the analysis plus the per-module errors behind it.
///
/// `LifeGuardAnalysis` aggregates errors program-wide, so it cannot show which
/// module raised which. Two paths can therefore produce identical aggregate
/// counts while attributing errors to different modules.
pub struct PathRun {
    analysis: LifeGuardAnalysis,
    module_errors: ModuleErrors,
}

impl PathRun {
    pub fn analysis(&self) -> &LifeGuardAnalysis {
        &self.analysis
    }
}

/// What a parity fixture analyzes: the modules, and which of them are stubs.
///
/// Most fixtures are just a module list, so `&Vec<(&str, &str)>` converts into
/// one. Optionally calling `with_stubs` names modules to parse as `.pyi`
///
/// Stubs shard like any other module: naming one puts its facts in exactly one
/// library, which is what makes "the stub is in another shard" testable.
#[derive(Clone, Copy)]
pub struct ParityFixture<'a> {
    modules: &'a [(&'a str, &'a str)],
    stubs: &'a [&'a str],
}

impl<'a> ParityFixture<'a> {
    pub fn new(modules: &'a [(&'a str, &'a str)]) -> Self {
        Self {
            modules,
            stubs: &[],
        }
    }

    /// Parse these fixture modules as `.pyi` rather than `.py`.
    ///
    /// Panics on a name matching no fixture module: the fixture would otherwise
    /// run with the stub silently absent, and the test would pass without
    /// exercising what it names.
    pub fn with_stubs(mut self, stubs: &'a [&'a str]) -> Self {
        for stub in stubs {
            assert!(
                self.modules.iter().any(|(name, _)| name == stub),
                "stub `{stub}` names no module in the fixture"
            );
        }
        self.stubs = stubs;
        self
    }

    /// Sources for the whole fixture, as the whole-program path sees it.
    pub fn sources(&self) -> TestSources {
        TestSources::new_with_stubs(self.modules, self.stubs)
    }

    /// Sources for one shard. Stub names are intersected with the shard's own
    /// modules, so a shard never claims a stub it does not hold.
    fn shard_sources(&self, group: &[(&str, &str)]) -> TestSources {
        let stubs: Vec<&str> = self
            .stubs
            .iter()
            .filter(|stub| group.iter().any(|(name, _)| name == *stub))
            .copied()
            .collect();
        let mut sources = TestSources::new_with_stubs(group, &stubs);
        sources.add_packages_of(
            self.modules
                .iter()
                .map(|(name, _)| ModuleName::from_str(name)),
        );
        sources
    }

    fn shards(&self, shards: Shards) -> Vec<TestSources> {
        partition_modules(self.modules, shards)
            .iter()
            .map(|group| self.shard_sources(group))
            .collect()
    }
}

impl<'a> From<&'a Vec<(&'a str, &'a str)>> for ParityFixture<'a> {
    fn from(modules: &'a Vec<(&'a str, &'a str)>) -> Self {
        Self::new(modules)
    }
}

impl<'a> From<&'a [(&'a str, &'a str)]> for ParityFixture<'a> {
    fn from(modules: &'a [(&'a str, &'a str)]) -> Self {
        Self::new(modules)
    }
}

impl<'a, const N: usize> From<&'a [(&'a str, &'a str); N]> for ParityFixture<'a> {
    fn from(modules: &'a [(&'a str, &'a str); N]) -> Self {
        Self::new(modules)
    }
}

/// Run `fixture` through the whole-program path.
pub fn run_whole_program_path<'a>(
    fixture: impl Into<ParityFixture<'a>>,
    options: &Options,
) -> PathRun {
    let sources = fixture.into().sources();
    let (output, import_graph, exports) = run_analysis_with_options(&sources, options);
    surface_parse_errors(&output);

    // Read the errors before `from_whole_program` consumes the safety map.
    let module_errors = whole_program_module_errors(&output.safety_map);
    let analysis = LifeGuardAnalysis::from_whole_program(
        output.safety_map,
        import_graph,
        &exports,
        &output.side_effect_imports,
        options,
    );
    PathRun {
        analysis,
        module_errors,
    }
}

/// Run a fixture through the incremental path: map each shard to a cache, then
/// merge and reduce them exactly as `analyze-binary` does.
pub fn run_incremental_analysis<'a>(
    fixture: impl Into<ParityFixture<'a>>,
    shards: Shards,
    options: &Options,
) -> PathRun {
    let sources = fixture.into().shards(shards);
    run_incremental_on_sources(&sources, CacheDelivery::InMemory, options)
}

/// The same over explicit shard groups, for fixtures that choose their own
/// partition rather than sharding by position.
pub fn run_incremental_analysis_on_groups(
    groups: &[Vec<(&str, &str)>],
    delivery: CacheDelivery,
    options: &Options,
) -> PathRun {
    let modules = groups.concat();
    let fixture = ParityFixture::new(&modules);
    let sources: Vec<TestSources> = groups
        .iter()
        .map(|group| fixture.shard_sources(group))
        .collect();
    run_incremental_on_sources(&sources, delivery, options)
}

/// One map per library, then the reduce. `delivery` decides whether the caches
/// reach it in memory or through a file, which is what makes the wire encoding
/// part of the test rather than an assumption.
fn run_incremental_on_sources(
    sources: &[TestSources],
    delivery: CacheDelivery,
    options: &Options,
) -> PathRun {
    let cache_dir = (delivery == CacheDelivery::Serialized)
        .then(|| TempDir::new().expect("create temp dir for caches"));
    let caches: Vec<LibraryCache> = sources
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let cache = build_library_cache(source);
            if let Some(cache_dir) = &cache_dir {
                let path = cache_dir.path().join(format!("shard-{index}.bin"));
                cache
                    .write_to_file(&path)
                    .expect("cache write should succeed");
                LibraryCache::read_from_file(&path).expect("cache read should succeed")
            } else {
                cache
            }
        })
        .collect();
    reduce_caches(caches, options)
}

fn reduce_caches(caches: Vec<LibraryCache>, options: &Options) -> PathRun {
    let resolved = ReduceWorkspace::merge(caches, options.python_version)
        .expect("a parity fixture should produce at least one cache")
        .resolve(options.main_module);
    PathRun {
        analysis: LifeGuardAnalysis::from_resolved_cache(&resolved, options),
        module_errors: cached_module_errors(resolved.resolved_cache()),
    }
}

/// Each library's cache, mapped once and written out the way Buck delivers it, so the
/// same fixture can be reduced in many orders without re-running the map.
pub struct MappedLibraries {
    // Kept alive until every reduce has read the caches back.
    _dir: TempDir,
    paths: Vec<PathBuf>,
}

/// Map each of `groups` once, as `run_incremental_analysis_on_groups` does.
pub fn map_libraries(groups: &[Vec<(&str, &str)>]) -> MappedLibraries {
    let modules = groups.concat();
    let fixture = ParityFixture::new(&modules);
    let dir = TempDir::new().expect("create temp dir for caches");
    let paths = groups
        .iter()
        .enumerate()
        .map(|(index, group)| {
            let path = dir.path().join(format!("shard-{index}.bin"));
            build_library_cache(&fixture.shard_sources(group))
                .write_to_file(&path)
                .expect("cache write should succeed");
            path
        })
        .collect();
    MappedLibraries { _dir: dir, paths }
}

impl MappedLibraries {
    /// Reduce the caches in `order`, given as indices into the mapped groups.
    pub fn reduce(&self, order: &[usize], options: &Options) -> PathRun {
        let caches = order
            .iter()
            .map(|&i| {
                LibraryCache::read_from_file(&self.paths[i]).expect("cache read should succeed")
            })
            .collect();
        reduce_caches(caches, options)
    }
}

/// The parts of an analysis the two paths are required to agree on.
///
/// Everything an analysis can express, including per-module error attribution:
/// aggregate counts alone would let an error move between two already-failing
/// modules unnoticed.
#[derive(Debug, PartialEq, Eq)]
struct ParityFacts {
    passing: Vec<String>,
    failing: Vec<String>,
    load_imports_eagerly: Vec<String>,
    lazy_eligible: Vec<(String, Vec<String>)>,
    lazy_ineligible: Vec<String>,
    errors: Vec<(String, usize)>,
    module_errors: ModuleErrors,
    implicit_imports: Vec<(String, Vec<String>)>,
    import_cycles: Vec<Vec<String>>,
    report: Vec<String>,
}

impl ParityFacts {
    fn of(run: &PathRun) -> Self {
        let analysis = &run.analysis;

        let mut lazy_eligible: Vec<(String, Vec<String>)> = analysis
            .output
            .lazy_eligible
            .iter()
            .map(|entry| {
                (
                    entry.key().as_str().to_owned(),
                    sorted_module_name_strings(entry.value()),
                )
            })
            .collect();
        lazy_eligible.sort();

        let mut errors: Vec<(String, usize)> = analysis
            .summary
            .aggregated_errors
            .iter()
            .map(|((kind, metadata), count)| (format!("{:?} {}", kind, metadata.as_str()), *count))
            .collect();
        errors.sort();

        // Populated only in verbose mode, which is why the harness runs verbose.
        // Unwrapped rather than flattened: `None` and `Some(empty)` would compare
        // equal, so a path that stopped populating these would read as agreement.
        let mut implicit_imports: Vec<(String, Vec<String>)> = analysis
            .output
            .implicit_imports
            .as_ref()
            .expect("the parity harness runs verbose, which populates implicit_imports")
            .iter()
            .map(|(module, imports)| {
                (
                    module.as_str().to_owned(),
                    sorted_module_name_strings(imports),
                )
            })
            .collect();
        implicit_imports.sort();

        let mut import_cycles: Vec<Vec<String>> = analysis
            .output
            .import_cycles
            .as_ref()
            .expect("the parity harness runs verbose, which populates import_cycles")
            .iter()
            .map(sorted_module_name_strings)
            .collect();
        import_cycles.sort();

        Self {
            passing: sorted_module_name_strings(&analysis.summary.passing_modules),
            failing: sorted_module_name_strings(&analysis.summary.failing_modules),
            load_imports_eagerly: sorted_module_name_strings(&analysis.output.load_imports_eagerly),
            lazy_eligible,
            lazy_ineligible: sorted_module_name_strings(&analysis.output.lazy_ineligible),
            errors,
            module_errors: run.module_errors.clone(),
            implicit_imports,
            import_cycles,
            // Compared as a sorted line multiset (the report renders `aggregated_errors` in
            // hash-map order)
            report: sorted_strings(analysis.get_report().lines().map(str::to_owned).collect()),
        }
    }
}

/// Report the first field on which two analyses disagree, or `None` if they
/// agree. Returning one field keeps the failure readable; a whole-struct
/// `assert_eq!` on a large fixture prints two walls of text.
fn first_parity_difference(
    labels: (&str, &str),
    left: &ParityFacts,
    right: &ParityFacts,
) -> Option<String> {
    let diff = |field: &str, left: &dyn std::fmt::Debug, right: &dyn std::fmt::Debug| {
        format!(
            "{field}:\n  {}: {left:?}\n  {}: {right:?}",
            labels.0, labels.1
        )
    };

    if left.passing != right.passing {
        return Some(diff("passing modules", &left.passing, &right.passing));
    }
    if left.failing != right.failing {
        return Some(diff("failing modules", &left.failing, &right.failing));
    }
    if left.load_imports_eagerly != right.load_imports_eagerly {
        return Some(diff(
            "load_imports_eagerly",
            &left.load_imports_eagerly,
            &right.load_imports_eagerly,
        ));
    }
    if left.lazy_eligible != right.lazy_eligible {
        return Some(diff(
            "lazy_eligible",
            &left.lazy_eligible,
            &right.lazy_eligible,
        ));
    }
    if left.errors != right.errors {
        return Some(diff("aggregated errors", &left.errors, &right.errors));
    }
    if left.module_errors != right.module_errors {
        return Some(diff(
            "per-module errors",
            &left.module_errors,
            &right.module_errors,
        ));
    }
    if left.implicit_imports != right.implicit_imports {
        return Some(diff(
            "implicit imports",
            &left.implicit_imports,
            &right.implicit_imports,
        ));
    }
    if left.import_cycles != right.import_cycles {
        return Some(diff(
            "import cycles",
            &left.import_cycles,
            &right.import_cycles,
        ));
    }
    if left.report != right.report {
        return Some(diff("report", &left.report, &right.report));
    }
    None
}

/// Assert two runs agree, reporting the first field that differs. `context`
/// names the run, so a property test can say which partition failed.
pub fn assert_analyses_agree(context: &str, expected: &PathRun, actual: &PathRun) {
    let expected_facts = ParityFacts::of(expected);
    let actual_facts = ParityFacts::of(actual);
    if let Some(difference) =
        first_parity_difference(("expected", "actual"), &expected_facts, &actual_facts)
    {
        panic!("paths disagree ({context}) -- {difference}");
    }
}

/// The shard counts on which the two paths disagree, with the first differing
/// field for each. Empty when they agree everywhere.
///
/// Known-gap tests assert on this rather than on a panic, so that a *different*
/// divergence -- another shard count, module, field, or direction -- fails
/// instead of silently satisfying the same expectation.
pub fn path_differences<'a>(
    fixture: impl Into<ParityFixture<'a>>,
    shard_counts: &[usize],
) -> Vec<(usize, String)> {
    // Verbose output is what carries implicit imports and import cycles; it does
    // not write a file, since the harness builds the analysis directly.
    path_differences_with_options(fixture, shard_counts, &verbose_test_options())
}

/// [`path_differences`] for a fixture whose verdicts depend on an option the
/// default does not set, such as `main_module`. Pass verbose options, or the
/// comparison silently drops implicit imports and import cycles.
fn path_differences_with_options<'a>(
    fixture: impl Into<ParityFixture<'a>>,
    shard_counts: &[usize],
    options: &Options,
) -> Vec<(usize, String)> {
    let fixture = fixture.into();
    let whole_program = ParityFacts::of(&run_whole_program_path(fixture, options));

    shard_counts
        .iter()
        .filter_map(|&count| {
            let incremental = ParityFacts::of(&run_incremental_analysis(
                fixture,
                Shards::new(count),
                options,
            ));
            first_parity_difference(
                ("whole-program", "incremental  "),
                &whole_program,
                &incremental,
            )
            .map(|difference| (count, difference))
        })
        .collect()
}

/// Assert that the whole-program and incremental paths agree on `fixture`,
/// checking every shard count in `shard_counts`.
pub fn assert_paths_agree<'a>(fixture: impl Into<ParityFixture<'a>>, shard_counts: &[usize]) {
    if let Some((count, difference)) = path_differences(fixture, shard_counts).into_iter().next() {
        panic!("paths disagree with {count} shard(s) -- {difference}");
    }
}

/// [`assert_paths_agree`] over one, two and three shards: enough to cover the
/// single-library case and to split related modules apart in two different ways.
pub fn assert_paths_agree_sharded<'a>(fixture: impl Into<ParityFixture<'a>>) {
    assert_paths_agree(fixture, &[1, 2, 3]);
}

/// [`assert_paths_agree_sharded`] with caller-supplied options.
pub fn assert_paths_agree_sharded_with_options<'a>(
    fixture: impl Into<ParityFixture<'a>>,
    options: &Options,
) {
    if let Some((count, difference)) = path_differences_with_options(fixture, &[1, 2, 3], options)
        .into_iter()
        .next()
    {
        panic!("paths disagree with {count} shard(s) -- {difference}");
    }
}

/// Create a new temp directory and write each `(rel_path, contents)` pair
/// into it, creating intermediate directories as needed. The returned
/// [`TempDir`] owns the path and deletes it on drop.
pub fn populate_temp_dir(files: &[(&str, &str)]) -> TempDir {
    let tmp = TempDir::new().expect("create temp dir");
    for (rel, contents) in files {
        let path = tmp.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&path, contents).expect("write file");
    }
    tmp
}

/// Write a flat source DB named `name` in `dir`, mapping each of `files` (relative to
/// `dir`) to its path, and return the DB's path.
pub fn write_source_db(dir: &Path, name: &str, files: &[&str]) -> PathBuf {
    let entries: Vec<(&str, &str)> = files.iter().map(|file| (*file, *file)).collect();
    write_source_db_entries(dir, name, &entries)
}

/// Like [`write_source_db`], but each entry maps a module path to a different file under
/// `dir`.
pub fn write_source_db_entries(dir: &Path, name: &str, entries: &[(&str, &str)]) -> PathBuf {
    let entries: serde_json::Map<String, serde_json::Value> = entries
        .iter()
        .map(|(key, file)| ((*key).to_owned(), path_str(&dir.join(file)).into()))
        .collect();
    let db = dir.join(name);
    fs::write(&db, serde_json::Value::Object(entries).to_string()).expect("write source db");
    db
}

/// Run the `analyze-library` command on `db`, writing its cache to `cache`.
pub fn run_analyze_library_cli(db: &Path, cache: &Path) {
    let args =
        AnalyzeLibraryArgs::try_parse_from(["analyze-library", path_str(db), path_str(cache)])
            .expect("analyze-library arguments");
    analyze_library::run(args).expect("analyze-library");
}

/// Run the `analyze-binary` command over `caches` (through a manifest written in
/// `dir`) with sorted output plus `extra_args`, and return its output JSON.
pub fn run_analyze_binary_cli(
    dir: &Path,
    caches: &[&Path],
    extra_args: &[&str],
) -> serde_json::Value {
    analyze_binary::run(analyze_binary_cli_args(dir, caches, extra_args)).expect("analyze-binary");
    let output = fs::read_to_string(dir.join("output.json")).expect("read output");
    serde_json::from_str(&output).expect("output JSON")
}

/// The arguments [`run_analyze_binary_cli`] runs with, for a test that expects the
/// command to fail.
pub fn analyze_binary_cli_args(
    dir: &Path,
    caches: &[&Path],
    extra_args: &[&str],
) -> AnalyzeBinaryArgs {
    let manifest = dir.join("manifest.txt");
    let lines: Vec<&str> = caches.iter().map(|cache| path_str(cache)).collect();
    fs::write(&manifest, lines.join("\n")).expect("write cache manifest");
    let output = dir.join("output.json");
    let args = [
        "analyze-binary",
        path_str(&output),
        "--cache-manifest",
        path_str(&manifest),
        "--sorted-output",
    ]
    .into_iter()
    .chain(extra_args.iter().copied());
    AnalyzeBinaryArgs::try_parse_from(args).expect("analyze-binary arguments")
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("UTF-8 path")
}

/// Wrap an already merged cache and the graph-only stubs injected into it,
/// skipping the stub injection `ReduceWorkspace::single` and `merge` perform.
///
/// Test support only. Production reduces have to go through a path that
/// establishes the stub-set invariant; this exists so a test can hand the reduce
/// a cache it assembled itself, or replay one it just took apart.
pub fn reduce_workspace_from_merged(
    cache: LibraryCache,
    graph_only_stubs: AHashSet<ModuleName>,
    merged: MergedClassFacts,
) -> ReduceWorkspace {
    ReduceWorkspace::from_merged(cache, graph_only_stubs, merged)
}

/// Merged facts as the reduce's resolver sees them, for the exhaustive specs in `tests/specs`,
/// which build every small combination directly rather than through Python fixtures.
#[derive(Default)]
pub struct SpecFacts {
    pub modules: AHashSet<ModuleName>,
    pub by_module: AHashMap<ModuleName, AHashMap<String, FunctionSafetyInfo>>,
    pub hierarchy: ClassHierarchy,
    /// `(module, attr)` re-exports -> the `(module, attr)` each imports.
    pub reexports: Vec<((ModuleName, String), (ModuleName, String))>,
    /// Each library's record, folded as the reduce folds them.
    pub constructor_callees: Vec<(ModuleName, ConstructorCallees)>,
}

impl SpecFacts {
    fn with_resolver<T>(&self, f: impl FnOnce(&SafetyResolver<'_>) -> T) -> T {
        // Destructured in full, so a new fact the resolver could read stops this compiling
        // until the specs' grids decide how to cover it.
        let ClassHierarchy {
            bases: _,
            variants: _,
            partial_members: _,
            partial_metaclasses: _,
        } = &self.hierarchy;
        let targets: ReExportTargets<'_> = self
            .reexports
            .iter()
            .map(|((m, a), (tm, ta))| ((*m, a.as_str()), (*tm, ta.as_str())))
            .collect();
        let mut callees: AHashMap<ModuleName, MergedConstructorCallees> = AHashMap::default();
        for (class, recorded) in &self.constructor_callees {
            let ConstructorCallees {
                metaclass: _,
                mask: _,
                extra: _,
            } = recorded;
            callees.entry(*class).or_default().add(recorded.clone());
        }
        let inherited = InheritedVerdictMap::new(&self.hierarchy, &self.modules, &self.by_module);
        let resolver =
            SafetyResolver::new(&self.modules, &self.by_module).with_merged_facts(MergedFacts {
                inherited: &inherited,
                constructor_callees: &callees,
                reexport_targets: &targets,
            });
        f(&resolver)
    }

    /// Whether a call to `func_name` clears.
    pub fn call_clears(&self, func_name: &str) -> bool {
        self.with_resolver(|resolver| resolver.is_call_verified_safe(func_name))
    }

    /// Whether `@func_name(...)` clears.
    pub fn decorator_call_clears(&self, func_name: &str) -> bool {
        self.with_resolver(|resolver| resolver.is_decorator_call_verified_safe(func_name))
    }

    /// Whether a call constructing `class` from `caller` clears on its recorded callees;
    /// `None` when no record applies.
    pub fn recorded_constructor_clears(
        &self,
        class: ModuleName,
        caller: ModuleName,
    ) -> Option<bool> {
        let error = SafetyError::new(
            ErrorKind::UnsafeFunctionCall,
            class.as_str().to_owned(),
            ruff_text_size::TextRange::default(),
        );
        self.with_resolver(|resolver| resolver.recorded_constructor_clears(caller, &error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stub name that matches no module is a typo, and silently ignoring it
    /// runs the fixture with no stub at all -- the test then passes for the
    /// wrong reason, which is worse than not having it.
    #[test]
    #[should_panic(expected = "names no module in the fixture")]
    fn a_stub_naming_no_fixture_module_is_rejected() {
        ParityFixture::new(&[("app", "import json\n")]).with_stubs(&["jsno"]);
    }

    /// The parity comparison has to see `parameterized_decorator`. It selects a
    /// stricter reduce-time check -- the decorator factory *and* each of its
    /// immediate nested functions must be safe -- so a path that dropped the flag
    /// would clear errors the other path keeps. Without this, the two would
    /// render identically and every parity check would stay green.
    #[test]
    fn module_errors_distinguish_a_parameterized_decorator() {
        let module = ModuleName::from_str("m");
        let errors_with = |parameterized: bool| {
            let safety_map = SafetyMap::new();
            let mut safety = ModuleSafety::new();
            let mut error = SafetyError::new(
                crate::errors::ErrorKind::UnsafeDecoratorCall,
                "deco".to_owned(),
                ruff_text_size::TextRange::default(),
            );
            error.parameterized_decorator = parameterized;
            safety.add_error(error);
            safety_map.insert(module, SafetyResult::Ok(safety));
            whole_program_module_errors(&safety_map)
        };

        assert_ne!(
            errors_with(true),
            errors_with(false),
            "a parameterized decorator error must not compare equal to a bare one",
        );
    }

    /// The same field, on the cached side: the two extractors have to render
    /// identically or parity would report a difference for every decorator error.
    #[test]
    fn cached_and_whole_program_errors_render_alike() {
        let module = ModuleName::from_str("m");
        let mut error = SafetyError::new(
            crate::errors::ErrorKind::UnsafeDecoratorCall,
            "deco".to_owned(),
            ruff_text_size::TextRange::default(),
        );
        error.parameterized_decorator = true;

        let safety_map = SafetyMap::new();
        let mut safety = ModuleSafety::new();
        safety.add_error(error);
        safety_map.insert(module, SafetyResult::Ok(safety));

        let mut cache = LibraryCache::empty();
        let mut cached_module = crate::cache::CachedModule::empty(module);
        if let crate::cache::CachedSafety::Ok(ref mut cached) = cached_module.safety {
            cached.errors.push(error);
        }
        cache.modules.push(cached_module);

        assert_eq!(
            whole_program_module_errors(&safety_map),
            cached_module_errors(&cache),
            "the two paths' error extractors must render the same record the same way",
        );
    }

    #[test]
    fn test_dedent_cases() {
        let cases = [
            ("\n    import os\n    x = 1\n", "\nimport os\nx = 1\n"),
            (
                "\n    def f():\n        return 1\n",
                "\ndef f():\n    return 1\n",
            ),
            ("\n    import os\n\n    x = 1\n", "\nimport os\n\nx = 1\n"),
            ("import os\nx = 1\n", "import os\nx = 1\n"),
        ];

        cases.into_iter().for_each(|(source, expected)| {
            let actual = dedent(source);
            assert_eq!(actual, expected, "source: {source:?}");
            assert_eq!(actual.lines().count(), source.lines().count());
        });
    }

    #[test]
    fn test_stubs_are_shared_across_sources() {
        let a = TestSources::new(&[("a", "x = 1")]);
        let b = TestSources::new(&[("b", "y = 2")]);
        assert!(
            std::ptr::eq(a.stubs(), shared_stubs()) && std::ptr::eq(a.stubs(), b.stubs()),
            "every TestSources should borrow the same process-wide Stubs; \
             constructing one per instance re-decompresses the whole bundle"
        );
    }

    #[test]
    fn reused_stub_analysis_matches_a_fresh_one() {
        let config = AnalysisConfig::default();
        let os = ModuleName::from_str("os");
        let analysis_of_os = |reuse: bool| {
            let mut sources = TestSources::new(&[("a", "import os\nos.getcwd()")]);
            if !reuse {
                sources.admitted_stubs = None;
            }
            let (graph, exports, in_scope) = ImportGraph::make_with_exports(&sources, &config);
            let analyses = project::analyze_all(&sources, &exports, &graph, &config, &in_scope).0;
            format!("{:?}", analyses[&os])
        };

        analysis_of_os(true);
        assert_eq!(analysis_of_os(true), analysis_of_os(false));
    }

    #[test]
    fn a_fixture_sharing_a_stub_package_turns_off_reuse() {
        assert!(
            TestSources::new(&[("a", "import os")])
                .admitted_stubs
                .is_some()
        );
        assert!(
            TestSources::new(&[("os.custom", "x = 1")])
                .admitted_stubs
                .is_none()
        );
        let errors = TestSources::new(&[("a", "x = 1")]).with_parse_errors(&["json"]);
        assert!(errors.admitted_stubs.is_none());
    }

    #[test]
    fn test_only_reachable_stubs_are_admitted() {
        let bundled = shared_stubs().raw_sources_iter().count();
        let sources = TestSources::new(&[("a", "x = 1")]);
        assert!(
            sources.len() < bundled / 10,
            "a module that imports nothing pulled in {} of {} bundled stubs",
            sources.len(),
            bundled
        );
    }

    #[test]
    fn test_duplicate_module_names_are_admitted_once() {
        let sources = TestSources::new(&[("a", "x = 1"), ("a", "x = 2")]);
        assert_eq!(
            sources
                .module_names_iter()
                .filter(|name| name.as_str() == "a")
                .count(),
            1
        );
        assert_eq!(sources.get_code(&ModuleName::from_str("a")), Some("x = 2"));
    }

    #[test]
    fn test_closure_follows_version_guarded_stub_imports() {
        // `typing` imports `annotationlib` only under `sys.version_info >= 3.14`.
        // A version-blind stub graph would drop that edge and leave the test
        // resolving `annotationlib` as a missing import.
        let names = |version| {
            let sources = TestSources::new_with_version(&[("a", "import typing")], version);
            sources
                .module_names_iter()
                .copied()
                .collect::<AHashSet<ModuleName>>()
        };
        let annotationlib = ModuleName::from_str("annotationlib");
        assert!(names(PythonVersion::new(3, 15, 0)).contains(&annotationlib));
        assert!(!names(PythonVersion::new(3, 13, 0)).contains(&annotationlib));
    }

    #[test]
    fn test_imported_stub_and_its_dependencies_are_admitted() {
        let sources = TestSources::new(&[("a", "import subprocess")]);
        let names: AHashSet<ModuleName> = sources.module_names_iter().copied().collect();
        assert!(names.contains(&ModuleName::from_str("subprocess")));
        // subprocess.pyi imports types, so the closure must reach it too.
        assert!(names.contains(&ModuleName::from_str("types")));
    }

    #[test]
    fn test_verbose_options_use_unique_paths() {
        assert_ne!(
            verbose_test_options().verbose_output_path,
            verbose_test_options().verbose_output_path
        );
    }

    #[test]
    fn test_final_analysis_includes_parse_errors() {
        let sources = TestSources::new(&[("a", "import broken")]).with_parse_errors(&["broken"]);
        let analysis = run_lifeguard_analysis_on(&sources, &test_options());
        assert!(
            analysis
                .summary
                .failing_modules
                .contains(&ModuleName::from_str("broken"))
        );
    }
}
