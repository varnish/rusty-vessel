// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Formatted writes of text (`t`) records, behind the `write_fmt` and
//! `write_fmt_split` methods `rusty_vessel_record!` generates.
//!
//! The text is rendered from `fmt::Arguments` straight into the record's
//! reservation, as the codegen-emitted `_vfmt_ts` renders it with
//! `vsnprintf`: the reservation takes whatever the tail has past the
//! empty-text size, and when that turns out too small for the text it is
//! abandoned and taken again at the exact size, and the text formatted a
//! second time.

use std::fmt;
use std::mem::MaybeUninit;

use super::Channel;
use crate::format::{RecordId, TEXT_HEADER_OFFSET, TEXT_HEADER_SIZE, text_split};
use crate::node::local::{LogTime, NodeError};

/// Write a text record with `prefix` and `delimiter` as given and the
/// value rendered from `args`.
pub fn write_text_fmt(
    channel: &mut Channel,
    id: RecordId,
    now: Option<&mut LogTime>,
    prefix: &[u8],
    delimiter: &[u8],
    args: fmt::Arguments<'_>,
) -> Result<(), NodeError> {
    write(channel, id, now, prefix, delimiter, None, args)
}

/// Write a text record rendered whole from `args`, then split at its
/// first `sep` by [`text_split`].
pub fn write_text_fmt_split(
    channel: &mut Channel,
    id: RecordId,
    now: Option<&mut LogTime>,
    sep: u8,
    args: fmt::Arguments<'_>,
) -> Result<(), NodeError> {
    write(channel, id, now, b"", b"", Some(sep), args)
}

fn write(
    channel: &mut Channel,
    id: RecordId,
    now: Option<&mut LogTime>,
    prefix: &[u8],
    delimiter: &[u8],
    split: Option<u8>,
    args: fmt::Arguments<'_>,
) -> Result<(), NodeError> {
    const HDR: usize = TEXT_HEADER_OFFSET;
    const BODY: usize = TEXT_HEADER_OFFSET + TEXT_HEADER_SIZE;
    // The two lengths are one byte each in the record.
    if prefix.len() > u8::MAX as usize || delimiter.len() > u8::MAX as usize {
        return Err(NodeError::Oversized);
    }
    // Prefix and delimiter are structure, not content: only the value
    // gives way to the budget, and if they alone do not fit the record
    // is not written.
    let min = BODY + prefix.len() + delimiter.len();
    let room = channel
        .record_payload_budget()
        .checked_sub(min)
        .ok_or(NodeError::Oversized)?;

    let mut res = channel.reserve_record_atleast(id, min)?;
    let first = format_into(&mut res.buffer()[min..], room, args);
    let (mut res, text) = if first.len > res.max_size() - min {
        drop(res);
        let mut res = channel.reserve_record(id, min + first.len)?;
        let again = format_into(&mut res.buffer()[min..], first.len, args);
        let text = Formatted {
            len: again.len,
            cut: first.cut || again.cut,
        };
        (res, text)
    } else {
        (res, first)
    };

    let buf = res.buffer();
    let ptr = buf.as_mut_ptr().cast::<u8>();
    // SAFETY: the reservation holds at least `min + text.len` bytes, the
    // text's `text.len` of them initialized by `format_into` from `min`.
    let (p, d) = unsafe {
        ptr.write_bytes(0, HDR);
        if text.cut {
            *ptr |= 1u8;
        }
        ptr.add(BODY)
            .copy_from_nonoverlapping(prefix.as_ptr(), prefix.len());
        ptr.add(BODY + prefix.len())
            .copy_from_nonoverlapping(delimiter.as_ptr(), delimiter.len());
        match split {
            Some(sep) => text_split(std::slice::from_raw_parts(ptr.add(min), text.len), sep),
            None => (prefix.len() as u8, delimiter.len() as u8),
        }
    };
    // SAFETY: as above; `min + text.len` is within the reservation, and
    // every byte of it is now initialized.
    unsafe {
        ptr.add(HDR).write(p);
        ptr.add(HDR + 1).write(d);
        res.commit(min + text.len, now);
    }
    if text.cut {
        channel.note_truncated();
    }
    Ok(())
}

/// What [`format_into`] made of the text: its length as it goes into the
/// record, and whether it was cut to get there.
struct Formatted {
    len: usize,
    cut: bool,
}

/// Render `args` into `buf`, keeping at most `room` bytes of the text.
/// The returned length is what the text takes in the record, which can
/// be more than `buf` holds: only `buf.len()` of those bytes are written,
/// and a caller whose `buf` is shorter formats again into a larger one.
///
/// # Panics
/// When a formatting trait implementation returns an error that the
/// sink did not cause, as `format!` does.
fn format_into(buf: &mut [MaybeUninit<u8>], room: usize, args: fmt::Arguments<'_>) -> Formatted {
    let mut sink = Sink {
        buf,
        room,
        len: 0,
        cut: false,
    };
    if fmt::write(&mut sink, args).is_err() && !sink.cut {
        panic!(
            "a formatting trait implementation returned an error when the underlying stream did not"
        );
    }
    Formatted {
        len: sink.len,
        cut: sink.cut,
    }
}

/// A `fmt::Write` that copies into `buf` and counts the text up to
/// `room` bytes, failing the format once the text runs past it.
struct Sink<'a> {
    buf: &'a mut [MaybeUninit<u8>],
    room: usize,
    len: usize,
    cut: bool,
}

impl fmt::Write for Sink<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let s = s.as_bytes();
        let take = s.len().min(self.room - self.len);
        let copy = take.min(self.buf.len().saturating_sub(self.len));
        if copy > 0 {
            // SAFETY: `self.len + copy <= self.buf.len()`.
            unsafe {
                self.buf
                    .as_mut_ptr()
                    .add(self.len)
                    .cast::<u8>()
                    .copy_from_nonoverlapping(s.as_ptr(), copy);
            }
        }
        self.len += take;
        if take < s.len() {
            self.cut = true;
            return Err(fmt::Error);
        }
        Ok(())
    }
}
