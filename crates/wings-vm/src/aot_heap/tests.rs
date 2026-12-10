use super::*;
use crate::Resources;

fn named_fixture(records: &[wings_abi::RecordSchema]) -> (ResourceAccount, Box<AotHeap>) {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let heap = AotHeap::new_with_records(&account, 16, records).unwrap();
    (vm, heap)
}

#[test]
fn named_records_reject_same_shape_wrong_tags_and_stale_references() {
    use wings_abi::{RecordSchema, ValueType};
    let records = [
        RecordSchema {
            name: "First".into(),
            fields: vec![("value".into(), ValueType::Int)],
        },
        RecordSchema {
            name: "Second".into(),
            fields: vec![("value".into(), ValueType::Int)],
        },
        RecordSchema {
            name: "Holder".into(),
            fields: vec![("value".into(), ValueType::RecordRef(0))],
        },
        RecordSchema {
            name: "Flag".into(),
            fields: vec![("value".into(), ValueType::Bool)],
        },
    ];
    let (vm, mut heap) = named_fixture(&records);
    let first = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(7)])
        .unwrap();
    let second = heap
        .heap
        .allocate(heap.named_layout(1).unwrap(), &[RecordValue::Int(8)])
        .unwrap();
    let scalar = heap
        .heap
        .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
        .unwrap();
    heap.commit_typed(ValueType::RecordRef(0), first.encoded() as i64)
        .unwrap();
    for ty in [
        ValueType::RecordRef(1),
        ValueType::ListRef,
        ValueType::StringRef,
        ValueType::RecordRef(32),
    ] {
        assert!(heap.commit_typed(ty, first.encoded() as i64).is_err());
        assert_eq!(heap.committed, Some(first));
    }
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    for arguments in [
        [2, second.encoded() as i64, 0],
        [2, scalar.encoded() as i64, 0],
        [3, 2, 0],
        [32, 0, 0],
    ] {
        let before = heap.stats();
        assert_eq!(
            unsafe { bytes(&mut context, wings_abi::HEAP_RECORD_NEW, arguments) },
            (STATUS_INVALID_ROOT, 79)
        );
        assert_eq!(heap.stats(), before);
    }
    for arguments in [
        [1, first.encoded() as i64, 0],
        [0, second.encoded() as i64, 0],
        [0, first.encoded() as i64, 1],
    ] {
        assert_eq!(
            unsafe { bytes(&mut context, wings_abi::HEAP_RECORD_FIELD, arguments) },
            (STATUS_INVALID_ROOT, 79)
        );
    }
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert!(
        heap.typed_reference(ValueType::RecordRef(1), second.encoded() as i64)
            .is_err()
    );
    assert_eq!(heap.committed, Some(first));
    let (status, holder) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_RECORD_NEW,
            [2, first.encoded() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(ValueType::RecordRef(2), holder as i64)
        .unwrap();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.heap.get(first, 0).unwrap(), RecordValue::Int(7));
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn named_layout_capacity_and_failed_initialization_preserve_accounting() {
    use wings_abi::{RecordSchema, ValueType};
    let records: Vec<_> = (0..32)
        .map(|index| RecordSchema {
            name: format!("Record{index}"),
            fields: (0..8)
                .map(|field| (format!("field{field}"), ValueType::Int))
                .collect(),
        })
        .collect();
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let baseline = vm.used();
    let heap = AotHeap::new_with_records(&account, 1, &records).unwrap();
    let charge = account.used().bytes;
    assert_eq!(heap.named.len(), 32);
    assert_ne!(
        heap.named_layout(0).unwrap(),
        heap.named_layout(31).unwrap()
    );
    drop(heap);
    assert_eq!(vm.used(), baseline);
    let filler = account
        .reserve(Resources {
            bytes: limits.bytes - charge + 1,
            ..Resources::default()
        })
        .unwrap();
    let filled = vm.used();
    assert!(AotHeap::new_with_records(&account, 1, &records).is_err());
    assert_eq!(vm.used(), filled);
    drop(filler);
    let mut invalid = records.clone();
    invalid[0].fields[0].1 = ValueType::RecordRef(0);
    assert!(AotHeap::new_with_records(&account, 1, &invalid).is_err());
    assert_eq!(vm.used(), baseline);
    drop((account, tenant));
    assert_eq!(vm.used(), Resources::default());
}

fn raw_bytes(heap: &mut AotHeap, data: &[u8]) -> u64 {
    let mut buffer = heap.heap.prepare_bytes(data.len()).unwrap();
    buffer.as_mut_vec().extend_from_slice(data);
    heap.heap
        .allocate_bytes_chunk(&mut Some(buffer), &mut 0)
        .unwrap()
        .unwrap()
        .encoded()
}

#[test]
fn string_literals_copy_static_data_in_chunks_with_gc_and_distinct_tags() {
    for value in [
        Vec::new(),
        b"literal\0\n".to_vec(),
        [vec![b'a'; 255], "😀中文".as_bytes().to_vec()].concat(),
        "😀".repeat(16384).into_bytes(),
    ] {
        let (vm, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        let before = vm.used();
        let arguments = [value.as_ptr() as usize as i64, value.len() as i64, 0];
        let (status, reference) =
            unsafe { bytes(&mut context, wings_abi::HEAP_STRING_LITERAL, arguments) };
        assert_eq!(status, STATUS_OK);
        assert_eq!(vm.used().bytes, before.bytes + value.len() as u64);
        let reference = heap.heap.import_reference(reference).unwrap();
        assert_eq!(heap.heap.string_bytes(reference).unwrap(), value);
        assert!(heap.heap.bytes(reference).is_err());
        heap.commit_typed(wings_abi::ValueType::StringRef, reference.encoded() as i64)
            .unwrap();
        unsafe { heap.collect(std::ptr::null()) }.unwrap();
        assert_eq!(heap.heap.string_bytes(reference).unwrap(), value);
        heap.committed = None;
        unsafe { heap.collect(std::ptr::null()) }.unwrap();
        assert!(heap.heap.import_reference(reference.encoded()).is_err());
        assert_eq!(vm.used(), before);
        drop(heap);
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn string_literal_invalid_input_budget_and_cancel_leave_output_and_charges_unchanged() {
    for value in [
        vec![0xff],
        vec![0xc0, 0xaf],
        vec![0xed, 0xa0, 0x80],
        [vec![b'a'; 255], vec![0xf0, 0x9f]].concat(),
    ] {
        let (vm, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        let before = vm.used();
        assert_eq!(
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [value.as_ptr() as usize as i64, value.len() as i64, 0],
                )
            },
            (wings_abi::STATUS_INVALID_STRING, 79)
        );
        assert_eq!(vm.used(), before);
    }
    let value = vec![b'a'; 65536];
    let (vm, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let before = vm.used();
    for length in [-1, 65537, i64::MAX] {
        assert_eq!(
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [value.as_ptr() as usize as i64, length, 0],
                )
            },
            (wings_abi::STATUS_INVALID_STRING, 79)
        );
    }
    assert_eq!(
        unsafe { bytes(&mut context, wings_abi::HEAP_STRING_LITERAL, [0, 0, 0]) },
        (wings_abi::STATUS_INVALID_STRING, 79)
    );
    for steps in [0, 1, 64, 128, 255, 256] {
        context.remaining_steps = steps;
        assert_eq!(
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [value.as_ptr() as usize as i64, 65536, 0],
                )
            },
            (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
        );
        assert_eq!(vm.used(), before);
    }
    context.remaining_steps = 4096;
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STRING_LITERAL,
                [value.as_ptr() as usize as i64, 65536, 0],
            )
        },
        (wings_abi::STATUS_CANCELLED, 79)
    );
    assert_eq!(vm.used(), before);
}

