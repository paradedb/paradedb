// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

use std::fmt;
use std::net::Ipv6Addr;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use tantivy::schema::document::{ReferenceValue, ReferenceValueLeaf};
use tantivy::schema::{Facet, Field, OwnedValue, Value};
use tantivy::tokenizer::{PreTokenizedString, Token};
use tantivy::{DateTime, TantivyDocument};

const DEFAULT_RING_CAPACITY: usize = 256 * 1024;
const MIN_RING_CAPACITY: usize = 16 * 1024;
const MAX_REGION_BYTES: usize = 32 * 1024 * 1024;

const LINE: usize = 64;
const REGION_HEADER: usize = LINE;
const RING_HEADER: usize = 3 * LINE;
const WRITE_POS: usize = 0;
const READ_POS: usize = LINE;
const CLOSED: usize = 2 * LINE;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, bytemuck::Zeroable, bytemuck::Pod)]
#[repr(C)]
pub(super) struct ShuffleLayout {
    pub max_participants: usize,
    pub ring_capacity: usize,
}

impl ShuffleLayout {
    pub(super) fn plan(max_participants: usize) -> Self {
        if max_participants < 2 {
            return Self::default();
        }
        std::iter::successors(Some(DEFAULT_RING_CAPACITY), |capacity| Some(capacity / 2))
            .take_while(|&capacity| capacity >= MIN_RING_CAPACITY)
            .map(|ring_capacity| Self {
                max_participants,
                ring_capacity,
            })
            .find(|layout| layout.region_bytes() <= MAX_REGION_BYTES)
            .unwrap_or_default()
    }

    pub(super) fn region_bytes(&self) -> usize {
        if self.ring_capacity == 0 {
            return 0;
        }
        LINE + REGION_HEADER + self.max_participants.pow(2) * (RING_HEADER + self.ring_capacity)
    }
}

#[derive(Copy, Clone)]
pub(super) struct Shuffle {
    base: *mut u8,
    layout: ShuffleLayout,
}

unsafe impl Send for Shuffle {}
unsafe impl Sync for Shuffle {}

impl Shuffle {
    pub(super) unsafe fn init(region: &mut [u8], layout: ShuffleLayout) -> Self {
        let shuffle = unsafe { Self::attach(region, layout) };
        let participants = layout.max_participants;
        unsafe {
            shuffle.base.write_bytes(0, REGION_HEADER);
            for src in 0..participants {
                for dst in 0..participants {
                    shuffle.ring(src, dst).header.write_bytes(0, RING_HEADER);
                }
            }
        }
        shuffle
    }

    pub(super) unsafe fn attach(region: &mut [u8], layout: ShuffleLayout) -> Self {
        assert!(
            layout.ring_capacity.is_power_of_two() && region.len() >= layout.region_bytes(),
            "the shuffle region does not match its layout {layout:?}"
        );
        let offset = region.as_ptr().align_offset(LINE);
        Self {
            base: unsafe { region.as_mut_ptr().add(offset) },
            layout,
        }
    }

    pub(super) fn fits(&self, participants: usize) -> bool {
        participants <= self.layout.max_participants
    }

    pub(super) fn is_aborted(&self) -> bool {
        self.aborted().load(Ordering::Acquire) != 0
    }

    pub(super) fn mark_aborted(&self) {
        self.aborted().store(1, Ordering::Release);
    }

    fn aborted(&self) -> &AtomicU8 {
        unsafe { &*self.base.cast::<AtomicU8>() }
    }

    fn ring(&self, src: usize, dst: usize) -> Ring {
        let ShuffleLayout {
            max_participants,
            ring_capacity,
        } = self.layout;
        debug_assert!(src < max_participants && dst < max_participants);
        let offset = REGION_HEADER + (src * max_participants + dst) * (RING_HEADER + ring_capacity);
        Ring {
            header: unsafe { self.base.add(offset) },
            capacity: ring_capacity,
        }
    }
}

struct Ring {
    header: *mut u8,
    capacity: usize,
}

impl Ring {
    fn write_pos(&self) -> &AtomicU64 {
        unsafe { &*self.header.add(WRITE_POS).cast() }
    }

    fn read_pos(&self) -> &AtomicU64 {
        unsafe { &*self.header.add(READ_POS).cast() }
    }

    fn closed(&self) -> &AtomicU8 {
        unsafe { &*self.header.add(CLOSED).cast() }
    }

    fn data(&self) -> *mut u8 {
        unsafe { self.header.add(RING_HEADER) }
    }

