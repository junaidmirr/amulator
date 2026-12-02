//! Versioned, checksummed snapshot serialization primitives and `Snapshot` trait.

use std::fmt;

pub const CONTAINER_MAGIC: &[u8; 8] = b"AMSNAP01";
pub const CONTAINER_VERSION: u32 = 1;
pub const FLAG_ZSTD_RAM: u32 = 1 << 0;
pub const MAX_SECTIONS: usize = 256;
pub const MAX_RAM_BYTES: u64 = 32 * 1024 * 1024 * 1024;
const HEADER_LEN: usize = 32;
const SECTION_ENTRY_LEN: usize = 28;

/// Errors produced when saving or loading untrusted snapshot data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotError {
    BadMagic,
    UnsupportedVersion {
        expected: u32,
        got: u32,
    },
    ChecksumMismatch {
        what: &'static str,
        expected: u32,
        got: u32,
    },
    InvalidBounds(&'static str),
    InvalidData(String),
    MissingSection([u8; 4]),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic => write!(f, "invalid snapshot magic"),
            Self::UnsupportedVersion { expected, got } => {
                write!(
                    f,
                    "unsupported snapshot version {got} (expected {expected})"
                )
            }
            Self::ChecksumMismatch {
                what,
                expected,
                got,
            } => write!(
                f,
                "{what} checksum mismatch: expected 0x{expected:08x}, got 0x{got:08x}"
            ),
            Self::InvalidBounds(msg) => write!(f, "invalid snapshot bounds: {msg}"),
            Self::InvalidData(msg) => write!(f, "invalid snapshot data: {msg}"),
            Self::MissingSection(tag) => {
                let s = String::from_utf8_lossy(tag);
                write!(f, "missing snapshot section '{s}'")
            }
        }
    }
}

impl std::error::Error for SnapshotError {}

pub type Result<T> = std::result::Result<T, SnapshotError>;

/// Trait implemented by VMM devices to serialize and restore their state.
pub trait Snapshot {
    fn snapshot_version(&self) -> u32 {
        1
    }

    fn save_state(&self, w: &mut SnapshotWriter) -> Result<()>;

    fn restore_state(&mut self, r: &mut SnapshotReader<'_>, version: u32) -> Result<()>;
}

/// Standard IEEE CRC-32 (0xEDB88320).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Little-endian writer for snapshot payloads.
#[derive(Debug, Default)]
pub struct SnapshotWriter {
    buf: Vec<u8>,
}

impl SnapshotWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    pub fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn write_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    pub fn write_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        let len = u32::try_from(bytes.len())
            .map_err(|_| SnapshotError::InvalidBounds("byte slice exceeds u32::MAX"))?;
        self.write_u32(len);
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    pub fn write_raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn write_str(&mut self, s: &str) -> Result<()> {
        self.write_bytes(s.as_bytes())
    }
}

/// Bounds-checked little-endian reader for untrusted snapshot payloads.
pub struct SnapshotReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> SnapshotReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(SnapshotError::InvalidBounds("reader offset overflow"))?;
        if end > self.buf.len() {
            return Err(SnapshotError::InvalidBounds("unexpected EOF in section"));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    pub fn read_u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn read_bool(&mut self) -> Result<bool> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(SnapshotError::InvalidData(format!(
                "invalid bool byte {other}"
            ))),
        }
    }

    pub fn read_u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    pub fn read_u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    pub fn read_u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    pub fn read_raw(&mut self, len: usize) -> Result<&'a [u8]> {
        self.take(len)
    }

    pub fn read_bytes(&mut self, max_len: usize) -> Result<Vec<u8>> {
        let len = self.read_u32()? as usize;
        if len > max_len {
            return Err(SnapshotError::InvalidBounds("byte slice exceeds max_len"));
        }
        Ok(self.take(len)?.to_vec())
    }

    pub fn read_str(&mut self, max_len: usize) -> Result<String> {
        let bytes = self.read_bytes(max_len)?;
        String::from_utf8(bytes)
            .map_err(|e| SnapshotError::InvalidData(format!("invalid UTF-8 string: {e}")))
    }

    pub fn finish(&self) -> Result<()> {
        if self.pos != self.buf.len() {
            return Err(SnapshotError::InvalidBounds("trailing bytes in section"));
        }
        Ok(())
    }
}

