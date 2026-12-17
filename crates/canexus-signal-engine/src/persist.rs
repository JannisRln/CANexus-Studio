//! Optional versioned on-disk index cache.
//!
//! A cache file stores only the primary template vectors and the string
//! pool; derived tables are recomputed and every reference is validated on
//! load. The file is bound to the SHA-256 and length of the exact ELF bytes
//! and protected by a trailing SHA-256 of its contents. Writes go to a
//! temporary file in the target directory, are flushed and then atomically
//! renamed. Any mismatch, truncation or corruption is reported as
//! [`EngineError::InvalidCache`]; callers rebuild from the ELF.
//!
//! A cache is never authority for live ECU addresses or access: a loaded
//! index reports [`SignalIndex::from_cache`] and gets a fresh generation.

use crate::index::{
    IndexLimits, RootInfo, Shape, SignalIndex, SourceIdentity, TypeInfo, KIND_ELEMENT, KIND_ROOT,
    NONE,
};
use crate::strings::{StringPool, Sym};
use crate::sync::IndexGeneration;
use crate::{EngineError, Result};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::Path;

const MAGIC: &[u8; 8] = b"CXSIGIX\0";
/// On-disk format version; bump on any layout or semantic change.
pub const FORMAT_VERSION: u32 = 2;
/// Default upper bound for a cache file that will be read.
pub const DEFAULT_MAX_CACHE_BYTES: u64 = 4 << 30;

struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, v: &[u8]) {
        self.u64(v.len() as u64);
        self.0.extend_from_slice(v);
    }
    fn u32s(&mut self, v: impl ExactSizeIterator<Item = u32>) {
        self.u64(v.len() as u64);
        v.for_each(|x| self.u32(x));
    }
    fn u64s(&mut self, v: &[u64]) {
        self.u64(v.len() as u64);
        v.iter().for_each(|&x| self.u64(x));
    }
}

struct Reader<'a>(&'a [u8]);

fn bad<T>(what: &'static str) -> Result<T> {
    Err(EngineError::InvalidCache(what))
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            return bad("truncated");
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().unwrap_or_default(),
        ))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().unwrap_or_default(),
        ))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().unwrap_or_default(),
        ))
    }
    fn len(&mut self, element: usize) -> Result<usize> {
        let n = usize::try_from(self.u64()?).map_err(|_| EngineError::InvalidCache("length"))?;
        if n.checked_mul(element)
            .is_none_or(|bytes| bytes > self.0.len())
        {
            return bad("length");
        }
        Ok(n)
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.len(1)?;
        self.take(n)
    }
    fn u32s(&mut self) -> Result<Vec<u32>> {
        let n = self.len(4)?;
        (0..n).map(|_| self.u32()).collect()
    }
    fn u64s(&mut self) -> Result<Vec<u64>> {
        let n = self.len(8)?;
        (0..n).map(|_| self.u64()).collect()
    }
}

/// Serializes an index into the cache format.
#[must_use]
pub fn encode(index: &SignalIndex) -> Vec<u8> {
    let mut w = Writer(Vec::with_capacity(
        index.template_count() * 40 + index.strings.byte_len(),
    ));
    w.0.extend_from_slice(MAGIC);
    w.u32(FORMAT_VERSION);
    w.0.extend_from_slice(&index.source.content_hash);
    w.u64(index.source.length);
    match &index.source.build_id {
        Some(id) => {
            w.u8(1);
            w.bytes(id);
        }
        None => w.u8(0),
    }
    w.u8(u8::from(index.complete));
    w.u8(u8::from(index.big_endian));
    let (bytes, offsets) = index.strings.parts();
    w.bytes(bytes.as_bytes());
    w.u32s(offsets.iter().copied());
    w.u64(index.types.len() as u64);
    for ty in &index.types {
        w.u32(ty.name.0);
        w.u8(ty.kind);
        w.u16(ty.encoding);
        w.u64(ty.byte_size);
    }
    w.u32s(index.parent.iter().copied());
    w.u32s(index.name.iter().map(|s| s.0));
    w.bytes(&index.kind);
    w.bytes(&index.flags);
    w.bytes(&index.depth);
    w.u32s(index.ty.iter().copied());
    w.u32s(index.end.iter().copied());
    w.u64s(&index.address);
    w.u32s(index.shape.iter().copied());
    w.u32s(index.roots.iter().copied());
    w.u64(index.root_info.len() as u64);
    for info in &index.root_info {
        w.u32(info.scope.0);
        w.u32(info.unit.0);
        w.u32(info.parts_start);
        w.u32(info.parts_len);
    }
    w.u32s(index.scope_parts.iter().map(|s| s.0));
    w.u64(index.shapes.len() as u64);
    for shape in &index.shapes {
        w.u32(shape.start);
        w.u8(shape.rank);
        w.u64(shape.count);
    }
    w.u64s(&index.dims);
    w.u64s(&index.strides);
    let digest = Sha256::digest(&w.0);
    w.0.extend_from_slice(&digest);
    w.0
}