    fn write(&self, bytes: &[u8]) -> usize {
        let written = self.write_pos().load(Ordering::Relaxed);
        let read = self.read_pos().load(Ordering::Acquire);
        let len = bytes.len().min(self.capacity - (written - read) as usize);
        if len == 0 {
            return 0;
        }
        let start = written as usize & (self.capacity - 1);
        let head = len.min(self.capacity - start);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.data().add(start), head);
            std::ptr::copy_nonoverlapping(bytes.as_ptr().add(head), self.data(), len - head);
        }
        self.write_pos()
            .store(written + len as u64, Ordering::Release);
        len
    }

    fn close(&self) {
        self.closed().store(1, Ordering::Release);
    }

    fn read_into(&self, out: &mut Vec<u8>) -> bool {
        let closed = self.closed().load(Ordering::Acquire) != 0;
        let read = self.read_pos().load(Ordering::Relaxed);
        let written = self.write_pos().load(Ordering::Acquire);
        let len = (written - read) as usize;
        if len > 0 {
            let start = read as usize & (self.capacity - 1);
            let head = len.min(self.capacity - start);
            unsafe {
                out.extend_from_slice(std::slice::from_raw_parts(self.data().add(start), head));
                out.extend_from_slice(std::slice::from_raw_parts(self.data(), len - head));
            }
            self.read_pos().store(written, Ordering::Release);
        }
        closed
    }
}

#[derive(Debug)]
pub(super) enum ShuffleError {
    Aborted,
    Corrupt(String),
}

impl fmt::Display for ShuffleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Aborted => write!(
                f,
                "another participant of the index build stopped before it finished"
            ),
            Self::Corrupt(detail) => write!(
                f,
                "internal error: the index build's row shuffle is corrupt: {detail}"
            ),
        }
    }
}

impl std::error::Error for ShuffleError {}

pub(super) struct Outbox {
    shuffle: Shuffle,
    me: usize,
    participants: usize,
    frame: Vec<u8>,
    in_flight: Option<(usize, usize)>,
    closed: bool,
}

impl Outbox {
    pub(super) fn new(shuffle: Shuffle, me: usize, participants: usize) -> Self {
        assert!(me < participants && shuffle.fits(participants));
        Self {
            shuffle,
            me,
            participants,
            frame: Vec::new(),
            in_flight: None,
            closed: false,
        }
    }

    pub(super) fn stage(&mut self, dst: usize, partition: u16, ctid: u64, doc: &TantivyDocument) {
        assert!(self.in_flight.is_none(), "a message is already in flight");
        assert!(
            dst != self.me && dst < self.participants,
            "participant {} cannot ship a row to participant {dst}",
            self.me
        );
        encode_frame(&mut self.frame, partition, ctid, doc);
        self.in_flight = Some((dst, 0));
    }

    pub(super) fn flush(&mut self) -> Result<bool, ShuffleError> {
        let Some((dst, sent)) = self.in_flight else {
            return Ok(true);
        };
        if self.shuffle.is_aborted() {
            return Err(ShuffleError::Aborted);
        }
        let sent = sent + self.shuffle.ring(self.me, dst).write(&self.frame[sent..]);
        let done = sent == self.frame.len();
        self.in_flight = (!done).then_some((dst, sent));
        Ok(done)
    }

