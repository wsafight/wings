use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn run_llvm_config(executable: &Path, argument: &str) -> Result<String, String> {
    let output = Command::new(executable)
        .arg(argument)
        .output()
        .map_err(|error| format!("run {} {argument}: {error}", executable.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} {argument} failed: {}",
            executable.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn main() {
    println!("cargo:rerun-if-changed=src/llvm/emit.cpp");
    println!("cargo:rerun-if-env-changed=LLVM_SYS_231_PREFIX");
    println!("cargo:rerun-if-env-changed=LLVM_SYS_231_STRICT_VERSIONING");
    println!("cargo:rerun-if-env-changed=DEP_LLVM_23_CONFIG_PATH");

    // `llvm-sys` exports the exact `llvm-config` it selected. Using anything
    // else here can compile the C++ shim against one LLVM version and link the
    // Rust bindings to another.
    let llvm_config = env::var_os("DEP_LLVM_23_CONFIG_PATH")
        .map(PathBuf::from)
        .expect("llvm-sys must export DEP_LLVM_23_CONFIG_PATH");
    println!("cargo:rerun-if-changed={}", llvm_config.display());

    let version = run_llvm_config(&llvm_config, "--version").expect("read LLVM version");
    if !version.trim().starts_with("23.1.") {
        panic!("Wings requires LLVM 23.1.x; found {version}");
    }
    let includedir = run_llvm_config(&llvm_config, "--includedir").expect("read LLVM include dir");
    let version_header = Path::new(includedir.trim()).join("llvm/Config/llvm-config.h");
    println!("cargo:rerun-if-changed={}", version_header.display());

    let cxxflags = run_llvm_config(&llvm_config, "--cxxflags").expect("read LLVM C++ flags");
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .file("src/llvm/emit.cpp")
        .flag("-std=c++17")
        .warnings(false);
    for flag in cxxflags.split_whitespace() {
        build.flag(flag);
    }
    build.compile("wings_llvm_emit");
}
