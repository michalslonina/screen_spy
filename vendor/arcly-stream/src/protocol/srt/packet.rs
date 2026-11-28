//! SRT packet header parsing (draft-sharabayko-srt §3).
//!
//! Every SRT packet opens with a 16-byte header. The high bit of the first word
//! selects the packet kind: `0` = data, `1` = control.

/// SRT control packet types (the 15-bit type field of a control header).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ControlType {
    /// `HANDSHAKE` (0x0000) — connection setup (induction/conclusion).
    Handshake,
    /// `KEEPALIVE` (0x0001).
    Keepalive,
    /// `ACK` (0x0002).
    Ack,
    /// `NAK` / loss report (0x0003).
    Nak,
    /// `SHUTDOWN` (0x0005) — peer is closing.
    Shutdown,
    /// `ACKACK` (0x0006).
    AckAck,
    /// Any other / vendor control type, carrying its raw type value.
    Other(u16),
}

impl ControlType {
    fn from_u16(v: u16) -> ControlType {
        match v {
            0x0000 => ControlType::Handshake,
            0x0001 => ControlType::Keepalive,
            0x0002 => ControlType::Ack,
            0x0003 => ControlType::Nak,
            0x0005 => ControlType::Shutdown,
            0x0006 => ControlType::AckAck,
            other => ControlType::Other(other),
        }
    }
}

/// A parsed SRT packet — its header fields and, for data packets, the payload
/// offset (always 16, the fixed header length).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SrtPacket {
    /// A control packet.
    Control {
        /// The control packet type.
        control_type: ControlType,
        /// Destination SRT socket id (last header word).
        dest_socket_id: u32,
    },
    /// A data packet carrying media (here: MPEG-TS) bytes.
    Data {
        /// 31-bit packet sequence number.
        sequence: u32,
        /// Destination SRT socket id.
        dest_socket_id: u32,
        /// Encryption key flag (`KK`): 0 = unencrypted, 1 = even key, 2 = odd.
        key_flag: u8,
        /// Whether the retransmit (`R`) bit is set (a NAK-driven replay).
        retransmit: bool,
        /// Offset at which the payload begins (16).
        payload_offset: usize,
    },
}

impl SrtPacket {
    /// Parse the 16-byte SRT header from `buf`. Returns `None` if `buf` is
    /// shorter than a header.
    pub fn parse(buf: &[u8]) -> Option<SrtPacket> {
        use crate::protocol::byteops::ByteReader;
        let mut r = ByteReader::new(buf);
        let word0 = r.u32_be()?;
        let word1 = r.u32_be()?;
        r.skip(4)?; // timestamp field
        let dest_socket_id = r.u32_be()?;

        if word0 & 0x8000_0000 == 0 {
            // Data packet: bit 0 is the control flag (0), bits 1..31 the seq num.
            // word1: PP(2) | O(1) | KK(2) | R(1) | Message Number(26).
            Some(SrtPacket::Data {
                sequence: word0 & 0x7FFF_FFFF,
                dest_socket_id,
                key_flag: ((word1 >> 27) & 0b11) as u8,
                retransmit: (word1 >> 26) & 1 != 0,
                payload_offset: 16,
            })
        } else {
            // Control packet: bits 1..15 = type, bits 16..31 = subtype.
            let control_type = ((word0 >> 16) & 0x7FFF) as u16;
            Some(SrtPacket::Control {
                control_type: ControlType::from_u16(control_type),
                dest_socket_id,
            })
        }
    }
}

/// Build an SRT **data packet** carrying `payload` (used by the egress caller).
///
/// Header words: `[0]` control-flag 0 + 31-bit sequence; `[1]` packet-position
/// `11` (solo) + order flag + `KK` key flag + `R` retransmit flag + 26-bit
/// message number; `[2]` timestamp (µs); `[3]` destination socket id. `payload`
/// follows at offset 16.
///
/// `key_flag` is the `KK` encryption selector (0 = clear, 1 = even key) and
/// `retransmit` sets the `R` bit for a NAK-driven replay.
pub fn build_data_packet(
    sequence: u32,
    message_number: u32,
    timestamp: u32,
    dest_socket_id: u32,
    key_flag: u8,
    retransmit: bool,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + payload.len());
    out.extend_from_slice(&(sequence & 0x7FFF_FFFF).to_be_bytes());
    // PP=11 (whole message in one packet) | O=1 (in order) | KK | R | msg number.
    let word1 = (0b11u32 << 30)
        | (1 << 29)
        | (((key_flag & 0b11) as u32) << 27)
        | ((retransmit as u32) << 26)
        | (message_number & 0x03FF_FFFF);
    out.extend_from_slice(&word1.to_be_bytes());
    out.extend_from_slice(&timestamp.to_be_bytes());
    out.extend_from_slice(&dest_socket_id.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(word0: u32, dest: u32) -> Vec<u8> {
        let mut b = word0.to_be_bytes().to_vec();
        b.extend_from_slice(&[0; 8]); // ts + msg fields
        b.extend_from_slice(&dest.to_be_bytes());
        b
    }

    #[test]
    fn parses_data_packet() {
        let pkt = SrtPacket::parse(&header(0x0000_002A, 99)).unwrap();
        assert_eq!(
            pkt,
            SrtPacket::Data {
                sequence: 42,
                dest_socket_id: 99,
                key_flag: 0,
                retransmit: false,
                payload_offset: 16,
            }
        );
    }

    #[test]
    fn built_data_packet_round_trips() {
        let payload = [0x47u8, 0x40, 0x00, 0x10, 0xAA, 0xBB]; // a tiny TS-ish chunk
        let pkt = build_data_packet(1234, 7, 90_000, 0xDEAD_BEEF, 1, true, &payload);
        match SrtPacket::parse(&pkt).unwrap() {
            SrtPacket::Data {
                sequence,
                dest_socket_id,
                key_flag,
                retransmit,
                payload_offset,
            } => {
                assert_eq!(sequence, 1234);
                assert_eq!(dest_socket_id, 0xDEAD_BEEF);
                assert_eq!(key_flag, 1, "even-key flag round-trips");
                assert!(retransmit, "retransmit bit round-trips");
                assert_eq!(&pkt[payload_offset..], &payload);
            }
            other => panic!("expected data packet, got {other:?}"),
        }
    }

    #[test]
    fn parses_control_handshake() {
        // Control flag set, type 0x0000 (handshake).
        let pkt = SrtPacket::parse(&header(0x8000_0000, 7)).unwrap();
        assert_eq!(
            pkt,
            SrtPacket::Control {
                control_type: ControlType::Handshake,
                dest_socket_id: 7,
            }
        );
    }

    #[test]
    fn parses_control_nak() {
        let pkt = SrtPacket::parse(&header(0x8003_0000, 1)).unwrap();
        match pkt {
            SrtPacket::Control { control_type, .. } => assert_eq!(control_type, ControlType::Nak),
            _ => panic!("expected control"),
        }
    }

    #[test]
    fn rejects_short_buffer() {
        assert!(SrtPacket::parse(&[0u8; 8]).is_none());
    }
}