    pub(super) fn close(&mut self) {
        assert!(self.in_flight.is_none(), "a message is still in flight");
        for dst in (0..self.participants).filter(|&dst| dst != self.me) {
            self.shuffle.ring(self.me, dst).close();
        }
        self.closed = true;
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because aborting the shuffle is a pure
// atomic store with no Postgres calls and must run during panic unwinding.
impl Drop for Outbox {
    fn drop(&mut self) {
        if !self.closed {
            self.shuffle.mark_aborted();
        }
    }
}

pub(super) struct Routed {
    pub partition: usize,
    pub ctid: u64,
    pub doc: TantivyDocument,
}

pub(super) struct Inbox {
    shuffle: Shuffle,
    me: usize,
    streams: Vec<Stream>,
    cursor: usize,
}

#[derive(Default)]
struct Stream {
    bytes: Vec<u8>,
    taken: usize,
    open: bool,
}

impl Stream {
    fn take(&mut self) -> Result<Option<Routed>, ShuffleError> {
        let rest = &self.bytes[self.taken..];
        let frame = rest
            .first_chunk::<4>()
            .map(|len| 4 + u32::from_le_bytes(*len) as usize)
            .filter(|&len| len <= rest.len());
        match frame {
            Some(len) => {
                let routed = decode_payload(&rest[4..len])?;
                self.taken += len;
                Ok(Some(routed))
            }
            None if !self.open && !rest.is_empty() => Err(ShuffleError::Corrupt(format!(
                "a stream ended {} bytes into a message",
                rest.len()
            ))),
            None => Ok(None),
        }
    }

    fn compact(&mut self) {
        self.bytes.drain(..self.taken);
        self.taken = 0;
    }

    fn is_done(&self) -> bool {
        !self.open && self.taken == self.bytes.len()
    }
}

impl Inbox {
    pub(super) fn new(shuffle: Shuffle, me: usize, participants: usize) -> Self {
        assert!(me < participants && shuffle.fits(participants));
        Self {
            shuffle,
            me,
            streams: (0..participants)
                .map(|src| Stream {
                    open: src != me,
                    ..Default::default()
                })
                .collect(),
            cursor: 0,
        }
    }

    pub(super) fn next(&mut self) -> Result<Option<Routed>, ShuffleError> {
        if self.shuffle.is_aborted() {
            return Err(ShuffleError::Aborted);
        }
        for _ in 0..self.streams.len() {
            let src = self.cursor;
            self.cursor = (src + 1) % self.streams.len();
            let stream = &mut self.streams[src];
            if let Some(routed) = stream.take()? {
                return Ok(Some(routed));
            }
            if stream.open {
                stream.compact();
                stream.open = !self.shuffle.ring(src, self.me).read_into(&mut stream.bytes);
                if let Some(routed) = stream.take()? {
                    return Ok(Some(routed));
                }
            }
        }
        Ok(None)
    }

    pub(super) fn is_finished(&self) -> bool {
        self.streams.iter().all(Stream::is_done)
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because aborting the shuffle is a pure
// atomic store with no Postgres calls and must run during panic unwinding.
impl Drop for Inbox {
    fn drop(&mut self) {
        if !self.is_finished() {
            self.shuffle.mark_aborted();
        }
    }
}

mod tag {
    pub const NULL: u8 = 0;
    pub const STR: u8 = 1;
    pub const PRE_TOK_STR: u8 = 2;
    pub const U64: u8 = 3;
    pub const I64: u8 = 4;
    pub const F64: u8 = 5;
    pub const BOOL: u8 = 6;
    pub const DATE: u8 = 7;
    pub const FACET: u8 = 8;
    pub const BYTES: u8 = 9;
    pub const ARRAY: u8 = 10;
    pub const OBJECT: u8 = 11;
    pub const IP_ADDR: u8 = 12;
    pub const CUSTOM: u8 = 13;
}

fn encode_frame(frame: &mut Vec<u8>, partition: u16, ctid: u64, doc: &TantivyDocument) {
    frame.clear();
    frame.extend_from_slice(&[0; 4]);
    frame.extend_from_slice(&partition.to_le_bytes());
    frame.extend_from_slice(&ctid.to_le_bytes());
    let count = reserve_u32(frame);
    let mut values = 0;
    for (field, value) in doc.field_values() {
        let field = u16::try_from(field.field_id()).expect("a document's field ids fit in u16");
        frame.extend_from_slice(&field.to_le_bytes());
        encode_value(frame, &value);
        values += 1;
    }
    patch_u32(frame, count, values);
    let payload = frame.len() - 4;
    patch_u32(frame, 0, payload);
}

fn encode_value<'a, V: Value<'a>>(out: &mut Vec<u8>, value: &V) {
    match value.as_value() {
        ReferenceValue::Leaf(leaf) => encode_leaf(out, leaf),
        ReferenceValue::Array(elements) => {
            out.push(tag::ARRAY);
            let count = reserve_u32(out);
            let mut len = 0;
            for element in elements {
                encode_value(out, &element);
                len += 1;
            }
            patch_u32(out, count, len);
        }
        ReferenceValue::Object(entries) => {
            out.push(tag::OBJECT);
            let count = reserve_u32(out);
            let mut len = 0;
            for (key, value) in entries {
                put_bytes(out, key.as_bytes());
                encode_value(out, &value);
                len += 1;
            }
            patch_u32(out, count, len);
        }
    }
}

fn encode_leaf(out: &mut Vec<u8>, leaf: ReferenceValueLeaf<'_>) {
    match leaf {
        ReferenceValueLeaf::Null => out.push(tag::NULL),
        ReferenceValueLeaf::Str(text) => {
            out.push(tag::STR);
            put_bytes(out, text.as_bytes());
        }
        ReferenceValueLeaf::PreTokStr(pre_tokenized) => {
            out.push(tag::PRE_TOK_STR);
            put_bytes(out, pre_tokenized.text.as_bytes());
            put_u32(out, pre_tokenized.tokens.len());
            for token in &pre_tokenized.tokens {
                for number in [
                    token.offset_from,
                    token.offset_to,
                    token.position,
                    token.position_length,
                ] {
                    out.extend_from_slice(&(number as u64).to_le_bytes());
                }
                put_bytes(out, token.text.as_bytes());
            }
        }
        ReferenceValueLeaf::U64(number) => {
            out.push(tag::U64);
            out.extend_from_slice(&number.to_le_bytes());
        }
        ReferenceValueLeaf::I64(number) => {
            out.push(tag::I64);
            out.extend_from_slice(&number.to_le_bytes());
        }
        ReferenceValueLeaf::F64(number) => {
            out.push(tag::F64);
            out.extend_from_slice(&number.to_bits().to_le_bytes());
        }
        ReferenceValueLeaf::Bool(flag) => {
            out.push(tag::BOOL);
            out.push(u8::from(flag));
        }
        ReferenceValueLeaf::Date(date) => {
            out.push(tag::DATE);
            out.extend_from_slice(&date.into_timestamp_nanos().to_le_bytes());
        }
        ReferenceValueLeaf::Facet(encoded) => {
            out.push(tag::FACET);
            put_bytes(out, encoded.as_bytes());
        }
        ReferenceValueLeaf::Bytes(bytes) => {
            out.push(tag::BYTES);
            put_bytes(out, bytes);
        }
        ReferenceValueLeaf::IpAddr(addr) => {
            out.push(tag::IP_ADDR);
            out.extend_from_slice(&addr.octets());
        }
        ReferenceValueLeaf::Custom(bytes) => {
            out.push(tag::CUSTOM);
            put_bytes(out, bytes);
        }
    }
}

fn put_u32(out: &mut Vec<u8>, value: usize) {
    let value = u32::try_from(value).expect("a routed row is under 4GiB");
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(out, bytes.len());
    out.extend_from_slice(bytes);
}

fn reserve_u32(out: &mut Vec<u8>) -> usize {
    out.extend_from_slice(&[0; 4]);
    out.len() - 4
}

fn patch_u32(out: &mut [u8], at: usize, value: usize) {
    let value = u32::try_from(value).expect("a routed row is under 4GiB");
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn decode_payload(payload: &[u8]) -> Result<Routed, ShuffleError> {
    let mut reader = Reader(payload);
    let partition = usize::from(reader.u16()?);
    let ctid = reader.u64()?;
    let mut doc = TantivyDocument::with_capacity(payload.len());
    for _ in 0..reader.count()? {
        let field = Field::from_field_id(u32::from(reader.u16()?));
        match reader.u8()? {
            tag @ (tag::ARRAY | tag::OBJECT) => doc.add_field_value(field, &reader.owned(tag)?),
            tag => doc.add_leaf_field_value(field, reader.leaf(tag)?),
        }
    }
    if !reader.0.is_empty() {
        return Err(ShuffleError::Corrupt(format!(
            "{} bytes trail a message",
            reader.0.len()
        )));
    }
    Ok(Routed {
        partition,
        ctid,
        doc,
    })
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], ShuffleError> {
        let (head, rest) = self.0.split_first_chunk::<N>().ok_or_else(truncated)?;
        self.0 = rest;
        Ok(*head)
    }

    fn u8(&mut self) -> Result<u8, ShuffleError> {
        Ok(self.take::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, ShuffleError> {
        self.take().map(u16::from_le_bytes)
    }

    fn count(&mut self) -> Result<usize, ShuffleError> {
        self.take().map(|bytes| u32::from_le_bytes(bytes) as usize)
    }

    fn u64(&mut self) -> Result<u64, ShuffleError> {
        self.take().map(u64::from_le_bytes)
    }

    fn bytes(&mut self) -> Result<&'a [u8], ShuffleError> {
        let len = self.count()?;
        let (head, rest) = self.0.split_at_checked(len).ok_or_else(truncated)?;
        self.0 = rest;
        Ok(head)
    }

    fn str(&mut self) -> Result<&'a str, ShuffleError> {
        std::str::from_utf8(self.bytes()?)
            .map_err(|e| ShuffleError::Corrupt(format!("a string is not UTF-8: {e}")))
    }

    fn leaf(&mut self, tag: u8) -> Result<ReferenceValueLeaf<'a>, ShuffleError> {
        Ok(match tag {
            tag::NULL => ReferenceValueLeaf::Null,
            tag::STR => ReferenceValueLeaf::Str(self.str()?),
            tag::PRE_TOK_STR => ReferenceValueLeaf::PreTokStr(Box::new(self.pre_tokenized()?)),
            tag::U64 => ReferenceValueLeaf::U64(self.u64()?),
            tag::I64 => ReferenceValueLeaf::I64(self.u64()? as i64),
            tag::F64 => ReferenceValueLeaf::F64(f64::from_bits(self.u64()?)),
            tag::BOOL => ReferenceValueLeaf::Bool(self.u8()? != 0),
            tag::DATE => {
                ReferenceValueLeaf::Date(DateTime::from_timestamp_nanos(self.u64()? as i64))
            }
            tag::FACET => ReferenceValueLeaf::Facet(self.str()?),
            tag::BYTES => ReferenceValueLeaf::Bytes(self.bytes()?),
            tag::IP_ADDR => ReferenceValueLeaf::IpAddr(Ipv6Addr::from(self.take::<16>()?)),
            tag::CUSTOM => ReferenceValueLeaf::Custom(self.bytes()?),
            tag => return Err(ShuffleError::Corrupt(format!("unknown value tag {tag}"))),
        })
    }

    fn pre_tokenized(&mut self) -> Result<PreTokenizedString, ShuffleError> {
        let text = self.str()?.to_owned();
        let tokens = (0..self.count()?)
            .map(|_| {
                Ok(Token {
                    offset_from: self.u64()? as usize,
                    offset_to: self.u64()? as usize,
                    position: self.u64()? as usize,
                    position_length: self.u64()? as usize,
                    text: self.str()?.to_owned(),
                })
            })
            .collect::<Result<_, ShuffleError>>()?;
        Ok(PreTokenizedString { text, tokens })
    }

    fn owned(&mut self, tag: u8) -> Result<OwnedValue, ShuffleError> {
        Ok(match tag {
            tag::ARRAY => OwnedValue::Array(
                (0..self.count()?)
                    .map(|_| {
                        let tag = self.u8()?;
                        self.owned(tag)
                    })
                    .collect::<Result<_, _>>()?,
            ),
            tag::OBJECT => OwnedValue::Object(
                (0..self.count()?)
                    .map(|_| {
                        let key = self.str()?.to_owned();
                        let tag = self.u8()?;
                        Ok((key, self.owned(tag)?))
                    })
                    .collect::<Result<_, ShuffleError>>()?,
            ),
            tag => match self.leaf(tag)? {
                ReferenceValueLeaf::Null => OwnedValue::Null,
                ReferenceValueLeaf::Str(text) => OwnedValue::Str(text.to_owned()),
                ReferenceValueLeaf::PreTokStr(pre_tokenized) => {
                    OwnedValue::PreTokStr(*pre_tokenized)
                }
                ReferenceValueLeaf::U64(number) => OwnedValue::U64(number),
                ReferenceValueLeaf::I64(number) => OwnedValue::I64(number),
                ReferenceValueLeaf::F64(number) => OwnedValue::F64(number),
                ReferenceValueLeaf::Bool(flag) => OwnedValue::Bool(flag),
                ReferenceValueLeaf::Date(date) => OwnedValue::Date(date),
                ReferenceValueLeaf::Facet(encoded) => OwnedValue::Facet(
                    Facet::from_encoded(encoded.as_bytes().to_vec()).expect("a str is UTF-8"),
                ),
                ReferenceValueLeaf::Bytes(bytes) => OwnedValue::Bytes(bytes.to_vec()),
                ReferenceValueLeaf::IpAddr(addr) => OwnedValue::IpAddr(addr),
                ReferenceValueLeaf::Custom(bytes) => OwnedValue::Custom(bytes.to_vec()),
            },
        })
    }
}

fn truncated() -> ShuffleError {
    ShuffleError::Corrupt("a message ends inside a value".to_string())
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};
    use std::collections::{BTreeSet, HashSet};
    use std::time::{Duration, Instant};

    fn field(id: u32) -> Field {
        Field::from_field_id(id)
    }

    fn region(participants: usize, ring_capacity: usize) -> (Vec<u8>, Shuffle) {
        let layout = ShuffleLayout {
            max_participants: participants,
            ring_capacity,
        };
        let mut bytes = vec![0xA5; layout.region_bytes()];
        let shuffle = unsafe { Shuffle::init(&mut bytes, layout) };
        (bytes, shuffle)
    }

    fn owned(doc: &TantivyDocument) -> Vec<(Field, OwnedValue)> {
        doc.field_values()
            .map(|(field, value)| (field, OwnedValue::from(value)))
            .collect()
    }

    fn frame(partition: u16, ctid: u64, doc: &TantivyDocument) -> Vec<u8> {
        let mut frame = Vec::new();
        encode_frame(&mut frame, partition, ctid, doc);
        frame
    }

    fn pattern(src: usize, seq: usize, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i * 31 + src * 7 + seq * 13) as u8)
            .collect()
    }

