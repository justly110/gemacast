use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

use crate::control::types::StreamDirection;
use crate::control::{SessionAuthorizer, SessionGeneration};
use crate::domain::types::DeviceId;

pub const ADB_MIC_HANDSHAKE_VERSION: u8 = 2;

#[cfg(test)]
const HEADER_FIXED_LEN: usize = 6 + 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbMicHandshake {
    pub device_id: DeviceId,
    pub session_token: String,
    pub generation: SessionGeneration,
    pub direction: StreamDirection,
}

fn direction_byte(direction: StreamDirection) -> u8 {
    match direction {
        StreamDirection::PcToPhone => 0,
        StreamDirection::PhoneToPc => 1,
    }
}

fn parse_direction(byte: u8) -> Result<StreamDirection, String> {
    match byte {
        0 => Ok(StreamDirection::PcToPhone),
        1 => Ok(StreamDirection::PhoneToPc),
        other => Err(format!("invalid ADB mic handshake direction byte: {other}")),
    }
}

pub fn encode_adb_mic_handshake(
    device_id: &DeviceId,
    session_token: &str,
    generation: SessionGeneration,
    direction: StreamDirection,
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

    let mut out = Vec::with_capacity(12 + device_bytes.len() + token_bytes.len());
    out.push(ADB_MIC_HANDSHAKE_VERSION);
    out.push(direction_byte(direction));
    out.push(device_bytes.len() as u8);
    out.extend_from_slice(device_bytes);
    out.push(token_bytes.len() as u8);
    out.extend_from_slice(token_bytes);
    out.extend_from_slice(&generation.0.to_be_bytes());
    Ok(out)
}

#[cfg(test)]
fn decode_handshake_bytes(buf: &[u8]) -> Result<AdbMicHandshake, String> {
    if buf.len() < HEADER_FIXED_LEN {
        return Err(format!(
            "ADB mic handshake too short: {} bytes",
            buf.len()
        ));
    }
    if buf[0] != ADB_MIC_HANDSHAKE_VERSION {
        return Err(format!("unsupported ADB mic handshake version: {}", buf[0]));
    }
    let direction = parse_direction(buf[1])?;
    let mut offset = 2usize;

    let device_len = buf[offset] as usize;
    offset += 1;
    if !(1..=128).contains(&device_len) {
        return Err(format!("invalid device id length in handshake: {device_len}"));
    }
    if buf.len() < offset + device_len + 1 + 8 {
        return Err("truncated ADB mic handshake device field".to_string());
    }
    let device_id = std::str::from_utf8(&buf[offset..offset + device_len])
        .map_err(|e| format!("invalid UTF-8 in device id: {e}"))?
        .to_string();
    offset += device_len;

    let token_len = buf[offset] as usize;
    offset += 1;
    if !(1..=255).contains(&token_len) {
        return Err(format!("invalid token length in handshake: {token_len}"));
    }
    if buf.len() < offset + token_len + 8 {
        return Err("truncated ADB mic handshake token field".to_string());
    }
    let session_token = std::str::from_utf8(&buf[offset..offset + token_len])
        .map_err(|e| format!("invalid UTF-8 in session token: {e}"))?
        .to_string();
    offset += token_len;

    if buf.len() < offset + 8 {
        return Err("truncated ADB mic handshake generation field".to_string());
    }
    let generation = u64::from_be_bytes(
        buf[offset..offset + 8]
            .try_into()
            .map_err(|_| "invalid generation bytes".to_string())?,
    );
    offset += 8;
    if offset != buf.len() {
        return Err(format!(
            "unexpected trailing bytes in ADB mic handshake: {}",
            buf.len() - offset
        ));
    }
    if generation == 0 {
        return Err("session generation must be non-zero".to_string());
    }

    Ok(AdbMicHandshake {
        device_id: DeviceId(device_id),
        session_token,
        generation: SessionGeneration(generation),
        direction,
    })
}

pub async fn read_adb_mic_handshake(stream: &mut TcpStream) -> Result<AdbMicHandshake, String> {
    read_adb_mic_handshake_with_timeout(stream, Duration::from_secs(3)).await
}

pub async fn read_adb_mic_handshake_with_timeout(
    stream: &mut TcpStream,
    timeout: Duration,
) -> Result<AdbMicHandshake, String> {
    tokio::time::timeout(timeout, read_handshake_from_stream(stream))
        .await
        .map_err(|_| "timed out reading ADB microphone handshake".to_string())?
}

