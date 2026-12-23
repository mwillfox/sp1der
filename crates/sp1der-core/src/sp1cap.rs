//! The `.sp1cap` capture file format, version 1.1.
//!
//! The format is specified in `docs/sp1cap-format.md`. In short, all
//! integers little-endian:
//!
//! ```text
//! magic        8 bytes   89 53 50 31 43 41 50 0a  ("\x89SP1CAP\n")
//! major        u16       1
//! minor        u16       1
//! header_len   u32       length of the header fields that follow
//! header       fields:   tag u16, len u16, value[len]
//! records      until end of file: sp1der-proto record prefix + body
//! ```
//!
//! The reader never panics on malformed input. Truncated or corrupt data
//! produces a [`CaptureError`] carrying the byte offset of the problem, and
//! records read before the problem are still returned.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Read, Write};

use sp1der_proto::{
    self as proto, EdgeRecord, FirmwareVersion, OverflowRecord, PinAssignment, PinMap, RecordKind,
    RecordPrefix, TransactionHeader,
};

use crate::model::{Record, Transaction};

/// File magic: `\x89SP1CAP\n`. The high first byte and the trailing newline
/// catch 7-bit and line-ending-mangling transfers.
pub const MAGIC: [u8; 8] = *b"\x89SP1CAP\n";

/// Major format version written by this crate. Readers reject other majors.
pub const FORMAT_MAJOR: u16 = 1;

/// Minor format version written by this crate. Readers accept any minor of
/// a known major: minor versions only add header fields or record kinds,
/// which older readers skip.
///
/// 1.1 added the edge record kind (`0x03`).
pub const FORMAT_MINOR: u16 = 1;

/// Largest header block accepted, in bytes.
pub const MAX_HEADER_LEN: u32 = 64 * 1024;

/// Largest record body accepted, in bytes. Bounds memory use on corrupt
/// input.
pub const MAX_RECORD_BODY: u32 = 16 * 1024 * 1024;

const PREAMBLE_LEN: u64 = 16;

/// Header field tags.
pub mod field {
    /// Capture start, Unix time in nanoseconds (i64).
    pub const START_TIME: u16 = 1;
    /// Nominal EXI clock the capture was set up for, in hertz (u32).
    pub const NOMINAL_CLOCK: u16 = 2;
    /// What produced the capture (UTF-8).
    pub const SOURCE: u16 = 3;
    /// Analyzer firmware version, encoded as
    /// [`FirmwareVersion`](sp1der_proto::FirmwareVersion).
    pub const FIRMWARE: u16 = 4;
    /// Pin map, encoded as [`PinMap`](sp1der_proto::PinMap).
    pub const PIN_MAP: u16 = 5;
}

/// The capture file header.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Header {
    /// Minor format version of the file this header was read from (0 for a
    /// new header). The writer writes `max(format_minor, FORMAT_MINOR)`, so
    /// a newer file read and written back keeps its minor version: its
    /// unknown fields and records are preserved, so the label stays true.
    pub format_minor: u16,
    /// Capture start as Unix time in nanoseconds, if known.
    pub start_time_unix_ns: Option<i64>,
    /// Nominal EXI clock in hertz the capture was set up for, if known.
    pub nominal_clock_hz: Option<u32>,
    /// What produced the capture, e.g. `sp1der-fw` or `synthetic`.
    pub source: Option<String>,
    /// Analyzer firmware version, if the capture came from hardware.
    pub firmware: Option<String>,
    /// Which analyzer GPIO sampled which signal. `Some(vec![])` is a
    /// present but empty pin map, kept distinct from an absent one.
    pub pin_map: Option<Vec<PinAssignment>>,
    /// Fields with tags this version does not understand, in file order.
    pub unknown_fields: Vec<(u16, Vec<u8>)>,
    /// Tags in the order they appeared in the file, so a header that is read
    /// and written back keeps its field order. The writer emits present
    /// fields in this order first, then any others: known fields by tag,
    /// then unknown fields in `unknown_fields` order. Empty for new headers.
    pub field_order: Vec<u16>,
}