/// Deserializes and fully validates a cache image for `source`.
pub fn decode(data: &[u8], source: &SourceIdentity) -> Result<SignalIndex> {
    if data.len() < MAGIC.len() + 32 {
        return bad("truncated");
    }
    let (body, digest) = data.split_at(data.len() - 32);
    if Sha256::digest(body).as_slice() != digest {
        return bad("checksum");
    }
    let mut r = Reader(body);
    if r.take(8)? != MAGIC {
        return bad("magic");
    }
    if r.u32()? != FORMAT_VERSION {
        return bad("format version");
    }
    if r.take(32)? != source.content_hash || r.u64()? != source.length {
        return bad("artifact mismatch");
    }
    let build_id = match r.u8()? {
        0 => None,
        1 => Some(r.bytes()?.to_vec()),
        _ => return bad("build id"),
    };
    if build_id != source.build_id {
        return bad("artifact mismatch");
    }
    let complete = r.u8()? != 0;
    let big_endian = r.u8()? != 0;
    let text =
        String::from_utf8(r.bytes()?.to_vec()).map_err(|_| EngineError::InvalidCache("strings"))?;
    let offsets = r.u32s()?;
    let strings =
        StringPool::from_parts(text, offsets).ok_or(EngineError::InvalidCache("strings"))?;
    let sym_ok = |s: u32| s == NONE || (s as usize) < strings.len();
    let type_count = r.len(15)?;
    let mut types = Vec::with_capacity(type_count);
    for _ in 0..type_count {
        let name = r.u32()?;
        if !sym_ok(name) || name == NONE {
            return bad("type name");
        }
        let kind = r.u8()?;
        let encoding = r.u16()?;
        let byte_size = r.u64()?;
        let sym = Sym(name);
        types.push(TypeInfo {
            name: sym,
            kind,
            encoding,
            byte_size,
            mask: crate::mask::text_mask(strings.get(sym)),
        });
    }
    let parent = r.u32s()?;
    let name: Vec<Sym> = r.u32s()?.into_iter().map(Sym).collect();
    let kind = r.bytes()?.to_vec();
    let flags = r.bytes()?.to_vec();
    let depth = r.bytes()?.to_vec();
    let ty = r.u32s()?;
    let end = r.u32s()?;
    let address = r.u64s()?;
    let shape = r.u32s()?;
    let roots = r.u32s()?;
    let info_count = r.len(16)?;
    let mut root_info = Vec::with_capacity(info_count);
    for _ in 0..info_count {
        root_info.push(RootInfo {
            scope: Sym(r.u32()?),
            unit: Sym(r.u32()?),
            parts_start: r.u32()?,
            parts_len: r.u32()?,
        });
    }
    let scope_parts: Vec<Sym> = r.u32s()?.into_iter().map(Sym).collect();
    let shape_count = r.len(13)?;
    let mut shapes = Vec::with_capacity(shape_count);
    for _ in 0..shape_count {
        shapes.push(Shape {
            start: r.u32()?,
            rank: r.u8()?,
            count: r.u64()?,
        });
    }
    let dims = r.u64s()?;
    let strides = r.u64s()?;
    if !r.0.is_empty() {
        return bad("trailing data");
    }
    let n = parent.len();
    if [
        name.len(),
        kind.len(),
        flags.len(),
        depth.len(),
        ty.len(),
        end.len(),
        address.len(),
        shape.len(),
    ]
    .iter()
    .any(|&len| len != n)
        || n >= NONE as usize
        || root_info.len() != roots.len()
        || dims.len() != strides.len()
    {
        return bad("vector lengths");
    }
    validate(&ValidationInput {
        parent: &parent,
        name: &name,
        kind: &kind,
        depth: &depth,
        ty: &ty,
        end: &end,
        shape: &shape,
        roots: &roots,
        root_info: &root_info,
        scope_parts: &scope_parts,
        shapes: &shapes,
        dims: &dims,
        types: types.len(),
        sym_ok: &sym_ok,
    })?;
    let mut index = SignalIndex {
        generation: IndexGeneration::next(),
        source: source.clone(),
        strings,
        types,
        parent,
        name,
        kind,
        flags,
        depth,
        ty,
        end,
        size: Vec::new(),
        rel: Vec::new(),
        address,
        shape,
        mask: Vec::new(),
        subtree_mask: Vec::new(),
        subtree_type_mask: Vec::new(),
        subtree_flags: Vec::new(),
        child_start: Vec::new(),
        child_list: Vec::new(),
        roots,
        root_info,
        scope_parts,
        shapes,
        dims,
        strides,
        sorted_roots: Vec::new(),
        total: 0,
        complete,
        big_endian,
        timings: crate::index::BuildTimings::default(),
        from_cache: true,
    };
    index
        .finalize(IndexLimits::default())
        .map_err(|_| EngineError::InvalidCache("signal count"))?;
    // An array template must have exactly one child: its element template.
    for t in 0..n {
        let children = index.children_of(t as u32);
        if children.len() > 1
            && children
                .iter()
                .any(|&c| index.kind[c as usize] == KIND_ELEMENT)
        {
            return bad("array children");
        }
    }
    Ok(index)
}

