use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "wings-compile-modules-{}-{}",
            std::process::id(),
            id
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_cli(args: &[&OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wings-compile"))
        .args(args)
        .output()
        .expect("run wings-compile")
}

#[test]
fn cli_check_and_build_app_succeed_across_multiple_files() {
    let dir = TempDir::new();
    let types_path = dir.0.join("types.wings");
    let worker_path = dir.0.join("worker.wings");
    let main_path = dir.0.join("main.wings");
    let bundle_dir = dir.0.join("bundle");

    fs::write(
        &types_path,
        r#"
pub struct Job { id: int, weight: int }
pub enum Outcome { Done(int), Skipped }
"#,
    )
    .unwrap();
    fs::write(
        &worker_path,
        r#"
import "./types" { Job, Outcome }

pub actor Worker {
    on run(job: Job) -> Outcome {
        if job.weight > 0 {
            Outcome::Done(job.id + job.weight)
        } else {
            Outcome::Skipped
        }
    }
}
"#,
    )
    .unwrap();
    fs::write(
        &main_path,
        r#"
import "./types" { Job, Outcome }
import "./worker" { Worker }

actor Coordinator {
    state worker: pid<Worker>? = null
    state total: int = 0

    on start {
        worker = spawn(Worker)
    }

    on submit(id: int, weight: int) {
        if let w = worker {
            let _ = w.ask(run(Job { id: id, weight: weight }), timeout: 1000, then: on_done)
        }
    }

    on reply on_done(id: req, res: Reply<Outcome>) {
        match res {
            Reply::Ok(outcome) => {
                match outcome {
                    Outcome::Done(score) => {
                        total = total + score
                    }
                    Outcome::Skipped => {}
                }
            }
            _ => {}
        }
    }

    on read -> int => total
}
"#,
    )
    .unwrap();

    let check_out = run_cli(&[OsStr::new("check"), main_path.as_os_str()]);
    assert!(
        check_out.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&check_out.stderr)
    );

    let build_out = run_cli(&[
        OsStr::new("build-app"),
        main_path.as_os_str(),
        OsStr::new("-o"),
        bundle_dir.as_os_str(),
    ]);
    assert!(
        build_out.status.success(),
        "build-app failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );

    let bundle_json = fs::read_to_string(bundle_dir.join("bundle.json")).expect("read bundle.json");
    assert!(bundle_json.contains("\"Worker\""), "{bundle_json}");
    assert!(bundle_json.contains("\"Coordinator\""), "{bundle_json}");
}

#[test]
fn cli_check_reports_private_import_with_file_and_code() {
    let dir = TempDir::new();
    let types_path = dir.0.join("types.wings");
    let main_path = dir.0.join("main.wings");

    fs::write(&types_path, "struct Hidden { x: int }\n").unwrap();
    fs::write(
        &main_path,
        "import \"./types\" { Hidden }\nactor Main { on ping { } }\n",
    )
    .unwrap();

    let out = run_cli(&[OsStr::new("check"), main_path.as_os_str()]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error[M005]"), "{stderr}");
    assert!(stderr.contains("Hidden"), "{stderr}");
}

#[test]
fn cli_build_app_compiles_imported_top_level_pub_fn() {
    let dir = TempDir::new();
    let math_path = dir.0.join("math.wings");
    let main_path = dir.0.join("main.wings");
    let bundle_dir = dir.0.join("bundle");

    fs::write(
        &math_path,
        r#"
fn scale(x: int) -> int => x * 3

pub fn score(a: int, b: int) -> int => scale(a) + b
"#,
    )
    .unwrap();
    fs::write(
        &main_path,
        r#"
import "./math" { score }

actor Scorer {
    state total: int = 0

    on add(a: int, b: int) -> int {
        total = total + score(a, b)
        total
    }
}
"#,
    )
    .unwrap();

    let out = run_cli(&[
        OsStr::new("build-app"),
        main_path.as_os_str(),
        OsStr::new("-o"),
        bundle_dir.as_os_str(),
    ]);
    assert!(
        out.status.success(),
        "build-app failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bundle_json = fs::read_to_string(bundle_dir.join("bundle.json")).expect("read bundle.json");
    assert!(bundle_json.contains("\"Scorer\""), "{bundle_json}");
}

#[test]
fn check_file_reports_missing_imports_and_import_cycles() {
    let dir = TempDir::new();
    let missing_path = dir.0.join("missing-import.wings");
    fs::write(
        &missing_path,
        "import \"./nope\" { Thing }\nactor M { on ping { } }\n",
    )
    .unwrap();
    let result = wings_compile::check_file(&missing_path);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|entry| entry.diagnostic.code == "M002"),
        "{:?}",
        result.diagnostics
    );
    let rendered = wings_compile::render_module_diagnostics(&result);
    assert!(
        rendered.contains("missing-import.wings:1:8: error[M002]"),
        "{rendered}"
    );

    let cycle_a = dir.0.join("cyca.wings");
    let cycle_b = dir.0.join("cycb.wings");
    fs::write(
        &cycle_a,
        "import \"./cycb\" { B }\npub actor A { on ping { } }\n",
    )
    .unwrap();
    fs::write(
        &cycle_b,
        "import \"./cyca\" { A }\npub actor B { on ping { } }\n",
    )
    .unwrap();
    let result = wings_compile::check_file(&cycle_a);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|entry| entry.diagnostic.code == "M003"),
        "{:?}",
        result.diagnostics
    );
    let rendered = wings_compile::render_module_diagnostics(&result);
    assert!(rendered.contains("error[M003]"), "{rendered}");
    assert!(rendered.contains("cycb.wings"), "{rendered}");
}

#[test]
fn check_file_accepts_clean_multi_file_programs_and_renders_no_diagnostics() {
    let dir = TempDir::new();
    let types_path = dir.0.join("types.wings");
    let main_path = dir.0.join("main.wings");
    fs::write(&types_path, "pub struct Job { id: int }\n").unwrap();
    fs::write(
        &main_path,
        "import \"./types\" { Job }\nactor M { on run(job: Job) -> int { job.id } }\n",
    )
    .unwrap();
    let result = wings_compile::check_file(&main_path);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    assert!(result.sources.contains_key(&result.entry));
    assert!(result.analysis.is_some());
    assert!(wings_compile::render_module_diagnostics(&result).is_empty());
}

#[test]
fn check_file_reports_unreadable_and_missing_entries_without_analysis() {
    let dir = TempDir::new();
    let missing = dir.0.join("no-such-file.wings");
    let result = wings_compile::check_file(&missing);
    assert!(!result.sources.contains_key(&result.entry));
    assert!(result.analysis.is_none() || !result.diagnostics.is_empty());
}