    fn payload_doc(src: usize, seq: usize, len: usize) -> TantivyDocument {
        let mut doc = TantivyDocument::new();
        doc.add_u64(field(0), src as u64);
        doc.add_u64(field(1), seq as u64);
        doc.add_bytes(field(2), &pattern(src, seq, len));
        doc
    }

    fn check_payload(routed: &Routed) -> (usize, usize, usize) {
        let (src, seq) = ((routed.ctid >> 32) as usize, routed.ctid as u32 as usize);
        let len = routed
            .doc
            .get_first(field(2))
            .and_then(|value| value.as_bytes())
            .expect("the payload carries its bytes")
            .len();
        assert_eq!(
            owned(&routed.doc),
            owned(&payload_doc(src, seq, len)),
            "row {seq} of participant {src} arrived damaged"
        );
        (src, seq, len)
    }

    fn kinds(value: &OwnedValue, out: &mut BTreeSet<u8>) {
        out.insert(value.discriminant_value());
        match value {
            OwnedValue::Array(elements) => elements.iter().for_each(|v| kinds(v, out)),
            OwnedValue::Object(entries) => entries.iter().for_each(|(_, v)| kinds(v, out)),
            _ => {}
        }
    }

    #[test]
    fn codec_round_trips_every_value_kind_exactly() {
        let token = |offset_from, offset_to, position, text: &str| Token {
            offset_from,
            offset_to,
            position,
            text: text.to_string(),
            position_length: 2,
        };
        let vector: Vec<f32> = (0..1024).map(|i| i as f32 * 0.5 - 7.25).collect();
        let mut doc = TantivyDocument::new();
        doc.add_field_value(field(0), &OwnedValue::Null);
        doc.add_text(field(1), "héllo wörld");
        doc.add_text(field(1), "");
        doc.add_pre_tokenized_text(
            field(2),
            PreTokenizedString {
                text: "pre tokenized".to_string(),
                tokens: vec![token(0, 3, 0, "pre"), token(4, 13, 1, "tokenized")],
            },
        );
        doc.add_u64(field(3), u64::MAX);
        doc.add_i64(field(4), i64::MIN);
        doc.add_f64(field(5), -0.0);
        doc.add_f64(field(5), f64::MIN_POSITIVE);
        doc.add_bool(field(6), true);
        doc.add_date(field(7), DateTime::from_timestamp_nanos(-1_234_567_890_123));
        doc.add_facet(
            field(8),
            Facet::from_text("/category/sub category").unwrap(),
        );
        doc.add_vector(field(9), &vector);
        doc.add_bytes(field(9), &[]);
        doc.add_field_value(
            field(10),
            &OwnedValue::Array(vec![
                OwnedValue::U64(1),
                OwnedValue::Str("x".to_string()),
                OwnedValue::Array(vec![OwnedValue::Null, OwnedValue::Bool(false)]),
                OwnedValue::Object(vec![("k".to_string(), OwnedValue::I64(-3))]),
            ]),
        );
        doc.add_field_value(
            field(11),
            &OwnedValue::Object(vec![
                (
                    "tags".to_string(),
                    OwnedValue::Array(vec![
                        OwnedValue::Str("a".to_string()),
                        OwnedValue::F64(2.5),
                        OwnedValue::Date(DateTime::from_timestamp_nanos(7)),
                    ]),
                ),
                (
                    "nested".to_string(),
                    OwnedValue::Object(vec![
                        ("bytes".to_string(), OwnedValue::Bytes(vec![1, 2, 3])),
                        (
                            "facet".to_string(),
                            OwnedValue::Facet(Facet::from_text("/a/b").unwrap()),
                        ),
                    ]),
                ),
            ]),
        );
        doc.add_ip_addr(field(12), "2001:db8::1".parse().unwrap());
        doc.add_custom(field(13), &[0, 1, 2, 255]);

        let original = owned(&doc);
        let mut covered = BTreeSet::new();
        original
            .iter()
            .for_each(|(_, value)| kinds(value, &mut covered));
        assert_eq!(covered.len(), 14, "the fixture covers every value kind");

        let encoded = frame(4321, 0x1234_5678_9abc, &doc);
        assert_eq!(
            u32::from_le_bytes(encoded[..4].try_into().unwrap()) as usize,
            encoded.len() - 4
        );
        let routed = decode_payload(&encoded[4..]).unwrap();
        assert_eq!((routed.partition, routed.ctid), (4321, 0x1234_5678_9abc));
        assert_eq!(owned(&routed.doc), original);
        assert_eq!(
            routed
                .doc
                .get_first(field(9))
                .and_then(|value| value.as_bytes())
                .map(<[u8]>::len),
            Some(4096)
        );
        assert_eq!(frame(4321, 0x1234_5678_9abc, &routed.doc), encoded);
    }

