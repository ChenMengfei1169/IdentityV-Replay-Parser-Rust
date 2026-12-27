//! Compact arena-backed pickle (protocol 2) reader for battle snapshots.
//!
//! `pickle::unpickle` materializes the whole Python object graph with
//! reference-counted containers and string keys. Battle snapshot shards are
//! large and the analysis window only looks at a few fields, so this reader
//! trades generality for speed:
//!
//! * values live in a flat `Vec<Node>` (16 bytes per node) and every
//!   container's children / string bytes are appended to shared pools, so a
//!   shard decodes without a single per-container heap allocation;
//! * the operand stack and memo hold 4-byte node ids; memo hits are one
//!   integer copy;
//! * buffers are owned by the arena and reused across shards on each worker;
//! * anything outside the protocol 2 subset actually emitted by the game
//!   returns `Unsupported`, and the caller falls back to the generic reader so
//!   error messages and rare opcodes keep their exact behavior.

use std::fmt::Write as _;

use smol_str::SmolStr;

/// Small integer sink used by [`Arena::collect_ints_bounded`] so callers can
/// collect directly into an inline small vector without a temporary `Vec`.
pub trait IntSink {
    fn push_int(&mut self, value: i64);
    fn int_len(&self) -> usize;
}

use crate::pickle_ops::*;
use crate::text::{push_bounded, truncate_bounded};

/// Sentinel for an unset dense memo slot.
const EMPTY_SLOT: u32 = u32::MAX;

/// Fast non-cryptographic hash for short strings (FxHash-style word mix).
///
/// Pickle keys are short (most are 2-12 bytes), so the common sizes load
/// up to two overlapping words directly instead of setting up a chunk
/// iterator; long values fall back to the full 8-byte loop.
#[inline]
fn hash_bytes(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let len = bytes.len();
    let mut hash = (len as u64).wrapping_mul(K);
    if len >= 8 {
        // SAFETY: bounds checked by the length test above.
        let head = u64::from_le_bytes(unsafe { *(bytes.as_ptr() as *const [u8; 8]) });
        let tail = u64::from_le_bytes(unsafe { *(bytes.as_ptr().add(len - 8) as *const [u8; 8]) });
        hash = (hash.rotate_left(5) ^ head).wrapping_mul(K);
        hash = (hash.rotate_left(5) ^ tail).wrapping_mul(K);
        if len > 16 {
            let mut chunks = bytes[8..len - 8].chunks_exact(8);
            for chunk in &mut chunks {
                let word = u64::from_le_bytes(chunk.try_into().unwrap());
                hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
            }
            let rest = chunks.remainder();
            if !rest.is_empty() {
                let mut word = 0u64;
                for (index, &byte) in rest.iter().enumerate() {
                    word |= (byte as u64) << (index * 8);
                }
                hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
            }
        }
    } else if len >= 4 {
        let head = u32::from_le_bytes(unsafe { *(bytes.as_ptr() as *const [u8; 4]) }) as u64;
        let tail =
            u32::from_le_bytes(unsafe { *(bytes.as_ptr().add(len - 4) as *const [u8; 4]) }) as u64;
        hash = (hash.rotate_left(5) ^ head).wrapping_mul(K);
        hash = (hash.rotate_left(5) ^ tail).wrapping_mul(K);
    } else if len > 0 {
        let first = bytes[0] as u64;
        let middle = bytes[len >> 1] as u64;
        let last = bytes[len - 1] as u64;
        let word = first | (middle << 8) | (last << 16) | ((len as u64) << 24);
        hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
    }
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^ (hash >> 33)
}

/// An object pickled by reference (GLOBAL + REDUCE + BUILD).
pub struct Instance {
    module: SmolStr,
    name: SmolStr,
    state: Option<u32>,
}

/// Bucket count of the string intern table (power of two).
const INTERN_INITIAL_SLOTS: usize = 512;

/// One value in the arena. Container payloads are offsets into the shared
/// pools, keeping the node itself at 16 bytes.
pub enum Node {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    ObjectId([u8; 12]),
    /// `hash` caches the low 32 bits of the string hash so rehashing the
    /// intern table during growth never has to re-read or re-hash bytes.
    Str {
        off: u32,
        len: u32,
        hash: u32,
    },
    Bytes {
        off: u32,
        len: u32,
    },
    List {
        start: u32,
        len: u32,
    },
    Tuple {
        start: u32,
        len: u32,
    },
    Set {
        start: u32,
        len: u32,
    },
    Dict {
        start: u32,
        len: u32,
    },
    /// Index into `Buffers::instances`; keeps the enum at 16 bytes with no
    /// per-instance heap allocation.
    Instance(u32),
}

const _: () = assert!(size_of::<Node>() == 16);

/// The stream uses an opcode outside the supported subset; caller falls back.
#[derive(Debug)]
pub struct Unsupported;

#[derive(Default)]
struct Buffers {
    nodes: Vec<Node>,
    /// Element ids for lists, tuples and sets.
    id_pool: Vec<u32>,
    /// Key/value pairs for dicts.
    dict_pool: Vec<(u32, u32)>,
    /// UTF-8 bytes for strings.
    str_pool: Vec<u8>,
    /// Raw bytes for BINSTRING payloads (ObjectId states).
    bytes_pool: Vec<u8>,
    stack: Vec<u32>,
    marks: Vec<usize>,
    memo: Vec<u32>,
    /// Pooled GLOBAL/REDUCE instances (no per-instance Box).
    instances: Vec<Instance>,
    /// Open-addressing string intern table: node id + 1 per bucket, 0 = empty.
    /// Every `Node::Str` is interned, so equal strings share one node id and
    /// key comparisons become integer comparisons.
    intern_slots: Vec<u32>,
    intern_count: usize,
    root: u32,
    /// Shared ids of the four singleton nodes every parse starts with.
    none_id: u32,
    true_id: u32,
    false_id: u32,
    empty_tuple_id: u32,
}

impl Buffers {
    #[inline]
    fn push(&mut self, node: Node) -> u32 {
        let id = self.nodes.len() as u32;
        self.nodes.push(node);
        id
    }

    #[inline]
    fn str_of(&self, id: u32) -> Option<&str> {
        match self.node_of(id) {
            Node::Str { off, len, .. } => {
                let start = *off as usize;
                let end = start + *len as usize;
                // SAFETY: strings are only interned after UTF-8 validation
                // (invalid UTF-8 is lossily converted before insertion).
                Some(unsafe {
                    std::str::from_utf8_unchecked(self.str_pool.get_unchecked(start..end))
                })
            }
            _ => None,
        }
    }

