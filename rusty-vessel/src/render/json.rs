// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! JSON rendering, the [`RenderFormat::Json`](super::RenderFormat::Json)
//! counterpart of the text lines: one JSON text a line.
//!
//! - A transaction is an object of its header, `xid`, `level`, `time`,
//!   and `parent`, `past`, `source` and `matched` where they apply, and
//!   its `records`, in log order. `parent` is the xid of the transaction
//!   it is linked from. `matched` marks the transaction a query matched,
//!   with context or without. A tree, as a match with context is, is one
//!   array of its transactions, parents before children.
//! - A record is an object of its `record` type, its `delta` from the
//!   transaction's start, `truncated` when it lost data, and its fields:
//!   a text record's text as `text`, the fields of any other as `fields`,
//!   named as the schema names them. An optional field that is absent is
//!   left out.
//! - A channel record is an object of its `channel`, or the `xid` of a
//!   channel view, its `time`, `past` and `source` where they apply, and
//!   the record as above, without the delta.
//! - A notice is an object of the `notice` the text renders, its `time`,
//!   and the `source` it is about, if any, which the text then leaves
//!   out. A capture note names the capturing session's source in its
//!   text.
//!
//! Each value is written from its typed form in the record, with no
//! intermediate document: integers in decimal, a timestamp field as
//! epoch seconds with microseconds, a float under the precision its
//! schema displays it with, NaN and infinities as `null`, an enum field
//! as its variant's identifier, or its number when no variant has it, an
//! address as text, and a string or text field as a JSON string that
//! reads back to its bytes: in hex where the schema displays the field in
//! hex, and otherwise as its text, a backslash doubled and a byte that is
//! not UTF-8 as `\xNN`, as the text does. The times of the log itself, a
//! transaction's start, a record's delta from it and a channel record's
//! time, are seconds with milliseconds, as the log keeps them, and so is
//! a notice's time.