    #[test]
    fn messages_cross_a_small_ring_whole_and_in_order() {
        let (_region, shuffle) = region(2, 1024);
        let mut outbox = Outbox::new(shuffle, 0, 2);
        let mut inbox = Inbox::new(shuffle, 1, 2);
        let sizes = [0, 1, 1000, 1024, 1025, 4097, 3, 2048, 777].repeat(8);
        let mut received = Vec::new();
        let mut receive = |inbox: &mut Inbox| {
            while let Some(routed) = inbox.next().unwrap() {
                assert_eq!(routed.partition, 9);
                received.push(check_payload(&routed));
            }
        };
        for (seq, &len) in sizes.iter().enumerate() {
            outbox.stage(1, 9, seq as u64, &payload_doc(0, seq, len));
            while !outbox.flush().unwrap() {
                receive(&mut inbox);
            }
            if seq % 3 == 0 {
                receive(&mut inbox);
            }
        }
        outbox.close();
        while !inbox.is_finished() {
            receive(&mut inbox);
        }
        let expected: Vec<_> = sizes
            .iter()
            .enumerate()
            .map(|(seq, &len)| (0, seq, len))
            .collect();
        assert_eq!(received, expected);
        drop((outbox, inbox));
        assert!(!shuffle.is_aborted());
    }

