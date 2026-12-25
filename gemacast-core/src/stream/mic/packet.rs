use crate::audio::{
    FORMAT_FLAG_SIZE, FORMAT_OPUS, FORMAT_SILENCE, FORMAT_UNCOMPRESSED, MAX_OPUS_PACKET_SIZE,
    SEQ_NUM_SIZE,
};
use crate::control::types::StreamDirection;
use crate::control::SessionGeneration;
use crate::domain::types::DeviceId;
use crate::jitter::RawPacket;
use crate::stream::player::packet::parse_packet;

pub const MIC_UDP_MAGIC: &[u8; 4] = b"GMIC";
pub const MIC_UDP_VERSION: u8 = 1;

const UDP_FIXED_OVERHEAD: usize = 4 + 1 + 1 + 2 + 8 + 2;
const AUDIO_HEADER_LEN: usize = SEQ_NUM_SIZE + FORMAT_FLAG_SIZE;

#[derive(Debug)]
pub struct ParsedMicDatagram<'a> {
    pub device_id: &'a str,
    pub session_token: &'a str,
    pub generation: SessionGeneration,
    pub direction: StreamDirection,
    pub inner_packet: &'a [u8],
}

fn direction_to_byte(direction: StreamDirection) -> u8 {
    match direction {
        StreamDirection::PcToPhone => 0,
        StreamDirection::PhoneToPc => 1,
    }
}

fn byte_to_direction(byte: u8) -> Result<StreamDirection, String> {
    match byte {
        0 => Ok(StreamDirection::PcToPhone),
        1 => Ok(StreamDirection::PhoneToPc),
        other => Err(format!("invalid microphone direction byte: {other}")),
    }
}

pub fn parse_mic_audio_packet(bytes: &[u8]) -> Option<RawPacket> {
    if bytes.len() < AUDIO_HEADER_LEN || bytes.len() > AUDIO_HEADER_LEN + MAX_OPUS_PACKET_SIZE {
        return None;
    }
    match bytes[SEQ_NUM_SIZE] {
        FORMAT_OPUS | FORMAT_UNCOMPRESSED | FORMAT_SILENCE => {
            parse_packet(bytes, bytes.len())
        }
        _ => None,
    }
}

