// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{Result, ensure};
use std::sync::Arc;
use tantivy::columnar::column_index::{
    OptionalIndex, open_optional_index, serialize_optional_index,
};
use tantivy::directory::{FileSlice, OwnedBytes};

// OptionalIndex expands a small metadata entry per 2^16 logical rows on open.
const GROUP_ROWS: u32 = 1 << u16::BITS;
const MAX_GROUPS: u32 = 64;
pub(super) const METADATA_BYTES: usize = MAX_GROUPS as usize * size_of::<[u32; 4]>();
const MAGIC: &[u8; 4] = b"XBL1";

pub(super) fn encode(ctids: impl Iterator<Item = u64>, out: &mut Vec<u8>) -> Result<()> {
    let mut blocks = ctids.map(|tid| tid >> u16::BITS);
    let Some(first) = blocks.next() else {
        return Ok(());
    };
    let mut offsets = vec![0];
    for block in blocks {
        let Some(offset) = block.checked_sub(first) else {
            return Ok(());
        };
        if offset >= u64::from(MAX_GROUPS * GROUP_ROWS) {
            return Ok(());
        }
        let offset = offset as u32;
        if offsets.last() != Some(&offset) {
            offsets.push(offset);
        }
    }
    serialize_optional_index(&offsets.as_slice(), offsets.last().unwrap() + 1, out)?;
    Ok(())
}

// The trailing tag distinguishes the summary from a legacy columnar footer.
pub(super) fn append(ctids: impl Iterator<Item = u64>, out: &mut Vec<u8>) -> Result<()> {
    let start = out.len();
    encode(ctids, out)?;
    let len = u32::try_from(out.len() - start)?;
    if len != 0 {
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(MAGIC);
    }
    Ok(())
}

pub(super) fn split(bytes: OwnedBytes) -> Result<(OwnedBytes, Option<OptionalIndex>)> {
    if !bytes.ends_with(MAGIC) {
        return Ok((bytes, None));
    }
    const TRAILER: usize = size_of::<u32>() + MAGIC.len();
    ensure!(bytes.len() >= TRAILER, "missing block summary length");
    let (body, mut trailer) = bytes.rsplit(TRAILER);
    let len = trailer.read_u32() as usize;
    ensure!(len > 0 && len < body.len(), "invalid block summary length");
    let (columns, summary) = body.rsplit(len);
    Ok((columns, open(summary)?))
}

pub(super) fn open(bytes: OwnedBytes) -> Result<Option<OptionalIndex>> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let index = open_optional_index(FileSlice::new(Arc::new(bytes)))?;
    ensure!(
        index.num_docs() <= MAX_GROUPS * GROUP_ROWS,
        "oversized block summary"
    );
    Ok(Some(index))
}