    #[test]
    fn a_stream_finishes_once_closed_and_read_to_its_end() {
        let (_region, shuffle) = region(2, 1024);
        let mut outbox = Outbox::new(shuffle, 0, 2);
        let mut inbox = Inbox::new(shuffle, 1, 2);
        assert!(inbox.next().unwrap().is_none());
        assert!(!inbox.is_finished(), "an open, empty stream has not ended");

        outbox.stage(1, 0, 7, &payload_doc(0, 7, 10));
        assert!(outbox.flush().unwrap());
        outbox.close();
        assert!(
            !inbox.is_finished(),
            "a closed stream with a message left has not ended"
        );
        assert_eq!(check_payload(&inbox.next().unwrap().unwrap()), (0, 7, 10));
        assert!(inbox.next().unwrap().is_none());
        assert!(inbox.is_finished());

        drop((outbox, inbox));
        assert!(!shuffle.is_aborted());
    }

    #[test]
    fn a_stream_that_ends_inside_a_message_is_corrupt() {
        let (_region, shuffle) = region(2, 1024);
        let encoded = frame(0, 1, &payload_doc(0, 1, 100));
        let ring = shuffle.ring(0, 1);
        assert_eq!(ring.write(&encoded[..50]), 50);
        ring.close();
        let mut inbox = Inbox::new(shuffle, 1, 2);
        assert!(matches!(inbox.next(), Err(ShuffleError::Corrupt(_))));
    }