#[test]
fn string_literal_storage_admission_rolls_back_at_all_three_levels() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    for level in 0..3 {
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant(limits).unwrap();
        let account = tenant.process(limits).unwrap();
        let mut heap = AotHeap::new(&account, 4).unwrap();
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        context.slow_path = Some(resume_one_step);
        let levels = [&vm, &tenant, &account];
        let charge = levels[level]
            .reserve(Resources {
                bytes: limits.bytes - levels[level].used().bytes - 4,
                ..Resources::default()
            })
            .unwrap();
        let before = levels.map(ResourceAccount::used);
        assert_eq!(
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [b"hello".as_ptr() as usize as i64, 5, 0],
                )
            },
            (STATUS_HEAP_EXHAUSTED, 79)
        );
        assert_eq!(levels.map(ResourceAccount::used), before);
        drop(charge);
        assert_eq!(
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [b"hello".as_ptr() as usize as i64, 5, 0],
                )
            }
            .0,
            STATUS_OK
        );
        drop((heap, account, tenant));
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn string_values_validate_utf8_boundaries_and_copy_independent_storage() {
    use wings_abi::{HEAP_STRING_BYTES, HEAP_STRING_FROM_BYTES, HEAP_STRING_LEN};
    for data in [
        Vec::new(),
        b"hello\0world".to_vec(),
        "中文😀e\u{301}".as_bytes().to_vec(),
        [vec![b'a'; 255], "😀中文".as_bytes().to_vec()].concat(),
        "😀".repeat(16384).into_bytes(),
    ] {
        let (vm, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        let original = raw_bytes(&mut heap, &data);
        heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
            .unwrap();
        let baseline = vm.used();
        let (status, string) = unsafe {
            bytes(
                &mut context,
                HEAP_STRING_FROM_BYTES,
                [original as i64, 0, 0],
            )
        };
        assert_eq!(status, STATUS_OK);
        assert_eq!(vm.used().bytes, baseline.bytes + data.len() as u64);
        let reference = heap.heap.import_reference(string).unwrap();
        assert_eq!(heap.heap.string_bytes(reference).unwrap(), data);
        assert!(heap.heap.bytes(reference).is_err());
        assert!(heap.heap.get(reference, 0).is_err());
        assert!(
            heap.commit_typed(wings_abi::ValueType::BytesRef, string as i64)
                .is_err()
        );
        heap.commit_typed(wings_abi::ValueType::StringRef, string as i64)
            .unwrap();
        assert_eq!(
            unsafe { bytes(&mut context, HEAP_STRING_LEN, [string as i64, 0, 0]) },
            (
                STATUS_OK,
                std::str::from_utf8(&data).unwrap().chars().count() as u64
            )
        );
        let (status, copy) =
            unsafe { bytes(&mut context, HEAP_STRING_BYTES, [string as i64, 0, 0]) };
        assert_eq!(status, STATUS_OK);
        let copy = heap.heap.import_reference(copy).unwrap();
        assert_eq!(heap.heap.bytes(copy).unwrap(), data);
        assert!(heap.heap.string_bytes(copy).is_err());
        assert!(
            heap.commit_typed(wings_abi::ValueType::StringRef, copy.encoded() as i64)
                .is_err()
        );
        assert!(heap.stats().collections > 0);
        drop(heap);
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn string_values_reject_invalid_utf8_wrong_tags_and_stale_references() {
    use wings_abi::{
        HEAP_STRING_BYTES, HEAP_STRING_FROM_BYTES, HEAP_STRING_LEN, STATUS_INVALID_STRING,
    };
    for data in [
        vec![0x80],
        vec![0xc0, 0xaf],
        vec![0xed, 0xa0, 0x80],
        vec![0xf4, 0x90, 0x80, 0x80],
        vec![0xe4, 0xb8],
        [vec![b'a'; 255], vec![0xe4, 0xb8]].concat(),
        [vec![b'a'; 256], vec![0xff]].concat(),
    ] {
        let (vm, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        let original = raw_bytes(&mut heap, &data);
        heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
            .unwrap();
        let baseline = vm.used();
        assert_eq!(
            unsafe {
                bytes(
                    &mut context,
                    HEAP_STRING_FROM_BYTES,
                    [original as i64, 0, 0],
                )
            },
            (STATUS_INVALID_STRING, 79)
        );
        for operation in [HEAP_STRING_BYTES, HEAP_STRING_LEN] {
            assert_eq!(
                unsafe { bytes(&mut context, operation, [original as i64, 0, 0]) },
                (STATUS_INVALID_ROOT, 79)
            );
        }
        assert_eq!(vm.used(), baseline);
        heap.committed = None;
        unsafe { heap.collect(std::ptr::null()) }.unwrap();
        assert_eq!(
            unsafe {
                bytes(
                    &mut context,
                    HEAP_STRING_FROM_BYTES,
                    [original as i64, 0, 0],
                )
            },
            (STATUS_INVALID_ROOT, 79)
        );
    }
}

#[test]
fn string_concatenation_keeps_both_roots_at_gc_checkpoints_and_enforces_limit() {
    use wings_abi::{
        HEAP_CONCAT_STRINGS, HEAP_STRING_FROM_BYTES, HEAP_STRING_LEN, STATUS_INVALID_STRING,
    };
    let (vm, mut heap) = fixture(8);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    let original = raw_bytes(&mut heap, &vec![b'a'; 32768]);
    heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
        .unwrap();
    let (status, string) = unsafe {
        bytes(
            &mut context,
            HEAP_STRING_FROM_BYTES,
            [original as i64, 0, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(wings_abi::ValueType::StringRef, string as i64)
        .unwrap();
    let (status, doubled) = unsafe {
        bytes(
            &mut context,
            HEAP_CONCAT_STRINGS,
            [string as i64, string as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let roots = [string, doubled];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots.as_ptr(),
        count: roots.len(),
    };
    context.roots = &frame;
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_STRING_LEN, [doubled as i64, 0, 0]) },
        (STATUS_OK, 65536)
    );
    let before = vm.used();
    assert_eq!(
        unsafe {
            bytes(
                &mut context,
                HEAP_CONCAT_STRINGS,
                [doubled as i64, string as i64, 0],
            )
        },
        (STATUS_INVALID_STRING, 79)
    );
    assert_eq!(vm.used(), before);
    assert_eq!(
        heap.heap
            .string_bytes(heap.heap.import_reference(doubled).unwrap())
            .unwrap(),
        vec![b'a'; 65536]
    );
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn string_copy_budget_and_cancellation_release_unpublished_reservations() {
    use wings_abi::{HEAP_CONCAT_STRINGS, HEAP_STRING_BYTES, HEAP_STRING_FROM_BYTES};
    for operation in [
        HEAP_STRING_FROM_BYTES,
        HEAP_STRING_BYTES,
        HEAP_CONCAT_STRINGS,
    ] {
        let budgets: &[u64] = if operation == HEAP_STRING_FROM_BYTES {
            &[0, 1, 2, 64, 128, 256, 258, 300, 512]
        } else {
            &[0, 1, 2, 64, 128, 256]
        };
        for &steps in budgets {
            let (vm, mut heap) = fixture(4);
            let flag = std::sync::atomic::AtomicU32::new(0);
            let mut context = context(&mut heap, &flag);
            context.slow_path = Some(resume_one_step);
            let original = raw_bytes(&mut heap, &vec![b'a'; 65536]);
            heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
                .unwrap();
            let (status, string) = unsafe {
                bytes(
                    &mut context,
                    HEAP_STRING_FROM_BYTES,
                    [original as i64, 0, 0],
                )
            };
            assert_eq!(status, STATUS_OK);
            let roots = [original, string];
            let frame = ShadowFrame {
                previous: std::ptr::null(),
                slots: roots.as_ptr(),
                count: roots.len(),
            };
            context.roots = &frame;
            let source = if operation == HEAP_STRING_FROM_BYTES {
                original
            } else {
                string
            };
            let other = if operation == HEAP_CONCAT_STRINGS {
                let empty = raw_bytes(&mut heap, &[]);
                let (status, empty) =
                    unsafe { bytes(&mut context, HEAP_STRING_FROM_BYTES, [empty as i64, 0, 0]) };
                assert_eq!(status, STATUS_OK);
                heap.commit_typed(wings_abi::ValueType::StringRef, empty as i64)
                    .unwrap();
                empty
            } else {
                0
            };
            // Warm up one full operation so the elastic heap table and the
            // incremental root array reach their steady-state capacities, then
            // collect the warm-up output. Measured usage must stay flat.
            context.remaining_steps = 4096;
            let (warm_status, _) =
                unsafe { bytes(&mut context, operation, [source as i64, other as i64, 0]) };
            assert_eq!(warm_status, STATUS_OK);
            unsafe { heap.collect(context.roots) }.unwrap();
            let before = vm.used();
            context.remaining_steps = steps;
            assert_eq!(
                unsafe { bytes(&mut context, operation, [source as i64, other as i64, 0]) },
                (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
            );
            assert_eq!(vm.used(), before);
            context.remaining_steps = 4096;
            flag.store(1, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(
                unsafe { bytes(&mut context, operation, [source as i64, other as i64, 0]) },
                (wings_abi::STATUS_CANCELLED, 79)
            );
            flag.store(0, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(vm.used(), before);
            drop(heap);
            assert_eq!(vm.used(), Resources::default());
        }
    }
}

#[test]
fn string_copy_admission_rejects_at_each_resource_level_without_leaking() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    for level in 0..3 {
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant(limits).unwrap();
        let account = tenant.process(limits).unwrap();
        let mut heap = AotHeap::new(&account, 4).unwrap();
        let original = raw_bytes(&mut heap, b"hello");
        heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
            .unwrap();
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        context.slow_path = Some(resume_one_step);
        let levels = [&vm, &tenant, &account];
        let guard = levels[level]
            .reserve(Resources {
                bytes: limits.bytes - levels[level].used().bytes - 4,
                ..Resources::default()
            })
            .unwrap();
        let before = levels.map(ResourceAccount::used);
        assert_eq!(
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_FROM_BYTES,
                    [original as i64, 0, 0],
                )
            },
            (STATUS_HEAP_EXHAUSTED, 79)
        );
        assert_eq!(levels.map(ResourceAccount::used), before);
        drop(guard);
        let (status, _) = unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STRING_FROM_BYTES,
                [original as i64, 0, 0],
            )
        };
        assert_eq!(status, STATUS_OK);
        drop((heap, account, tenant));
        assert_eq!(vm.used(), Resources::default());
    }
}

fn fixture(capacity: usize) -> (ResourceAccount, Box<AotHeap>) {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let records = [wings_abi::RecordSchema {
        name: "Box".into(),
        fields: vec![("value".into(), wings_abi::ValueType::Int)],
    }];
    (
        vm,
        AotHeap::new_with_records(&account, capacity, &records).unwrap(),
    )
}

fn context(heap: &mut AotHeap, flag: &std::sync::atomic::AtomicU32) -> ScalarContext {
    ScalarContext {
        control: flag,
        remaining_steps: 4096,
        slice_remaining: 1,
        slow_path: Some(collect_on_resume),
        data: std::ptr::null_mut(),
        stack_limit: 0,
        roots: std::ptr::null(),
        heap_call: None,
        heap_data: std::ptr::from_mut(heap).cast(),
        heap_slots: std::ptr::null_mut(),
        heap_free_bits: std::ptr::null_mut(),
        heap_capacity: 0,
        heap_free_hint: 0,
        heap_inline_allocs: 0,
        _heap_pad: 0,
        heap_empty_list: 0,
        effect_call: None,
        output: wings_abi::ScalarOutput::default(),
    }
}

unsafe extern "C" fn collect_on_resume(pointer: *mut ScalarContext) -> u32 {
    let context = unsafe { &mut *pointer };
    let heap = unsafe { &mut *context.heap_data.cast::<AotHeap>() };
    if unsafe { heap.collect(context.roots) }.is_err() {
        return STATUS_INVALID_ROOT;
    }
    context.slice_remaining = 1;
    STATUS_OK
}

unsafe extern "C" fn resume_one_step(pointer: *mut ScalarContext) -> u32 {
    unsafe { (*pointer).slice_remaining = 1 };
    STATUS_OK
}

#[test]
fn string_index_and_slice_keep_sources_live_through_every_gc_checkpoint() {
    for text in [
        String::new(),
        "Aé中😀Z\0e\u{301}".into(),
        "a".repeat(255) + "é中😀z",
        "a".repeat(65536),
    ] {
        let (vm, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        context.slow_path = Some(resume_one_step);
        let (status, source) = unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STRING_LITERAL,
                [text.as_ptr() as usize as i64, text.len() as i64, 0],
            )
        };
        assert_eq!(status, STATUS_OK);
        let roots = [source];
        let frame = ShadowFrame {
            previous: std::ptr::null(),
            slots: roots.as_ptr(),
            count: 1,
        };
        context.roots = &frame;
        context.slow_path = Some(collect_on_resume);
        let count = text.chars().count();
        let baseline = vm.used();
        for index in [0, 1, 255, 256, 257, count.saturating_sub(1)] {
            let Some(expected) = text.chars().nth(index) else {
                continue;
            };
            context.remaining_steps = 4096;
            assert_eq!(
                unsafe {
                    bytes(
                        &mut context,
                        wings_abi::HEAP_STRING_AT,
                        [source as i64, index as i64, 0],
                    )
                },
                (STATUS_OK, u64::from(expected))
            );
            assert_eq!(vm.used(), baseline);
        }
        for (start, length) in [
            (0, 0),
            (0, count),
            (count, 0),
            (count.saturating_sub(1), usize::from(count > 0)),
            (1.min(count), count.saturating_sub(2)),
            (255.min(count), 3.min(count.saturating_sub(255))),
        ] {
            context.remaining_steps = 4096;
            let (status, result) = unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_SLICE,
                    [source as i64, start as i64, length as i64],
                )
            };
            assert_eq!(status, STATUS_OK);
            assert_ne!(result, source);
            let reference = heap.heap.import_reference(result).unwrap();
            let expected: String = text.chars().skip(start).take(length).collect();
            assert_eq!(
                heap.heap.string_bytes(reference).unwrap(),
                expected.as_bytes()
            );
            unsafe { heap.collect(context.roots) }.unwrap();
            assert_eq!(vm.used(), baseline);
            assert_eq!(heap.stats().allocated, 1);
        }
        drop(heap);
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn string_index_and_slice_reject_bounds_budget_cancel_and_stale_types_without_output() {
    let (vm, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let text = "a".repeat(65536);
    let (status, source) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_LITERAL,
            [text.as_ptr() as usize as i64, text.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let baseline = vm.used();
    for (operation, start, length) in [
        (wings_abi::HEAP_STRING_AT, -1, 0),
        (wings_abi::HEAP_STRING_AT, 65536, 0),
        (wings_abi::HEAP_STRING_AT, i64::MAX, 0),
        (wings_abi::HEAP_STRING_SLICE, -1, 0),
        (wings_abi::HEAP_STRING_SLICE, 0, -1),
        (wings_abi::HEAP_STRING_SLICE, 65536, 1),
        (wings_abi::HEAP_STRING_SLICE, 65537, 0),
        (wings_abi::HEAP_STRING_SLICE, i64::MAX, i64::MAX),
    ] {
        context.remaining_steps = 4096;
        assert_eq!(
            unsafe { bytes(&mut context, operation, [source as i64, start, length]) },
            (wings_abi::STATUS_INVALID_STRING_INDEX, 79)
        );
        assert_eq!(vm.used(), baseline);
    }
    let utf8_text = "é".repeat(32768);
    let (utf8_status, utf8_source) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_LITERAL,
            [
                utf8_text.as_ptr() as usize as i64,
                utf8_text.len() as i64,
                0,
            ],
        )
    };
    assert_eq!(utf8_status, STATUS_OK);
    // Root both sources: with the small initial heap capacity, slice allocation
    // can trigger GC and would otherwise free them mid-test.
    let roots = [source, utf8_source];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots.as_ptr(),
        count: 2,
    };
    context.roots = &frame;
    // Warm up one full slice so the elastic heap table and the incremental
    // root array reach their steady-state capacities, then collect the output.
    context.remaining_steps = 4096;
    let (warm_status, _) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_SLICE,
            [source as i64, 0, 1024],
        )
    };
    assert_eq!(warm_status, STATUS_OK);
    unsafe { heap.collect(context.roots) }.unwrap();
    let baseline = vm.used();
    // ASCII HEAP_STRING_AT completes in O(1) (1 step); multi-byte UTF-8 scans 256B chunks.
    context.remaining_steps = 0;
    assert_eq!(
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STRING_AT,
                [source as i64, 65535, 0],
            )
        },
        (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
    );
    context.remaining_steps = 1;
    assert_eq!(
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STRING_AT,
                [source as i64, 65535, 0],
            )
        },
        (STATUS_OK, u64::from(b'a'))
    );
    for (target, operation, start, length, budgets) in [
        (
            utf8_source,
            wings_abi::HEAP_STRING_AT,
            32767,
            0,
            &[0, 1, 128, 255][..],
        ),
        (
            source,
            wings_abi::HEAP_STRING_SLICE,
            0,
            65536,
            &[0, 1, 256][..],
        ),
        (
            utf8_source,
            wings_abi::HEAP_STRING_SLICE,
            0,
            32768,
            &[0, 1, 256, 300][..],
        ),
    ] {
        for steps in budgets {
            context.remaining_steps = *steps;
            assert_eq!(
                unsafe { bytes(&mut context, operation, [target as i64, start, length]) },
                (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
            );
            assert_eq!(vm.used(), baseline);
        }
        context.remaining_steps = 4096;
        flag.store(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            unsafe { bytes(&mut context, operation, [target as i64, start, length]) },
            (wings_abi::STATUS_CANCELLED, 79)
        );
        flag.store(0, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(vm.used(), baseline);
    }
    let (status, wrong_type) =
        unsafe { bytes(&mut context, wings_abi::HEAP_FILL_BYTES, [0, 0, 0]) };
    assert_eq!(status, STATUS_OK);
    for operation in [wings_abi::HEAP_STRING_AT, wings_abi::HEAP_STRING_SLICE] {
        assert_eq!(
            unsafe { bytes(&mut context, operation, [wrong_type as i64, 0, 0]) },
            (STATUS_INVALID_ROOT, 79)
        );
    }
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    for operation in [wings_abi::HEAP_STRING_AT, wings_abi::HEAP_STRING_SLICE] {
        assert_eq!(
            unsafe { bytes(&mut context, operation, [source as i64, 0, 0]) },
            (STATUS_INVALID_ROOT, 79)
        );
    }
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn string_equality_compares_contents_without_allocating_and_survives_every_gc_checkpoint() {
    let cases = [
        (String::new(), String::new(), true),
        ("中😀\0".into(), "中😀\0".into(), true),
        ("é".into(), "e\u{301}".into(), false),
        ("a".repeat(65536), "a".repeat(65536), true),
        ("a".repeat(255), "a".repeat(255), true),
        ("a".repeat(256), "a".repeat(256), true),
        ("a".repeat(257), "a".repeat(257), true),
        ("b".to_string() + &"a".repeat(256), "a".repeat(257), false),
        ("a".repeat(65535) + "b", "a".repeat(65536), false),
        ("a".repeat(256), "a".repeat(257), false),
    ];
    for (first, second, expected) in cases {
        let (vm, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        context.slow_path = Some(resume_one_step);
        let mut sources = [0; 2];
        for (index, value) in [first, second].iter().enumerate() {
            let (status, reference) = unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [value.as_ptr() as usize as i64, value.len() as i64, 0],
                )
            };
            assert_eq!(status, STATUS_OK);
            sources[index] = reference;
        }
        assert_ne!(sources[0], sources[1]);
        let frame = ShadowFrame {
            previous: std::ptr::null(),
            slots: sources.as_ptr(),
            count: 2,
        };
        context.roots = &frame;
        context.slow_path = Some(collect_on_resume);
        // Warm up the incremental root array so byte equality measures leaks only.
        unsafe { heap.collect(context.roots) }.unwrap();
        let before = vm.used();
        assert_eq!(
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_EQUAL_STRINGS,
                    [sources[0] as i64, sources[1] as i64, 0],
                )
            },
            (STATUS_OK, u64::from(expected))
        );
        assert_eq!(vm.used(), before);
        assert!(heap.stats().collections > 0);
        drop(heap);
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn string_equality_checks_budget_cancel_invalid_types_and_stale_roots_without_output_commit() {
    let (vm, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let value = "a".repeat(65536);
    let (status, source) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_LITERAL,
            [value.as_ptr() as usize as i64, value.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let (status, peer) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_LITERAL,
            [value.as_ptr() as usize as i64, value.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let before = vm.used();
    // Identical handle short-circuits in 1 step after the upfront checkpoint.
    context.remaining_steps = 1;
    assert_eq!(
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_EQUAL_STRINGS,
                [source as i64, source as i64, 0],
            )
        },
        (STATUS_OK, 1)
    );
    for steps in [0, 1, 128, 256] {
        context.remaining_steps = steps;
        assert_eq!(
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_EQUAL_STRINGS,
                    [source as i64, peer as i64, 0],
                )
            },
            (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
        );
        assert_eq!(vm.used(), before);
    }
    context.remaining_steps = 4096;
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_EQUAL_STRINGS,
                [source as i64, source as i64, 0],
            )
        },
        (wings_abi::STATUS_CANCELLED, 79)
    );
    flag.store(0, std::sync::atomic::Ordering::SeqCst);
    let (status, wrong_type) =
        unsafe { bytes(&mut context, wings_abi::HEAP_FILL_BYTES, [0, 0, 0]) };
    assert_eq!(status, STATUS_OK);
    for operands in [
        [wrong_type as i64, source as i64, 0],
        [source as i64, wrong_type as i64, 0],
        [0, source as i64, 0],
    ] {
        assert_eq!(
            unsafe { bytes(&mut context, wings_abi::HEAP_EQUAL_STRINGS, operands) },
            (STATUS_INVALID_ROOT, 79)
        );
    }
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_EQUAL_STRINGS,
                [source as i64, source as i64, 0],
            )
        },
        (STATUS_INVALID_ROOT, 79)
    );
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn string_exports_retain_types_and_enforce_combined_limits_and_cleanup() {
    let (vm, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let text = "😀".repeat(16384);
    let (status, source) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_LITERAL,
            [text.as_ptr() as usize as i64, text.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(wings_abi::ValueType::StringRef, source as i64)
        .unwrap();
    let baseline = vm.used();
    assert!(matches!(
        unsafe { export_buffers(&mut context, &mut [source as i64], 1, 0) },
        Err(STATUS_INVALID_ROOT)
    ));
    assert!(matches!(
        unsafe { export_buffers(&mut context, &mut [source as i64], 1, 1) },
        Err(STATUS_INVALID_CONTROL)
    ));
    assert!(matches!(
        unsafe { export_buffers(&mut context, &mut [source as i64], 0, 2) },
        Err(STATUS_INVALID_CONTROL)
    ));
    assert!(matches!(
        unsafe { export_buffers(&mut context, &mut [source as i64; 2], 0, 3) },
        Err(wings_abi::STATUS_SEND_REJECTED)
    ));
    for steps in [0, 1, 128, 256] {
        context.remaining_steps = steps;
        assert!(matches!(
            unsafe { export_buffers(&mut context, &mut [source as i64], 0, 1) },
            Err(wings_abi::STATUS_BUDGET_EXHAUSTED)
        ));
        assert_eq!(vm.used(), baseline);
    }
    context.remaining_steps = 4096;
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        unsafe { export_buffers(&mut context, &mut [source as i64], 0, 1) },
        Err(wings_abi::STATUS_CANCELLED)
    ));
    assert_eq!(vm.used(), baseline);
    flag.store(0, std::sync::atomic::Ordering::SeqCst);
    let mut arguments = [source as i64];
    let payload = unsafe { export_buffers(&mut context, &mut arguments, 0, 1) }.unwrap();
    assert_eq!(payload.string_mask, 1);
    assert!(payload.valid(&arguments, 1));
    assert_eq!(payload.as_slice(), text.as_bytes());
    assert_eq!(vm.used().bytes, baseline.bytes + 65536);
    drop(heap);
    assert_eq!(vm.used().bytes, 65536);
    drop(payload);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn mixed_string_imports_validate_utf8_and_preserve_incoming_gc_roots() {
    let (vm, mut heap) = fixture(4);
    for _ in 0..4 {
        heap.heap
            .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(0)])
            .unwrap();
    }
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    let text = "a".repeat(255) + "中😀\0";
    let mut payload = BytePayload::new(heap.account(), 7, text.len() + 2).unwrap();
    payload.string_mask = 5;
    payload.data.extend_from_slice(text.as_bytes());
    payload.data.extend_from_slice(&[255, 0]);
    let mut arguments = [
        ListPayload::encode(0, text.len()),
        ListPayload::encode(text.len(), 2),
        ListPayload::encode(text.len() + 2, 0),
    ];
    unsafe {
        import_arguments(
            &mut context,
            &mut arguments,
            &ListPayload::default(),
            &payload,
        )
    }
    .unwrap();
    for (index, expected) in [(0, text.as_bytes()), (2, &[][..])] {
        let reference = heap.heap.import_reference(arguments[index] as u64).unwrap();
        assert_eq!(heap.heap.string_bytes(reference).unwrap(), expected);
        assert!(heap.heap.bytes(reference).is_err());
    }
    let reference = heap.heap.import_reference(arguments[1] as u64).unwrap();
    assert_eq!(heap.heap.bytes(reference).unwrap(), &[255, 0]);
    assert!(heap.heap.string_bytes(reference).is_err());
    heap.clear_incoming();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    let baseline = vm.used();
    payload.string_mask = 7;
    let mut invalid = [
        ListPayload::encode(0, text.len()),
        ListPayload::encode(text.len(), 2),
        ListPayload::encode(text.len() + 2, 0),
    ];
    assert_eq!(
        unsafe {
            import_arguments(
                &mut context,
                &mut invalid,
                &ListPayload::default(),
                &payload,
            )
        },
        Err(wings_abi::STATUS_INVALID_STRING)
    );
    heap.clear_incoming();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(vm.used(), baseline);
    payload.string_mask = 8;
    assert!(!payload.valid(&invalid, 7));
    drop((payload, heap));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn string_import_budget_cancel_and_three_level_admission_roll_back() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    for level in 0..3 {
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant(limits).unwrap();
        let account = tenant.process(limits).unwrap();
        let mut heap = AotHeap::new(&account, 4).unwrap();
        let mut payload = BytePayload::new(&account, 1, 65536).unwrap();
        payload.string_mask = 1;
        payload.data.resize(65536, 97);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        context.slow_path = Some(resume_one_step);
        let levels = [&vm, &tenant, &account];
        let guard = levels[level]
            .reserve(Resources {
                bytes: limits.bytes - levels[level].used().bytes - 4,
                ..Resources::default()
            })
            .unwrap();
        let baseline = levels.map(ResourceAccount::used);
        let encoded = ListPayload::encode(0, 65536);
        assert_eq!(
            unsafe {
                import_arguments(
                    &mut context,
                    &mut [encoded],
                    &ListPayload::default(),
                    &payload,
                )
            },
            Err(STATUS_HEAP_EXHAUSTED)
        );
        assert_eq!(levels.map(ResourceAccount::used), baseline);
        drop(guard);
        let baseline = levels.map(ResourceAccount::used);
        for steps in [0, 1, 64, 128, 256, 257] {
            context.remaining_steps = steps;
            assert_eq!(
                unsafe {
                    import_arguments(
                        &mut context,
                        &mut [encoded],
                        &ListPayload::default(),
                        &payload,
                    )
                },
                Err(wings_abi::STATUS_BUDGET_EXHAUSTED)
            );
            assert_eq!(levels.map(ResourceAccount::used), baseline);
        }
        context.remaining_steps = 4096;
        flag.store(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            unsafe {
                import_arguments(
                    &mut context,
                    &mut [encoded],
                    &ListPayload::default(),
                    &payload,
                )
            },
            Err(wings_abi::STATUS_CANCELLED)
        );
        assert_eq!(levels.map(ResourceAccount::used), baseline);
        flag.store(0, std::sync::atomic::Ordering::SeqCst);
        unsafe {
            import_arguments(
                &mut context,
                &mut [encoded],
                &ListPayload::default(),
                &payload,
            )
        }
        .unwrap();
        heap.clear_incoming();
        unsafe { heap.collect(std::ptr::null()) }.unwrap();
        // The incoming-parameter cache and grown root array are lazily charged;
        // idle compaction releases them and refunds their bytes.
        heap.release_idle_caches();
        assert_eq!(levels.map(ResourceAccount::used), baseline);
        drop((payload, heap, account, tenant));
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn byte_exports_are_independent_accounted_and_bounded_before_publication() {
    let (vm, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    let (status, source) =
        unsafe { bytes(&mut context, wings_abi::HEAP_FILL_BYTES, [65536, 201, 0]) };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(wings_abi::ValueType::BytesRef, source as i64)
        .unwrap();
    let baseline = vm.used();
    let mut arguments = [source as i64];
    let payload = unsafe { export_bytes(&mut context, &mut arguments, 1) }.unwrap();
    assert!(payload.valid(&arguments, 1));
    assert_eq!(payload.as_slice(), vec![201; MAX_MESSAGE_BYTES].as_slice());
    assert_eq!(vm.used().bytes, baseline.bytes + MAX_MESSAGE_BYTES as u64);
    let mut arguments = [source as i64, source as i64];
    assert!(matches!(
        unsafe { export_bytes(&mut context, &mut arguments, 3) },
        Err(wings_abi::STATUS_SEND_REJECTED)
    ));
    assert_eq!(vm.used().bytes, baseline.bytes + MAX_MESSAGE_BYTES as u64);
    for steps in [0, 2, 32, 128, 256] {
        context.remaining_steps = steps;
        let mut arguments = [source as i64];
        assert!(matches!(
            unsafe { export_bytes(&mut context, &mut arguments, 1) },
            Err(wings_abi::STATUS_BUDGET_EXHAUSTED)
        ));
        assert_eq!(vm.used().bytes, baseline.bytes + MAX_MESSAGE_BYTES as u64);
    }
    context.remaining_steps = 4096;
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        unsafe { export_bytes(&mut context, &mut [source as i64], 1) },
        Err(wings_abi::STATUS_CANCELLED)
    ));
    flag.store(0, std::sync::atomic::Ordering::SeqCst);
    heap.committed = None;
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    assert_eq!(payload.as_slice(), vec![201; MAX_MESSAGE_BYTES].as_slice());
    drop(heap);
    assert_eq!(vm.used().bytes, MAX_MESSAGE_BYTES as u64);
    drop(payload);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn byte_imports_root_mixed_arguments_at_every_copy_and_collection_checkpoint() {
    let (vm, mut heap) = fixture(6);
    for _ in 0..6 {
        heap.heap
            .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(0)])
            .unwrap();
    }
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    let mut bytes = BytePayload::new(heap.account(), 0b11001, MAX_MESSAGE_BYTES).unwrap();
    bytes
        .data
        .extend((0..MAX_MESSAGE_BYTES).map(|index| (index % 251) as u8));
    let mut list_values = crate::message_values::ListValues::default();
    list_values.try_extend(&[i64::MIN, i64::MAX]).unwrap();
    let lists = ListPayload {
        mask: 4,
        values: list_values,
    };
    let mut arguments = [
        ListPayload::encode(0, 32768),
        17,
        ListPayload::encode(0, 2),
        ListPayload::encode(32768, 32768),
        ListPayload::encode(65536, 0),
    ];
    unsafe { import_arguments(&mut context, &mut arguments, &lists, &bytes) }.unwrap();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 6);
    assert_eq!(arguments[1], 17);
    for (index, expected) in [
        (0, &bytes.data[..32768]),
        (3, &bytes.data[32768..]),
        (4, &bytes.data[0..0]),
    ] {
        let reference = heap.heap.import_reference(arguments[index] as u64).unwrap();
        assert_eq!(heap.heap.bytes(reference).unwrap(), expected);
    }
    let Some((first, tail)) = heap.list_node(arguments[2]).unwrap() else {
        panic!("missing imported list")
    };
    assert_eq!(first, i64::MIN);
    assert_eq!(heap.list_node(tail).unwrap().unwrap().0, i64::MAX);
    heap.clear_incoming();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    assert_eq!(bytes.data.len(), MAX_MESSAGE_BYTES);
    drop((heap, bytes));
    assert_eq!(vm.used(), Resources::default());
}

