use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use wings_source::{Diagnostic, Span};
use wings_syntax::ast::Program;
use wings_syntax::{Parse, parse};

use crate::module_support::{
    collect_actor_sig_deps, collect_enum_deps, collect_function_sig_deps, collect_struct_deps,
    normalize_path, read_source_bounded, resolve_import_path,
};
use crate::{Analysis, analyze_parsed};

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
        visiting: Vec::new(),
        visited: HashSet::new(),
        diagnostics: Vec::new(),
    };

    state.load_recursive(&entry_path, None, &mut loader);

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
        let Some(visible_program) =
            build_visible_program(module, &state.modules, &mut state.diagnostics)
        else {
            continue;
        };
        let local_actor_count = module.parsed.program.actors.len();
        let local_fn_count = module.parsed.program.functions.len();
        let file_len = module.text.len();
        let analysis = analyze_parsed(
            Parse {
                program: visible_program,
                diagnostics: Vec::new(),
            },
            file_len,
            local_actor_count,
            local_fn_count,
        );
        for diagnostic in analysis.diagnostics {
            state.diagnostics.push(ModuleDiagnostic {
                path: path.clone(),
                diagnostic,
            });
        }
    }

    let analysis = if state.diagnostics.is_empty() {
        merge_and_analyze(&state.order, &state.modules, &mut state.diagnostics)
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
    visiting: Vec<PathBuf>,
    visited: HashSet<PathBuf>,
    diagnostics: Vec<ModuleDiagnostic>,
}