    /// Finds the bucket for `bytes`; returns the slot index and the node id if
    /// the string is already interned. The table must have at least one slot.
    #[inline]
    fn intern_slot_for(&self, bytes: &[u8], hash: u64) -> (usize, Option<u32>) {
        let mask = self.intern_slots.len() - 1;
        let mut index = (hash as usize) & mask;
        loop {
            let slot = self.intern_slots[index];
            if slot == 0 {
                return (index, None);
            }
            let id = slot - 1;
            if let Node::Str { off, len, .. } = self.nodes[id as usize]
                && len as usize == bytes.len()
            {
                let start = off as usize;
                if &self.str_pool[start..start + bytes.len()] == bytes {
                    return (index, Some(id));
                }
            }
            index = (index + 1) & mask;
        }
    }

    /// Looks up an interned string without inserting.
    #[inline]
    fn intern_find(&self, bytes: &[u8]) -> Option<u32> {
        if self.intern_slots.is_empty() {
            return None;
        }
        self.intern_slot_for(bytes, hash_bytes(bytes)).1
    }

    fn grow_intern(&mut self) {
        let new_len = (self.intern_slots.len() * 2).max(INTERN_INITIAL_SLOTS);
        let mut slots = vec![0u32; new_len];
        let mask = new_len - 1;
        let old = std::mem::take(&mut self.intern_slots);
        for slot in old {
            if slot == 0 {
                continue;
            }
            let id = slot - 1;
            let stored = match &self.nodes[id as usize] {
                Node::Str { hash, .. } => *hash as usize,
                _ => continue,
            };
            let mut index = stored & mask;
            while slots[index] != 0 {
                index = (index + 1) & mask;
            }
            slots[index] = slot;
        }
        self.intern_slots = slots;
    }

    /// Returns the shared node id for `bytes`, inserting it when new.
    #[inline]
    fn intern_str(&mut self, bytes: &[u8]) -> Result<u32, Unsupported> {
        let hash = hash_bytes(bytes);
        let mut insert_at = None;
        if !self.intern_slots.is_empty() {
            let (index, found) = self.intern_slot_for(bytes, hash);
            if let Some(id) = found {
                return Ok(id);
            }
            insert_at = Some(index);
        }
        let grew = self.intern_slots.is_empty()
            || (self.intern_count + 1) * 4 >= self.intern_slots.len() * 3;
        if grew {
            self.grow_intern();
        }
        let off = self.str_pool.len();
        let len = bytes.len();
        if off + len > u32::MAX as usize {
            return Err(Unsupported);
        }
        self.str_pool.extend_from_slice(bytes);
        let id = self.push(Node::Str {
            off: off as u32,
            len: len as u32,
            hash: hash as u32,
        });
        let mut index = if grew {
            (hash as usize) & (self.intern_slots.len() - 1)
        } else {
            insert_at.unwrap_or(0)
        };
        if grew {
            let mask = self.intern_slots.len() - 1;
            while self.intern_slots[index] != 0 {
                index = (index + 1) & mask;
            }
        }
        self.intern_slots[index] = id + 1;
        self.intern_count += 1;
        Ok(id)
    }

    #[inline]
    fn push_instance(&mut self, module: SmolStr, name: SmolStr, state: Option<u32>) -> u32 {
        let index = self.instances.len() as u32;
        self.instances.push(Instance {
            module,
            name,
            state,
        });
        self.push(Node::Instance(index))
    }

    /// Node by id; every id reaching an accessor was minted by this arena.
    #[inline(always)]
    fn node_of(&self, id: u32) -> &Node {
        debug_assert!((id as usize) < self.nodes.len());
        // SAFETY: node ids are arena indices, validated by construction.
        unsafe { self.nodes.get_unchecked(id as usize) }
    }

    #[inline]
    fn as_dict(&self, id: u32) -> Option<&[(u32, u32)]> {
        match self.node_of(id) {
            Node::Dict { start, len } => {
                let start = *start as usize;
                // SAFETY: dict pools only hold ranges produced by the parser.
                Some(unsafe { self.dict_pool.get_unchecked(start..start + *len as usize) })
            }
            _ => None,
        }
    }

    #[inline]
    fn as_tuple(&self, id: u32) -> Option<&[u32]> {
        match self.node_of(id) {
            Node::Tuple { start, len } => {
                let start = *start as usize;
                Some(unsafe { self.id_pool.get_unchecked(start..start + *len as usize) })
            }
            _ => None,
        }
    }

    #[inline]
    fn keys_equal(&self, left: u32, right: u32) -> bool {
        // All string nodes are interned, so equal strings are the same node id.
        match (&self.nodes[left as usize], &self.nodes[right as usize]) {
            (Node::Str { .. }, Node::Str { .. }) => left == right,
            (Node::Int(a), Node::Int(b)) => a == b,
            _ => false,
        }
    }
}

/// Returns where an updated region of `len` pooled elements should live: the
/// old offset when it already sits at the pool tail (extend in place), or a
/// fresh copy at the tail so earlier aliases keep their original range.
fn tail_or_relocate<T: Copy>(pool: &mut Vec<T>, old_start: u32, old_len: u32) -> u32 {
    if old_start as usize + old_len as usize == pool.len() {
        return old_start;
    }
    let new_start = pool.len() as u32;
    if old_len > 0 {
        let start = old_start as usize;
        pool.extend_from_within(start..start + old_len as usize);
    }
    new_start
}

/// Reader over the arena after a parse. All ids are valid node indices.
pub struct Arena {
    buffers: Buffers,
}

impl Arena {
    pub fn new() -> Arena {
        Arena {
            buffers: Buffers::default(),
        }
    }

    #[inline]
    pub fn node(&self, id: u32) -> &Node {
        self.buffers.node_of(id)
    }

    #[inline]
    pub fn root(&self) -> u32 {
        self.buffers.root
    }

    /// Temporary profiling helper.
    pub fn node_count(&self) -> usize {
        self.buffers.nodes.len()
    }

    #[inline]
    pub fn as_dict(&self, id: u32) -> Option<&[(u32, u32)]> {
        self.buffers.as_dict(id)
    }

    #[inline]
    pub fn as_list(&self, id: u32) -> Option<&[u32]> {
        match self.buffers.node_of(id) {
            Node::List { start, len } => {
                let start = *start as usize;
                Some(unsafe {
                    self.buffers
                        .id_pool
                        .get_unchecked(start..start + *len as usize)
                })
            }
            _ => None,
        }
    }

    #[inline]
    pub fn as_tuple(&self, id: u32) -> Option<&[u32]> {
        self.buffers.as_tuple(id)
    }

    #[inline]
    pub fn as_sequence(&self, id: u32) -> Option<&[u32]> {
        let (start, len) = match self.buffers.node_of(id) {
            Node::List { start, len } | Node::Tuple { start, len } | Node::Set { start, len } => {
                (*start as usize, *len as usize)
            }
            _ => return None,
        };
        Some(unsafe { self.buffers.id_pool.get_unchecked(start..start + len) })
    }

