use std::env;
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Vec<String> = env::args().skip(1).collect();
    if arguments == ["--help"] || arguments == ["-h"] {
        println!(
            "Usage: wings-compile check <file.wings>\n       wings-compile build <file.wings> -o <new-directory>\n       wings-compile build-app <file.wings> -o <new-directory>\n\ncheck only analyzes source; build emits a single-actor scalar AOT artifact; build-app emits a multi-actor application bundle."
        );
        return ExitCode::SUCCESS;
    }
    let is_check = arguments.len() == 2 && arguments[0] == "check";
    let is_build = arguments.len() == 4 && arguments[0] == "build" && arguments[2] == "-o";
    let is_build_app = arguments.len() == 4 && arguments[0] == "build-app" && arguments[2] == "-o";
    if !is_check && !is_build && !is_build_app {
        eprintln!(
            "Usage: wings-compile check <file.wings> | build <file.wings> -o <new-directory> | build-app <file.wings> -o <new-directory>"
        );
        return ExitCode::from(2);
    }
    let path = &arguments[1];
    let result = wings_compile::check_file(Path::new(path));
    if !result.sources.contains_key(&result.entry) {
        if let Some(diag) = result.diagnostics.first() {
            eprintln!("{path}: {}", diag.diagnostic.message);
        } else {
            eprintln!("{path}: failed to read source");
        }
        return ExitCode::from(2);
    }
    if let Some(analysis) = result
        .analysis
        .as_ref()
        .filter(|_| result.diagnostics.is_empty())
    {
        if is_build {
            if let Err(error) = wings_compile::build(analysis, Path::new(&arguments[3])) {
                eprintln!("{path}: build failed: {error}");
                return ExitCode::FAILURE;
            }
            println!("{}: scalar AOT artifact built", arguments[3]);
        } else if is_build_app {
            if let Err(error) = wings_compile::build_app(analysis, Path::new(&arguments[3])) {
                eprintln!("{path}: build-app failed: {error}");
                return ExitCode::FAILURE;
            }
            println!("{}: multi-actor bundle built", arguments[3]);
        } else {
            println!("{path}: check passed");
        }
        ExitCode::SUCCESS
    } else {
        eprint!("{}", wings_compile::render_module_diagnostics(&result));
        ExitCode::FAILURE
    }
}
