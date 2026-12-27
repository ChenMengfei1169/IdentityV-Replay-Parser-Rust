//! Battle snapshot (`battle_frames_snapshot_N.txt`) reader.
//!
//! The files are Python pickle protocol 2 shards of a battle event log. Shard
//! `_0` normally carries a complete world state; later shards usually carry
//! increments only, and any shard may carry another complete state to resync
//! after a reload. This module turns that stream into a small, UI friendly
//! model: per player position samples over battle time, plus shard diagnostics.
//!
//! Only what the analysis window needs is modeled. Everything else in the
//! pickle (scene objects, items, combat core) is deliberately skipped, so a
//! large shard decodes without materializing the whole world graph.
//!
//! Performance notes:
//! * shards are independent, so files are read and decoded in parallel with
//!   rayon and merged in shard order afterward (player creation order, heading
//!   attachment and same-stamp overwrite all keep their sequential meaning);
//! * the common protocol 2 stream is read by [`fast_pickle`], an arena
//!   based scanner whose values are 4-byte ids instead of nested `Rc<Value>`;
//! * anything the scanner does not understand falls back to the generic
//!   `pickle::unpickle` path for that shard, preserving diagnostics.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use rayon::prelude::*;
use smol_str::SmolStr;

use crate::fast_pickle::{self, Arena, Node};
use crate::pickle;
use crate::text::{push_bounded, truncate_bounded};
use crate::value::Value;

/// Locks `mutex`, recovering the guard if a previous holder panicked.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Waits on `condvar`, recovering the guard if the lock was poisoned.
fn wait<'a, T>(
    condvar: &Condvar,
    guard: std::sync::MutexGuard<'a, T>,
) -> std::sync::MutexGuard<'a, T> {
    condvar
        .wait(guard)
        .unwrap_or_else(|poison| poison.into_inner())
}

/// Prefix of the shard file names.
const SHARD_PREFIX: &str = "battle_frames_snapshot_";
/// Suffix of the shard file names.
const SHARD_SUFFIX: &str = ".txt";
/// Event carrying the generic RPC envelope.
const ET_RPC: i64 = 10999;
/// Event carrying position/heading updates for one unit.
const ET_ANGLE: i64 = 304;
/// RPC function that reports a unit's movement position.
const FUNC_MOVE: &str = "handle_joystick_move_self_event";
/// RPC function that broadcasts movement for AI-controlled units (e.g. bot
/// hunters), which never send `FUNC_MOVE` for themselves.
const FUNC_MOVE_ALL: &str = "handle_joystick_move_all_event";
/// Selected action-like battle event types kept for the raw behavior panel.
const ET_ITEM: i64 = 44;
const ET_SKILL: i64 = 54;
const ET_BUFF: i64 = 60;
const ET_SCORE: i64 = 73;
const ET_FEAR: i64 = 79;
const ET_POS_SET: i64 = 89;
const ET_CHASE: i64 = 47;
const ET_LOCK_GEN: i64 = 311;
const ET_SKILL_ENERGY: i64 = 448;
const ET_PROGRESS: i64 = 1250;

/// One player position sample in world coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PositionSample {
    /// Seconds since the battle anchor time.
    pub t: f64,
    pub x: f64,
    pub z: f64,
    /// Heading in degrees, when the replay reported one.
    pub heading: Option<f32>,
}

/// A player tracked through the match.
#[derive(Clone, Debug)]
pub struct TrackedPlayer {
    /// Numeric unit id used by the event stream (e.g. `1000001`).
    pub uid: i64,
    pub unique_id: String,
    pub name: String,
    /// 1 = hunter, 2 = survivor.
    pub unit_type: i64,
    pub samples: Vec<PositionSample>,
}

impl TrackedPlayer {
    /// Sample at or before `t`, or the first sample when `t` predates the log.
    pub fn sample_at(&self, t: f64) -> Option<PositionSample> {
        if self.samples.is_empty() {
            return None;
        }
        let index = match self.samples.binary_search_by(|sample| {
            sample
                .t
                .partial_cmp(&t)
                .unwrap_or(std::cmp::Ordering::Equal)
        }) {
            Ok(found) => found,
            Err(0) => 0,
            Err(insert) => insert - 1,
        };
        Some(self.samples[index])
    }
}

/// Diagnostics for one shard file.
#[derive(Clone, Debug)]
pub struct ShardInfo {
    pub index: i64,
    pub records: usize,
    pub events: usize,
    pub has_state: bool,
    /// Set when the shard could not be decoded (empty / all-zero / corrupt).
    pub problem: Option<String>,
}

/// One raw player-behavior event extracted from the battle event stream.
/// Fields are kept close to the pickle contents on purpose; the UI shows them
/// without translating ids or names.
#[derive(Clone, Debug)]
pub struct PlayerAction {
    /// Player uid this event belongs to; `0` means unassigned / global.
    pub uid: i64,
    /// Seconds since the log anchor (same time base as position samples).
    pub t: f64,
    /// Coarse behavior bucket, e.g. `et=44 道具` or `RPC`.
    pub kind: &'static str,
    /// Raw event title (`et=44`, `RPC handle_attack_event`, ...).
    pub title: SmolStr,
    /// Raw extracted fields rendered as a compact Python-like dump.
    pub detail: String,
}

/// World-space axis-aligned bounds accumulated from position samples.
#[derive(Clone, Copy)]
struct Bounds {
    min_x: f64,
    max_x: f64,
    min_z: f64,
    max_z: f64,
}

impl Bounds {
    /// Degenerate box containing a single point.
    fn point(x: f64, z: f64) -> Bounds {
        Bounds {
            min_x: x,
            max_x: x,
            min_z: z,
            max_z: z,
        }
    }

    fn include(&mut self, x: f64, z: f64) {
        self.min_x = self.min_x.min(x);
        self.max_x = self.max_x.max(x);
        self.min_z = self.min_z.min(z);
        self.max_z = self.max_z.max(z);
    }

    fn union(self, other: Bounds) -> Bounds {
        Bounds {
            min_x: self.min_x.min(other.min_x),
            max_x: self.max_x.max(other.max_x),
            min_z: self.min_z.min(other.min_z),
            max_z: self.max_z.max(other.max_z),
        }
    }

    fn into_tuple(self) -> (f64, f64, f64, f64) {
        (self.min_x, self.max_x, self.min_z, self.max_z)
    }
}

/// Everything the analysis window needs from one replay's snapshots.
#[derive(Clone, Debug, Default)]
pub struct BattleLog {
    pub shards: Vec<ShardInfo>,
    pub players: Vec<TrackedPlayer>,
    /// Raw behavior events extracted from the battle event stream.
    pub actions: Vec<PlayerAction>,
    /// Battle clock anchor: sample time 0 in Unix seconds.
    pub anchor: f64,
    /// Last observed battle time.
    pub duration: f64,
    /// World-space bounding box of every sample: `(min_x, max_x, min_z, max_z)`.
    pub bounds: Option<(f64, f64, f64, f64)>,
    /// Shard indices that are missing between the first and the last one.
    pub missing: Vec<i64>,
    /// Marker lines written by the game itself (from `total_info.txt`).
    pub markers: Vec<Marker>,
}

/// One game-written marker (cipher completion, gate open, ...).
#[derive(Clone, Debug)]
pub struct Marker {
    pub t: f64,
    pub kind: String,
}

impl BattleLog {
    pub fn is_empty(&self) -> bool {
        self.players.is_empty()
    }

    /// Clamps a requested time into the recorded range.
    pub fn clamp_time(&self, t: f64) -> f64 {
        t.clamp(0.0, self.duration.max(0.0))
    }

    /// Time of the earliest position sample across every track.
    pub fn first_time(&self) -> f64 {
        self.players
            .iter()
            .filter_map(|player| player.samples.first().map(|sample| sample.t))
            .fold(f64::INFINITY, f64::min)
            .min(self.duration)
            .max(0.0)
    }

    /// Formats a battle time as `m:ss`.
    pub fn format_time(t: f64) -> String {
        let mut out = String::with_capacity(8);
        Self::push_time(&mut out, t);
        out
    }

    /// Appends `m:ss` into an existing buffer without allocating.
    pub fn push_time(out: &mut String, t: f64) {
        let total = t.max(0.0).round() as i64;
        let mut digits = [0u8; 20];
        let mut minutes = total / 60;
        let mut index = digits.len();
        loop {
            index -= 1;
            digits[index] = b'0' + (minutes % 10) as u8;
            minutes /= 10;
            if minutes == 0 {
                break;
            }
        }
        // SAFETY: ASCII digits only.
        out.push_str(unsafe { std::str::from_utf8_unchecked(&digits[index..]) });
        out.push(':');
        let seconds = total % 60;
        out.push((b'0' + (seconds / 10) as u8) as char);
        out.push((b'0' + (seconds % 10) as u8) as char);
    }
}

/// Player-entity registration carried by a complete state.
struct EntityOp {
    uid: i64,
    unit_type: i64,
    name: String,
    unique_id: String,
}

/// One compact event emitted by shard extraction; replayed in order so the
/// sequential semantics (first-seen entity order, heading attached to the last
/// sample, same-stamp overwrite) stay identical to a serial reader.
///
/// Boxed entity payload keeps the enum at 40 bytes: movement samples are by far
/// the most numerous ops, so every byte moved per Move matters.
enum ShardOp {
    Entity(Box<EntityOp>),
    Move { uid: i64, t: f64, x: f64, z: f64 },
    Angle { uid: i64, heading: f32 },
}

/// Small inline integer list for the handful of uids an event mentions.
/// Avoids one heap allocation per extracted action (most have 0-2 uids).
#[derive(Clone, Debug, Default)]
pub(crate) enum SmallUids {
    #[default]
    None,
    One(i64),
    Two(i64, i64),
    Many(Vec<i64>),
}

