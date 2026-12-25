//! Independent ABI-2 fixture contributing only Trace Views, with columns the
//! plugin computes per frame (REQ-TRACE-067). No host crate or Rust layout.
use std::{slice, sync::atomic::{AtomicU64, Ordering}};

static NEXT: AtomicU64 = AtomicU64::new(1);
const TRACE: &[u8] = br#"{"schema_version":1,"views":[
{"id":"values","title":"Computed values","settings_version":1,"modes":["fixed","chronological"],"columns":[{"field":"id"},{"value":{"id":"sum","kind":"integer"},"title":"Byte sum"},{"field":"data"},{"value":{"id":"half","kind":"number","unit":"V","decimals":2},"title":"First byte half"}],"actions":[{"id":"about","label":"About","action":"about"}]},
{"id":"broken","title":"Broken values","settings_version":1,"modes":["fixed"],"columns":[{"value":{"id":"sum","kind":"integer"},"title":"Sum"}]}]}"#;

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
        ("trace_view.describe", "Trace views", 0u32, 4096u32),
        ("trace_view.rows", "Trace values", 8192, 65536),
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
    unsafe { *handle = NEXT.fetch_add(1, Ordering::Relaxed); }
    0
}

fn u32_at(bytes: &[u8], at: usize) -> usize {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

fn rows(request: &[u8]) -> Option<String> {
    let name = usize::from(u16::from_le_bytes(request.get(..2)?.try_into().ok()?));
    let view = request.get(2..2 + name)?;
    let chunk = request.get(2 + name..)?;
    if chunk.len() < 120 || &chunk[..4] != b"CXB2" || chunk[4] != 1 { return None; }
    if view == b"broken" { return Some(r#"{"rows":[]}"#.into()); }
    let mut cells = Vec::new();
    let mut record = &chunk[120..];
    for _ in 0..u32_at(chunk, 40) {
        let length = u32_at(record, 48);
        let data = &record[60..60 + length];
        let sum: u32 = data.iter().map(|&byte| u32::from(byte)).sum();
        let half = data.first().map_or("null".into(), |&byte| (f64::from(byte) / 2.0).to_string());
        cells.push(format!("[{sum},{half}]"));
        record = &record[60 + length..];
    }
    record.is_empty().then(|| format!(r#"{{"rows":[{}]}}"#, cells.join(",")))
}

#[no_mangle]
pub unsafe extern "C" fn cx_plugin_invoke(_handle: u64, action: *const u8, action_len: u32,
    request: *const u8, request_len: u32, reply: *mut u8, capacity: u32, written: *mut u32) -> u32 {
    let action = unsafe { slice::from_raw_parts(action, action_len as usize) };
    let request = unsafe { slice::from_raw_parts(request, request_len as usize) };
    let reply = unsafe { slice::from_raw_parts_mut(reply, capacity as usize) };
    let data = match action {
        b"trace_view.describe" => TRACE.to_vec(),
        b"about" => b"Computed".to_vec(),
        b"trace_view.rows" => match rows(request) {
            Some(text) => text.into_bytes(),
            None => return 2,
        },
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
pub extern "C" fn cx_plugin_destroy(_handle: u64) -> u32 { 0 }
