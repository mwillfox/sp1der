//! Consistent Overhead Byte Stuffing (COBS).
//!
//! COBS rewrites a message so it contains no `0x00` byte, at a cost of one
//! byte per 254 bytes of input plus one. A `0x00` can then mark the end of
//! each frame, and a receiver that starts mid-stream (or loses bytes)
//! resynchronizes at the next `0x00`.
//!
//! Reference: S. Cheshire and M. Baker, "Consistent Overhead Byte Stuffing",
//! IEEE/ACM Transactions on Networking, 7(2), 1999.

use crate::error::EncodeError;

/// Largest encoded size of `len` input bytes (not counting a delimiter).
pub const fn max_encoded_len(len: usize) -> usize {
    len + len / 254 + 1
}

/// COBS-encode `input` into `out`, returning the encoded length. The output
/// contains no zero bytes and no delimiter.
pub fn encode(input: &[u8], out: &mut [u8]) -> Result<usize, EncodeError> {
    let needed = max_encoded_len(input.len());
    if out.len() < needed {
        return Err(EncodeError::BufferTooSmall {
            needed,
            available: out.len(),
        });
    }
    let mut code_pos = 0;
    let mut pos = 1;
    let mut code = 1u8;
    for &b in input {
        if b == 0 {
            out[code_pos] = code;
            code_pos = pos;
            pos += 1;
            code = 1;
        } else {
            out[pos] = b;
            pos += 1;
            code += 1;
            if code == 0xFF {
                out[code_pos] = code;
                code_pos = pos;
                pos += 1;
                code = 1;
            }
        }
    }
    out[code_pos] = code;
    Ok(pos)
}

/// Space to leave in front of `len` input bytes for [`encode_in_place`].
pub const fn in_place_offset(len: usize) -> usize {
    max_encoded_len(len) - len
}

/// COBS-encode `buf[offset..offset + len]` into the front of `buf`,
/// returning the encoded length. Needs no second buffer.
///
/// `offset` must be at least [`in_place_offset`]`(len)`: the encoder then
/// never writes over input it has not read yet.
pub fn encode_in_place(buf: &mut [u8], offset: usize, len: usize) -> Result<usize, EncodeError> {
    let offset_ok = offset >= in_place_offset(len);
    let needed = offset.max(in_place_offset(len)).saturating_add(len);
    if !offset_ok || buf.len() < needed {
        return Err(EncodeError::BufferTooSmall {
            needed,
            available: buf.len(),
        });
    }
    let mut code_pos = 0;
    let mut pos = 1;
    let mut code = 1u8;
    for i in 0..len {
        // Read before writing: `pos <= offset + i` here.
        let b = buf[offset + i];
        if b == 0 {
            buf[code_pos] = code;
            code_pos = pos;
            pos += 1;
            code = 1;
        } else {
            buf[pos] = b;
            pos += 1;
            code += 1;
            if code == 0xFF {
                buf[code_pos] = code;
                code_pos = pos;
                pos += 1;
                code = 1;
            }
        }
    }
    buf[code_pos] = code;
    Ok(pos)
}

/// Errors from [`decode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CobsError {
    /// The input contains a zero byte.
    ZeroByte,
    /// The input ends inside a block.
    Truncated,
    /// The output buffer is too small.
    BufferTooSmall,
}

/// Incremental COBS decoder state, shared by [`decode`] and the frame
/// decoder.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Unstuffer {
    /// Data bytes left in the current block; 0 means a code byte is next.
    left: u8,
    /// Whether a zero follows the current block if another block follows.
    zero_after: bool,
    /// Whether any code byte has been seen.
    started: bool,
}

impl Unstuffer {
    pub(crate) const fn new() -> Self {
        Unstuffer {
            left: 0,
            zero_after: false,
            started: false,
        }
    }

    /// Feed one non-zero input byte. Returns up to two output bytes.
    pub(crate) fn push(&mut self, b: u8) -> ([u8; 2], usize) {
        if self.left == 0 {
            let zero = self.started && self.zero_after;
            self.started = true;
            self.left = b - 1;
            self.zero_after = b != 0xFF;
            ([0, 0], usize::from(zero))
        } else {
            self.left -= 1;
            ([b, 0], 1)
        }
    }

    /// Whether the input so far ends on a block boundary.
    pub(crate) fn complete(&self) -> bool {
        self.left == 0
    }

    /// Whether any input has been seen.
    pub(crate) fn started(&self) -> bool {
        self.started
    }
}

/// Decode one COBS-encoded frame (without its delimiter) into `out`,
/// returning the decoded length.
pub fn decode(input: &[u8], out: &mut [u8]) -> Result<usize, CobsError> {
    let mut u = Unstuffer::default();
    let mut n = 0;
    for &b in input {
        if b == 0 {
            return Err(CobsError::ZeroByte);
        }
        let (bytes, count) = u.push(b);
        let dst = out.get_mut(n..n + count).ok_or(CobsError::BufferTooSmall)?;
        dst.copy_from_slice(&bytes[..count]);
        n += count;
    }
    if u.complete() {
        Ok(n)
    } else {
        Err(CobsError::Truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(input: &[u8]) {
        let mut enc = [0u8; 1200];
        let n = encode(input, &mut enc).unwrap();
        assert!(n <= max_encoded_len(input.len()));
        assert!(!enc[..n].contains(&0));
        let mut dec = [0u8; 1200];
        let m = decode(&enc[..n], &mut dec).unwrap();
        assert_eq!(&dec[..m], input);
    }

    #[test]
    fn known_vectors() {
        let mut enc = [0u8; 16];
        let n = encode(&[0x11, 0x22, 0x00, 0x33], &mut enc).unwrap();
        assert_eq!(&enc[..n], &[0x03, 0x11, 0x22, 0x02, 0x33]);
        let n = encode(&[0x00], &mut enc).unwrap();
        assert_eq!(&enc[..n], &[0x01, 0x01]);
        let n = encode(&[], &mut enc).unwrap();
        assert_eq!(&enc[..n], &[0x01]);
    }

    #[test]
    fn round_trips() {
        round_trip(&[]);
        round_trip(&[0]);
        round_trip(&[0, 0, 0]);
        let mut long = [0u8; 1000];
        for (i, b) in long.iter_mut().enumerate() {
            *b = (i % 255 + 1) as u8;
        }
        round_trip(&long);
        round_trip(&long[..254]);
        round_trip(&long[..253]);
        round_trip(&long[..255]);
        long[254] = 0;
        round_trip(&long[..255]);
        round_trip(&[0u8; 600]);
    }

    #[test]
    fn decode_errors() {
        let mut out = [0u8; 8];
        assert_eq!(decode(&[0x03, 0x11], &mut out), Err(CobsError::Truncated));
        assert_eq!(decode(&[0x02, 0x00], &mut out), Err(CobsError::ZeroByte));
        assert_eq!(
            decode(&[0x05, 1, 2, 3, 4], &mut out[..2]),
            Err(CobsError::BufferTooSmall)
        );
        assert!(encode(&[1, 2, 3], &mut out[..3]).is_err());
    }
}