/// Errors from reading or writing a capture.
#[derive(Debug)]
pub enum CaptureError {
    /// The underlying reader or writer failed.
    Io(io::Error),
    /// The input does not start with [`MAGIC`].
    BadMagic,
    /// The file's major version is not supported.
    UnsupportedVersion {
        /// Major version in the file.
        major: u16,
        /// Minor version in the file.
        minor: u16,
    },
    /// The input ended in the middle of a structure.
    Truncated {
        /// Byte offset where the incomplete structure starts.
        offset: u64,
        /// What was being read.
        what: &'static str,
    },
    /// A length field exceeds its limit.
    TooLarge {
        /// Byte offset of the structure.
        offset: u64,
        /// What was being read.
        what: &'static str,
        /// The length found.
        len: u64,
        /// The limit.
        max: u64,
    },
    /// The data is structurally invalid.
    Corrupt {
        /// Byte offset of the invalid structure.
        offset: u64,
        /// What is wrong.
        reason: String,
    },
    /// The writer was given something the format cannot represent.
    InvalidInput(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureError::Io(e) => write!(f, "I/O error: {e}"),
            CaptureError::BadMagic => write!(f, "not a .sp1cap file (bad magic)"),
            CaptureError::UnsupportedVersion { major, minor } => {
                write!(
                    f,
                    "unsupported .sp1cap version {major}.{minor} (this build reads {FORMAT_MAJOR}.x)"
                )
            }
            CaptureError::Truncated { offset, what } => {
                write!(f, "truncated {what} at byte {offset}")
            }
            CaptureError::TooLarge {
                offset,
                what,
                len,
                max,
            } => {
                write!(f, "{what} at byte {offset} is {len} bytes, limit is {max}")
            }
            CaptureError::Corrupt { offset, reason } => {
                write!(f, "corrupt data at byte {offset}: {reason}")
            }
            CaptureError::InvalidInput(msg) => write!(f, "cannot encode: {msg}"),
        }
    }
}

impl std::error::Error for CaptureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CaptureError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for CaptureError {
    fn from(e: io::Error) -> Self {
        CaptureError::Io(e)
    }
}

/// Read until `buf` is full or the input ends. Returns the bytes read.
fn read_fill<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn corrupt(offset: u64, reason: impl Into<String>) -> CaptureError {
    CaptureError::Corrupt {
        offset,
        reason: reason.into(),
    }
}

fn parse_header(buf: &[u8], base: u64) -> Result<Header, CaptureError> {
    let mut h = Header::default();
    let mut seen = BTreeSet::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let at = base + pos as u64;
        let rest = &buf[pos..];
        if rest.len() < 4 {
            return Err(corrupt(
                at,
                "header field shorter than its 4-byte tag and length",
            ));
        }
        let tag = u16::from_le_bytes([rest[0], rest[1]]);
        let len = usize::from(u16::from_le_bytes([rest[2], rest[3]]));
        let Some(value) = rest.get(4..4 + len) else {
            return Err(corrupt(
                at,
                format!(
                    "header field {tag} claims {len} bytes, only {} remain",
                    rest.len() - 4
                ),
            ));
        };
        if !seen.insert(tag) {
            return Err(corrupt(at, format!("duplicate header field {tag}")));
        }
        h.field_order.push(tag);
        let fixed = |n: usize| {
            if len == n {
                Ok(())
            } else {
                Err(corrupt(
                    at,
                    format!("header field {tag} must be {n} bytes, is {len}"),
                ))
            }
        };
        let utf8 = || {
            std::str::from_utf8(value)
                .map(str::to_owned)
                .map_err(|_| corrupt(at, format!("header field {tag} is not valid UTF-8")))
        };
        match tag {
            field::START_TIME => {
                fixed(8)?;
                let mut b = [0u8; 8];
                b.copy_from_slice(value);
                h.start_time_unix_ns = Some(i64::from_le_bytes(b));
            }
            field::NOMINAL_CLOCK => {
                fixed(4)?;
                h.nominal_clock_hz =
                    Some(proto::read_u32(value).map_err(|e| corrupt(at, e.to_string()))?);
            }
            field::SOURCE => h.source = Some(utf8()?),
            // Firmware version and pin map values use the sp1der-proto
            // encodings the device reports over USB (hard rule 2).
            field::FIRMWARE => {
                let fw = FirmwareVersion::decode(value)
                    .map_err(|_| corrupt(at, format!("header field {tag} is not valid UTF-8")))?;
                h.firmware = Some(fw.as_str().to_owned());
            }
            field::PIN_MAP => {
                let pins = PinMap::decode(value).map_err(|_| {
                    corrupt(at, format!("pin map length {len} is not a multiple of 2"))
                })?;
                h.pin_map = Some(pins.iter().collect());
            }
            _ => h.unknown_fields.push((tag, value.to_vec())),
        }
        pos += 4 + len;
    }
    Ok(h)
}

