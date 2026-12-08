use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compile::{build, build_app, build_with_frame_limit, check, render_diagnostics};
use wings_source::{Diagnostic, Span};

const SOURCE: &str =
    "actor Counter { state count = 0; on inc(by: int) -> int { count += by; count } }";
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-compile-test-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn source(&self, source: &str) -> PathBuf {
        let path = self.0.join("input source.wings");
        fs::write(&path, source).unwrap();
        path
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

#[test]
fn check_accepts_the_repository_counter_without_diagnostics() {
    let source = include_str!("../../../examples/counter.wings");
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    assert_eq!(analysis.parsed.program.actors[0].handlers.len(), 5);
    assert!(render_diagnostics("counter.wings", source, &analysis).is_empty());
}

#[test]
fn build_lowers_explicitly_discarded_requests_in_unit_blocks() {
    let directory = Directory::new();
    let analysis = check(
        r#"
        actor Requests {
            on start(ready: bool, retry: bool) {
                if ready {
                    self.ask(work, timeout: 10ms, then: done);
                } else if retry {
                    self.ask(work, timeout: 10ms, then: done);
                } else if !ready {
                    self.ask(work, timeout: 10ms, then: done);
                }
            }
            on directly { self.ask(work, timeout: 10ms, then: done); }
            on work -> int { 2 }
            on reply done(_: req, _: Reply<int>) {}
            on choose(ready: bool, retry: bool) -> int {
                if ready { 1 } else if retry { 2 } else { 3 }
            }
        }
        "#,
    );
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    build(&analysis, &directory.artifact()).unwrap();
}

#[test]
fn rendered_diagnostics_include_one_based_utf16_positions_codes_and_paths() {
    let source = "// 😀é\nactor P { state count: int = false }";
    let mut analysis = check(source);
    analysis.diagnostics = vec![
        Diagnostic::error(
            "TEST",
            "after emoji",
            Span::new("// 😀".len(), "// 😀".len()),
        ),
        Diagnostic::error(
            "NEXT",
            "second line",
            Span::new(source.find("actor").unwrap(), source.find("actor").unwrap()),
        ),
    ];
    assert_eq!(
        render_diagnostics("dir/input.wings", source, &analysis),
        "dir/input.wings:1:6: error[TEST]: after emoji\ndir/input.wings:2:1: error[NEXT]: second line\n"
    );
}

#[test]
fn build_does_not_emit_files_when_frontend_reports_errors() {
    let directory = Directory::new();
    let too_many_states = "actor P { state s1 = 0; state s2 = 0; state s3 = 0; state s4 = 0; state s5 = 0; state s6 = 0; state s7 = 0; state s8 = 0; state s9 = 0 }";
    let error = build(&check(too_many_states), &directory.artifact()).unwrap_err();
    assert!(error.contains("diagnostic-free"), "{error}");
    assert!(!directory.artifact().exists());
}

#[test]
fn public_build_reports_lowering_only_rejections() {
    let directory = Directory::new();
    for source in [
        "",
        "actor A { state count = 0 } actor B { state count = 0 }",
    ] {
        assert!(check(source).diagnostics.is_empty());
        assert!(
            build(&check(source), &directory.artifact())
                .unwrap_err()
                .contains("exactly one actor")
        );
        assert!(!directory.artifact().exists());
    }
}

#[test]
fn public_build_propagates_backend_frame_limit_rejections() {
    let directory = Directory::new();
    for limit in [0, wings_codegen::MAX_SCALAR_FRAME_BYTES + 1, u32::MAX] {
        assert!(
            build_with_frame_limit(&check(SOURCE), &directory.artifact(), limit)
                .unwrap_err()
                .contains("frame limit must be within")
        );
        assert!(!directory.artifact().exists());
    }
}

#[test]
fn cli_help_succeeds_without_reading_source() {
    for option in ["--help", "-h"] {
        let output = cli(&[OsStr::new(option)]);
        assert_exit(&output, 0);
        assert!(String::from_utf8_lossy(&output.stdout).contains("Usage: wings-compile"));
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn cli_rejects_invalid_argument_shapes_with_exit_code_two() {
    for arguments in [
        &[][..],
        &[OsStr::new("check")],
        &[OsStr::new("check"), OsStr::new("a"), OsStr::new("b")],
        &[OsStr::new("build"), OsStr::new("a")],
        &[
            OsStr::new("build"),
            OsStr::new("a"),
            OsStr::new("--out"),
            OsStr::new("b"),
        ],
        &[OsStr::new("--help"), OsStr::new("extra")],
    ] {
        let output = cli(arguments);
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Usage: wings-compile"));
    }
}

#[test]
fn cli_check_accepts_valid_source_and_reports_diagnostics_with_exit_code_one() {
    let directory = Directory::new();
    let valid = directory.source(SOURCE);
    let output = cli(&[OsStr::new("check"), valid.as_os_str()]);
    assert_exit(&output, 0);
    assert!(String::from_utf8_lossy(&output.stdout).contains("check passed"));
    assert!(output.stderr.is_empty());

    let invalid = directory.source("actor P { state count: int = false }");
    let output = cli(&[OsStr::new("check"), invalid.as_os_str()]);
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("error[T005]"));
}

#[test]
fn cli_reports_missing_and_non_utf8_files_with_exit_code_two() {
    let directory = Directory::new();
    let missing = directory.0.join("missing.wings");
    let output = cli(&[OsStr::new("check"), missing.as_os_str()]);
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());

    let invalid_utf8 = directory.0.join("invalid.wings");
    fs::write(&invalid_utf8, [0xff]).unwrap();
    assert_exit(&cli(&[OsStr::new("check"), invalid_utf8.as_os_str()]), 2);
}

#[cfg(unix)]
#[test]
fn cli_accepts_non_utf8_argv_without_panicking() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let path = OsString::from_vec(b"missing-\xff.wings".to_vec());
    let output = cli(&[OsStr::new("check"), &path]);
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing-"));
}