unsafe fn bytes(context: &mut ScalarContext, operation: u32, arguments: [i64; 3]) -> (u32, u64) {
    let mut output = 79;
    let status = unsafe {
        heap_call(
            context,
            operation,
            arguments.as_ptr() as usize as u64,
            &mut output,
        )
    };
    (status, output)
}

#[test]
fn byte_calls_keep_source_live_through_every_copy_checkpoint_and_validate_shape() {
    use wings_abi::{
        HEAP_BYTE_AT, HEAP_BYTES_LEN, HEAP_FILL_BYTES, HEAP_REPLACE_BYTE, STATUS_INVALID_BYTES,
    };
    let (vm, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    let (status, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [65536, 255, 0]) };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
        .unwrap();
    let (status, replaced) =
        unsafe { bytes(&mut context, HEAP_REPLACE_BYTE, [original as i64, 32768, 7]) };
    assert_eq!(status, STATUS_OK);
    assert!(heap.stats().collections > 500);
    let slots = [replaced];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: 1,
    };
    context.roots = &frame;
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_BYTES_LEN, [replaced as i64, 0, 0]) },
        (STATUS_OK, 65536)
    );
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_BYTE_AT, [replaced as i64, 32768, 0]) },
        (STATUS_OK, 7)
    );
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_BYTE_AT, [original as i64, 32768, 0]) },
        (STATUS_OK, 255)
    );
    let baseline = vm.used();
    for (operation, arguments) in [
        (HEAP_FILL_BYTES, [-1, 0, 0]),
        (HEAP_FILL_BYTES, [65537, 0, 0]),
        (HEAP_FILL_BYTES, [0, -1, 0]),
        (HEAP_FILL_BYTES, [1, 256, 0]),
        (HEAP_BYTE_AT, [original as i64, -1, 0]),
        (HEAP_BYTE_AT, [original as i64, 65536, 0]),
        (HEAP_REPLACE_BYTE, [original as i64, 0, -1]),
        (HEAP_REPLACE_BYTE, [original as i64, 0, 256]),
    ] {
        assert_eq!(
            unsafe { bytes(&mut context, operation, arguments) },
            (STATUS_INVALID_BYTES, 79)
        );
        assert_eq!(vm.used(), baseline);
    }
    assert!(
        heap.commit_typed(wings_abi::ValueType::RecordRef(0), original as i64)
            .is_err()
    );
    assert!(heap.commit_list(original as i64).is_err());
    let record = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(3)])
        .unwrap();
    assert_eq!(
        unsafe {
            bytes(
                &mut context,
                HEAP_BYTES_LEN,
                [record.encoded() as i64, 0, 0],
            )
        },
        (STATUS_INVALID_ROOT, 79)
    );
    assert!(
        heap.commit_typed(wings_abi::ValueType::BytesRef, record.encoded() as i64)
            .is_err()
    );
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn byte_builder_budget_and_cancellation_release_unpublished_data_at_every_chunk() {
    use wings_abi::{
        HEAP_FILL_BYTES, HEAP_REPLACE_BYTE, HEAP_REPLACE_I64_BE, STATUS_BUDGET_EXHAUSTED,
        STATUS_CANCELLED,
    };
    for budget in [0, 1, 2, 16, 64, 128, 255, 256] {
        let (vm, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        context.slow_path = Some(resume_one_step);
        let (_, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [65536, 9, 0]) };
        heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
            .unwrap();
        let baseline = vm.used();
        for operation in [HEAP_FILL_BYTES, HEAP_REPLACE_BYTE, HEAP_REPLACE_I64_BE] {
            context.remaining_steps = budget;
            context.slice_remaining = 1;
            let arguments = if operation == HEAP_FILL_BYTES {
                [65536, 7, 0]
            } else {
                [original as i64, 42, 7]
            };
            assert_eq!(
                unsafe { bytes(&mut context, operation, arguments) },
                (STATUS_BUDGET_EXHAUSTED, 79)
            );
            assert_eq!(vm.used(), baseline);
            assert_eq!(heap.stats().allocated, 1);
        }
        flag.store(1, std::sync::atomic::Ordering::SeqCst);
        context.remaining_steps = 4096;
        assert_eq!(
            unsafe { bytes(&mut context, HEAP_FILL_BYTES, [65536, 1, 0]) },
            (STATUS_CANCELLED, 79)
        );
        assert_eq!(vm.used(), baseline);
        drop(heap);
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn byte_i64_access_is_big_endian_signed_unaligned_immutable_and_rooted() {
    use wings_abi::{HEAP_FILL_BYTES, HEAP_READ_I64_BE, HEAP_REPLACE_I64_BE};
    for value in [i64::MIN, -65537, -1, 0, 1, 65537, i64::MAX] {
        for offset in [0, 1, 8] {
            let (vm, mut heap) = fixture(4);
            let flag = std::sync::atomic::AtomicU32::new(0);
            let mut context = context(&mut heap, &flag);
            let (status, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [16, 0, 0]) };
            assert_eq!(status, STATUS_OK);
            heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
                .unwrap();
            let (status, replacement) = unsafe {
                bytes(
                    &mut context,
                    HEAP_REPLACE_I64_BE,
                    [original as i64, offset, value],
                )
            };
            assert_eq!(status, STATUS_OK);
            let original_ref = heap.heap.import_reference(original).unwrap();
            let replacement_ref = heap.heap.import_reference(replacement).unwrap();
            assert_eq!(heap.heap.bytes(original_ref).unwrap(), [0; 16]);
            let mut expected = [0; 16];
            expected[offset as usize..offset as usize + 8].copy_from_slice(&value.to_be_bytes());
            assert_eq!(heap.heap.bytes(replacement_ref).unwrap(), expected);
            assert_eq!(
                unsafe {
                    bytes(
                        &mut context,
                        HEAP_READ_I64_BE,
                        [replacement as i64, offset, 0],
                    )
                },
                (STATUS_OK, value as u64)
            );
            heap.commit_typed(wings_abi::ValueType::BytesRef, replacement as i64)
                .unwrap();
            unsafe { heap.collect(std::ptr::null()) }.unwrap();
            assert_eq!(heap.stats().allocated, 1);
            assert_eq!(heap.heap.bytes(replacement_ref).unwrap(), expected);
            drop(heap);
            assert_eq!(vm.used(), Resources::default());
        }
    }
}

#[test]
fn byte_i64_range_rejections_do_not_allocate_or_change_output() {
    use wings_abi::{HEAP_FILL_BYTES, HEAP_READ_I64_BE, HEAP_REPLACE_I64_BE, STATUS_INVALID_BYTES};
    for length in [0, 1, 7, 8, 16] {
        let (vm, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        let (status, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [length, 255, 0]) };
        assert_eq!(status, STATUS_OK);
        heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
            .unwrap();
        let baseline = vm.used();
        for offset in [i64::MIN, -1, length.saturating_sub(7), length, i64::MAX] {
            for operation in [HEAP_READ_I64_BE, HEAP_REPLACE_I64_BE] {
                assert_eq!(
                    unsafe { bytes(&mut context, operation, [original as i64, offset, i64::MIN]) },
                    (STATUS_INVALID_BYTES, 79)
                );
                assert_eq!(vm.used(), baseline);
                assert_eq!(heap.stats().allocated, 1);
            }
        }
        drop(heap);
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn zero_bytes_and_slot_gc_retry_keep_control_and_data_charges_separate() {
    use wings_abi::{HEAP_BYTE_AT, HEAP_BYTES_LEN, HEAP_FILL_BYTES, STATUS_INVALID_BYTES};
    let (vm, mut heap) = fixture(1);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let baseline = vm.used();
    let (status, empty) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [0, 0, 0]) };
    assert_eq!(status, STATUS_OK);
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_BYTES_LEN, [empty as i64, 0, 0]) },
        (STATUS_OK, 0)
    );
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_BYTE_AT, [empty as i64, 0, 0]) },
        (STATUS_INVALID_BYTES, 79)
    );
    assert_eq!(vm.used(), baseline);
    let (status, next) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [512, 9, 0]) };
    assert_eq!(status, STATUS_OK);
    assert_ne!(empty, next);
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.stats().collections, 1);
    assert_eq!(vm.used().bytes, baseline.bytes + 512);
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn byte_quota_retry_reclaims_only_unreachable_data_and_rejects_live_overflow() {
    use wings_abi::{HEAP_FILL_BYTES, HEAP_REPLACE_BYTE};
    let (vm, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let baseline = vm.used();
    let guard = vm
        .reserve(Resources {
            bytes: (1 << 20) - baseline.bytes - 512,
            ..Resources::default()
        })
        .unwrap();
    let (status, stale) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [512, 1, 0]) };
    assert_eq!(status, STATUS_OK);
    let (status, current) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [512, 2, 0]) };
    assert_eq!(status, STATUS_OK);
    assert_ne!(stale, current);
    assert_eq!(heap.stats().collections, 1);
    assert_eq!(heap.stats().allocated, 1);
    heap.commit_typed(wings_abi::ValueType::BytesRef, current as i64)
        .unwrap();
    let full = vm.used();
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_REPLACE_BYTE, [current as i64, 0, 3]) },
        (STATUS_HEAP_EXHAUSTED, 79)
    );
    assert_eq!(vm.used(), full);
    assert_eq!(heap.stats().collections, 2);
    assert_eq!(heap.stats().allocated, 1);
    let reference = heap.heap.import_reference(current).unwrap();
    assert_eq!(heap.heap.bytes(reference).unwrap(), [2; 512]);
    drop(guard);
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn list_exports_poll_each_node_keep_source_roots_and_reject_stale_layouts() {
    let (vm, mut heap) = fixture(68);
    let mut tail = heap
        .heap
        .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
        .unwrap();
    for value in 0..65 {
        tail = heap
            .heap
            .allocate(
                heap.heap.layout_for_index(1),
                &[RecordValue::Int(value), RecordValue::Ref(tail)],
            )
            .unwrap();
    }
    let nodes = [tail.encoded()];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: nodes.as_ptr(),
        count: 1,
    };
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.roots = &frame;
    let mut arguments = [tail.encoded() as i64];
    assert!(matches!(
        unsafe { export_lists(&mut context, &mut arguments, 1) },
        Err(wings_abi::STATUS_SEND_REJECTED)
    ));
    assert_eq!(arguments[0], tail.encoded() as i64);
    let Some((_, shorter)) = heap.list_node(tail.encoded() as i64).unwrap() else {
        panic!("expected nonempty list")
    };
    let mut arguments = [shorter];
    context.remaining_steps = 65;
    let payload = unsafe { export_lists(&mut context, &mut arguments, 1) }.unwrap();
    assert!(payload.valid(&arguments, 1));
    assert_eq!(context.remaining_steps, 0);
    assert_eq!(payload.len(), 64);
    assert_eq!(
        payload.values.as_slice(),
        (0..64i64).rev().collect::<Vec<_>>().as_slice()
    );
    let mut arguments = [shorter];
    context.remaining_steps = 2;
    assert!(matches!(
        unsafe { export_lists(&mut context, &mut arguments, 1) },
        Err(wings_abi::STATUS_BUDGET_EXHAUSTED)
    ));
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        unsafe { export_lists(&mut context, &mut arguments, 1) },
        Err(wings_abi::STATUS_CANCELLED)
    ));
    flag.store(0, std::sync::atomic::Ordering::SeqCst);
    context.remaining_steps = 4096;
    let record = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(9)])
        .unwrap();
    let mut arguments = [record.encoded() as i64];
    context.slice_remaining = 1;
    assert!(matches!(
        unsafe { export_lists(&mut context, &mut arguments, 1) },
        Err(STATUS_INVALID_ROOT)
    ));
    context.roots = std::ptr::null();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    let mut arguments = [shorter];
    assert!(matches!(
        unsafe { export_lists(&mut context, &mut arguments, 1) },
        Err(STATUS_INVALID_ROOT)
    ));
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn list_imports_root_each_tail_and_prior_mixed_arguments_at_every_checkpoint() {
    let (vm, mut heap) = fixture(8);
    for _ in 0..8 {
        heap.heap
            .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(0)])
            .unwrap();
    }
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 0;
    let payload = ListPayload {
        mask: 0b10101,
        values: {
            let mut values = crate::message_values::ListValues::default();
            values.try_extend(&[i64::MIN, i64::MAX, -7, 9]).unwrap();
            values
        },
    };
    let mut arguments = [
        ListPayload::encode(0, 2),
        17,
        ListPayload::encode(2, 2),
        1,
        ListPayload::encode(4, 0),
    ];
    unsafe {
        import_arguments(
            &mut context,
            &mut arguments,
            &payload,
            &BytePayload::default(),
        )
    }
    .unwrap();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(arguments[1], 17);
    assert_eq!(heap.stats().allocated, 7);
    for (index, expected) in [(0, vec![i64::MIN, i64::MAX]), (2, vec![-7, 9]), (4, vec![])] {
        let mut current = arguments[index];
        for value in expected {
            let Some((actual, tail)) = heap.list_node(current).unwrap() else {
                panic!("short list")
            };
            assert_eq!(actual, value);
            current = tail;
        }
        assert_eq!(heap.list_node(current).unwrap(), None);
    }
    heap.clear_incoming();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    let mut arguments = [0; 64];
    let empty_payload = ListPayload {
        mask: u64::MAX,
        ..ListPayload::default()
    };
    context.remaining_steps = 4096;
    context.slow_path = Some(resume_one_step);
    assert_eq!(
        unsafe {
            import_arguments(
                &mut context,
                &mut arguments,
                &empty_payload,
                &BytePayload::default(),
            )
        },
        Err(STATUS_HEAP_EXHAUSTED)
    );
    assert_eq!(heap.stats().allocated, 8);
    heap.clear_incoming();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn all_64_empty_list_parameters_have_independent_incoming_roots() {
    let (vm, mut heap) = fixture(64);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    let mut arguments = [0; 64];
    let payload = ListPayload {
        mask: u64::MAX,
        ..ListPayload::default()
    };
    unsafe {
        import_arguments(
            &mut context,
            &mut arguments,
            &payload,
            &BytePayload::default(),
        )
    }
    .unwrap();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 64);
    for argument in arguments {
        assert_eq!(heap.list_node(argument).unwrap(), None);
    }
    heap.clear_incoming();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn incoming_parameters_survive_gc_before_entry_and_later_parameter_allocation() {
    let (vm, mut heap) = fixture(3);
    let committed = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(7)])
        .unwrap();
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        committed.encoded() as i64,
    )
    .unwrap();
    heap.heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(8)])
        .unwrap();
    heap.heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(9)])
        .unwrap();
    let control = std::sync::atomic::AtomicU32::new(0);
    let mut context = ScalarContext {
        control: &control,
        remaining_steps: 128,
        slice_remaining: 128,
        slow_path: None,
        data: std::ptr::null_mut(),
        stack_limit: 0,
        roots: std::ptr::null(),
        heap_call: None,
        heap_data: std::ptr::from_mut(&mut *heap).cast(),
        heap_slots: std::ptr::null_mut(),
        heap_free_bits: std::ptr::null_mut(),
        heap_capacity: 0,
        heap_free_hint: 0,
        heap_inline_allocs: 0,
        _heap_pad: 0,
        heap_empty_list: 0,
        effect_call: None,
        output: wings_abi::ScalarOutput::default(),
    };
    let mut arguments = [0, 0];
    let lists = ListPayload {
        mask: 3,
        ..ListPayload::default()
    };
    unsafe {
        import_arguments(
            &mut context,
            &mut arguments,
            &lists,
            &BytePayload::default(),
        )
    }
    .unwrap();
    assert_eq!(heap.list_node(arguments[0]), Ok(None));
    assert_eq!(heap.list_node(arguments[1]), Ok(None));
    let first = heap.heap.import_reference(arguments[0] as u64).unwrap();
    let second = heap.heap.import_reference(arguments[1] as u64).unwrap();
    *heap.ensure_incoming().unwrap() = std::array::from_fn(|index| {
        if index % 2 == 0 {
            first.encoded()
        } else {
            second.encoded()
        }
    });
    let frame_slots = [arguments[1] as u64; MAX_SHADOW_ROOTS];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: frame_slots.as_ptr(),
        count: frame_slots.len(),
    };
    unsafe { heap.collect(&frame) }.unwrap();
    assert_eq!(heap.stats().allocated, 3);
    assert_eq!(heap.list_node(arguments[0]), Ok(None));
    heap.clear_incoming();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.list_node(arguments[0]), Err(STATUS_INVALID_ROOT));
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn typed_state_roots_reject_other_shapes_and_trace_list_tails() {
    let (vm, mut heap) = fixture(5);
    let empty = heap
        .heap
        .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
        .unwrap();
    let tail = heap
        .heap
        .allocate(
            heap.heap.layout_for_index(1),
            &[RecordValue::Int(7), RecordValue::Ref(empty)],
        )
        .unwrap();
    let head = heap
        .heap
        .allocate(
            heap.heap.layout_for_index(1),
            &[RecordValue::Int(11), RecordValue::Ref(tail)],
        )
        .unwrap();
    let record = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(99)])
        .unwrap();
    assert!(heap.commit_list(record.encoded() as i64).is_err());
    assert!(
        heap.commit_typed(wings_abi::ValueType::RecordRef(0), head.encoded() as i64)
            .is_err()
    );
    heap.commit_list(head.encoded() as i64).unwrap();
    let used = vm.used();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 3);
    assert!(heap.heap.get(record, 0).is_err());
    assert_eq!(heap.heap.get(tail, 0).unwrap(), RecordValue::Int(7));
    heap.commit_list(empty.encoded() as i64).unwrap();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 1);
    assert!(heap.commit_list(head.encoded() as i64).is_err());
    assert_eq!(vm.used(), used);
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn committed_root_is_independent_from_sixty_four_compiler_slots() {
    let (vm, mut heap) = fixture(2);
    let committed = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(7)])
        .unwrap();
    let candidate = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(9)])
        .unwrap();
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        committed.encoded() as i64,
    )
    .unwrap();
    let slots = [candidate.encoded(); MAX_SHADOW_ROOTS];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: slots.len(),
    };
    unsafe { heap.collect(&frame) }.unwrap();
    assert_eq!(heap.stats().allocated, 2);
    let invalid_slots = [0];
    let invalid = ShadowFrame {
        previous: &frame,
        slots: invalid_slots.as_ptr(),
        count: 1,
    };
    let before = heap.stats();
    assert!(unsafe { heap.collect(&invalid) }.is_err());
    assert_eq!(heap.stats(), before);
    assert_eq!(heap.heap.get(committed, 0).unwrap(), RecordValue::Int(7));
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        candidate.encoded() as i64,
    )
    .unwrap();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 1);
    assert!(heap.heap.get(committed, 0).is_err());
    assert!(
        heap.commit_typed(
            wings_abi::ValueType::RecordRef(0),
            committed.encoded() as i64
        )
        .is_err()
    );
    assert_eq!(heap.committed, Some(candidate));
    assert!(
        heap.commit_typed(wings_abi::ValueType::RecordRef(0), 0)
            .is_err()
    );
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.heap.get(candidate, 0).unwrap(), RecordValue::Int(9));
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn nested_compiler_frames_keep_only_explicit_references() {
    let (vm, mut heap) = fixture(3);
    let first = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(11)])
        .unwrap();
    let second = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(22)])
        .unwrap();
    let dead = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(33)])
        .unwrap();
    let parent_slots = [first.encoded()];
    let parent = ShadowFrame {
        previous: std::ptr::null(),
        slots: parent_slots.as_ptr(),
        count: 1,
    };
    let child_slots = [second.encoded(), first.encoded()];
    let child = ShadowFrame {
        previous: &parent,
        slots: child_slots.as_ptr(),
        count: 2,
    };
    let charged = vm.used();
    unsafe { heap.collect(&child) }.unwrap();
    assert_eq!(heap.stats().allocated, 2);
    assert!(heap.heap.get(dead, 0).is_err());
    unsafe { heap.collect(&parent) }.unwrap();
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.heap.get(first, 0).unwrap(), RecordValue::Int(11));
    assert!(heap.heap.get(second, 0).is_err());
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    // Root array growth is incremental; idle compaction refunds the retained
    // capacity, after which usage must match the pre-collection charge exactly.
    assert!(heap.roots.shrink_to_min());
    assert_eq!(vm.used(), charged);
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn invalid_roots_and_frame_limits_never_start_collection() {
    let (_, mut heap) = fixture(2);
    let live = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(1)])
        .unwrap();
    let slots = [live.encoded(), 0];
    let invalid_handle = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: 2,
    };
    let null_slots = ShadowFrame {
        previous: std::ptr::null(),
        slots: std::ptr::null(),
        count: 1,
    };
    let oversized = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: 65,
    };
    let mut cycle = ShadowFrame {
        previous: std::ptr::null(),
        slots: std::ptr::null(),
        count: 0,
    };
    cycle.previous = &cycle;
    for frame in [&invalid_handle, &null_slots, &oversized, &cycle] {
        let before = heap.stats();
        assert!(unsafe { heap.collect(frame) }.is_err());
        assert_eq!(heap.stats(), before);
        assert_eq!(heap.heap.get(live, 0).unwrap(), RecordValue::Int(1));
    }
    let slots = [live.encoded(); 64];
    let parent = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: 64,
    };
    let child = ShadowFrame {
        previous: &parent,
        slots: slots.as_ptr(),
        count: 1,
    };
    let before = heap.stats();
    assert!(unsafe { heap.collect(&child) }.is_err());
    assert_eq!(heap.stats(), before);
    unsafe { heap.collect(&parent) }.unwrap();
    assert_eq!(heap.stats().allocated, 1);
}