fn encode_header(h: &Header) -> Result<Vec<u8>, CaptureError> {
    // Present fields: known ones by tag, then unknown ones in their order.
    let mut fields: Vec<(u16, Vec<u8>)> = Vec::new();
    if let Some(t) = h.start_time_unix_ns {
        fields.push((field::START_TIME, t.to_le_bytes().to_vec()));
    }
    if let Some(hz) = h.nominal_clock_hz {
        fields.push((field::NOMINAL_CLOCK, hz.to_le_bytes().to_vec()));
    }
    if let Some(s) = &h.source {
        fields.push((field::SOURCE, s.as_bytes().to_vec()));
    }
    if let Some(s) = &h.firmware {
        fields.push((field::FIRMWARE, FirmwareVersion(s).as_bytes().to_vec()));
    }
    if let Some(pins) = &h.pin_map {
        let mut value = vec![0u8; PinMap::encoded_len(pins)];
        PinMap::encode(pins, &mut value)
            .map_err(|e| CaptureError::InvalidInput(format!("pin map: {e}")))?;
        fields.push((field::PIN_MAP, value));
    }
    let mut seen = BTreeSet::new();
    for (tag, value) in &h.unknown_fields {
        if (field::START_TIME..=field::PIN_MAP).contains(tag) || !seen.insert(*tag) {
            return Err(CaptureError::InvalidInput(format!(
                "unknown header field {tag} duplicates another field"
            )));
        }
        fields.push((*tag, value.clone()));
    }

    // Emit in the recorded order first, then whatever is left.
    let by_tag: BTreeMap<u16, &(u16, Vec<u8>)> = fields.iter().map(|f| (f.0, f)).collect();
    let mut emitted = BTreeSet::new();
    let mut ordered: Vec<&(u16, Vec<u8>)> = Vec::with_capacity(fields.len());
    for tag in &h.field_order {
        if let Some(f) = by_tag.get(tag)
            && emitted.insert(*tag)
        {
            ordered.push(f);
        }
    }
    for f in &fields {
        if emitted.insert(f.0) {
            ordered.push(f);
        }
    }

    let mut out = Vec::new();
    for (tag, value) in ordered {
        let len = u16::try_from(value.len()).map_err(|_| {
            CaptureError::InvalidInput(format!(
                "header field {tag} is {} bytes, limit is 65535",
                value.len()
            ))
        })?;
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(value);
    }
    if out.len() > MAX_HEADER_LEN as usize {
        return Err(CaptureError::InvalidInput(format!(
            "header is {} bytes, limit is {MAX_HEADER_LEN}",
            out.len()
        )));
    }
    Ok(out)
}

/// Streaming `.sp1cap` reader. Iterate it to get records.
///
/// After the first error the iterator ends.
pub struct CaptureReader<R> {
    inner: R,
    header: Header,
    version: (u16, u16),
    offset: u64,
    done: bool,
}

impl<R: Read> CaptureReader<R> {
    /// Read and validate the magic, version and header.
    pub fn new(mut inner: R) -> Result<Self, CaptureError> {
        let mut pre = [0u8; PREAMBLE_LEN as usize];
        let n = read_fill(&mut inner, &mut pre)?;
        // Check whatever magic bytes we have before reporting truncation, so
        // a short non-capture file reads as "bad magic".
        if pre[..n.min(8)] != MAGIC[..n.min(8)] {
            return Err(CaptureError::BadMagic);
        }
        if n < pre.len() {
            return Err(CaptureError::Truncated {
                offset: 0,
                what: "file preamble",
            });
        }
        let major = u16::from_le_bytes([pre[8], pre[9]]);
        let minor = u16::from_le_bytes([pre[10], pre[11]]);
        if major != FORMAT_MAJOR {
            return Err(CaptureError::UnsupportedVersion { major, minor });
        }
        let header_len = u32::from_le_bytes([pre[12], pre[13], pre[14], pre[15]]);
        if header_len > MAX_HEADER_LEN {
            return Err(CaptureError::TooLarge {
                offset: 12,
                what: "header",
                len: header_len.into(),
                max: MAX_HEADER_LEN.into(),
            });
        }
        let mut hbuf = vec![0u8; header_len as usize];
        if read_fill(&mut inner, &mut hbuf)? < hbuf.len() {
            return Err(CaptureError::Truncated {
                offset: PREAMBLE_LEN,
                what: "header",
            });
        }
        let mut header = parse_header(&hbuf, PREAMBLE_LEN)?;
        header.format_minor = minor;
        Ok(CaptureReader {
            inner,
            header,
            version: (major, minor),
            offset: PREAMBLE_LEN + u64::from(header_len),
            done: false,
        })
    }