    #[inline]
    pub fn as_int(&self, id: u32) -> Option<i64> {
        match self.buffers.node_of(id) {
            Node::Int(value) => Some(*value),
            _ => None,
        }
    }

    #[inline]
    pub fn as_float(&self, id: u32) -> Option<f64> {
        match self.buffers.node_of(id) {
            Node::Float(value) => Some(*value),
            Node::Int(value) => Some(*value as f64),
            _ => None,
        }
    }

    #[inline]
    pub fn as_str(&self, id: u32) -> Option<&str> {
        self.buffers.str_of(id)
    }

    /// First entry of a dict whose string key has node id `key_id`.
    /// Every string is interned, so callers resolve their fixed key names once
    /// per parse and then compare 4-byte ids instead of string bytes.
    #[inline]
    pub fn dict_find_id(&self, dict: u32, key_id: u32) -> Option<u32> {
        let entries = self.buffers.as_dict(dict)?;
        // Event dictionaries overwhelmingly put `et` first; checking the
        // first slot before the loop turns that lookup into one compare.
        if let Some(&(name, value)) = entries.first() {
            if name == key_id {
                return Some(value);
            }
            for &(name, value) in &entries[1..] {
                if name == key_id {
                    return Some(value);
                }
            }
        }
        None
    }

    /// Resolves a known key name to its interned node id once per parse, so
    /// repeated lookups can use [`Arena::dict_find_id`] with integer compares.
    #[inline]
    pub fn intern_id(&self, key: &str) -> Option<u32> {
        self.buffers.intern_find(key.as_bytes())
    }

    /// Parses a protocol 2 pickle stream into the arena, reusing all buffers
    /// across calls (one arena lives on each decoder worker thread).
    pub fn parse(&mut self, data: &[u8]) -> Result<(), Unsupported> {
        if data.len() < 2 || data[0] != OP_PROTO || data[1] != 2 {
            return Err(Unsupported);
        }
        self.reset_buffers(data);
        self.parse_stack(data)
    }

    /// Clears every buffer and installs the four singleton nodes.
    fn reset_buffers(&mut self, data: &[u8]) {
        let b = &mut self.buffers;
        b.nodes.clear();
        b.id_pool.clear();
        b.dict_pool.clear();
        b.str_pool.clear();
        b.bytes_pool.clear();
        b.stack.clear();
        b.marks.clear();
        b.memo.clear();
        b.instances.clear();
        b.intern_count = 0;
        if b.intern_slots.len() < INTERN_INITIAL_SLOTS {
            b.intern_slots = vec![0u32; INTERN_INITIAL_SLOTS];
        } else {
            b.intern_slots.fill(0);
        }
        // Measured snapshot ratios: one node per ~8.4 input bytes, so the
        // old /9 estimate reallocated (and copied the whole node arena) on
        // nearly every shard. Reserving slightly above the worst observed
        // ratio keeps every pool single-allocation for a whole shard; the
        // capacities persist on the worker's arena across replays.
        let node_hint = data.len() / 7 + 64;
        if b.nodes.capacity() < node_hint {
            b.nodes.reserve(node_hint - b.nodes.len());
        }
        let id_hint = data.len() / 4 + 64;
        if b.id_pool.capacity() < id_hint {
            b.id_pool.reserve(id_hint - b.id_pool.len());
        }
        let dict_hint = data.len() / 6 + 64;
        if b.dict_pool.capacity() < dict_hint {
            b.dict_pool.reserve(dict_hint - b.dict_pool.len());
        }
        let str_hint = data.len() / 4 + 64;
        if b.str_pool.capacity() < str_hint {
            b.str_pool.reserve(str_hint - b.str_pool.len());
        }
        if b.stack.capacity() < 256 {
            b.stack.reserve(256 - b.stack.len());
        }
        if b.marks.capacity() < 32 {
            b.marks.reserve(32 - b.marks.len());
        }
        // Snapshot streams memoize roughly one value per 18 input bytes.
        let memo_hint = (data.len() / 14).clamp(64, 65536);
        if b.memo.capacity() < memo_hint {
            b.memo.reserve(memo_hint - b.memo.len());
        }
        b.none_id = b.push(Node::None);
        b.true_id = b.push(Node::Bool(true));
        b.false_id = b.push(Node::Bool(false));
        b.empty_tuple_id = b.push(Node::Tuple { start: 0, len: 0 });
    }

