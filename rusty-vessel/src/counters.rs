// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! VSC-style statistics counters.
//!
//! A counter set is a fixed table of `u64` slots declared once at compile
//! time with [`rusty_vessel_counters!`](crate::rusty_vessel_counters).
//! The table lives either in memory the set allocates for itself or in
//! an area the embedder provides.
//! The JSON follows the layout `vsctool.py` produces so stock Varnish
//! tooling can read the table.

use std::ffi::CString;
use std::fmt::Write as _;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::ser::{Serialize, SerializeMap, Serializer};
use thiserror::Error;

/// Bytes one table slot occupies.
pub const SLOT_SIZE: usize = size_of::<AtomicU64>();

/// What a slot's value means over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterKind {
    /// Monotonically increasing.
    Counter,
    /// Goes up and down.
    Gauge,
}

impl CounterKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            CounterKind::Counter => "counter",
            CounterKind::Gauge => "gauge",
        }
    }
}

/// Verbosity tier used by varnishstat to filter the display; ordered so
/// a verbosity of `Diag` admits `Info` and `Diag` but not `Debug`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Info,
    Diag,
    Debug,
}

impl Level {
    pub const fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Diag => "diag",
            Level::Debug => "debug",
        }
    }
}

/// How a slot's value should be rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Integer,
    Bytes,
    Bitmap,
    Boolean,
    Duration,
}

impl Format {
    pub const fn as_str(self) -> &'static str {
        match self {
            Format::Integer => "integer",
            Format::Bytes => "bytes",
            Format::Bitmap => "bitmap",
            Format::Boolean => "boolean",
            Format::Duration => "duration",
        }
    }
}

/// Static description of one slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CounterDesc {
    pub name: &'static str,
    pub kind: CounterKind,
    pub level: Level,
    pub format: Format,
    pub oneliner: &'static str,
    pub docs: &'static str,
}

/// Static description of a whole counter set; slot order is table order.
#[derive(Debug, Clone, Copy)]
pub struct SetDesc {
    pub name: &'static str,
    pub oneliner: &'static str,
    pub order: u32,
    pub docs: &'static str,
    pub elems: &'static [CounterDesc],
}

impl SetDesc {
    /// Bytes the table occupies.
    pub const fn size(&self) -> usize {
        self.elems.len() * SLOT_SIZE
    }

    /// Byte offset of slot `i` from the table base.
    pub const fn index(i: usize) -> usize {
        i * SLOT_SIZE
    }

    /// Slot position of the counter called `name`.
    pub fn position(&self, name: &str) -> Option<usize> {
        self.elems.iter().position(|d| d.name == name)
    }

    /// The vsctool-compatible JSON description, NUL-terminated.
    pub fn json(&self) -> CString {
        let text = serde_json::to_string(self).expect("static descriptors serialize");
        CString::new(text).expect("JSON has no interior NUL")
    }

    /// Serialize the description, with each element carrying `value`
    /// from `values` when given.
    fn serialize_with<S: Serializer>(
        &self,
        values: Option<&[u64]>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(7))?;
        map.serialize_entry("version", "1")?;
        map.serialize_entry("name", self.name)?;
        map.serialize_entry("oneliner", self.oneliner)?;
        map.serialize_entry("order", &self.order)?;
        map.serialize_entry("docs", self.docs)?;
        map.serialize_entry("elements", &self.elems.len())?;
        map.serialize_entry("elem", &ElemsJson(self.elems, values))?;
        map.end()
    }
}

/// Serializes in vsctool's layout: the document `VRT_VSC_Alloc` takes.
impl Serialize for SetDesc {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.serialize_with(None, serializer)
    }
}

struct ElemsJson<'a>(&'a [CounterDesc], Option<&'a [u64]>);

impl Serialize for ElemsJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (i, elem) in self.0.iter().enumerate() {
            let value = self.1.map(|v| v[i]);
            map.serialize_entry(elem.name, &ElemJson(elem, SetDesc::index(i), value))?;
        }
        map.end()
    }
}

struct ElemJson<'a>(&'a CounterDesc, usize, Option<u64>);