struct ValidationInput<'a> {
    parent: &'a [u32],
    name: &'a [Sym],
    kind: &'a [u8],
    depth: &'a [u8],
    ty: &'a [u32],
    end: &'a [u32],
    shape: &'a [u32],
    roots: &'a [u32],
    root_info: &'a [RootInfo],
    scope_parts: &'a [Sym],
    shapes: &'a [Shape],
    dims: &'a [u64],
    types: usize,
    sym_ok: &'a dyn Fn(u32) -> bool,
}

fn validate(v: &ValidationInput<'_>) -> Result<()> {
    let n = v.parent.len();
    let mut root_cursor = 0usize;
    for t in 0..n {
        let p = v.parent[t];
        let kind = v.kind[t];
        if (p == NONE) != (kind == KIND_ROOT) || kind > KIND_ELEMENT {
            return bad("node kind");
        }
        if p == NONE {
            if v.roots.get(root_cursor) != Some(&(t as u32)) || v.depth[t] != 0 {
                return bad("roots");
            }
            root_cursor += 1;
        } else {
            let p = p as usize;
            // Preorder: a parent precedes its children and contains them.
            if p >= t || v.end[p] as usize <= t || v.depth[t] != v.depth[p].saturating_add(1) {
                return bad("tree structure");
            }
        }
        if (v.end[t] as usize) <= t || v.end[t] as usize > n || v.depth[t] > 32 {
            return bad("tree structure");
        }
        if (v.ty[t] as usize) >= v.types || !(v.sym_ok)(v.name[t].0) {
            return bad("references");
        }
        if (kind == KIND_ELEMENT) != (v.shape[t] != NONE)
            || (kind == KIND_ELEMENT && v.shape[t] as usize >= v.shapes.len())
            || (kind != KIND_ELEMENT && v.name[t] == Sym::NONE)
        {
            return bad("element shape");
        }
    }
    if root_cursor != v.roots.len() {
        return bad("roots");
    }
    for info in v.root_info {
        let end = info.parts_start as usize + info.parts_len as usize;
        if !(v.sym_ok)(info.scope.0)
            || !(v.sym_ok)(info.unit.0)
            || end > v.scope_parts.len()
            || v.scope_parts[info.parts_start as usize..end]
                .iter()
                .any(|s| !(v.sym_ok)(s.0) || *s == Sym::NONE)
        {
            return bad("root identity");
        }
    }
    for shape in v.shapes {
        let start = shape.start as usize;
        let end = start + usize::from(shape.rank);
        if shape.rank == 0 || end > v.dims.len() {
            return bad("shape");
        }
        let mut count = 1u64;
        for &dim in &v.dims[start..end] {
            if dim == 0 {
                return bad("shape");
            }
            count = count
                .checked_mul(dim)
                .ok_or(EngineError::InvalidCache("shape"))?;
        }
        if count != shape.count {
            return bad("shape");
        }
    }
    Ok(())
}

/// Writes a cache file atomically (temporary file, flush, rename).
pub fn store(index: &SignalIndex, path: &Path) -> Result<()> {
    let data = encode(index);
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| EngineError::Io(e.to_string()))?;
    let file_name = path
        .file_name()
        .ok_or(EngineError::Io("cache path has no file name".into()))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let temporary = dir.join(format!(
        ".{}.{}.{nonce}.tmp",
        file_name.to_string_lossy(),
        std::process::id()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temporary);
        return Err(EngineError::Io(error.to_string()));
    }
    Ok(())
}

/// Reads and validates a cache file for `source`.
pub fn load(path: &Path, source: &SourceIdentity, max_bytes: u64) -> Result<SignalIndex> {
    let length = std::fs::metadata(path)
        .map_err(|e| EngineError::Io(e.to_string()))?
        .len();
    if length > max_bytes {
        return Err(EngineError::LimitExceeded("cache file size"));
    }
    let data = std::fs::read(path).map_err(|e| EngineError::Io(e.to_string()))?;
    decode(&data, source)
}

/// Outcome of [`load_or_build`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CacheOutcome {
    /// The cache was valid and loaded.
    Hit,
    /// No cache file existed; the index was built and stored.
    Miss,
    /// The cache was rejected for the given reason and rebuilt.
    Rebuilt(String),
    /// The index was built but storing the cache failed (non-fatal).
    StoreFailed(String),
}

/// Loads a valid cache for `source` or builds the index and stores it.
pub fn load_or_build(
    path: &Path,
    source: &SourceIdentity,
    build: impl FnOnce() -> Result<SignalIndex>,
) -> Result<(SignalIndex, CacheOutcome)> {
    let outcome = match load(path, source, DEFAULT_MAX_CACHE_BYTES) {
        Ok(index) => return Ok((index, CacheOutcome::Hit)),
        Err(EngineError::Io(_)) if !path.exists() => CacheOutcome::Miss,
        Err(error) => CacheOutcome::Rebuilt(error.to_string()),
    };
    let index = build()?;
    match store(&index, path) {
        Ok(()) => Ok((index, outcome)),
        Err(error) => Ok((index, CacheOutcome::StoreFailed(error.to_string()))),
    }
}