    /// Stack machine for protocol 2 streams; handles every opcode in the
    /// supported subset.
    fn parse_stack(&mut self, data: &[u8]) -> Result<(), Unsupported> {
        let b = &mut self.buffers;
        let none_id = b.none_id;
        let true_id = b.true_id;
        let false_id = b.false_id;
        let empty_tuple_id = b.empty_tuple_id;

        let mut pos = 2usize;
        let len = data.len();

        macro_rules! need {
            ($n:expr) => {
                if pos + $n > len {
                    return Err(Unsupported);
                }
            };
        }
        macro_rules! u8 {
            () => {{
                need!(1);
                let value = data[pos];
                pos += 1;
                value
            }};
        }
        macro_rules! u32le {
            () => {{
                need!(4);
                let value =
                    u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
                pos += 4;
                value
            }};
        }
        macro_rules! memo_put {
            ($index:expr) => {{
                let index = $index;
                if index >= MEMO_DENSE_LIMIT {
                    return Err(Unsupported);
                }
                let slot = index as usize;
                let Some(&top) = b.stack.last() else {
                    return Err(Unsupported);
                };
                if slot == b.memo.len() {
                    b.memo.push(top);
                } else {
                    if slot > b.memo.len() {
                        b.memo.resize(slot + 1, EMPTY_SLOT);
                    }
                    b.memo[slot] = top;
                }
            }};
        }
        macro_rules! memo_get {
            ($index:expr) => {{
                let index = $index as usize;
                let id = match b.memo.get(index) {
                    Some(&id) if id != EMPTY_SLOT => id,
                    _ => return Err(Unsupported),
                };
                b.stack.push(id);
            }};
        }
        macro_rules! new_utf8 {
            ($bytes:expr) => {{
                let raw: &[u8] = $bytes;
                match std::str::from_utf8(raw) {
                    Ok(_) => b.intern_str(raw)?,
                    Err(_) => {
                        let lossy = String::from_utf8_lossy(raw).into_owned();
                        b.intern_str(lossy.as_bytes())?
                    }
                }
            }};
        }

        loop {
            if pos >= len {
                return Err(Unsupported);
            }
            // SAFETY: bounds checked just above.
            let op = unsafe { *data.get_unchecked(pos) };
            pos += 1;
            // Hot-opcode fast paths. These six opcodes are over 65% of a
            // snapshot stream; handling them before the big dispatch avoids
            // the indirect jump and keeps each handler tiny and inlineable.
            if op == OP_BINGET {
                if pos >= len {
                    return Err(Unsupported);
                }
                let index = unsafe { *data.get_unchecked(pos) } as usize;
                pos += 1;
                match b.memo.get(index) {
                    Some(&id) if id != EMPTY_SLOT => {
                        b.stack.push(id);
                        continue;
                    }
                    _ => return Err(Unsupported),
                }
            }
            if op == OP_LONG_BINPUT {
                if pos + 4 > len {
                    return Err(Unsupported);
                }
                let index =
                    u32::from_le_bytes(unsafe { *(data.as_ptr().add(pos) as *const [u8; 4]) })
                        as usize;
                pos += 4;
                if index >= MEMO_DENSE_LIMIT as usize {
                    return Err(Unsupported);
                }
                let Some(&top) = b.stack.last() else {
                    return Err(Unsupported);
                };
                if index == b.memo.len() {
                    b.memo.push(top);
                } else {
                    if index > b.memo.len() {
                        b.memo.resize(index + 1, EMPTY_SLOT);
                    }
                    b.memo[index] = top;
                }
                continue;
            }
            if op == OP_BINFLOAT {
                if pos + 8 > len {
                    return Err(Unsupported);
                }
                let bits =
                    u64::from_be_bytes(unsafe { *(data.as_ptr().add(pos) as *const [u8; 8]) });
                pos += 8;
                let id = b.push(Node::Float(f64::from_bits(bits)));
                b.stack.push(id);
                continue;
            }
            if op == OP_BININT1 {
                if pos >= len {
                    return Err(Unsupported);
                }
                let value = unsafe { *data.get_unchecked(pos) };
                pos += 1;
                let id = b.push(Node::Int(i64::from(value)));
                b.stack.push(id);
                continue;
            }
            if op == OP_EMPTY_DICT {
                let id = b.push(Node::Dict { start: 0, len: 0 });
                b.stack.push(id);
                continue;
            }
            if op == OP_MARK {
                b.marks.push(b.stack.len());
                continue;
            }
            match op {
                OP_MARK => b.marks.push(b.stack.len()),
                OP_STOP => {
                    let Some(root) = b.stack.pop() else {
                        return Err(Unsupported);
                    };
                    b.root = root;
                    return Ok(());
                }
                OP_POP => {
                    if b.stack.pop().is_none() {
                        return Err(Unsupported);
                    }
                }
                OP_POP_MARK => {
                    let Some(mark) = b.marks.pop() else {
                        return Err(Unsupported);
                    };
                    b.stack.truncate(mark);
                }
                OP_DUP => {
                    let Some(&top) = b.stack.last() else {
                        return Err(Unsupported);
                    };
                    b.stack.push(top);
                }
                OP_NONE => b.stack.push(none_id),
                OP_NEWTRUE => b.stack.push(true_id),
                OP_NEWFALSE => b.stack.push(false_id),
                OP_BININT => {
                    let value = u32le!() as i32;
                    let id = b.push(Node::Int(i64::from(value)));
                    b.stack.push(id);
                }
                OP_BININT1 => {
                    let value = u8!();
                    let id = b.push(Node::Int(i64::from(value)));
                    b.stack.push(id);
                }
                OP_BININT2 => {
                    need!(2);
                    let value =
                        u16::from_le_bytes(unsafe { *(data.as_ptr().add(pos) as *const [u8; 2]) });
                    pos += 2;
                    let id = b.push(Node::Int(i64::from(value)));
                    b.stack.push(id);
                }
                OP_LONG1 => {
                    let count = usize::from(u8!());
                    need!(count);
                    let bytes = &data[pos..pos + count];
                    pos += count;
                    let take = bytes.len().min(8);
                    if take == 0 {
                        return Err(Unsupported);
                    }
                    let mut bits = [0u8; 8];
                    bits[..take].copy_from_slice(&bytes[..take]);
                    let mut value = i64::from_le_bytes(bits);
                    if take < 8 && (bytes[take - 1] & 0x80) != 0 {
                        value -= 1i64 << (8 * take);
                    }
                    let id = b.push(Node::Int(value));
                    b.stack.push(id);
                }
                OP_BINFLOAT => {
                    need!(8);
                    let value = f64::from_be_bytes([
                        data[pos],
                        data[pos + 1],
                        data[pos + 2],
                        data[pos + 3],
                        data[pos + 4],
                        data[pos + 5],
                        data[pos + 6],
                        data[pos + 7],
                    ]);
                    pos += 8;
                    let id = b.push(Node::Float(value));
                    b.stack.push(id);
                }
                OP_BINUNICODE => {
                    let count = u32le!() as usize;
                    need!(count);
                    let bytes = &data[pos..pos + count];
                    pos += count;
                    let id = new_utf8!(bytes);
                    b.stack.push(id);
                }
                OP_SHORT_BINUNICODE => {
                    let count = usize::from(u8!());
                    need!(count);
                    let bytes = &data[pos..pos + count];
                    pos += count;
                    let id = new_utf8!(bytes);
                    b.stack.push(id);
                }
                OP_BINSTRING | OP_SHORT_BINSTRING => {
                    let count = if op == OP_BINSTRING {
                        u32le!() as usize
                    } else {
                        usize::from(u8!())
                    };
                    need!(count);
                    let off = b.bytes_pool.len();
                    if off + count > u32::MAX as usize {
                        return Err(Unsupported);
                    }
                    b.bytes_pool.extend_from_slice(&data[pos..pos + count]);
                    pos += count;
                    let id = b.push(Node::Bytes {
                        off: off as u32,
                        len: count as u32,
                    });
                    b.stack.push(id);
                }
                OP_EMPTY_LIST => {
                    let id = b.push(Node::List { start: 0, len: 0 });
                    b.stack.push(id);
                }
                OP_LIST => {
                    let Some(mark) = b.marks.pop() else {
                        return Err(Unsupported);
                    };
                    let start = b.id_pool.len() as u32;
                    let count = b.stack.len() - mark;
                    b.id_pool.extend_from_slice(&b.stack[mark..]);
                    b.stack.truncate(mark);
                    let id = b.push(Node::List {
                        start,
                        len: count as u32,
                    });
                    b.stack.push(id);
                }
                OP_APPEND => {
                    let Some(item) = b.stack.pop() else {
                        return Err(Unsupported);
                    };
                    let Some(&target) = b.stack.last() else {
                        return Err(Unsupported);
                    };
                    let (old_start, old_len) = match &b.nodes[target as usize] {
                        Node::List { start, len } => (*start, *len),
                        _ => return Err(Unsupported),
                    };
                    // A pool tail extends in place instead of copying the
                    // whole list on every APPEND.
                    let new_start = tail_or_relocate(&mut b.id_pool, old_start, old_len);
                    b.id_pool.push(item);
                    b.nodes[target as usize] = Node::List {
                        start: new_start,
                        len: old_len + 1,
                    };
                }
                OP_APPENDS => {
                    let Some(mark) = b.marks.pop() else {
                        return Err(Unsupported);
                    };
                    if mark == 0 {
                        return Err(Unsupported);
                    }
                    let target = b.stack[mark - 1];
                    let (old_start, old_len) = match &b.nodes[target as usize] {
                        Node::List { start, len } => (*start, *len),
                        _ => return Err(Unsupported),
                    };
                    let added = (b.stack.len() - mark) as u32;
                    let new_start = tail_or_relocate(&mut b.id_pool, old_start, old_len);
                    b.id_pool.extend_from_slice(&b.stack[mark..]);
                    b.stack.truncate(mark);
                    b.nodes[target as usize] = Node::List {
                        start: new_start,
                        len: old_len + added,
                    };
                }
                OP_EMPTY_TUPLE => b.stack.push(empty_tuple_id),
                OP_TUPLE => {
                    let Some(mark) = b.marks.pop() else {
                        return Err(Unsupported);
                    };
                    let start = b.id_pool.len() as u32;
                    let count = b.stack.len() - mark;
                    b.id_pool.extend_from_slice(&b.stack[mark..]);
                    b.stack.truncate(mark);
                    let id = b.push(Node::Tuple {
                        start,
                        len: count as u32,
                    });
                    b.stack.push(id);
                }
                OP_TUPLE1 | OP_TUPLE2 | OP_TUPLE3 => {
                    let count = match op {
                        OP_TUPLE1 => 1,
                        OP_TUPLE2 => 2,
                        _ => 3,
                    };
                    if b.stack.len() < count {
                        return Err(Unsupported);
                    }
                    let start = b.id_pool.len() as u32;
                    b.id_pool
                        .extend_from_slice(&b.stack[b.stack.len() - count..]);
                    b.stack.truncate(b.stack.len() - count);
                    let id = b.push(Node::Tuple {
                        start,
                        len: count as u32,
                    });
                    b.stack.push(id);
                }
                OP_EMPTY_DICT => {
                    let id = b.push(Node::Dict { start: 0, len: 0 });
                    b.stack.push(id);
                }
                OP_DICT => {
                    let Some(mark) = b.marks.pop() else {
                        return Err(Unsupported);
                    };
                    if !(b.stack.len() - mark).is_multiple_of(2) {
                        return Err(Unsupported);
                    }
                    let start = b.dict_pool.len() as u32;
                    for chunk in b.stack[mark..].chunks_exact(2) {
                        b.dict_pool.push((chunk[0], chunk[1]));
                    }
                    let count = ((b.stack.len() - mark) / 2) as u32;
                    b.stack.truncate(mark);
                    let id = b.push(Node::Dict { start, len: count });
                    b.stack.push(id);
                }
                OP_SETITEM => {
                    let Some(value) = b.stack.pop() else {
                        return Err(Unsupported);
                    };
                    let Some(key) = b.stack.pop() else {
                        return Err(Unsupported);
                    };
                    let Some(&target) = b.stack.last() else {
                        return Err(Unsupported);
                    };
                    let (old_start, old_len) = match &b.nodes[target as usize] {
                        Node::Dict { start, len } => (*start, *len),
                        _ => return Err(Unsupported),
                    };
                    let mut replaced = false;
                    for index in 0..old_len as usize {
                        if b.keys_equal(b.dict_pool[old_start as usize + index].0, key) {
                            b.dict_pool[old_start as usize + index].1 = value;
                            replaced = true;
                            break;
                        }
                    }
                    if !replaced {
                        let new_start = tail_or_relocate(&mut b.dict_pool, old_start, old_len);
                        b.dict_pool.push((key, value));
                        b.nodes[target as usize] = Node::Dict {
                            start: new_start,
                            len: old_len + 1,
                        };
                    }
                }
                OP_SETITEMS => {
                    let Some(mark) = b.marks.pop() else {
                        return Err(Unsupported);
                    };
                    if mark == 0 || !(b.stack.len() - mark).is_multiple_of(2) {
                        return Err(Unsupported);
                    }
                    let target = b.stack[mark - 1];
                    let (old_start, old_len) = match &b.nodes[target as usize] {
                        Node::Dict { start, len } => (*start, *len),
                        _ => return Err(Unsupported),
                    };
                    let added = ((b.stack.len() - mark) / 2) as u32;
                    let new_start = tail_or_relocate(&mut b.dict_pool, old_start, old_len);
                    b.dict_pool.extend(
                        b.stack[mark..]
                            .chunks_exact(2)
                            .map(|chunk| (chunk[0], chunk[1])),
                    );
                    b.stack.truncate(mark);
                    b.nodes[target as usize] = Node::Dict {
                        start: new_start,
                        len: old_len + added,
                    };
                }
                OP_EMPTY_SET => {
                    let id = b.push(Node::Set { start: 0, len: 0 });
                    b.stack.push(id);
                }
                OP_ADDITEMS => {
                    let Some(mark) = b.marks.pop() else {
                        return Err(Unsupported);
                    };
                    if mark == 0 {
                        return Err(Unsupported);
                    }
                    let target = b.stack[mark - 1];
                    let (old_start, old_len) = match &b.nodes[target as usize] {
                        Node::Set { start, len } => (*start, *len),
                        _ => return Err(Unsupported),
                    };
                    let added = (b.stack.len() - mark) as u32;
                    let new_start = tail_or_relocate(&mut b.id_pool, old_start, old_len);
                    b.id_pool.extend_from_slice(&b.stack[mark..]);
                    b.stack.truncate(mark);
                    b.nodes[target as usize] = Node::Set {
                        start: new_start,
                        len: old_len + added,
                    };
                }
                OP_FROZENSET => {
                    let Some(mark) = b.marks.pop() else {
                        return Err(Unsupported);
                    };
                    let start = b.id_pool.len() as u32;
                    let count = b.stack.len() - mark;
                    b.id_pool.extend_from_slice(&b.stack[mark..]);
                    b.stack.truncate(mark);
                    let id = b.push(Node::Set {
                        start,
                        len: count as u32,
                    });
                    b.stack.push(id);
                }
                OP_BINPUT => {
                    let index = u64::from(u8!());
                    memo_put!(index);
                }
                OP_LONG_BINPUT => {
                    let index = u64::from(u32le!());
                    memo_put!(index);
                }
                OP_MEMOIZE => {
                    let index = b.memo.len() as u64;
                    memo_put!(index);
                }
                OP_BINGET => {
                    let index = u64::from(u8!());
                    memo_get!(index);
                }
                OP_LONG_BINGET => {
                    let index = u64::from(u32le!());
                    memo_get!(index);
                }
                OP_GLOBAL => {
                    let mut read_line = || -> Result<SmolStr, Unsupported> {
                        let start = pos;
                        while pos < len && data[pos] != b'\n' {
                            pos += 1;
                        }
                        if pos >= len {
                            return Err(Unsupported);
                        }
                        let bytes = &data[start..pos];
                        pos += 1;
                        Ok(SmolStr::new(String::from_utf8_lossy(bytes).as_ref()))
                    };
                    let module = read_line()?;
                    let name = read_line()?;
                    let id = b.push_instance(module, name, None);
                    b.stack.push(id);
                }
                OP_REDUCE => {
                    let Some(args) = b.stack.pop() else {
                        return Err(Unsupported);
                    };
                    let Some(func) = b.stack.pop() else {
                        return Err(Unsupported);
                    };
                    let id = apply_reduce(b, func, args)?;
                    b.stack.push(id);
                }
                OP_BUILD => {
                    let Some(state) = b.stack.pop() else {
                        return Err(Unsupported);
                    };
                    let Some(target) = b.stack.pop() else {
                        return Err(Unsupported);
                    };
                    let id = apply_build(b, target, state)?;
                    b.stack.push(id);
                }
                OP_NEWOBJ => {
                    let Some(args) = b.stack.pop() else {
                        return Err(Unsupported);
                    };
                    let Some(class) = b.stack.pop() else {
                        return Err(Unsupported);
                    };
                    if !matches!(&b.nodes[args as usize], Node::Tuple { len: 0, .. }) {
                        return Err(Unsupported);
                    }
                    let (module, name) = instance_name(b, class)?;
                    let id = b.push_instance(module, name, None);
                    b.stack.push(id);
                }
                _ => return Err(Unsupported),
            }
        }
    }
}

