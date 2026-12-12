use super::{Document, SymbolKind, range};
use serde_json::{Value, json};
use wings_sema::analyze;
use wings_source::Span;
use wings_syntax::MAX_SOURCE_BYTES;

pub(super) fn edits(
    document: &Document,
    index: usize,
    new_name: &str,
) -> Result<Vec<Value>, &'static str> {
    let original = &document.analysis;
    let symbol = &original.symbols[index];
    if matches!(
        symbol.kind,
        SymbolKind::Actor | SymbolKind::Struct | SymbolKind::Enum | SymbolKind::EnumVariant
    ) && !wings_sema::is_pascal_case(new_name)
    {
        return Err("actor and struct names must use PascalCase");
    }
    if symbol.name == new_name {
        return Ok(Vec::new());
    }
    if !original.diagnostics.is_empty() {
        return Err("cannot verify rename while the document has errors");
    }
    let unqualified = symbol.name.rsplit("::").next().unwrap_or(&symbol.name);
    let shorthand = format!("{unqualified}: {new_name}");
    let mut replacements = vec![(symbol.span, new_name)];
    for reference in original
        .references
        .iter()
        .filter(|entry| entry.symbol == index)
    {
        let span = reference.span;
        let text = if original.shorthand_spans.contains(&(span.start, span.end)) {
            shorthand.as_str()
        } else {
            new_name
        };
        replacements.push((span, text));
    }
    replacements.sort_unstable_by_key(|(span, _)| (span.start, span.end));
    replacements.dedup();

    let source = document.source.text();
    let mut candidate = String::with_capacity(source.len());
    let mut token_spans = Vec::with_capacity(replacements.len());
    let mut previous = 0;
    for &(span, text) in &replacements {
        let unchanged = source
            .get(previous..span.start)
            .ok_or("rename edits overlap")?;
        if candidate.len() + unchanged.len() + text.len() > MAX_SOURCE_BYTES {
            return Err("rename would exceed the source size limit");
        }
        candidate.push_str(unchanged);
        candidate.push_str(text);
        token_spans.push(Span::new(candidate.len() - new_name.len(), candidate.len()));
        previous = span.end;
    }
    if candidate.len() + source.len() - previous > MAX_SOURCE_BYTES {
        return Err("rename would exceed the source size limit");
    }
    candidate.push_str(&source[previous..]);

    let updated = analyze(&candidate);
    if !updated.diagnostics.is_empty() {
        return Err("rename would introduce a name conflict or other diagnostic");
    }
    let remap = |span: Span| {
        let next = replacements.partition_point(|(edit, _)| edit.end <= span.start);
        if replacements
            .get(next)
            .is_some_and(|(edit, _)| *edit == span)
        {
            return token_spans[next];
        }
        let shift = next.checked_sub(1).map_or(0, |prior| {
            token_spans[prior].end as isize - replacements[prior].0.end as isize
        });
        Span::new(
            span.start.saturating_add_signed(shift),
            span.end.saturating_add_signed(shift),
        )
    };
    if original.symbols.len() != updated.symbols.len()
        || original.references.len() != updated.references.len()
        || !original
            .symbols
            .iter()
            .zip(&updated.symbols)
            .enumerate()
            .all(|(symbol_index, (before, after))| {
                // Enum variant symbols carry qualified names (`Color::Red`)
                // while rename input and edit text are unqualified; a renamed
                // enum also rewrites its variants' qualifier without any edit.
                let expected_name = if symbol_index == index {
                    match before.kind {
                        SymbolKind::EnumVariant => {
                            let qualifier = before.name.split("::").next().unwrap_or("");
                            format!("{qualifier}::{new_name}")
                        }
                        _ => new_name.to_string(),
                    }
                } else if before.kind == SymbolKind::EnumVariant
                    && original.symbols[index].kind == SymbolKind::Enum
                {
                    let qualifier = before.name.split("::").next().unwrap_or("");
                    if qualifier == original.symbols[index].name {
                        let variant = before.name.rsplit("::").next().unwrap_or("");
                        format!("{new_name}::{variant}")
                    } else {
                        before.name.clone()
                    }
                } else {
                    before.name.clone()
                };
                before.kind == after.kind
                    && expected_name == after.name
                    && remap(before.span) == after.span
            })
        || !original
            .references
            .iter()
            .zip(&updated.references)
            .all(|(before, after)| {
                before.symbol == after.symbol && remap(before.span) == after.span
            })
    {
        return Err("rename would change which declaration a reference resolves to");
    }

    Ok(replacements
        .into_iter()
        .map(|(span, text)| json!({ "range": range(&document.source, span), "newText": text }))
        .collect())
}