impl Serialize for ElemJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let ElemJson(elem, index, value) = self;
        let mut map = serializer.serialize_map(Some(8 + usize::from(value.is_some())))?;
        map.serialize_entry("type", elem.kind.as_str())?;
        map.serialize_entry("ctype", "uint64_t")?;
        map.serialize_entry("level", elem.level.as_str())?;
        map.serialize_entry("oneliner", elem.oneliner)?;
        map.serialize_entry("format", elem.format.as_str())?;
        map.serialize_entry("index", index)?;
        map.serialize_entry("name", elem.name)?;
        map.serialize_entry("docs", elem.docs)?;
        if let Some(value) = value {
            map.serialize_entry("value", value)?;
        }
        map.end()
    }
}

/// Read side of any
/// [`rusty_vessel_counters!`](crate::rusty_vessel_counters) set, for
/// tooling that walks counters by descriptor rather than by typed
/// accessor.
pub trait CounterSet: Send + Sync {
    fn desc(&self) -> &'static SetDesc;

    fn storage(&self) -> &CounterStorage;

    /// Current value of slot `i`.
    fn value(&self, i: usize) -> u64 {
        self.storage().slot(i).load(Ordering::Relaxed)
    }

    /// Current value of the counter called `name`.
    fn get(&self, name: &str) -> Option<u64> {
        self.desc().position(name).map(|i| self.value(i))
    }

    /// Every counter with its current value, in declaration order.
    fn iter(&self) -> CounterIter<'_> {
        CounterIter {
            desc: self.desc(),
            storage: self.storage(),
            next: 0,
        }
    }

    /// Copy every value out at once.
    fn snapshot(&self) -> Snapshot {
        let desc = self.desc();
        Snapshot {
            desc,
            values: (0..desc.elems.len()).map(|i| self.value(i)).collect(),
            taken: Instant::now(),
        }
    }
}

/// Iterator behind [`CounterSet::iter`].
pub struct CounterIter<'a> {
    desc: &'static SetDesc,
    storage: &'a CounterStorage,
    next: usize,
}

impl Iterator for CounterIter<'_> {
    type Item = (&'static CounterDesc, u64);

    fn next(&mut self) -> Option<Self::Item> {
        let desc = self.desc.elems.get(self.next)?;
        let value = self.storage.slot(self.next).load(Ordering::Relaxed);
        self.next += 1;
        Some((desc, value))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.desc.elems.len() - self.next;
        (left, Some(left))
    }
}

impl ExactSizeIterator for CounterIter<'_> {}

/// The values of a set at one instant.
#[derive(Debug, Clone)]
pub struct Snapshot {
    desc: &'static SetDesc,
    values: Box<[u64]>,
    taken: Instant,
}

/// One counter as seen by [`Snapshot::since`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    pub desc: &'static CounterDesc,
    /// Value in the later snapshot.
    pub value: u64,
    /// Growth since the earlier snapshot for a counter; `None` for a
    /// gauge, whose current value is what matters.
    pub delta: Option<u64>,
}

/// What changed between two snapshots of the same set.
#[derive(Debug, Clone)]
pub struct Delta {
    pub elapsed: Duration,
    pub readings: Vec<Reading>,
}