async fn read_handshake_from_stream(stream: &mut TcpStream) -> Result<AdbMicHandshake, String> {
    let mut fixed = [0u8; 2];
    stream
        .read_exact(&mut fixed)
        .await
        .map_err(|e| format!("failed reading handshake header: {e}"))?;
    if fixed[0] != ADB_MIC_HANDSHAKE_VERSION {
        return Err(format!(
            "unsupported ADB mic handshake version: {}",
            fixed[0]
        ));
    }
    let direction = parse_direction(fixed[1])?;

    let mut len_buf = [0u8; 1];
    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| format!("failed reading device id length: {e}"))?;
    let device_len = len_buf[0] as usize;
    if !(1..=128).contains(&device_len) {
        return Err(format!("invalid device id length in handshake: {device_len}"));
    }
    let mut device_buf = vec![0u8; device_len];
    stream
        .read_exact(&mut device_buf)
        .await
        .map_err(|e| format!("failed reading device id bytes: {e}"))?;
    let device_str = std::str::from_utf8(&device_buf)
        .map_err(|e| format!("invalid UTF-8 in device id: {e}"))?
        .to_string();

    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| format!("failed reading token length: {e}"))?;
    let token_len = len_buf[0] as usize;
    if !(1..=255).contains(&token_len) {
        return Err(format!("invalid token length in handshake: {token_len}"));
    }
    let mut token_buf = vec![0u8; token_len];
    stream
        .read_exact(&mut token_buf)
        .await
        .map_err(|e| format!("failed reading token bytes: {e}"))?;
    let token_str = std::str::from_utf8(&token_buf)
        .map_err(|e| format!("invalid UTF-8 in session token: {e}"))?
        .to_string();

    let mut gen_buf = [0u8; 8];
    stream
        .read_exact(&mut gen_buf)
        .await
        .map_err(|e| format!("failed reading generation: {e}"))?;
    let generation = u64::from_be_bytes(gen_buf);
    if generation == 0 {
        return Err("session generation must be non-zero".to_string());
    }

    Ok(AdbMicHandshake {
        device_id: DeviceId(device_str),
        session_token: token_str,
        generation: SessionGeneration(generation),
        direction,
    })
}

