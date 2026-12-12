#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use wings_abi::{SCALAR_ABI_VERSION, ValueType, host_target};
use wings_artifact::{
    BUNDLE_FORMAT_VERSION, BundleManifest, FORMAT_VERSION, Handler, MAX_BUNDLE_ACTORS,
    MAX_BUNDLE_MANIFEST_BYTES, Manifest, bundle_direct_handler_symbol, bundle_direct_meta_symbol,
    bundle_handler_symbol, bundle_initializer_symbol, direct_handler_symbol,
};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-artifact-bundle-test-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn read_json(&self, value: &Value) -> Result<BundleManifest, String> {
        fs::write(
            self.path().join("bundle.json"),
            serde_json::to_vec(value).unwrap(),
        )
        .unwrap();
        BundleManifest::read(self.path())
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.path());
    }
}

fn actor(name: &str) -> Manifest {
    Manifest {
        records: Vec::new(),
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: host_target().unwrap().into(),
        process: name.into(),
        state: ValueType::Int,
        handlers: vec![Handler {
            name: "Step".into(),
            parameters: vec![],
            reply: None,
            source_parameters: None,
            completion: None,
        }],
        uses_heap: true,
    }
}

fn bundle() -> BundleManifest {
    BundleManifest {
        format: BUNDLE_FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: host_target().unwrap().into(),
        entry: "Main".into(),
        actors: vec![actor("Main")],
    }
}

fn rejects(bundle: &BundleManifest, message: &str) {
    let error = bundle.validate().unwrap_err();
    assert!(error.contains(message), "unexpected error: {error}");
}

#[test]
fn valid_bundle_round_trips_through_disk_and_encode() {
    let mut pair = bundle();
    pair.actors.push(actor("Worker"));
    pair.validate().unwrap();
    let encoded = pair.encode().unwrap();
    let directory = Directory::new();
    fs::write(directory.path().join("bundle.json"), &encoded).unwrap();
    let decoded = BundleManifest::read(directory.path()).unwrap();
    assert_eq!(decoded.encode().unwrap(), encoded);
    assert_eq!(decoded.actors.len(), 2);
    assert_eq!(decoded.entry, "Main");
}

#[test]
fn rejects_format_and_abi_mismatches_and_wrong_targets() {
    for version in [0, BUNDLE_FORMAT_VERSION + 1, u32::MAX] {
        let mut wrong_format = bundle();
        wrong_format.format = version;
        rejects(&wrong_format, "unsupported bundle format");
        assert!(wrong_format.encode().is_err());
    }
    for version in [0, SCALAR_ABI_VERSION + 1] {
        let mut wrong_abi = bundle();
        wrong_abi.abi = version;
        rejects(&wrong_abi, "unsupported bundle format");
    }
    let mut foreign = bundle();
    foreign.target = "wasm32-unknown-unknown".into();
    rejects(&foreign, "target does not match");
}

#[test]
fn entry_must_be_a_listed_actor_and_actor_names_must_be_unique() {
    let mut ghost = bundle();
    ghost.actors.push(actor("Worker"));
    ghost.entry = "Ghost".into();
    rejects(&ghost, "entry actor is not listed");

    let mut duplicated = bundle();
    duplicated.actors.push(actor("Main"));
    rejects(&duplicated, "invalid or duplicate actor name");

    for hostile in ["../evil", "a/b", "a\\b", ".hidden", "A.B"] {
        let mut hostile_bundle = bundle();
        hostile_bundle.actors = vec![actor(hostile)];
        hostile_bundle.entry = hostile.into();
        rejects(&hostile_bundle, "invalid or duplicate actor name");
    }
}

#[test]
fn actor_count_limits_are_inclusive() {
    let mut maximal = bundle();
    maximal.actors = (0..MAX_BUNDLE_ACTORS)
        .map(|index| actor(&format!("Actor{index}")))
        .collect();
    maximal.entry = "Actor0".into();
    maximal.validate().unwrap();
    maximal.actors.push(actor("OneTooMany"));
    rejects(&maximal, "1..=32 actors");

    let mut empty = bundle();
    empty.actors.clear();
    empty.entry = "Main".into();
    rejects(&empty, "1..=32 actors");
}

