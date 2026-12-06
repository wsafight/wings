use super::json_arena::{JNode, JsonView};
use super::*;

#[derive(Serialize)]
pub(super) struct ErrorResponse<'msg> {
    pub(super) error: &'msg str,
}

#[derive(Debug)]
pub(super) enum RouteError {
    NotFound,
    BadRequest(String),
}

pub(super) enum RpcError {
    UnknownHandler(String),
    BadRequest(String),
    Backpressure(String),
    TimedOut,
    Cancelled,
    HandlerFailed,
}

impl RpcError {
    pub(super) fn http_status(&self) -> (u16, &'static str) {
        match self {
            Self::UnknownHandler(_) => (404, "Not Found"),
            Self::BadRequest(_) => (400, "Bad Request"),
            Self::Backpressure(_) => (503, "Service Unavailable"),
            Self::TimedOut => (504, "Gateway Timeout"),
            Self::Cancelled | Self::HandlerFailed => (500, "Internal Server Error"),
        }
    }

    pub(super) fn message(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::UnknownHandler(name) => {
                std::borrow::Cow::Owned(format!("unknown handler {name}"))
            }
            Self::BadRequest(msg) | Self::Backpressure(msg) => std::borrow::Cow::Borrowed(msg),
            Self::TimedOut => std::borrow::Cow::Borrowed("request timed out"),
            Self::Cancelled => std::borrow::Cow::Borrowed("request cancelled"),
            Self::HandlerFailed => std::borrow::Cow::Borrowed("managed actor handler failed"),
        }
    }

    fn from_dispatch_error(err: String) -> Self {
        if err == wings_vm::VmError::MailboxFull.as_str()
            || err == wings_vm::VmError::RequestTableFull.as_str()
            || err.starts_with("resource_exhausted")
        {
            Self::Backpressure(err)
        } else {
            Self::BadRequest(err)
        }
    }
}

impl From<RpcError> for String {
    fn from(err: RpcError) -> Self {
        err.message().into_owned()
    }
}

pub(super) enum RpcSubmission {
    Immediate,
    Pending {
        request: wings_vm::IngressRequest,
        reply_type: Option<ValueType>,
    },
}

