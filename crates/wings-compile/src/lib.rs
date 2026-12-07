mod lower;

use std::path::Path;

use wings_sema::{Analysis, ModuleAnalysis, analyze, analyze_file};
use wings_source::{SourceFile, SourceId};

pub fn check(text: &str) -> Analysis {
    analyze(text)
}

pub fn check_file(path: &Path) -> ModuleAnalysis {
    analyze_file(path)
}

/// Builds from an already-completed [`Analysis`] so callers that ran [`check`]
/// never pay for a second lex+parse+sema pass. Dirty analyses are rejected by
/// the lowering layer instead of being silently re-checked.
pub fn build(analysis: &Analysis, directory: &Path) -> Result<(), String> {
    wings_codegen::build(&lower::lower(analysis)?, directory)
}

pub fn build_app(analysis: &Analysis, directory: &Path) -> Result<(), String> {
    wings_codegen::build_app(&lower::lower_app(analysis)?, directory)
}

pub fn build_with_frame_limit(
    analysis: &Analysis,
    directory: &Path,
    max_frame_bytes: u32,
) -> Result<(), String> {
    wings_codegen::build_with_frame_limit(&lower::lower(analysis)?, directory, max_frame_bytes)
}

pub fn render_diagnostics(path: &str, text: &str, analysis: &Analysis) -> String {
    let source = SourceFile::new(SourceId(0), text);
    let mut output = String::new();
    for diagnostic in &analysis.diagnostics {
        let position = source.position(diagnostic.span.start).unwrap_or_default();
        output.push_str(&format!(
            "{}:{}:{}: error[{}]: {}\n",
            path,
            position.line + 1,
            position.character + 1,
            diagnostic.code,
            diagnostic.message,
        ));
    }
    output
}

pub fn render_module_diagnostics(result: &ModuleAnalysis) -> String {
    let mut output = String::new();
    for entry in &result.diagnostics {
        let text = result
            .sources
            .get(&entry.path)
            .map(String::as_str)
            .unwrap_or("");
        let source = SourceFile::new(SourceId(0), text);
        let position = source
            .position(entry.diagnostic.span.start)
            .unwrap_or_default();
        output.push_str(&format!(
            "{}:{}:{}: error[{}]: {}\n",
            entry.path.display(),
            position.line + 1,
            position.character + 1,
            entry.diagnostic.code,
            entry.diagnostic.message,
        ));
    }
    output
}
