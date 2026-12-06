use std::env;
use std::fs;
use std::io::Read;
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
    let text = match read_source(path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("{path}: {error}");
            return ExitCode::from(2);
        }
    };
    let analysis = wings_compile::check(&text);
    if analysis.diagnostics.is_empty() {
        if is_build {
            if let Err(error) = wings_compile::build(&analysis, Path::new(&arguments[3])) {
                eprintln!("{path}: build failed: {error}");
                return ExitCode::FAILURE;
            }
            println!("{}: scalar AOT artifact built", arguments[3]);
        } else if is_build_app {
            if let Err(error) = wings_compile::build_app(&analysis, Path::new(&arguments[3])) {
                eprintln!("{path}: build-app failed: {error}");
                return ExitCode::FAILURE;
            }
            println!("{}: multi-actor bundle built", arguments[3]);
        } else {
            println!("{path}: check passed");
        }
        ExitCode::SUCCESS
    } else {
        eprint!(
            "{}",
            wings_compile::render_diagnostics(path, &text, &analysis)
        );
        ExitCode::FAILURE
    }
}

fn read_source(path: &str) -> std::io::Result<String> {
    const MAX_SOURCE_BYTES: usize = 1024 * 1024;
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((MAX_SOURCE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(error) => {
            let utf8 = error.utf8_error();
            let mut bytes = error.into_bytes();
            // When a valid UTF-8 file exceeds 1 MiB and our bounded read splits
            // a multibyte code point at byte 1 MiB + 1, preserve a valid >1 MiB
            // string so the frontend reports the standard size-limit diagnostic
            // instead of a spurious invalid-UTF-8 I/O error.
            if bytes.len() > MAX_SOURCE_BYTES && utf8.error_len().is_none() {
                bytes.truncate(utf8.valid_up_to());
                while bytes.len() <= MAX_SOURCE_BYTES {
                    bytes.push(b' ');
                }
                return String::from_utf8(bytes).map_err(|err| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string())
                });
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                utf8.to_string(),
            ))
        }
    }
}
