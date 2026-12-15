//! Independent command-only ABI fixture contributing a declarative panel.
use std::{collections::BTreeMap, slice, sync::{Mutex, atomic::{AtomicU64, Ordering}}};

static NEXT: AtomicU64 = AtomicU64::new(1);
static STATES: Mutex<BTreeMap<u64, u8>> = Mutex::new(BTreeMap::new());
const SCHEMA: &[u8] = br#"{"schema_version":1,"panels":[{"id":"counter","title":"Native counter","state_version":1,"controls":[{"kind":"text","id":"heading","text":"Shared plugin counter"},{"kind":"button","id":"increment","label":"Add three","action":"add","request":[3]},{"kind":"readout","id":"value","label":"Value","action":"read","request":[]}]}]}"#;

/// Host-rendered Trace View descriptor (REQ-TRACE-067); the plugin only
/// references host fields and its own bounded `read` action.
const TRACE: &[u8] = br#"{"schema_version":1,"views":[{"id":"counter-trace","title":"Counter overview","settings_version":1,"modes":["fixed","chronological"],"columns":[{"field":"name","title":"Message"},{"field":"interpretation"},{"field":"age"},{"field":"id"},{"field":"data"}],"summary":"selected","actions":[{"id":"counter","label":"Show plugin counter","action":"read"}]}]}"#;

#[no_mangle]
pub extern "C" fn cx_plugin_abi_version() -> u32 { 1 }

#[no_mangle]
pub unsafe extern "C" fn cx_plugin_descriptor(reply: *mut u8, capacity: u32, written: *mut u32) -> u32 {
    fn string(out: &mut Vec<u8>, value: &[u8]) {
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(value);
    }
    let mut out = Vec::new();
    string(&mut out, b"example.echo");
    out.extend_from_slice(&[1, 0, 0, 0, 0, 0, 2, 0, 4, 0, 4, 0]);
    for (id, title, request, response) in [
        ("panel.describe", "Panel description", 0u32, 4096u32),
        ("trace_view.describe", "Trace views", 0, 4096),
        ("add", "Add", 1, 1),
        ("read", "Read", 0, 16),
    ] {
        string(&mut out, id.as_bytes());
        string(&mut out, title.as_bytes());
        out.extend_from_slice(&request.to_le_bytes());
        out.extend_from_slice(&response.to_le_bytes());
    }
    if out.len() > capacity as usize { return 1; }
    unsafe {
        slice::from_raw_parts_mut(reply, capacity as usize)[..out.len()].copy_from_slice(&out);
        *written = out.len() as u32;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn cx_plugin_create(handle: *mut u64) -> u32 {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    STATES.lock().unwrap().insert(id, 0);
    unsafe { *handle = id; }
    0
}

#[no_mangle]
pub unsafe extern "C" fn cx_plugin_invoke(handle: u64, action: *const u8, action_len: u32,
    request: *const u8, request_len: u32, reply: *mut u8, capacity: u32, written: *mut u32) -> u32 {
    let action = unsafe { slice::from_raw_parts(action, action_len as usize) };
    let request = unsafe { slice::from_raw_parts(request, request_len as usize) };
    let reply = unsafe { slice::from_raw_parts_mut(reply, capacity as usize) };
    let mut states = STATES.lock().unwrap();
    let Some(count) = states.get_mut(&handle) else { return 2; };
    let text;
    let data: &[u8] = match action {
        b"panel.describe" if request.is_empty() => SCHEMA,
        b"trace_view.describe" if request.is_empty() => TRACE,
        b"read" if request.is_empty() => {
            text = count.to_string();
            text.as_bytes()
        }
        b"add" if request.len() == 1 => {
            *count = count.saturating_add(request[0]);
            slice::from_ref(count)
        }
        _ => return 3,
    };
    if data.len() > reply.len() { return 4; }
    reply[..data.len()].copy_from_slice(data);
    unsafe { *written = data.len() as u32; }
    0
}

#[no_mangle]
pub extern "C" fn cx_plugin_destroy(handle: u64) -> u32 {
    if STATES.lock().unwrap().remove(&handle).is_some() { 0 } else { 1 }
}
