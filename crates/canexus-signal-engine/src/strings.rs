//! Compact string interning.
//!
//! All distinct segment names (variables, members, scopes, compilation units)
//! and type names are stored once in one contiguous UTF-8 buffer. A
//! [`Sym`] is a dense `u32` handle into that buffer. The lookup table uses
//! open addressing over `u32` handles, so the per-string overhead is one
//! offset plus at most two table slots.

/// Dense handle of an interned string. [`Sym::NONE`] marks an absent string.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Sym(pub u32);

impl Sym {
    /// Sentinel for "no string".
    pub const NONE: Self = Self(u32::MAX);

    /// True unless this is [`Sym::NONE`].
    #[must_use]
    pub const fn is_some(self) -> bool {
        self.0 != u32::MAX
    }
}

const EMPTY: u32 = u32::MAX;

/// FxHash-style multiplicative hash; deterministic across runs and hosts.
#[must_use]
pub fn hash_str(value: &str) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut hash = 0u64;
    let bytes = value.as_bytes();
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk);
        hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
    }
    for &byte in remainder {
        hash = (hash.rotate_left(5) ^ u64::from(byte)).wrapping_mul(K);
    }
    (hash.rotate_left(5) ^ bytes.len() as u64).wrapping_mul(K)
}

/// Append-only interner. Strings are never removed within a generation.
#[derive(Clone, Debug, Default)]
pub struct StringPool {
    bytes: String,
    /// `offsets[i]..offsets[i + 1]` is string `i`; always one longer than len.
    offsets: Vec<u32>,
    table: Vec<u32>,
}

/// Interning failed because the pool reached its 4 GiB addressing limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PoolFull;

impl StringPool {
    /// Creates an empty pool.
    #[must_use]
    pub fn new() -> Self {
        Self {
            bytes: String::new(),
            offsets: vec![0],
            table: Vec::new(),
        }
    }

    /// Number of distinct strings.
    #[must_use]
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// True if no string was interned.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total UTF-8 bytes of all distinct strings.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// Heap bytes retained by the pool, including spare capacity.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.bytes.capacity() + self.offsets.capacity() * 4 + self.table.capacity() * 4
    }

    /// Returns the string of a valid handle, or `""` for [`Sym::NONE`].
    #[must_use]
    pub fn get(&self, sym: Sym) -> &str {
        if !sym.is_some() {
            return "";
        }
        let index = sym.0 as usize;
        match (self.offsets.get(index), self.offsets.get(index + 1)) {
            (Some(&start), Some(&end)) => {
                self.bytes.get(start as usize..end as usize).unwrap_or("")
            }
            _ => "",
        }
    }

    /// Iterates all strings with their handles in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (Sym, &str)> + '_ {
        (0..self.len()).map(|index| (Sym(index as u32), self.get(Sym(index as u32))))
    }

    /// Looks up an existing string without inserting it.
    #[must_use]
    pub fn find(&self, value: &str) -> Option<Sym> {
        if self.table.is_empty() {
            return None;
        }
        let mask = self.table.len() - 1;
        let mut slot = hash_str(value) as usize & mask;
        loop {
            let entry = self.table[slot];
            if entry == EMPTY {
                return None;
            }
            if self.get(Sym(entry)) == value {
                return Some(Sym(entry));
            }
            slot = (slot + 1) & mask;
        }
    }

    /// Interns `value`, returning the existing handle for a repeated string.
    pub fn intern(&mut self, value: &str) -> Result<Sym, PoolFull> {
        if let Some(sym) = self.find(value) {
            return Ok(sym);
        }
        let id = u32::try_from(self.len()).map_err(|_| PoolFull)?;
        if id == EMPTY - 1 {
            return Err(PoolFull);
        }
        let end = self
            .bytes
            .len()
            .checked_add(value.len())
            .and_then(|end| u32::try_from(end).ok())
            .ok_or(PoolFull)?;
        if (self.len() + 1) * 2 > self.table.len() {
            self.grow();
        }
        self.bytes.push_str(value);
        self.offsets.push(end);
        let mask = self.table.len() - 1;
        let mut slot = hash_str(value) as usize & mask;
        while self.table[slot] != EMPTY {
            slot = (slot + 1) & mask;
        }
        self.table[slot] = id;
        Ok(Sym(id))
    }

    fn grow(&mut self) {
        let size = (self.table.len() * 2)
            .max((self.len() * 2 + 2).next_power_of_two())
            .max(64);
        self.table = vec![EMPTY; size];
        let mask = size - 1;
        for index in 0..self.len() {
            let mut slot = hash_str(self.get(Sym(index as u32))) as usize & mask;
            while self.table[slot] != EMPTY {
                slot = (slot + 1) & mask;
            }
            self.table[slot] = index as u32;
        }
    }

    /// Releases spare capacity after construction.
    pub fn shrink(&mut self) {
        self.bytes.shrink_to_fit();
        self.offsets.shrink_to_fit();
    }

    /// Raw parts for persistence: the buffer and the offsets.
    #[must_use]
    pub fn parts(&self) -> (&str, &[u32]) {
        (&self.bytes, &self.offsets)
    }

    /// Rebuilds a pool from persisted parts after validating every offset.
    #[must_use]
    pub fn from_parts(bytes: String, offsets: Vec<u32>) -> Option<Self> {
        if offsets.first() != Some(&0) || offsets.last().copied()? as usize != bytes.len() {
            return None;
        }
        if offsets
            .windows(2)
            .any(|w| w[0] > w[1] || !bytes.is_char_boundary(w[1] as usize))
        {
            return None;
        }
        let mut pool = Self {
            bytes,
            offsets,
            table: Vec::new(),
        };
        pool.grow();
        // Persisted pools must not contain duplicates; interning is a set.
        let unique =
            (0..pool.len()).all(|i| pool.find(pool.get(Sym(i as u32))) == Some(Sym(i as u32)));
        unique.then_some(pool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interning_is_idempotent_and_round_trips() {
        let mut pool = StringPool::new();
        let names: Vec<String> = (0..5000).map(|i| format!("name_{}", i % 1234)).collect();
        let syms: Vec<Sym> = names.iter().map(|n| pool.intern(n).unwrap()).collect();
        assert_eq!(pool.len(), 1234);
        for (name, sym) in names.iter().zip(&syms) {
            assert_eq!(pool.get(*sym), name);
            assert_eq!(pool.find(name), Some(*sym));
        }
        assert_eq!(pool.find("missing"), None);
        assert_eq!(pool.get(Sym::NONE), "");
        let empty = pool.intern("").unwrap();
        assert_eq!(pool.get(empty), "");
        let (bytes, offsets) = pool.parts();
        let copy = StringPool::from_parts(bytes.to_owned(), offsets.to_vec()).unwrap();
        assert_eq!(copy.find("name_7"), pool.find("name_7"));
        assert!(StringPool::from_parts("ab".into(), vec![0, 1, 1, 2, 9]).is_none());
        assert!(StringPool::from_parts("aa".into(), vec![0, 1, 2]).is_none());
    }

    #[test]
    fn hash_is_stable() {
        assert_eq!(hash_str("engine.rpm"), hash_str("engine.rpm"));
        assert_ne!(hash_str("a"), hash_str("b"));
    }
}
