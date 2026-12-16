//! Power-fail safe record framing for the firmware flash slots.
//!
//! The hardware layer stores each record in a whole 4 KiB sector. This module
//! only packs and validates the common header, CRC and generation selection so
//! it can be tested on the host.

use crate::prelude::*;

pub const MAGIC: u32 = 0x4D45_5453;
pub const VERSION: u16 = 2;
pub const LEGACY_VERSION: u16 = 1;
pub const HEADER_LEN: usize = 16;
pub const DEFAULT_MAX_PAYLOAD: usize = 4_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordHeader {
    pub magic: u32,
    pub version: u16,
    pub payload_len: u16,
    pub generation: u32,
    pub crc32: u32,
}

impl RecordHeader {
    pub fn new(payload: &[u8], generation: u32) -> Option<Self> {
        if payload.len() > DEFAULT_MAX_PAYLOAD {
            return None;
        }
        Some(Self {
            magic: MAGIC,
            version: VERSION,
            payload_len: payload.len() as u16,
            generation,
            crc32: crc32(payload),
        })
    }

    pub fn encode(self) -> [u8; HEADER_LEN] {
        let mut bytes = [0u8; HEADER_LEN];
        bytes[0..4].copy_from_slice(&self.magic.to_le_bytes());
        bytes[4..6].copy_from_slice(&self.version.to_le_bytes());
        bytes[6..8].copy_from_slice(&self.payload_len.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.generation.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.crc32.to_le_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let header = Self::decode_raw(bytes)?;
        (header.magic == MAGIC && header.version == VERSION).then_some(header)
    }

    fn decode_raw(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; HEADER_LEN] = bytes.get(..HEADER_LEN)?.try_into().ok()?;
        Some(Self {
            magic: u32::from_le_bytes(bytes[0..4].try_into().ok()?),
            version: u16::from_le_bytes(bytes[4..6].try_into().ok()?),
            payload_len: u16::from_le_bytes(bytes[6..8].try_into().ok()?),
            generation: u32::from_le_bytes(bytes[8..12].try_into().ok()?),
            crc32: u32::from_le_bytes(bytes[12..16].try_into().ok()?),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordMeta {
    pub sector: u16,
    pub generation: u32,
    pub payload_len: u16,
}

pub fn encode_record(generation: u32, payload: &[u8]) -> Option<Vec<u8>> {
    let header = RecordHeader::new(payload, generation)?;
    let mut record = Vec::with_capacity(HEADER_LEN + payload.len());
    record.extend_from_slice(&header.encode());
    record.extend_from_slice(payload);
    Some(record)
}

pub fn decode_record(record: &[u8], max_payload: usize) -> Option<(RecordHeader, &[u8])> {
    decode_record_compatible(record, max_payload, false)
}

pub fn decode_record_compatible(
    record: &[u8],
    max_payload: usize,
    allow_legacy: bool,
) -> Option<(RecordHeader, &[u8])> {
    let header = RecordHeader::decode_raw(record)?;
    let version_ok = header.magic == MAGIC
        && (header.version == VERSION || (allow_legacy && header.version == LEGACY_VERSION));
    if !version_ok {
        return None;
    }
    let payload_len = header.payload_len as usize;
    if payload_len > max_payload || payload_len > DEFAULT_MAX_PAYLOAD {
        return None;
    }
    let end = HEADER_LEN.checked_add(payload_len)?;
    let payload = record.get(HEADER_LEN..end)?;
    (crc32(payload) == header.crc32).then_some((header, payload))
}

pub fn select_latest(records: &[RecordMeta]) -> Option<RecordMeta> {
    records.iter().copied().max_by_key(|record| {
        (
            record.generation,
            core::cmp::Reverse(record.sector),
            record.payload_len,
        )
    })
}

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trip() {
        let payload = br#"{"ok":true}"#;
        let header = RecordHeader::new(payload, 7).unwrap();
        let encoded = header.encode();
        assert_eq!(RecordHeader::decode(&encoded), Some(header));
        assert_eq!(header.payload_len, payload.len() as u16);
        assert_eq!(header.crc32, crc32(payload));
    }

    #[test]
    fn header_rejects_bad_magic_and_version() {
        let payload = b"x";
        let header = RecordHeader::new(payload, 1).unwrap();
        let mut encoded = header.encode();
        encoded[0] ^= 0xFF;
        assert_eq!(RecordHeader::decode(&encoded), None);

        let mut encoded = header.encode();
        encoded[4] = 99;
        assert_eq!(RecordHeader::decode(&encoded), None);
    }

    #[test]
    fn rejects_previous_record_version() {
        let payload = b"legacy";
        let header = RecordHeader::new(payload, 1).unwrap();
        let mut encoded = header.encode();
        encoded[4] = 1;
        encoded[5] = 0;
        assert_eq!(RecordHeader::decode(&encoded), None);
    }

    #[test]
    fn legacy_record_only_decodes_when_explicitly_allowed() {
        let mut record = encode_record(1, b"legacy").unwrap();
        record[4..6].copy_from_slice(&LEGACY_VERSION.to_le_bytes());
        assert!(decode_record(&record, DEFAULT_MAX_PAYLOAD).is_none());
        assert!(decode_record_compatible(&record, DEFAULT_MAX_PAYLOAD, true).is_some());
    }

    #[test]
    fn record_with_kp_payload_round_trips() {
        let payload = [0x01, 0x02, 0xFC, 0x40];
        let record = encode_record(5, &payload).unwrap();
        let (_, decoded) = decode_record(&record, DEFAULT_MAX_PAYLOAD).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn crc32_matches_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn record_rejects_corrupted_payload() {
        let mut record = encode_record(3, b"payload").unwrap();
        record[HEADER_LEN] ^= 0x55;
        assert!(decode_record(&record, DEFAULT_MAX_PAYLOAD).is_none());
    }

    #[test]
    fn record_accepts_max_payload_and_rejects_oversize() {
        let payload = vec![0x5Au8; DEFAULT_MAX_PAYLOAD];
        let record = encode_record(1, &payload).unwrap();
        assert!(decode_record(&record, DEFAULT_MAX_PAYLOAD).is_some());

        let oversize = vec![0u8; DEFAULT_MAX_PAYLOAD + 1];
        assert!(RecordHeader::new(&oversize, 1).is_none());
    }

    #[test]
    fn latest_generation_wins() {
        let records = [
            RecordMeta {
                sector: 0,
                generation: 8,
                payload_len: 10,
            },
            RecordMeta {
                sector: 1,
                generation: 3,
                payload_len: 10,
            },
            RecordMeta {
                sector: 2,
                generation: 12,
                payload_len: 10,
            },
        ];
        assert_eq!(select_latest(&records).unwrap().generation, 12);
        assert_eq!(select_latest(&[]), None);
    }
}