#[test]
fn invalid_inner_actor_manifests_reject_the_whole_bundle() {
    let mut nested = bundle();
    let mut broken = actor("Worker");
    broken.handlers.push(broken.handlers[0].clone());
    nested.actors.push(broken);
    assert!(
        nested.validate().unwrap_err().contains("duplicate handler"),
        "{}",
        nested.validate().unwrap_err()
    );
    assert!(nested.encode().is_err());
}

#[test]
fn read_applies_validation_and_rejects_malformed_json() {
    let directory = Directory::new();
    assert!(BundleManifest::read(directory.path()).is_err());
    for bytes in [
        vec![],
        b"{".to_vec(),
        vec![0xff],
        b"null".to_vec(),
        b"[]".to_vec(),
    ] {
        fs::write(directory.path().join("bundle.json"), bytes).unwrap();
        assert!(BundleManifest::read(directory.path()).is_err());
    }
    for field in ["format", "abi", "target", "entry", "actors"] {
        let mut value = serde_json::to_value(bundle()).unwrap();
        value.as_object_mut().unwrap().remove(field);
        assert!(
            directory
                .read_json(&value)
                .unwrap_err()
                .contains("missing field"),
            "accepted missing {field}"
        );
    }
    let mut value = serde_json::to_value(bundle()).unwrap();
    value["unexpected"] = json!(true);
    assert!(
        directory
            .read_json(&value)
            .unwrap_err()
            .contains("unknown field")
    );
}

#[test]
fn read_rejects_bundles_with_semantic_errors_after_parsing() {
    let directory = Directory::new();
    let mut value = serde_json::to_value(bundle()).unwrap();
    value["entry"] = json!("Ghost");
    assert!(
        directory
            .read_json(&value)
            .unwrap_err()
            .contains("entry actor is not listed")
    );
    let mut value = serde_json::to_value(bundle()).unwrap();
    value["actors"] = json!([value["actors"][0].clone(), value["actors"][0].clone()]);
    assert!(
        directory
            .read_json(&value)
            .unwrap_err()
            .contains("invalid or duplicate actor name")
    );
}

#[test]
fn reader_rejects_non_regular_files_and_missing_directories() {
    let directory = Directory::new();
    let path = directory.path().join("bundle.json");
    fs::create_dir(&path).unwrap();
    assert_eq!(
        BundleManifest::read(directory.path()).unwrap_err(),
        "artifact manifest must be a regular file"
    );
    fs::remove_dir(&path).unwrap();
    let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    assert_eq!(
        BundleManifest::read(directory.path()).unwrap_err(),
        "artifact manifest must be a regular file"
    );
}

#[test]
fn reader_accepts_exact_byte_limit_and_rejects_one_extra_byte() {
    let directory = Directory::new();
    let mut bytes = bundle().encode().unwrap();
    bytes.resize(MAX_BUNDLE_MANIFEST_BYTES as usize, b' ');
    fs::write(directory.path().join("bundle.json"), &bytes).unwrap();
    BundleManifest::read(directory.path()).unwrap();
    bytes.push(b' ');
    fs::write(directory.path().join("bundle.json"), bytes).unwrap();
    assert!(
        BundleManifest::read(directory.path())
            .unwrap_err()
            .contains("exceeds 512 KiB")
    );
}

#[test]
fn bundle_symbols_follow_stable_positional_naming() {
    assert_eq!(bundle_initializer_symbol(0), "wings_actor_0_init");
    assert_eq!(bundle_initializer_symbol(31), "wings_actor_31_init");
    assert_eq!(bundle_handler_symbol(2, 5), "wings_actor_2_handler_5");
    assert_eq!(bundle_direct_handler_symbol(0, 0), "wings_actor_0_direct_0");
    assert_eq!(bundle_direct_meta_symbol(7), "wings_actor_7_direct_meta");
    assert_eq!(direct_handler_symbol(3), "wings_direct_handler_3");
    for symbol in [
        bundle_initializer_symbol(1),
        bundle_handler_symbol(1, 1),
        bundle_direct_handler_symbol(1, 1),
        bundle_direct_meta_symbol(1),
    ] {
        assert!(!symbol.contains(['/', '\\', ' ']), "{symbol}");
    }
}