#[test]
fn stale_roots_fail_before_reclaiming_valid_objects() {
    let (_, mut heap) = fixture(1);
    let stale = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(1)])
        .unwrap();
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    let current = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(2)])
        .unwrap();
    let slots = [stale.encoded()];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: 1,
    };
    let before = heap.stats();
    assert!(unsafe { heap.collect(&frame) }.is_err());
    assert_eq!(heap.stats(), before);
    assert_eq!(heap.heap.get(current, 0).unwrap(), RecordValue::Int(2));
}

#[test]
fn cold_actor_hibernation_sweeps_burst_garbage_and_shrinks_elastic_heap() {
    let (vm, mut heap) = fixture(64);
    let base_cap = heap.stats().capacity;
    let base_bytes = heap.stats().charged_bytes;
    assert_eq!(base_cap, 2);

    // Commit a single live record, then allocate 20 dead burst temporaries so
    // the elastic heap expands from 8 -> 32 slots.
    let live = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(42)])
        .unwrap();
    heap.commit_typed(wings_abi::ValueType::RecordRef(0), live.encoded() as i64)
        .unwrap();
    for value in 0..20i64 {
        let _ = heap
            .heap
            .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(value)])
            .unwrap();
    }
    assert_eq!(heap.stats().capacity, 32);
    assert!(heap.stats().charged_bytes > base_bytes);
    assert!(heap.heap.needs_hibernation());

    // Automatic idle hibernation collects dead burst temporaries and shrinks
    // back to the 8-slot minimum capacity, refunding all excess bytes.
    heap.hibernate_if_expanded();
    assert_eq!(heap.stats().capacity, base_cap);
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.stats().charged_bytes, base_bytes);
    assert!(!heap.heap.needs_hibernation());
    assert_eq!(heap.heap.get(live, 0).unwrap(), RecordValue::Int(42));

    // A second idle hibernation call is a no-op (zero extra collections).
    let collections_after = heap.stats().collections;
    heap.hibernate_if_expanded();
    assert_eq!(heap.stats().collections, collections_after);

    // Explicit hibernate on an already-compact actor with no spare buffers returns Ok(false).
    assert!(!heap.hibernate().unwrap());

    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn idle_compaction_releases_caches_and_lazy_worklist_without_gc() {
    let limits = Resources {
        bytes: 4 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let process = tenant.process(limits).unwrap();
    let mut heap = AotHeap::new(&process, 64).unwrap();
    assert!(!heap.heap.has_worklist());
    assert!(heap.byte_undos.is_none());

    // Populate transient incoming, byte_undos, and expanded shadow roots without growing slots.
    let before_transient = vm.used().bytes;
    let _ = heap.ensure_incoming().unwrap();
    assert_eq!(
        vm.used().bytes,
        before_transient + std::mem::size_of::<[u64; 64]>() as u64
    );
    let live_ref = heap
        .heap
        .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
        .unwrap();
    heap.record_byte_undo(live_ref, 0, 1, [1, 0, 0, 0, 0, 0, 0, 0]);
    heap.commit_byte_undos();
    let expanded_roots = [live_ref.encoded(); 12];
    heap.roots.try_replace_encoded(&expanded_roots).unwrap();
    heap.roots.replace(&[]);
    assert!(heap.roots.is_expanded());
    assert!(heap.byte_undos.is_some());

    // Idle compaction drops all transient buffers in O(1) without triggering a GC cycle.
    heap.hibernate_if_expanded();
    assert_eq!(heap.stats().collections, 0);
    assert!(heap.incoming.is_none());
    assert!(heap.byte_undos.is_none());
    assert!(!heap.roots.is_expanded());
    assert_eq!(vm.used().bytes, before_transient);

    // GC lazily allocates worklist, and subsequent idle compaction releases it.
    heap.roots.replace(&[Some(live_ref)]);
    heap.heap.collect(&heap.roots).unwrap();
    heap.roots.replace(&[]);
    assert!(heap.heap.has_worklist());
    heap.hibernate_if_expanded();
    assert!(!heap.heap.has_worklist());

    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn aot_heap_wraps_exhausted_slot_generations_without_retiring_slots_or_blocking_shrink() {
    let (vm, mut heap) = fixture(64);
    let base_cap = heap.stats().capacity;
    let layout = heap.named_layout(0).unwrap();

    // 1. GC sweep wraps u32::MAX -> 1 without retiring the slot.
    heap.heap.set_slot_generation(0, u32::MAX);
    let max_gen_ref = heap.heap.allocate(layout, &[RecordValue::Int(11)]).unwrap();
    assert_eq!(max_gen_ref.encoded(), (u64::from(u32::MAX) << 32));
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().retired, 0);
    assert_eq!(heap.stats().allocated, 0);
    assert!(heap.heap.import_reference(max_gen_ref.encoded()).is_err());

    let wrapped_ref = heap.heap.allocate(layout, &[RecordValue::Int(22)]).unwrap();
    assert_eq!(wrapped_ref.encoded(), 1u64 << 32);
    assert_eq!(heap.heap.get(wrapped_ref, 0).unwrap(), RecordValue::Int(22));

    // 2. Sole-leaf commit recycling wraps u32::MAX -> 1 without retiring the slot.
    heap.heap.set_slot_generation(0, u32::MAX);
    let old_state = heap
        .heap
        .import_reference(u64::from(u32::MAX) << 32)
        .unwrap();
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        old_state.encoded() as i64,
    )
    .unwrap();
    let new_state = heap.heap.allocate(layout, &[RecordValue::Int(33)]).unwrap();
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        new_state.encoded() as i64,
    )
    .unwrap();
    assert_eq!(heap.stats().retired, 0);
    assert_eq!(heap.stats().allocated, 1);
    assert!(heap.heap.import_reference(old_state.encoded()).is_err());

    let reused = heap.heap.allocate(layout, &[RecordValue::Int(44)]).unwrap();
    assert_eq!(reused.encoded(), 1u64 << 32);

    // 3. Expanded upper slots at u32::MAX wrap cleanly during hibernation and still shrink.
    for value in 0..20i64 {
        let temp = heap
            .heap
            .allocate(layout, &[RecordValue::Int(value)])
            .unwrap();
        let slot_idx = (temp.encoded() & 0xffff_ffff) as usize;
        if slot_idx >= base_cap {
            heap.heap.set_slot_generation(slot_idx, u32::MAX);
        }
    }
    assert!(heap.stats().capacity > base_cap);
    heap.hibernate_if_expanded();
    assert_eq!(heap.stats().retired, 0);
    assert_eq!(heap.stats().capacity, base_cap);
    assert_eq!(heap.stats().allocated, 1);

    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn aot_heap_purges_cached_empty_list_and_dead_byte_undos_across_generation_wrap() {
    let (vm, mut heap) = fixture(8);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = context(&mut heap, &flag);

    // Populate cached_empty_list in slot 0 at generation 1.
    let mut empty_out = 0u64;
    assert_eq!(
        unsafe { heap_call(&mut ctx, HEAP_EMPTY_INTS, 0, &mut empty_out) },
        STATUS_OK
    );
    assert_eq!(empty_out, 1u64 << 32);
    assert!(heap.cached_empty_list.is_some());

    // Simulate slot 0 wrapping back from u32::MAX -> 1 on GC sweep, then occupy slot 0
    // with a named record at generation 1.
    heap.heap.set_slot_generation(0, u32::MAX);
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert!(heap.cached_empty_list.is_none());

    let layout = heap.named_layout(0).unwrap();
    let record_in_slot0 = heap.heap.allocate(layout, &[RecordValue::Int(99)]).unwrap();
    assert_eq!(record_in_slot0.encoded(), 1u64 << 32);
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        record_in_slot0.encoded() as i64,
    )
    .unwrap();

    // Syncing context and requesting HEAP_EMPTY_INTS must not alias slot 0's record.
    let mut ctx = context(&mut heap, &flag);
    heap.sync_to_context(&mut ctx);
    assert_eq!(ctx.heap_empty_list, 0);
    let mut fresh_empty = 0u64;
    assert_eq!(
        unsafe { heap_call(&mut ctx, HEAP_EMPTY_INTS, 0, &mut fresh_empty) },
        STATUS_OK
    );
    assert_ne!(fresh_empty, record_in_slot0.encoded());

    // Dead byte_undo at slot 1 generation 1 is purged on GC and cannot corrupt a new buffer
    // allocated in the same slot after wrapping u32::MAX -> 1.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    let dead_buf = raw_bytes(&mut heap, b"old!");
    let dead_slot = (dead_buf & 0xffff_ffff) as usize;
    assert_eq!(dead_slot, 1);
    let dead_ref = heap.heap.import_reference(dead_buf).unwrap();
    assert_eq!(
        heap.heap
            .try_replace_bytes_in_place(dead_ref, 0, 1, b'X' as u64),
        Some([b'o', 0, 0, 0, 0, 0, 0, 0])
    );
    heap.record_byte_undo(dead_ref, 0, 1, [b'o', 0, 0, 0, 0, 0, 0, 0]);
    heap.heap.set_slot_generation(dead_slot, u32::MAX);
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.byte_undo_len, 0);

    let fresh_buf = raw_bytes(&mut heap, b"new!");
    assert_eq!((fresh_buf & 0xffff_ffff) as usize, dead_slot);
    assert_eq!(fresh_buf >> 32, 1);
    heap.rollback_byte_undos();
    let fresh_ref = heap.heap.import_reference(fresh_buf).unwrap();
    assert_eq!(heap.heap.bytes(fresh_ref).unwrap(), b"new!");

    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}

