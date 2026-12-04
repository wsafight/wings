use std::time::{Duration, Instant};

use wings_vm::{
    CancellationToken, CapabilityGrant, FieldType, HostCapabilityRegistry, HostcallError,
    RecordHeap, RecordValue, ResourceAccount, Resources, ShadowRoots,
};

fn main() -> Result<(), String> {
    let limit = Resources {
        bytes: 64 << 20,
        processes: 16,
        messages: 1024,
        requests: 256,
    };
    let vm = ResourceAccount::vm(limit);
    let tenant = vm.tenant(limit)?;
    let process = tenant.process(limit)?;

    // 1. Elastic RecordHeap grow/shrink + bitmap freelist + wide-record soak.
    let heap_start = Instant::now();
    let mut heap = RecordHeap::new_elastic(&process, 8, 256, 4)?;
    let mut roots = ShadowRoots::new(&heap, 64)?;
    let wide = heap.register_layout(&[
        FieldType::Int,
        FieldType::Int,
        FieldType::Int,
        FieldType::Int,
        FieldType::Int,
    ])?;
    let baseline_bytes = heap.stats().charged_bytes;
    let cycles = 200usize;
    let per_cycle = 96usize;
    for cycle in 0..cycles {
        let mut live_head = None;
        for i in 0..per_cycle {
            let v = (cycle * per_cycle + i) as i64;
            let h = heap.allocate(
                wide,
                &[
                    RecordValue::Int(v),
                    RecordValue::Int(v + 1),
                    RecordValue::Int(v + 2),
                    RecordValue::Int(v + 3),
                    RecordValue::Int(v + 4),
                ],
            )?;
            if i == 0 {
                live_head = Some(h);
            }
        }
        assert!(heap.stats().capacity >= 128);
        {
            let mut frame = roots.frame();
            if let Some(head) = live_head {
                frame.push(&heap, head)?;
            }
            frame.collect(&mut heap)?;
        }
        while heap.try_shrink()? {}
        assert_eq!(heap.stats().capacity, 8);
        heap.collect(&roots)?;
    }
    assert_eq!(heap.stats().allocated, 0);
    assert!(heap.stats().charged_bytes <= baseline_bytes + 128);
    let heap_elapsed = heap_start.elapsed();
    let total_allocs = (cycles * per_cycle) as f64;
    println!(
        "elastic_wide_heap_soak: cycles={cycles} allocs={} elapsed_ms={:.2} allocs_per_sec={:.0}",
        cycles * per_cycle,
        heap_elapsed.as_secs_f64() * 1000.0,
        total_allocs / heap_elapsed.as_secs_f64()
    );
    drop((heap, roots));
    assert_eq!(vm.used(), Resources::default());

    // 2. Capability-based Hostcall soak + zero-leak verification.
    let hostcall_start = Instant::now();
    let registry = HostCapabilityRegistry::with_builtins();
    let grant = CapabilityGrant::new(["clock.now_ms"]).with_max_response_bytes(64);
    let denied = CapabilityGrant::new(["other.cap"]);
    let cancel = CancellationToken::default();
    let calls = 20_000usize;
    for _ in 0..calls {
        let resp = registry
            .call(
                &grant,
                &process,
                &cancel,
                Duration::from_secs(1),
                "clock.now_ms",
                &[],
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(resp.as_slice().len(), 8);
        drop(resp);
    }
    assert_eq!(
        registry
            .call(
                &denied,
                &process,
                &cancel,
                Duration::from_secs(1),
                "clock.now_ms",
                &[],
            )
            .err(),
        Some(HostcallError::Unauthorized("clock.now_ms".into()))
    );
    let hostcall_elapsed = hostcall_start.elapsed();
    println!(
        "hostcall_soak: calls={calls} elapsed_ms={:.2} calls_per_sec={:.0}",
        hostcall_elapsed.as_secs_f64() * 1000.0,
        calls as f64 / hostcall_elapsed.as_secs_f64()
    );
    assert_eq!(vm.used(), Resources::default());
    println!("foundation_soak: PASS (zero resource leaks)");
    Ok(())
}
