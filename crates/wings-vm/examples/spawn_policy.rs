//! Language `spawn` policy: a child's heap and mailbox come from its own
//! actor type, not from the parent that spawned it.
//!
//! Usage: `spawn_policy --trusted <bundle built from examples/spawn-policy.wings>`

use std::path::Path;
use std::time::Duration;

use serde_json::json;
use wings_vm::{
    RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
    SchedulerHandle, SchedulerPid,
};

fn limits() -> Resources {
    Resources {
        bytes: 64 << 20,
        processes: 16,
        messages: 1024,
        requests: 16,
    }
}

fn call(handle: &SchedulerHandle, module: &ScalarModule, pid: SchedulerPid, name: &str) -> i64 {
    let mut request = handle
        .request(
            pid,
            &module.handler(name).unwrap(),
            &[],
            100_000,
            Duration::from_secs(3),
        )
        .unwrap();
    match request.wait(Duration::from_secs(3)).unwrap() {
        Some(RequestOutcome::Reply(value)) => value,
        other => panic!("{name}: unexpected outcome {other:?}"),
    }
}

/// Spawns `Parent` with the given heap and message quota, asks it to spawn one
/// child, and returns the bytes the child added to the tenant and the
/// number of live actors afterwards.
fn spawn_one(
    directory: &Path,
    parent_heap: Option<usize>,
    parent_messages: u64,
    spawn_handler: &str,
) -> (u64, usize) {
    let vm = ResourceAccount::vm(limits());
    let (modules, entry) = unsafe { ScalarModule::load_bundle_accounted(directory, &vm) }.unwrap();
    let tenant = vm.tenant_accounted(limits()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    handle.register_modules(&modules).unwrap();
    let module = &modules[entry];
    let parent_limits = Resources {
        messages: parent_messages,
        ..limits()
    };
    let parent = match parent_heap {
        Some(records) => handle.spawn_with_heap(module, parent_limits, records),
        None => handle.spawn(module, parent_limits),
    }
    .unwrap();
    let before = tenant.used().bytes;
    assert_eq!(call(&handle, module, parent, spawn_handler), 1);
    let added = tenant.used().bytes - before;
    let live = handle.metrics().live_actors;
    drop((handle, scheduler, tenant));
    drop(modules);
    assert_eq!(vm.used(), Resources::default(), "spawn policy leak");
    (added, live)
}

fn run(directory: &Path) -> Result<(), String> {
    // A parent without a heap can spawn a child whose state needs one.
    let (_, live) = spawn_one(directory, None, 4, "spawn_record");
    if live != 2 {
        return Err(format!(
            "heap-free parent failed to spawn a record-state child ({live} live)"
        ));
    }
    // A scalar child of a heap-owning parent with a wide message quota costs no
    // more than one spawned by a minimal parent: neither the parent's heap nor
    // its full quota is copied.
    let (minimal, _) = spawn_one(directory, None, 1, "spawn_scalar");
    let (wide, _) = spawn_one(directory, Some(256), 256, "spawn_scalar");
    // The child quota clamps to 16 messages, so the wide parent's child may
    // carry a slightly larger claim stash than a 1-message child, but never the
    // parent's 256-record heap (about 8 KiB) or 256-message quota.
    if wide > minimal + 1024 {
        return Err(format!(
            "scalar child inherited parent configuration: {wide} B vs {minimal} B"
        ));
    }
    println!(
        "{}",
        json!({"record_child_spawned": true, "scalar_child_bytes": minimal,
        "scalar_child_bytes_under_wide_parent": wide, "resources_released": true})
    );
    Ok(())
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    if arguments.len() != 2 || arguments[0] != "--trusted" {
        eprintln!("usage: spawn_policy --trusted BUNDLE");
        std::process::exit(2);
    }
    if let Err(error) = run(Path::new(&arguments[1])) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