impl LoaderState {
    fn load_recursive<F>(
        &mut self,
        path: &Path,
        origin: Option<(&Path, &str, Span)>,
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

        self.visiting.push(normalized.clone());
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
                loader,
            );
            if self.modules.contains_key(&target) {
                resolved_imports.push(Some(target));
            } else {
                resolved_imports.push(None);
            }
        }

        let exports = collect_exports(&parsed.program);
        self.visiting.pop();
        self.visited.insert(normalized.clone());
        self.order.push(normalized.clone());
        self.modules.insert(
            normalized.clone(),
            LoadedModule {
                path: normalized,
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

fn build_visible_program(
    module: &LoadedModule,
    all_modules: &HashMap<PathBuf, LoadedModule>,
    diagnostics: &mut Vec<ModuleDiagnostic>,
) -> Option<Program> {
    let mut program = Program {
        imports: module.parsed.program.imports.clone(),
        structs: module.parsed.program.structs.clone(),
        enums: module.parsed.program.enums.clone(),
        functions: module.parsed.program.functions.clone(),
        actors: module.parsed.program.actors.clone(),
    };

    let mut seen_imports: HashSet<String> = HashSet::new();
    let mut imported_struct_names: HashSet<String> = program
        .structs
        .iter()
        .map(|s| s.name.text.clone())
        .collect();
    let mut imported_enum_names: HashSet<String> =
        program.enums.iter().map(|e| e.name.text.clone()).collect();
    let mut imported_fn_names: HashSet<String> = program
        .functions
        .iter()
        .map(|f| f.name.text.clone())
        .collect();
    let mut imported_actor_names: HashSet<String> =
        program.actors.iter().map(|a| a.name.text.clone()).collect();

    let mut transitive_queue: Vec<(PathBuf, String)> = Vec::new();
    let mut had_import_error = false;

    for (import, resolved) in module
        .parsed
        .program
        .imports
        .iter()
        .zip(&module.resolved_imports)
    {
        let Some(target_path) = resolved else {
            had_import_error = true;
            continue;
        };
        let Some(target) = all_modules.get(target_path) else {
            had_import_error = true;
            continue;
        };
        for item in &import.items {
            if item.text.is_empty() {
                continue;
            }
            if !seen_imports.insert(item.text.clone()) {
                diagnostics.push(ModuleDiagnostic {
                    path: module.path.clone(),
                    diagnostic: Diagnostic::error(
                        "M006",
                        format!("duplicate imported symbol '{}'", item.text),
                        item.span,
                    ),
                });
                had_import_error = true;
                continue;
            }
            if module.exports.contains_key(&item.text) {
                diagnostics.push(ModuleDiagnostic {
                    path: module.path.clone(),
                    diagnostic: Diagnostic::error(
                        "M007",
                        format!(
                            "imported symbol '{}' conflicts with a local declaration",
                            item.text
                        ),
                        item.span,
                    ),
                });
                had_import_error = true;
                continue;
            }
            let Some(&(kind, is_pub, _)) = target.exports.get(&item.text) else {
                diagnostics.push(ModuleDiagnostic {
                    path: module.path.clone(),
                    diagnostic: Diagnostic::error(
                        "M004",
                        format!(
                            "module '{}' has no top-level item named '{}'",
                            import.path, item.text
                        ),
                        item.span,
                    ),
                });
                had_import_error = true;
                continue;
            };
            if !is_pub {
                diagnostics.push(ModuleDiagnostic {
                    path: module.path.clone(),
                    diagnostic: Diagnostic::error(
                        "M005",
                        format!(
                            "item '{}' in module '{}' is private (mark it 'pub' to export)",
                            item.text, import.path
                        ),
                        item.span,
                    ),
                });
                had_import_error = true;
                continue;
            }
            match kind {
                ExportKind::Struct(idx) => {
                    let decl = &target.parsed.program.structs[idx];
                    if imported_struct_names.insert(decl.name.text.clone()) {
                        collect_struct_deps(decl, target_path, &mut transitive_queue);
                        program.structs.push(decl.clone());
                    }
                }
                ExportKind::Enum(idx) => {
                    let decl = &target.parsed.program.enums[idx];
                    if imported_enum_names.insert(decl.name.text.clone()) {
                        collect_enum_deps(decl, target_path, &mut transitive_queue);
                        program.enums.push(decl.clone());
                    }
                }
                ExportKind::Function(idx) => {
                    let func = &target.parsed.program.functions[idx];
                    if imported_fn_names.insert(func.name.text.clone()) {
                        collect_function_sig_deps(func, target_path, &mut transitive_queue);
                        program.functions.push(func.clone());
                    }
                }
                ExportKind::Actor(idx) => {
                    let actor = &target.parsed.program.actors[idx];
                    if imported_actor_names.insert(actor.name.text.clone()) {
                        collect_actor_sig_deps(actor, target_path, &mut transitive_queue);
                        program.actors.push(actor.clone());
                    }
                }
            }
        }
    }

    // Pull in transitive struct/enum schemas referenced by imported item signatures
    // so field access and handler signature resolution work without foreign spans.
    while let Some((origin_path, type_name)) = transitive_queue.pop() {
        if imported_struct_names.contains(&type_name)
            || imported_enum_names.contains(&type_name)
            || imported_actor_names.contains(&type_name)
        {
            continue;
        }
        if let Some((owner_path, kind)) =
            find_type_in_module_scope(&origin_path, &type_name, all_modules)
        {
            let owner = &all_modules[&owner_path];
            match kind {
                ExportKind::Struct(idx) => {
                    let decl = &owner.parsed.program.structs[idx];
                    if imported_struct_names.insert(decl.name.text.clone()) {
                        collect_struct_deps(decl, &owner_path, &mut transitive_queue);
                        program.structs.push(decl.clone());
                    }
                }
                ExportKind::Enum(idx) => {
                    let decl = &owner.parsed.program.enums[idx];
                    if imported_enum_names.insert(decl.name.text.clone()) {
                        collect_enum_deps(decl, &owner_path, &mut transitive_queue);
                        program.enums.push(decl.clone());
                    }
                }
                ExportKind::Function(_) => {}
                ExportKind::Actor(idx) => {
                    let actor = &owner.parsed.program.actors[idx];
                    if imported_actor_names.insert(actor.name.text.clone()) {
                        program.actors.push(actor.clone());
                    }
                }
            }
        }
    }

    if had_import_error {
        // Still run semantic analysis? Skip to avoid cascading unknown-type noise
        // on top of the root import errors.
        return None;
    }
    Some(program)
}

fn find_type_in_module_scope(
    module_path: &Path,
    name: &str,
    all_modules: &HashMap<PathBuf, LoadedModule>,
) -> Option<(PathBuf, ExportKind)> {
    let module = all_modules.get(module_path)?;
    if let Some(&(kind, _, _)) = module.exports.get(name) {
        return Some((module_path.to_path_buf(), kind));
    }
    for (import, resolved) in module
        .parsed
        .program
        .imports
        .iter()
        .zip(&module.resolved_imports)
    {
        if import.items.iter().any(|item| item.text == name) {
            if let Some(target_path) = resolved {
                if let Some(target) = all_modules.get(target_path) {
                    if let Some(&(kind, true, _)) = target.exports.get(name) {
                        return Some((target_path.clone(), kind));
                    }
                }
            }
        }
    }
    None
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

fn merge_and_analyze(
    order: &[PathBuf],
    modules: &HashMap<PathBuf, LoadedModule>,
    diagnostics: &mut Vec<ModuleDiagnostic>,
) -> Option<Analysis> {
    let mut merged = Program::default();
    let mut seen_names: HashMap<String, PathBuf> = HashMap::new();
    let mut has_collision = false;

    for path in order {
        let Some(module) = modules.get(path) else {
            continue;
        };
        for decl in &module.parsed.program.structs {
            if record_unique_item(
                &decl.name.text,
                decl.name.span,
                path,
                &mut seen_names,
                diagnostics,
            ) {
                merged.structs.push(decl.clone());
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
            } else {
                has_collision = true;
            }
        }
    }

    if has_collision {
        return None;
    }

    let actor_count = merged.actors.len();
    let fn_count = merged.functions.len();
    let analysis = analyze_parsed(
        Parse {
            program: merged,
            diagnostics: Vec::new(),
        },
        0,
        actor_count,
        fn_count,
    );
    if !analysis.diagnostics.is_empty() {
        for diagnostic in analysis.diagnostics {
            diagnostics.push(ModuleDiagnostic {
                path: order.last().cloned().unwrap_or_default(),
                diagnostic,
            });
        }
        return None;
    }
    Some(analysis)
}