    /// The parsed header.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The file's `(major, minor)` format version.
    pub fn version(&self) -> (u16, u16) {
        self.version
    }

    fn read_record(&mut self) -> Result<Option<Record>, CaptureError> {
        let start = self.offset;
        let mut pbuf = [0u8; RecordPrefix::LEN];
        let n = read_fill(&mut self.inner, &mut pbuf)?;
        if n == 0 {
            return Ok(None);
        }
        if n < pbuf.len() {
            return Err(CaptureError::Truncated {
                offset: start,
                what: "record prefix",
            });
        }
        let prefix = RecordPrefix::decode(&pbuf).map_err(|e| corrupt(start, e.to_string()))?;
        if prefix.body_len > MAX_RECORD_BODY {
            return Err(CaptureError::TooLarge {
                offset: start,
                what: "record body",
                len: prefix.body_len.into(),
                max: MAX_RECORD_BODY.into(),
            });
        }
        // Grow the buffer as data arrives instead of trusting the length
        // field, so a corrupt length on a short file allocates little.
        let mut body = Vec::new();
        (&mut self.inner)
            .take(u64::from(prefix.body_len))
            .read_to_end(&mut body)?;
        if body.len() < prefix.body_len as usize {
            return Err(CaptureError::Truncated {
                offset: start,
                what: "record body",
            });
        }
        self.offset = start + RecordPrefix::LEN as u64 + u64::from(prefix.body_len);
        let rec = match prefix.kind {
            RecordKind::TRANSACTION => {
                let (h, out, inp) = TransactionHeader::split_body(&body)
                    .map_err(|e| corrupt(start, format!("transaction: {e}")))?;
                Record::Transaction(Transaction {
                    timestamp_ns: h.timestamp_ns,
                    clock_hz: h.clock_hz,
                    cs: h.cs,
                    flags: h.flags,
                    out: out.to_vec(),
                    inp: inp.to_vec(),
                })
            }
            RecordKind::OVERFLOW => Record::Overflow(
                OverflowRecord::decode(&body)
                    .map_err(|e| corrupt(start, format!("overflow: {e}")))?,
            ),
            RecordKind::EDGE => Record::Edge(
                EdgeRecord::decode(&body).map_err(|e| corrupt(start, format!("edge: {e}")))?,
            ),
            RecordKind(kind) => Record::Unknown { kind, body },
        };
        Ok(Some(rec))
    }
}

