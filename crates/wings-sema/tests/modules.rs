use std::collections::HashMap;
use std::path::{Path, PathBuf};

use wings_sema::{ModuleAnalysis, analyze_file_with};

fn analyze_virtual(entry: &str, files: &[(&str, &str)]) -> ModuleAnalysis {
    let map: HashMap<PathBuf, String> = files
        .iter()
        .map(|(path, content)| (PathBuf::from(path), (*content).to_string()))
        .collect();
    analyze_file_with(Path::new(entry), |path| {
        map.get(path)
            .cloned()
            .ok_or_else(|| format!("file not found: {}", path.display()))
    })
}

#[test]
fn multi_file_import_of_pub_struct_enum_and_actor_succeeds() {
    let result = analyze_virtual(
        "app/main.wings",
        &[
            (
                "app/types.wings",
                r#"
pub struct Item { id: int, name: str }
pub enum Status { Ready(Item), Empty }
struct PrivateHelper { secret: int }
"#,
            ),
            (
                "app/worker.wings",
                r#"
import "./types" { Item, Status }

pub actor Worker {
    on lookup(id: int) -> Status {
        if id > 0 {
            Status::Ready(Item { id: id, name: "ok" })
        } else {
            Status::Empty
        }
    }
}
"#,
            ),
            (
                "app/main.wings",
                r#"
import "./types" { Status }
import "./worker" { Worker }

actor Main {
    state worker: pid<Worker>? = null

    on start {
        worker = spawn(Worker)
    }

    on check(id: int) {
        if let w = worker {
            let _ = w.ask(lookup(id), timeout: 1000, then: on_lookup)
        }
    }

    on reply on_lookup(id: req, res: Reply<Status>) {
        match res {
            Reply::Ok(status) => {
                match status {
                    Status::Ready(item) => {
                        let _ = item.id
                    }
                    Status::Empty => {}
                }
            }
            _ => {}
        }
    }
}
"#,
            ),
        ],
    );

    assert!(result.is_ok(), "diagnostics: {:?}", result.diagnostics);
    let analysis = result.analysis.expect("merged analysis");
    assert_eq!(analysis.parsed.program.actors.len(), 2);
    assert_eq!(analysis.parsed.program.structs.len(), 2);
    assert_eq!(analysis.parsed.program.enums.len(), 1);
}