use std::fmt;
use std::io::{self, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::client::ChannelRecord;
use crate::node::{Record, VisitItem};
use crate::protocol::{FieldDescriptor, FieldType, Specifier};
use crate::query::{CompiledQuery, TxnCtx};

/// Write the transaction of `v` as one JSON object, with only the
/// records `filter` matches. `parent` is left out when it has none,
/// `past` and `source` when false or `None`, and `matched` when `v` is
/// not the transaction its query matched.
pub(crate) fn visit<W: Write>(
    w: &mut W,
    v: &VisitItem<'_>,
    past: bool,
    source: Option<u64>,
    filter: Option<&CompiledQuery>,
) -> io::Result<()> {
    let anchor = v.anchor();
    write!(w, "{{\"xid\":{},\"level\":{}", v.xid().get(), v.level())?;
    if let Some(parent) = v.as_view().parent_xid() {
        write!(w, ",\"parent\":{}", parent.get())?;
    }
    w.write_all(b",\"time\":")?;
    millis(w, epoch_millis(anchor))?;
    if past {
        w.write_all(b",\"past\":true")?;
    }
    if let Some(source) = source {
        write!(w, ",\"source\":{source}")?;
    }
    if v.matched() {
        w.write_all(b",\"matched\":true")?;
    }
    w.write_all(b",\"records\":[")?;
    let filter = filter.map(|f| (f, TxnCtx::of_chain(v.as_view())));
    let mut first = true;
    for record in v.records() {
        if filter.is_some_and(|(f, txn)| !f.matches_record(&record, txn)) {
            continue;
        }
        if !first {
            w.write_all(b",")?;
        }
        first = false;
        w.write_all(b"{\"record\":")?;
        string(w, record.meta.name())?;
        w.write_all(b",\"delta\":")?;
        // A record before the start, as clocks skew, is at its start.
        let delta = record.timestamp.duration_since(anchor).unwrap_or_default();
        millis(w, i64::try_from(delta.as_millis()).unwrap_or(i64::MAX))?;
        body(w, &record)?;
        w.write_all(b"}")?;
    }
    w.write_all(b"]}")
}

/// Write the channel record `record` as one JSON object. `past` and
/// `source` are left out when false or `None`.
pub(crate) fn channel_record<W: Write>(
    w: &mut W,
    record: &ChannelRecord,
    past: bool,
    source: Option<u64>,
) -> io::Result<()> {
    match record.name() {
        Some(name) => {
            w.write_all(b"{\"channel\":")?;
            display(w, name)?;
        }
        None => write!(w, "{{\"xid\":{}", record.xid().get())?,
    }
    w.write_all(b",\"time\":")?;
    millis(w, epoch_millis(record.timestamp()))?;
    if past {
        w.write_all(b",\"past\":true")?;
    }
    if let Some(source) = source {
        write!(w, ",\"source\":{source}")?;
    }
    w.write_all(b",\"record\":")?;
    string(w, record.meta().name())?;
    body(w, &record.as_record())?;
    w.write_all(b"}")
}

/// Write a notice saying `body` at `time` as one JSON object, `source`
/// naming the source it is about, if any.
pub(crate) fn notice<W: Write>(
    w: &mut W,
    time: SystemTime,
    source: Option<u64>,
    body: &str,
) -> io::Result<()> {
    w.write_all(b"{\"notice\":")?;
    string(w, body)?;
    w.write_all(b",\"time\":")?;
    millis(w, epoch_millis(time))?;
    if let Some(source) = source {
        write!(w, ",\"source\":{source}")?;
    }
    w.write_all(b"}")
}

/// Write what a record object has after its type: whether it was
/// truncated, and its text or its fields.
fn body<W: Write>(w: &mut W, record: &Record<'_>) -> io::Result<()> {
    let data = record.data;
    if record.truncated() {
        w.write_all(b",\"truncated\":true")?;
    }
    match record.meta.fields() {
        [] => Ok(()),
        [fd] if fd.field_type == FieldType::Text => {
            w.write_all(b",\"text\":")?;
            value(w, fd, data)
        }
        fields => {
            w.write_all(b",\"fields\":{")?;
            let mut first = true;
            for fd in fields {
                if !fd.is_present(data).unwrap_or(false) {
                    continue;
                }
                if !first {
                    w.write_all(b",")?;
                }
                first = false;
                string(w, &fd.name)?;
                w.write_all(b":")?;
                value(w, fd, data)?;
            }
            w.write_all(b"}")
        }
    }
}

/// Write the value of the field `fd` of `data`, `null` when it cannot be
/// read.
fn value<W: Write>(w: &mut W, fd: &FieldDescriptor, data: &[u8]) -> io::Result<()> {
    match &fd.field_type {
        FieldType::U8 => number(w, fd.read_u8(data)),
        FieldType::U16 => number(w, fd.read_u16(data)),
        FieldType::U32 => number(w, fd.read_u32(data)),
        FieldType::U64 => number(w, fd.read_u64(data)),
        FieldType::I8 => number(w, fd.read_i8(data)),
        FieldType::I16 => number(w, fd.read_i16(data)),
        FieldType::I32 => number(w, fd.read_i32(data)),
        FieldType::I64 => number(w, fd.read_i64(data)),
        FieldType::F32 => float(
            w,
            fd.read_f32(data).ok().filter(|f| f.is_finite()),
            precision(fd),
        ),
        FieldType::F64 => float(
            w,
            fd.read_f64(data).ok().filter(|f| f.is_finite()),
            precision(fd),
        ),
        FieldType::Timestamp => match fd.read_ts(data) {
            Ok(us) => micros(w, us),
            Err(_) => null(w),
        },
        FieldType::Str => match fd.read_str(data) {
            Ok(bytes) => byte_value(w, fd, bytes),
            Err(_) => null(w),
        },
        FieldType::Text => match fd.read_text_full(data) {
            Ok(bytes) => byte_value(w, fd, bytes),
            Err(_) => null(w),
        },
        FieldType::Enum(variants) => match fd.read_u8(data) {
            Ok(raw) => match variants.get(usize::from(raw)) {
                Some(variant) => string(w, variant),
                None => write!(w, "{raw}"),
            },
            Err(_) => null(w),
        },
        FieldType::IpAddr => match fd.read_ip(data) {
            Ok(ip) => display(w, &ip),
            Err(_) => null(w),
        },
    }
}

/// The precision the schema displays a float field with, if it gives one.
fn precision(fd: &FieldDescriptor) -> Option<usize> {
    match fd.default_spec {
        Some(Specifier::Precision(n)) => Some(usize::from(n)),
        _ => None,
    }
}

fn null<W: Write>(w: &mut W) -> io::Result<()> {
    w.write_all(b"null")
}

fn number<W: Write, T: fmt::Display, E>(w: &mut W, n: Result<T, E>) -> io::Result<()> {
    match n {
        Ok(n) => write!(w, "{n}"),
        Err(_) => null(w),
    }
}

/// A finite float, under `precision` if given and as short as it reads
/// back as its own type otherwise; `null` for `None`, as JSON has no NaN
/// or infinity.
fn float<W: Write, F: fmt::Display>(
    w: &mut W,
    f: Option<F>,
    precision: Option<usize>,
) -> io::Result<()> {
    match (f, precision) {
        (Some(f), Some(p)) => write!(w, "{f:.p$}"),
        (Some(f), None) => write!(w, "{f}"),
        (None, _) => null(w),
    }
}

/// `us` epoch microseconds as seconds with six decimals, worked out in
/// integers.
fn micros<W: Write>(w: &mut W, us: i64) -> io::Result<()> {
    let sign = if us < 0 { "-" } else { "" };
    let us = us.unsigned_abs();
    write!(w, "{sign}{}.{:06}", us / 1_000_000, us % 1_000_000)
}

/// `ms` milliseconds as seconds with three decimals, worked out in
/// integers.
fn millis<W: Write>(w: &mut W, ms: i64) -> io::Result<()> {
    let sign = if ms < 0 { "-" } else { "" };
    let ms = ms.unsigned_abs();
    write!(w, "{sign}{}.{:03}", ms / 1_000, ms % 1_000)
}

/// `t` as epoch milliseconds.
fn epoch_millis(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_millis()).map_or(i64::MIN, |ms| -ms),
    }
}

