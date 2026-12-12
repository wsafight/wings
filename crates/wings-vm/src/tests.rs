//! Runtime unit tests use small trusted Rust ABI entries, not generated native code.
//! Compiler safepoint coverage and real AOT execution remain in verify_scalar_aot.py.
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use wings_abi::{
    SCALAR_ABI_VERSION, STATUS_BUDGET_EXHAUSTED, STATUS_CANCELLED, STATUS_DIVISION_BY_ZERO,
    STATUS_INVALID_CONTROL, STATUS_OK, STATUS_OVERFLOW, ScalarContext, ScalarEntry, ScalarOutput,
    ValueType,
};
use wings_artifact::{FORMAT_VERSION, Handler, Manifest};

use crate::module::ModuleData;
use crate::*;

mod bytes_replies;
mod list_replies;
mod named_record_replies;
mod persistent_state;
mod preemption;
mod primitives;
mod scheduler;
mod scheduler_scale;
mod stack_boundary;
mod string_replies;
mod string_values;

fn limits(bytes: u64) -> Resources {
    Resources {
        bytes,
        processes: 16,
        messages: 16,
        requests: 16,
    }
}

fn accounts() -> [ResourceAccount; 3] {
    let vm = ResourceAccount::vm(limits(16 << 20));
    let tenant = vm.tenant(limits(16 << 20)).unwrap();
    let process = tenant.process(limits(8 << 20)).unwrap();
    [vm, tenant, process]
}

unsafe extern "C" fn initialize(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    unsafe { (*context).output = ScalarOutput { state: 0, reply: 0 } };
    STATUS_OK
}

// Keep all failure paths non-panicking: unwinding across ScalarEntry is forbidden.
unsafe fn checkpoint(context: *mut ScalarContext) -> u32 {
    let context = unsafe { &mut *context };
    loop {
        let flags = unsafe { &*context.control }.load(Ordering::SeqCst);
        if (flags & wings_abi::CONTROL_CANCELLED) != 0 {
            return STATUS_CANCELLED;
        }
        if context.remaining_steps == 0 {
            return STATUS_BUDGET_EXHAUSTED;
        }
        if context.slice_remaining == 0 || (flags & wings_abi::CONTROL_YIELD_REQUESTED) != 0 {
            let Some(slow_path) = context.slow_path else {
                return STATUS_INVALID_CONTROL;
            };
            let status = unsafe { slow_path(context) };
            if status != STATUS_OK {
                return status;
            }
            continue;
        }
        context.remaining_steps -= 1;
        context.slice_remaining -= 1;
        return STATUS_OK;
    }
}

unsafe extern "C" fn increment(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    for _ in 0..4 {
        let status = unsafe { checkpoint(context) };
        if status != STATUS_OK {
            return status;
        }
    }
    let Some(next) = state.checked_add(unsafe { *args }) else {
        return STATUS_OVERFLOW;
    };
    unsafe {
        (*context).output = ScalarOutput {
            state: next,
            reply: next,
        }
    };
    STATUS_OK
}

unsafe extern "C" fn add(
    state: i64,
    a0: i64,
    a1: i64,
    a2: i64,
    args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    let status = unsafe { increment(state, a0, a1, a2, args, context) };
    if status == STATUS_OK {
        unsafe { ((*context).output).reply = 0 };
    }
    status
}

unsafe extern "C" fn get(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    let status = unsafe { checkpoint(context) };
    if status == STATUS_OK {
        unsafe {
            (*context).output = ScalarOutput {
                state,
                reply: state,
            }
        };
    }
    status
}

unsafe extern "C" fn unit(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    let status = unsafe { checkpoint(context) };
    if status == STATUS_OK {
        unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
    }
    status
}

unsafe extern "C" fn fail(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // Even candidate output from a failed trusted entry must not be committed.
    unsafe {
        (*context).output = ScalarOutput {
            state: 99,
            reply: 99,
        }
    };
    STATUS_DIVISION_BY_ZERO
}