impl SmallUids {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            SmallUids::None => 0,
            SmallUids::One(_) => 1,
            SmallUids::Two(..) => 2,
            SmallUids::Many(items) => items.len(),
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, SmallUids::None)
    }

    #[inline]
    pub(crate) fn push(&mut self, value: i64) {
        match self {
            SmallUids::None => *self = SmallUids::One(value),
            SmallUids::One(first) => *self = SmallUids::Two(*first, value),
            SmallUids::Two(first, second) => {
                *self = SmallUids::Many(vec![*first, *second, value]);
            }
            SmallUids::Many(items) => items.push(value),
        }
    }

    #[inline]
    pub(crate) fn first(&self) -> Option<&i64> {
        match self {
            SmallUids::None => None,
            SmallUids::One(first) => Some(first),
            SmallUids::Two(first, _) => Some(first),
            SmallUids::Many(items) => items.first(),
        }
    }

    #[inline]
    pub(crate) fn get(&self, index: usize) -> Option<i64> {
        match self {
            SmallUids::None => None,
            SmallUids::One(first) => (index == 0).then_some(*first),
            SmallUids::Two(first, second) => match index {
                0 => Some(*first),
                1 => Some(*second),
                _ => None,
            },
            SmallUids::Many(items) => items.get(index).copied(),
        }
    }

    /// Shrinks a heap variant back into an inline one once it has ≤2 items.
    fn compact(&mut self) {
        let replacement = match self {
            SmallUids::Many(items) => match items.len() {
                0 => Some(SmallUids::None),
                1 => Some(SmallUids::One(items[0])),
                2 => Some(SmallUids::Two(items[0], items[1])),
                _ => None,
            },
            _ => None,
        };
        if let Some(replacement) = replacement {
            *self = replacement;
        }
    }

    /// Keeps only values accepted by `keep`, preserving their inline order.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(i64) -> bool) {
        match self {
            SmallUids::None => {}
            SmallUids::One(first) => {
                if !keep(*first) {
                    *self = SmallUids::None;
                }
            }
            SmallUids::Two(first, second) => {
                let a = keep(*first);
                let b = keep(*second);
                *self = match (a, b) {
                    (true, true) => SmallUids::Two(*first, *second),
                    (true, false) => SmallUids::One(*first),
                    (false, true) => SmallUids::One(*second),
                    (false, false) => SmallUids::None,
                };
            }
            SmallUids::Many(items) => {
                items.retain(|&value| keep(value));
                self.compact();
            }
        }
    }

    /// Sorts ascending and removes duplicates in one pass.
    pub(crate) fn sort_dedup(&mut self) {
        match self {
            SmallUids::None | SmallUids::One(_) => {}
            SmallUids::Two(first, second) => {
                if first == second {
                    *self = SmallUids::One(*first);
                } else if second < first {
                    std::mem::swap(first, second);
                }
            }
            SmallUids::Many(items) => {
                items.sort_unstable();
                items.dedup();
                self.compact();
            }
        }
    }
}

impl fast_pickle::IntSink for SmallUids {
    #[inline]
    fn push_int(&mut self, value: i64) {
        self.push(value);
    }

    #[inline]
    fn int_len(&self) -> usize {
        self.len()
    }
}

/// Decoded content of one shard, produced in parallel.
struct ShardDecoded {
    info: ShardInfo,
    anchor: Option<f64>,
    duration: f64,
    ops: Vec<ShardOp>,
    actions: Vec<RawAction>,
}

/// Raw action collected per shard before player uids are known globally.
struct RawAction {
    t: f64,
    kind: &'static str,
    title: SmolStr,
    detail: String,
    uids: SmallUids,
    item_uid: Option<i64>,
}

/// Semantic field names used by the extractors. The arena scanner resolves
/// them to interned node ids once per shard so the hot loop compares `u32`s;
/// the generic Value fallback uses the string names directly.
#[derive(Clone, Copy)]
struct FieldKeys<K> {
    data: K,
    snap_shot: K,
    event_data: K,
    begin_battle_time: K,
    battle_event: K,
    entities: K,
    unit_type: K,
    uid: K,
    player_name: K,
    unique_id: K,
    opt: K,
    civ_uid: K,
    is_hide: K,
    fill_butcher_uid: K,
    item_uid: K,
    bar_speed: K,
    et: K,
    retry_times: K,
    func: K,
    args: K,
    kwargs: K,
    pos: K,
    self_uid: K,
    ang_tuple: K,
    item_base_info: K,
    owner_uid: K,
}

impl FieldKeys<u32> {
    fn resolve(arena: &Arena) -> FieldKeys<u32> {
        macro_rules! id {
            ($name:literal) => {
                arena.intern_id($name).unwrap_or(u32::MAX)
            };
        }
        FieldKeys {
            data: id!("data"),
            snap_shot: id!("snap_shot"),
            event_data: id!("event_data"),
            begin_battle_time: id!("begin_battle_time"),
            battle_event: id!("battle_event"),
            entities: id!("entities"),
            unit_type: id!("unit_type"),
            uid: id!("uid"),
            player_name: id!("player_name"),
            unique_id: id!("unique_id"),
            opt: id!("opt"),
            civ_uid: id!("civ_uid"),
            is_hide: id!("is_hide"),
            fill_butcher_uid: id!("fill_butcher_uid"),
            item_uid: id!("item_uid"),
            bar_speed: id!("bar_speed"),
            et: id!("et"),
            retry_times: id!("retry_times"),
            func: id!("func"),
            args: id!("args"),
            kwargs: id!("kwargs"),
            pos: id!("pos"),
            self_uid: id!("self_uid"),
            ang_tuple: id!("ang_tuple"),
            item_base_info: id!("item_base_info"),
            owner_uid: id!("owner_uid"),
        }
    }
}