#[test]
fn importing_private_item_reports_m005() {
    let result = analyze_virtual(
        "main.wings",
        &[
            ("types.wings", "struct Secret { x: int }"),
            (
                "main.wings",
                r#"
import "./types" { Secret }
actor Main { on run { } }
"#,
            ),
        ],
    );
    assert!(!result.is_ok());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M005" && d.diagnostic.message.contains("Secret")),
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn importing_missing_item_reports_m004() {
    let result = analyze_virtual(
        "main.wings",
        &[
            ("types.wings", "pub struct Present { x: int }"),
            (
                "main.wings",
                r#"
import "./types" { Missing }
actor Main { on run { } }
"#,
            ),
        ],
    );
    assert!(!result.is_ok());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M004" && d.diagnostic.message.contains("Missing")),
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn missing_module_file_reports_m002() {
    let result = analyze_virtual(
        "main.wings",
        &[(
            "main.wings",
            r#"
import "./does_not_exist" { Foo }
actor Main { on run { } }
"#,
        )],
    );
    assert!(!result.is_ok());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M002"),
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn circular_module_imports_report_m003() {
    let result = analyze_virtual(
        "a.wings",
        &[
            (
                "a.wings",
                r#"
import "./b" { B }
pub struct A { x: int }
"#,
            ),
            (
                "b.wings",
                r#"
import "./a" { A }
pub struct B { y: int }
"#,
            ),
        ],
    );
    assert!(!result.is_ok());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M003"),
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn unimported_items_are_not_visible_across_modules() {
    let result = analyze_virtual(
        "main.wings",
        &[
            (
                "types.wings",
                r#"
pub struct Allowed { x: int }
pub struct Hidden { y: int }
"#,
            ),
            (
                "main.wings",
                r#"
import "./types" { Allowed }
actor Main {
    on run -> int {
        let a = Allowed { x: 1 }
        let h = Hidden { y: 2 }
        a.x + h.y
    }
}
"#,
            ),
        ],
    );
    assert!(!result.is_ok());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.path == Path::new("main.wings") && d.diagnostic.message.contains("Hidden")),
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn transitive_layout_dependencies_do_not_become_imported_names() {
    let files = [
        (
            "types.wings",
            "struct Hidden { value: int }\npub struct Visible { hidden: Hidden }\n",
        ),
        (
            "main.wings",
            r#"
import "./types" { Visible }

fn leak() -> int {
    let h = Hidden { value: 1 };
    h.value
}

actor P {
    state visible: Visible = Visible { hidden: Hidden { value: 0 } }
    on read -> int { leak() }
}
"#,
        ),
    ];
    let result = analyze_virtual("main.wings", &files);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.path == Path::new("main.wings")
                && d.diagnostic.code == "T002"
                && d.diagnostic.message.contains("Hidden")),
        "diagnostics: {:?}",
        result.diagnostics
    );

    let valid = analyze_virtual(
        "main.wings",
        &[
            files[0],
            (
                "main.wings",
                r#"
import "./types" { Visible }
actor P {
    on read(v: Visible) -> int { v.hidden.value }
}
"#,
            ),
        ],
    );
    assert!(valid.is_ok(), "diagnostics: {:?}", valid.diagnostics);
}

#[test]
fn duplicate_import_and_local_conflict_report_m006_and_m007() {
    let dup = analyze_virtual(
        "main.wings",
        &[
            ("types.wings", "pub struct Foo { x: int }"),
            (
                "main.wings",
                r#"
import "./types" { Foo, Foo }
actor Main { on run { } }
"#,
            ),
        ],
    );
    assert!(
        dup.diagnostics.iter().any(|d| d.diagnostic.code == "M006"),
        "diagnostics: {:?}",
        dup.diagnostics
    );

    let conflict = analyze_virtual(
        "main.wings",
        &[
            ("types.wings", "pub struct Foo { x: int }"),
            (
                "main.wings",
                r#"
import "./types" { Foo }
struct Foo { y: int }
actor Main { on run { } }
"#,
            ),
        ],
    );
    assert!(
        conflict
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M007"),
        "diagnostics: {:?}",
        conflict.diagnostics
    );
}

#[test]
fn cross_module_duplicate_top_level_item_reports_m008() {
    let result = analyze_virtual(
        "main.wings",
        &[
            (
                "a.wings",
                "pub struct Shared { x: int }\nstruct Helper { a: int }",
            ),
            (
                "b.wings",
                "pub struct Other { y: int }\nstruct Helper { b: int }",
            ),
            (
                "main.wings",
                r#"
import "./a" { Shared }
import "./b" { Other }
actor Main {
    on run -> int {
        let s = Shared { x: 1 }
        let o = Other { y: 2 }
        s.x + o.y
    }
}
"#,
            ),
        ],
    );
    assert!(!result.is_ok());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M008" && d.diagnostic.message.contains("Helper")),
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn top_level_pub_fn_import_and_private_fn_rejection() {
    let ok = analyze_virtual(
        "app/main.wings",
        &[
            (
                "app/math.wings",
                r#"
fn helper(x: int) -> int => x * 2

pub fn clamp_double(x: int, limit: int) -> int {
    let v = helper(x)
    if v > limit { limit } else { v }
}
"#,
            ),
            (
                "app/main.wings",
                r#"
import "./math" { clamp_double }

actor Calc {
    state last: int = 0

    on compute(x: int) -> int {
        last = clamp_double(x, 100)
        last
    }
}
"#,
            ),
        ],
    );
    assert!(ok.is_ok(), "diagnostics: {:?}", ok.diagnostics);
    let analysis = ok.analysis.expect("merged analysis");
    assert_eq!(analysis.functions.len(), 2);

    let priv_err = analyze_virtual(
        "app/main.wings",
        &[
            ("app/math.wings", "fn secret(x: int) -> int => x + 1\n"),
            (
                "app/main.wings",
                "import \"./math\" { secret }\nactor A { on go -> int => secret(1) }\n",
            ),
        ],
    );
    assert!(
        priv_err
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M005"),
        "diagnostics: {:?}",
        priv_err.diagnostics
    );
}

#[test]
fn merged_call_depth_diagnostic_points_to_its_own_module_and_span() {
    fn call_chain(prefix: &str, count: usize, terminal: &str) -> String {
        let mut source = String::new();
        for index in 0..count {
            let name = format!("{prefix}{index}");
            let is_pub = index == 0;
            let next = if index + 1 == count {
                terminal.to_string()
            } else {
                format!("{prefix}{}(", index + 1)
            };
            if index + 1 == count {
                source.push_str(&format!(
                    "{}{name}() -> int {{ {next} }}\n",
                    if is_pub { "pub fn " } else { "fn " }
                ));
            } else {
                source.push_str(&format!(
                    "{}{name}() -> int {{ {next}) }}\n",
                    if is_pub { "pub fn " } else { "fn " }
                ));
            }
        }
        source
    }

    let b = call_chain("g", 16, "0");
    let a = format!("import \"./b\" {{ g0 }}\n{}", call_chain("f", 17, "g0()"));
    let main = "import \"./a\" { f0 }\nactor Main { on run -> int { f0() } }\n";
    let result = analyze_virtual(
        "main.wings",
        &[("b.wings", &b), ("a.wings", &a), ("main.wings", main)],
    );

    let errors: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.diagnostic.code == "T017")
        .collect();
    assert_eq!(errors.len(), 1, "diagnostics: {:?}", result.diagnostics);
    let error = errors[0];
    assert_eq!(error.path, PathBuf::from("a.wings"));
    let source = &result.sources[&error.path];
    let span = error.diagnostic.span;
    assert_eq!(&source[span.start..span.end], "f0");
}

#[test]
fn deep_import_chain_is_bounded_and_attributed_to_the_import() {
    const MODULES: usize = 70;
    let mut files = Vec::new();
    for index in 0..MODULES {
        let mut source = String::new();
        if index + 1 < MODULES {
            source.push_str(&format!(
                "import \"./m{}\" {{ Item{} }}\n",
                index + 1,
                index + 1
            ));
        }
        source.push_str(&format!("pub struct Item{index} {{ x: int }}\n"));
        files.push((format!("m{index}.wings"), source));
    }
    let map: HashMap<PathBuf, String> = files
        .iter()
        .map(|(path, source)| (PathBuf::from(path), source.clone()))
        .collect();

    let result = analyze_file_with(Path::new("m0.wings"), |path| {
        map.get(path)
            .cloned()
            .ok_or_else(|| format!("file not found: {}", path.display()))
    });
    let errors: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.diagnostic.code == "M009")
        .collect();
    assert_eq!(errors.len(), 1, "diagnostics: {:?}", result.diagnostics);
    assert_eq!(errors[0].path, PathBuf::from("m64.wings"));
    assert!(
        errors[0]
            .diagnostic
            .message
            .contains("import depth exceeds 64"),
        "{:?}",
        errors[0].diagnostic
    );
    let source = &result.sources[&errors[0].path];
    let span = errors[0].diagnostic.span;
    assert_eq!(&source[span.start..span.end], "\"./m65\"");
}
