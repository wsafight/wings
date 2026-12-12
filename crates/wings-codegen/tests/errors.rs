#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_abi::ValueType;
use wings_artifact::BundleManifest;
use wings_codegen::{MAX_SCALAR_FRAME_BYTES, build, build_app, build_with_frame_limit};
use wings_ir::{Function, Handler, Instruction, Operation, Program};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-codegen-errors-test-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn artifact(&self) -> PathBuf {
        self.0.join("artifact")
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn int(operation: Operation) -> Instruction {
    Instruction {
        ty: ValueType::Int,
        operation,
    }
}

fn unit_function() -> Function {
    Function {
        instructions: vec![
            int(Operation::Constant(0)),
            Instruction {
                ty: ValueType::Unit,
                operation: Operation::Constant(0),
            },
        ],
        state: 0,
        reply: 1,
    }
}

fn program_named(name: &str) -> Program {
    Program {
        records: Vec::new(),
        external_actors: Vec::new(),
        name: name.into(),
        state: ValueType::Int,
        functions: Vec::new(),
        initializer: unit_function(),
        handlers: vec![Handler {
            name: "Ping".into(),
            parameters: Vec::new(),
            reply: Some(ValueType::Int),
            source_parameters: None,
            completion: None,
            function: Function {
                instructions: vec![
                    int(Operation::Constant(1)),
                    int(Operation::Constant(2)),
                    int(Operation::Binary(wings_ir::Operator::Add, 0, 1)),
                ],
                state: 2,
                reply: 2,
            },
        }],
    }
}

#[test]
fn frame_limit_of_zero_is_rejected() {
    let directory = Directory::new();
    let program = program_named("Zero");
    let error = build_with_frame_limit(&program, &directory.artifact(), 0).unwrap_err();
    assert!(error.contains("frame limit"), "unexpected error: {error}");
    assert!(!directory.artifact().exists());
}

#[test]
fn frame_limit_above_the_maximum_is_rejected() {
    let directory = Directory::new();
    let program = program_named("TooBig");
    let error = build_with_frame_limit(&program, &directory.artifact(), MAX_SCALAR_FRAME_BYTES + 1)
        .unwrap_err();
    assert!(error.contains("frame limit"), "unexpected error: {error}");
    assert!(!directory.artifact().exists());
}

#[test]
fn frame_limit_at_the_maximum_is_accepted() {
    let directory = Directory::new();
    let program = program_named("Exact");
    build_with_frame_limit(&program, &directory.artifact(), MAX_SCALAR_FRAME_BYTES).unwrap();
    assert!(directory.artifact().join("manifest.json").exists());
}

#[test]
fn bundle_with_no_actors_is_rejected() {
    let directory = Directory::new();
    let error = build_app(&[], &directory.artifact()).unwrap_err();
    assert!(error.contains("1..=32"), "unexpected error: {error}");
    assert!(!directory.artifact().exists());
}

#[test]
fn bundle_with_more_than_32_actors_is_rejected() {
    let directory = Directory::new();
    let programs: Vec<Program> = (0..33)
        .map(|index| program_named(&format!("A{index}")))
        .collect();
    let error = build_app(&programs, &directory.artifact()).unwrap_err();
    assert!(error.contains("1..=32"), "unexpected error: {error}");
    assert!(!directory.artifact().exists());
}

#[test]
fn bundle_entry_prefers_the_main_actor() {
    let directory = Directory::new();
    let programs = vec![program_named("Worker"), program_named("Main")];
    build_app(&programs, &directory.artifact()).unwrap();
    let bundle = BundleManifest::read(&directory.artifact()).unwrap();
    assert_eq!(bundle.entry, "Main");
    assert_eq!(bundle.actors.len(), 2);
}

#[test]
fn bundle_entry_falls_back_to_the_last_actor_without_main() {
    let directory = Directory::new();
    let programs = vec![program_named("First"), program_named("Last")];
    build_app(&programs, &directory.artifact()).unwrap();
    let bundle = BundleManifest::read(&directory.artifact()).unwrap();
    assert_eq!(bundle.entry, "Last");
}

#[test]
fn single_actor_bundle_uses_its_only_actor_as_entry() {
    let directory = Directory::new();
    let programs = vec![program_named("Solo")];
    build_app(&programs, &directory.artifact()).unwrap();
    let bundle = BundleManifest::read(&directory.artifact()).unwrap();
    assert_eq!(bundle.entry, "Solo");
}

#[test]
fn building_into_an_existing_directory_fails() {
    let directory = Directory::new();
    fs::create_dir(directory.artifact()).unwrap();
    let program = program_named("Exists");
    assert!(build(&program, &directory.artifact()).is_err());
}
