#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use wings_abi::{SCALAR_ABI_VERSION, ValueType, host_target};
use wings_artifact::{FORMAT_VERSION, Handler, Manifest};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-artifact-records-test-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn read_json(&self, value: &Value) -> Result<Manifest, String> {
        fs::write(
            self.path().join("manifest.json"),
            serde_json::to_vec(value).unwrap(),
        )
        .unwrap();
        Manifest::read(self.path())
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.path());
    }
}

fn manifest() -> Manifest {
    Manifest {
        records: Vec::new(),
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: host_target().unwrap().into(),
        process: "Counter".into(),
        state: ValueType::Int,
        handlers: vec![Handler {
            name: "Add".into(),
            parameters: vec![("amount".into(), ValueType::Int)],
            reply: Some(ValueType::Int),
            source_parameters: None,
            completion: None,
        }],
        uses_heap: true,
    }
}

fn record(name: &str, fields: Vec<(String, ValueType)>) -> wings_abi::RecordSchema {
    wings_abi::RecordSchema {
        name: name.into(),
        fields,
    }
}

fn int_fields(count: usize) -> Vec<(String, ValueType)> {
    (0..count)
        .map(|index| (format!("f{index}"), ValueType::Int))
        .collect()
}

fn record_fields(prefix: &str, count: usize, schema: u16) -> Vec<(String, ValueType)> {
    (0..count)
        .map(|index| (format!("{prefix}{index}"), ValueType::RecordRef(schema)))
        .collect()
}

fn rejects(manifest: &Manifest, message: &str) {
    let error = manifest.validate().unwrap_err();
    assert!(error.contains(message), "unexpected error: {error}");
}

#[test]
fn record_schema_count_names_fields_and_references_are_bounded() {
    let mut full = manifest();
    full.records = (0..32)
        .map(|index| record(&format!("R{index}"), vec![]))
        .collect();
    full.validate().unwrap();
    full.records.push(record("Overflow", vec![]));
    rejects(&full, "schema count exceeds 32");

    let mut duplicated = manifest();
    duplicated.records = vec![record("Same", vec![]), record("Same", vec![])];
    rejects(&duplicated, "duplicate record schema name");

    let mut wide = manifest();
    wide.records = vec![record("Wide", int_fields(8))];
    wide.validate().unwrap();
    wide.records[0]
        .fields
        .push(("extra".into(), ValueType::Int));
    rejects(&wide, "field count");

    let mut loopy = manifest();
    loopy.records = vec![record(
        "Loopy",
        vec![("self_ref".into(), ValueType::RecordRef(0))],
    )];
    rejects(&loopy, "forward reference");
    loopy.records[0].fields[0].1 = ValueType::RecordRef(1);
    rejects(&loopy, "forward reference");

    let mut capable = manifest();
    capable.records = vec![record(
        "Capable",
        vec![("cap".into(), ValueType::RequestId)],
    )];
    rejects(&capable, "invalid record field");

    let mut dupe_field = manifest();
    dupe_field.records = vec![record(
        "Dupe",
        vec![("x".into(), ValueType::Int), ("x".into(), ValueType::Bool)],
    )];
    rejects(&dupe_field, "invalid record field name");
}

#[test]
fn backward_record_references_across_schemas_are_accepted() {
    let mut nested = manifest();
    nested.records = vec![
        record("Inner", vec![("value".into(), ValueType::Int)]),
        record("Outer", vec![("inner".into(), ValueType::RecordRef(0))]),
    ];
    nested.state = ValueType::RecordRef(1);
    nested.validate().unwrap();
    let value: Value = serde_json::from_slice(&nested.encode().unwrap()).unwrap();
    let decoded = Directory::new().read_json(&value).unwrap();
    assert_eq!(decoded.records.len(), 2);
    assert_eq!(decoded.state, ValueType::RecordRef(1));
}

#[test]
fn record_reply_expansion_rejects_unknown_schemas_and_node_overflow() {
    let mut unknown = manifest();
    unknown.handlers[0].reply = Some(ValueType::RecordRef(31));
    assert!(
        unknown
            .validate()
            .unwrap_err()
            .contains("external record signature")
    );

    let mut expanded = manifest();
    expanded.records = vec![
        record("Inner", int_fields(8)),
        record("Outer", record_fields("in", 7, 0)),
    ];
    // 7 * (1 + 8) + 1 = 64 nodes: the maximum expansion stays valid.
    expanded.handlers[0].reply = Some(ValueType::RecordRef(1));
    expanded.validate().unwrap();
    expanded.records[1]
        .fields
        .push(("one_more".into(), ValueType::RecordRef(0)));
    assert!(
        expanded
            .validate()
            .unwrap_err()
            .contains("exceeds 64 total nodes")
    );
}

