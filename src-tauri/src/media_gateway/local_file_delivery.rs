use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::Mutex;

const MAX_TOP_LEVEL_MP4_ATOMS: usize = 256;

#[derive(Default)]
pub(super) struct LocalFileDelivery {
    state: Mutex<DeliveryState>,
}

#[derive(Default)]
struct DeliveryState {
    generation: u64,
    active_gets: usize,
    tail_completed: bool,
}

pub(super) struct LocalFileGet<'a> {
    delivery: &'a LocalFileDelivery,
    generation: u64,
    tail_completed: bool,
}

impl LocalFileDelivery {
    pub(super) fn begin_get(&self) -> LocalFileGet<'_> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.generation = state.generation.wrapping_add(1);
        state.active_gets += 1;
        state.tail_completed = false;
        LocalFileGet { delivery: self, generation: state.generation, tail_completed: false }
    }

    pub(super) fn completed_tail(&self) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        (state.active_gets == 0 && state.tail_completed).then_some(state.generation)
    }
}

impl LocalFileGet<'_> {
    pub(super) fn mark_tail_complete(&mut self) {
        self.tail_completed = true;
    }
}

impl Drop for LocalFileGet<'_> {
    fn drop(&mut self) {
        let mut state = self.delivery.state.lock().unwrap_or_else(|error| error.into_inner());
        state.active_gets -= 1;
        if state.generation == self.generation {
            state.tail_completed = self.tail_completed;
        }
    }
}

/// Return the bounds of the nonempty top-level `mdat` payloads. Read only atom headers.
pub(super) fn mp4_payload_bounds(reader: &mut (impl Read + Seek), file_size: u64) -> Option<Range<u64>> {
    let mut offset = 0u64;
    let mut bounds: Option<Range<u64>> = None;
    let mut has_movie_metadata = false;
    for _ in 0..MAX_TOP_LEVEL_MP4_ATOMS {
        if offset == file_size {
            break;
        }
        let available = file_size.checked_sub(offset)?;
        if available < 8 {
            return None;
        }
        reader.seek(SeekFrom::Start(offset)).ok()?;
        let mut header = [0u8; 8];
        reader.read_exact(&mut header).ok()?;
        let atom_type = &header[4..];
        let mut header_size = 8;
        let atom_size = match u32::from_be_bytes(header[..4].try_into().ok()?) {
            0 => available,
            1 => {
                header_size = 16;
                if available < header_size {
                    return None;
                }
                let mut size = [0u8; 8];
                reader.read_exact(&mut size).ok()?;
                u64::from_be_bytes(size)
            }
            size => u64::from(size),
        };
        if atom_type == b"uuid" {
            header_size += 16;
        }
        if atom_size < header_size || atom_size > available {
            return None;
        }
        let end = offset + atom_size;
        let payload_start = offset + header_size;
        if payload_start < end {
            if atom_type == b"mdat" {
                if let Some(bounds) = bounds.as_mut() {
                    bounds.end = end;
                } else {
                    bounds = Some(payload_start..end);
                }
            } else if atom_type == b"moov" {
                has_movie_metadata = true;
            }
        }
        offset = end;
    }
    (offset == file_size && has_movie_metadata).then_some(bounds)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        [(8 + payload.len() as u32).to_be_bytes().as_slice(), kind, payload].concat()
    }

    fn bounds(content: &[u8]) -> Option<Range<u64>> {
        mp4_payload_bounds(&mut Cursor::new(content), content.len() as u64)
    }

    #[test]
    fn mp4_bounds_span_media_payloads_and_skip_tail_metadata() {
        let content = [atom(b"mdat", b"abcd"), atom(b"free", b"123"), atom(b"mdat", b"ef"), atom(b"moov", b"metadata")].concat();
        assert_eq!(bounds(&content), Some(8..33));
    }

    #[test]
    fn mp4_bounds_support_extended_and_to_eof_sizes() {
        let metadata = atom(b"moov", b"metadata");
        let extended_size = 20u64.to_be_bytes();
        let media = [b"\0\0\0\x01mdat".as_slice(), &extended_size, b"abcd"].concat();
        let to_eof = b"\0\0\0\0mdatefg";
        let content = [metadata, media, to_eof.to_vec()].concat();
        assert_eq!(bounds(&content), Some(32..47));
    }

    #[test]
    fn malformed_or_incomplete_mp4_layouts_do_not_produce_bounds() {
        let mut content = [atom(b"mdat", b"abcd"), atom(b"moov", b"metadata")].concat();
        content.extend(b"truncated");
        assert_eq!(bounds(&content), None);
        for malformed in [b"\0\0\0\x04mdat".as_slice(), b"\0\0\0\x01mdat", b"\0\0\0\x80mdat"] {
            assert_eq!(bounds(malformed), None);
        }
        assert_eq!(bounds(&atom(b"mdat", b"no metadata")), None);
        let content = [atom(b"free", b"").repeat(MAX_TOP_LEVEL_MP4_ATOMS), atom(b"mdat", b"abcd"), atom(b"moov", b"metadata")].concat();
        assert_eq!(bounds(&content), None);
    }

    #[test]
    fn overlapping_gets_hold_and_invalidate_delivery_evidence() {
        let delivery = LocalFileDelivery::default();
        let mut first = delivery.begin_get();
        first.mark_tail_complete();
        drop(first);
        let original = delivery.completed_tail().unwrap();

        let mut previous = delivery.begin_get();
        let mut newest = delivery.begin_get();
        assert_eq!(delivery.completed_tail(), None);
        newest.mark_tail_complete();
        drop(newest);
        assert_eq!(delivery.completed_tail(), None);
        previous.mark_tail_complete();
        drop(previous);
        let latest = delivery.completed_tail().unwrap();
        assert_ne!(latest, original);

        let mut older = delivery.begin_get();
        let failed = delivery.begin_get();
        drop(failed);
        older.mark_tail_complete();
        drop(older);
        assert_eq!(delivery.completed_tail(), None);
    }
}