pub(super) fn finish_rpc_outcome(
    adapter: &cli::Adapter,
    reply_type: Option<ValueType>,
    outcome: RequestOutcome,
    out: &mut Vec<u8>,
) -> Result<(), RpcError> {
    match outcome.into_reply_value(reply_type) {
        Ok(reply) => adapter
            .write_reply_value(out, Some(&reply))
            .map_err(RpcError::BadRequest),
        Err(RequestOutcome::TimedOut) => Err(RpcError::TimedOut),
        Err(RequestOutcome::Cancelled) => Err(RpcError::Cancelled),
        Err(_) => Err(RpcError::HandlerFailed),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_rpc(
    account: &ResourceAccount,
    adapter: &cli::Adapter,
    entry_module: &ScalarModule,
    entry_pid: SchedulerPid,
    handle: &SchedulerHandle,
    max_steps: u64,
    view: JsonView<'_>,
    message_name: &str,
    raw_args: &[JNode],
    byte_storage: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<(), RpcError> {
    match submit_rpc(
        account,
        adapter,
        entry_module,
        entry_pid,
        handle,
        max_steps,
        view,
        message_name,
        raw_args,
        byte_storage,
        out,
    )? {
        RpcSubmission::Immediate => Ok(()),
        RpcSubmission::Pending {
            mut request,
            reply_type,
        } => match request
            .wait(Duration::from_secs(30))
            .map_err(RpcError::from_dispatch_error)?
        {
            Some(outcome) => finish_rpc_outcome(adapter, reply_type, outcome, out),
            None => Err(RpcError::TimedOut),
        },
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn submit_rpc(
    account: &ResourceAccount,
    adapter: &cli::Adapter,
    entry_module: &ScalarModule,
    entry_pid: SchedulerPid,
    handle: &SchedulerHandle,
    max_steps: u64,
    view: JsonView<'_>,
    message_name: &str,
    raw_args: &[JNode],
    byte_storage: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<RpcSubmission, RpcError> {
    if !wings_artifact::valid_name(message_name) {
        return Err(RpcError::BadRequest("invalid handler name".into()));
    }
    let handler = entry_module
        .handler(message_name)
        .map_err(|_| RpcError::UnknownHandler(message_name.to_string()))?;
    let schema = handler.schema();
    let reply_type = schema.reply;
    let records = &entry_module.manifest().records;
    let mut leaves: [(ValueType, JNode); 64] = [(ValueType::Unit, JNode::Null); 64];
    let mut leaf_count = 0usize;
    if raw_args.len() == schema.parameters.len()
        && schema
            .parameters
            .iter()
            .zip(raw_args)
            .all(|((_, ty), &val)| !is_struct_object_for_flat_leaf(view, *ty, val))
    {
        let mut node_budget = MAX_RECORD_REPLY_NODES;
        for ((_, ty), &val) in schema.parameters.iter().zip(raw_args) {
            expand_json_param(
                view,
                records,
                *ty,
                val,
                &mut leaves,
                &mut leaf_count,
                &mut node_budget,
            )
            .map_err(RpcError::BadRequest)?;
        }
    } else {
        match_flattened_args(
            view,
            records,
            &schema.parameters,
            raw_args,
            &mut leaves,
            &mut leaf_count,
        )
        .map_err(RpcError::BadRequest)?;
    }

    let mut list_storage = [0i64; 64];
    let mut list_used = 0usize;
    let mut byte_count = 0usize;
    let mut bytes_only_count = 0usize;
    for &(ty, val) in &leaves[..leaf_count] {
        match ty {
            ValueType::StringRef => {
                let s = view
                    .as_str(val)
                    .ok_or_else(|| RpcError::BadRequest("expected a String argument".into()))?;
                if s.len() > 65536 - byte_count {
                    return Err(RpcError::BadRequest(
                        "message strings and bytes exceed 65536 total bytes".into(),
                    ));
                }
                byte_count += s.len();
            }
            ValueType::BytesRef => {
                let arr = extract_bytes_array(view, val).map_err(RpcError::BadRequest)?;
                if arr.len() > 65536 - byte_count {
                    return Err(RpcError::BadRequest(
                        "message strings and bytes exceed 65536 total bytes".into(),
                    ));
                }
                byte_count += arr.len();
                bytes_only_count += arr.len();
            }
            _ => {}
        }
    }
    let _byte_charge = if bytes_only_count > 0 {
        Some(
            account
                .reserve(Resources {
                    bytes: bytes_only_count as u64,
                    ..Resources::default()
                })
                .map_err(RpcError::from_dispatch_error)?,
        )
    } else {
        None
    };
    byte_storage.clear();
    if bytes_only_count > byte_storage.capacity() {
        byte_storage
            .try_reserve(bytes_only_count - byte_storage.capacity())
            .map_err(|e| RpcError::Backpressure(e.to_string()))?;
    }
    let mut segments = [(0usize, 0usize); 64];
    for (idx, &(ty, val)) in leaves[..leaf_count].iter().enumerate() {
        match ty {
            ValueType::ListRef => {
                let arr = view.as_array(val).ok_or_else(|| {
                    RpcError::BadRequest("expected an IntList array argument".into())
                })?;
                if arr.len() > 64 - list_used {
                    return Err(RpcError::BadRequest(
                        "message lists exceed 64 total integers".into(),
                    ));
                }
                let start = list_used;
                for &item in arr {
                    let n = view.as_i64(item).ok_or_else(|| {
                        RpcError::BadRequest("expected i64 elements in IntList".into())
                    })?;
                    list_storage[list_used] = n;
                    list_used += 1;
                }
                segments[idx] = (start, arr.len());
            }
            ValueType::BytesRef => {
                let arr = extract_bytes_array(view, val).map_err(RpcError::BadRequest)?;
                let start = byte_storage.len();
                for &item in arr {
                    let b = view
                        .as_u64(item)
                        .and_then(|n| u8::try_from(n).ok())
                        .ok_or_else(|| {
                            RpcError::BadRequest("expected 0..=255 byte elements".into())
                        })?;
                    byte_storage.push(b);
                }
                segments[idx] = (start, arr.len());
            }
            _ => {}
        }
    }

    let mut message_values = [MessageValue::Unit; 64];
    for (idx, &(ty, val)) in leaves[..leaf_count].iter().enumerate() {
        message_values[idx] = match ty {
            ValueType::Int => MessageValue::Int(
                view.as_i64(val)
                    .ok_or_else(|| RpcError::BadRequest("expected an i64 argument".into()))?,
            ),
            ValueType::Bool => MessageValue::Bool(
                view.as_bool(val)
                    .ok_or_else(|| RpcError::BadRequest("expected a Bool argument".into()))?,
            ),
            ValueType::Unit => {
                if !view.is_null(val) {
                    return Err(RpcError::BadRequest("expected null for Unit".into()));
                }
                MessageValue::Unit
            }
            ValueType::StringRef => MessageValue::String(
                view.as_str(val)
                    .ok_or_else(|| RpcError::BadRequest("expected a String argument".into()))?,
            ),
            ValueType::ListRef => {
                let (start, len) = segments[idx];
                MessageValue::IntList(&list_storage[start..start + len])
            }
            ValueType::BytesRef => {
                let (start, len) = segments[idx];
                MessageValue::Bytes(&byte_storage[start..start + len])
            }
            ValueType::RecordRef(_) => unreachable!("records expanded to leaves"),
            ValueType::Pid | ValueType::RequestId => {
                return Err(RpcError::BadRequest(
                    "process capabilities are not JSON arguments".into(),
                ));
            }
        };
    }

    let values = &message_values[..leaf_count];
    if reply_type.is_none() {
        handle
            .send_values(entry_pid, &handler, values, max_steps)
            .map_err(RpcError::from_dispatch_error)?;
        adapter
            .write_reply_value(out, None)
            .map_err(RpcError::BadRequest)?;
        return Ok(RpcSubmission::Immediate);
    }
    let request = handle
        .request_values(
            entry_pid,
            &handler,
            values,
            max_steps,
            Duration::from_secs(30),
        )
        .map_err(RpcError::from_dispatch_error)?;
    Ok(RpcSubmission::Pending {
        request,
        reply_type,
    })
}
