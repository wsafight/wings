use super::tests::fixture;
use super::*;
use std::sync::Arc;

fn process_fixture(capacity: usize, layouts: usize) -> (ResourceAccount, RecordHeap) {
    let limit = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let vm = ResourceAccount::vm(limit);
    let tenant = vm.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let heap = RecordHeap::new(&process, capacity, layouts).unwrap();
    (vm, heap)
}

fn allocate_bytes(heap: &mut RecordHeap, len: usize, fill: u8) -> HeapRef {
    let mut buf = heap.prepare_bytes(len).unwrap();
    buf.as_mut_vec().resize(len, fill);
    let mut pending = Some(buf);
    let mut cursor = 0;
    loop {
        if let Some(r) = heap
            .allocate_bytes_chunk(&mut pending, &mut cursor)
            .unwrap()
        {
            return r;
        }
    }
}

#[test]
fn collection_rejects_foreign_roots_and_validates_before_tracing() {
    let (vm, mut heap, mut fixture_roots, _) = fixture();
    // Empty the fixture heap first: every one of its 64 slots starts occupied.
    fixture_roots.replace(&[]);
    heap.collect(&fixture_roots).unwrap();
    drop(fixture_roots);
    let (_, other) = process_fixture(4, 1);
    let foreign_roots = ShadowRoots::new(&other, 1).unwrap();
    assert!(matches!(
        heap.begin_collection(&foreign_roots),
        Err(error) if error == "shadow roots belong to a different heap"
    ));

    // A stale root fails up front and never starts a collection.
    let mut roots = ShadowRoots::new(&heap, 4).unwrap();
    // The fixture layout shapes are already registered; re-registering the
    // same shape deduplicates onto the existing layout slot.
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    let doomed = heap.allocate(layout, &[RecordValue::Int(1)]).unwrap();
    roots.replace(&[]);
    heap.collect(&roots).unwrap();
    roots.replace(&[Some(doomed)]);
    let collections_before = heap.stats().collections;
    assert!(heap.begin_collection(&roots).is_err());
    assert_eq!(heap.stats().collections, collections_before);

    // Zero-encoded slots are skipped: an empty replacement keeps a valid heap.
    roots.replace(&[None, None]);
    heap.collect(&roots).unwrap();
    assert_eq!(heap.stats().collections, collections_before + 1);
    drop((heap, roots, foreign_roots, other));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn gc_marks_shared_subgraph_once_and_reclaims_unrooted_garbage_transitively() {
    let (vm, mut heap) = process_fixture(16, 4);
    let mut roots = ShadowRoots::new(&heap, 4).unwrap();
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
    let pair = heap
        .register_layout(&[FieldType::Ref, FieldType::Ref])
        .unwrap();
    let link = heap
        .register_layout(&[FieldType::Int, FieldType::Ref])
        .unwrap();

    // Diamond: both fields of `top` reference the same shared child.
    let shared_child = heap.allocate(leaf, &[RecordValue::Int(7)]).unwrap();
    let top = heap
        .allocate(
            pair,
            &[
                RecordValue::Ref(shared_child),
                RecordValue::Ref(shared_child),
            ],
        )
        .unwrap();
    // Garbage chain that itself references the rooted shared child: the child
    // must survive while the garbage nodes are reclaimed transitively.
    let mut garbage = heap
        .allocate(link, &[RecordValue::Int(0), RecordValue::Ref(shared_child)])
        .unwrap();
    for value in 1..4 {
        garbage = heap
            .allocate(link, &[RecordValue::Int(value), RecordValue::Ref(garbage)])
            .unwrap();
    }

    roots.replace(&[Some(top)]);
    let stats = heap.collect(&roots).unwrap();
    // The shared child is marked once despite two incoming references.
    assert_eq!(stats.retained, 2);
    assert_eq!(stats.reclaimed, 4);
    assert_eq!(heap.stats().allocated, 2);
    assert!(heap.validate(garbage).is_err());
    let RecordValue::Ref(first) = heap.get(top, 0).unwrap() else {
        panic!("expected ref field");
    };
    let RecordValue::Ref(second) = heap.get(top, 1).unwrap() else {
        panic!("expected ref field");
    };
    assert_eq!(first, second);
    assert_eq!(heap.get(first, 0).unwrap(), RecordValue::Int(7));

    roots.replace(&[]);
    let stats = heap.collect(&roots).unwrap();
    assert_eq!(stats.retained, 0);
    assert!(heap.validate(top).is_err());
    drop((heap, roots));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn root_frames_validate_indexes_and_scopes_then_restore_base_on_drop() {
    let (vm, mut heap) = process_fixture(8, 2);
    let (_, mut other) = process_fixture(8, 1);
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    let first = heap.allocate(layout, &[RecordValue::Int(1)]).unwrap();
    let second = heap.allocate(layout, &[RecordValue::Int(2)]).unwrap();
    let mut roots = ShadowRoots::new(&heap, 4).unwrap();

    {
        let mut frame = roots.frame();
        assert_eq!(frame.push(&heap, first).unwrap(), 0);
        assert_eq!(frame.push(&heap, second).unwrap(), 1);
        // Nested frame drop restores the outer base: the temporary inner root
        // disappears while the outer two survive.
        let third = heap.allocate(layout, &[RecordValue::Int(3)]).unwrap();
        {
            let mut nested = frame.frame();
            assert_eq!(nested.push(&heap, third).unwrap(), 0);
        }
        frame.collect(&mut heap).unwrap();
        assert!(heap.validate(first).is_ok());
        assert!(heap.validate(second).is_ok());
        assert!(heap.validate(third).is_err());
        // Filling the frame to its slot capacity exhausts further pushes.
        assert_eq!(frame.push(&heap, second).unwrap(), 2);
        assert_eq!(frame.push(&heap, second).unwrap(), 3);
        assert_eq!(
            frame.push(&heap, first).unwrap_err(),
            "shadow root capacity exhausted"
        );
        // `set` rewrites a frame slot: the evicted root becomes collectable
        // while the replacement stays live.
        assert!(frame.set(&heap, 0, second).is_ok());
        assert_eq!(
            frame.set(&heap, 4, first).unwrap_err(),
            "shadow root index out of bounds"
        );
        frame.collect(&mut heap).unwrap();
        assert!(heap.validate(first).is_err());
        assert!(heap.validate(second).is_ok());
    }
    // After the outer frame drops, nothing is rooted and the next collection
    // reclaims both records.
    assert!(roots.is_empty());
    heap.collect(&roots).unwrap();
    assert!(heap.validate(first).is_err());
    assert!(heap.validate(second).is_err());

    // A frame rejects references owned by another heap.
    let other_layout = other.register_layout(&[FieldType::Int]).unwrap();
    let foreign_reference = other
        .allocate(other_layout, &[RecordValue::Int(9)])
        .unwrap();
    let mut frame = roots.frame();
    assert!(frame.push(&heap, foreign_reference).is_err());
    drop(frame);
    drop((heap, roots, other));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn replace_in_place_big_endian_widths_and_restore_round_trip() {
    let (vm, mut heap) = process_fixture(16, 1);
    let bytes = allocate_bytes(&mut heap, 16, 0);

    // Width 8 big-endian write: the saved bytes are the original zeros.
    let saved = heap
        .try_replace_bytes_in_place(bytes, 4, 8, 0x0102_0304_0506_0708)
        .expect("unique owned buffer accepts width-8 replace");
    assert_eq!(saved, [0; 8]);
    assert_eq!(
        &heap.bytes(bytes).unwrap()[4..12],
        &[1, 2, 3, 4, 5, 6, 7, 8]
    );

    // Widths 2..7 write the value's low bytes most-significant first.
    let saved = heap
        .try_replace_bytes_in_place(bytes, 0, 2, 0xABCD)
        .unwrap();
    assert_eq!(saved[..2], [0, 0]);
    assert_eq!(&heap.bytes(bytes).unwrap()[..2], &[0xAB, 0xCD]);

    // Restoring rolls back the exact overwritten bytes.
    heap.restore_bytes_in_place(bytes, 0, 2, &[0x11, 0x22, 0, 0, 0, 0, 0, 0]);
    assert_eq!(&heap.bytes(bytes).unwrap()[..2], &[0x11, 0x22]);

    // Width 0, width > 8, and overflowing ranges are all declined.
    assert!(heap.try_replace_bytes_in_place(bytes, 0, 0, 1).is_none());
    assert!(heap.try_replace_bytes_in_place(bytes, 0, 9, 1).is_none());
    assert!(heap.try_replace_bytes_in_place(bytes, 15, 2, 1).is_none());
    assert!(
        heap.try_replace_bytes_in_place(bytes, usize::MAX, 1, 1)
            .is_none()
    );

    // Non-unique slots decline in-place mutation.
    let leaf = heap.register_layout(&[FieldType::Ref]).unwrap();
    let _parent = heap.allocate(leaf, &[RecordValue::Ref(bytes)]).unwrap();
    assert!(heap.try_replace_bytes_in_place(bytes, 0, 1, 1).is_none());

    // Non-bytes layouts decline, and restore is a silent no-op.
    assert!(heap.try_replace_bytes_in_place(_parent, 0, 1, 1).is_none());
    heap.restore_bytes_in_place(_parent, 0, 1, &[0; 8]);

    // Shared backing storage declines in-place mutation.
    let large = allocate_bytes(&mut heap, 1024, 0xEE);
    assert!(heap.share_bytes(large, false).unwrap().is_some());
    assert!(heap.try_replace_bytes_in_place(large, 0, 1, 1).is_none());

    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn share_bytes_requires_threshold_correct_layout_and_refunds_slack_capacity() {
    let (vm, mut heap) = process_fixture(16, 1);

    // Below SHARED_BYTES_THRESHOLD there is nothing to share.
    let small = allocate_bytes(&mut heap, SHARED_BYTES_THRESHOLD - 1, 1);
    assert_eq!(heap.share_bytes(small, false).unwrap(), None);
    let at_threshold = allocate_bytes(&mut heap, SHARED_BYTES_THRESHOLD, 2);
    assert!(heap.share_bytes(at_threshold, false).unwrap().is_some());

    // Layout flags must match the slot kind.
    let string_like = {
        let mut buf = heap.prepare_bytes(300).unwrap();
        buf.as_mut_vec().resize(300, b'x');
        let mut pending = Some(buf);
        let mut cursor = 0;
        loop {
            if let Some(r) = heap
                .allocate_string_chunk(&mut pending, 300, &mut cursor)
                .unwrap()
            {
                break r;
            }
        }
    };
    assert!(heap.share_bytes(string_like, false).is_err());
    assert!(heap.share_bytes(at_threshold, true).is_err());
    assert!(heap.share_bytes(string_like, true).unwrap().is_some());

    // Sharing a buffer whose capacity exceeds its length refunds the slack.
    let unique = {
        let mut buf = heap.prepare_bytes(250).unwrap();
        buf.as_mut_vec().resize(250, b'a');
        let mut pending = Some(buf);
        loop {
            if let Some(r) = heap
                .allocate_string_chunk(&mut pending, 250, &mut 0)
                .unwrap()
            {
                break r;
            }
        }
    };
    let next = heap
        .try_append_string_in_place(unique, &[b'b'; 10], 10)
        .unwrap()
        .expect("in-place append grows capacity");
    let charged_before = heap.stats().charged_bytes;
    let (_, char_len) = heap.string_view(next).unwrap();
    assert_eq!(char_len, 260);
    assert!(heap.share_bytes(next, true).unwrap().is_some());
    assert!(heap.stats().charged_bytes < charged_before);
    assert_eq!(heap.string_bytes(next).unwrap().len(), 260);

    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn string_meta_layout_checks_and_cross_kind_access_errors() {
    let (vm, mut heap) = process_fixture(16, 1);
    let text = "héllo";
    let mut buf = heap.prepare_bytes(text.len()).unwrap();
    buf.as_mut_vec().extend_from_slice(text.as_bytes());
    let mut pending = Some(buf);
    let string = loop {
        if let Some(r) = heap
            .allocate_string_chunk(&mut pending, text.chars().count(), &mut 0)
            .unwrap()
        {
            break r;
        }
    };
    assert_eq!(heap.string_char_len(string).unwrap(), 5);
    assert_eq!(heap.string_bytes(string).unwrap(), text.as_bytes());
    assert_eq!(heap.bytes(string).unwrap_err(), "expected a byte buffer");
    assert!(heap.get(string, 0).is_err());

    let raw = allocate_bytes(&mut heap, 4, 0);
    assert_eq!(
        heap.string_char_len(raw).unwrap_err(),
        "expected a UTF-8 string"
    );
    assert!(heap.string_bytes(raw).is_err());
    assert_eq!(heap.bytes(raw).unwrap(), [0; 4]);

    assert!(
        heap.prepare_shared_bytes(Arc::from(vec![0u8; MAX_BYTES + 1].into_boxed_slice()))
            .is_err()
    );
    assert!(heap.prepare_shared_bytes(Arc::from(&b"ok"[..])).is_ok());

    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn grow_failure_preserves_live_records_and_quotas_then_succeeds_after_refund() {
    let limit = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let vm = ResourceAccount::vm(limit);
    let tenant = vm.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let mut heap = RecordHeap::new_elastic(&process, 4, 64, 2).unwrap();
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    let mut handles = Vec::new();
    for value in 0..4 {
        handles.push(heap.allocate(layout, &[RecordValue::Int(value)]).unwrap());
    }
    assert_eq!(heap.stats().capacity, 4);

    // Exhaust the byte budget: growth must fail without touching live state.
    let remaining = limit.bytes - vm.used().bytes;
    let guard = process
        .reserve(Resources {
            bytes: remaining,
            ..Resources::default()
        })
        .unwrap();
    let capacity_before = heap.stats().capacity;
    let charged_before = heap.stats().charged_bytes;
    assert!(heap.grow().is_err());
    assert_eq!(heap.stats().capacity, capacity_before);
    assert_eq!(heap.stats().charged_bytes, charged_before);
    for (index, &handle) in handles.iter().enumerate() {
        assert_eq!(heap.get(handle, 0).unwrap(), RecordValue::Int(index as i64));
    }
    // A further allocation can still fail cleanly at the ceiling of the
    // current capacity rather than corrupting free-list bookkeeping.
    assert!(heap.allocate(layout, &[RecordValue::Int(99)]).is_err());

    drop(guard);
    assert_eq!(heap.grow().unwrap(), 8);
    assert_eq!(heap.stats().capacity, 8);
    for (index, &handle) in handles.iter().enumerate() {
        assert_eq!(heap.get(handle, 0).unwrap(), RecordValue::Int(index as i64));
    }
    let extra = heap.allocate(layout, &[RecordValue::Int(99)]).unwrap();
    assert_eq!(heap.get(extra, 0).unwrap(), RecordValue::Int(99));

    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn shrink_declines_while_upper_slots_are_occupied_or_hold_retired_generations() {
    let limit = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let vm = ResourceAccount::vm(limit);
    let tenant = vm.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let mut heap = RecordHeap::new_elastic(&process, 4, 64, 2).unwrap();
    let mut roots = ShadowRoots::new(&heap, 4).unwrap();
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();

    // Grow to 8 and leave one record alive in the upper half.
    let mut handles = Vec::new();
    for value in 0..5 {
        handles.push(heap.allocate(layout, &[RecordValue::Int(value)]).unwrap());
    }
    assert_eq!(heap.stats().capacity, 8);
    roots.replace(&[Some(handles[4])]);
    heap.collect(&roots).unwrap();
    assert!(!heap.try_shrink().unwrap());
    assert_eq!(heap.stats().capacity, 8);

    // Retire the upper-half slot's generation entirely: even unoccupied, its
    // generation of zero blocks shrinking because the slot can never recycle.
    roots.replace(&[Some(handles[4])]);
    heap.set_slot_generation(handles[4].slot as usize, u32::MAX);
    let stale = handles[4];
    roots.replace(&[]);
    heap.collect(&roots).unwrap();
    assert!(heap.validate(stale).is_err());
    assert!(!heap.try_shrink().unwrap());
    assert_eq!(heap.stats().capacity, 8);

    drop((heap, roots));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn layout_registration_deduplicates_shapes_and_allocation_validates_fields() {
    let (vm, mut heap) = process_fixture(16, 2);
    let first = heap.register_layout(&[FieldType::Int]).unwrap();
    let second = heap.register_layout(&[FieldType::Int]).unwrap();
    assert_eq!(first, second);
    assert_eq!(heap.stats().layouts, 1);
    assert!(
        heap.register_layout([FieldType::Int; 9].as_slice())
            .is_err()
    );

    // The same shape reuses its slot even when the table is nearly full, but
    // a new distinct shape exhausts the capacity.
    let distinct = heap.register_layout(&[FieldType::Bool]).unwrap();
    assert_ne!(first, distinct);
    assert_eq!(heap.stats().layouts, 2);
    assert_eq!(heap.register_layout(&[FieldType::Int]).unwrap(), first);
    assert!(heap.register_layout(&[FieldType::Unit]).is_err());

    // Allocation validates field count, field types, and reference ownership.
    let record = heap.allocate(first, &[RecordValue::Int(5)]).unwrap();
    assert!(heap.allocate(first, &[]).is_err());
    assert!(heap.allocate(first, &[RecordValue::Bool(true)]).is_err());
    assert_eq!(heap.get(record, 0).unwrap(), RecordValue::Int(5));
    assert_eq!(
        heap.get(record, 1).unwrap_err(),
        "record field index out of bounds"
    );
    assert!(heap.has_layout(record, first).unwrap());
    assert!(!heap.has_layout(record, distinct).unwrap());

    // A layout registered on another heap cannot allocate here.
    let (_, mut other) = process_fixture(4, 1);
    let foreign_layout = other.register_layout(&[FieldType::Int]).unwrap();
    assert_eq!(
        heap.allocate(foreign_layout, &[RecordValue::Int(1)])
            .unwrap_err(),
        "record layout belongs to a different heap"
    );

    drop((heap, other));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn allocate_rejects_foreign_references_in_ref_fields() {
    let (vm, mut heap) = process_fixture(16, 2);
    let (_, mut other) = process_fixture(4, 1);
    let link = heap.register_layout(&[FieldType::Ref]).unwrap();
    let other_leaf = other.register_layout(&[FieldType::Int]).unwrap();
    let foreign = other.allocate(other_leaf, &[RecordValue::Int(1)]).unwrap();
    assert_eq!(
        heap.allocate(link, &[RecordValue::Ref(foreign)])
            .unwrap_err(),
        "record reference belongs to a different heap"
    );
    assert_eq!(heap.stats().allocated, 0);
    drop((heap, other));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn try_recycle_sole_leaf_only_reclaims_exactly_two_live_leaf_records() {
    let (vm, mut heap) = process_fixture(16, 2);
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
    let base = heap.stats().charged_bytes;

    // Exactly two leaf allocations: the old one is reclaimed without a GC.
    let old = heap.allocate(leaf, &[RecordValue::Int(1)]).unwrap();
    let new = heap.allocate(leaf, &[RecordValue::Int(2)]).unwrap();
    heap.try_recycle_sole_leaf(old, new);
    assert_eq!(heap.stats().allocated, 1);
    assert!(heap.validate(old).is_err());
    assert_eq!(heap.get(new, 0).unwrap(), RecordValue::Int(2));

    // Three live allocations decline the fast path.
    let a = heap.allocate(leaf, &[RecordValue::Int(3)]).unwrap();
    let b = heap.allocate(leaf, &[RecordValue::Int(4)]).unwrap();
    assert_eq!(heap.stats().allocated, 3);
    heap.try_recycle_sole_leaf(a, b);
    assert_eq!(heap.stats().allocated, 3);
    assert!(heap.validate(a).is_ok());

    // A non-leaf old record is never reclaimed through this path.
    let linked = heap.register_layout(&[FieldType::Ref]).unwrap();
    let parent = heap.allocate(linked, &[RecordValue::Ref(b)]).unwrap();
    let before = heap.stats().allocated;
    heap.try_recycle_sole_leaf(parent, a);
    assert_eq!(heap.stats().allocated, before);
    assert!(heap.validate(parent).is_ok());

    // Recycling is a no-op when old and new are the same record.
    heap.try_recycle_sole_leaf(b, b);
    assert!(heap.validate(b).is_ok());
    assert_eq!(heap.stats().charged_bytes, base);

    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}