    #[test]
    fn a_participant_that_stops_early_aborts_its_peers() {
        let (_region, shuffle) = region(2, 1024);
        let mut inbox = Inbox::new(shuffle, 1, 2);
        drop(Outbox::new(shuffle, 0, 2));
        assert!(matches!(inbox.next(), Err(ShuffleError::Aborted)));

        let (_region, shuffle) = region(2, 1024);
        let mut outbox = Outbox::new(shuffle, 0, 2);
        let inbox = Inbox::new(shuffle, 1, 2);
        outbox.stage(1, 0, 0, &payload_doc(0, 0, 4096));
        assert!(!outbox.flush().unwrap(), "the message outgrows the ring");
        drop(inbox);
        assert!(matches!(outbox.flush(), Err(ShuffleError::Aborted)));

        let (_region, shuffle) = region(2, 1024);
        let mut inbox = Inbox::new(shuffle, 1, 2);
        let scanner = std::thread::spawn(move || {
            let mut outbox = Outbox::new(shuffle, 0, 2);
            outbox.stage(1, 0, 0, &payload_doc(0, 0, 10));
            assert!(outbox.flush().unwrap());
            panic!("the scan failed");
        });
        assert!(scanner.join().is_err());
        assert!(matches!(inbox.next(), Err(ShuffleError::Aborted)));
    }