// Frame slots/count are read through raw pointers during GC, so incremental
// writes only look unused to static analysis.
#[allow(unused_assignments)]
#[test]
fn string_metadata_preserves_char_len_across_shared_transfers_and_o1_fast_paths() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let s_acc = tenant.process(limits).unwrap();
    let r_acc = tenant.process(limits).unwrap();
    let mut sender = AotHeap::new(&s_acc, 8).unwrap();
    let mut receiver = AotHeap::new(&r_acc, 8).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut s_ctx = context(&mut sender, &flag);
    s_ctx.slow_path = Some(resume_one_step);
    let mut r_ctx = context(&mut receiver, &flag);
    r_ctx.slow_path = Some(resume_one_step);

    // Multi-byte UTF-8 >= SHARED_BYTES_THRESHOLD promotes to Shared(Arc<[u8]>) on export.
    let emoji = "😀".repeat(256); // 1024 bytes, 256 Unicode scalar values
    let (status, s_str) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            [emoji.as_ptr() as usize as i64, emoji.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let s_roots = [s_str];
    let s_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: s_roots.as_ptr(),
        count: 1,
    };
    s_ctx.roots = &s_frame;
    s_ctx.slow_path = Some(collect_on_resume);
    let mut args = [s_str as i64];
    let payload = unsafe { export_buffers(&mut s_ctx, &mut args, 0, 1) }.unwrap();
    assert!(payload.shared.is_some());

    // Sender's promoted slot still reports exact O(1) char_len (256) with 0 budget steps.
    s_ctx.remaining_steps = 0;
    assert_eq!(
        unsafe { bytes(&mut s_ctx, wings_abi::HEAP_STRING_LEN, [s_str as i64, 0, 0]) },
        (STATUS_OK, 256)
    );

    // Receiver imports shared Arc<[u8]> and also reports O(1) char_len = 256.
    unsafe { import_arguments(&mut r_ctx, &mut args, &ListPayload::default(), &payload) }.unwrap();
    let r_str = args[0] as u64;
    // Root the imported string immediately: with the small initial heap capacity,
    // literal allocation below can trigger GC and would otherwise free it.
    let mut r_roots = [r_str, 0, 0, 0];
    let mut r_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: r_roots.as_ptr(),
        count: 1,
    };
    r_ctx.roots = &r_frame;
    r_ctx.slow_path = Some(collect_on_resume);
    r_ctx.remaining_steps = 0;
    assert_eq!(
        unsafe { bytes(&mut r_ctx, wings_abi::HEAP_STRING_LEN, [r_str as i64, 0, 0]) },
        (STATUS_OK, 256)
    );

    // Metadata fast-rejects same-byte-length / different-char-length ("é" vs "ab") in 1 step,
    // and distinguishes same-lead-byte UTF-8 ("é" vs "à") accurately.
    r_ctx.remaining_steps = 4096;
    let (_, e_acute) = unsafe {
        bytes(
            &mut r_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            ["é".as_ptr() as usize as i64, 2, 0],
        )
    };
    r_roots[1] = e_acute;
    r_frame.count = 2;
    let (_, ab) = unsafe {
        bytes(
            &mut r_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            ["ab".as_ptr() as usize as i64, 2, 0],
        )
    };
    r_roots[2] = ab;
    r_frame.count = 3;
    let (_, a_grave) = unsafe {
        bytes(
            &mut r_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            ["à".as_ptr() as usize as i64, 2, 0],
        )
    };
    r_roots[3] = a_grave;
    r_frame.count = 4;
    r_ctx.remaining_steps = 1;
    assert_eq!(
        unsafe {
            bytes(
                &mut r_ctx,
                wings_abi::HEAP_EQUAL_STRINGS,
                [e_acute as i64, ab as i64, 0],
            )
        },
        (STATUS_OK, 0)
    );
    r_ctx.remaining_steps = 4;
    assert_eq!(
        unsafe {
            bytes(
                &mut r_ctx,
                wings_abi::HEAP_EQUAL_STRINGS,
                [e_acute as i64, a_grave as i64, 0],
            )
        },
        (STATUS_OK, 0)
    );

    drop((payload, sender, receiver, s_acc, r_acc, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn single_field_inline_strings_carry_char_len_while_multi_field_payloads_do_not() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let s_acc = tenant.process(limits).unwrap();
    let r_acc = tenant.process(limits).unwrap();
    let mut sender = AotHeap::new(&s_acc, 8).unwrap();
    let mut receiver = AotHeap::new(&r_acc, 8).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut s_ctx = context(&mut sender, &flag);
    s_ctx.slow_path = Some(resume_one_step);
    let mut r_ctx = context(&mut receiver, &flag);
    r_ctx.slow_path = Some(resume_one_step);

    // 40 bytes / 14 scalar values — well under SHARED_BYTES_THRESHOLD, so the
    // payload stays inline (`Owned` on the reply path).
    let text = "中😀".repeat(7);
    let (status, small) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            [text.as_ptr() as usize as i64, text.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let roots = [small];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots.as_ptr(),
        count: 1,
    };
    s_ctx.roots = &frame;
    s_ctx.slow_path = Some(collect_on_resume);

    let mut single = [small as i64];
    let payload = unsafe { export_buffers(&mut s_ctx, &mut single, 0, 1) }.unwrap();
    assert!(payload.shared.is_none() && payload.shared_segments.is_none());
    assert_eq!(payload.char_len, Some(14));
    assert_eq!(payload.inline_char_len(0), Some(14));
    unsafe { import_arguments(&mut r_ctx, &mut single, &ListPayload::default(), &payload) }
        .unwrap();
    let imported = single[0] as u64;
    r_ctx.remaining_steps = 0;
    assert_eq!(
        unsafe {
            bytes(
                &mut r_ctx,
                wings_abi::HEAP_STRING_LEN,
                [imported as i64, 0, 0],
            )
        },
        (STATUS_OK, 14)
    );
    r_ctx.remaining_steps = 4096;
    drop(payload);

    // Two fields spread across one payload: the single count cannot describe
    // both, so no field inherits a cached inline length — but the bytes and
    // lengths still roundtrip exactly.
    let mut pair = [small as i64, small as i64];
    let multi = unsafe { export_buffers(&mut s_ctx, &mut pair, 0, 3) }.unwrap();
    assert_eq!(multi.char_len, None);
    assert_eq!(multi.inline_char_len(0), None);
    assert_eq!(multi.inline_char_len(1), None);
    unsafe { import_arguments(&mut r_ctx, &mut pair, &ListPayload::default(), &multi) }.unwrap();
    for slot in pair {
        let reference = receiver.heap.import_reference(slot as u64).unwrap();
        assert_eq!(
            receiver.heap.string_bytes(reference).unwrap(),
            text.as_bytes()
        );
    }
    receiver.clear_incoming();
    drop((multi, sender, receiver, s_acc, r_acc, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn slot_unique_flag_tracks_inline_records_cons_cells_commits_children_and_gc() {
    let schemas = [wings_abi::RecordSchema {
        name: "Pair".into(),
        fields: vec![
            ("a".into(), wings_abi::ValueType::Int),
            ("b".into(), wings_abi::ValueType::ListRef),
        ],
    }];
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let acc = tenant.process(limits).unwrap();
    let mut heap = AotHeap::new_with_records(&acc, 8, &schemas).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = context(&mut heap, &flag);

    // EmptyInts is shared/cached -> unique == 0.
    let mut empty = 0u64;
    assert_eq!(
        unsafe { heap_call(&mut ctx, HEAP_EMPTY_INTS, 0, &mut empty) },
        STATUS_OK
    );
    let read_unique = |ctx: &ScalarContext, handle: u64| -> u8 {
        let idx = (handle & 0xffff_ffff) as usize;
        unsafe {
            *ctx.heap_slots.add(
                idx * wings_abi::HEAP_SLOT_BYTES as usize
                    + wings_abi::HEAP_SLOT_UNIQUE_OFFSET as usize,
            )
        }
    };
    assert_eq!(read_unique(&ctx, empty), 0);

    // Fresh cons cell [42] -> unique == 1.
    let mut c1 = empty;
    assert_eq!(
        unsafe { heap_call(&mut ctx, HEAP_PREPEND_INT, 42, &mut c1) },
        STATUS_OK
    );
    assert_eq!(read_unique(&ctx, c1), 1);

    // Prepending [99, 42] pins tail `c1` (unique -> 0) and marks head `c2` unique == 1.
    let mut c2 = c1;
    assert_eq!(
        unsafe { heap_call(&mut ctx, HEAP_PREPEND_INT, 99, &mut c2) },
        STATUS_OK
    );
    assert_eq!(read_unique(&ctx, c1), 0);
    assert_eq!(read_unique(&ctx, c2), 1);

    // Storing `c2` inside Pair(7, c2) pins `c2` (unique -> 0) and marks Pair unique == 1.
    let args = [0u64, 7, c2];
    let mut pair = 0u64;
    assert_eq!(
        unsafe {
            heap_call(
                &mut ctx,
                wings_abi::HEAP_RECORD_NEW,
                args.as_ptr() as u64,
                &mut pair,
            )
        },
        STATUS_OK
    );
    assert_eq!(read_unique(&ctx, c2), 0);
    assert_eq!(read_unique(&ctx, pair), 1);

    // Committing `pair` as actor state pins `pair` (unique -> 0) so rollback can never clobber it.
    heap.commit_typed(wings_abi::ValueType::RecordRef(0), pair as i64)
        .unwrap();
    let mut ctx = context(&mut heap, &flag);
    heap.sync_to_context(&mut ctx);
    assert_eq!(read_unique(&ctx, pair), 0);

    // Fresh cons cell surviving GC is conservatively pinned (unique -> 0).
    let mut c3 = empty;
    assert_eq!(
        unsafe { heap_call(&mut ctx, HEAP_PREPEND_INT, 77, &mut c3) },
        STATUS_OK
    );
    assert_eq!(read_unique(&ctx, c3), 1);
    let root_slots = [c3];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: root_slots.as_ptr(),
        count: 1,
    };
    ctx.roots = &frame;
    let mut dummy = 0u64;
    assert_eq!(
        unsafe { heap_call(&mut ctx, HEAP_COLLECT, 0, &mut dummy) },
        STATUS_OK
    );
    assert_eq!(read_unique(&ctx, c3), 0);

    drop((heap, acc, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn format_string_fuses_parts_reuses_unique_slot_in_place_and_refunds_slack_on_commit() {
    let limits = Resources {
        bytes: 128 << 10,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 4).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = context(&mut heap, &flag);
    ctx.remaining_steps = 100_000;
    ctx.slice_remaining = 100_000;

    // Allocate initial unique string "start:"
    let init_lit = "start:🚀";
    let mut out = 0u64;
    let init_args = [init_lit.as_ptr() as usize as i64, init_lit.len() as i64, 0];
    assert_eq!(
        unsafe {
            heap_call(
                &mut ctx,
                wings_abi::HEAP_STRING_LITERAL,
                init_args.as_ptr() as usize as u64,
                &mut out,
            )
        },
        STATUS_OK
    );
    let mut acc = out;
    let initial_collections = heap.stats().collections;

    // Perform 200 in-place `FormatString` appends on a 4-slot heap without triggering GC!
    let sep = "#";
    for step in 0..200i64 {
        let mut scratch = [0u64; 2 + 6];
        scratch[0] = sep.as_ptr() as usize as u64;
        scratch[1] = (sep.len() as u64) | (3u64 << 32);
        // Piece 0: String(acc)
        scratch[2] = wings_abi::FORMAT_PIECE_STRING;
        scratch[3] = acc;
        // Piece 1: Literal("#")
        scratch[4] = wings_abi::FORMAT_PIECE_LITERAL | ((sep.len() as u64) << 32);
        scratch[5] = 0;
        // Piece 2: Int(step)
        scratch[6] = wings_abi::FORMAT_PIECE_INT;
        scratch[7] = step as u64;

        let mut next_out = 0u64;
        assert_eq!(
            unsafe {
                heap_call(
                    &mut ctx,
                    wings_abi::HEAP_FORMAT_STRING | wings_abi::HEAP_OP_INPLACE_FLAG,
                    scratch.as_ptr() as usize as u64,
                    &mut next_out,
                )
            },
            STATUS_OK
        );
        // Same slot index reused with bumped generation.
        assert_eq!(next_out as u32, acc as u32);
        assert_ne!(next_out >> 32, acc >> 32);
        acc = next_out;
    }
    assert_eq!(heap.stats().collections, initial_collections);
    assert_eq!(heap.stats().allocated, 1);

    let mut expected = String::from(init_lit);
    for step in 0..200 {
        expected.push('#');
        expected.push_str(&step.to_string());
    }
    let acc_ref = heap.heap.import_reference(acc).unwrap();
    let (bytes, char_len) = heap.heap.string_view(acc_ref).unwrap();
    assert_eq!(bytes, expected.as_bytes());
    assert_eq!(char_len, expected.chars().count());

    // Committing shrinks over-reserved 2x amortized slack and pins unique -> 0.
    heap.commit_typed(wings_abi::ValueType::StringRef, acc as i64)
        .unwrap();
    let mut next_scratch = [0u64; 2 + 4];
    next_scratch[0] = sep.as_ptr() as usize as u64;
    next_scratch[1] = (sep.len() as u64) | (2u64 << 32);
    next_scratch[2] = wings_abi::FORMAT_PIECE_STRING;
    next_scratch[3] = acc;
    next_scratch[4] = wings_abi::FORMAT_PIECE_BOOL;
    next_scratch[5] = 1;
    let mut after_commit = 0u64;
    assert_eq!(
        unsafe {
            heap_call(
                &mut ctx,
                wings_abi::HEAP_FORMAT_STRING | wings_abi::HEAP_OP_INPLACE_FLAG,
                next_scratch.as_ptr() as usize as u64,
                &mut after_commit,
            )
        },
        STATUS_OK
    );
    // Committed state was NOT mutated in place; a distinct slot was allocated!
    assert_ne!(after_commit as u32, acc as u32);
    assert_eq!(
        heap.heap.string_bytes(acc_ref).unwrap(),
        expected.as_bytes()
    );

    drop((heap, account, tenant));
    assert_eq!(vm.used(), Resources::default());
}

// Frame slots/count are read through raw pointers during GC, so incremental
// writes only look unused to static analysis.
#[allow(unused_assignments)]
#[test]
fn multi_buffer_messages_and_record_replies_share_arcs_zero_copy_and_preserve_char_len() {
    let schemas = [wings_abi::RecordSchema {
        name: "Bundle".into(),
        fields: vec![
            ("s1".into(), wings_abi::ValueType::StringRef),
            ("small".into(), wings_abi::ValueType::StringRef),
            ("raw".into(), wings_abi::ValueType::BytesRef),
            ("s2".into(), wings_abi::ValueType::StringRef),
        ],
    }];
    let limits = Resources {
        bytes: 4 << 20,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let s_acc = tenant.process(limits).unwrap();
    let r_acc = tenant.process(limits).unwrap();
    let mut sender = AotHeap::new_with_records(&s_acc, 16, &schemas).unwrap();
    let mut receiver = AotHeap::new_with_records(&r_acc, 16, &schemas).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut s_ctx = context(&mut sender, &flag);
    s_ctx.slow_path = Some(resume_one_step);
    let mut r_ctx = context(&mut receiver, &flag);
    r_ctx.slow_path = Some(resume_one_step);

    let text1 = "中".repeat(400); // 1200 bytes, 400 chars
    let small = "é!"; // 3 bytes, 2 chars (inline < SHARED_BYTES_THRESHOLD)
    let raw_bytes = vec![0x5Au8; 1500];
    let text2 = "😀a".repeat(250); // 1250 bytes, 500 chars

    // Root references in a frame from the start: with the small initial heap
    // capacity, allocation during creation can trigger GC before later roots exist.
    let mut s_roots = [0u64; 5];
    let mut s_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: s_roots.as_ptr(),
        count: 0,
    };
    s_ctx.roots = &s_frame;
    s_ctx.slow_path = Some(collect_on_resume);

    let (_, s1) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            [text1.as_ptr() as usize as i64, text1.len() as i64, 0],
        )
    };
    s_roots[0] = s1;
    s_frame.count = 1;
    let (_, sm) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            [small.as_ptr() as usize as i64, small.len() as i64, 0],
        )
    };
    s_roots[1] = sm;
    s_frame.count = 2;
    let (_, b1) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_FILL_BYTES,
            [raw_bytes.len() as i64, 0x5A, 0],
        )
    };
    s_roots[2] = b1;
    s_frame.count = 3;
    let (_, s2) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            [text2.as_ptr() as usize as i64, text2.len() as i64, 0],
        )
    };
    s_roots[3] = s2;
    s_frame.count = 4;

    // 1. Multi-argument actor message export + import shares all 3 >=1KB buffers zero-copy.
    let mut msg_args = [s1 as i64, sm as i64, b1 as i64, s2 as i64];
    let msg_payload = unsafe { export_buffers(&mut s_ctx, &mut msg_args, 0b0100, 0b1011) }.unwrap();
    assert_eq!(msg_payload.shared_mask, 0b1101);
    assert_eq!(msg_payload.validated_utf8_mask, 0b1011);

    let ptr_s1 = sender
        .heap
        .string_bytes(sender.heap.import_reference(s1).unwrap())
        .unwrap()
        .as_ptr();
    let ptr_b1 = sender
        .heap
        .bytes(sender.heap.import_reference(b1).unwrap())
        .unwrap()
        .as_ptr();
    let ptr_s2 = sender
        .heap
        .string_bytes(sender.heap.import_reference(s2).unwrap())
        .unwrap()
        .as_ptr();

    unsafe {
        import_arguments(
            &mut r_ctx,
            &mut msg_args,
            &ListPayload::default(),
            &msg_payload,
        )
    }
    .unwrap();

    let r_s1 = receiver.heap.import_reference(msg_args[0] as u64).unwrap();
    let r_sm = receiver.heap.import_reference(msg_args[1] as u64).unwrap();
    let r_b1 = receiver.heap.import_reference(msg_args[2] as u64).unwrap();
    let r_s2 = receiver.heap.import_reference(msg_args[3] as u64).unwrap();
    assert_eq!(receiver.heap.string_bytes(r_s1).unwrap().as_ptr(), ptr_s1);
    assert_eq!(receiver.heap.bytes(r_b1).unwrap().as_ptr(), ptr_b1);
    assert_eq!(receiver.heap.string_bytes(r_s2).unwrap().as_ptr(), ptr_s2);
    assert_eq!(receiver.heap.string_view(r_s1).unwrap().1, 400);
    assert_eq!(receiver.heap.string_view(r_sm).unwrap().1, 2);
    assert_eq!(receiver.heap.string_view(r_s2).unwrap().1, 500);

    // 2. Multi-field RecordReply export + completion import also shares all 3 >=1KB buffers zero-copy.
    let rec_args = [0u64, s1, sm, b1, s2];
    let mut rec_handle = 0u64;
    assert_eq!(
        unsafe {
            heap_call(
                &mut s_ctx,
                wings_abi::HEAP_RECORD_NEW,
                rec_args.as_ptr() as u64,
                &mut rec_handle,
            )
        },
        STATUS_OK
    );
    s_roots[4] = rec_handle;
    s_frame.count = 5;
    s_frame.slots = s_roots.as_ptr();
    s_ctx.roots = &s_frame;
    let rec_reply = unsafe {
        export_record_reply(&mut s_ctx, rec_handle as i64, 0, Arc::from(schemas.clone()))
    }
    .unwrap();
    assert_eq!(rec_reply.shared_mask(), 0b1101);
    let vals: Vec<_> = rec_reply.values().collect();
    assert_eq!(
        vals,
        vec![
            crate::MessageValue::String(&text1),
            crate::MessageValue::String(small),
            crate::MessageValue::Bytes(&raw_bytes),
            crate::MessageValue::String(&text2),
        ]
    );

    let mut completion =
        crate::RecordReply::completion(Some(&rec_reply), 0, &schemas, 77, 0).unwrap();
    receiver.clear_incoming();
    let mut r_ctx = context(&mut receiver, &flag);
    r_ctx.slow_path = Some(resume_one_step);
    unsafe {
        import_arguments(
            &mut r_ctx,
            &mut completion.arguments[..completion.count],
            &completion.lists,
            &completion.bytes,
        )
    }
    .unwrap();
    let c_s1 = receiver
        .heap
        .import_reference(completion.arguments[2] as u64)
        .unwrap();
    let c_sm = receiver
        .heap
        .import_reference(completion.arguments[3] as u64)
        .unwrap();
    let c_b1 = receiver
        .heap
        .import_reference(completion.arguments[4] as u64)
        .unwrap();
    let c_s2 = receiver
        .heap
        .import_reference(completion.arguments[5] as u64)
        .unwrap();
    assert_eq!(receiver.heap.string_bytes(c_s1).unwrap().as_ptr(), ptr_s1);
    assert_eq!(receiver.heap.bytes(c_b1).unwrap().as_ptr(), ptr_b1);
    assert_eq!(receiver.heap.string_bytes(c_s2).unwrap().as_ptr(), ptr_s2);
    assert_eq!(receiver.heap.string_view(c_s1).unwrap().1, 400);
    assert_eq!(receiver.heap.string_view(c_sm).unwrap().1, 2);
    assert_eq!(receiver.heap.string_view(c_s2).unwrap().1, 500);

    // 3. Single-value StringReply completion also shares Arc<[u8]> zero-copy with cached char_len.
    let mut single_arg = [s1 as i64];
    let single_payload = unsafe { export_buffers(&mut s_ctx, &mut single_arg, 0, 1) }.unwrap();
    let str_reply = crate::StringReply::from_validated_payload(&s_acc, single_payload).unwrap();
    let single_comp = BytePayload::string_completion(Some(str_reply));
    let mut comp_args = [77, 0, ListPayload::encode(0, text1.len())];
    receiver.clear_incoming();
    let mut r_ctx = context(&mut receiver, &flag);
    r_ctx.slow_path = Some(resume_one_step);
    unsafe {
        import_arguments(
            &mut r_ctx,
            &mut comp_args,
            &ListPayload::default(),
            &single_comp,
        )
    }
    .unwrap();
    let single_ref = receiver.heap.import_reference(comp_args[2] as u64).unwrap();
    assert_eq!(
        receiver.heap.string_bytes(single_ref).unwrap().as_ptr(),
        ptr_s1
    );
    assert_eq!(receiver.heap.string_view(single_ref).unwrap().1, 400);

    drop((
        single_comp,
        completion,
        rec_reply,
        msg_payload,
        sender,
        receiver,
        s_acc,
        r_acc,
        tenant,
    ));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn probe_struct_sizes() {
    eprintln!(
        "AotHeap={} RecordHeap={} ShadowRoots={}",
        std::mem::size_of::<crate::aot_heap::AotHeap>(),
        std::mem::size_of::<crate::RecordHeap>(),
        std::mem::size_of::<crate::ShadowRoots>()
    );
}
