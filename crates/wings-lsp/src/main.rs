use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if arguments.len() == 1 && (arguments[0] == "--help" || arguments[0] == "-h") {
        println!(
            "Usage: wings-lsp\n\nStarts the language server over stdio (UTF-16 positions, full document sync)."
        );
        return ExitCode::SUCCESS;
    }
    if !arguments.is_empty() {
        eprintln!("Usage: wings-lsp");
        return ExitCode::from(2);
    }
    match wings_lsp::run(io::stdin().lock(), io::stdout().lock()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("wings-lsp: {error}");
            ExitCode::FAILURE
        }
    }
}
