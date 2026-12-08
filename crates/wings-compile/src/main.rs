use std::env;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    if arguments.len() == 1 && (arguments[0] == "--help" || arguments[0] == "-h") {
        println!(
            "Usage: wings-compile check <file.wings>\n       wings-compile build <file.wings> -o <new-directory>\n       wings-compile build-app <file.wings> -o <new-directory>\n\ncheck only analyzes source; build emits a single-actor scalar AOT artifact; build-app emits a multi-actor application bundle."
        );
        return ExitCode::SUCCESS;
    }
    let is_check = arguments.len() == 2 && arguments[0] == OsStr::new("check");
    let is_build = arguments.len() == 4
        && arguments[0] == OsStr::new("build")
        && arguments[2] == OsStr::new("-o");
    let is_build_app = arguments.len() == 4
        && arguments[0] == OsStr::new("build-app")
        && arguments[2] == OsStr::new("-o");
    if !is_check && !is_build && !is_build_app {
        eprintln!(
            "Usage: wings-compile check <file.wings> | build <file.wings> -o <new-directory> | build-app <file.wings> -o <new-directory>"
        );
        return ExitCode::from(2);
    }
    let path = Path::new(&arguments[1]);
    let result = wings_compile::check_file(path);
    if !result.sources.contains_key(&result.entry) {
        if let Some(diag) = result.diagnostics.first() {
            eprintln!("{}: {}", path.display(), diag.diagnostic.message);
        } else {
            eprintln!("{}: failed to read source", path.display());
        }
        return ExitCode::from(2);
    }
    if let Some(analysis) = result
        .analysis
        .as_ref()
        .filter(|_| result.diagnostics.is_empty())
    {
        if is_build {
            let output = Path::new(&arguments[3]);
            if let Err(error) = wings_compile::build(analysis, output) {
                eprintln!("{}: build failed: {error}", path.display());
                return ExitCode::FAILURE;
            }
            println!("{}: scalar AOT artifact built", output.display());
        } else if is_build_app {
            let output = Path::new(&arguments[3]);
            if let Err(error) = wings_compile::build_app(analysis, output) {
                eprintln!("{}: build-app failed: {error}", path.display());
                return ExitCode::FAILURE;
            }
            println!("{}: multi-actor bundle built", output.display());
        } else {
            println!("{}: check passed", path.display());
        }
        ExitCode::SUCCESS
    } else {
        eprint!("{}", wings_compile::render_module_diagnostics(&result));
        ExitCode::FAILURE
    }
}