#[test]
fn explicit_completion_metadata_is_rejected_for_non_record_types() {
    for ty in [
        ValueType::Int,
        ValueType::Bool,
        ValueType::Unit,
        ValueType::ListRef,
        ValueType::BytesRef,
        ValueType::StringRef,
        ValueType::Pid,
        ValueType::RequestId,
    ] {
        let mut manifest = manifest();
        manifest.handlers[0].completion = Some(ty);
        rejects(&manifest, "reserved for named records");
    }
}

#[test]
fn named_record_completion_requires_the_canonical_prefix_and_matching_fields() {
    let base = |parameters: Vec<(String, ValueType)>| {
        let mut manifest = manifest();
        manifest.records = vec![record("Done", vec![("value".into(), ValueType::Int)])];
        manifest.handlers[0].reply = None;
        manifest.handlers[0].parameters = parameters;
        manifest.handlers[0].completion = Some(ValueType::RecordRef(0));
        manifest
    };
    let valid = base(vec![
        ("id".into(), ValueType::RequestId),
        ("status".into(), ValueType::Int),
        ("value".into(), ValueType::Int),
    ]);
    valid.validate().unwrap();

    let mut missing_value = valid.clone();
    missing_value.handlers[0].parameters.pop();
    rejects(&missing_value, "named record completion fields");

    let mut extra_value = valid.clone();
    extra_value.handlers[0]
        .parameters
        .push(("extra".into(), ValueType::Int));
    rejects(&extra_value, "named record completion fields");

    let mut wrong_first = valid.clone();
    wrong_first.handlers[0].parameters[0].1 = ValueType::Int;
    rejects(&wrong_first, "invalid named record completion signature");

    let mut wrong_status = valid.clone();
    wrong_status.handlers[0].parameters[1].1 = ValueType::Bool;
    rejects(&wrong_status, "invalid named record completion signature");

    let mut with_reply = valid.clone();
    with_reply.handlers[0].reply = Some(ValueType::Unit);
    rejects(&with_reply, "invalid named record completion signature");

    let mut too_short = valid.clone();
    too_short.handlers[0].parameters = vec![("id".into(), ValueType::RequestId)];
    rejects(&too_short, "invalid named record completion signature");

    let mut wrong_leaf = valid.clone();
    wrong_leaf.handlers[0].parameters[2].1 = ValueType::Bool;
    rejects(&wrong_leaf, "named record completion fields");
}

#[test]
fn source_parameters_reject_completion_handlers_and_record_free_shapes() {
    let mut on_completion = manifest();
    on_completion.records = vec![record("Pair", vec![("left".into(), ValueType::Int)])];
    on_completion.handlers[0].reply = None;
    on_completion.handlers[0].parameters = vec![
        ("id".into(), ValueType::RequestId),
        ("status".into(), ValueType::Int),
        ("value".into(), ValueType::Int),
    ];
    on_completion.handlers[0].completion = Some(ValueType::RecordRef(0));
    on_completion.handlers[0].source_parameters = Some(vec![ValueType::RecordRef(0)]);
    rejects(&on_completion, "invalid source parameter schema");

    let mut record_free = manifest();
    record_free.handlers[0].source_parameters = Some(vec![ValueType::Int]);
    rejects(&record_free, "invalid source parameter schema");

    let mut leading_scalar = manifest();
    leading_scalar.records = vec![record("Pair", vec![("left".into(), ValueType::Int)])];
    leading_scalar.handlers[0].parameters = vec![("left".into(), ValueType::Int)];
    leading_scalar.handlers[0].reply = None;
    leading_scalar.handlers[0].source_parameters =
        Some(vec![ValueType::Int, ValueType::RecordRef(0)]);
    rejects(&leading_scalar, "flattened ABI");
}

#[test]
fn uses_heap_defaults_to_true_and_round_trips_when_explicit() {
    let directory = Directory::new();
    let mut value = serde_json::to_value(manifest()).unwrap();
    value.as_object_mut().unwrap().remove("uses_heap");
    assert!(directory.read_json(&value).unwrap().uses_heap);
    value["uses_heap"] = json!(false);
    assert!(!directory.read_json(&value).unwrap().uses_heap);
    let mut manifest = manifest();
    manifest.uses_heap = false;
    let value: Value = serde_json::from_slice(&manifest.encode().unwrap()).unwrap();
    assert!(!directory.read_json(&value).unwrap().uses_heap);
}

#[test]
fn preflight_rejects_control_characters_inside_json_strings() {
    let directory = Directory::new();
    for pointer in ["/process", "/handlers/0/name", "/target"] {
        let mut value = serde_json::to_value(manifest()).unwrap();
        *value.pointer_mut(pointer).unwrap() = json!("bad\u{85}name");
        let error = directory.read_json(&value).unwrap_err();
        assert!(error.contains("control characters"), "{pointer}: {error}");
    }
}

#[test]
fn encode_rejects_manifests_with_too_many_record_schemas() {
    let mut manifest = manifest();
    manifest.records = (0..33)
        .map(|index| record(&format!("R{index}"), vec![]))
        .collect();
    assert!(manifest.encode().unwrap_err().contains("schema count"));
}