impl<R: Read> Iterator for CaptureReader<R> {
    type Item = Result<Record, CaptureError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.read_record() {
            Ok(Some(r)) => Some(Ok(r)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// Streaming `.sp1cap` writer.
///
/// A capture read with [`CaptureReader`] and written back with the same
/// header and records is byte-identical to the original: field order,
/// unknown fields and records, empty fields and the minor version are kept.
pub struct CaptureWriter<W> {
    inner: W,
}

impl<W: Write> CaptureWriter<W> {
    /// Write the magic, version and header.
    pub fn new(mut inner: W, header: &Header) -> Result<Self, CaptureError> {
        let hbytes = encode_header(header)?;
        inner.write_all(&MAGIC)?;
        inner.write_all(&FORMAT_MAJOR.to_le_bytes())?;
        let minor = header.format_minor.max(FORMAT_MINOR);
        inner.write_all(&minor.to_le_bytes())?;
        inner.write_all(&(hbytes.len() as u32).to_le_bytes())?;
        inner.write_all(&hbytes)?;
        Ok(CaptureWriter { inner })
    }

    /// Append one record.
    pub fn write_record(&mut self, record: &Record) -> Result<(), CaptureError> {
        match record {
            Record::Transaction(t) => {
                let len = |v: &[u8], what: &str| {
                    u32::try_from(v.len()).map_err(|_| {
                        CaptureError::InvalidInput(format!("{what} has too many bytes"))
                    })
                };
                let h = TransactionHeader {
                    timestamp_ns: t.timestamp_ns,
                    clock_hz: t.clock_hz,
                    cs: t.cs,
                    flags: t.flags,
                    out_len: len(&t.out, "DO")?,
                    in_len: len(&t.inp, "DI")?,
                };
                let body_len = self.body_len(h.body_len())?;
                self.prefix(RecordKind::TRANSACTION, body_len)?;
                self.inner.write_all(&h.encode())?;
                self.inner.write_all(&t.out)?;
                self.inner.write_all(&t.inp)?;
            }
            Record::Overflow(o) => {
                self.prefix(RecordKind::OVERFLOW, OverflowRecord::LEN as u32)?;
                self.inner.write_all(&o.encode())?;
            }
            Record::Edge(e) => {
                self.prefix(RecordKind::EDGE, EdgeRecord::LEN as u32)?;
                self.inner.write_all(&e.encode())?;
            }
            Record::Unknown { kind, body } => {
                let k = RecordKind(*kind);
                if k == RecordKind::TRANSACTION
                    || k == RecordKind::OVERFLOW
                    || k == RecordKind::EDGE
                {
                    return Err(CaptureError::InvalidInput(format!(
                        "unknown record uses known kind {kind:#04x}"
                    )));
                }
                let body_len = self.body_len(body.len() as u64)?;
                self.prefix(k, body_len)?;
                self.inner.write_all(body)?;
            }
        }
        Ok(())
    }

    fn body_len(&self, len: u64) -> Result<u32, CaptureError> {
        if len > u64::from(MAX_RECORD_BODY) {
            return Err(CaptureError::InvalidInput(format!(
                "record body is {len} bytes, limit is {MAX_RECORD_BODY}"
            )));
        }
        Ok(len as u32)
    }

    fn prefix(&mut self, kind: RecordKind, body_len: u32) -> Result<(), CaptureError> {
        self.inner
            .write_all(&RecordPrefix { kind, body_len }.encode())?;
        Ok(())
    }

    /// Flush and return the inner writer.
    pub fn finish(mut self) -> Result<W, CaptureError> {
        self.inner.flush()?;
        Ok(self.inner)
    }
}

/// A whole capture held in memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capture {
    /// The header.
    pub header: Header,
    /// All records, in file order.
    pub records: Vec<Record>,
}

impl Capture {
    /// Read a whole capture. Fails on the first error.
    pub fn read_from<R: Read>(r: R) -> Result<Self, CaptureError> {
        let reader = CaptureReader::new(r)?;
        let header = reader.header().clone();
        let records = reader.collect::<Result<Vec<_>, _>>()?;
        Ok(Capture { header, records })
    }

    /// Parse a whole capture from bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CaptureError> {
        Self::read_from(bytes)
    }

    /// Write the capture.
    pub fn write_to<W: Write>(&self, w: W) -> Result<W, CaptureError> {
        let mut writer = CaptureWriter::new(w, &self.header)?;
        for r in &self.records {
            writer.write_record(r)?;
        }
        writer.finish()
    }

    /// Encode the capture to bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>, CaptureError> {
        self.write_to(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ChipSelect, Edge, Signal, tx_flags};

    fn sample() -> Capture {
        Capture {
            header: Header {
                start_time_unix_ns: Some(1_795_996_800_000_000_000),
                nominal_clock_hz: Some(16_000_000),
                source: Some("unit test".into()),
                firmware: Some("0.0.0-test".into()),
                pin_map: Some(vec![
                    PinAssignment {
                        signal: Signal::CLK,
                        gpio: 2,
                    },
                    PinAssignment {
                        signal: Signal(0x42),
                        gpio: 9,
                    },
                ]),
                unknown_fields: vec![(0x7001, vec![1, 2, 3])],
                // The order the writer uses for a new header, so the value
                // read back compares equal.
                field_order: vec![1, 2, 3, 4, 5, 0x7001],
                format_minor: FORMAT_MINOR,
            },
            records: vec![
                Record::tx(100, 27_000_000, ChipSelect(2), &[0, 0], &[0x04, 0x02]),
                Record::Transaction(Transaction {
                    timestamp_ns: 200,
                    clock_hz: 0,
                    cs: ChipSelect::NONE,
                    flags: tx_flags::TRUNCATED | 0x80,
                    out: vec![0xAA; 40],
                    inp: vec![],
                }),
                Record::Overflow(OverflowRecord {
                    timestamp_ns: 300,
                    lost: 7,
                }),
                Record::Edge(EdgeRecord {
                    timestamp_ns: 350,
                    signal: Signal::CS,
                    edge: Edge::Rising,
                }),
                Record::Unknown {
                    kind: 0x99,
                    body: vec![9; 5],
                },
                Record::tx(400, 1_000_000, ChipSelect(0), &[], &[]),
            ],
        }
    }

    #[test]
    fn round_trip() {
        let cap = sample();
        let bytes = cap.to_bytes().unwrap();
        assert_eq!(&bytes[..8], &MAGIC);
        let back = Capture::from_bytes(&bytes).unwrap();
        assert_eq!(back, cap);
        // Byte-identical when written again.
        assert_eq!(back.to_bytes().unwrap(), bytes);
    }

    /// Hand-build a file the way another (newer) writer might: minor
    /// version 3, an unknown field first, known fields out of tag order, an
    /// empty pin map and an unknown record kind.
    fn foreign_file() -> Vec<u8> {
        let mut header = Vec::new();
        let mut field = |tag: u16, value: &[u8]| {
            header.extend_from_slice(&tag.to_le_bytes());
            header.extend_from_slice(&(value.len() as u16).to_le_bytes());
            header.extend_from_slice(value);
        };
        field(0x7001, &[1, 2, 3]);
        field(field::SOURCE, b"other tool");
        field(field::PIN_MAP, &[]);
        field(field::NOMINAL_CLOCK, &8_000_000u32.to_le_bytes());
        field(field::FIRMWARE, b"");
        let mut b = MAGIC.to_vec();
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&3u16.to_le_bytes());
        b.extend_from_slice(&(header.len() as u32).to_le_bytes());
        b.extend_from_slice(&header);
        b.extend_from_slice(
            &RecordPrefix {
                kind: RecordKind(0x42),
                body_len: 2,
            }
            .encode(),
        );
        b.extend_from_slice(&[7, 7]);
        let mut cap = Capture::default();
        cap.records
            .push(Record::tx(5, 0, ChipSelect(2), &[1], &[2]));
        let tx_bytes = cap.to_bytes().unwrap();
        b.extend_from_slice(&tx_bytes[16..]);
        b
    }

