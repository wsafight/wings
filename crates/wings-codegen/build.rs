use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/llvm/emit.cpp");
    println!("cargo:rerun-if-env-changed=LLVM_SYS_231_PREFIX");
    println!("cargo:rerun-if-env-changed=LLVM_SYS_PREFIX");
    println!("cargo:rerun-if-env-changed=LLVM_CONFIG_PATH");

    let llvm_config = env::var_os("LLVM_CONFIG_PATH")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("LLVM_SYS_231_PREFIX")
                .or_else(|| env::var_os("LLVM_SYS_PREFIX"))
                .map(|prefix| PathBuf::from(prefix).join("bin/llvm-config"))
        })
        .unwrap_or_else(|| PathBuf::from("llvm-config"));

    let cxxflags = Command::new(&llvm_config)
        .arg("--cxxflags")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();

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