#[inline]
fn instance_name(b: &Buffers, id: u32) -> Result<(SmolStr, SmolStr), Unsupported> {
    match &b.nodes[id as usize] {
        Node::Instance(index) => {
            let instance = &b.instances[*index as usize];
            Ok((instance.module.clone(), instance.name.clone()))
        }
        _ => Err(Unsupported),
    }
}

fn sequence_ids(b: &Buffers, id: u32) -> Option<&[u32]> {
    let (start, len) = match &b.nodes[id as usize] {
        Node::Tuple { start, len } | Node::List { start, len } => (*start as usize, *len as usize),
        _ => return None,
    };
    Some(&b.id_pool[start..start + len])
}

/// Port of `apply_reduce` for the arena; only rare GLOBAL/REDUCE shards hit it.
fn apply_reduce(b: &mut Buffers, func: u32, args: u32) -> Result<u32, Unsupported> {
    let (module, name) = instance_name(b, func)?;
    if (module == "__builtin__" || module == "builtins") && (name == "set" || name == "frozenset") {
        let items = sequence_ids(b, args).ok_or(Unsupported)?;
        if items.len() != 1 {
            return Err(Unsupported);
        }
        let first = items[0];
        let collected: Vec<u32> = match &b.nodes[first as usize] {
            Node::List { start, len } | Node::Tuple { start, len } | Node::Set { start, len } => {
                let s = *start as usize;
                b.id_pool[s..s + *len as usize].to_vec()
            }
            Node::Dict { .. } => Vec::new(),
            _ => return Err(Unsupported),
        };
        let start = b.id_pool.len() as u32;
        let count = collected.len() as u32;
        b.id_pool.extend_from_slice(&collected);
        return Ok(b.push(Node::Set { start, len: count }));
    }
    if module == "_codecs" && (name == "encode" || name == "decode") {
        let items = sequence_ids(b, args).ok_or(Unsupported)?;
        let Some(&first) = items.first() else {
            return Err(Unsupported);
        };
        let text = b.str_of(first).ok_or(Unsupported)?.to_string();
        let encoding = match items.get(1) {
            Some(&id) => b.str_of(id).unwrap_or("utf-8"),
            None => "utf-8",
        };
        let bytes = if matches!(encoding, "latin-1" | "latin_1" | "latin1" | "iso-8859-1") {
            utf8_to_latin1(&text)
        } else {
            text.as_bytes().to_vec()
        };
        let off = b.bytes_pool.len();
        if off + bytes.len() > u32::MAX as usize {
            return Err(Unsupported);
        }
        b.bytes_pool.extend_from_slice(&bytes);
        return Ok(b.push(Node::Bytes {
            off: off as u32,
            len: bytes.len() as u32,
        }));
    }
    if module == "bson.objectid" && name == "ObjectId" {
        let items = sequence_ids(b, args).ok_or(Unsupported)?;
        let Some(&first) = items.first() else {
            return Err(Unsupported);
        };
        let id = object_id_node(b, first)?.ok_or(Unsupported)?;
        return Ok(b.push(Node::ObjectId(id)));
    }
    if (module == "copyreg" || module == "copy_reg") && name == "_reconstructor" {
        let items = sequence_ids(b, args).ok_or(Unsupported)?;
        let (mut module, mut name, mut state) =
            (SmolStr::new_static(""), SmolStr::new_static(""), None);
        if let Some(&first) = items.first()
            && let Node::Instance(index) = &b.nodes[first as usize]
        {
            let inner = &b.instances[*index as usize];
            module = inner.module.clone();
            name = inner.name.clone();
            state = inner.state;
        }
        if items.len() > 2 {
            state = Some(items[2]);
        }
        return Ok(b.push_instance(module, name, state));
    }
    // Unknown callable: keep the instance with the arguments as state.
    Ok(b.push_instance(module, name, Some(args)))
}