    #[test]
    fn foreign_file_round_trips_byte_exact() {
        let bytes = foreign_file();
        let cap = Capture::from_bytes(&bytes).unwrap();
        assert_eq!(cap.header.format_minor, 3);
        assert_eq!(cap.header.pin_map, Some(vec![]));
        assert_eq!(cap.header.firmware.as_deref(), Some(""));
        assert_eq!(cap.header.field_order, vec![0x7001, 3, 5, 2, 4]);
        assert_eq!(cap.records.len(), 2);
        assert_eq!(cap.to_bytes().unwrap(), bytes);
    }

    #[test]
    fn writer_never_downgrades_or_invents_minor() {
        // An older minor in the header is written as the current one.
        let cap = Capture::default();
        let bytes = cap.to_bytes().unwrap();
        assert_eq!(u16::from_le_bytes([bytes[10], bytes[11]]), FORMAT_MINOR);
    }

    #[test]
    fn field_order_lists_missing_tags_and_new_fields_follow() {
        let h = Header {
            source: Some("s".into()),
            nominal_clock_hz: Some(1),
            // Tag 1 is listed but absent; tag 3 listed first.
            field_order: vec![1, 3],
            ..Header::default()
        };
        let bytes = Capture {
            header: h,
            records: vec![],
        }
        .to_bytes()
        .unwrap();
        let back = Capture::from_bytes(&bytes).unwrap();
        assert_eq!(back.header.field_order, vec![3, 2]);
    }

    #[test]
    fn empty_capture_round_trip() {
        let mut cap = Capture::default();
        cap.header.format_minor = FORMAT_MINOR;
        let bytes = cap.to_bytes().unwrap();
        assert_eq!(bytes.len(), 16);
        assert_eq!(Capture::from_bytes(&bytes).unwrap(), cap);
    }

    #[test]
    fn reader_reports_version() {
        let bytes = sample().to_bytes().unwrap();
        let r = CaptureReader::new(&bytes[..]).unwrap();
        assert_eq!(r.version(), (FORMAT_MAJOR, FORMAT_MINOR));
    }