unsafe extern "C" fn invalid_output(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    unsafe { (*context).output = ScalarOutput { state: 2, reply: 2 } };
    STATUS_OK
}

pub(crate) unsafe extern "C" fn list_reply(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let mut encoded = 0;
        let status = heap_call(context, wings_abi::HEAP_EMPTY_INTS, 0, &mut encoded);
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state,
            reply: encoded as i64,
        };
    }
    STATUS_OK
}

pub(crate) unsafe extern "C" fn list_completion(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let mut empty = 0;
        let status = heap_call(
            context,
            wings_abi::HEAP_IS_EMPTY_INTS,
            *arguments.add(2) as u64,
            &mut empty,
        );
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: *arguments.add(1) * 100 + 1 - empty as i64,
            reply: 0,
        };
    }
    STATUS_OK
}

pub(crate) unsafe extern "C" fn bytes_reply(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    let Some(call) = (unsafe { (*context).heap_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let scratch = [0i64; 3];
    let mut reference = 0;
    let status = unsafe {
        call(
            context,
            wings_abi::HEAP_FILL_BYTES,
            scratch.as_ptr() as usize as u64,
            &mut reference,
        )
    };
    if status == STATUS_OK {
        unsafe {
            (*context).output = ScalarOutput {
                state,
                reply: reference as i64,
            }
        };
    }
    status
}

pub(crate) unsafe extern "C" fn string_reply(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    let Some(call) = (unsafe { (*context).heap_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let scratch = [b"".as_ptr() as usize as i64, 0, 0];
    let mut reference = 0;
    let status = unsafe {
        call(
            context,
            wings_abi::HEAP_STRING_LITERAL,
            scratch.as_ptr() as usize as u64,
            &mut reference,
        )
    };
    if status == STATUS_OK {
        unsafe {
            (*context).output = ScalarOutput {
                state,
                reply: reference as i64,
            };
        }
    }
    status
}

pub(crate) unsafe extern "C" fn string_completion(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    let Some(call) = (unsafe { (*context).heap_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let scratch = [unsafe { *arguments.add(2) }, 0, 0];
    let mut length = 0;
    let status = unsafe {
        call(
            context,
            wings_abi::HEAP_STRING_LEN,
            scratch.as_ptr() as usize as u64,
            &mut length,
        )
    };
    if status == STATUS_OK {
        unsafe {
            (*context).output = ScalarOutput {
                state: *arguments.add(1) * 100 + length as i64,
                reply: 0,
            };
        }
    }
    status
}

pub(crate) fn copied_string_reply(account: &ResourceAccount, text: &str) -> StringReply {
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = ScalarContext {
        control: &flag,
        remaining_steps: 4096,
        slice_remaining: 4096,
        slow_path: None,
        data: std::ptr::null_mut(),
        stack_limit: 0,
        roots: std::ptr::null(),
        heap_call: None,
        heap_data: std::ptr::null_mut(),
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
    let mut payload = crate::message_values::BytePayload::new(account, 1, text.len()).unwrap();
    payload.string_mask = 1;
    payload.data.extend_from_slice(text.as_bytes());
    StringReply::from_payload(account, payload, &mut context).unwrap()
}

pub(crate) unsafe extern "C" fn bytes_completion(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    let Some(call) = (unsafe { (*context).heap_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let scratch = [unsafe { *arguments.add(2) }, 0, 0];
    let mut length = 0;
    let status = unsafe {
        call(
            context,
            wings_abi::HEAP_BYTES_LEN,
            scratch.as_ptr() as usize as u64,
            &mut length,
        )
    };
    if status == STATUS_OK {
        unsafe {
            (*context).output = ScalarOutput {
                state: *arguments.add(1) * 100 + length as i64,
                reply: 0,
            }
        };
    }
    status
}

pub(crate) fn module() -> ScalarModule {
    let handlers = [
        (
            "Add",
            vec![("value".into(), ValueType::Int)],
            None,
            add as ScalarEntry,
        ),
        (
            "Bump",
            vec![("value".into(), ValueType::Int)],
            Some(ValueType::Int),
            increment as ScalarEntry,
        ),
        ("Get", vec![], Some(ValueType::Int), get as ScalarEntry),
        ("Ack", vec![], Some(ValueType::Unit), unit as ScalarEntry),
        ("Fail", vec![], None, fail as ScalarEntry),
        (
            "FailRequest",
            vec![],
            Some(ValueType::Int),
            fail as ScalarEntry,
        ),
        (
            "Bool",
            vec![("value".into(), ValueType::Bool)],
            None,
            unit as ScalarEntry,
        ),
        (
            "Unit",
            vec![("value".into(), ValueType::Unit)],
            None,
            unit as ScalarEntry,
        ),
    ];
    let manifest = Manifest {
        records: Vec::new(),
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "RuntimeFixture".into(),
        state: ValueType::Int,
        handlers: handlers
            .iter()
            .map(|(name, parameters, reply, _)| Handler {
                name: (*name).into(),
                parameters: parameters.clone(),
                reply: *reply,
                source_parameters: None,
                completion: None,
            })
            .collect(),
        uses_heap: false,
    };
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            manifest,
            initializer: initialize,
            entries: handlers.into_iter().map(|(_, _, _, entry)| entry).collect(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

#[test]
fn module_instances_share_schema_but_have_independent_state_and_failure() {
    let module = module();
    let mut first = module.instantiate().unwrap();
    let mut second = module.clone().instantiate().unwrap();
    let bump = module.handler("Bump").unwrap();
    assert_eq!(
        first
            .invoke_handler(&bump, &[5], 4, &CancellationToken::default())
            .unwrap(),
        Some(5)
    );
    assert_eq!(second.invoke("Get", &[]).unwrap(), Some(0));
    assert!(first.invoke("Fail", &[]).is_err());
    assert_eq!(first.state, 5);
    assert!(first.invoke("Get", &[]).is_err());
    assert_eq!(second.invoke("Bump", &[3]).unwrap(), Some(3));
    assert_eq!(module.manifest().process, "RuntimeFixture");
}

#[test]
fn handler_identity_is_module_bound_not_just_schema_bound() {
    let first = module();
    let other = module();
    let mut process = first.instantiate().unwrap();
    let foreign = other.handler("Get").unwrap();
    assert!(
        process
            .invoke_handler(&foreign, &[], 10, &CancellationToken::default())
            .unwrap_err()
            .contains("different module")
    );
    assert_eq!(process.invoke("Get", &[]).unwrap(), Some(0));
    assert!(first.handler("Missing").is_err());
    assert_eq!(
        first.handler("Ack").unwrap().schema().reply,
        Some(ValueType::Unit)
    );
}

#[test]
fn invalid_arguments_and_names_do_not_poison_a_process() {
    let mut process = module().instantiate().unwrap();
    for (name, arguments) in [
        ("Missing", vec![]),
        ("Bump", vec![]),
        ("Bump", vec![1, 2]),
        ("Bool", vec![-1]),
        ("Bool", vec![2]),
        ("Unit", vec![1]),
    ] {
        assert!(process.invoke(name, &arguments).is_err());
        assert!(!process.failed);
        assert_eq!(process.state, 0);
    }
    for value in [0, 1] {
        assert_eq!(process.invoke("Bool", &[value]).unwrap(), None);
    }
    assert_eq!(process.invoke("Unit", &[0]).unwrap(), None);
    assert_eq!(process.invoke("Ack", &[]).unwrap(), Some(0));
}

#[test]
fn immutable_modules_and_handler_ids_are_send_sync_without_unsafe_impls() {
    fn assert_send_sync<Value: Send + Sync>() {}
    assert_send_sync::<ScalarModule>();
    assert_send_sync::<HandlerId>();
    assert_send_sync::<crate::module::ModuleData>();
    assert_send_sync::<crate::module::ModuleLease>();
    let module = module();
    let handler = module.handler("Add").unwrap();
    let other = handler.clone();
    let module = std::thread::spawn(move || {
        assert!(Arc::ptr_eq(&module.inner, &handler.module.inner));
        module
    })
    .join()
    .unwrap();
    assert!(Arc::ptr_eq(&module.inner, &other.module.inner));
}

#[test]
fn stack_pools_and_suspended_tasks_are_send_for_cross_core_migration() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    assert_send::<StackPool>();
    assert_sync::<StackPool>();
    assert_send::<ScalarProcess>();
    assert_send::<ScalarTask>();

    // Suspend a task on the current thread and migrate it to another OS thread
    // to verify cross-thread fiber resumption and stack pool return.
    let module = module();
    let pool = StackPool::new(2, 1).unwrap();
    let process = module.instantiate_in_pool(&pool).unwrap();
    let mut task = ScalarTask::new(process);
    let handler = module.handler("Bump").unwrap();
    let cancel = CancellationToken::default();
    let preempt = PreemptionToken::default();
    task.start(&handler, &[19], 64, &cancel, &preempt, &pool)
        .unwrap();
    let status = std::thread::spawn(move || task.resume(64))
        .join()
        .unwrap()
        .unwrap();
    assert_eq!(status, ExecutionStatus::Complete(Some(19)));
}

#[test]
fn detached_scalar_state_moves_once_and_preserves_committed_state() {
    let module = module();
    let mut process = module.instantiate().unwrap();
    assert_eq!(process.invoke("Bump", &[7]).unwrap(), Some(7));
    let mut image = process.detach();
    let pool = StackPool::new(1, 0).unwrap();
    let mut restored = image.attach(&pool).unwrap();
    assert!(image.attach(&pool).is_err());
    assert_eq!(restored.invoke("Get", &[]).unwrap(), Some(7));
    let mut image = restored.detach();
    let value = std::thread::spawn(move || {
        let pool = StackPool::new(1, 0).unwrap();
        let mut process = image.attach(&pool).unwrap();
        process.invoke("Bump", &[5]).unwrap()
    })
    .join()
    .unwrap();
    assert_eq!(value, Some(12));
}

#[test]
fn detached_heap_rejects_other_accounts_without_losing_ownership_or_budget() {
    let vm = ResourceAccount::vm(limits(16 << 20));
    let tenant = vm.tenant_accounted(limits(8 << 20)).unwrap();
    let account = tenant.process_accounted(limits(4 << 20)).unwrap();
    let other = tenant.process_accounted(limits(4 << 20)).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let module = module();
    let mut process = module.instantiate_with_heap(&bound, &account, 2).unwrap();
    assert_eq!(process.invoke("Bump", &[7]).unwrap(), Some(7));
    let mut image = process.detach();
    let baseline = vm.used();
    let wrong = pool.for_process(&other).unwrap();
    let unaccounted = StackPool::new(1, 0).unwrap();
    assert!(image.attach(&wrong).is_err());
    assert!(image.attach(&pool).is_err());
    assert!(image.attach(&unaccounted).is_err());
    assert_eq!(vm.used(), baseline);
    let stack = bound.acquire().unwrap();
    let busy_baseline = vm.used();
    let mut process = image.attach(&bound).unwrap();
    assert!(image.attach(&bound).is_err());
    assert!(
        process
            .invoke("Get", &[])
            .unwrap_err()
            .contains("exhausted")
    );
    assert_eq!(vm.used(), busy_baseline);
    assert!(!process.failed);
    drop(stack);
    assert_eq!(process.invoke("Get", &[]).unwrap(), Some(7));
    let mut image = process.detach();
    drop((bound, wrong, unaccounted, pool));
    let process = std::thread::spawn(move || {
        let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
        let bound = pool.for_process(&account).unwrap();
        let mut process = image.attach(&bound).unwrap();
        assert_eq!(process.invoke("Bump", &[11]).unwrap(), Some(18));
        process.detach()
    })
    .join()
    .unwrap();
    drop((process, other));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn list_message_schema_and_canonical_segments_are_checked_before_execution() {
    use crate::message_values::ListPayload;
    let mut module = module();
    Arc::get_mut(&mut module.inner).unwrap().manifest.handlers[0].parameters = vec![
        ("list".into(), ValueType::ListRef),
        ("scalar".into(), ValueType::Int),
        ("flag".into(), ValueType::Bool),
    ];
    module.manifest().validate().unwrap();
    let process = module.instantiate().unwrap();
    let handler = module.handler("Add").unwrap();
    let mut payload = ListPayload {
        mask: 1,
        ..ListPayload::default()
    };
    payload.values.len = 2;
    let arguments = [ListPayload::encode(0, 2), 9, 1];
    assert!(
        process
            .validate_handler_payload_internal(
                &handler,
                &arguments,
                false,
                false,
                &payload,
                &crate::message_values::BytePayload::default()
            )
            .is_ok()
    );
    for mask in [0, 2, 3, 4, u64::MAX] {
        let invalid = ListPayload {
            mask,
            ..payload.clone()
        };
        assert!(
            process
                .validate_handler_payload_internal(
                    &handler,
                    &arguments,
                    false,
                    false,
                    &invalid,
                    &crate::message_values::BytePayload::default()
                )
                .is_err()
        );
    }
    for encoded in [
        -1,
        ListPayload::encode(1, 2),
        ListPayload::encode(0, 1),
        ListPayload::encode(0, 3),
    ] {
        assert!(
            process
                .validate_handler_payload_internal(
                    &handler,
                    &[encoded, 9, 1],
                    false,
                    false,
                    &payload,
                    &crate::message_values::BytePayload::default()
                )
                .is_err()
        );
    }
    assert!(
        process
            .validate_handler_payload_internal(
                &handler,
                &arguments,
                false,
                false,
                &ListPayload::default(),
                &crate::message_values::BytePayload::default()
            )
            .is_err()
    );
    assert!(!process.failed);
}

#[test]
fn cancellation_is_shared_between_clones_and_thread_safe() {
    let token = CancellationToken::default();
    let clone = token.clone();
    std::thread::spawn(move || clone.cancel()).join().unwrap();
    let mut process = module().instantiate().unwrap();
    let error = process
        .invoke_controlled("Bump", &[2], 0, &token)
        .unwrap_err();
    assert!(error.contains("cancelled"));
    assert!(process.failed);
    assert_eq!(process.state, 0);
}

#[test]
fn total_budget_is_exact_and_resets_on_each_successful_invocation() {
    for budget in 0..4 {
        let mut process = module().instantiate().unwrap();
        assert!(
            process
                .invoke_controlled("Bump", &[2], budget, &CancellationToken::default())
                .unwrap_err()
                .contains("budget")
        );
        assert_eq!(process.state, 0);
    }
    let mut process = module().instantiate().unwrap();
    for expected in [2, 4, 6] {
        assert_eq!(
            process
                .invoke_controlled("Bump", &[2], 4, &CancellationToken::default())
                .unwrap(),
            Some(expected)
        );
    }
}

#[test]
fn status_mapping_and_unknown_status_fail_closed() {
    for (status, expected) in [
        (STATUS_OVERFLOW, "overflow"),
        (STATUS_DIVISION_BY_ZERO, "division by zero"),
        (STATUS_CANCELLED, "cancelled"),
        (STATUS_BUDGET_EXHAUSTED, "budget"),
        (STATUS_INVALID_CONTROL, "callback"),
        (STATUS_STACK_EXHAUSTED, "stack exhausted"),
        (STATUS_HEAP_EXHAUSTED, "heap exhausted"),
        (STATUS_INVALID_ROOT, "shadow roots"),
        (u32::MAX, "unknown"),
    ] {
        assert!(check_status(status).unwrap_err().contains(expected));
    }
    assert!(check_status(STATUS_OK).is_ok());
}

#[test]
fn invalid_initializer_state_and_managed_initializer_failure_are_rejected() {
    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.state = ValueType::Bool;
    data.initializer = invalid_output;
    assert!(
        module
            .instantiate()
            .err()
            .unwrap()
            .contains("invalid scalar state")
    );
    Arc::get_mut(&mut module.inner).unwrap().initializer = fail;
    assert!(
        module
            .instantiate()
            .err()
            .unwrap()
            .contains("division by zero")
    );
}

#[test]
fn invalid_success_output_never_commits_state_and_terminates_process() {
    for (state_type, reply_type) in [
        (ValueType::Bool, Some(ValueType::Int)),
        (ValueType::Int, Some(ValueType::Bool)),
        (ValueType::Int, Some(ValueType::Unit)),
        (ValueType::Int, None),
    ] {
        let mut module = module();
        let data = Arc::get_mut(&mut module.inner).unwrap();
        data.manifest.state = state_type;
        data.manifest.handlers[2].reply = reply_type;
        data.entries[2] = invalid_output;
        let mut process = module.instantiate().unwrap();
        assert!(
            process
                .invoke("Get", &[])
                .unwrap_err()
                .contains("invalid scalar")
        );
        assert_eq!(process.state, 0);
        assert!(process.failed);
    }
}

#[test]
fn task_zero_slice_and_busy_rejection_preserve_the_active_invocation() {
    let module = module();
    let handler = module.handler("Bump").unwrap();
    let pool = StackPool::new(1, 1).unwrap();
    let mut task = ScalarTask::new(module.instantiate().unwrap());
    assert!(task.resume(1).is_err());
    task.start(
        &handler,
        &[7],
        4,
        &CancellationToken::default(),
        &PreemptionToken::default(),
        &pool,
    )
    .unwrap();
    assert!(task.resume(0).is_err());
    assert!(
        task.start(
            &handler,
            &[9],
            4,
            &CancellationToken::default(),
            &PreemptionToken::default(),
            &pool
        )
        .is_err()
    );
    assert!(task.is_active());
    for _ in 0..3 {
        assert_eq!(task.resume(1).unwrap(), ExecutionStatus::Suspended);
        assert_eq!(task.committed_state(), 0);
        assert_eq!(pool.stats().active, 1);
    }
    assert_eq!(task.resume(1).unwrap(), ExecutionStatus::Complete(Some(7)));
    assert!(!task.is_active());
    assert_eq!(task.committed_state(), 7);
    assert_eq!(pool.stats().active, 0);
    assert!(task.resume(1).is_err());
}

#[test]
fn task_owns_arguments_and_can_move_between_slices_without_replay() {
    let module = module();
    let pool = StackPool::new(1, 0).unwrap();
    let mut task = ScalarTask::new(module.instantiate().unwrap());
    let mut arguments = [11];
    task.start(
        &module.handler("Bump").unwrap(),
        &arguments,
        4,
        &CancellationToken::default(),
        &PreemptionToken::default(),
        &pool,
    )
    .unwrap();
    arguments[0] = 99;
    assert_eq!(arguments[0], 99);
    assert_eq!(task.resume(1).unwrap(), ExecutionStatus::Suspended);
    let mut moved = vec![task].pop().unwrap();
    assert_eq!(
        moved.resume(3).unwrap(),
        ExecutionStatus::Complete(Some(11))
    );
    let mut process = moved.into_process();
    assert_eq!(process.invoke("Get", &[]).unwrap(), Some(11));
}

#[test]
fn cancellation_between_slices_preserves_state_and_releases_stack() {
    let module = module();
    let pool = StackPool::new(1, 1).unwrap();
    let token = CancellationToken::default();
    let mut process = module.instantiate().unwrap();
    {
        let mut execution = process
            .start_in_pool("Bump", &[5], 4, &token, &PreemptionToken::default(), &pool)
            .unwrap();
        assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
        token.cancel();
        assert!(execution.resume(3).unwrap_err().contains("cancelled"));
        assert!(execution.resume(1).is_err());
    }
    assert_eq!(process.state, 0);
    assert!(process.failed);
    assert_eq!(pool.stats().active, 0);
}

#[test]
fn preemption_request_suspends_without_cancelling_or_replenishing_budget() {
    let module = module();
    let pool = StackPool::new(1, 1).unwrap();
    let token = PreemptionToken::default();
    token.request();
    let mut task = ScalarTask::new(module.instantiate().unwrap());
    task.start(
        &module.handler("Bump").unwrap(),
        &[5],
        3,
        &CancellationToken::default(),
        &token,
        &pool,
    )
    .unwrap();
    assert_eq!(task.resume(100).unwrap(), ExecutionStatus::Suspended);
    assert_eq!(task.committed_state(), 0);
    assert!(task.resume(100).unwrap_err().contains("budget"));
    assert_eq!(task.committed_state(), 0);
    assert_eq!(pool.stats().active, 0);
}

#[test]
fn dropping_started_and_unstarted_execution_terminates_without_committing() {
    for start in [false, true] {
        let pool = StackPool::new(1, 1).unwrap();
        let mut process = module().instantiate().unwrap();
        let mut execution = process
            .start_in_pool(
                "Bump",
                &[5],
                4,
                &CancellationToken::default(),
                &PreemptionToken::default(),
                &pool,
            )
            .unwrap();
        if start {
            assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
        }
        drop(execution);
        assert_eq!(pool.stats().active, 0);
        assert_eq!(process.state, 0);
        assert!(process.invoke("Get", &[]).is_err());
    }
}

#[test]
fn into_process_cancels_an_active_task_but_preserves_an_idle_one() {
    let module = module();
    let mut idle = ScalarTask::new(module.instantiate().unwrap()).into_process();
    assert_eq!(idle.invoke("Get", &[]).unwrap(), Some(0));
    for start in [false, true] {
        let pool = StackPool::new(1, 0).unwrap();
        let mut task = ScalarTask::new(module.instantiate().unwrap());
        task.start(
            &module.handler("Bump").unwrap(),
            &[5],
            4,
            &CancellationToken::default(),
            &PreemptionToken::default(),
            &pool,
        )
        .unwrap();
        if start {
            assert_eq!(task.resume(1).unwrap(), ExecutionStatus::Suspended);
        }
        let mut process = task.into_process();
        assert_eq!(pool.stats().active, 0);
        assert_eq!(process.state, 0);
        assert!(process.invoke("Get", &[]).is_err());
    }
}

#[test]
fn exhausted_stack_pool_rejection_does_not_poison_process() {
    let pool = StackPool::new(1, 0).unwrap();
    let held = pool.acquire().unwrap();
    let mut process = module().instantiate().unwrap();
    assert!(
        process
            .start_in_pool(
                "Bump",
                &[5],
                4,
                &CancellationToken::default(),
                &PreemptionToken::default(),
                &pool
            )
            .err()
            .unwrap()
            .contains("exhausted")
    );
    assert!(!process.failed);
    drop(held);
    let mut execution = process
        .start_in_pool(
            "Bump",
            &[5],
            4,
            &CancellationToken::default(),
            &PreemptionToken::default(),
            &pool,
        )
        .unwrap();
    assert_eq!(
        execution.resume(4).unwrap(),
        ExecutionStatus::Complete(Some(5))
    );
}