/// Port of `apply_build` for the arena. Always returns a fresh instance node so
/// memo aliases keep the un-built copy, matching the COW behavior of the Rc
/// based value model.
fn apply_build(b: &mut Buffers, target: u32, state: u32) -> Result<u32, Unsupported> {
    let (module, name) = instance_name(b, target)?;
    if module == "bson.objectid"
        && name == "ObjectId"
        && let Some(id) = object_id_node(b, state)?
    {
        return Ok(b.push(Node::ObjectId(id)));
    }
    Ok(b.push_instance(module, name, Some(state)))
}

/// Reads a 12-byte ObjectId from a `Bytes` node or a 24-char hex `Str` node.
/// `Ok(None)` means the node is neither of those payload types; malformed
/// payloads of the right type are `Err(Unsupported)`.
fn object_id_node(b: &Buffers, node: u32) -> Result<Option<[u8; 12]>, Unsupported> {
    match &b.nodes[node as usize] {
        Node::Bytes { off, len } => {
            if *len != 12 {
                return Err(Unsupported);
            }
            let start = *off as usize;
            let mut id = [0u8; 12];
            id.copy_from_slice(&b.bytes_pool[start..start + 12]);
            Ok(Some(id))
        }
        Node::Str { .. } => {
            let hex = b.str_of(node).ok_or(Unsupported)?;
            Ok(Some(decode_object_id_hex(hex).ok_or(Unsupported)?))
        }
        _ => Ok(None),
    }
}