    #[test]
    fn every_truncation_is_an_error_or_a_shorter_capture() {
        let cap = sample();
        let bytes = cap.to_bytes().unwrap();
        // Cutting exactly at a record boundary gives a valid, shorter file.
        let boundaries: Vec<usize> = (0..=cap.records.len())
            .map(|k| {
                Capture {
                    header: cap.header.clone(),
                    records: cap.records[..k].to_vec(),
                }
                .to_bytes()
                .unwrap()
                .len()
            })
            .collect();
        for cut in 0..bytes.len() {
            match Capture::from_bytes(&bytes[..cut]) {
                Ok(c) => {
                    let k = boundaries.iter().position(|&b| b == cut);
                    assert_eq!(
                        k,
                        Some(c.records.len()),
                        "cut at {cut} parsed but is not a boundary"
                    );
                    assert_eq!(c.records[..], cap.records[..c.records.len()]);
                }
                Err(_) => assert!(!boundaries.contains(&cut), "boundary cut {cut} failed"),
            }
        }
    }

    #[test]
    fn truncated_record_keeps_earlier_records() {
        let bytes = sample().to_bytes().unwrap();
        let r = CaptureReader::new(&bytes[..bytes.len() - 3]).unwrap();
        let items: Vec<_> = r.collect();
        assert_eq!(items.len(), 6);
        assert!(items[..5].iter().all(Result::is_ok));
        assert!(matches!(
            items[5],
            Err(CaptureError::Truncated {
                what: "record body",
                ..
            })
        ));
    }

    #[test]
    fn bad_magic_and_version() {
        assert!(matches!(
            Capture::from_bytes(b""),
            Err(CaptureError::Truncated { .. })
        ));
        assert!(matches!(
            Capture::from_bytes(b"hello world, not a capture"),
            Err(CaptureError::BadMagic)
        ));
        let mut bytes = sample().to_bytes().unwrap();
        bytes[8] = 2;
        assert!(matches!(
            Capture::from_bytes(&bytes),
            Err(CaptureError::UnsupportedVersion {
                major: 2,
                minor: FORMAT_MINOR
            })
        ));
        // A newer minor version is accepted.
        let mut bytes = sample().to_bytes().unwrap();
        bytes[10] = 5;
        let r = CaptureReader::new(&bytes[..]).unwrap();
        assert_eq!(r.version(), (1, 5));
    }

    #[test]
    fn oversized_lengths_are_rejected() {
        let mut bytes = Capture::default().to_bytes().unwrap();
        bytes[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            Capture::from_bytes(&bytes),
            Err(CaptureError::TooLarge { .. })
        ));

        let mut bytes = Capture::default().to_bytes().unwrap();
        bytes.extend_from_slice(
            &RecordPrefix {
                kind: RecordKind::TRANSACTION,
                body_len: u32::MAX,
            }
            .encode(),
        );
        assert!(matches!(
            Capture::from_bytes(&bytes),
            Err(CaptureError::TooLarge { .. })
        ));