/// The bytes `bytes` of the field `fd` as a JSON string that reads back
/// to them: in hex when the schema displays the field in hex, and as
/// their text otherwise.
fn byte_value<W: Write>(w: &mut W, fd: &FieldDescriptor, bytes: &[u8]) -> io::Result<()> {
    w.write_all(b"\"")?;
    match fd.default_spec {
        Some(Specifier::Hex) => bytes.iter().try_for_each(|b| write!(w, "{b:02x}"))?,
        Some(Specifier::HexUpper) => bytes.iter().try_for_each(|b| write!(w, "{b:02X}"))?,
        _ => bytes_as_text(w, bytes)?,
    }
    w.write_all(b"\"")
}

/// Write `bytes` as the text of a JSON string, a backslash doubled and a
/// byte that is not UTF-8 as `\xNN`, as the text does.
fn bytes_as_text<W: Write>(w: &mut W, bytes: &[u8]) -> io::Result<()> {
    for chunk in bytes.utf8_chunks() {
        // With every backslash doubled, a lone `\x` is only ever a byte.
        for (i, part) in chunk.valid().split('\\').enumerate() {
            if i > 0 {
                w.write_all(br"\\\\")?;
            }
            escape(w, part.as_bytes())?;
        }
        for b in chunk.invalid() {
            write!(w, r"\\x{b:02x}")?;
        }
    }
    Ok(())
}

/// `s` as a JSON string.
fn string<W: Write>(w: &mut W, s: &str) -> io::Result<()> {
    w.write_all(b"\"")?;
    escape(w, s.as_bytes())?;
    w.write_all(b"\"")
}

/// `v`'s display as a JSON string, escaped as it is written.
fn display<W: Write>(w: &mut W, v: &dyn fmt::Display) -> io::Result<()> {
    struct Escaping<'a, W: Write> {
        w: &'a mut W,
        error: io::Result<()>,
    }

    impl<W: Write> fmt::Write for Escaping<'_, W> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            escape(self.w, s.as_bytes()).map_err(|e| {
                self.error = Err(e);
                fmt::Error
            })
        }
    }

    w.write_all(b"\"")?;
    let mut escaping = Escaping {
        w: &mut *w,
        error: Ok(()),
    };
    if fmt::write(&mut escaping, format_args!("{v}")).is_err() {
        escaping.error?;
        return Err(io::Error::other("a value failed to format"));
    }
    w.write_all(b"\"")
}