pub fn authorize_adb_mic_handshake(
    authorizer: &SessionAuthorizer,
    handshake: &AdbMicHandshake,
) -> bool {
    if handshake.direction != StreamDirection::PhoneToPc || handshake.generation.0 == 0 {
        return false;
    }
    authorizer
        .authenticate(
            &handshake.device_id,
            StreamDirection::PhoneToPc,
            &handshake.session_token,
        )
        .is_some_and(|session| {
            session.generation == handshake.generation
                && session.direction == StreamDirection::PhoneToPc
        })
        && authorizer.is_current(
            &handshake.device_id,
            StreamDirection::PhoneToPc,
            handshake.generation,
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};

    fn make_handshake(direction: StreamDirection) -> (SessionAuthorizer, DeviceId, AdbMicHandshake) {
        let authorizer = SessionAuthorizer::default();
        let device_id = DeviceId("phone-abc".to_string());
        let (token, generation) = authorizer.issue(device_id.clone(), direction).unwrap();
        let handshake = AdbMicHandshake {
            device_id: device_id.clone(),
            session_token: token,
            generation,
            direction,
        };
        (authorizer, device_id, handshake)
    }

    #[test]
    fn handshake_roundtrip_preserves_direction_and_fields() {
        for direction in [StreamDirection::PhoneToPc, StreamDirection::PcToPhone] {
            let (_auth, _dev, expected) = make_handshake(direction);
            let bytes = encode_adb_mic_handshake(
                &expected.device_id,
                &expected.session_token,
                expected.generation,
                expected.direction,
            )
            .unwrap();
            let decoded = decode_handshake_bytes(&bytes).unwrap();
            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn handshake_authorization_rules() {
        let (authorizer, device_id, mut handshake) = make_handshake(StreamDirection::PhoneToPc);
        assert!(authorize_adb_mic_handshake(&authorizer, &handshake));

        handshake.direction = StreamDirection::PcToPhone;
        assert!(!authorize_adb_mic_handshake(&authorizer, &handshake));
        handshake.direction = StreamDirection::PhoneToPc;

        let mut wrong_token = handshake.clone();
        wrong_token.session_token = "wrong-token".to_string();
        assert!(!authorize_adb_mic_handshake(&authorizer, &wrong_token));

        let mut wrong_gen = handshake.clone();
        wrong_gen.generation = SessionGeneration(handshake.generation.0 + 1);
        assert!(!authorize_adb_mic_handshake(&authorizer, &wrong_gen));

        assert!(authorizer.revoke(
            &device_id,
            StreamDirection::PhoneToPc,
            Some(handshake.generation)
        ));
        assert!(!authorize_adb_mic_handshake(&authorizer, &handshake));
    }

    #[test]
    fn encode_rejects_invalid_lengths_and_generation() {
        let dev = DeviceId("d".to_string());
        assert!(encode_adb_mic_handshake(&dev, "tok", SessionGeneration(0), StreamDirection::PhoneToPc).is_err());
        assert!(encode_adb_mic_handshake(&dev, "", SessionGeneration(1), StreamDirection::PhoneToPc).is_err());
        assert!(encode_adb_mic_handshake(&dev, &"t".repeat(256), SessionGeneration(1), StreamDirection::PhoneToPc).is_err());
        assert!(encode_adb_mic_handshake(&DeviceId(String::new()), "tok", SessionGeneration(1), StreamDirection::PhoneToPc).is_err());
        assert!(encode_adb_mic_handshake(&DeviceId("d".repeat(129)), "tok", SessionGeneration(1), StreamDirection::PhoneToPc).is_err());
    }

    #[test]
    fn decode_rejects_malformed_bytes() {
        let bytes = encode_adb_mic_handshake(
            &DeviceId("dev1".to_string()),
            "tok123",
            SessionGeneration(42),
            StreamDirection::PhoneToPc,
        )
        .unwrap();

        let mut bad_version = bytes.clone();
        bad_version[0] = 1;
        assert!(decode_handshake_bytes(&bad_version).is_err());

        let mut bad_direction = bytes.clone();
        bad_direction[1] = 2;
        assert!(decode_handshake_bytes(&bad_direction).is_err());

        let mut zero_dev_len = bytes.clone();
        zero_dev_len[2] = 0;
        assert!(decode_handshake_bytes(&zero_dev_len).is_err());

        let mut big_dev_len = bytes.clone();
        big_dev_len[2] = 200;
        assert!(decode_handshake_bytes(&big_dev_len).is_err());

        let mut zero_tok_len = bytes.clone();
        let tok_idx = 3 + 4;
        zero_tok_len[tok_idx] = 0;
        assert!(decode_handshake_bytes(&zero_tok_len).is_err());

        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(decode_handshake_bytes(&trailing).is_err());

        for cut in [0, 1, 3, 5, bytes.len() - 1] {
            assert!(decode_handshake_bytes(&bytes[..cut]).is_err());
        }

        let mut zero_gen = bytes.clone();
        let n = zero_gen.len();
        zero_gen[n - 8..].fill(0);
        assert!(decode_handshake_bytes(&zero_gen).is_err());
    }

    async fn run_pair(client_bytes: Vec<u8>, close_after_write: bool) -> Result<AdbMicHandshake, String> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_adb_mic_handshake(&mut stream).await
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&client_bytes).await.unwrap();
        if close_after_write {
            client.shutdown().await.unwrap();
        }
        let result = server.await.unwrap();
        drop(client);
        result
    }

    #[tokio::test]
    async fn tcp_reads_valid_handshake() {
        let bytes = encode_adb_mic_handshake(
            &DeviceId("dev-tcp".to_string()),
            "token-tcp",
            SessionGeneration(7),
            StreamDirection::PhoneToPc,
        )
        .unwrap();
        let parsed = run_pair(bytes, false).await.unwrap();
        assert_eq!(parsed.device_id, DeviceId("dev-tcp".to_string()));
        assert_eq!(parsed.direction, StreamDirection::PhoneToPc);
        assert_eq!(parsed.generation, SessionGeneration(7));
    }

    #[tokio::test]
    async fn handshake_followed_immediately_by_audio_frame_is_not_eaten() {
        use tokio::io::AsyncReadExt;

        let handshake = encode_adb_mic_handshake(
            &DeviceId("dev-coalesced".to_string()),
            "token-tcp",
            SessionGeneration(9),
            StreamDirection::PhoneToPc,
        )
        .unwrap();
        let audio_frame = [0u8, 0, 0, 5, 0, 0, 0, 0, 1, 0];
        let mut combined = handshake.clone();
        combined.extend_from_slice(&audio_frame);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let parsed = read_adb_mic_handshake(&mut stream).await.unwrap();
            let mut received_frame = [0u8; 10];
            stream.read_exact(&mut received_frame).await.unwrap();
            (parsed, received_frame)
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&combined).await.unwrap();
        let (parsed, received_frame) = server.await.unwrap();
        assert_eq!(parsed.device_id.0, "dev-coalesced");
        assert_eq!(received_frame.as_slice(), &audio_frame[..]);
    }

    #[tokio::test]
    async fn tcp_truncated_then_close_returns_err() {
        let bytes = encode_adb_mic_handshake(
            &DeviceId("dev-tcp".to_string()),
            "token-tcp",
            SessionGeneration(7),
            StreamDirection::PhoneToPc,
        )
        .unwrap();
        assert!(run_pair(bytes[..bytes.len() - 4].to_vec(), true).await.is_err());
    }

    #[tokio::test]
    async fn with_timeout_times_out_on_stalled_peer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_adb_mic_handshake_with_timeout(&mut stream, Duration::from_millis(50)).await
        });
        let _client = TcpStream::connect(addr).await.unwrap();
        assert!(server.await.unwrap().is_err());
    }
}