        // Within the limit but longer than the file: truncated, small alloc.
        let mut bytes = Capture::default().to_bytes().unwrap();
        bytes.extend_from_slice(
            &RecordPrefix {
                kind: RecordKind::TRANSACTION,
                body_len: MAX_RECORD_BODY,
            }
            .encode(),
        );
        bytes.extend_from_slice(&[0; 30]);
        assert!(matches!(
            Capture::from_bytes(&bytes),
            Err(CaptureError::Truncated { offset: 16, .. })
        ));
    }

    #[test]
    fn corrupt_transaction_lengths() {
        let mut bytes = Capture::default().to_bytes().unwrap();
        let h = TransactionHeader {
            timestamp_ns: 0,
            clock_hz: 0,
            cs: ChipSelect(2),
            flags: 0,
            out_len: 1000,
            in_len: 0,
        };
        bytes.extend_from_slice(
            &RecordPrefix {
                kind: RecordKind::TRANSACTION,
                body_len: TransactionHeader::LEN as u32,
            }
            .encode(),
        );
        bytes.extend_from_slice(&h.encode());
        assert!(matches!(
            Capture::from_bytes(&bytes),
            Err(CaptureError::Corrupt { offset: 16, .. })
        ));
    }

    #[test]
    fn corrupt_edge_records() {
        let edge = |body: &[u8]| {
            let mut bytes = Capture::default().to_bytes().unwrap();
            bytes.extend_from_slice(
                &RecordPrefix {
                    kind: RecordKind::EDGE,
                    body_len: body.len() as u32,
                }
                .encode(),
            );
            bytes.extend_from_slice(body);
            Capture::from_bytes(&bytes)
        };
        let good = EdgeRecord {
            timestamp_ns: 9,
            signal: Signal::INT,
            edge: Edge::Falling,
        }
        .encode();
        assert_eq!(
            edge(&good).unwrap().records,
            vec![Record::Edge(EdgeRecord::decode(&good).unwrap())]
        );
        // Wrong length.
        assert!(matches!(
            edge(&good[..9]),
            Err(CaptureError::Corrupt { offset: 16, .. })
        ));
        // An edge direction outside the closed set.
        let mut bad = good;
        bad[9] = 2;
        assert!(matches!(
            edge(&bad),
            Err(CaptureError::Corrupt { offset: 16, .. })
        ));
    }

    #[test]
    fn corrupt_header_fields() {
        let with_header = |fields: &[u8]| {
            let mut b = MAGIC.to_vec();
            b.extend_from_slice(&1u16.to_le_bytes());
            b.extend_from_slice(&0u16.to_le_bytes());
            b.extend_from_slice(&(fields.len() as u32).to_le_bytes());
            b.extend_from_slice(fields);
            Capture::from_bytes(&b)
        };
        // Field shorter than tag+len.
        assert!(matches!(
            with_header(&[1, 0]),
            Err(CaptureError::Corrupt { .. })
        ));
        // Value longer than remaining header.
        assert!(matches!(
            with_header(&[3, 0, 10, 0, b'a']),
            Err(CaptureError::Corrupt { .. })
        ));
        // Wrong fixed size.
        assert!(matches!(
            with_header(&[2, 0, 2, 0, 1, 2]),
            Err(CaptureError::Corrupt { .. })
        ));
        // Invalid UTF-8.
        assert!(matches!(
            with_header(&[3, 0, 1, 0, 0xFF]),
            Err(CaptureError::Corrupt { .. })
        ));
        // Odd pin map.
        assert!(matches!(
            with_header(&[5, 0, 3, 0, 1, 2, 3]),
            Err(CaptureError::Corrupt { .. })
        ));
        // Duplicate field.
        assert!(matches!(
            with_header(&[3, 0, 1, 0, b'a', 3, 0, 1, 0, b'b']),
            Err(CaptureError::Corrupt { .. })
        ));
        // Header truncated by end of file.
        let mut b = MAGIC.to_vec();
        b.extend_from_slice(&[1, 0, 0, 0, 10, 0, 0, 0, 1]);
        assert!(matches!(
            Capture::from_bytes(&b),
            Err(CaptureError::Truncated { what: "header", .. })
        ));
    }

    #[test]
    fn writer_rejects_unrepresentable_input() {
        let h = Header {
            source: Some("x".repeat(70_000)),
            ..Header::default()
        };
        assert!(matches!(
            Capture {
                header: h,
                records: vec![]
            }
            .to_bytes(),
            Err(CaptureError::InvalidInput(_))
        ));

        let h = Header {
            unknown_fields: vec![(field::SOURCE, vec![])],
            ..Header::default()
        };
        assert!(matches!(
            Capture {
                header: h,
                records: vec![]
            }
            .to_bytes(),
            Err(CaptureError::InvalidInput(_))
        ));

        for kind in [RecordKind::OVERFLOW, RecordKind::EDGE] {
            let cap = Capture {
                header: Header::default(),
                records: vec![Record::Unknown {
                    kind: kind.0,
                    body: vec![],
                }],
            };
            assert!(matches!(cap.to_bytes(), Err(CaptureError::InvalidInput(_))));
        }
    }

    #[test]
    fn pseudo_random_corruption_never_panics() {
        let good = sample().to_bytes().unwrap();
        let mut state = 0x1234_5678_9abc_def0u64;
        for _ in 0..2_000 {
            let mut b = good.clone();
            for _ in 0..4 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let i = (state as usize) % b.len();
                b[i] = (state >> 32) as u8;
            }
            if let Ok(r) = CaptureReader::new(&b[..]) {
                for item in r {
                    let _ = item;
                }
            }
        }
    }
}
