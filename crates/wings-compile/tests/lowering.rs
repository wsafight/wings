use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compile::{build, build_app, build_with_frame_limit, check, render_diagnostics};
use wings_source::{Diagnostic, Span};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-compile-lowering-test-{}-{}",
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

fn cli(arguments: &[&OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wings-compile"))
        .args(arguments)
        .output()
        .unwrap()
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn build_compiles_single_actor_language_feature_examples() {
    for example in [
        "branches.wings",
        "loops.wings",
        "comparisons.wings",
        "functions.wings",
        "bytes.wings",
        "lists.wings",
        "records.wings",
        "scalar-completions.wings",
        "self-send.wings",
        "record-loops.wings",
        "string-slicing.wings",
        "string-equality.wings",
    ] {
        let directory = Directory::new();
        let text = fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../examples")
                .join(example),
        )
        .unwrap();
        let analysis = check(&text);
        assert!(
            analysis.diagnostics.is_empty(),
            "{example}: {:?}",
            analysis.diagnostics
        );
        build(&analysis, &directory.artifact())
            .unwrap_or_else(|error| panic!("{example}: {error}"));
        assert!(directory.artifact().join("manifest.json").is_file());
    }
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn build_compiles_named_enum_variants_and_builtin_enum_constructions() {
    let directory = Directory::new();
    let source = r#"
    enum Shape {
      Point(x: int, y: int),
      Unit,
    }
    actor Enums {
      state n = 0

      on make -> int {
        let s = Shape::Point(x: 3, y: 4)
        let hit = match s {
          Shape::Point(x: a, y: b) => a + b,
          Shape::Unit => 0,
        }
        let ok: Reply<int> = Reply::Ok(hit)
        let failed: Reply<int> = Reply::Failed(ExitReason::Fault("boom"))
        let reason = ExitReason::Normal
        n += match ok {
          Reply::Ok(v) => v,
          _ => 0,
        }
        n += match failed {
          Reply::Failed(e) => 1,
          _ => 0,
        }
        n
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    build(&analysis, &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn build_compiles_unannotated_reply_failure_matched_for_its_ok_payload() {
    // `Reply::Failed` cannot infer the payload type from its own arguments,
    // and the unannotated binding leaves it unconstrained: the payload slot is
    // semantically dead, but the `Ok` arm extraction still has to join with
    // the other arms in one consistent schema.
    let directory = Directory::new();
    let source = r#"
    actor P {
      state n = 0
      on make -> int {
        let r = Reply::Failed(ExitReason::Fault("boom"))
        match r {
          Reply::Ok(v) => v,
          _ => 0,
        }
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    build(&analysis, &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn build_compiles_annotated_reply_failures_and_cross_schema_flows() {
    // Annotations and parameter types constrain the constructor through sema's
    // span-keyed resolution, while unannotated values adopt the immediate
    // fallback schema and are rebuilt when they flow into a differently shaped
    // `Reply<T>` context — including branch joins where one arm constructs an
    // unconstrained reply and the other carries a concrete `Ok` payload.
    let directory = Directory::new();
    let source = r#"
    fn unwrap_or(r: Reply<int>, fallback: int) -> int {
      match r {
        Reply::Ok(v) => v,
        _ => fallback,
      }
    }
    fn take(r: Reply<str>) -> int {
      match r {
        Reply::Ok(v) => v.len(),
        _ => 0,
      }
    }
    actor P {
      state n = 0
      state saved: Reply<int> = Reply::Failed(ExitReason::Fault("init"))
      on make -> int {
        let r: Reply<int> = Reply::Failed(ExitReason::Fault("boom"))
        let first = match r {
          Reply::Ok(v) => v + 1,
          _ => 0,
        }
        let t = Reply::Timeout
        let second = match t {
          Reply::Timeout => 1,
          Reply::Ok(v) => v,
          _ => 0,
        }
        saved = Reply::Failed(ExitReason::Killed)
        let joined = if n == 0 { Reply::Ok(5) } else { Reply::Timeout }
        let third = match joined {
          Reply::Ok(v) => v,
          _ => 0,
        }
        first + second + third + unwrap_or(r, 7) + take(Reply::Failed(ExitReason::Normal))
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    build(&analysis, &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn wildcard_parameters_emit_collision_proof_positional_metadata() {
    let directory = Directory::new();
    let source = "actor P { state n = 0 on m(_: int, _: bool) { n = 1 } }";
    build(&check(source), &directory.artifact()).unwrap();
    let manifest = fs::read_to_string(directory.artifact().join("manifest.json")).unwrap();
    assert!(manifest.contains("$arg_0"), "{manifest}");
    assert!(manifest.contains("$arg_1"), "{manifest}");
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn build_compiles_if_let_with_else_and_nullable_matches() {
    let directory = Directory::new();
    let source = r#"
    actor Opts {
      state v: int? = null
      state peer: pid<Opts>? = null

      on ping {}

      on run -> int {
        let first = if let x = v {
          x
        } else {
          -1
        }
        let second = match peer {
          null => 0,
          p => 1,
        }
        if let p = peer {
          p ! ping
        }
        v = if first < 0 { 7 } else { null }
        first + second + (v ?? 0)
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    build(&analysis, &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn build_app_compiles_exactly_thirty_two_actors() {
    let directory = Directory::new();
    let source: String = (0..32)
        .map(|index| format!("actor A{index} {{ on x {{ }} }}\n"))
        .collect();
    let analysis = check(&source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    build_app(&analysis, &directory.artifact()).unwrap();
    let bundle = fs::read_to_string(directory.artifact().join("bundle.json")).unwrap();
    assert!(
        bundle.contains("\"A0\"") && bundle.contains("\"A31\""),
        "{bundle}"
    );
}

#[test]
fn build_with_frame_limit_accepts_limits_within_range() {
    let source = "actor P { state n = 0 on t {} }";
    // Required frame sizes differ across targets (x86-64 needs 56 bytes where
    // aarch64 needs 48), and the first reported violation is not necessarily
    // the largest one, so converge on the true floor by re-probing with each
    // reported size.
    let mut floor: u32 = 1;
    for _ in 0..8 {
        let probe = Directory::new();
        match build_with_frame_limit(&check(source), &probe.artifact(), floor) {
            Ok(_) => break,
            Err(error) => {
                let required: u32 = error
                    .split("requires ")
                    .nth(1)
                    .and_then(|rest| rest.split(" bytes").next())
                    .and_then(|digits| digits.parse().ok())
                    .unwrap_or_else(|| panic!("unparseable error: {error}"));
                assert!(
                    required > floor,
                    "probe must report a larger requirement: {error}"
                );
                floor = required;
            }
        }
    }
    assert!(floor > 1, "probe must converge above the initial limit");
    for limit in [floor, wings_codegen::MAX_SCALAR_FRAME_BYTES] {
        let directory = Directory::new();
        build_with_frame_limit(&check(source), &directory.artifact(), limit)
            .unwrap_or_else(|error| panic!("limit {limit}: {error}"));
        assert!(directory.artifact().join("manifest.json").is_file());
    }
}

#[test]
fn build_with_frame_limit_reports_required_frame_size_for_tiny_valid_limits() {
    let source = "actor P { state n = 0 on t {} }";
    let directory = Directory::new();
    let error = build_with_frame_limit(&check(source), &directory.artifact(), 1).unwrap_err();
    assert!(error.contains("requires "), "{error}");
    assert!(error.contains(" bytes"), "{error}");
    assert!(error.contains("limit is 1"), "{error}");
    assert!(!directory.artifact().exists());
}

#[test]
fn cli_build_and_build_app_refuse_existing_output_paths() {
    let directory = Directory::new();
    let source_path = directory.0.join("input.wings");
    fs::write(&source_path, "actor P { state n = 0 on t {} }").unwrap();
    let file_output = directory.0.join("existing-file");
    fs::write(&file_output, "occupied").unwrap();
    let directory_output = directory.0.join("existing-dir");
    fs::create_dir(&directory_output).unwrap();
    for command in ["build", "build-app"] {
        for output in [&file_output, &directory_output] {
            let result = cli(&[
                OsStr::new(command),
                source_path.as_os_str(),
                OsStr::new("-o"),
                output.as_os_str(),
            ]);
            assert_exit(&result, 1);
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(stderr.contains("File exists"), "{command}: {stderr}");
        }
    }
    assert_eq!(fs::read_to_string(&file_output).unwrap(), "occupied");
}

#[test]
fn cli_check_reports_io_errors_for_directory_inputs() {
    let directory = Directory::new();
    let output = cli(&[OsStr::new("check"), directory.0.as_os_str()]);
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("failed to load"), "{stderr}");
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn struct_message_expansion_at_the_node_boundary_compiles() {
    let directory = Directory::new();
    let inner_fields = (0..8)
        .map(|index| format!("f{index}: int"))
        .collect::<Vec<_>>()
        .join(", ");
    let outer_fields = (0..7)
        .map(|index| format!("in{index}: Inner"))
        .collect::<Vec<_>>()
        .join(", ");
    // 7 * (1 + 8) + 1 = 64 expanded nodes: the inclusive maximum.
    let source = format!(
        "actor P {{ struct Inner {{ {inner_fields} }} struct Outer {{ {outer_fields} }} state n = 0 on m(o: Outer) {{ n = o.in0.f0 }} }}"
    );
    let analysis = check(&source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    build(&analysis, &directory.artifact()).unwrap();
}

#[test]
fn rendered_diagnostics_clamp_out_of_range_spans_and_allow_empty_input() {
    let source = "actor P { state n = 0 }";
    let mut analysis = check(source);
    assert!(render_diagnostics("input.wings", source, &analysis).is_empty());
    analysis.diagnostics = vec![
        Diagnostic::error("PAST", "beyond end", Span::new(usize::MAX, usize::MAX)),
        Diagnostic::error("EDGE", "at end", Span::new(source.len(), source.len())),
    ];
    let rendered = render_diagnostics("input.wings", source, &analysis);
    assert!(
        rendered.contains("input.wings:1:1: error[PAST]: beyond end"),
        "{rendered}"
    );
    assert!(rendered.contains("error[EDGE]: at end"), "{rendered}");
}

#[test]
fn struct_message_expansion_beyond_the_node_boundary_is_a_frontend_error() {
    let inner_fields = (0..8)
        .map(|index| format!("f{index}: int"))
        .collect::<Vec<_>>()
        .join(", ");
    let outer_fields = (0..8)
        .map(|index| format!("in{index}: Inner"))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "actor P {{ struct Inner {{ {inner_fields} }} struct Outer {{ {outer_fields} }} state n = 0 on m(o: Outer) {{ n = o.in0.f0 }} }}"
    );
    let analysis = check(&source);
    assert!(
        analysis
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "T016"),
        "{:?}",
        analysis.diagnostics
    );
}