/// Bounded raw-value formatting and integer collection used by the player
/// behavior extractor. Output is a compact Python-like raw dump; it is not
/// meant to be pretty, only to expose the pickled event fields directly.
impl Arena {
    /// Formats an event dict without the envelope bookkeeping fields `et` and
    /// `retry_times`, whose interned ids are supplied by the caller so no
    /// string hashing or byte compare is needed per formatted event.
    pub fn format_event_bounded_ids(
        &self,
        event_id: u32,
        limit: usize,
        skip_et: u32,
        skip_retry: u32,
    ) -> String {
        let Some(items) = self.buffers.as_dict(event_id) else {
            return String::new();
        };
        let mut out = String::with_capacity(limit + 8);
        out.push('{');
        let mut first = true;
        for &(key_id, value_id) in items {
            if key_id == skip_et || key_id == skip_retry {
                continue;
            }
            let Some(key) = self.buffers.str_of(key_id) else {
                continue;
            };
            if !first {
                out.push_str(", ");
            }
            first = false;
            push_bounded(&mut out, key, limit);
            out.push_str(": ");
            self.fmt_node(value_id, 0, limit, &mut out);
            if out.len() >= limit {
                break;
            }
        }
        if out.len() < limit {
            out.push('}');
        }
        truncate_bounded(&mut out, limit);
        out
    }

    /// Formats the ``count` pooled element ids starting at `start`, comma separated.
    fn fmt_id_sequence(
        &self,
        start: usize,
        count: usize,
        depth: usize,
        limit: usize,
        out: &mut String,
    ) {
        let pool = &self.buffers.id_pool;
        for index in 0..count {
            if index > 0 {
                out.push_str(", ");
            }
            let child = unsafe { *pool.get_unchecked(start + index) };
            self.fmt_node(child, depth + 1, limit, out);
            if out.len() >= limit {
                break;
            }
        }
    }

    fn fmt_node(&self, id: u32, depth: usize, limit: usize, out: &mut String) {
        if out.len() >= limit {
            return;
        }
        if depth > 4 {
            push_bounded(out, "…", limit);
            return;
        }
        let b = &self.buffers;
        match b.node_of(id) {
            Node::None => push_bounded(out, "None", limit),
            Node::Bool(true) => push_bounded(out, "True", limit),
            Node::Bool(false) => push_bounded(out, "False", limit),
            Node::Int(value) => push_i64(out, *value),
            Node::Float(value) => {
                // Integral floats are common in event payloads (cooldowns,
                // durations, timers) and Display prints them without a
                // fractional part, so skip the formatting machinery for them.
                if value.fract() == 0.0 && value.abs() < 9.0e18 {
                    if *value == 0.0 && value.is_sign_negative() {
                        push_bounded(out, "-0", limit);
                    } else {
                        push_i64(out, *value as i64);
                    }
                } else {
                    push_f64_display(out, *value);
                }
            }
            Node::ObjectId(id) => {
                out.push_str("ObjectId('");
                push_bounded(out, &crate::value::hex_id(id), limit);
                out.push_str("')");
            }
            Node::Str { off, len, .. } => {
                out.push('\'');
                let start = *off as usize;
                let text = unsafe {
                    std::str::from_utf8_unchecked(
                        b.str_pool.get_unchecked(start..start + *len as usize),
                    )
                };
                push_bounded(out, text, limit);
                out.push('\'');
            }
            Node::Bytes { off, len } => {
                let start = *off as usize;
                let len = *len as usize;
                let bytes = unsafe { b.bytes_pool.get_unchecked(start..start + len) };
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.push_str("b[");
                push_i64(out, len as i64);
                out.push_str("]=");
                for byte in bytes.iter().take(24) {
                    out.push(HEX[(byte >> 4) as usize] as char);
                    out.push(HEX[(byte & 0x0f) as usize] as char);
                }
            }
            Node::List { start, len } => {
                out.push('[');
                self.fmt_id_sequence(*start as usize, *len as usize, depth, limit, out);
                out.push(']');
            }
            Node::Tuple { start, len } => {
                let count = *len as usize;
                out.push('(');
                self.fmt_id_sequence(*start as usize, count, depth, limit, out);
                if count == 1 {
                    out.push(',');
                }
                out.push(')');
            }
            Node::Set { start, len } => {
                out.push('{');
                self.fmt_id_sequence(*start as usize, *len as usize, depth, limit, out);
                out.push('}');
            }
            Node::Dict { start, len } => {
                let start = *start as usize;
                let count = *len as usize;
                out.push('{');
                for index in 0..count {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    let (key, value) = unsafe { *b.dict_pool.get_unchecked(start + index) };
                    self.fmt_node(key, depth + 1, limit, out);
                    out.push_str(": ");
                    self.fmt_node(value, depth + 1, limit, out);
                    if out.len() >= limit {
                        break;
                    }
                }
                out.push('}');
            }
            Node::Instance(index) => {
                let instance = unsafe { b.instances.get_unchecked(*index as usize) };
                out.push('<');
                push_bounded(out, &instance.module, limit);
                out.push('.');
                push_bounded(out, &instance.name, limit);
                out.push('>');
            }
        }
    }

    /// Collects every integer in a value subtree (used to find player uid
    /// references inside RPC arguments; filtered against known players later).
    pub fn collect_ints_bounded<S: IntSink>(&self, id: u32, depth: usize, out: &mut S) {
        if depth > 5 || out.int_len() > 64 {
            return;
        }
        let b = &self.buffers;
        match b.node_of(id) {
            Node::Int(value) => out.push_int(*value),
            Node::List { start, len } | Node::Tuple { start, len } | Node::Set { start, len } => {
                let start = *start as usize;
                for index in 0..*len as usize {
                    let child = unsafe { *b.id_pool.get_unchecked(start + index) };
                    self.collect_ints_bounded(child, depth + 1, out);
                }
            }
            Node::Dict { start, len } => {
                let start = *start as usize;
                for index in 0..*len as usize {
                    let (key, value) = unsafe { *b.dict_pool.get_unchecked(start + index) };
                    self.collect_ints_bounded(key, depth + 1, out);
                    self.collect_ints_bounded(value, depth + 1, out);
                }
            }
            _ => {}
        }
    }
}

