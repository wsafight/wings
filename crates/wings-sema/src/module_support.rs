use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use wings_syntax::MAX_SOURCE_BYTES;
use wings_syntax::ast::{
    Actor, EnumDecl, EnumVariantFields, Function, StructDecl, TypeExpr, TypeKind,
};

pub(crate) fn collect_struct_deps(
    decl: &StructDecl,
    origin: &Path,
    queue: &mut Vec<(PathBuf, String)>,
) {
    for field in &decl.fields {
        collect_type_expr_deps(&field.ty, origin, queue);
    }
}

pub(crate) fn collect_enum_deps(
    decl: &EnumDecl,
    origin: &Path,
    queue: &mut Vec<(PathBuf, String)>,
) {
    for variant in &decl.variants {
        match &variant.fields {
            EnumVariantFields::Unit => {}
            EnumVariantFields::Tuple(types) => {
                for ty in types {
                    collect_type_expr_deps(ty, origin, queue);
                }
            }
            EnumVariantFields::Named(fields) => {
                for field in fields {
                    collect_type_expr_deps(&field.ty, origin, queue);
                }
            }
        }
    }
}

pub(crate) fn collect_actor_sig_deps(
    actor: &Actor,
    origin: &Path,
    queue: &mut Vec<(PathBuf, String)>,
) {
    for handler in &actor.handlers {
        for param in &handler.parameters {
            collect_type_expr_deps(&param.ty, origin, queue);
        }
        if let Some(reply) = &handler.reply_type {
            collect_type_expr_deps(reply, origin, queue);
        }
    }
}

pub(crate) fn collect_function_sig_deps(
    func: &Function,
    origin: &Path,
    queue: &mut Vec<(PathBuf, String)>,
) {
    for param in &func.parameters {
        collect_type_expr_deps(&param.ty, origin, queue);
    }
    if let Some(result) = &func.result {
        collect_type_expr_deps(result, origin, queue);
    }
}

fn collect_type_expr_deps(ty: &TypeExpr, origin: &Path, queue: &mut Vec<(PathBuf, String)>) {
    match &ty.kind {
        TypeKind::Named(name) => queue.push((origin.to_path_buf(), name.text.clone())),
        TypeKind::List(inner) | TypeKind::Optional(inner) => {
            collect_type_expr_deps(inner, origin, queue)
        }
        TypeKind::ActorPid(target) => queue.push((origin.to_path_buf(), target.text.clone())),
        TypeKind::Reply(inner) => collect_type_expr_deps(inner, origin, queue),
        TypeKind::Unit | TypeKind::Error => {}
    }
}

pub(crate) fn resolve_import_path(from_file: &Path, spec: &str) -> PathBuf {
    let mut target = PathBuf::from(spec);
    if target.extension().is_none() {
        target.set_extension("wings");
    }
    let joined = if target.is_absolute() {
        target
    } else if let Some(parent) = from_file.parent() {
        parent.join(target)
    } else {
        target
    };
    normalize_path(&joined)
}

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component);
                }
            }
            other => normalized.push(other),
        }
    }
    normalized
}

pub(crate) fn read_source_bounded(path: &Path) -> Result<String, String> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(|err| err.to_string())?
        .take((MAX_SOURCE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| err.to_string())?;
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(error) => {
            let utf8 = error.utf8_error();
            let mut bytes = error.into_bytes();
            if bytes.len() > MAX_SOURCE_BYTES && utf8.error_len().is_none() {
                bytes.truncate(utf8.valid_up_to());
                while bytes.len() <= MAX_SOURCE_BYTES {
                    bytes.push(b' ');
                }
                return String::from_utf8(bytes).map_err(|err| err.to_string());
            }
            Err(utf8.to_string())
        }
    }
}