/// Read-only view of one pickle value model (arena ids or generic `Value`s)
/// so the extraction policy is written once for both decoders.
trait DataSource<'a> {
    type Val: Copy;
    type Key: Copy;
    type Name: Copy;

    fn root(&'a self) -> Self::Val;
    fn keys(&'a self) -> FieldKeys<Self::Name>;
    fn as_dict(&'a self, value: Self::Val) -> Option<Self::Val>;
    fn field(&'a self, dict: Self::Val, key: Self::Name) -> Option<Self::Val>;
    fn list_items(&'a self, value: Self::Val) -> Option<impl Iterator<Item = Self::Val> + 'a>;
    fn tuple_items(&'a self, value: Self::Val) -> Option<impl Iterator<Item = Self::Val> + 'a>;
    fn sequence_items(&'a self, value: Self::Val) -> Option<impl Iterator<Item = Self::Val> + 'a>;
    fn dict_items(
        &'a self,
        value: Self::Val,
    ) -> Option<impl Iterator<Item = (Self::Key, Self::Val)> + 'a>;
    fn key_str(&'a self, key: Self::Key) -> Option<&'a str>;
    fn as_int(&'a self, value: Self::Val) -> Option<i64>;
    fn as_float(&'a self, value: Self::Val) -> Option<f64>;
    fn as_str(&'a self, value: Self::Val) -> Option<&'a str>;
    fn as_bool(&'a self, value: Self::Val) -> Option<bool>;
    fn py_str(&'a self, value: Self::Val) -> String;
    fn collect_ints(&'a self, value: Self::Val, out: &mut SmallUids);
    fn format_event(
        &'a self,
        event: Self::Val,
        limit: usize,
        keys: &FieldKeys<Self::Name>,
    ) -> String;

    fn int_field(&'a self, dict: Self::Val, key: Self::Name) -> Option<i64> {
        self.field(dict, key).and_then(|value| self.as_int(value))
    }

    fn float_field(&'a self, dict: Self::Val, key: Self::Name) -> Option<f64> {
        self.field(dict, key).and_then(|value| self.as_float(value))
    }

    fn str_field(&'a self, dict: Self::Val, key: Self::Name) -> Option<&'a str> {
        self.field(dict, key).and_then(|value| self.as_str(value))
    }

    fn bool_field(&'a self, dict: Self::Val, key: Self::Name) -> Option<bool> {
        self.field(dict, key).and_then(|value| self.as_bool(value))
    }

    fn dict_field(&'a self, dict: Self::Val, key: Self::Name) -> Option<Self::Val> {
        self.field(dict, key).and_then(|value| self.as_dict(value))
    }
}

impl<'a> DataSource<'a> for Arena {
    type Val = u32;
    type Key = u32;
    type Name = u32;

    fn root(&'a self) -> u32 {
        Arena::root(self)
    }

    fn keys(&'a self) -> FieldKeys<u32> {
        FieldKeys::resolve(self)
    }

    fn as_dict(&'a self, value: u32) -> Option<u32> {
        Arena::as_dict(self, value).map(|_| value)
    }

    fn field(&'a self, dict: u32, key: u32) -> Option<u32> {
        self.dict_find_id(dict, key)
    }

    fn list_items(&'a self, value: u32) -> Option<impl Iterator<Item = u32> + 'a> {
        self.as_list(value).map(|items| items.iter().copied())
    }

    fn tuple_items(&'a self, value: u32) -> Option<impl Iterator<Item = u32> + 'a> {
        self.as_tuple(value).map(|items| items.iter().copied())
    }

    fn sequence_items(&'a self, value: u32) -> Option<impl Iterator<Item = u32> + 'a> {
        self.as_sequence(value).map(|items| items.iter().copied())
    }

    fn dict_items(&'a self, value: u32) -> Option<impl Iterator<Item = (u32, u32)> + 'a> {
        self.as_dict(value).map(|entries| entries.iter().copied())
    }

    fn key_str(&'a self, key: u32) -> Option<&'a str> {
        Arena::as_str(self, key)
    }

    fn as_int(&'a self, value: u32) -> Option<i64> {
        Arena::as_int(self, value)
    }

    fn as_float(&'a self, value: u32) -> Option<f64> {
        Arena::as_float(self, value)
    }

    fn as_str(&'a self, value: u32) -> Option<&'a str> {
        Arena::as_str(self, value)
    }

    fn as_bool(&'a self, value: u32) -> Option<bool> {
        match self.node(value) {
            Node::Bool(flag) => Some(*flag),
            _ => None,
        }
    }

    fn py_str(&'a self, value: u32) -> String {
        match self.node(value) {
            Node::None => "None".to_string(),
            Node::Bool(true) => "True".to_string(),
            Node::Bool(false) => "False".to_string(),
            Node::Int(number) => number.to_string(),
            Node::Float(number) => crate::value::format_float(*number),
            Node::Str { .. } => Arena::as_str(self, value).unwrap_or_default().to_string(),
            Node::ObjectId(id) => crate::value::hex_id(id),
            _ => String::new(),
        }
    }

    fn collect_ints(&'a self, value: u32, out: &mut SmallUids) {
        self.collect_ints_bounded(value, 0, out);
    }

    fn format_event(&'a self, event: u32, limit: usize, keys: &FieldKeys<u32>) -> String {
        self.format_event_bounded_ids(event, limit, keys.et, keys.retry_times)
    }
}

impl<'a> DataSource<'a> for Value {
    type Val = &'a Value;
    type Key = &'a Value;
    type Name = &'a str;

    fn root(&'a self) -> &'a Value {
        self
    }

    fn keys(&'a self) -> FieldKeys<&'a str> {
        FieldKeys {
            data: "data",
            snap_shot: "snap_shot",
            event_data: "event_data",
            begin_battle_time: "begin_battle_time",
            battle_event: "battle_event",
            entities: "entities",
            unit_type: "unit_type",
            uid: "uid",
            player_name: "player_name",
            unique_id: "unique_id",
            opt: "opt",
            civ_uid: "civ_uid",
            is_hide: "is_hide",
            fill_butcher_uid: "fill_butcher_uid",
            item_uid: "item_uid",
            bar_speed: "bar_speed",
            et: "et",
            retry_times: "retry_times",
            func: "func",
            args: "args",
            kwargs: "kwargs",
            pos: "pos",
            self_uid: "self_uid",
            ang_tuple: "ang_tuple",
            item_base_info: "item_base_info",
            owner_uid: "owner_uid",
        }
    }

    fn as_dict(&'a self, value: &'a Value) -> Option<&'a Value> {
        Value::as_dict(value).map(|_| value)
    }

    fn field(&'a self, dict: &'a Value, key: &'a str) -> Option<&'a Value> {
        Value::as_dict(dict)?.find(key)
    }

    fn list_items(&'a self, value: &'a Value) -> Option<impl Iterator<Item = &'a Value> + 'a> {
        Value::as_list(value).map(|items| items.iter())
    }

    fn tuple_items(&'a self, value: &'a Value) -> Option<impl Iterator<Item = &'a Value> + 'a> {
        Value::as_tuple(value).map(|items| items.iter())
    }

    fn sequence_items(&'a self, value: &'a Value) -> Option<impl Iterator<Item = &'a Value> + 'a> {
        Value::as_sequence(value).map(|items| items.iter())
    }

    fn dict_items(
        &'a self,
        value: &'a Value,
    ) -> Option<impl Iterator<Item = (&'a Value, &'a Value)> + 'a> {
        Value::as_dict(value).map(|dict| dict.items.iter().map(|(key, value)| (key, value)))
    }

    fn key_str(&'a self, key: &'a Value) -> Option<&'a str> {
        Value::as_str(key)
    }

    fn as_int(&'a self, value: &'a Value) -> Option<i64> {
        Value::as_int(value)
    }

    fn as_float(&'a self, value: &'a Value) -> Option<f64> {
        Value::as_float(value)
    }

    fn as_str(&'a self, value: &'a Value) -> Option<&'a str> {
        Value::as_str(value)
    }

    fn as_bool(&'a self, value: &'a Value) -> Option<bool> {
        match value {
            Value::Bool(flag) => Some(*flag),
            _ => None,
        }
    }

    fn py_str(&'a self, value: &'a Value) -> String {
        crate::value::py_str(value)
    }

    fn collect_ints(&'a self, value: &'a Value, out: &mut SmallUids) {
        collect_value_ints(value, 0, out);
    }

    fn format_event(
        &'a self,
        event: &'a Value,
        limit: usize,
        _keys: &FieldKeys<&'a str>,
    ) -> String {
        match Value::as_dict(event) {
            Some(dict) => format_event_value_bounded(dict, limit),
            None => String::new(),
        }
    }
}

/// One decoded `et=1250` progress event, independent of the data model it
/// came from.
#[derive(Default)]
struct ProgressTick {
    opt: Option<i64>,
    civ: Option<i64>,
    is_hide: bool,
    fill_butcher: Option<i64>,
    item_uid: Option<i64>,
    bar_speed: f64,
}

/// Deduplicates the 10 Hz progress-bar ticks so they do not flood the UI.
#[derive(Default)]
struct ProgressTracker {
    last_signature: Option<(Option<i64>, bool, Option<i64>, Option<i64>, u64)>,
    last_civ_uid: Option<i64>,
}

impl ProgressTracker {
    /// Records one tick. Returns the uids it belongs to, or `None` when it
    /// repeats the previous state sample and should be dropped.
    fn accept(&mut self, tick: &ProgressTick) -> Option<SmallUids> {
        if tick.civ.is_some() {
            self.last_civ_uid = tick.civ;
        }
        if tick.opt == Some(3) {
            let signature = (
                tick.civ,
                tick.is_hide,
                tick.fill_butcher,
                tick.item_uid,
                tick.bar_speed.to_bits(),
            );
            if self.last_signature == Some(signature) {
                return None;
            }
            self.last_signature = Some(signature);
        } else {
            self.last_signature = None;
        }
        let mut uids = SmallUids::None;
        if let Some(uid) = tick.civ.or(self.last_civ_uid) {
            uids.push(uid);
        }
        Some(uids)
    }
}

/// Title shared by every `et=1250` progress action.
fn progress_title(opt: Option<i64>) -> SmolStr {
    match opt {
        Some(opt) => small_int_title("et=1250 opt=", i64::from(opt)),
        None => SmolStr::new_static("et=1250"),
    }
}

/// Appends the action for one non-duplicate progress tick.
fn push_progress_action(
    actions: &mut Vec<RawAction>,
    time: f64,
    opt: Option<i64>,
    detail: String,
    uids: SmallUids,
) {
    actions.push(RawAction {
        t: time,
        kind: "et=1250 进度",
        title: progress_title(opt),
        detail,
        uids,
        item_uid: None,
    });
}

/// Intermediate extraction result shared by the fast and generic decoders.
struct Extracted {
    anchor: Option<f64>,
    duration: f64,
    ops: Vec<ShardOp>,
    actions: Vec<RawAction>,
    has_state: bool,
    records: usize,
    events: usize,
}

impl Extracted {
    fn new() -> Extracted {
        Extracted {
            anchor: None,
            duration: 0.0,
            ops: Vec::new(),
            actions: Vec::new(),
            has_state: false,
            records: 0,
            events: 0,
        }
    }
}

/// Reads every shard of one replay folder into a [`BattleLog`].
pub fn read_battle_log(folder: &Path) -> Result<BattleLog, String> {
    // total_info.txt is tiny, but opening a file on a scanned volume costs
    // about as much as a shard read. Start it on its own thread so its
    // latency overlaps with shard discovery and decoding.
    let total_info_path = folder.join("total_info.txt");
    let total_info_reader = std::thread::Builder::new()
        .name("idv-total-info".to_string())
        .spawn(move || std::fs::read(total_info_path).ok())
        .ok();
    let shards = discover_shards(folder);
    if shards.is_empty() {
        return Err("该录像没有战斗快照分片".to_string());
    }
    // Each shard is an independent pickle stream. File reads and CPU decoding
    // are pipelined across dedicated reader threads and parser workers so disk
    // latency overlaps with parsing instead of stalling a parser thread; the
    // decoded shards are put back in shard order for the sequential merge.
    let decoded = decode_shards(&shards);

    let mut log = BattleLog::default();
    // Players are keyed by numeric uid; the first complete state usually owns
    // the names, later shards only repeat the uid.
    let mut players: Vec<TrackedPlayer> = Vec::with_capacity(8);
    let mut anchor: Option<f64> = None;
    let mut duration: f64 = 0.0;
    let total_actions: usize = decoded.iter().map(|shard| shard.actions.len()).sum();
    let mut raw_actions: Vec<RawAction> = Vec::with_capacity(total_actions);

    for shard in decoded {
        log.shards.push(shard.info);
        if anchor.is_none() {
            anchor = shard.anchor;
        }
        duration = duration.max(shard.duration);
        raw_actions.extend(shard.actions);
        for op in shard.ops {
            match op {
                ShardOp::Entity(entity) => {
                    let EntityOp {
                        uid,
                        unit_type,
                        name,
                        unique_id,
                    } = *entity;
                    match players.iter_mut().find(|player| player.uid == uid) {
                        Some(slot) => {
                            if slot.name.is_empty() && !name.is_empty() {
                                slot.name = name;
                            }
                            if slot.unique_id.is_empty() {
                                slot.unique_id = unique_id;
                            }
                        }
                        None => players.push(TrackedPlayer {
                            uid,
                            unique_id,
                            name,
                            unit_type,
                            samples: Vec::new(),
                        }),
                    }
                }
                ShardOp::Move { uid, t, x, z } => {
                    let Some(player) = players.iter_mut().find(|player| player.uid == uid) else {
                        continue;
                    };
                    // Movement bursts often repeat the same stamp; keep the last one.
                    if let Some(last) = player.samples.last_mut() {
                        if (last.t - t).abs() < f64::EPSILON {
                            last.x = x;
                            last.z = z;
                            continue;
                        }
                    }
                    player.samples.push(PositionSample {
                        t,
                        x,
                        z,
                        heading: None,
                    });
                }
                ShardOp::Angle { uid, heading } => {
                    let Some(player) = players.iter_mut().find(|player| player.uid == uid) else {
                        continue;
                    };
                    // Heading arrives between moves; attach it to the newest sample.
                    if let Some(last) = player.samples.last_mut() {
                        last.heading = Some(heading);
                    }
                }
            }
        }
    }

    let anchor = anchor.unwrap_or(0.0);
    // The recording starts only after the loading screen, while
    // `begin_battle_time` is the server's battle start. `first_happen_time`
    // records when the first event was written, so aligning on it makes `t = 0`
    // the first thing that actually happened in this file and keeps the game's
    // own markers on the same clock as the position samples.
    //
    // `total_info.txt` is unpickled once for both the anchor offset and the
    // marker list; its bytes were loaded in the background above.
    let total_info = match total_info_reader {
        Some(handle) => handle
            .join()
            .ok()
            .flatten()
            .and_then(|bytes| pickle::unpickle(&bytes).ok()),
        None => read_total_info(folder),
    };
    let first_happen = total_info
        .as_ref()
        .and_then(|root| root.as_dict())
        .and_then(|dict| dict.find("first_happen_time"))
        .and_then(Value::as_float)
        .filter(|t| *t > 0.0);
    let log_offset = first_happen.map(|t| t - anchor).unwrap_or(0.0);
    let origin = anchor + log_offset;

    // Rebase the absolute sample stamps onto that origin, sort each track
    // only when shard boundaries left it out of order, drop duplicate stamps
    // and compute the world bounding box in the same parallel pass.
    let player_bounds: Vec<Option<Bounds>> = players
        .par_iter_mut()
        .map(|player| {
            // Rebase, drop non-finite stamps and detect ordering in one pass.
            let samples = &mut player.samples;
            let mut kept = 0usize;
            let mut already_sorted = true;
            let mut previous = f64::NEG_INFINITY;
            for read in 0..samples.len() {
                let mut sample = samples[read];
                sample.t -= origin;
                if sample.t.is_finite() {
                    if sample.t < previous {
                        already_sorted = false;
                    }
                    previous = sample.t;
                    samples[kept] = sample;
                    kept += 1;
                }
            }
            samples.truncate(kept);
            if !already_sorted {
                samples.sort_by(|a, b| a.t.total_cmp(&b.t));
            }
            // Collapse equal-stamp bursts (keeping the first) and the world
            // bounding box in one fused pass instead of two.
            let mut bounds: Option<Bounds> = None;
            let mut kept = 0usize;
            for read in 0..samples.len() {
                let sample = samples[read];
                if kept > 0 && (sample.t - samples[kept - 1].t).abs() < f64::EPSILON {
                    continue;
                }
                samples[kept] = sample;
                kept += 1;
                match &mut bounds {
                    Some(existing) => existing.include(sample.x, sample.z),
                    slot => *slot = Some(Bounds::point(sample.x, sample.z)),
                }
            }
            samples.truncate(kept);
            bounds
        })
        .collect();
    log.bounds = player_bounds
        .into_iter()
        .flatten()
        .reduce(Bounds::union)
        .map(Bounds::into_tuple);
    players.retain(|player| !player.samples.is_empty());

    duration = duration - origin;
    for player in &players {
        if let Some(last) = player.samples.last() {
            duration = duration.max(last.t);
        }
    }

    // Resolve raw action candidates against the actual player uids. Item
    // events without an owner on the event itself (opt=2/5/6/9/16) inherit the
    // last owner seen for that item uid. A sorted Vec beats a HashSet for the
    // handful of tracked players (no SipHash per uid).
    let mut known_uids: Vec<i64> = players.iter().map(|player| player.uid).collect();
    known_uids.sort_unstable();
    log.actions = resolve_actions(raw_actions, &known_uids, origin);
    log.missing = missing_indices(&log.shards);
    log.markers = markers_from(total_info.as_ref(), anchor, log_offset);
    log.players = players;
    log.anchor = origin;
    log.duration = duration.max(0.0);
    Ok(log)
}

/// Turns raw per-shard action candidates into the final per-player list:
/// filters uids to actual players, lets item events without an owner inherit
/// the item's last known owner, falls back to uid 0 (global) and sorts by
/// battle time.
fn resolve_actions(
    raw_actions: Vec<RawAction>,
    known_uids: &[i64],
    origin: f64,
) -> Vec<PlayerAction> {
    let mut item_owners: HashMap<i64, i64> = HashMap::new();
    let mut actions: Vec<PlayerAction> = Vec::with_capacity(raw_actions.len());
    for mut raw in raw_actions {
        // Filter/sort in place: no per-action temporary Vec.
        raw.uids
            .retain(|uid| known_uids.binary_search(&uid).is_ok());
        raw.uids.sort_dedup();
        if let Some(item_uid) = raw.item_uid {
            if let Some(&owner) = raw.uids.first() {
                item_owners.insert(item_uid, owner);
            } else if let Some(&owner) = item_owners.get(&item_uid) {
                raw.uids.push(owner);
            }
        }
        if raw.uids.is_empty() {
            raw.uids.push(0);
        }
        let t = raw.t - origin;
        let count = raw.uids.len();
        for position in 0..count {
            let Some(uid) = raw.uids.get(position) else {
                continue;
            };
            let last = position + 1 == count;
            actions.push(PlayerAction {
                uid,
                t,
                kind: raw.kind,
                // Move the strings on the final owner instead of cloning the
                // formatted dump for every uid the event mentions.
                title: if last {
                    std::mem::take(&mut raw.title)
                } else {
                    raw.title.clone()
                },
                detail: if last {
                    std::mem::take(&mut raw.detail)
                } else {
                    raw.detail.clone()
                },
            });
        }
    }
    // Shards and events usually arrive in time order already; skip the sort
    // when the sequence is monotonic.
    let already_sorted = actions.windows(2).all(|pair| pair[0].t <= pair[1].t);
    if !already_sorted {
        actions.sort_by(|left, right| {
            left.t
                .partial_cmp(&right.t)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    actions
}

/// Reads and unpickles `total_info.txt` once.
fn read_total_info(folder: &Path) -> Option<Value> {
    let data = std::fs::read(folder.join("total_info.txt")).ok()?;
    pickle::unpickle(&data).ok()
}

/// Collects the parallel-safe part of a log without the marker list.
pub fn read_battle_log_shared(folder: &Path) -> Result<Arc<BattleLog>, String> {
    read_battle_log(folder).map(Arc::new)
}

fn failed_shard(index: i64, problem: String) -> ShardDecoded {
    ShardDecoded {
        info: ShardInfo {
            index,
            records: 0,
            events: 0,
            has_state: false,
            problem: Some(problem),
        },
        anchor: None,
        duration: 0.0,
        ops: Vec::new(),
        actions: Vec::new(),
    }
}

/// Decodes one loaded shard with a reusable arena, turning every failure into
/// a problem note.
fn decode_loaded(index: i64, data: &[u8], arena: &mut Arena) -> ShardDecoded {
    match extract_bytes(arena, data) {
        Ok(extracted) => ShardDecoded {
            info: ShardInfo {
                index,
                records: extracted.records,
                events: extracted.events,
                has_state: extracted.has_state,
                problem: None,
            },
            anchor: extracted.anchor,
            duration: extracted.duration,
            ops: extracted.ops,
            actions: extracted.actions,
        },
        Err(problem) => failed_shard(index, problem),
    }
}

/// One in-flight shard batch: readers claim slots and push loaded buffers,
/// decoder workers consume them and write results back into `results`.
struct DecodeJob {
    shards: Vec<(i64, PathBuf)>,
    total: usize,
    next_read: AtomicUsize,
    results: Mutex<Vec<Option<ShardDecoded>>>,
    completed: AtomicUsize,
    done: Mutex<bool>,
    done_cv: Condvar,
}

impl DecodeJob {
    fn new(shards: &[(i64, PathBuf)]) -> DecodeJob {
        let total = shards.len();
        DecodeJob {
            shards: shards.to_vec(),
            total,
            next_read: AtomicUsize::new(0),
            results: Mutex::new((0..total).map(|_| None).collect()),
            completed: AtomicUsize::new(0),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
        }
    }
}

struct PoolState {
    jobs: Vec<Arc<DecodeJob>>,
    /// Loaded shard buffers waiting for a decoder worker.
    ready: VecDeque<(Arc<DecodeJob>, usize, Result<Vec<u8>, String>)>,
}

/// Process-wide pipeline of persistent reader and decoder threads. Keeping
/// the threads alive across replays avoids spawning a dozen OS threads per
/// replay, and keeps each worker's [`Arena`] pools and the read buffers warm
/// instead of faulting fresh pages for every decode.
struct ShardPool {
    state: Mutex<PoolState>,
    /// Workers wait here until a reader publishes a loaded buffer.
    work_cv: Condvar,
    /// Readers wait here until a new job is submitted.
    job_cv: Condvar,
    buffers: Mutex<Vec<Vec<u8>>>,
}

impl ShardPool {
    fn global() -> &'static ShardPool {
        static POOL: OnceLock<&'static ShardPool> = OnceLock::new();
        *POOL.get_or_init(ShardPool::start)
    }

    fn start() -> &'static ShardPool {
        let cpus = std::thread::available_parallelism()
            .map(|value| value.get())
            .unwrap_or(4);
        // Decoding is the CPU-heavy half of the pipeline and readers are a
        // single memcpy syscall per shard once pages are cached, so bias the
        // thread split towards decoders: on 8 logical CPUs 4 readers feeding
        // 6 workers measured ~15% faster than the previous 6/4 split while
        // still keeping enough concurrent reads to hide cold-cache latency.
        let readers = (cpus / 2).clamp(4, 8);
        let workers = (cpus * 3 / 4).clamp(4, 8);
        let pool: &'static ShardPool = Box::leak(Box::new(ShardPool {
            state: Mutex::new(PoolState {
                jobs: Vec::new(),
                ready: VecDeque::with_capacity(16),
            }),
            work_cv: Condvar::new(),
            job_cv: Condvar::new(),
            buffers: Mutex::new(Vec::with_capacity(readers)),
        }));
        for index in 0..readers {
            let spawned = std::thread::Builder::new()
                .name(format!("idv-shard-reader-{index}"))
                .spawn(move || reader_loop(pool));
            if let Err(error) = spawned {
                eprintln!("cannot start shard reader: {error}");
            }
        }
        for index in 0..workers {
            let spawned = std::thread::Builder::new()
                .name(format!("idv-shard-worker-{index}"))
                .spawn(move || worker_loop(pool));
            if let Err(error) = spawned {
                eprintln!("cannot start shard worker: {error}");
            }
        }
        pool
    }

    fn take_buffer(&self) -> Vec<u8> {
        lock(&self.buffers).pop().unwrap_or_default()
    }

    fn recycle_buffer(&self, buffer: Vec<u8>) {
        lock(&self.buffers).push(buffer);
    }
}

/// Reader thread: claims unread shard slots and fills recycled buffers.
fn reader_loop(pool: &'static ShardPool) {
    let mut buffer = pool.take_buffer();
    loop {
        let (job, slot) = {
            let mut state = lock(&pool.state);
            loop {
                let mut claimed = None;
                for job in &state.jobs {
                    if job.next_read.load(Ordering::Relaxed) < job.total {
                        let slot = job.next_read.fetch_add(1, Ordering::Relaxed);
                        if slot < job.total {
                            claimed = Some((job.clone(), slot));
                            break;
                        }
                    }
                }
                if let Some(work) = claimed {
                    break work;
                }
                state = wait(&pool.job_cv, state);
            }
        };
        let loaded = read_shard_into(&job.shards[slot].1, &mut buffer);
        let handed_off = loaded.is_ok();
        lock(&pool.state).ready.push_back((job, slot, loaded));
        pool.work_cv.notify_one();
        if handed_off {
            buffer = pool.take_buffer();
        }
    }
}

/// Decoder thread: owns one reusable [`Arena`] and decodes ready buffers.
fn worker_loop(pool: &'static ShardPool) {
    crate::thread_priority::lower_background_priority();
    let mut arena = Arena::new();
    loop {
        let (job, slot, loaded) = {
            let mut state = lock(&pool.state);
            loop {
                if let Some(item) = state.ready.pop_front() {
                    break item;
                }
                state = wait(&pool.work_cv, state);
            }
        };
        let index = job.shards[slot].0;
        let decoded = match loaded {
            Ok(mut bytes) => {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    decode_loaded(index, &bytes, &mut arena)
                }));
                bytes.clear();
                pool.recycle_buffer(bytes);
                outcome.unwrap_or_else(|_| failed_shard(index, "解析线程异常".to_string()))
            }
            Err(error) => failed_shard(index, format!("读取失败：{error}")),
        };
        lock(&job.results)[slot] = Some(decoded);
        if job.completed.fetch_add(1, Ordering::AcqRel) + 1 == job.total {
            lock(&pool.state)
                .jobs
                .retain(|active| !Arc::ptr_eq(active, &job));
            *lock(&job.done) = true;
            job.done_cv.notify_all();
        }
    }
}

/// Reads one shard into a recycled buffer, keeping its capacity for reuse.
fn read_shard_into(path: &Path, buffer: &mut Vec<u8>) -> Result<Vec<u8>, String> {
    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let size = file.metadata().map(|meta| meta.len() as usize).unwrap_or(0);
    buffer.clear();
    if buffer.capacity() < size {
        buffer.reserve(size - buffer.capacity());
    }
    file.read_to_end(buffer)
        .map_err(|error| error.to_string())?;
    Ok(std::mem::take(buffer))
}

/// Pipelined shard loader/decoder backed by the persistent [`ShardPool`].
/// Results are returned in shard order.
fn decode_shards(shards: &[(i64, PathBuf)]) -> Vec<ShardDecoded> {
    let count = shards.len();
    if count == 0 {
        return Vec::new();
    }
    if count == 1 {
        // Single-shard replays skip the pool round trip.
        let (index, path) = &shards[0];
        let mut arena = Arena::new();
        let decoded = match read_shard_into(path, &mut Vec::new()) {
            Ok(bytes) => decode_loaded(*index, &bytes, &mut arena),
            Err(error) => failed_shard(*index, format!("读取失败：{error}")),
        };
        return vec![decoded];
    }
    let pool = ShardPool::global();
    let job = Arc::new(DecodeJob::new(shards));
    lock(&pool.state).jobs.push(job.clone());
    pool.job_cv.notify_all();
    let mut done = lock(&job.done);
    while !*done {
        done = wait(&job.done_cv, done);
    }
    drop(done);
    let mut results = lock(&job.results);
    results
        .iter_mut()
        .map(|slot| slot.take().expect("every shard is decoded once"))
        .collect()
}

/// Decodes one shard's raw bytes into the compact model.
fn extract_bytes(arena: &mut Arena, data: &[u8]) -> Result<Extracted, String> {
    if data.is_empty() {
        return Err("全零或空文件".to_string());
    }
    // Fast path: arena scanner for protocol 2 streams. If it meets an opcode
    // outside its subset, fall back to the generic reader for this shard so
    // rare objects (sets, custom classes) and error messages stay unchanged.
    // A successful parse proves the stream is not all zero, so the zero scan
    // only runs on the rare fallback path instead of every valid shard.
    match arena.parse(data) {
        Ok(()) => extract_records(arena).map_err(str::to_string),
        Err(fast_pickle::Unsupported) => {
            if data.iter().all(|byte| *byte == 0) {
                return Err("全零或空文件".to_string());
            }
            match pickle::unpickle(data) {
                Ok(root) => extract_slow(&root).map_err(str::to_string),
                Err(error) => Err(format!("反序列化失败：{error}")),
            }
        }
    }
}

/// Extracts the model from one decoded pickle via the shared [`DataSource`]
/// view, written once for both the arena scanner and the generic Value reader.
fn extract_records<'a, S: DataSource<'a>>(source: &'a S) -> Result<Extracted, &'static str> {
    let root = source.as_dict(source.root()).ok_or("缺少 data 字段")?;
    let keys = source.keys();
    let data = source.field(root, keys.data).ok_or("缺少 data 字段")?;
    let records = source.list_items(data).ok_or("data 不是列表")?;
    let mut out = Extracted::new();
    let mut progress = ProgressTracker::default();
    let mut record_count = 0usize;

    for record in records {
        record_count += 1;
        let Some(record) = source.as_dict(record) else {
            continue;
        };
        if let Some(state) = source.dict_field(record, keys.snap_shot)
            && let Some(event_data) = source.dict_field(state, keys.event_data)
        {
            out.has_state = true;
            if out.anchor.is_none() {
                out.anchor = source.float_field(event_data, keys.begin_battle_time);
            }
            absorb_entities(source, event_data, &keys, &mut out.ops);
        }
        if let Some(events) = source.field(record, keys.battle_event)
            && let Some(events) = source.list_items(events)
        {
            for event in events {
                out.events += 1;
                extract_event(
                    source,
                    event,
                    &keys,
                    &mut out.ops,
                    &mut out.duration,
                    &mut out.actions,
                    &mut progress,
                );
            }
        }
    }
    out.records = record_count;
    Ok(out)
}

/// Absorbs player entities of one complete state. Only `unit_type` 1 and 2
/// are tracked; the uid is the entity's dictionary key when numeric, falling
/// back to its `uid` field.
fn absorb_entities<'a, S: DataSource<'a>>(
    source: &'a S,
    event_data: S::Val,
    keys: &FieldKeys<S::Name>,
    ops: &mut Vec<ShardOp>,
) {
    let Some(entities) = source
        .field(event_data, keys.entities)
        .and_then(|value| source.dict_items(value))
    else {
        return;
    };
    for (key, entity) in entities {
        let Some(entity) = source.as_dict(entity) else {
            continue;
        };
        let Some(unit_type) = source
            .int_field(entity, keys.unit_type)
            .filter(|unit_type| matches!(unit_type, 1 | 2))
        else {
            continue;
        };
        let uid = source
            .key_str(key)
            .and_then(|text| text.parse::<i64>().ok())
            .or_else(|| source.int_field(entity, keys.uid).filter(|uid| *uid > 0));
        let Some(uid) = uid else {
            continue;
        };
        let name = source
            .str_field(entity, keys.player_name)
            .unwrap_or_default()
            .to_string();
        let unique_id = source
            .field(entity, keys.unique_id)
            .map(|value| source.py_str(value))
            .unwrap_or_default();
        ops.push(ShardOp::Entity(Box::new(EntityOp {
            uid,
            unit_type,
            name,
            unique_id,
        })));
    }
}

/// Applies one `(time, event)` pair, collecting position samples (movement &
/// heading) and raw behavior events for the player details panel.
fn extract_event<'a, S: DataSource<'a>>(
    source: &'a S,
    event: S::Val,
    keys: &FieldKeys<S::Name>,
    ops: &mut Vec<ShardOp>,
    duration: &mut f64,
    actions: &mut Vec<RawAction>,
    progress: &mut ProgressTracker,
) {
    let Some(mut pair) = source.tuple_items(event) else {
        return;
    };
    let Some(time_value) = pair.next() else {
        return;
    };
    let Some(event_value) = pair.next() else {
        return;
    };
    if pair.next().is_some() {
        return;
    }
    let Some(time) = source.as_float(time_value) else {
        return;
    };
    let Some(event) = source.as_dict(event_value) else {
        return;
    };
    if time.is_finite() && time > *duration {
        *duration = time;
    }
    let et = source.int_field(event, keys.et);
    match et {
        Some(ET_RPC) => extract_rpc(source, event, keys, time, ops, actions),
        Some(ET_ANGLE) => extract_angle(source, event, keys, ops),
        Some(ET_PROGRESS) => capture_progress(source, event, keys, time, actions, progress),
        Some(et) => extract_generic_action(source, event, keys, time, et, actions),
        None => {}
    }
}

/// RPC event: movement samples for the local joystick RPC, raw behavior rows
/// for every other non-noise function.
fn extract_rpc<'a, S: DataSource<'a>>(
    source: &'a S,
    event: S::Val,
    keys: &FieldKeys<S::Name>,
    time: f64,
    ops: &mut Vec<ShardOp>,
    actions: &mut Vec<RawAction>,
) {
    let Some(data) = source.dict_field(event, keys.data) else {
        return;
    };
    let func = source.str_field(data, keys.func).unwrap_or("");
    if func == FUNC_MOVE || func == FUNC_MOVE_ALL {
        let Some(args) = source
            .field(data, keys.args)
            .and_then(|value| source.list_items(value))
        else {
            return;
        };
        for arg in args {
            let Some(arg) = source.as_dict(arg) else {
                continue;
            };
            let Some(uid) = source.int_field(arg, keys.uid) else {
                continue;
            };
            let Some(pos) = source.field(arg, keys.pos) else {
                continue;
            };
            let Some((x, z)) = vector3(source, pos) else {
                continue;
            };
            ops.push(ShardOp::Move { uid, t: time, x, z });
        }
    } else if !is_noisy_rpc(func) {
        let mut uids = SmallUids::None;
        if let Some(args) = source.field(data, keys.args) {
            source.collect_ints(args, &mut uids);
        }
        if let Some(kwargs) = source.field(data, keys.kwargs) {
            source.collect_ints(kwargs, &mut uids);
        }
        let detail = source.format_event(event, 480, keys);
        actions.push(RawAction {
            t: time,
            kind: "RPC",
            title: prefixed_title("RPC ", func),
            detail,
            uids,
            item_uid: None,
        });
    }
}

/// Heading event: `self_uid` wins over `uid`; `ang_tuple[2]` is the angle.
fn extract_angle<'a, S: DataSource<'a>>(
    source: &'a S,
    event: S::Val,
    keys: &FieldKeys<S::Name>,
    ops: &mut Vec<ShardOp>,
) {
    let uid = source
        .int_field(event, keys.self_uid)
        .or_else(|| source.int_field(event, keys.uid));
    let Some(uid) = uid else {
        return;
    };
    let Some(angle) = source
        .field(event, keys.ang_tuple)
        .and_then(|value| source.sequence_items(value))
        .and_then(|mut items| items.nth(2))
        .and_then(|value| source.as_float(value))
    else {
        return;
    };
    ops.push(ShardOp::Angle {
        uid,
        heading: angle as f32,
    });
}

/// `et=1250` progress bar: collapse consecutive identical state ticks.
fn capture_progress<'a, S: DataSource<'a>>(
    source: &'a S,
    event: S::Val,
    keys: &FieldKeys<S::Name>,
    time: f64,
    actions: &mut Vec<RawAction>,
    progress: &mut ProgressTracker,
) {
    let opt = source.int_field(event, keys.opt);
    let (is_hide, fill_butcher, item_uid, bar_speed) = if opt == Some(3) {
        (
            source.bool_field(event, keys.is_hide).unwrap_or(false),
            source.int_field(event, keys.fill_butcher_uid),
            source.int_field(event, keys.item_uid),
            source.float_field(event, keys.bar_speed).unwrap_or(0.0),
        )
    } else {
        (false, None, None, 0.0)
    };
    let tick = ProgressTick {
        opt,
        civ: source.int_field(event, keys.civ_uid),
        is_hide,
        fill_butcher,
        item_uid,
        bar_speed,
    };
    let Some(uids) = progress.accept(&tick) else {
        return;
    };
    let detail = source.format_event(event, 480, keys);
    push_progress_action(actions, time, opt, detail, uids);
}

/// Ordinary behavior event: item events take owner / item uid from the
/// embedded item info when the event itself lacks them.
fn extract_generic_action<'a, S: DataSource<'a>>(
    source: &'a S,
    event: S::Val,
    keys: &FieldKeys<S::Name>,
    time: f64,
    et: i64,
    actions: &mut Vec<RawAction>,
) {
    let Some(kind) = action_kind_for_et(et) else {
        return;
    };
    let mut item_uid = None;
    let mut uids = SmallUids::None;
    if et == ET_ITEM {
        let base = source.dict_field(event, keys.item_base_info);
        let owner = source
            .int_field(event, keys.owner_uid)
            .or_else(|| base.and_then(|base| source.int_field(base, keys.owner_uid)));
        if let Some(owner) = owner {
            uids.push(owner);
        }
        item_uid = source
            .int_field(event, keys.uid)
            .or_else(|| base.and_then(|base| source.int_field(base, keys.uid)));
    } else if let Some(uid) = source.int_field(event, keys.uid) {
        uids.push(uid);
    }
    let detail = source.format_event(event, 480, keys);
    actions.push(RawAction {
        t: time,
        kind,
        title: small_int_title("et=", et),
        detail,
        uids,
        item_uid,
    });
}

/// Coarse bucket label for an action-like event type.
fn action_kind_for_et(et: i64) -> Option<&'static str> {
    Some(match et {
        ET_ITEM => "et=44 道具",
        ET_SKILL => "et=54 技能",
        ET_BUFF => "et=60 Buff",
        ET_SCORE => "et=73 得分",
        ET_FEAR => "et=79 状态",
        ET_POS_SET => "et=89 位置",
        ET_CHASE => "et=47 追击",
        ET_LOCK_GEN => "et=311 密码机",
        ET_SKILL_ENERGY => "et=448 技能能量",
        ET_PROGRESS => "et=1250 进度",
        426 => "et=426 发言",
        10056 => "et=10056 表情",
        _ => return None,
    })
}

/// Movement / stream-noise RPCs that are not player behaviors.
///
/// Grouped by name length so the ~21k behavior RPCs of a match reject on a
/// single integer compare instead of walking a chain of string compares.
#[inline]
fn is_noisy_rpc(func: &str) -> bool {
    match func.len() {
        4 => func == "rpcv",
        13 => func == "set_attribute" || func == "broadcast_all",
        14 => func == "broadcast_self",
        15 => func == "get_action_rate" || func == "on_effect_added",
        18 => func == "sync_add_component",
        20 => func == "handle_voice_unicast",
        21 => func == "handle_dir_sync_event" || func == "client_update_process",
        22 => func == "handle_voice_broadcast",
        25 => func == "process_root_motion_event",
        28 => func == "update_client_attribute_dict",
        30 => func == "handle_joystick_move_all_event",
        31 => func == "handle_joystick_move_self_event",
        _ => false,
    }
}

/// Builds `prefix + value` in a stack buffer; short titles stay inline in a
/// `SmolStr` without touching the heap.
#[inline]
fn small_int_title(prefix: &str, value: i64) -> SmolStr {
    let mut digits = [0u8; 20];
    let mut count = 0usize;
    let negative = value < 0;
    let mut magnitude = value.unsigned_abs();
    loop {
        digits[count] = b'0' + (magnitude % 10) as u8;
        count += 1;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    let mut buffer = [0u8; 48];
    let prefix_len = prefix.len();
    if negative || prefix_len + count > buffer.len() {
        return SmolStr::new(format!("{prefix}{value}"));
    }
    buffer[..prefix_len].copy_from_slice(prefix.as_bytes());
    for index in 0..count {
        buffer[prefix_len + index] = digits[count - 1 - index];
    }
    // SAFETY: ASCII prefix + ASCII digits.
    let text = unsafe { std::str::from_utf8_unchecked(&buffer[..prefix_len + count]) };
    SmolStr::new(text)
}

#[inline]
fn prefixed_title(prefix: &str, rest: &str) -> SmolStr {
    const INLINE_CAP: usize = 23;
    let total = prefix.len() + rest.len();
    if total <= INLINE_CAP && rest.is_ascii() && prefix.is_ascii() {
        let mut buffer = [0u8; INLINE_CAP];
        buffer[..prefix.len()].copy_from_slice(prefix.as_bytes());
        buffer[prefix.len()..total].copy_from_slice(rest.as_bytes());
        // SAFETY: ASCII bytes.
        let text = unsafe { std::str::from_utf8_unchecked(&buffer[..total]) };
        SmolStr::new(text)
    } else {
        let mut text = String::with_capacity(total);
        text.push_str(prefix);
        text.push_str(rest);
        SmolStr::new(text)
    }
}

/// Reads the first and third element of a sequence as `(x, z)`, requiring
/// both to be finite floats.
fn vector3<'a, S: DataSource<'a>>(source: &'a S, value: S::Val) -> Option<(f64, f64)> {
    let mut items = source.sequence_items(value)?;
    let x = source.as_float(items.next()?)?;
    let _y = items.next()?;
    let z = source.as_float(items.next()?)?;
    (x.is_finite() && z.is_finite()).then_some((x, z))
}

/// Extracts the model from the generic reader's output (fallback path).
fn extract_slow(root: &Value) -> Result<Extracted, &'static str> {
    extract_records(root)
}

fn format_event_value_bounded(event: &crate::value::Dict, limit: usize) -> String {
    let mut out = String::new();
    out.push('{');
    let mut first = true;
    for (key, value) in &event.items {
        if let Some(text) = key.as_str() {
            if text == "et" || text == "retry_times" {
                continue;
            }
        }
        if !first {
            out.push_str(", ");
        }
        first = false;
        format_value_bounded(key, 0, limit, &mut out);
        out.push_str(": ");
        format_value_bounded(value, 0, limit, &mut out);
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

/// Appends a bracketed sequence of values, mirroring Python's list/tuple/set
/// repr with the same byte budget.
#[allow(clippy::too_many_arguments)]
fn format_items_bounded(
    items: &[Value],
    open: char,
    close: char,
    comma_for_single: bool,
    depth: usize,
    limit: usize,
    out: &mut String,
) {
    out.push(open);
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        format_value_bounded(item, depth + 1, limit, out);
        if out.len() >= limit {
            break;
        }
    }
    if comma_for_single && items.len() == 1 {
        out.push(',');
    }
    out.push(close);
}

fn format_value_bounded(value: &Value, depth: usize, limit: usize, out: &mut String) {
    if out.len() >= limit {
        return;
    }
    if depth > 4 {
        push_bounded(out, "…", limit);
        return;
    }
    match value {
        Value::None => push_bounded(out, "None", limit),
        Value::Bool(true) => push_bounded(out, "True", limit),
        Value::Bool(false) => push_bounded(out, "False", limit),
        Value::Int(number) => push_bounded(out, &number.to_string(), limit),
        Value::Float(number) => {
            let text = crate::value::format_float(*number);
            push_bounded(out, &text, limit);
        }
        Value::Str(text) => {
            out.push('\'');
            push_bounded(out, text, limit);
            out.push('\'');
        }
        Value::Bytes(bytes) => {
            let mut text = format!("b[{}]=", bytes.len());
            for byte in bytes.iter().take(24) {
                text.push_str(&format!("{byte:02x}"));
            }
            push_bounded(out, &text, limit);
        }
        Value::ObjectId(id) => {
            let text = format!("ObjectId('{}')", crate::value::hex_id(id));
            push_bounded(out, &text, limit);
        }
        Value::List(items) => {
            format_items_bounded(items, '[', ']', false, depth, limit, out);
        }
        Value::Tuple(items) => {
            format_items_bounded(items, '(', ')', true, depth, limit, out);
        }
        Value::Set(items) => {
            format_items_bounded(items, '{', '}', false, depth, limit, out);
        }
        Value::Dict(dict) => {
            out.push('{');
            for (index, (key, item)) in dict.items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                format_value_bounded(key, depth + 1, limit, out);
                out.push_str(": ");
                format_value_bounded(item, depth + 1, limit, out);
                if out.len() >= limit {
                    break;
                }
            }
            out.push('}');
        }
        Value::Instance(instance) => {
            let text = format!("<{}.{}>", instance.module, instance.name);
            push_bounded(out, &text, limit);
        }
    }
}

fn collect_value_ints(value: &Value, depth: usize, out: &mut SmallUids) {
    if depth > 5 || out.len() > 64 {
        return;
    }
    match value {
        Value::Int(number) => out.push(*number),
        Value::List(items) | Value::Tuple(items) | Value::Set(items) => {
            for item in items.iter() {
                collect_value_ints(item, depth + 1, out);
            }
        }
        Value::Dict(dict) => {
            for (key, item) in &dict.items {
                collect_value_ints(key, depth + 1, out);
                collect_value_ints(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// Sorted `(index, path)` pairs of every shard file in the folder.
fn discover_shards(folder: &Path) -> Vec<(i64, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut shards: Vec<(i64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let digits = name
                .strip_prefix(SHARD_PREFIX)?
                .strip_suffix(SHARD_SUFFIX)?;
            let index = digits.parse::<i64>().ok()?;
            Some((index, entry.path()))
        })
        .collect();
    shards.sort_by_key(|(index, _)| *index);
    shards
}

/// Shard numbers absent between the smallest and largest observed index.
fn missing_indices(shards: &[ShardInfo]) -> Vec<i64> {
    let mut present: Vec<i64> = shards.iter().map(|shard| shard.index).collect();
    present.sort_unstable();
    let (Some(first), Some(last)) = (present.first().copied(), present.last().copied()) else {
        return Vec::new();
    };
    // Shard counts are small; walking the range avoids allocating a set for
    // every replay while `contains` on the sorted vec is a binary search.
    (first..=last)
        .filter(|index| present.binary_search(index).is_err())
        .collect()
}

/// World bounding box across every track.
#[cfg(test)]
fn bounds_of(players: &[TrackedPlayer]) -> Option<(f64, f64, f64, f64)> {
    let mut bounds: Option<Bounds> = None;
    for player in players {
        for sample in &player.samples {
            match &mut bounds {
                Some(existing) => existing.include(sample.x, sample.z),
                slot => *slot = Some(Bounds::point(sample.x, sample.z)),
            }
        }
    }
    bounds.map(Bounds::into_tuple)
}

/// Reads the game's own marker list from `total_info.txt`, rebased to the log.
///
/// `markers[].time` counts from the first recorded event, not from
/// `begin_battle_time`: the recording starts only after the loading screen, and
/// that gap (85 s in the sample replay) is exactly the difference between the
/// two origins. Everything is therefore expressed on the `first_happen_time`
/// base, and `log_offset` moves those seconds onto the sample timeline.
fn markers_from(total_info: Option<&Value>, anchor: f64, log_offset: f64) -> Vec<Marker> {
    let Some(root) = total_info else {
        return Vec::new();
    };
    let Some(info) = root.as_dict() else {
        return Vec::new();
    };
    let base = info
        .find("begin_battle_time")
        .and_then(Value::as_float)
        .filter(|base| *base > 0.0)
        .unwrap_or(anchor);
    // Where the first recorded event sits on the battle clock.
    let first_happen = info
        .find("first_happen_time")
        .and_then(Value::as_float)
        .filter(|t| *t > 0.0);
    let marker_origin = first_happen.map(|t| t - base).unwrap_or(0.0);
    let Some(markers) = info.find("markers").and_then(Value::as_list) else {
        return Vec::new();
    };
    let mut markers: Vec<Marker> = markers
        .iter()
        .filter_map(|marker| {
            let marker = marker.as_dict()?;
            let raw = marker.find("time").and_then(Value::as_float)?;
            let t = if raw > 1.0e9 {
                // Absolute stamp: rebase onto the battle clock.
                raw - base - marker_origin
            } else {
                raw
            } + log_offset;
            let kind = marker
                .find("type")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string();
            Some(Marker { t, kind })
        })
        .collect();
    // Sorted once at load: the timeline just takes the first few positive
    // markers every frame instead of allocating and sorting a Vec per repaint.
    markers.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
    markers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Dict;

    fn sample(t: f64, x: f64, z: f64) -> PositionSample {
        PositionSample {
            t,
            x,
            z,
            heading: None,
        }
    }

    fn player(samples: Vec<PositionSample>) -> TrackedPlayer {
        TrackedPlayer {
            uid: 1,
            unique_id: "u".to_string(),
            name: "n".to_string(),
            unit_type: 2,
            samples,
        }
    }

    #[test]
    fn sample_at_picks_the_sample_in_effect() {
        let track = player(vec![
            sample(0.0, 1.0, 1.0),
            sample(5.0, 2.0, 2.0),
            sample(9.0, 3.0, 3.0),
        ]);
        assert_eq!(track.sample_at(-3.0).unwrap().x, 1.0);
        assert_eq!(track.sample_at(0.0).unwrap().x, 1.0);
        assert_eq!(track.sample_at(4.9).unwrap().x, 1.0);
        assert_eq!(track.sample_at(5.0).unwrap().x, 2.0);
        assert_eq!(track.sample_at(100.0).unwrap().x, 3.0);
    }

    #[test]
    fn sample_at_of_an_empty_track_is_none() {
        assert!(player(Vec::new()).sample_at(1.0).is_none());
    }

    fn shard(index: i64, has_state: bool) -> ShardInfo {
        ShardInfo {
            index,
            records: 1,
            events: 0,
            has_state,
            problem: None,
        }
    }

    #[test]
    fn missing_indices_are_reported_between_the_ends() {
        let shards = vec![
            shard(0, true),
            shard(2, false),
            shard(3, false),
            shard(6, false),
        ];
        assert_eq!(missing_indices(&shards), vec![1, 4, 5]);
    }

    #[test]
    fn absent_shards_have_no_missing_range() {
        assert!(missing_indices(&[]).is_empty());
    }

    #[test]
    fn bounds_cover_every_track() {
        let players = vec![
            player(vec![sample(0.0, -1.0, 2.0), sample(1.0, 3.0, -4.0)]),
            player(vec![sample(0.0, 0.5, 8.0)]),
        ];
        let (min_x, max_x, min_z, max_z) = bounds_of(&players).unwrap();
        assert_eq!((min_x, max_x), (-1.0, 3.0));
        assert_eq!((min_z, max_z), (-4.0, 8.0));
    }

    #[test]
    fn battle_time_is_formatted_as_minutes_and_seconds() {
        assert_eq!(BattleLog::format_time(0.0), "0:00");
        assert_eq!(BattleLog::format_time(65.4), "1:05");
        assert_eq!(BattleLog::format_time(-3.0), "0:00");
    }

    #[test]
    fn first_time_reports_the_earliest_sample() {
        let mut log = BattleLog {
            players: vec![
                player(vec![sample(12.0, 0.0, 0.0), sample(20.0, 0.0, 0.0)]),
                player(vec![sample(4.0, 0.0, 0.0)]),
            ],
            duration: 30.0,
            ..Default::default()
        };
        assert_eq!(log.first_time(), 4.0);
        log.players.clear();
        log.duration = 0.0;
        assert_eq!(log.first_time(), 0.0);
    }

    #[test]
    fn the_time_axis_runs_forwards_from_spawn_to_the_last_event() {
        // Regression: the scrubber must read 0:00 at the start of the match and
        // the largest value at the end, never the reverse.
        let mut log = BattleLog {
            players: vec![player(vec![
                sample(0.0, 10.0, 10.0),
                sample(30.0, 20.0, 20.0),
                sample(90.0, 30.0, 30.0),
            ])],
            duration: 90.0,
            ..Default::default()
        };
        assert_eq!(log.first_time(), 0.0);
        assert_eq!(log.clamp_time(-5.0), 0.0);
        assert_eq!(log.clamp_time(500.0), 90.0);
        // Sampling before the first movement returns the spawn position.
        assert_eq!(log.players[0].sample_at(0.0).unwrap().x, 10.0);
        assert_eq!(log.players[0].sample_at(90.0).unwrap().x, 30.0);
        // Later times never report an earlier position.
        assert!(
            log.players[0].sample_at(89.0).unwrap().x <= log.players[0].sample_at(90.0).unwrap().x
        );
        log.duration = 120.0;
        assert_eq!(BattleLog::format_time(log.duration), "2:00");
    }

    #[test]
    fn only_player_entities_are_tracked() {
        let mut dict = Dict::new();
        let mut entities = Dict::new();
        for (uid, unit_type) in [("1000001", 2i64), ("1000002", 1), ("1000009", 3)] {
            let mut entity = Dict::new();
            entity.set_str("unit_type", Value::Int(unit_type));
            entity.set_str("player_name", Value::from_str("p"));
            entities.set_str(uid, Value::from_dict(entity));
        }
        dict.set_str("entities", Value::from_dict(entities));
        let mut ops = Vec::new();
        let value = Value::from_dict(dict);
        let keys = DataSource::keys(&value);
        absorb_entities(&value, &value, &keys, &mut ops);
        let players: Vec<(i64, i64)> = ops
            .iter()
            .filter_map(|op| match op {
                ShardOp::Entity(entity) => Some((entity.uid, entity.unit_type)),
                _ => None,
            })
            .collect();
        assert_eq!(players.len(), 2, "unit_type 3 is not a player");
        assert_eq!(players[0], (1000001, 2));
        assert_eq!(players[1].0, 1000002);
        assert_eq!(players[1].1, 1);
    }

    #[test]
    fn actions_are_attributed_and_sorted_by_time() {
        let known: Vec<i64> = vec![10, 20];
        let raw = |t: f64, kind, title: &str, detail: &str, uids: Vec<i64>, item_uid| {
            let mut packed = SmallUids::None;
            for uid in uids {
                packed.push(uid);
            }
            RawAction {
                t,
                kind,
                title: SmolStr::new(title),
                detail: detail.to_string(),
                uids: packed,
                item_uid,
            }
        };
        let actions = resolve_actions(
            vec![
                // Unknown uid -> global bucket.
                raw(12.0, "RPC", "RPC x", "global", vec![999], None),
                // Item spawn owned by player 10, then an unowned use of the
                // same item inherits that owner.
                raw(11.0, "et=44 道具", "et=44", "spawn", vec![10], Some(7)),
                raw(13.0, "et=44 道具", "et=44", "use", Vec::new(), Some(7)),
                // Multi-uid event is duplicated per known player, unknown filtered.
                raw(
                    14.0,
                    "et=54 技能",
                    "et=54",
                    "skill",
                    vec![20, 999, 10],
                    None,
                ),
            ],
            &known,
            10.0,
        );
        assert_eq!(actions.len(), 5);
        assert!(actions.windows(2).all(|pair| pair[0].t <= pair[1].t));
        assert_eq!(
            (actions[0].uid, actions[0].t, actions[0].detail.as_str()),
            (10, 1.0, "spawn")
        );
        assert_eq!((actions[1].uid, actions[1].t), (0, 2.0));
        assert_eq!(
            (actions[2].uid, actions[2].t, actions[2].detail.as_str()),
            (10, 3.0, "use"),
            "item use inherits the owner seen when the item spawned"
        );
        let skill_uids: Vec<i64> = actions[3..].iter().map(|action| action.uid).collect();
        assert_eq!(skill_uids, vec![10, 20]);
        assert!(actions[3..].iter().all(|action| action.detail == "skill"));
        assert_eq!(actions[0].kind, "et=44 道具");
    }

    fn dict<const N: usize>(entries: [(&'static str, Value); N]) -> Value {
        let mut out = Dict::new();
        for (key, value) in entries {
            out.set_str(key, value);
        }
        Value::from_dict(out)
    }

    #[test]
    fn value_fallback_extracts_entities_moves_and_actions() {
        let event_data = dict([
            ("begin_battle_time", Value::Float(100.5)),
            (
                "entities",
                dict([
                    (
                        "100",
                        dict([
                            ("unit_type", Value::Int(2)),
                            ("player_name", Value::from_str("p")),
                            ("unique_id", Value::from_str("u1")),
                        ]),
                    ),
                    ("200", dict([("unit_type", Value::Int(3))])),
                ]),
            ),
        ]);
        let rpc_move = dict([
            ("uid", Value::Int(100)),
            (
                "pos",
                Value::from_list(vec![
                    Value::Float(1.0),
                    Value::Float(0.0),
                    Value::Float(2.0),
                ]),
            ),
        ]);
        let event = |time: f64, body: Value| Value::Tuple(vec![Value::Float(time), body].into());
        let events = vec![
            event(
                100.0,
                dict([
                    ("et", Value::Int(ET_RPC)),
                    (
                        "data",
                        dict([
                            ("func", Value::from_str(FUNC_MOVE)),
                            ("args", Value::from_list(vec![rpc_move])),
                        ]),
                    ),
                ]),
            ),
            event(
                101.0,
                dict([
                    ("et", Value::Int(ET_ANGLE)),
                    ("self_uid", Value::Int(100)),
                    (
                        "ang_tuple",
                        Value::from_list(vec![
                            Value::Float(0.0),
                            Value::Float(0.0),
                            Value::Float(1.5),
                        ]),
                    ),
                ]),
            ),
            event(
                102.0,
                dict([
                    ("et", Value::Int(ET_PROGRESS)),
                    ("opt", Value::Int(3)),
                    ("civ_uid", Value::Int(100)),
                    ("is_hide", Value::Bool(false)),
                    ("fill_butcher_uid", Value::Int(200)),
                    ("item_uid", Value::Int(300)),
                    ("bar_speed", Value::Float(1.25)),
                ]),
            ),
            event(
                103.0,
                dict([
                    ("et", Value::Int(ET_ITEM)),
                    ("owner_uid", Value::Int(100)),
                    ("uid", Value::Int(999)),
                    ("item_base_info", dict([])),
                ]),
            ),
        ];
        let snapshot = dict([
            ("snap_shot", dict([("event_data", event_data)])),
            ("battle_event", Value::from_list(events)),
        ]);
        let root = dict([("data", Value::from_list(vec![snapshot]))]);

        let extracted = extract_records(&root).expect("fallback extraction");
        assert!(extracted.has_state);
        assert_eq!(extracted.records, 1);
        assert_eq!(extracted.events, 4);
        assert_eq!(extracted.anchor, Some(100.5));
        assert_eq!(extracted.ops.len(), 3);
        assert!(matches!(
            &extracted.ops[0],
            ShardOp::Entity(entity)
                if entity.uid == 100
                    && entity.unit_type == 2
                    && entity.name == "p"
                    && entity.unique_id == "u1"
        ));
        assert!(matches!(
            extracted.ops[1],
            ShardOp::Move { uid: 100, t, x, z } if t == 100.0 && x == 1.0 && z == 2.0
        ));
        assert!(matches!(
            extracted.ops[2],
            ShardOp::Angle { uid: 100, heading } if heading == 1.5
        ));
        assert_eq!(extracted.actions.len(), 2);
        assert_eq!(extracted.actions[0].kind, "et=1250 进度");
        assert_eq!(extracted.actions[0].title.as_str(), "et=1250 opt=3");
        assert_eq!(extracted.actions[0].uids.first(), Some(&100));
        assert_eq!(extracted.actions[1].kind, "et=44 道具");
        assert_eq!(extracted.actions[1].item_uid, Some(999));
        assert_eq!(extracted.actions[1].uids.first(), Some(&100));
    }

    #[test]
    fn joystick_move_all_event_feeds_bot_hunter_positions() {
        // Bot-controlled units (AI hunters) only broadcast their moves through
        // `handle_joystick_move_all_event::`, which must be read as movement
        // just like the self joystick channel.
        let event_data = dict([
            ("begin_battle_time", Value::Float(10.0)),
            (
                "entities",
                dict([(
                    "1000001",
                    dict([
                        ("unit_type", Value::Int(1)),
                        ("player_name", Value::from_str("bot")),
                        ("unique_id", Value::from_str("1000")),
                    ]),
                )]),
            ),
        ]);
        let rpc_move = dict([
            ("uid", Value::Int(1000001)),
            (
                "pos",
                Value::Tuple(vec![Value::Float(1.0), Value::Float(0.0), Value::Float(2.0)].into()),
            ),
        ]);
        let event = |time: f64, body: Value| Value::Tuple(vec![Value::Float(time), body].into());
        let events = vec![event(
            12.0,
            dict([
                ("et", Value::Int(ET_RPC)),
                (
                    "data",
                    dict([
                        ("func", Value::from_str(FUNC_MOVE_ALL)),
                        ("args", Value::from_list(vec![rpc_move])),
                    ]),
                ),
            ]),
        )];
        let snapshot = dict([
            ("snap_shot", dict([("event_data", event_data)])),
            ("battle_event", Value::from_list(events)),
        ]);
        let root = dict([("data", Value::from_list(vec![snapshot]))]);

        let extracted = extract_records(&root).expect("fallback extraction");
        assert!(matches!(
            &extracted.ops[0],
            ShardOp::Entity(entity) if entity.uid == 1000001 && entity.unit_type == 1
        ));
        assert!(matches!(
            &extracted.ops[1],
            ShardOp::Move { uid: 1000001, t, x, z } if *t == 12.0 && *x == 1.0 && *z == 2.0
        ));
        // Movement events are not listed as noisy RPC actions.
        assert!(extracted.actions.is_empty());
    }
}