/// A single tagged section in `state.amsnap`.
#[derive(Debug, Clone)]
pub struct Section<'a> {
    pub tag: [u8; 4],
    pub version: u32,
    pub payload: &'a [u8],
}

/// Owned section for building a snapshot container.
#[derive(Debug, Clone)]
pub struct OwnedSection {
    pub tag: [u8; 4],
    pub version: u32,
    pub payload: Vec<u8>,
}

/// Encodes `AMSNAP01` container with header CRC-32 and per-section CRC-32.
pub fn encode_container(flags: u32, ram_size: u64, sections: &[OwnedSection]) -> Result<Vec<u8>> {
    if sections.len() > MAX_SECTIONS {
        return Err(SnapshotError::InvalidBounds("too many sections"));
    }
    if ram_size == 0 || !ram_size.is_multiple_of(4096) || ram_size > MAX_RAM_BYTES {
        return Err(SnapshotError::InvalidBounds("invalid ram_size"));
    }
    let table_len = sections.len() * SECTION_ENTRY_LEN;
    let data_start = HEADER_LEN + table_len;
    let total_payload: usize = sections.iter().map(|s| s.payload.len()).sum();

    let mut out = Vec::with_capacity(data_start + total_payload);
    out.extend_from_slice(CONTAINER_MAGIC);
    out.extend_from_slice(&CONTAINER_VERSION.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&ram_size.to_le_bytes());
    out.extend_from_slice(&(sections.len() as u32).to_le_bytes());
    let hdr_crc = crc32(&out[..28]);
    out.extend_from_slice(&hdr_crc.to_le_bytes());

    let mut cur_offset = data_start as u64;
    for sec in sections {
        out.extend_from_slice(&sec.tag);
        out.extend_from_slice(&sec.version.to_le_bytes());
        out.extend_from_slice(&cur_offset.to_le_bytes());
        out.extend_from_slice(&(sec.payload.len() as u64).to_le_bytes());
        out.extend_from_slice(&crc32(&sec.payload).to_le_bytes());
        cur_offset += sec.payload.len() as u64;
    }
    for sec in sections {
        out.extend_from_slice(&sec.payload);
    }
    Ok(out)
}

/// Decoded snapshot container header + validated sections.
pub struct DecodedContainer<'a> {
    pub flags: u32,
    pub ram_size: u64,
    pub sections: Vec<Section<'a>>,
}

impl<'a> DecodedContainer<'a> {
    pub fn find(&self, tag: [u8; 4]) -> Result<&Section<'a>> {
        self.sections
            .iter()
            .find(|s| s.tag == tag)
            .ok_or(SnapshotError::MissingSection(tag))
    }
}

