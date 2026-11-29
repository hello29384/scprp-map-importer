//! Chunk decompression for binary `.rbxl` chunks.
//!
//! Roblox chunks are either LZ4-block compressed (older/most files) or zstd
//! compressed (newer studio saves). The LZ4 decoder is a direct port of the
//! Python `lz4_block`, including overlapping-match handling; zstd uses `ruzstd`.

use crate::error::{Error, Result};
use ruzstd::StreamingDecoder;
use std::io::Read;

/// How much to reserve before decoding. A chunk header may claim a huge
/// uncompressed size with almost no data behind it; reserving `expected`
/// blindly would allocate that much before the stream proves it. Growing the
/// buffer as bytes arrive still reaches `expected` for real chunks.
fn initial_capacity(expected: usize, compressed: usize) -> usize {
    expected.min(compressed.saturating_mul(16).max(4096))
}

/// Decode a raw LZ4 block into `expected` bytes.
///
/// LZ4 matches may overlap the still-growing output (offset < length), so the
/// copy is done byte-by-byte from the back-reference, matching the Python
/// `(pattern * n)[:length]` behaviour exactly.
pub fn lz4_block(data: &[u8], expected: usize) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(initial_capacity(expected, data.len()));
    let mut pos = 0usize;

    let read_u8 = |pos: &mut usize| -> Result<u8> {
        if *pos >= data.len() {
            return Err(Error::format("LZ4 stream ended early"));
        }
        let b = data[*pos];
        *pos += 1;
        Ok(b)
    };

    while pos < data.len() {
        let token = read_u8(&mut pos)?;

        // Literal run length (high nibble, with 0xF continuation).
        let mut literal = (token >> 4) as usize;
        if literal == 15 {
            loop {
                let more = read_u8(&mut pos)? as usize;
                literal += more;
                if more < 255 {
                    break;
                }
            }
        }

        // Copy literals. The declared size is authoritative: stop before the
        // output outgrows it, so a corrupt/malicious block can't balloon
        // memory before the final length check below.
        if pos + literal > data.len() {
            return Err(Error::format("LZ4 literal run out of bounds"));
        }
        if out.len().saturating_add(literal) > expected {
            return Err(Error::format(format!(
                "LZ4 produced more than {expected} bytes"
            )));
        }
        out.extend_from_slice(&data[pos..pos + literal]);
        pos += literal;

        if pos == data.len() {
            break; // final literals, no match follows
        }

        // Match offset (little-endian u16).
        if pos + 2 > data.len() {
            return Err(Error::format("LZ4 match offset out of bounds"));
        }
        let offset = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if offset == 0 || offset > out.len() {
            return Err(Error::format("LZ4 match offset invalid"));
        }

        // Match length (low nibble + 4, with 0xF continuation).
        let mut match_len = (token & 15) as usize + 4;
        if (token & 15) == 15 {
            loop {
                let more = read_u8(&mut pos)? as usize;
                match_len += more;
                if more < 255 {
                    break;
                }
            }
        }

        if out.len().saturating_add(match_len) > expected {
            return Err(Error::format(format!(
                "LZ4 produced more than {expected} bytes"
            )));
        }

        // Copy the back-reference: in one go when it doesn't overlap what it
        // writes, else byte by byte (the pattern repeats).
        let start = out.len() - offset;
        if offset >= match_len {
            out.extend_from_within(start..start + match_len);
        } else {
            for i in 0..match_len {
                let b = out[start + i];
                out.push(b);
            }
        }
    }

    if out.len() != expected {
        return Err(Error::format(format!(
            "LZ4 produced {} bytes, expected {expected}",
            out.len()
        )));
    }
    Ok(out)
}

/// Decode a zstd frame into `expected` bytes.
pub fn zstd_decode(data: &[u8], expected: usize) -> Result<Vec<u8>> {
    let decoder =
        StreamingDecoder::new(data).map_err(|e| Error::format(format!("zstd init: {e:?}")))?;
    let mut out = Vec::with_capacity(initial_capacity(expected, data.len()));
    // Read at most one byte past the declared size: a frame that keeps going
    // must fail without growing the buffer without bound.
    let mut limited = decoder.take((expected as u64).saturating_add(1));
    limited.read_to_end(&mut out)?;
    drop(limited);
    if out.len() > expected {
        return Err(Error::format(format!(
            "zstd produced more than {expected} bytes"
        )));
    }
    if out.len() != expected {
        return Err(Error::format(format!(
            "zstd produced {} bytes, expected {expected}",
            out.len()
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lz4_stops_at_the_declared_size() {
        // Four literals, no match.
        let literals = [0x40, b'a', b'b', b'c', b'd'];
        assert_eq!(lz4_block(&literals, 4).unwrap(), b"abcd");
        assert!(lz4_block(&literals, 3).is_err());

        // One literal, then a 19-byte back-reference from offset 1.
        let overlapping = [0x1F, b'a', 0x01, 0x00, 0x00];
        assert_eq!(lz4_block(&overlapping, 20).unwrap(), [b'a'; 20]);
        assert!(lz4_block(&overlapping, 19).is_err());
    }

    #[test]
    fn small_input_does_not_reserve_a_huge_claimed_size() {
        assert_eq!(initial_capacity(20, 5), 20);
        assert_eq!(initial_capacity(500 * 1024 * 1024, 10), 4096);
        assert_eq!(initial_capacity(500 * 1024 * 1024, 1024 * 1024), 16 * 1024 * 1024);
    }
}