impl Snapshot {
    pub fn desc(&self) -> &'static SetDesc {
        self.desc
    }

    pub fn taken(&self) -> Instant {
        self.taken
    }

    pub fn values(&self) -> &[u64] {
        &self.values
    }

    /// Value of the counter called `name`.
    pub fn get(&self, name: &str) -> Option<u64> {
        self.desc.position(name).map(|i| self.values[i])
    }

    /// Every counter with its value, in declaration order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&'static CounterDesc, u64)> + '_ {
        self.desc.elems.iter().zip(self.values.iter().copied())
    }

    /// Compare against an earlier snapshot of the same set: counters
    /// report how much they grew, gauges just their current value. A
    /// counter that went backwards, as after a restart on the same
    /// table, reports no growth rather than a wrapped figure.
    ///
    /// Panics when the snapshots describe different sets.
    pub fn since(&self, earlier: &Snapshot) -> Delta {
        assert!(
            self.desc.name == earlier.desc.name && self.values.len() == earlier.values.len(),
            "snapshots of different counter sets ({} vs {})",
            self.desc.name,
            earlier.desc.name
        );
        let readings = self
            .iter()
            .zip(earlier.values.iter())
            .map(|((desc, value), &before)| Reading {
                desc,
                value,
                delta: match desc.kind {
                    CounterKind::Counter => Some(value.saturating_sub(before)),
                    CounterKind::Gauge => None,
                },
            })
            .collect();
        Delta {
            elapsed: self.taken.saturating_duration_since(earlier.taken),
            readings,
        }
    }

    /// A fixed-width table of name, value and oneliner for every counter
    /// at or below `verbosity`, one per line in declaration order.
    pub fn render_text(&self, verbosity: Level) -> String {
        let width = self
            .desc
            .elems
            .iter()
            .filter(|d| d.level <= verbosity)
            .map(|d| d.name.len())
            .max()
            .unwrap_or(0);
        let mut out = String::new();
        for (desc, value) in self.iter().filter(|(d, _)| d.level <= verbosity) {
            let value = match desc.format {
                Format::Bytes => human_bytes(value),
                _ => value.to_string(),
            };
            writeln!(out, "{:<width$} {value:>12}  {}", desc.name, desc.oneliner).unwrap();
        }
        out
    }
}

/// Serializes as the description with a `value` in every element.
impl Serialize for Snapshot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.desc.serialize_with(Some(&self.values), serializer)
    }
}

/// Render a byte count with a binary unit suffix.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["K", "M", "G", "T", "P", "E"];
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1}{}", UNITS[unit])
}

/// A monotonically increasing slot.
#[repr(transparent)]
#[derive(Debug)]
pub struct Counter(AtomicU64);

impl Counter {
    #[doc(hidden)]
    pub fn from_atomic(slot: &AtomicU64) -> &Self {
        // SAFETY: repr(transparent) over AtomicU64.
        unsafe { &*(slot as *const AtomicU64 as *const Counter) }
    }

    pub fn inc(&self) {
        self.add(1);
    }

    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A slot that moves in both directions.
#[repr(transparent)]
#[derive(Debug)]
pub struct Gauge(AtomicU64);

impl Gauge {
    #[doc(hidden)]
    pub fn from_atomic(slot: &AtomicU64) -> &Self {
        // SAFETY: repr(transparent) over AtomicU64.
        unsafe { &*(slot as *const AtomicU64 as *const Gauge) }
    }

    pub fn inc(&self) {
        self.add(1);
    }

    pub fn dec(&self) {
        self.sub(1);
    }

    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    pub fn sub(&self, n: u64) {
        self.0.fetch_sub(n, Ordering::Relaxed);
    }

