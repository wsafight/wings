mod visibility;

use visibility::build_visible_program;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use wings_source::{Diagnostic, SourceId, Span};
use wings_syntax::ast::Program;
use wings_syntax::{Parse, parse};

use crate::module_support::{normalize_path, read_source_bounded, resolve_import_path};
use crate::source_map::ProgramSources;
use crate::{Analysis, analyze_merged_parsed};

const MAX_MODULE_IMPORT_DEPTH: usize = 64;
const MAX_MODULE_COUNT: usize = 1024;
const MAX_TOTAL_SOURCE_BYTES: usize = 32 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleDiagnostic {
    pub path: PathBuf,
    pub diagnostic: Diagnostic,
}

#[derive(Clone, Debug)]
pub struct ModuleAnalysis {
    pub entry: PathBuf,
    pub sources: HashMap<PathBuf, String>,
    pub diagnostics: Vec<ModuleDiagnostic>,
    pub analysis: Option<Analysis>,
}

impl ModuleAnalysis {
    pub fn is_ok(&self) -> bool {
        self.diagnostics.is_empty() && self.analysis.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExportKind {
    Struct(usize),
    Enum(usize),
    Function(usize),
    Actor(usize),
}

struct LoadedModule {
    path: PathBuf,
    source: SourceId,
    text: String,
    parsed: Parse,
    exports: HashMap<String, (ExportKind, bool, Span)>,
    resolved_imports: Vec<Option<PathBuf>>,
}

pub fn analyze_file(entry: &Path) -> ModuleAnalysis {
    analyze_file_with(entry, read_source_bounded)
}

pub fn analyze_file_with<F>(entry: &Path, mut loader: F) -> ModuleAnalysis
where
    F: FnMut(&Path) -> Result<String, String>,
{
    let entry_path = normalize_path(entry);
    let mut state = LoaderState {
        modules: HashMap::new(),
        order: Vec::new(),
        visiting: HashSet::new(),
        visited: HashSet::new(),
        source_paths: Vec::new(),
        total_source_bytes: 0,
        diagnostics: Vec::new(),
    };

    state.load_recursive(&entry_path, None, 0, &mut loader);

    let sources: HashMap<PathBuf, String> = state
        .modules
        .iter()
        .map(|(path, module)| (path.clone(), module.text.clone()))
        .collect();

    // Per-module import validation and isolated semantic checking.
    for path in &state.order {
        let Some(module) = state.modules.get(path) else {
            continue;
        };
        if !module.parsed.diagnostics.is_empty() {
            continue;
        }
        let Some((visible_program, layout_only_names, sources)) =
            build_visible_program(module, &state.modules, &mut state.diagnostics)
        else {
            continue;
        };
        let local_struct_count = module.parsed.program.structs.len();
        let local_enum_count = module.parsed.program.enums.len();
        let local_actor_count = module.parsed.program.actors.len();
        let local_fn_count = module.parsed.program.functions.len();
        let file_len = module.text.len();
        let analysis = crate::analyze_module_parsed(
            Parse {
                program: visible_program,
                diagnostics: Vec::new(),
            },
            file_len,
            local_actor_count,
            local_fn_count,
            crate::ModuleVisibility {
                local_struct_count,
                local_enum_count,
                layout_only_names,
            },
            sources,
            module.source,
        );
        append_analysis_diagnostics(&mut state.diagnostics, analysis, path, &state.source_paths);
    }

    let analysis = if state.diagnostics.is_empty() {
        merge_and_analyze(
            &state.order,
            &state.modules,
            &state.source_paths,
            &mut state.diagnostics,
        )
    } else {
        None
    };

    ModuleAnalysis {
        entry: entry_path,
        sources,
        diagnostics: state.diagnostics,
        analysis,
    }
}

struct LoaderState {
    modules: HashMap<PathBuf, LoadedModule>,
    order: Vec<PathBuf>,
    visiting: HashSet<PathBuf>,
    visited: HashSet<PathBuf>,
    source_paths: Vec<PathBuf>,
    total_source_bytes: usize,
    diagnostics: Vec<ModuleDiagnostic>,
}

impl LoaderState {
    fn reject_budget(
        &mut self,
        origin: Option<(&Path, &str, Span)>,
        fallback_path: &Path,
        message: impl Into<String>,
    ) {
        let (path, span) = match origin {
            Some((from_path, _, span)) => (from_path.to_path_buf(), span),
            None => (fallback_path.to_path_buf(), Span::new(0, 0)),
        };
        self.diagnostics.push(ModuleDiagnostic {
            path,
            diagnostic: Diagnostic::error("M009", message, span),
        });
    }

    fn load_recursive<F>(
        &mut self,
        path: &Path,
        origin: Option<(&Path, &str, Span)>,
        depth: usize,
        loader: &mut F,
    ) where
        F: FnMut(&Path) -> Result<String, String>,
    {
        let normalized = normalize_path(path);
        if self.visiting.contains(&normalized) {
            if let Some((from_path, spec, span)) = origin {
                self.diagnostics.push(ModuleDiagnostic {
                    path: from_path.to_path_buf(),
                    diagnostic: Diagnostic::error(
                        "M003",
                        format!("circular module import involving '{spec}'"),
                        span,
                    ),
                });
            }
            return;
        }
        if self.visited.contains(&normalized) {
            return;
        }
        if depth > MAX_MODULE_IMPORT_DEPTH {
            self.reject_budget(
                origin,
                &normalized,
                format!("module import depth exceeds {MAX_MODULE_IMPORT_DEPTH}"),
            );
            return;
        }
        if self.source_paths.len() >= MAX_MODULE_COUNT {
            self.reject_budget(
                origin,
                &normalized,
                format!("module count exceeds {MAX_MODULE_COUNT}"),
            );
            return;
        }

        let text = match loader(&normalized) {
            Ok(text) => text,
            Err(error) => {
                let (diag_path, span, message) = match origin {
                    Some((from_path, spec, span)) => (
                        from_path.to_path_buf(),
                        span,
                        format!("failed to load module '{spec}': {error}"),
                    ),
                    None => (
                        normalized.clone(),
                        Span::new(0, 0),
                        format!("failed to load entry module: {error}"),
                    ),
                };
                self.diagnostics.push(ModuleDiagnostic {
                    path: diag_path,
                    diagnostic: Diagnostic::error("M002", message, span),
                });
                return;
            }
        };
        if self.total_source_bytes.saturating_add(text.len()) > MAX_TOTAL_SOURCE_BYTES {
            self.reject_budget(
                origin,
                &normalized,
                format!("total module source exceeds {MAX_TOTAL_SOURCE_BYTES} bytes"),
            );
            return;
        }
        self.total_source_bytes = self.total_source_bytes.saturating_add(text.len());

        let source = SourceId(self.source_paths.len() as u32);
        self.source_paths.push(normalized.clone());
        self.visiting.insert(normalized.clone());
        let parsed = parse(&text);
        for diagnostic in &parsed.diagnostics {
            self.diagnostics.push(ModuleDiagnostic {
                path: normalized.clone(),
                diagnostic: diagnostic.clone(),
            });
        }

        let mut resolved_imports = Vec::with_capacity(parsed.program.imports.len());
        for import in &parsed.program.imports {
            if import.path.is_empty() {
                self.diagnostics.push(ModuleDiagnostic {
                    path: normalized.clone(),
                    diagnostic: Diagnostic::error(
                        "M001",
                        "import path cannot be empty",
                        import.path_span,
                    ),
                });
                resolved_imports.push(None);
                continue;
            }
            let target = resolve_import_path(&normalized, &import.path);
            self.load_recursive(
                &target,
                Some((&normalized, &import.path, import.path_span)),
                depth + 1,
                loader,
            );
            if self.modules.contains_key(&target) {
                resolved_imports.push(Some(target));
            } else {
                resolved_imports.push(None);
            }
        }

        let exports = collect_exports(&parsed.program);
        self.visiting.remove(&normalized);
        self.visited.insert(normalized.clone());
        self.order.push(normalized.clone());
        self.modules.insert(
            normalized.clone(),
            LoadedModule {
                path: normalized,
                source,
                text,
                parsed,
                exports,
                resolved_imports,
            },
        );
    }
}

fn collect_exports(program: &Program) -> HashMap<String, (ExportKind, bool, Span)> {
    let mut exports = HashMap::new();
    for (index, decl) in program.structs.iter().enumerate() {
        exports.entry(decl.name.text.clone()).or_insert((
            ExportKind::Struct(index),
            decl.is_pub,
            decl.name.span,
        ));
    }
    for (index, decl) in program.enums.iter().enumerate() {
        exports.entry(decl.name.text.clone()).or_insert((
            ExportKind::Enum(index),
            decl.is_pub,
            decl.name.span,
        ));
    }
    for (index, func) in program.functions.iter().enumerate() {
        exports.entry(func.name.text.clone()).or_insert((
            ExportKind::Function(index),
            func.is_pub,
            func.name.span,
        ));
    }
    for (index, actor) in program.actors.iter().enumerate() {
        exports.entry(actor.name.text.clone()).or_insert((
            ExportKind::Actor(index),
            actor.is_pub,
            actor.name.span,
        ));
    }
    exports
}

fn record_unique_item(
    name: &str,
    span: Span,
    path: &Path,
    seen: &mut HashMap<String, PathBuf>,
    diagnostics: &mut Vec<ModuleDiagnostic>,
) -> bool {
    if let Some(prev) = seen.insert(name.to_string(), path.to_path_buf()) {
        diagnostics.push(ModuleDiagnostic {
            path: path.to_path_buf(),
            diagnostic: Diagnostic::error(
                "M008",
                format!(
                    "duplicate top-level item '{name}' (already defined in '{}')",
                    prev.display()
                ),
                span,
            ),
        });
        false
    } else {
        true
    }
}

fn append_analysis_diagnostics(
    output: &mut Vec<ModuleDiagnostic>,
    analysis: Analysis,
    fallback: &Path,
    source_paths: &[PathBuf],
) {
    for diagnostic in analysis.diagnostics {
        let path = diagnostic
            .source
            .and_then(|source| source_paths.get(source.0 as usize))
            .cloned()
            .unwrap_or_else(|| fallback.to_path_buf());
        output.push(ModuleDiagnostic { path, diagnostic });
    }
}

fn merge_and_analyze(
    order: &[PathBuf],
    modules: &HashMap<PathBuf, LoadedModule>,
    source_paths: &[PathBuf],
    diagnostics: &mut Vec<ModuleDiagnostic>,
) -> Option<Analysis> {
    let mut merged = Program::default();
    let mut sources = ProgramSources::default();
    let mut seen_names: HashMap<String, PathBuf> = HashMap::new();
    let mut has_collision = false;

    for path in order {
        let Some(module) = modules.get(path) else {
            continue;
        };
        let source = module.source;
        for decl in &module.parsed.program.structs {
            if record_unique_item(
                &decl.name.text,
                decl.name.span,
                path,
                &mut seen_names,
                diagnostics,
            ) {
                merged.structs.push(decl.clone());
                sources.structs.push(source);
            } else {
                has_collision = true;
            }
        }
        for decl in &module.parsed.program.enums {
            if record_unique_item(
                &decl.name.text,
                decl.name.span,
                path,
                &mut seen_names,
                diagnostics,
            ) {
                merged.enums.push(decl.clone());
                sources.enums.push(source);
            } else {
                has_collision = true;
            }
        }
        for func in &module.parsed.program.functions {
            if record_unique_item(
                &func.name.text,
                func.name.span,
                path,
                &mut seen_names,
                diagnostics,
            ) {
                merged.functions.push(func.clone());
                sources.functions.push(source);
            } else {
                has_collision = true;
            }
        }
        for actor in &module.parsed.program.actors {
            if record_unique_item(
                &actor.name.text,
                actor.name.span,
                path,
                &mut seen_names,
                diagnostics,
            ) {
                merged.actors.push(actor.clone());
                sources.actors.push(source);
                sources
                    .actor_functions
                    .push(vec![source; actor.functions.len()]);
            } else {
                has_collision = true;
            }
        }
    }

    if has_collision {
        return None;
    }

    let fallback_path = order.last().cloned().unwrap_or_default();
    let fallback_source = modules
        .get(&fallback_path)
        .map(|module| module.source)
        .unwrap_or(SourceId(0));
    let analysis = analyze_merged_parsed(
        Parse {
            program: merged,
            diagnostics: Vec::new(),
        },
        sources,
        fallback_source,
    );
    if !analysis.diagnostics.is_empty() {
        append_analysis_diagnostics(diagnostics, analysis, &fallback_path, source_paths);
        return None;
    }
    Some(analysis)
}
