//! Streaming discovery of raw DXBC containers and packed SGD5 records.
//! Candidate headers are located in bounded chunks before their bodies are read.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;

use larp_game::sgd5;
use larp_shader::Container;
use memchr::memmem;

use crate::shader::{MAX_FILE, sources};

const BLOCK: usize = 1 << 20;
const MAX_DXBC_PARTS: usize = 256;
pub(super) const MAX_SHADER_BYTES: usize = 64 << 20;
const BEFORE: usize = 6;
const AFTER: usize = 31;
const MAX_SPAN: usize = MAX_SHADER_BYTES + BEFORE + AFTER;

fn reserve(buf: &mut Vec<u8>, size: usize) -> io::Result<()> {
    buf.try_reserve_exact(size)
        .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))
}

// Nearby candidates share a read. Never merge a group beyond MAX_SPAN:
// shader bodies and the temporary read buffer remain bounded on low-RAM PCs.
fn cover(spans: &mut Vec<Range<usize>>, bytes: Range<usize>) {
    if let Some(last) = spans.last_mut() {
        let end = last.end.max(bytes.end);
        let overlaps = bytes.start < last.end;
        let nearby = bytes.start >= last.end && bytes.end - last.start <= BLOCK;
        if (overlaps || nearby) && end.saturating_sub(last.start) <= MAX_SPAN {
            last.end = end;
            return;
        }
    }
    spans.push(bytes);
}

/// Visit candidate containers in a file. Returning false stops discovery.
pub(super) fn visit(
    path: &Path,
    mut emit: impl FnMut(Cow<'_, [u8]>) -> bool,
) -> io::Result<()> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len > MAX_FILE {
        return Ok(());
    }
    let len = len as usize;
    if len <= BLOCK {
        let mut data = Vec::new();
        reserve(&mut data, len)?;
        file.take(len as u64).read_to_end(&mut data)?;
        for source in sources(&data) {
            if let Some(bytes) = source.bytes()
                && !emit(bytes)
            {
                return Ok(());
            }
        }
        return Ok(());
    }
    scan(&mut file, len, emit)
}

fn scan(
    input: &mut (impl Read + Seek),
    mut len: usize,
    mut emit: impl FnMut(Cow<'_, [u8]>) -> bool,
) -> io::Result<()> {
    let mut raw = Vec::new();
    let mut packed = Vec::new();
    let mut archive = false;
    let mut buf = Vec::new();
    reserve(&mut buf, len.min(BLOCK + BEFORE + AFTER))?;
    let mut previous = 0usize;
    let mut start = 0usize;

    while start < len {
        let left = start.saturating_sub(BEFORE);
        let right = (start + BLOCK + AFTER).min(len);
        buf.drain(..left - previous);
        previous = left;

        // A file can shrink between metadata and either read. Keep complete
        // candidates found before EOF rather than treating truncation as fatal.
        let need = right - left - buf.len();
        if input.by_ref().take(need as u64).read_to_end(&mut buf)? < need {
            len = left + buf.len();
        }
        let until = (start + BLOCK).min(len);
        let data = &buf[..];
        archive |= sgd5::is_sgd5(data);

        let from = start - left;
        let markers = &data[from..(until - left + 3).min(data.len())];
        for pos in memmem::find_iter(markers, b"DXBC") {
            let at = start + pos;
            if len.saturating_sub(at) < 32 {
                continue;
            }
            // Size is a read hint only; Container::parse validates the body.
            let word = from + pos + 24;
            let size =
                u32::from_le_bytes(data[word..word + 4].try_into().unwrap()) as usize;
            let parts =
                u32::from_le_bytes(data[word + 4..word + 8].try_into().unwrap()) as usize;
            if (32..=MAX_SHADER_BYTES).contains(&size)
                && size <= len - at
                && parts <= MAX_DXBC_PARTS
                && parts <= (size - 32) / 4
            {
                cover(&mut raw, at..at + size);
            }
        }

        for (offset, size) in sgd5::record_headers(data) {
            let at = left + offset;
            if (start..until).contains(&at)
                && at >= BEFORE
                && size <= MAX_SHADER_BYTES
                && size <= len.saturating_sub(at)
            {
                cover(&mut packed, at - BEFORE..at + size);
            }
        }
        start = until;
    }

    // Packed records are prepared first, matching the runtime's discovery order.
    for (spans, is_packed) in [(&packed, true), (&raw, false)] {
        if is_packed && !archive {
            continue;
        }
        for range in spans {
            if range.start >= len {
                break;
            }
            input.seek(SeekFrom::Start(range.start as u64))?;
            let size = range.end.min(len) - range.start;
            buf.clear();
            reserve(&mut buf, size)?;
            if input.by_ref().take(size as u64).read_to_end(&mut buf)? < size {
                len = range.start + buf.len();
            }
            let data = &buf[..];
            if is_packed {
                for record in sgd5::records(data) {
                    if let Some(bytes) = record.unpack()
                        && !emit(Cow::Owned(bytes))
                    {
                        return Ok(());
                    }
                }
            } else {
                for at in memmem::find_iter(data, b"DXBC") {
                    if let Ok(shader) = Container::parse(&data[at..])
                        && !emit(Cow::Borrowed(shader.raw))
                    {
                        return Ok(());
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn raw(id: u8, size: usize) -> Vec<u8> {
        let mut data = vec![0; size];
        data[..4].copy_from_slice(b"DXBC");
        data[4] = id;
        data[24..28].copy_from_slice(&(size as u32).to_le_bytes());
        data[28..32].copy_from_slice(&0u32.to_le_bytes());
        data
    }

    #[test]
    fn raw_headers_cross_block_boundaries() {
        for offset in [BLOCK - 31, BLOCK - 3, BLOCK - 1, BLOCK, BLOCK + 1] {
            let mut data = vec![0; 2 * BLOCK + 64];
            let expected = raw(7, 32);
            data[offset..offset + expected.len()].copy_from_slice(&expected);
            let mut input = Cursor::new(&data);
            let mut found = Vec::new();
            scan(&mut input, data.len(), |bytes| {
                found.push(bytes.into_owned());
                true
            })
            .unwrap();
            assert_eq!(found, [expected], "offset {offset}");
        }
    }

    #[test]
    fn invalid_part_count_does_not_hide_later_valid_containers() {
        let mut data = vec![0; 2 * BLOCK + 64];
        data[..32].copy_from_slice(&raw(1, 32));
        data[28..32].copy_from_slice(&257u32.to_le_bytes());
        let expected = raw(2, 32);
        data[BLOCK..BLOCK + 32].copy_from_slice(&expected);
        let mut input = Cursor::new(&data);
        let mut found = Vec::new();
        scan(&mut input, data.len(), |bytes| {
            found.push(bytes.into_owned());
            true
        })
        .unwrap();
        assert_eq!(found, [expected]);
    }
}