    pub fn set(&self, value: u64) {
        self.0.store(value, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Caller-provided memory for a counter table.
#[derive(Debug, Clone, Copy)]
pub struct CounterArea {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: the area is only ever accessed through atomics, and the
// constructor's contract makes the memory valid for as long as any set
// built on it exists.
unsafe impl Send for CounterArea {}
unsafe impl Sync for CounterArea {}

impl CounterArea {
    /// Wrap `len` bytes at `ptr`.
    ///
    /// # Safety
    ///
    /// The memory must be readable and writable for the whole lifetime of
    /// any counter set built on it, must not be freed or moved while such a
    /// set exists, and must not be written by anyone else. Alignment and
    /// size are checked when a set is built on the area, not here.
    pub unsafe fn new(ptr: NonNull<u8>, len: usize) -> Self {
        Self { ptr, len }
    }

    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterAreaError {
    #[error("counter area is not {SLOT_SIZE}-byte aligned")]
    Misaligned,
    #[error("counter area holds {got} bytes but the table needs {need}")]
    TooSmall { need: usize, got: usize },
}

/// The slots backing a counter set: a private allocation or the
/// caller's memory, addressed the same way either way.
pub struct CounterStorage {
    base: NonNull<AtomicU64>,
    count: usize,
    /// Backing allocation for a private table; `None` when the table is
    /// the caller's.
    owned: Option<Box<[AtomicU64]>>,
}

// SAFETY: slots are reached only through `&AtomicU64`; `base` stays valid
// because `owned` holds the allocation or the `CounterArea` contract does.
unsafe impl Send for CounterStorage {}
unsafe impl Sync for CounterStorage {}

impl std::fmt::Debug for CounterStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CounterStorage")
            .field(
                "kind",
                if self.is_external() {
                    &"external"
                } else {
                    &"local"
                },
            )
            .field("base", &self.base)
            .field("count", &self.count)
            .finish()
    }
}

impl CounterStorage {
    /// Allocate `count` zeroed slots.
    pub fn local(count: usize) -> Self {
        let owned: Box<[AtomicU64]> = (0..count).map(|_| AtomicU64::new(0)).collect();
        // A boxed slice never moves its heap allocation, so the pointer
        // stays valid for as long as `owned` is held.
        let base = NonNull::new(owned.as_ptr().cast_mut()).unwrap();
        Self {
            base,
            count,
            owned: Some(owned),
        }
    }

    /// Use `count` slots at the start of `area`, zeroing them first.
    pub fn external(area: CounterArea, count: usize) -> Result<Self, CounterAreaError> {
        if !area.as_ptr().cast::<AtomicU64>().is_aligned() {
            return Err(CounterAreaError::Misaligned);
        }
        let need = count * SLOT_SIZE;
        if area.len() < need {
            return Err(CounterAreaError::TooSmall {
                need,
                got: area.len(),
            });
        }
        let base = NonNull::new(area.as_ptr().cast::<AtomicU64>()).unwrap();
        let storage = Self {
            base,
            count,
            owned: None,
        };
        for i in 0..count {
            storage.slot(i).store(0, Ordering::Relaxed);
        }
        Ok(storage)
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn is_external(&self) -> bool {
        self.owned.is_none()
    }

    /// Slot `i`; panics when out of range.
    pub fn slot(&self, i: usize) -> &AtomicU64 {
        assert!(
            i < self.count,
            "counter slot {i} out of range ({})",
            self.count
        );
        // SAFETY: bounds checked above; `base` is valid for `count` slots
        // either because `owned` holds the allocation or by the
        // `CounterArea` contract.
        unsafe { self.base.add(i).as_ref() }
    }
}

/// Declare a counter set as a struct with one typed accessor per slot.
///
/// ```
/// rusty_vessel::rusty_vessel_counters!(DemoCounters {
///     name: "demo",
///     oneliner: "Demo counters",
///     order: 100,
///     docs: "",
///     counters: {
///         c_events: counter, level: info,
///             oneliner: "Events seen",
///             docs: "Number of events processed since start.",
///         g_bytes: gauge, level: diag, format: bytes,
///             oneliner: "Bytes held",
///             docs: "Bytes currently held.",
///     }
/// });
///
/// let counters = DemoCounters::new_local();
/// counters.c_events().inc();
/// counters.g_bytes().set(4096);
/// assert_eq!(DemoCounters::SIZE, 16);
/// ```
///
/// `format` defaults to `integer`. Slot order is declaration order, and
/// the struct exposes `COUNT`, `SIZE`, the static [`SetDesc`] as `DESC`,
/// and a process-lifetime `json()` whose address is stable, as varnishd's
/// `VRT_VSC_Alloc` requires of the description it is handed. It also
/// implements [`CounterSet`] for tooling that reads sets generically.
#[macro_export]
macro_rules! rusty_vessel_counters {
    ($struct_name:ident {
        name: $name:literal,
        oneliner: $oneliner:literal,
        order: $order:literal,
        docs: $docs:expr,
        counters: {
            $(
                $cname:ident : $kind:ident, level: $level:ident,
                $(format: $format:ident,)?
                oneliner: $coneliner:expr,
                docs: $cdocs:expr,
            )+
        } $(,)?
    }) => { $crate::__macro_support::paste! {
        #[allow(non_camel_case_types, dead_code)]
        #[repr(usize)]
        enum [<__ $struct_name Slot>] { $($cname,)+ }

        #[allow(dead_code)]
        pub struct $struct_name {
            storage: $crate::counters::CounterStorage,
        }

        impl std::fmt::Debug for $struct_name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($struct_name))
                    .field("storage", &self.storage)
                    .finish()
            }
        }

        // A set declares its whole surface up front; a consumer that
        // reads it only through the trait leaves the accessors unused.
        #[allow(dead_code)]
        impl $struct_name {
            pub const DESC: $crate::counters::SetDesc = $crate::counters::SetDesc {
                name: $name,
                oneliner: $oneliner,
                order: $order,
                docs: $docs,
                elems: &[
                    $(
                        $crate::counters::CounterDesc {
                            name: stringify!($cname),
                            kind: $crate::__rusty_vessel_counter_kind!($kind),
                            level: $crate::__rusty_vessel_counter_level!($level),
                            format: $crate::__rusty_vessel_counter_format!($($format)?),
                            oneliner: $coneliner,
                            docs: $cdocs,
                        },
                    )+
                ],
            };

            /// Number of slots in the table.
            pub const COUNT: usize = Self::DESC.elems.len();

            /// Bytes the table occupies.
            pub const SIZE: usize = Self::DESC.size();

            /// A set backed by memory of its own.
            pub fn new_local() -> Self {
                Self {
                    storage: $crate::counters::CounterStorage::local(Self::COUNT),
                }
            }

            /// A set backed by the caller's memory, zeroed on entry.
            pub fn new_external(
                area: $crate::counters::CounterArea,
            ) -> Result<Self, $crate::counters::CounterAreaError> {
                Ok(Self {
                    storage: $crate::counters::CounterStorage::external(area, Self::COUNT)?,
                })
            }

            /// The vsctool-compatible JSON description, NUL-terminated,
            /// at a stable address for the life of the process.
            pub fn json() -> &'static std::ffi::CStr {
                static JSON: std::sync::OnceLock<std::ffi::CString> =
                    std::sync::OnceLock::new();
                JSON.get_or_init(|| Self::DESC.json()).as_c_str()
            }

            pub fn storage(&self) -> &$crate::counters::CounterStorage {
                &self.storage
            }

            /// The set's static description.
            pub fn desc(&self) -> &'static $crate::counters::SetDesc {
                &Self::DESC
            }

            $(
                pub fn $cname(&self) -> &$crate::__rusty_vessel_counter_type!($kind) {
                    <$crate::__rusty_vessel_counter_type!($kind)>::from_atomic(
                        self.storage.slot([<__ $struct_name Slot>]::$cname as usize),
                    )
                }
            )+
        }

        impl $crate::counters::CounterSet for $struct_name {
            fn desc(&self) -> &'static $crate::counters::SetDesc {
                &Self::DESC
            }

            fn storage(&self) -> &$crate::counters::CounterStorage {
                &self.storage
            }
        }
    } };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_counter_kind {
    (counter) => {
        $crate::counters::CounterKind::Counter
    };
    (gauge) => {
        $crate::counters::CounterKind::Gauge
    };
    ($other:ident) => {
        compile_error!(concat!("unknown counter kind: ", stringify!($other)))
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_counter_type {
    (counter) => {
        $crate::counters::Counter
    };
    (gauge) => {
        $crate::counters::Gauge
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_counter_level {
    (info) => {
        $crate::counters::Level::Info
    };
    (diag) => {
        $crate::counters::Level::Diag
    };
    (debug) => {
        $crate::counters::Level::Debug
    };
    ($other:ident) => {
        compile_error!(concat!("unknown counter level: ", stringify!($other)))
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_counter_format {
    () => {
        $crate::counters::Format::Integer
    };
    (integer) => {
        $crate::counters::Format::Integer
    };
    (bytes) => {
        $crate::counters::Format::Bytes
    };
    (bitmap) => {
        $crate::counters::Format::Bitmap
    };
    (boolean) => {
        $crate::counters::Format::Boolean
    };
    (duration) => {
        $crate::counters::Format::Duration
    };
    ($other:ident) => {
        compile_error!(concat!("unknown counter format: ", stringify!($other)))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    rusty_vessel_counters!(TestCounters {
        name: "test",
        oneliner: "Test counters",
        order: 100,
        docs: "Set-level docs.",
        counters: {
            c_first: counter, level: info,
                oneliner: "First counter",
                docs: "Line one.\nLine two with \"quotes\".",
            g_second: gauge, level: diag, format: bytes,
                oneliner: "Second gauge",
                docs: "Bytes held.",
            c_third: counter, level: debug, format: duration,
                oneliner: "Third",
                docs: "",
        }
    });

    #[test]
    fn layout_constants() {
        assert_eq!(TestCounters::COUNT, 3);
        assert_eq!(TestCounters::SIZE, 24);
        assert_eq!(TestCounters::DESC.elems[1].name, "g_second");
        assert_eq!(TestCounters::DESC.elems[2].format, Format::Duration);
        assert_eq!(TestCounters::DESC.elems[0].format, Format::Integer);
    }

    #[test]
    fn json_snapshot() {
        insta::assert_snapshot!(TestCounters::json().to_str().unwrap());
    }

    #[test]
    fn json_round_trips_with_vsctool_shape() {
        let json = TestCounters::json();
        // Stable address across calls, as varnishd keys its doc segment on it.
        assert_eq!(json.as_ptr(), TestCounters::json().as_ptr());
        assert_eq!(json.to_bytes_with_nul().len(), json.to_bytes().len() + 1);

        let v: serde_json::Value = serde_json::from_str(json.to_str().unwrap()).unwrap();
        assert_eq!(v["version"], "1");
        assert_eq!(v["name"], "test");
        assert_eq!(v["oneliner"], "Test counters");
        assert_eq!(v["order"], 100);
        assert_eq!(v["docs"], "Set-level docs.");
        assert_eq!(v["elements"], 3);
        let elems = v["elem"].as_object().unwrap();
        assert_eq!(elems.len(), 3);
        for (i, desc) in TestCounters::DESC.elems.iter().enumerate() {
            let e = &elems[desc.name];
            assert_eq!(e["index"], (i * SLOT_SIZE) as u64);
            assert_eq!(e["name"], desc.name);
            assert_eq!(e["ctype"], "uint64_t");
            assert_eq!(e["type"], desc.kind.as_str());
            assert_eq!(e["level"], desc.level.as_str());
            assert_eq!(e["format"], desc.format.as_str());
            assert_eq!(e["oneliner"], desc.oneliner);
            assert_eq!(e["docs"], desc.docs);
            assert!(["info", "diag", "debug"].contains(&e["level"].as_str().unwrap()));
        }
    }

    #[test]
    fn counter_set_reads_generically() {
        let c = TestCounters::new_local();
        c.c_first().add(3);
        c.g_second().set(1536);
        let set: &dyn CounterSet = &c;

        assert_eq!(set.value(0), 3);
        assert_eq!(set.get("g_second"), Some(1536));
        assert_eq!(set.get("nope"), None);

        let all: Vec<_> = set.iter().collect();
        assert_eq!(set.iter().len(), 3);
        assert_eq!(all[0].0.name, "c_first");
        assert_eq!(all[0].1, 3);
        assert_eq!(all[1].1, 1536);
        assert_eq!(all[2].1, 0);

        let snap = set.snapshot();
        assert_eq!(snap.values(), &[3, 1536, 0]);
        assert_eq!(snap.get("c_first"), Some(3));
        assert_eq!(snap.iter().len(), 3);
        assert_eq!(snap.desc().name, "test");
    }

    #[test]
    fn snapshot_since_reports_growth_for_counters_only() {
        let c = TestCounters::new_local();
        c.c_first().add(10);
        c.g_second().set(100);
        let before = c.snapshot();
        c.c_first().add(5);
        c.g_second().set(70);
        c.c_third().inc();
        let after = c.snapshot();

        let delta = after.since(&before);
        assert_eq!(delta.readings.len(), 3);
        assert_eq!(delta.readings[0].value, 15);
        assert_eq!(delta.readings[0].delta, Some(5));
        assert_eq!(delta.readings[1].value, 70);
        assert_eq!(delta.readings[1].delta, None);
        assert_eq!(delta.readings[2].delta, Some(1));
        // A counter that went backwards reports no growth.
        assert_eq!(before.since(&after).readings[0].delta, Some(0));
    }

    rusty_vessel_counters!(OtherCounters {
        name: "other",
        oneliner: "Other",
        order: 101,
        docs: "",
        counters: {
            c_x: counter, level: info, oneliner: "x", docs: "",
            c_y: counter, level: info, oneliner: "y", docs: "",
            c_z: counter, level: info, oneliner: "z", docs: "",
        }
    });

    #[test]
    #[should_panic(expected = "different counter sets")]
    fn snapshot_since_rejects_another_set() {
        let a = TestCounters::new_local().snapshot();
        let b = OtherCounters::new_local().snapshot();
        let _ = a.since(&b);
    }

    #[test]
    fn render_text_filters_by_verbosity_and_formats_bytes() {
        let c = TestCounters::new_local();
        c.c_first().add(42);
        c.g_second().set(1536);
        let snap = c.snapshot();

        let info = snap.render_text(Level::Info);
        assert_eq!(info.lines().count(), 1);
        assert!(info.starts_with("c_first "));
        assert!(info.contains("42  First counter"));

        let diag = snap.render_text(Level::Diag);
        assert_eq!(diag.lines().count(), 2);
        assert!(diag.contains("1.5K  Second gauge"));

        assert_eq!(snap.render_text(Level::Debug).lines().count(), 3);
        assert_eq!(human_bytes(0), "0B");
        assert_eq!(human_bytes(1023), "1023B");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0M");
    }

    #[test]
    fn snapshot_serializes_description_with_values() {
        let c = TestCounters::new_local();
        c.c_first().add(7);
        let snap = c.snapshot();
        let text = serde_json::to_string(&snap).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["name"], "test");
        assert_eq!(v["elem"]["c_first"]["value"], 7);
        assert_eq!(v["elem"]["g_second"]["value"], 0);
        assert_eq!(v["elem"]["c_first"]["index"], 0);
        // The description alone carries no values.
        let d: serde_json::Value =
            serde_json::from_str(TestCounters::json().to_str().unwrap()).unwrap();
        assert!(d["elem"]["c_first"].get("value").is_none());
    }

    #[test]
    fn local_storage_counts() {
        let c = TestCounters::new_local();
        assert!(!c.storage().is_external());
        c.c_first().inc();
        c.c_first().add(2);
        c.g_second().set(10);
        c.g_second().dec();
        c.g_second().add(5);
        c.g_second().sub(4);
        assert_eq!(c.c_first().get(), 3);
        assert_eq!(c.g_second().get(), 10);
        assert_eq!(c.c_third().get(), 0);
    }

    #[test]
    fn external_storage_writes_through() {
        let mut buf = [0xffu64; 4];
        let area = unsafe {
            CounterArea::new(
                NonNull::new(buf.as_mut_ptr().cast::<u8>()).unwrap(),
                size_of_val(&buf),
            )
        };
        let c = TestCounters::new_external(area).unwrap();
        assert!(c.storage().is_external());
        // Attach zeroes the table but leaves the surplus alone.
        assert_eq!(c.c_first().get(), 0);
        c.c_first().inc();
        c.g_second().set(7);
        drop(c);
        assert_eq!(buf, [1, 7, 0, 0xff]);
    }

    #[test]
    fn external_storage_rejects_short_area() {
        let mut buf = [0u64; 2];
        let area = unsafe {
            CounterArea::new(
                NonNull::new(buf.as_mut_ptr().cast::<u8>()).unwrap(),
                size_of_val(&buf),
            )
        };
        assert_eq!(
            TestCounters::new_external(area).err(),
            Some(CounterAreaError::TooSmall { need: 24, got: 16 })
        );
    }

    #[test]
    fn external_storage_rejects_misaligned_area() {
        let mut buf = [0u64; 4];
        let area = unsafe {
            CounterArea::new(
                NonNull::new(buf.as_mut_ptr().cast::<u8>().add(4)).unwrap(),
                size_of_val(&buf) - 4,
            )
        };
        assert_eq!(
            TestCounters::new_external(area).err(),
            Some(CounterAreaError::Misaligned)
        );
    }
}