#[test]
fn cli_rejects_sources_above_the_frontend_size_limit() {
    let directory = Directory::new();
    let source = directory.source(&" ".repeat(1024 * 1024 + 1));
    let output = cli(&[OsStr::new("check"), source.as_os_str()]);
    assert_exit(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("1 MiB frontend limit"));
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn cli_build_emits_a_complete_artifact_and_refuses_to_replace_it() {
    let directory = Directory::new();
    let source = directory.source(SOURCE);
    let artifact = directory.artifact();
    let arguments = [
        OsStr::new("build"),
        source.as_os_str(),
        OsStr::new("-o"),
        artifact.as_os_str(),
    ];
    let output = cli(&arguments);
    assert_exit(&output, 0);
    assert!(String::from_utf8_lossy(&output.stdout).contains("scalar AOT artifact built"));
    let manifest = fs::read(artifact.join("manifest.json")).unwrap();
    assert!(!manifest.is_empty());
    assert!(artifact.join("program.o").is_file());
    let output = cli(&arguments);
    assert_exit(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("create new artifact directory"));
    assert_eq!(fs::read(artifact.join("manifest.json")).unwrap(), manifest);
}

#[test]
fn cli_build_reports_lowering_errors_without_creating_output() {
    let directory = Directory::new();
    let source = directory.source("actor A { state count = 0 } actor B { state count = 0 }");
    let artifact = directory.artifact();
    let output = cli(&[
        OsStr::new("build"),
        source.as_os_str(),
        OsStr::new("-o"),
        artifact.as_os_str(),
    ]);
    assert_exit(&output, 1);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("build failed: scalar AOT requires exactly one actor")
    );
    assert!(!artifact.exists());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn cli_build_does_not_invoke_external_cc_linker() {
    let directory = Directory::new();
    let source = directory.source(SOURCE);
    let artifact = directory.artifact();
    let output = Command::new(env!("CARGO_BIN_EXE_wings-compile"))
        .args([
            OsStr::new("build"),
            source.as_os_str(),
            OsStr::new("-o"),
            artifact.as_os_str(),
        ])
        .env("CC", directory.0.join("missing-linker"))
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(artifact.join("manifest.json").is_file());
    assert!(artifact.join("program.o").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn v2_ergonomic_features_build_cleanly() {
    let directory = Directory::new();
    let showcase = r#"
    actor Showcase {
      struct Meta { tag: str, score: int }
      struct Card { meta: Meta, active: bool }

      state total = 0
      state label = "boot"
      state card = Card { meta: Meta { tag: "v2", score: 10 }, active: true }
      state history: [int] = []

      fn add_scaled(base: int, factor: int) -> int => base + factor * 2

      fn sum_list(xs: [int]) -> int {
        let acc = 0
        for item in xs {
          acc += item
        }
        acc
      }

      on run_all(limit: int) -> str {
        for i in 1..=limit {
          if i % 2 == 0 {
            total += i
          } else if i == 3 {
            history = [i, ..history]
          }
        }
        let piped = total |> add_scaled(5)
        card.meta.score += piped
        let updated = Card { active: !card.active, ..card }
        card = updated
        let head_bonus = match history {
          [] => 0,
          [h, ..rest] => h + sum_list(rest),
        }
        let raw = b"ok\x21"
        let ok = (false && (1 / 0 == 0)) || (true || (1 / 0 == 1))
        label = f"{card.meta.tag}:{card.meta.score + head_bonus}:{ok}:{raw.len()}"
        label
      }
    }
    "#;
    build(&check(showcase), &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn multi_actor_bundle_and_recursive_functions_build_via_cli() {
    let directory = Directory::new();
    let app_source = include_str!("../../../examples/multi-actor-app.wings");
    let source = directory.source(app_source);
    let bundle = directory.artifact();
    let output = cli(&[
        OsStr::new("build-app"),
        source.as_os_str(),
        OsStr::new("-o"),
        bundle.as_os_str(),
    ]);
    assert_exit(&output, 0);
    assert!(bundle.join("bundle.json").is_file());
    assert!(bundle.join("program.o").is_file());
    assert!(!bundle.join("actors").exists());
    let manifest = fs::read_to_string(bundle.join("bundle.json")).unwrap();
    assert!(manifest.contains("\"Worker\"") && manifest.contains("\"Main\""));
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn hostcall_builtin_compiles_to_aot_artifact() {
    let directory = Directory::new();
    let source = r#"
    actor ClockClient {
      on now() -> bytes {
        hostcall("clock.now_ms", b"", 1000)
      }
    }
    "#;
    build(&check(source), &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}

// ---------------------------------------------------------------------------
// Frontend robustness and diagnostic surface tests.
// ---------------------------------------------------------------------------

#[test]
fn check_reports_diagnostics_for_invalid_programs_without_panicking() {
    for (source, code) in [
        ("actor P { state count: int = false }", "T005"),
        (
            "actor P { state n = 0 on t -> int { unknown_variable } }",
            "T006",
        ),
        ("actor P { state n = 0 on t -> int { 1 + true } }", "T005"),
        ("actor P { state n = 0 on t { let x: str = 1 } }", "T005"),
        ("actor P { state n = 0 on t { n = \"wrong\" } }", "T005"),
    ] {
        let analysis = check(source);
        assert!(
            analysis
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == code),
            "expected diagnostic {code} for {source:?}, got {:?}",
            analysis.diagnostics
        );
        let rendered = render_diagnostics("input.wings", source, &analysis);
        assert!(rendered.contains("error["), "{rendered}");
    }
}

#[test]
fn check_reports_syntax_errors_for_truncated_and_garbled_sources() {
    for source in [
        "actor P {",
        "not valid wings source at all",
        "actor",
        "actor P { state = 0 }",
        "actor P { on t( {",
        "actor P { state n = 0 on t -> int { (1 } }",
    ] {
        let analysis = check(source);
        assert!(
            !analysis.diagnostics.is_empty(),
            "expected diagnostics for {source:?}"
        );
        let rendered = render_diagnostics("input.wings", source, &analysis);
        assert!(rendered.contains("input.wings"), "{rendered}");
    }
}

#[test]
fn check_enforces_frontend_limits_without_crashing() {
    // Deep nesting beyond the 64-level parser limit produces diagnostics
    // instead of a stack overflow.
    let nested = format!("{}1{}", "(".repeat(500), ")".repeat(500));
    let source = format!("actor P {{ state n = 0 on t -> int {{ {nested} }} }}");
    let analysis = check(&source);
    assert!(!analysis.diagnostics.is_empty());

    // Long flat operator chains stay within frontend node limits and compile.
    let chain = std::iter::repeat_n("1", 64).collect::<Vec<_>>().join(" + ");
    let source = format!("actor P {{ state n = 0 on t -> int {{ {chain} }} }}");
    assert!(check(&source).diagnostics.is_empty());

    // Handlers beyond the 64-parameter limit are rejected.
    let wide = format!(
        "actor P {{ state n = 0 on wide({}) {{ }} }}",
        (0..65)
            .map(|index| format!("a{index}: int"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let analysis = check(&wide);
    assert!(
        analysis
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "T016"),
        "{:?}",
        analysis.diagnostics
    );

    // Exactly 64 parameters remain accepted.
    let wide = format!(
        "actor P {{ state n = 0 on wide({}) {{ n = a0 }} }}",
        (0..64)
            .map(|index| format!("a{index}: int"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert!(check(&wide).diagnostics.is_empty());
}

#[test]
fn check_accepts_every_language_feature_example() {
    for example in [
        "branches.wings",
        "loops.wings",
        "comparisons.wings",
        "functions.wings",
        "bytes.wings",
        "lists.wings",
        "string-values.wings",
        "records.wings",
        "scalar-completions.wings",
        "self-send.wings",
        "multi-actor-app.wings",
        "session-service.wings",
        "named-records.wings",
        "record-loops.wings",
        "string-slicing.wings",
        "showcase.wings",
        "string-equality.wings",
    ] {
        let example_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples")
            .join(example);
        let text = fs::read_to_string(&example_path)
            .unwrap_or_else(|error| panic!("missing example {}: {error}", example_path.display()));
        let analysis = check(&text);
        assert!(
            analysis.diagnostics.is_empty(),
            "{example}: {:?}",
            analysis.diagnostics
        );
    }
}

#[test]
fn build_app_reports_lowering_failures_without_invoking_codegen() {
    let directory = Directory::new();
    assert!(
        build_app(&check(""), &directory.artifact())
            .unwrap_err()
            .contains("1..=32 actors")
    );
    let actors: String = (0..33)
        .map(|index| format!("actor A{index} {{ on x {{ }} }}\n"))
        .collect();
    assert!(
        build_app(&check(&actors), &directory.artifact())
            .unwrap_err()
            .contains("1..=32 actors")
    );
    let dirty = check("actor P { state count: int = false }");
    assert!(
        dirty
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "T005")
    );
    assert!(
        build_app(&dirty, &directory.artifact())
            .unwrap_err()
            .contains("diagnostic-free")
    );
    assert!(!directory.artifact().exists());
}

#[test]
fn build_refuses_dirty_analyses_before_creating_output() {
    let directory = Directory::new();
    for source in [
        "actor P { state count: int = false }",
        "actor P { state n = 0 on t -> int { unknown_variable } }",
        "actor P { state n = 0 on t { n = \"wrong\" } }",
    ] {
        let error = build(&check(source), &directory.artifact()).unwrap_err();
        assert!(error.contains("diagnostic-free"), "{error}");
        assert!(!directory.artifact().exists());
    }
}

#[test]
fn check_accepts_nullable_pid_state_and_messaging_matrix() {
    let source = r#"
    actor Matrix {
      state count = 0
      state peer: pid<Matrix>? = null

      fn twice(v: int) -> int => v + v
      fn is_even(v: int) -> bool => if v == 0 { true } else { !is_even(v - 1) }

      on add(v: int) { count += v }
      on reply done(id: req, res: Reply<int>) {
        match res {
          Reply::Ok(value) => { count += value }
          _ => {}
        }
      }

      on boot -> int {
        let child = spawn(Matrix)
        peer = child
        child.monitor(on_down)
        child ! add(1)
        child.send_after(100, add(2))
        let pending = child.ask(twice_it(21), timeout: 1000, then: done)
        pending.cancel()
        let matches = match count {
          0 => 1,
          _ => 2,
        }
        count += twice(matches)
        count
      }

      on twice_it(v: int) -> int { twice(v) }
      on on_down(dead: pid, reason: ExitReason) {
        count = match reason {
          ExitReason::Normal => 0,
          _ => 1,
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
}

#[test]
fn cli_check_reports_specific_error_positions_for_multiline_sources() {
    let directory = Directory::new();
    let source =
        directory.source("actor P {\n  state n = 0\n  on t -> int {\n    n + \"x\"\n  }\n}\n");
    let output = cli(&[OsStr::new("check"), source.as_os_str()]);
    assert_exit(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("error[T005]"), "{stderr}");
    // The offending expression is on line 4.
    assert!(stderr.contains(":4:"), "{stderr}");
}

#[test]
fn build_compiles_wide_interpolated_string_and_loop_append() {
    let directory = Directory::new();
    let source = r#"
    actor Formatter {
      state saved = ""

      on wide(a: int, b: bool, c: str) -> str {
        let s = f"0:{a}|1:{b}|2:{c}|3:{a}|4:{b}|5:{c}|6:{a}|7:{b}|8:{c}|9:{a}"
        let i = 0
        while i < 8 {
          s = f"{s}+{i}"
          i += 1
        }
        saved = s
        s
      }
    }
    "#;
    build(&check(source), &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}

#[test]
fn build_compiles_shrink_wrapped_shadow_frames_across_fast_branches_loops_and_recursion() {
    let directory = Directory::new();
    let source = r#"
    struct Pair {
      head: str
      count: int
    }

    actor ShrinkWrap {
      state memo = "seed"
      state hits = 0

      fn walk(acc: str, n: int) -> str {
        if n <= 0 {
          acc
        } else {
          walk(f"{acc}.{n}", n - 1)
        }
      }

      on probe(fast: bool, rounds: int) -> Pair {
        if fast {
          hits += 1
          Pair { head: memo, count: hits }
        } else {
          let cur = walk(memo, rounds)
          let i = 0
          while i < rounds {
            cur = f"{cur}!{i}"
            i += 1
          }
          memo = cur
          hits += rounds
          Pair { head: cur, count: hits }
        }
      }
    }
    "#;
    let artifact = directory.artifact();
    build(&check(source), &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn fail_never_type_builds_in_value_branches_and_match() {
    let directory = Directory::new();
    let source = r#"
    actor FailDemo {
      state n = 0

      fn guard(x: int) -> str {
        if x < 0 {
          fail("negative")
        } else {
          f"ok:{x}"
        }
      }

      on step(x: int) -> str {
        let v = match x {
          0 => fail("zero"),
          1 => "one",
          _ => guard(x),
        }
        n += x
        v
      }

      on bare_fail -> int {
        fail()
      }
    }
    "#;
    let artifact = directory.artifact();
    build(&check(source), &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn enum_state_messages_and_exhaustive_match_build_cleanly() {
    let directory = Directory::new();
    let source = r#"
    enum WorkerState {
      Idle,
      Busy(started_at: int),
      Failed(reason: str),
    }

    actor EnumWorker {
      state status: WorkerState = WorkerState::Idle

      on start(ts: int) -> str {
        status = WorkerState::Busy(started_at: ts)
        match status {
          WorkerState::Idle => "idle",
          WorkerState::Busy(started_at: t) => f"busy:{t}",
          WorkerState::Failed(msg) => f"err:{msg}",
        }
      }

      on mark_failed(msg: str) -> WorkerState {
        status = WorkerState::Failed(msg)
        status
      }

      on reset {
        status = WorkerState::Idle
      }
    }
    "#;
    let artifact = directory.artifact();
    build(&check(source), &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn optional_types_if_let_and_coalesce_build_cleanly() {
    let directory = Directory::new();
    let source = r#"
    actor OptDemo {
      state peer: pid<OptDemo>? = null
      state memo: str? = null
      state count: int? = null

      on ping {}

      on run(flag: bool) -> str {
        let v: int? = if flag { 10 } else { null }
        let n = v ?? count ?? 1
        if let p = peer {
          p ! ping
        }
        let s = memo ?? f"n={n}"
        match memo {
          null => s,
          prev => f"{prev}/{s}",
        }
      }
    }
    "#;
    let artifact = directory.artifact();
    build(&check(source), &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn optional_coercion_survives_field_assignment_and_positional_structs() {
    let directory = Directory::new();
    let source = r#"
    struct Inner { value: int? }
    struct Outer { inner: Inner, peer: pid<P>? }

    actor P {
      state inner: Inner = Inner(null)
      state outer: Outer = Outer(Inner(null), null)
      state count: int = 0

      on ping {}

      on set(v: int, peer: pid<P>) {
        inner.value = v
        outer.inner.value = v
        outer.peer = peer
        count += v
      }

      on replace(v: int) {
        inner = Inner(v)
      }

      on read -> int? { outer.inner.value }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    build(&analysis, &directory.artifact()).unwrap();
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
#[test]
fn session_service_with_typed_reply_and_exit_reason_builds_bundle() {
    let directory = Directory::new();
    let app_source = include_str!("../../../examples/session-service.wings");
    let source = directory.source(app_source);
    let bundle = directory.artifact();
    let output = cli(&[
        OsStr::new("build-app"),
        source.as_os_str(),
        OsStr::new("-o"),
        bundle.as_os_str(),
    ]);
    assert_exit(&output, 0);
    assert!(bundle.join("bundle.json").is_file());
}

#[test]
fn nested_enum_and_literal_match_patterns_compile_cleanly() {
    let directory = Directory::new();
    let source = r#"
    enum Inner {
      Val(int),
      None,
    }
    enum Outer {
      Wrap(Inner),
      Pair(code: int, inner: Inner),
      Empty,
    }
    actor Matcher {
      on eval(x: Outer) -> int {
        match x {
          Outer::Wrap(Inner::Val(0)) => 100,
          Outer::Wrap(Inner::Val(n)) => n + 1,
          Outer::Wrap(Inner::None) => -1,
          Outer::Pair(code: 42, inner: Inner::Val(v)) => v * 2,
          Outer::Pair(code: c, inner: _) => c,
          Outer::Empty => 0,
        }
      }
      on reply on_done(id: req, res: Reply<Inner>) {
        let _ = match res {
          Reply::Ok(Inner::Val(n)) => n,
          Reply::Ok(Inner::None) => 0,
          Reply::Failed(ExitReason::Fault(_)) => -2,
          _ => -1,
        }
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "diagnostics: {:?}",
        analysis.diagnostics
    );
    let artifact = directory.artifact();
    build(&analysis, &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[test]
fn generic_immutable_lists_compile_for_scalars_refs_structs_enums_optionals_and_nested() {
    let directory = Directory::new();
    let source = r#"
    struct Item { id: int, label: str }
    enum Tag { Num(int), Text(str) }

    fn count_strs(xs: [str]) -> int {
      let n = 0
      for s in xs {
        n += s.len()
      }
      n
    }

    fn sum_matrix(rows: [[int]]) -> int {
      let total = 0
      for row in rows {
        for v in row {
          total += v
        }
      }
      total
    }

    actor GenericLists {
      state words: [str] = []
      state items: [Item] = []
      state tags: [Tag] = []
      state flags: [bool] = [true, false]
      state matrix: [[int]] = [[1, 2], [3, 4]]
      state opts: [int?] = [null, 10, 20]

      on add_word(w: str) -> int {
        words = words.push(w)
        gc()
        match words {
          [] => 0,
          [h, ..t] => h.len() + count_strs(t),
        }
      }

      on add_item(id: int, label: str) -> str {
        items = [Item { id, label }, ..items]
        tags = tags.push(Tag::Text(label))
        gc()
        items.head().label
      }

      on eval_all -> int {
        let f_count = 0
        for b in flags {
          if b { f_count += 1 }
        }
        let opt_sum = 0
        for o in opts {
          opt_sum += o ?? 0
        }
        let tag_sum = 0
        for t in tags {
          tag_sum += match t {
            Tag::Num(n) => n,
            Tag::Text(s) => s.len(),
          }
        }
        gc()
        f_count + opt_sum + tag_sum + sum_matrix(matrix)
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "diagnostics: {:?}",
        analysis.diagnostics
    );
    let artifact = directory.artifact();
    build(&analysis, &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}
