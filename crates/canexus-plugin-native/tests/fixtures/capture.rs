//! Standalone ABI-2 fixture. No dependency on host crate or Rust layout.
use std::{collections::BTreeMap, slice, sync::{Mutex, atomic::{AtomicU64, Ordering}}};

static NEXT: AtomicU64 = AtomicU64::new(1);
// Counts: CAN, Ethernet, flag mask, payload bytes, max overflow,
// CAN generation, Ethernet generation, chunks.
static STATES: Mutex<BTreeMap<u64, [u64; 8]>> = Mutex::new(BTreeMap::new());

#[no_mangle]
pub extern "C" fn cx_plugin_abi_version() -> u32 {
    if cfg!(rx_legacy) { 1 } else { 2 }
}

#[no_mangle]
pub unsafe extern "C" fn cx_plugin_descriptor(reply: *mut u8, capacity: u32, written: *mut u32) -> u32 {
    let mut out = Vec::new();
    fn string(out: &mut Vec<u8>, s: &[u8]) {
        out.extend_from_slice(&(s.len() as u16).to_le_bytes());
        out.extend_from_slice(s);
    }
    string(&mut out, b"example.echo");
    out.extend_from_slice(&[1, 0, 0, 0, 0, 0, 2, 0, 5, 4, 1, 0]);
    string(&mut out, b"stats");
    string(&mut out, b"Stats");
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&64u32.to_le_bytes());
    if capacity < out.len() as u32 { return 1; }
    unsafe {
        slice::from_raw_parts_mut(reply, capacity as usize)[..out.len()].copy_from_slice(&out);
        *written = out.len() as u32;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn cx_plugin_create(handle: *mut u64) -> u32 {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    STATES.lock().unwrap().insert(id, [0; 8]);
    unsafe { *handle = id; }
    0
}

#[no_mangle]
pub unsafe extern "C" fn cx_plugin_invoke(handle: u64, action: *const u8, action_len: u32,
    _request: *const u8, request_len: u32, reply: *mut u8, capacity: u32, written: *mut u32) -> u32 {
    if request_len != 0 || capacity < 64 || unsafe { slice::from_raw_parts(action, action_len as usize) } != b"stats" {
        return 2;
    }
    let states = STATES.lock().unwrap();
    let Some(state) = states.get(&handle) else { return 3; };
    let reply = unsafe { slice::from_raw_parts_mut(reply, capacity as usize) };
    for (bytes, value) in reply.chunks_exact_mut(8).zip(state) {
        bytes.copy_from_slice(&value.to_le_bytes());
    }
    unsafe { *written = 64; }
    0
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset+4].try_into().unwrap())
}
fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset+8].try_into().unwrap())
}

#[cfg(not(rx_missing))]
#[no_mangle]
pub unsafe extern "C" fn cx_plugin_capture(handle: u64, bytes: *const u8, length: u32) -> u32 {
    let bytes = unsafe { slice::from_raw_parts(bytes, length as usize) };
    if bytes.len() < 120 || bytes.len() > 1048576 || &bytes[..4] != b"CXB2" || bytes[5..8] != [0; 3] {
        return 4;
    }
    let transport = bytes[4];
    if !matches!(transport, 1 | 2) || u64_at(bytes, 24) != 1 { return 5; }
    if cfg!(rx_fail) && transport == 2 { return 6; }
    let total = u32_at(bytes, 32);
    let offset = u32_at(bytes, 36);
    let count = u32_at(bytes, 40);
    if count == 0 || count > 256 || offset + count > total { return 7; }
    let mut states = STATES.lock().unwrap();
    let Some(state) = states.get_mut(&handle) else { return 8; };
    let mut updated = *state;
    let generation = u64_at(bytes, 8);
    let generation_index = if transport == 1 { 5 } else { 6 };
    if generation == 0 || (updated[generation_index] != 0 && updated[generation_index] != generation) { return 9; }
    updated[generation_index] = generation;
    updated[4] = updated[4].max(u64_at(bytes, 48));
    let mut pos = 120;
    for _ in 0..count {
        if bytes.len() - pos < 60 { return 10; }
        let rec = &bytes[pos..pos+60];
        let len = u32_at(rec, 48) as usize;
        if bytes.len() - pos - 60 < len { return 11; }
        let payload = &bytes[pos+60..pos+60+len];
        // Independently verify the original fixture timestamp and metadata.
        if rec[13] != 2 || rec[14] != 0 || u64_at(rec, 32) != 125 || u64_at(rec, 40) != 2 {
            return 12;
        }
        if u64_at(rec, 24) != u64::from(transport) { return 13; }
        if transport == 1 {
            let sequence = u64_at(rec, 0);
            let ticks = sequence / 4 * 30 + [0, 10, 10, 25][(sequence % 4) as usize];
            if sequence != updated[0] || u64_at(rec, 16) != ticks { return 17; }
            if cfg!(rx_fail) && (total != 300 || (offset, count) != if updated[7] == 0 { (0, 256) } else { (256, 44) }) { return 18; }
            let id = u32_at(rec, 52);
            match (id, rec[56], rec[57]) {
                (0x123, 0, 2) if payload == [0x12, 0x34] && rec[12] == 0 && u32_at(rec, 8) == 0 => updated[2] |= 1,
                (0x1abcde, 7, 15) if payload == [0xa5; 64] && rec[12] == 0 && u32_at(rec, 8) == 1 => updated[2] |= 2,
                (0x456, 16, 8) if payload.is_empty() && rec[12] == 1 => updated[2] |= 4,
                (0, 0, 0) if payload.is_empty() => updated[2] |= 8,
                _ => return 14,
            }
            updated[0] += 1;
        } else {
            if rec[52..60] != [0; 8] || payload.len() != 60 || payload[..6] != [0xff; 6] || payload[12..14] != [8, 0] { return 15; }
            updated[1] += 1;
        }
        updated[3] += len as u64;
        pos += 60 + len;
    }
    if pos != bytes.len() { return 16; }
    updated[7] += 1;
    *state = updated;
    0
}

#[no_mangle]
pub extern "C" fn cx_plugin_destroy(handle: u64) -> u32 {
    if STATES.lock().unwrap().remove(&handle).is_some() { 0 } else { 1 }
}
