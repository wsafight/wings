use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use wings_source::Diagnostic;
use wings_syntax::ast::Program;

use crate::module_support::{
    collect_actor_sig_deps, collect_enum_deps, collect_function_sig_deps, collect_struct_deps,
};
use crate::source_map::ProgramSources;

use super::{ExportKind, LoadedModule, ModuleDiagnostic};

pub(super) fn build_visible_program(
    module: &LoadedModule,
    all_modules: &HashMap<PathBuf, LoadedModule>,
    diagnostics: &mut Vec<ModuleDiagnostic>,
) -> Option<(Program, HashSet<String>, ProgramSources)> {
    let mut program = Program {
        imports: module.parsed.program.imports.clone(),
        structs: module.parsed.program.structs.clone(),
        enums: module.parsed.program.enums.clone(),
        functions: module.parsed.program.functions.clone(),
        actors: module.parsed.program.actors.clone(),
    };
    let mut sources = ProgramSources::local(&program, module.source);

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
    let mut layout_only_names: HashSet<String> = HashSet::new();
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
                        sources.structs.push(target.source);
                    }
                }
                ExportKind::Enum(idx) => {
                    let decl = &target.parsed.program.enums[idx];
                    if imported_enum_names.insert(decl.name.text.clone()) {
                        collect_enum_deps(decl, target_path, &mut transitive_queue);
                        program.enums.push(decl.clone());
                        sources.enums.push(target.source);
                    }
                }
                ExportKind::Function(idx) => {
                    let func = &target.parsed.program.functions[idx];
                    if imported_fn_names.insert(func.name.text.clone()) {
                        collect_function_sig_deps(func, target_path, &mut transitive_queue);
                        program.functions.push(func.clone());
                        sources.functions.push(target.source);
                    }
                }
                ExportKind::Actor(idx) => {
                    let actor = &target.parsed.program.actors[idx];
                    if imported_actor_names.insert(actor.name.text.clone()) {
                        collect_actor_sig_deps(actor, target_path, &mut transitive_queue);
                        program.actors.push(actor.clone());
                        sources.actors.push(target.source);
                        sources
                            .actor_functions
                            .push(vec![target.source; actor.functions.len()]);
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
                        layout_only_names.insert(decl.name.text.clone());
                        collect_struct_deps(decl, &owner_path, &mut transitive_queue);
                        program.structs.push(decl.clone());
                        sources.structs.push(owner.source);
                    }
                }
                ExportKind::Enum(idx) => {
                    let decl = &owner.parsed.program.enums[idx];
                    if imported_enum_names.insert(decl.name.text.clone()) {
                        layout_only_names.insert(decl.name.text.clone());
                        collect_enum_deps(decl, &owner_path, &mut transitive_queue);
                        program.enums.push(decl.clone());
                        sources.enums.push(owner.source);
                    }
                }
                ExportKind::Function(_) => {}
                ExportKind::Actor(idx) => {
                    let actor = &owner.parsed.program.actors[idx];
                    if imported_actor_names.insert(actor.name.text.clone()) {
                        layout_only_names.insert(actor.name.text.clone());
                        program.actors.push(actor.clone());
                        sources.actors.push(owner.source);
                        sources
                            .actor_functions
                            .push(vec![owner.source; actor.functions.len()]);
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
    Some((program, layout_only_names, sources))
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