/// Validates and decodes an untrusted `AMSNAP01` container buffer.
pub fn decode_container(buf: &[u8]) -> Result<DecodedContainer<'_>> {
    if buf.len() < HEADER_LEN {
        return Err(SnapshotError::InvalidBounds(
            "container shorter than header",
        ));
    }
    if &buf[0..8] != CONTAINER_MAGIC {
        return Err(SnapshotError::BadMagic);
    }
    let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
    if version != CONTAINER_VERSION {
        return Err(SnapshotError::UnsupportedVersion {
            expected: CONTAINER_VERSION,
            got: version,
        });
    }
    let stored_hdr_crc = u32::from_le_bytes(buf[28..32].try_into().unwrap());
    let calc_hdr_crc = crc32(&buf[0..28]);
    if stored_hdr_crc != calc_hdr_crc {
        return Err(SnapshotError::ChecksumMismatch {
            what: "container header",
            expected: stored_hdr_crc,
            got: calc_hdr_crc,
        });
    }

    let flags = u32::from_le_bytes(buf[12..16].try_into().unwrap());
    let ram_size = u64::from_le_bytes(buf[16..24].try_into().unwrap());
    let section_count = u32::from_le_bytes(buf[24..28].try_into().unwrap()) as usize;
    if ram_size == 0 || !ram_size.is_multiple_of(4096) || ram_size > MAX_RAM_BYTES {
        return Err(SnapshotError::InvalidBounds("ram_size out of range"));
    }
    if section_count > MAX_SECTIONS {
        return Err(SnapshotError::InvalidBounds("section_count exceeds max"));
    }
    let table_end = HEADER_LEN
        .checked_add(section_count * SECTION_ENTRY_LEN)
        .ok_or(SnapshotError::InvalidBounds("section table overflow"))?;
    if table_end > buf.len() {
        return Err(SnapshotError::InvalidBounds("truncated section table"));
    }

    let mut sections = Vec::with_capacity(section_count);
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(section_count);
    for i in 0..section_count {
        let base = HEADER_LEN + i * SECTION_ENTRY_LEN;
        let tag: [u8; 4] = buf[base..base + 4].try_into().unwrap();
        let sec_ver = u32::from_le_bytes(buf[base + 4..base + 8].try_into().unwrap());
        let offset = u64::from_le_bytes(buf[base + 8..base + 16].try_into().unwrap());
        let length = u64::from_le_bytes(buf[base + 16..base + 24].try_into().unwrap());
        let expected_crc = u32::from_le_bytes(buf[base + 24..base + 28].try_into().unwrap());

        let end = offset
            .checked_add(length)
            .ok_or(SnapshotError::InvalidBounds(
                "section offset+length overflow",
            ))?;
        if offset < table_end as u64 || end > buf.len() as u64 {
            return Err(SnapshotError::InvalidBounds("section out of file bounds"));
        }
        let start_u = offset as usize;
        let end_u = end as usize;
        for &(ps, pe) in &ranges {
            if start_u < pe && ps < end_u {
                return Err(SnapshotError::InvalidBounds("overlapping sections"));
            }
        }
        ranges.push((start_u, end_u));

        let payload = &buf[start_u..end_u];
        let got_crc = crc32(payload);
        if got_crc != expected_crc {
            return Err(SnapshotError::ChecksumMismatch {
                what: "section payload",
                expected: expected_crc,
                got: got_crc,
            });
        }
        sections.push(Section {
            tag,
            version: sec_ver,
            payload,
        });
    }

    Ok(DecodedContainer {
        flags,
        ram_size,
        sections,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_roundtrip_and_untrusted_rejection() {
        let mut w = SnapshotWriter::new();
        w.write_u32(42);
        w.write_str("hello").unwrap();
        let bytes = encode_container(
            0,
            64 * 1024 * 1024,
            &[OwnedSection {
                tag: *b"TEST",
                version: 1,
                payload: w.into_vec(),
            }],
        )
        .unwrap();

        let dec = decode_container(&bytes).unwrap();
        assert_eq!(dec.ram_size, 64 * 1024 * 1024);
        let sec = dec.find(*b"TEST").unwrap();
        let mut r = SnapshotReader::new(sec.payload);
        assert_eq!(r.read_u32().unwrap(), 42);
        assert_eq!(r.read_str(64).unwrap(), "hello");
        r.finish().unwrap();

        // Corrupt magic
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert_eq!(decode_container(&bad).err(), Some(SnapshotError::BadMagic));

        // Wrong version (with updated header CRC)
        let mut bad_ver = bytes.clone();
        bad_ver[8..12].copy_from_slice(&99u32.to_le_bytes());
        assert!(matches!(
            decode_container(&bad_ver),
            Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                got: 99
            })
        ));

        // Truncated
        assert!(decode_container(&bytes[..bytes.len() - 1]).is_err());

        // Corrupt payload byte
        let mut bad_pay = bytes.clone();
        let last = bad_pay.len() - 1;
        bad_pay[last] ^= 0xff;
        assert!(matches!(
            decode_container(&bad_pay),
            Err(SnapshotError::ChecksumMismatch { .. })
        ));
    }
}
