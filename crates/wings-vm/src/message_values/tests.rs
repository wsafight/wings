use super::*;
use crate::{ResourceAccount, Resources};

fn limits(bytes: u64) -> Resources {
    Resources {
        bytes,
        ..Resources::default()
    }
}

#[test]
fn byte_segments_require_canonical_schema_capacity_and_a_live_charge() {
    let vm = ResourceAccount::vm(limits(1 << 20));
    let mut payload = BytePayload::new(&vm, 5, MAX_MESSAGE_BYTES).unwrap();
    payload.data.resize(MAX_MESSAGE_BYTES, 17);
    let arguments = [
        ListPayload::encode(0, 32768),
        1,
        ListPayload::encode(32768, 32768),
    ];
    assert!(payload.valid(&arguments, 5));
    assert_eq!(vm.used().bytes, MAX_MESSAGE_BYTES as u64);
    for mask in [0, 1, 4, 7, 8, u64::MAX] {
        assert!(!payload.valid(&arguments, mask));
    }
    for invalid in [
        [
            ListPayload::encode(1, 32768),
            1,
            ListPayload::encode(32768, 32768),
        ],
        [
            ListPayload::encode(0, 32768),
            1,
            ListPayload::encode(32767, 32769),
        ],
        [
            ListPayload::encode(0, 32768),
            1,
            ListPayload::encode(32769, 32767),
        ],
        [
            ListPayload::encode(0, 32768),
            1,
            ListPayload::encode(32768, 32769),
        ],
        [ListPayload::encode(0, 32768), 1, -1],
    ] {
        assert!(!payload.valid(&invalid, 5));
    }
    payload.data.pop();
    assert!(!payload.valid(&arguments, 5));
    assert!(BytePayload::new(&vm, 1, MAX_MESSAGE_BYTES + 1).is_err());
    assert!(BytePayload::new(&vm, 0, 0).is_err());
    let empty = BytePayload::new(&vm, 1 << 63, 0).unwrap();
    assert!(empty.valid(&[0; 64], 1 << 63));
    assert!(!empty.valid(&[0; 63], 1 << 63));
    assert!(BytePayload::default().valid(&[], 0));
    drop((empty, payload));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn byte_payload_admission_rejects_each_level_before_allocation() {
    for restricted in 0..3 {
        let vm = ResourceAccount::vm(limits(if restricted == 0 { 7 } else { 16 }));
        let tenant = vm
            .tenant(limits(if restricted == 1 { 7 } else { 16 }))
            .unwrap();
        let process = tenant
            .process(limits(if restricted == 2 { 7 } else { 16 }))
            .unwrap();
        assert!(BytePayload::new(&process, 1, 8).is_err());
        assert_eq!(process.used(), Resources::default());
        assert_eq!(tenant.used(), Resources::default());
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn byte_payload_transfers_only_net_capacity_and_failure_preserves_source() {
    let vm = ResourceAccount::vm(limits(8));
    let source_tenant = vm.tenant(limits(8)).unwrap();
    let source = source_tenant.process(limits(8)).unwrap();
    let target_tenant = vm.tenant(limits(8)).unwrap();
    let target = target_tenant.process(limits(8)).unwrap();
    let restricted = target_tenant.process(limits(7)).unwrap();
    let other_vm = ResourceAccount::vm(limits(8));
    let mut payload = BytePayload::new(&source, 1, 8).unwrap();
    payload.data.extend_from_slice(b"abcdefgh");
    for rejected in [&restricted, &other_vm] {
        assert!(payload.transfer_checked(rejected).is_err());
        assert_eq!(source.used().bytes, 8);
        assert_eq!(source_tenant.used().bytes, 8);
        assert_eq!(target_tenant.used().bytes, 0);
        assert_eq!(vm.used().bytes, 8);
    }
    payload.transfer_checked(&target).unwrap();
    assert_eq!(source.used().bytes, 0);
    assert_eq!(source_tenant.used().bytes, 0);
    assert_eq!(target.used().bytes, 8);
    assert_eq!(target_tenant.used().bytes, 8);
    assert_eq!(vm.used().bytes, 8);
    assert!(payload.valid(&[ListPayload::encode(0, 8)], 1));
    drop((source, source_tenant));
    assert_eq!(vm.used().bytes, 8);
    drop(payload);
    assert_eq!(vm.used(), Resources::default());
    assert_eq!(other_vm.used(), Resources::default());
}

#[test]
fn list_segments_are_canonical_bounded_and_match_the_schema() {
    let mut payload = ListPayload {
        mask: 5,
        ..ListPayload::default()
    };
    payload.values.len = 64;
    let arguments = [ListPayload::encode(0, 40), 9, ListPayload::encode(40, 24)];
    assert!(payload.valid(&arguments, 5));
    for mask in [0, 1, 4, 7, 8, u64::MAX] {
        assert!(!payload.valid(&arguments, mask));
    }
    for malformed in [
        [ListPayload::encode(1, 40), 9, ListPayload::encode(40, 24)],
        [ListPayload::encode(0, 40), 9, ListPayload::encode(39, 25)],
        [ListPayload::encode(0, 40), 9, ListPayload::encode(41, 23)],
        [ListPayload::encode(0, 40), 9, ListPayload::encode(40, 25)],
        [ListPayload::encode(0, 40), 9, -1],
    ] {
        assert!(!payload.valid(&malformed, 5));
    }
    payload.values.len = 65;
    assert!(!payload.valid(&arguments, 5));
    payload.mask = 1 << 63;
    payload.values.len = 0;
    assert!(payload.valid(&[0; 64], 1 << 63));
    assert!(!payload.valid(&[0; 63], 1 << 63));
    payload.mask = 0;
    assert!(payload.valid(&[], 0));
    payload.values.len = 1;
    assert!(!payload.valid(&[], 0));
}

#[test]
fn duplicate_shared_segments_are_billed_once() {
    let vm = ResourceAccount::vm(limits(1 << 20));
    let tenant = vm.tenant(limits(1 << 20)).unwrap();
    let source = tenant.process(limits(1 << 20)).unwrap();

    // Two fields referencing one backing allocation (the promotion path hands
    // out clones of the same Arc) plus one distinct segment.
    let shared: std::sync::Arc<[u8]> = vec![0xAA; 1024].into();
    let other: std::sync::Arc<[u8]> = vec![0xBB; 512].into();
    let payload = BytePayload::from_mixed_segments(
        &source,
        0b111,
        0,
        0b111,
        3,
        Box::new([
            SharedSegment {
                data: std::sync::Arc::clone(&shared),
                char_len: None,
            },
            SharedSegment {
                data: std::sync::Arc::clone(&shared),
                char_len: None,
            },
            SharedSegment {
                data: other,
                char_len: None,
            },
        ]),
    )
    .unwrap();
    // 1024 for the duplicated backing (once) + 512 + 3 inline bytes.
    assert_eq!(source.used().bytes, (1024 + 512 + 3) as u64);
    drop(payload);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn mixed_shared_and_inline_byte_segments_index_popcnt_and_enforce_invariants() {
    let vm = ResourceAccount::vm(limits(1 << 20));
    let tenant = vm.tenant(limits(1 << 20)).unwrap();
    let source = tenant.process(limits(1 << 20)).unwrap();
    let target = tenant.process(limits(1 << 20)).unwrap();

    let seg_a: std::sync::Arc<[u8]> = vec![0xAA; 1024].into();
    let seg_b: std::sync::Arc<[u8]> = "😀".repeat(300).into_bytes().into();
    let ptr_a = seg_a.as_ptr();
    let ptr_b = seg_b.as_ptr();

    // Args: [0] shared bytes(1024), [1] inline str("hi"), [2] scalar(42), [3] shared str(1200, 300 chars)
    let mask = 0b1011;
    let string_mask = 0b1010;
    let shared_mask = 0b1001;
    let mut payload = BytePayload::from_mixed_segments(
        &source,
        mask,
        string_mask,
        shared_mask,
        2,
        Box::new([
            SharedSegment {
                data: seg_a,
                char_len: None,
            },
            SharedSegment {
                data: seg_b,
                char_len: Some(300),
            },
        ]),
    )
    .unwrap();
    payload.data.extend_from_slice(b"hi");
    let args = [
        ListPayload::encode(0, 1024),
        ListPayload::encode(0, 2),
        42,
        ListPayload::encode(0, 1200),
    ];
    assert!(payload.valid(&args, mask));
    assert_eq!(source.used().bytes, (1024 + 2 + 1200) as u64);

    let (got_a, chars_a) = payload.shared_entry_at(0).unwrap();
    assert_eq!(got_a.as_ptr(), ptr_a);
    assert_eq!(chars_a, None);
    assert!(payload.shared_entry_at(1).is_none());
    assert_eq!(payload.segment_slice(1, args[1]), b"hi");
    let (got_b, chars_b) = payload.shared_entry_at(3).unwrap();
    assert_eq!(got_b.as_ptr(), ptr_b);
    assert_eq!(chars_b, Some(300));

    // Non-zero start on shared segment is rejected by `valid`.
    let bad_args = [
        ListPayload::encode(1, 1024),
        ListPayload::encode(0, 2),
        42,
        ListPayload::encode(0, 1200),
    ];
    assert!(!payload.valid(&bad_args, mask));

    payload.transfer_checked(&target).unwrap();
    assert_eq!(source.used().bytes, 0);
    assert_eq!(target.used().bytes, (1024 + 2 + 1200) as u64);
    drop(payload);
    assert_eq!(vm.used(), Resources::default());
}
