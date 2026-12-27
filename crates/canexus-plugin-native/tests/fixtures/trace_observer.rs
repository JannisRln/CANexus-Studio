//! Independent ABI-2 fixture contributing only a Trace observer (REQ-TRACE-074):
//! 0x101 is the answer to 0x100. No host crate or Rust layout.
use std::{collections::HashMap, slice, sync::Mutex};

static ASKED: Mutex<Option<HashMap<u64, bool>>> = Mutex::new(None);
const OBSERVER: &[u8] = br#"{"schema_version":1,"title":"Echo","description":"Echo protocol."}"#;

fn with<T>(run: impl FnOnce(&mut HashMap<u64, bool>) -> T) -> T {
    run(ASKED.lock().unwrap().get_or_insert_default())
}

#[no_mangle]
pub extern "C" fn cx_plugin_abi_version() -> u32 { 2 }

#[no_mangle]
pub unsafe extern "C" fn cx_plugin_descriptor(reply: *mut u8, capacity: u32, written: *mut u32) -> u32 {
    fn string(out: &mut Vec<u8>, value: &[u8]) {
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(value);
    }
    let mut out = Vec::new();
    string(&mut out, b"example.echo");
    out.extend_from_slice(&[1, 0, 0, 0, 0, 0, 2, 0, 4, 4, 3, 0]);
    for (id, title, request, response) in [
        ("trace_observer.describe", "Trace observer", 0u32, 4096u32),
        ("trace_observer.observe", "Trace frames", 8192, 65536),
        ("about", "About", 0, 16),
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
    let id = with(|asked| {
        let id = asked.keys().max().unwrap_or(&0) + 1;
        asked.insert(id, false);
        id
    });
    unsafe { *handle = id; }
    0
}

fn u32_at(bytes: &[u8], at: usize) -> usize {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

fn observe(asked: &mut bool, request: &[u8]) -> Option<String> {
    if u32_at(request.get(..4)?, 0) == 1 { *asked = false; }
    let chunk = &request[4..];
    if chunk.len() < 120 || &chunk[..4] != b"CXB2" || chunk[4] != 1 { return None; }
    let mut found = Vec::new();
    let mut record = &chunk[120..];
    for index in 0..u32_at(chunk, 40) {
        let status = match u32_at(record, 52) {
            0x100 => { *asked = true; "neutral" }
            0x101 => if std::mem::take(asked) { "good" } else { "bad" },
            0x666 => return None,
            _ => "",
        };
        if !status.is_empty() {
            found.push(format!(r#"{{"index":{index},"name":"Echo","role":"response","status":"{status}"}}"#));
        }
        record = &record[60 + u32_at(record, 48)..];
    }
    record.is_empty().then(|| format!(r#"{{"frames":[{}]}}"#, found.join(",")))
}

#[no_mangle]
pub unsafe extern "C" fn cx_plugin_invoke(handle: u64, action: *const u8, action_len: u32,
    request: *const u8, request_len: u32, reply: *mut u8, capacity: u32, written: *mut u32) -> u32 {
    let action = unsafe { slice::from_raw_parts(action, action_len as usize) };
    let reply = unsafe { slice::from_raw_parts_mut(reply, capacity as usize) };
    let data = match action {
        b"trace_observer.describe" => OBSERVER.to_vec(),
        b"about" => b"Echo".to_vec(),
        b"trace_observer.observe" => {
            let request = unsafe { slice::from_raw_parts(request, request_len as usize) };
            match with(|asked| observe(asked.get_mut(&handle)?, request)) {
                Some(text) => text.into_bytes(),
                None => return 2,
            }
        }
        _ => return 3,
    };
    if data.len() > reply.len() { return 4; }
    reply[..data.len()].copy_from_slice(&data);
    unsafe { *written = data.len() as u32; }
    0
}

/// Required by the capability; this plugin never receives a subscription.
#[no_mangle]
pub unsafe extern "C" fn cx_plugin_capture(_handle: u64, _bytes: *const u8, _length: u32) -> u32 { 1 }

#[no_mangle]
pub extern "C" fn cx_plugin_destroy(handle: u64) -> u32 {
    with(|asked| asked.remove(&handle));
    0
}
