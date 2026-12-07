//! Independently built fixture; deliberately has no CANexus dependency.
//! Mirrors the documented experimental C ABI, not Rust host types.

use std::{
    collections::BTreeMap,
    slice,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

static NEXT: AtomicU64 = AtomicU64::new(1);
static STATES: Mutex<BTreeMap<u64, u8>> = Mutex::new(BTreeMap::new());

#[no_mangle]
pub extern "C" fn cx_plugin_abi_version() -> u32 {
    if cfg!(wrong_abi) { 99 } else { 1 }
}

fn string(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value);
}

#[no_mangle]
pub unsafe extern "C" fn cx_plugin_descriptor(
    reply: *mut u8,
    capacity: u32,
    written: *mut u32,
) -> u32 {
    let mut bytes = Vec::new();
    string(&mut bytes, b"example.echo");
    bytes.extend_from_slice(&[1, 0, 0, 0, 0, 0]); // 1.0.0
    bytes.extend_from_slice(&[2, 0]); // host contract revision 2
    bytes.extend_from_slice(&[5, 0]); // automation, no capabilities
    bytes.extend_from_slice(&[2, 0]); // action count
    for (id, title) in [
        (b"echo".as_slice(), b"Echo".as_slice()),
        (b"count".as_slice(), b"Count".as_slice()),
    ] {
        string(&mut bytes, id);
        string(&mut bytes, title);
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
    }
    if capacity < bytes.len() as u32 {
        return 1;
    }
    if cfg!(wrong_descriptor) {
        bytes[2] = b'x';
    }
    // SAFETY: the host supplies the exact writable capacity and out-pointer.
    unsafe {
        slice::from_raw_parts_mut(reply, capacity as usize)[..bytes.len()]
            .copy_from_slice(&bytes);
        *written = bytes.len() as u32;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn cx_plugin_create(handle: *mut u64) -> u32 {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    STATES.lock().unwrap().insert(id, 0);
    // SAFETY: host provides a writable u64.
    unsafe { *handle = id };
    0
}

#[cfg(not(missing_invoke))]
#[no_mangle]
pub unsafe extern "C" fn cx_plugin_invoke(
    handle: u64,
    action: *const u8,
    action_len: u32,
    request: *const u8,
    request_len: u32,
    reply: *mut u8,
    capacity: u32,
    written: *mut u32,
) -> u32 {
    let mut states = STATES.lock().unwrap();
    let Some(count) = states.get_mut(&handle) else {
        return 2;
    };
    // SAFETY: host guarantees validity for the stated lengths.
    let action = unsafe { slice::from_raw_parts(action, action_len as usize) };
    let request = unsafe { slice::from_raw_parts(request, request_len as usize) };
    let reply = unsafe { slice::from_raw_parts_mut(reply, capacity as usize) };
    let len = match action {
        b"echo" if request.len() <= reply.len() => {
            reply[..request.len()].copy_from_slice(request);
            request.len()
        }
        b"count" if !reply.is_empty() => {
            *count = count.saturating_add(1);
            reply[0] = *count;
            1
        }
        _ => return 3,
    };
    // SAFETY: the host provides a writable u32.
    unsafe { *written = if cfg!(invalid_length) { capacity + 1 } else { len as u32 } };
    0
}

#[no_mangle]
pub extern "C" fn cx_plugin_destroy(handle: u64) -> u32 {
    if STATES.lock().unwrap().remove(&handle).is_some() {
        0
    } else {
        2
    }
}