pub fn encode_mic_udp_datagram(
    device_id: &DeviceId,
    session_token: &str,
    generation: SessionGeneration,
    direction: StreamDirection,
    inner_packet: &[u8],
) -> Result<Vec<u8>, String> {
    let device_bytes = device_id.0.as_bytes();
    if device_bytes.is_empty() || device_bytes.len() > 128 {
        return Err(format!(
            "invalid device id byte length {} (expected 1..=128)",
            device_bytes.len()
        ));
    }
    let token_bytes = session_token.as_bytes();
    if token_bytes.is_empty() || token_bytes.len() > 255 {
        return Err(format!(
            "invalid session token byte length {} (expected 1..=255)",
            token_bytes.len()
        ));
    }
    if generation.0 == 0 {
        return Err("session generation must be non-zero".to_string());
    }
    if parse_mic_audio_packet(inner_packet).is_none() {
        return Err("invalid inner microphone audio packet".to_string());
    }

    let mut out = Vec::with_capacity(
        UDP_FIXED_OVERHEAD + device_bytes.len() + token_bytes.len() + inner_packet.len(),
    );
    out.extend_from_slice(MIC_UDP_MAGIC);
    out.push(MIC_UDP_VERSION);
    out.push(direction_to_byte(direction));
    out.extend_from_slice(&(device_bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(device_bytes);
    out.extend_from_slice(&generation.0.to_be_bytes());
    out.extend_from_slice(&(token_bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(token_bytes);
    out.extend_from_slice(inner_packet);
    Ok(out)
}

pub fn parse_mic_udp_datagram(buf: &[u8]) -> Result<ParsedMicDatagram<'_>, String> {
    let min_len = UDP_FIXED_OVERHEAD + AUDIO_HEADER_LEN;
    if buf.len() < min_len {
        return Err(format!("microphone datagram too short: {} bytes", buf.len()));
    }
    if &buf[..4] != MIC_UDP_MAGIC {
        return Err("invalid microphone datagram magic".to_string());
    }
    if buf[4] != MIC_UDP_VERSION {
        return Err(format!("unsupported microphone datagram version: {}", buf[4]));
    }
    let direction = byte_to_direction(buf[5])?;
    let mut offset = 6usize;

    let device_len = u16::from_be_bytes([buf[offset], buf[offset + 1]]) as usize;
    offset += 2;
    if !(1..=128).contains(&device_len) || buf.len() < offset + device_len + 8 + 2 {
        return Err("invalid or truncated device id field in microphone datagram".to_string());
    }
    let device_id = std::str::from_utf8(&buf[offset..offset + device_len])
        .map_err(|e| format!("invalid UTF-8 in device id: {e}"))?;
    offset += device_len;

    let generation = u64::from_be_bytes(
        buf[offset..offset + 8]
            .try_into()
            .map_err(|_| "invalid generation bytes".to_string())?,
    );
    offset += 8;
    if generation == 0 {
        return Err("session generation must be non-zero".to_string());
    }

    let token_len = u16::from_be_bytes([buf[offset], buf[offset + 1]]) as usize;
    offset += 2;
    if !(1..=255).contains(&token_len) || buf.len() < offset + token_len + AUDIO_HEADER_LEN {
        return Err("invalid or truncated token field in microphone datagram".to_string());
    }
    let session_token = std::str::from_utf8(&buf[offset..offset + token_len])
        .map_err(|e| format!("invalid UTF-8 in session token: {e}"))?;
    offset += token_len;

    let inner_packet = &buf[offset..];
    if parse_mic_audio_packet(inner_packet).is_none() {
        return Err("invalid inner audio packet in microphone datagram".to_string());
    }

    Ok(ParsedMicDatagram {
        device_id,
        session_token,
        generation: SessionGeneration(generation),
        direction,
        inner_packet,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inner_packet(format: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = 9u64.to_be_bytes().to_vec();
        v.push(format);
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn udp_datagram_roundtrip() {
        let inner = inner_packet(FORMAT_OPUS, &[1, 2, 3, 4, 5]);
        for direction in [StreamDirection::PcToPhone, StreamDirection::PhoneToPc] {
            let bytes = encode_mic_udp_datagram(
                &DeviceId("phone-xyz".to_string()),
                "secret-token",
                SessionGeneration(99),
                direction,
                &inner,
            )
            .unwrap();
            let parsed = parse_mic_udp_datagram(&bytes).unwrap();
            assert_eq!(parsed.device_id, "phone-xyz");
            assert_eq!(parsed.session_token, "secret-token");
            assert_eq!(parsed.generation, SessionGeneration(99));
            assert_eq!(parsed.direction, direction);
            assert_eq!(parsed.inner_packet, &inner[..]);
        }
    }

    #[test]
    fn udp_datagram_rejects_corruption() {
        let inner = inner_packet(FORMAT_OPUS, &[1, 2, 3]);
        let bytes = encode_mic_udp_datagram(
            &DeviceId("dev".to_string()),
            "tok",
            SessionGeneration(5),
            StreamDirection::PhoneToPc,
            &inner,
        )
        .unwrap();

        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert!(parse_mic_udp_datagram(&bad_magic).is_err());

        let mut bad_version = bytes.clone();
        bad_version[4] = 2;
        assert!(parse_mic_udp_datagram(&bad_version).is_err());

        let mut bad_dir = bytes.clone();
        bad_dir[5] = 3;
        assert!(parse_mic_udp_datagram(&bad_dir).is_err());

        assert!(parse_mic_udp_datagram(&bytes[..bytes.len() - 5]).is_err());

        let mut dev_len_zero = bytes.clone();
        dev_len_zero[6..8].copy_from_slice(&0u16.to_be_bytes());
        assert!(parse_mic_udp_datagram(&dev_len_zero).is_err());

        let mut dev_len_huge = bytes.clone();
        dev_len_huge[6..8].copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(parse_mic_udp_datagram(&dev_len_huge).is_err());

        // Corrupt token length: offset = 6 + 2 + dev_len + 8
        let tok_len_pos = 8 + 3 + 8;
        let mut bad_tok_len = bytes.clone();
        bad_tok_len[tok_len_pos..tok_len_pos + 2].copy_from_slice(&300u16.to_be_bytes());
        assert!(parse_mic_udp_datagram(&bad_tok_len).is_err());

        let mut bad_utf8 = bytes.clone();
        bad_utf8[8] = 0xFF;
        assert!(parse_mic_udp_datagram(&bad_utf8).is_err());

        let mut bad_inner_flag = bytes.clone();
        let inner_flag_pos = tok_len_pos + 2 + 3 + 8;
        bad_inner_flag[inner_flag_pos] = 99;
        assert!(parse_mic_udp_datagram(&bad_inner_flag).is_err());

        assert!(encode_mic_udp_datagram(
            &DeviceId("dev".to_string()),
            "tok",
            SessionGeneration(5),
            StreamDirection::PhoneToPc,
            &[0u8; 4],
        )
        .is_err());
    }

    #[test]
    fn parse_mic_audio_packet_bounds_and_flags() {
        assert!(parse_mic_audio_packet(&[0u8; 8]).is_none());
        assert!(parse_mic_audio_packet(&[0u8; 9 + MAX_OPUS_PACKET_SIZE + 1]).is_none());

        let mut unknown = vec![0u8; 9];
        unknown[8] = 77;
        assert!(parse_mic_audio_packet(&unknown).is_none());

        let opus = inner_packet(FORMAT_OPUS, &[10, 20, 30]);
        let pkt = parse_mic_audio_packet(&opus).unwrap();
        assert_eq!(pkt.seq_num, 9);
        assert!(!pkt.is_silence);
        assert!(!pkt.is_uncompressed);
        assert_eq!(pkt.payload_len, 3);

        let silence = inner_packet(FORMAT_SILENCE, &[]);
        let pkt = parse_mic_audio_packet(&silence).unwrap();
        assert!(pkt.is_silence);
        assert_eq!(pkt.payload_len, 0);

        let uncompressed = inner_packet(FORMAT_UNCOMPRESSED, &[0; 8]);
        assert!(parse_mic_audio_packet(&uncompressed).is_some());
    }
}