/// Write `s`, UTF-8, escaped for a JSON string: the quote, the backslash
/// and the control characters, in runs of what needs no escape.
fn escape<W: Write>(w: &mut W, s: &[u8]) -> io::Result<()> {
    let mut run = 0;
    for (i, &b) in s.iter().enumerate() {
        let escaped: &[u8] = match b {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x00..=0x1f => b"",
            _ => continue,
        };
        w.write_all(&s[run..i])?;
        if escaped.is_empty() {
            write!(w, "\\u{b:04x}")?;
        } else {
            w.write_all(escaped)?;
        }
        run = i + 1;
    }
    w.write_all(&s[run..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{RecordId, Xid};
    use crate::node::local::LocalStore;
    use crate::node::walk_tree;
    use crate::node::{RecordMeta, fixed_area_size, parse_format};
    use crate::registry::{RecordSpec, RecordTypeRegistry};
    use std::time::Duration;

    fn json(write: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> String {
        let mut buf = Vec::new();
        write(&mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn strings_escape_quotes_backslashes_and_controls() {
        let s = json(|w| string(w, "a\"b\\c\nd\te\u{1}f\u{e6}"));
        assert_eq!(s, "\"a\\\"b\\\\c\\nd\\te\\u0001f\u{e6}\"");
        let parsed: String = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed, "a\"b\\c\nd\te\u{1}f\u{e6}");
    }

    #[test]
    fn times_are_seconds_with_the_resolution_they_have() {
        assert_eq!(
            json(|w| micros(w, 1_700_000_000_789_123)),
            "1700000000.789123"
        );
        assert_eq!(json(|w| micros(w, 5)), "0.000005");
        assert_eq!(json(|w| micros(w, -1_500_000)), "-1.500000");
        assert_eq!(json(|w| millis(w, 1_700_000_000_789)), "1700000000.789");
        assert_eq!(json(|w| millis(w, -1_500)), "-1.500");
        let t = UNIX_EPOCH + Duration::from_millis(42_001);
        assert_eq!(epoch_millis(t), 42_001);
        assert_eq!(epoch_millis(UNIX_EPOCH - Duration::from_millis(3)), -3);
    }

    /// A payload for `format`, each field given by `set` at its offset; a
    /// `%s` field's value goes into the variable area after the fixed one.
    fn payload(format: &str, set: impl Fn(&FieldDescriptor) -> Option<Vec<u8>>) -> Vec<u8> {
        let fields = parse_format(format).unwrap();
        let fixed = fixed_area_size(&fields);
        let mut data = vec![0u8; fixed];
        for fd in &fields {
            let Some(bytes) = set(fd) else {
                continue;
            };
            let at = fd.offset as usize;
            if fd.field_type == FieldType::Str {
                let var = data.len() as u16;
                data[at..at + 2].copy_from_slice(&var.to_le_bytes());
                data.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
                data.extend_from_slice(&bytes);
            } else {
                data[at..at + bytes.len()].copy_from_slice(&bytes);
            }
        }
        data
    }

    #[test]
    fn floats_take_their_precision_read_back_short_and_json_has_no_nan() {
        let format = "%f32:short %f32:fixed %f64:wide %f64:nan %f32:inf";
        let mut fields = parse_format(format).unwrap();
        fields[1].default_spec = Some(Specifier::Precision(3));
        fields[4].default_spec = Some(Specifier::Precision(3));
        let data = payload(format, |fd| {
            Some(match fd.name.as_str() {
                "short" | "fixed" => 0.1f32.to_le_bytes().to_vec(),
                "wide" => 0.25f64.to_le_bytes().to_vec(),
                "nan" => f64::NAN.to_le_bytes().to_vec(),
                "inf" => f32::INFINITY.to_le_bytes().to_vec(),
                _ => return None,
            })
        });
        let values: Vec<String> = fields
            .iter()
            .map(|fd| json(|w| value(w, fd, &data)))
            .collect();
        assert_eq!(values, ["0.1", "0.100", "0.25", "null", "null"]);
        assert_eq!(json(|w| value(w, &fields[2], &[])), "null");
    }

    #[test]
    fn bytes_read_back_as_their_text_or_in_hex() {
        let format = "%s:raw %s:digest %s:upper";
        let mut fields = parse_format(format).unwrap();
        fields[1].default_spec = Some(Specifier::Hex);
        fields[2].default_spec = Some(Specifier::HexUpper);
        let data = payload(format, |fd| {
            Some(match fd.name.as_str() {
                // The text `\x80`, a quote, a newline, valid UTF-8, then
                // two bytes that are not.
                "raw" => b"a\\x80\"\n\xde\xad\xbe\xef".to_vec(),
                _ => vec![0xde, 0xad, 0xbe, 0xef],
            })
        });
        let values: Vec<String> = fields
            .iter()
            .map(|fd| serde_json::from_str(&json(|w| value(w, fd, &data))).unwrap())
            .collect();
        assert_eq!(
            values,
            ["a\\\\x80\"\n\u{7ad}\\xbe\\xef", "deadbeef", "DEADBEEF"]
        );
    }

    #[test]
    fn a_transaction_is_one_object_of_its_header_and_records() {
        let store = LocalStore::new(32768, 4096);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let format = "%u32:count %i64:skew %f64:ratio %ts:when %enum(ok,warn):sev \
                      %ip:addr %s:name %u16?:opt";
        let mixed = registry
            .register(RecordSpec::new("mixed").format(format))
            .unwrap()
            .id();
        let text = registry
            .register(RecordSpec::new("note").format("%t:t"))
            .unwrap()
            .id();
        let data = payload(format, |fd| {
            Some(match fd.name.as_str() {
                "count" => 7u32.to_le_bytes().to_vec(),
                "skew" => (-3i64).to_le_bytes().to_vec(),
                "ratio" => 0.5f64.to_le_bytes().to_vec(),
                "when" => 1_700_000_000_789_123i64.to_le_bytes().to_vec(),
                "sev" => vec![1],
                "addr" => std::net::Ipv4Addr::new(127, 0, 0, 1)
                    .to_ipv6_mapped()
                    .octets()
                    .to_vec(),
                "name" => b"x\"y".to_vec(),
                _ => return None,
            })
        });

        let xid = Xid::new(42).unwrap();
        let mut node = store.new_node(xid, 1).unwrap();
        node.add_record(mixed, &data).unwrap();
        // A text record: the truncation byte, the prefix and delimiter
        // lengths, then the text.
        let mut note = vec![0u8, 4, 2];
        note.extend_from_slice(b"Host: example.com");
        node.add_record(text, &note).unwrap();
        let tree = node.into_tree_node();

        let mut walker = walk_tree(0, tree.as_view().as_dyn(), Some(xid));
        let v = walker.next().expect("one visit");
        let s = json(|w| visit(w, &v, true, Some(3), None));
        let parsed: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed["xid"], 42);
        assert_eq!(parsed["level"], 1);
        assert!(parsed["time"].is_number());
        assert_eq!(parsed["past"], true);
        assert_eq!(parsed["source"], 3);
        assert_eq!(parsed["matched"], true);
        let records = parsed["records"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["record"], "mixed");
        assert!(records[0]["delta"].is_number());
        assert_eq!(
            records[0]["fields"],
            serde_json::json!({
                "count": 7, "skew": -3, "ratio": 0.5,
                "when": 1_700_000_000.789_123, "sev": "warn",
                "addr": "127.0.0.1", "name": "x\"y",
            })
        );
        assert!(records[0].get("truncated").is_none());
        assert_eq!(records[1]["record"], "note");
        assert_eq!(records[1]["text"], "Host: example.com");
        assert!(records[1].get("fields").is_none());

        // Header fields that do not apply are left out.
        let mut walker = walk_tree(0, tree.as_view().as_dyn(), None);
        let v = walker.next().expect("one visit");
        let s = json(|w| visit(w, &v, false, None, None));
        let parsed: serde_json::Value = serde_json::from_str(&s).unwrap();
        for absent in ["past", "source", "matched", "parent"] {
            assert!(parsed.get(absent).is_none(), "{absent} in {s}");
        }
    }

    #[test]
    fn an_enum_value_no_variant_has_is_its_number() {
        let fields = parse_format("%enum(ok,warn):sev").unwrap();
        assert_eq!(json(|w| value(w, &fields[0], &[1])), "\"warn\"");
        assert_eq!(json(|w| value(w, &fields[0], &[7])), "7");
    }

    #[test]
    fn a_truncated_record_says_so() {
        let fields = parse_format("%t:t").unwrap();
        let display_segments = crate::node::default_display_segments(&fields);
        let meta = RecordMeta::from_schema(crate::protocol::RecordSchema {
            id: RecordId::new(9).unwrap(),
            name: "Cut".into(),
            doc: None,
            format: Some("%t:t".into()),
            fields,
            display: None,
            display_segments,
            once: false,
            unlisted: false,
            internal: false,
        });
        let data = [1u8, 0, 0, b'a'];
        let record = Record {
            id: meta.id(),
            length: data.len() as u16,
            timestamp: UNIX_EPOCH,
            data: &data,
            meta: &meta,
        };
        assert_eq!(
            json(|w| body(w, &record)),
            ",\"truncated\":true,\"text\":\"a\""
        );
    }

    #[test]
    fn a_notice_is_its_text_time_and_source() {
        let t = UNIX_EPOCH + Duration::from_millis(3_000);
        assert_eq!(
            json(|w| notice(w, t, None, "dropped 2 transaction(s)")),
            "{\"notice\":\"dropped 2 transaction(s)\",\"time\":3.000}"
        );
        assert_eq!(
            json(|w| notice(w, t, Some(3), "dropped 2 transaction(s)")),
            "{\"notice\":\"dropped 2 transaction(s)\",\"time\":3.000,\"source\":3}"
        );
    }
}