    #[test]
    fn layout_shrinks_rings_to_fit_and_gives_up_past_the_floor() {
        assert_eq!(ShuffleLayout::plan(1), ShuffleLayout::default());
        assert_eq!(ShuffleLayout::plan(1).region_bytes(), 0);
        assert_eq!(ShuffleLayout::plan(8).ring_capacity, DEFAULT_RING_CAPACITY);
        assert_eq!(ShuffleLayout::plan(16).ring_capacity, 64 * 1024);
        assert_eq!(ShuffleLayout::plan(32).ring_capacity, MIN_RING_CAPACITY);
        assert_eq!(ShuffleLayout::plan(64), ShuffleLayout::default());
        for participants in 2..=64 {
            let layout = ShuffleLayout::plan(participants);
            if layout.ring_capacity > 0 {
                assert!(layout.region_bytes() <= MAX_REGION_BYTES);
                assert!(layout.ring_capacity.is_power_of_two());
                assert!(layout.ring_capacity >= MIN_RING_CAPACITY);
            }
        }
    }

    fn exchange(
        shuffle: Shuffle,
        me: usize,
        participants: usize,
        rows: usize,
        ring_capacity: usize,
        deadline: Instant,
    ) -> Vec<(usize, usize)> {
        let mut rng = StdRng::seed_from_u64(me as u64);
        let mut outbox = Outbox::new(shuffle, me, participants);
        let mut inbox = Inbox::new(shuffle, me, participants);
        let mut received = Vec::new();
        let mut receive = |inbox: &mut Inbox| {
            let mut count = 0;
            while let Some(routed) = inbox.next().unwrap() {
                assert_eq!(routed.partition, me, "a row reached the wrong participant");
                let (src, seq, _) = check_payload(&routed);
                received.push((src, seq));
                count += 1;
            }
            count
        };
        for seq in 0..rows {
            let dst = (me + rng.random_range(1..participants)) % participants;
            let len = rng.random_range(0..3 * ring_capacity);
            let ctid = ((me as u64) << 32) | seq as u64;
            outbox.stage(dst, dst as u16, ctid, &payload_doc(me, seq, len));
            while !outbox.flush().unwrap() {
                assert!(
                    Instant::now() < deadline,
                    "participant {me} is stuck sending"
                );
                if receive(&mut inbox) == 0 {
                    std::thread::yield_now();
                }
            }
            if seq % 16 == 0 {
                receive(&mut inbox);
            }
        }
        outbox.close();
        while !inbox.is_finished() {
            assert!(
                Instant::now() < deadline,
                "participant {me} is stuck receiving"
            );
            if receive(&mut inbox) == 0 {
                std::thread::yield_now();
            }
        }
        received
    }

    #[test]
    fn sixteen_participants_deliver_every_row_exactly_once() {
        const PARTICIPANTS: usize = 16;
        const ROWS: usize = 400;
        const RING_CAPACITY: usize = 4096;
        let (_region, shuffle) = region(PARTICIPANTS, RING_CAPACITY);
        let deadline = Instant::now() + Duration::from_secs(120);
        let inboxes: Vec<_> = std::thread::scope(|scope| {
            let participants: Vec<_> = (0..PARTICIPANTS)
                .map(|me| {
                    scope.spawn(move || {
                        exchange(shuffle, me, PARTICIPANTS, ROWS, RING_CAPACITY, deadline)
                    })
                })
                .collect();
            participants
                .into_iter()
                .map(|participant| participant.join().unwrap())
                .collect()
        });
        let mut seen = HashSet::new();
        for (src, seq) in inboxes.into_iter().flatten() {
            assert!(seen.insert((src, seq)), "row {seq} of {src} arrived twice");
        }
        assert_eq!(seen.len(), PARTICIPANTS * ROWS, "every row arrives");
        assert!(!shuffle.is_aborted());
    }
}