/// Appends a float exactly like `{}` (`std::fmt::Display`), using the faster
/// Schubfach formatter (zmij) for the magnitude range game payloads use.
///
/// Two differences between zmij and std are reconciled here:
/// * zmij prints `1e-7` style exponent forms outside its fixed range while
///   std always prints fixed notation; the exponent form is expanded.
/// * On exact decimal ties std rounds the last digit away from zero while
///   zmij rounds half-to-even (very common for f32-origin coordinates such
///   as `1022.90631103515625`, where std prints `...63` and zmij `...62`).
///   The tie is detected with exact integer arithmetic on the binary value
///   and the even last digit is bumped by one.
///
/// Values outside the checked range (|v| >= 2^20, which includes epoch
/// timestamps, or with a decimal scale beyond the 5^24 table) keep std.
#[inline]
fn push_f64_display(out: &mut String, value: f64) {
    // Every noninteger f64 is below 2^52; larger magnitudes are handled by
    // the integer fast path in `fmt_node`. Tiny values whose decimal scale
    // exceeds the 5^24 table fall back to std below.
    const FAST_LIMIT: f64 = 4_503_599_627_370_496.0; // 2^52
    const POW5: [u128; 25] = {
        let mut table = [1u128; 25];
        let mut index = 1;
        while index < 25 {
            table[index] = table[index - 1] * 5;
            index += 1;
        }
        table
    };
    // The integer fast path in `fmt_node` runs before this, so only
    // fractional values (and huge integers) reach here.
    if !(value.abs() < FAST_LIMIT) {
        let _ = write!(out, "{value}");
        return;
    }
    let mut buffer = zmij::Buffer::new();
    let text = buffer.format_finite(value);
    let (mantissa, exponent) = match text.split_once('e') {
        Some((mantissa, exp_text)) => (mantissa, exp_text.parse::<i32>().ok()),
        None => (text, None),
    };
    let (mantissa, negative) = match mantissa.strip_prefix('-') {
        Some(rest) => (rest, true),
        None => (mantissa, false),
    };
    let mut digits = [0u8; 24];
    let mut count = 0usize;
    let mut point_in_mantissa = 0usize;
    let mut has_point = false;
    for byte in mantissa.bytes() {
        if byte == b'.' {
            point_in_mantissa = count;
            has_point = true;
        } else {
            digits[count] = byte;
            count += 1;
        }
    }
    // Decimal exponent of the last digit: value = D * 10^q.
    let q = match exponent {
        Some(exp) => exp - (count as i32 - 1),
        None if has_point => point_in_mantissa as i32 - count as i32,
        None => 0,
    };
    let p = -q;
    if p <= 0 || p > 24 || count == 0 {
        let _ = write!(out, "{value}");
        return;
    }
    let p = p as usize;
    // Exact tie check: value == (D + 0.5) * 10^-p.
    let mut d_value = 0u64;
    for &byte in &digits[..count] {
        d_value = d_value * 10 + u64::from(byte - b'0');
    }
    let bits = value.to_bits();
    let exp_bits = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    let (mantissa_bits, binary_exp) = if exp_bits == 0 {
        (frac, -1074i32)
    } else {
        (frac | (1u64 << 52), exp_bits - 1023 - 52)
    };
    let shift = -(binary_exp + p as i32 + 1);
    if shift >= 0 && shift < 128 {
        let lhs = u128::from(mantissa_bits) * POW5[p];
        let rhs = (u128::from(d_value) * 2 + 1) << shift;
        if lhs == rhs && (d_value & 1) == 0 {
            // D is even, so adding one only flips the last digit (no carry).
            digits[count - 1] += 1;
        }
    }
    if negative {
        out.push('-');
    }
    let digits = unsafe { std::str::from_utf8_unchecked(&digits[..count]) };
    // Fixed notation with the decimal point `q + count` digits in.
    let point = q + count as i32;
    if point <= 0 {
        out.push_str("0.");
        for _ in 0..(-point) {
            out.push('0');
        }
        out.push_str(digits);
    } else if point as usize >= count {
        out.push_str(digits);
        for _ in 0..(point as usize - count) {
            out.push('0');
        }
    } else {
        let split = point as usize;
        out.push_str(&digits[..split]);
        out.push('.');
        out.push_str(&digits[split..]);
    }
}

/// Decimal digit pairs for two-digits-at-a-time integer formatting.
const DIGIT_PAIRS: &[u8; 200] = b"0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

/// Appends a decimal integer without going through `core::fmt`.
#[inline]
fn push_i64(out: &mut String, value: i64) {
    let negative = value < 0;
    let mut magnitude = value.unsigned_abs();
    let mut digits = [0u8; 20];
    let mut index = digits.len();
    while magnitude >= 100 {
        let pair = (magnitude % 100) as usize * 2;
        magnitude /= 100;
        index -= 2;
        digits[index] = DIGIT_PAIRS[pair];
        digits[index + 1] = DIGIT_PAIRS[pair + 1];
    }
    if magnitude >= 10 {
        let pair = magnitude as usize * 2;
        index -= 2;
        digits[index] = DIGIT_PAIRS[pair];
        digits[index + 1] = DIGIT_PAIRS[pair + 1];
    } else {
        index -= 1;
        digits[index] = b'0' + magnitude as u8;
    }
    if negative {
        out.push('-');
    }
    // SAFETY: ASCII digits only.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&digits[index..]) });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_float_formatter_matches_std_display() {
        let mut out = String::new();
        let check = |value: f64, out: &mut String| {
            // `fmt_node` handles integral floats before calling the helper.
            if value.fract() == 0.0 && value.abs() < 9.0e18 {
                return;
            }
            out.clear();
            push_f64_display(out, value);
            let expected = format!("{value}");
            assert_eq!(
                out.as_str(),
                expected,
                "value bits {:016x}",
                value.to_bits()
            );
        };
        for value in [
            0.1f64,
            0.2,
            0.3,
            1.0 / 3.0,
            1e-7,
            1e-5,
            1e20,
            1e-300,
            5e-324,
            f64::MIN_POSITIVE,
            123456789.123,
            0.30000000000000004,
            123.456,
            45.0,
            0.5,
            1.0000000000000002,
            1022.90631103515625,
            1021.62115478515625,
            0.230289459228515625,
            -941.00909423828125,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -0.0,
        ] {
            check(value, &mut out);
        }
        // f32-origin coordinates are where tie-breaking differs between
        // shortest-representation algorithms; cover many of them plus
        // random game-scale f64 values.
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..200_000 {
            let value = f32::from_bits(next() as u32) as f64;
            if value.is_finite() {
                check(value, &mut out);
            }
        }
        for _ in 0..200_000 {
            let exponent = next() % 20;
            let fraction = next() & ((1 << 52) - 1);
            let bits = ((1023 + exponent) << 52) | fraction;
            check(f64::from_bits(bits), &mut out);
        }
        for _ in 0..200_000 {
            // Full magnitude range: covers epoch timestamps and big values.
            let bits = next();
            let value = f64::from_bits(bits);
            if value.is_finite() {
                check(value, &mut out);
            }
        }
    }
}
