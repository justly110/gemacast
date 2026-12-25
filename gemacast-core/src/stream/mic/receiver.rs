use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use ringbuf::HeapRb;
use ringbuf::traits::{Producer, Split};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

use crate::audio::{MAX_OPUS_PACKET_SIZE, SEQ_NUM_SIZE};
use crate::control::types::StreamDirection;
use crate::control::{SessionAuthorizer, SessionGeneration};
use crate::domain::types::{ConnectionMode, DeviceId};
use crate::jitter::RawPacket;
use crate::network::Ports;
use crate::network::adb::mic_handshake::{
    authorize_adb_mic_handshake, read_adb_mic_handshake,
};
use crate::stream::mic::packet::{parse_mic_audio_packet, parse_mic_udp_datagram};

use super::sink::{PlatformMicSinkFactory, VirtualMicSink, VirtualMicSinkFactory};

const RING_CAPACITY: usize = 1024;
const MIN_AUDIO_PACKET_LEN: usize = SEQ_NUM_SIZE + 1;
const MAX_AUDIO_PACKET_LEN: usize = MIN_AUDIO_PACKET_LEN + MAX_OPUS_PACKET_SIZE;

#[derive(Debug, Clone)]
pub struct MicrophoneSessionSpec {
    pub device_id: DeviceId,
    pub mode: ConnectionMode,
    pub remote_addr: SocketAddr,
    pub session_token: String,
    pub session_generation: SessionGeneration,
}

struct SessionEntry {
    producer: ringbuf::HeapProd<RawPacket>,
    stop_tx: watch::Sender<bool>,
    generation: u64,
    session_token: String,
    mode: ConnectionMode,
    expected_ip: IpAddr,
    tcp_connected: bool,
    packets_received: u64,
    sink: Option<Box<dyn VirtualMicSink>>,
}

impl SessionEntry {
    fn stop(&mut self) {
        let _ = self.stop_tx.send(true);
        if let Some(mut sink) = self.sink.take() {
            if let Err(err) = sink.stop() {
                tracing::warn!("failed to stop virtual microphone sink: {err}");
            }
        }
    }
}

struct Inner {
    authorizer: SessionAuthorizer,
    is_broadcasting: Arc<AtomicBool>,
    sink_factory: Arc<dyn VirtualMicSinkFactory>,
    sessions: Mutex<HashMap<DeviceId, SessionEntry>>,
    lifecycle_lock: AsyncMutex<()>,
    task_handles: Mutex<Vec<JoinHandle<()>>>,
    udp_local_addr: SocketAddr,
    adb_local_addr: SocketAddr,
    failure_tx: Option<tokio::sync::mpsc::UnboundedSender<(DeviceId, String)>>,
}

impl Inner {
    fn stop_and_remove(&self, device_id: &DeviceId) {
        let removed = self
            .sessions
            .lock()
            .ok()
            .and_then(|mut sessions| sessions.remove(device_id));
        if let Some(mut entry) = removed {
            entry.stop();
        }
    }

    fn stop_all_entries(&self) {
        let drained: Vec<SessionEntry> = match self.sessions.lock() {
            Ok(mut sessions) => sessions.drain().map(|(_, entry)| entry).collect(),
            Err(_) => Vec::new(),
        };
        for mut entry in drained {
            entry.stop();
        }
    }
}

pub struct MicrophoneManager {
    inner: Arc<Inner>,
}

impl MicrophoneManager {
    pub async fn new(
        authorizer: SessionAuthorizer,
        is_broadcasting: Arc<AtomicBool>,
    ) -> Result<Arc<Self>, String> {
        Self::with_bind_addrs(
            authorizer,
            is_broadcasting,
            SocketAddr::from(([0, 0, 0, 0], Ports::MIC_AUDIO_UDP)),
            SocketAddr::from(([127, 0, 0, 1], Ports::ADB_MIC_AUDIO_TCP)),
            Arc::new(PlatformMicSinkFactory),
        )
        .await
    }

    pub async fn with_bind_addrs(
        authorizer: SessionAuthorizer,
        is_broadcasting: Arc<AtomicBool>,
        udp_bind: SocketAddr,
        adb_bind: SocketAddr,
        sink_factory: Arc<dyn VirtualMicSinkFactory>,
    ) -> Result<Arc<Self>, String> {
        Self::with_bind_addrs_and_failure_tx(
            authorizer,
            is_broadcasting,
            udp_bind,
            adb_bind,
            sink_factory,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn with_bind_addrs_and_failure_tx(
        authorizer: SessionAuthorizer,
        is_broadcasting: Arc<AtomicBool>,
        udp_bind: SocketAddr,
        adb_bind: SocketAddr,
        sink_factory: Arc<dyn VirtualMicSinkFactory>,
        failure_tx: Option<tokio::sync::mpsc::UnboundedSender<(DeviceId, String)>>,
    ) -> Result<Arc<Self>, String> {
        let udp_socket = UdpSocket::bind(udp_bind)
            .await
            .map_err(|e| format!("failed to bind microphone UDP socket on {udp_bind}: {e}"))?;
        let udp_local_addr = udp_socket
            .local_addr()
            .map_err(|e| format!("failed to read microphone UDP local addr: {e}"))?;

        let listener_socket = socket2::Socket::new(
            if adb_bind.is_ipv4() { socket2::Domain::IPV4 } else { socket2::Domain::IPV6 },
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .map_err(|e| format!("failed to create microphone TCP socket: {e}"))?;
        listener_socket
            .set_reuse_address(true)
            .map_err(|e| format!("failed to set SO_REUSEADDR on microphone TCP socket: {e}"))?;
        listener_socket
            .bind(&adb_bind.into())
            .map_err(|e| format!("failed to bind microphone TCP socket on {adb_bind}: {e}"))?;
        listener_socket
            .listen(128)
            .map_err(|e| format!("failed to listen on microphone TCP socket: {e}"))?;
        listener_socket
            .set_nonblocking(true)
            .map_err(|e| format!("failed to set microphone TCP socket nonblocking: {e}"))?;
        let tcp_listener = TcpListener::from_std(listener_socket.into())
            .map_err(|e| format!("failed to convert microphone TCP listener: {e}"))?;
        let adb_local_addr = tcp_listener
            .local_addr()
            .map_err(|e| format!("failed to read microphone TCP local addr: {e}"))?;

        let inner = Arc::new(Inner {
            authorizer,
            is_broadcasting,
            sink_factory,
            sessions: Mutex::new(HashMap::new()),
            lifecycle_lock: AsyncMutex::new(()),
            task_handles: Mutex::new(Vec::new()),
            udp_local_addr,
            adb_local_addr,
            failure_tx,
        });

        let udp_handle = tokio::spawn(run_udp_loop(
            Arc::downgrade(&inner),
            Arc::new(udp_socket),
        ));
        let adb_handle = tokio::spawn(run_adb_accept_loop(
            Arc::downgrade(&inner),
            tcp_listener,
        ));
        if let Ok(mut handles) = inner.task_handles.lock() {
            handles.push(udp_handle);
            handles.push(adb_handle);
        }

        Ok(Arc::new(Self { inner }))
    }

    pub async fn start_session(&self, spec: MicrophoneSessionSpec) -> Result<(), String> {
        if !self.inner.is_broadcasting.load(Ordering::SeqCst) {
            return Err("cannot start microphone session while PC broadcasting is disabled".into());
        }
        let device_len = spec.device_id.0.as_bytes().len();
        if device_len == 0 || device_len > 128 {
            return Err(format!(
                "invalid microphone device id byte length {device_len} (expected 1..=128)"
            ));
        }
        let token_len = spec.session_token.as_bytes().len();
        if token_len == 0 || token_len > 255 {
            return Err(format!(
                "invalid microphone session token byte length {token_len} (expected 1..=255)"
            ));
        }
        if spec.session_generation.0 == 0 {
            return Err("microphone session generation must be non-zero".to_string());
        }

        let _guard = self.inner.lifecycle_lock.lock().await;
        self.inner.stop_and_remove(&spec.device_id);

        let rb = HeapRb::<RawPacket>::new(RING_CAPACITY);
        let (producer, consumer) = rb.split();
        // Create the virtual endpoint sink first: if the endpoint is missing or fails,
        // no session state or receiver loop is left behind.
        let sink = self
            .inner
            .sink_factory
            .create(consumer, spec.mode == ConnectionMode::Adb)?;

        let (stop_tx, _) = watch::channel(false);
        let entry = SessionEntry {
            producer,
            stop_tx,
            generation: spec.session_generation.0,
            session_token: spec.session_token,
            mode: spec.mode,
            expected_ip: spec.remote_addr.ip(),
            tcp_connected: false,
            packets_received: 0,
            sink: Some(sink),
        };

        self.inner
            .sessions
            .lock()
            .map_err(|_| "microphone sessions lock poisoned".to_string())?
            .insert(spec.device_id, entry);
        Ok(())
    }

    pub async fn stop_session(&self, device_id: &DeviceId) -> Result<(), String> {
        let _guard = self.inner.lifecycle_lock.lock().await;
        self.inner.stop_and_remove(device_id);
        Ok(())
    }

    pub async fn stop_all(&self) -> Result<(), String> {
        let _guard = self.inner.lifecycle_lock.lock().await;
        self.inner.stop_all_entries();
        Ok(())
    }

    pub fn is_active(&self, device_id: &DeviceId) -> bool {
        self.inner
            .sessions
            .lock()
            .map(|sessions| sessions.contains_key(device_id))
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub(crate) fn local_addrs(&self) -> (SocketAddr, SocketAddr) {
        (self.inner.udp_local_addr, self.inner.adb_local_addr)
    }
}

impl Drop for MicrophoneManager {
    fn drop(&mut self) {
        self.inner.stop_all_entries();
        if let Ok(mut handles) = self.inner.task_handles.lock() {
            for handle in handles.drain(..) {
                handle.abort();
            }
        }
    }
}

async fn run_udp_loop(weak: Weak<Inner>, socket: Arc<UdpSocket>) {
    let mut buf = [0u8; 16384];
    loop {
        let (len, addr) = match socket.recv_from(&mut buf).await {
            Ok(result) => result,
            Err(err) => {
                tracing::warn!("microphone UDP recv_from error: {err}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let Some(inner) = weak.upgrade() else {
            break;
        };

        let Ok(parsed) = parse_mic_udp_datagram(&buf[..len]) else {
            continue;
        };
        if parsed.direction != StreamDirection::PhoneToPc {
            continue;
        }

        let authed = inner
            .authorizer
            .authenticate(
                &DeviceId(parsed.device_id.to_string()),
                StreamDirection::PhoneToPc,
                parsed.session_token,
            )
            .is_some_and(|session| {
                session.generation == parsed.generation
                    && session.generation.0 == parsed.generation.0
                    && session.direction == StreamDirection::PhoneToPc
            });
        if !authed {
            continue;
        }

        let Some(pkt) = parse_mic_audio_packet(parsed.inner_packet) else {
            continue;
        };
        let device_id = DeviceId(parsed.device_id.to_string());
        let mut sessions = match inner.sessions.lock() {
            Ok(guard) => guard,
            Err(_) => continue,
        };
        if let Some(entry) = sessions.get_mut(&device_id) {
            if entry.mode != ConnectionMode::Adb
                && entry.generation == parsed.generation.0
                && entry.session_token == parsed.session_token
                && addr.ip() == entry.expected_ip
            {
                if entry.producer.try_push(pkt).is_ok() {
                    entry.packets_received += 1;
                } else {
                    tracing::warn!(
                        "microphone ring buffer full for device {}; dropping packet",
                        device_id.0
                    );
                }
            }
        }
    }
}

async fn run_adb_accept_loop(weak: Weak<Inner>, listener: TcpListener) {
    loop {
        match listener.accept().await {
            Ok((socket, _)) => {
                let _ = socket.set_nodelay(true);
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let conn_weak = Arc::downgrade(&inner);
                drop(inner);
                let handle = tokio::spawn(handle_adb_connection(conn_weak.clone(), socket));
                if let Some(inner) = conn_weak.upgrade() {
                    if let Ok(mut handles) = inner.task_handles.lock() {
                        handles.push(handle);
                        // Bound the handle list to avoid unbounded growth from many short connections.
                        if handles.len() > 256 {
                            let excess = handles.len() - 128;
                            handles.drain(..excess);
                        }
                    }
                } else {
                    handle.abort();
                    break;
                }
            }
            Err(err) => {
                tracing::warn!("microphone ADB TCP accept error: {err}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

fn try_acquire_adb_connection(
    inner: &Inner,
    hs: &crate::network::adb::mic_handshake::AdbMicHandshake,
) -> Option<watch::Receiver<bool>> {
    let mut sessions = inner.sessions.lock().ok()?;
    let entry = sessions.get_mut(&hs.device_id)?;
    if entry.generation != hs.generation.0
        || entry.mode != ConnectionMode::Adb
        || entry.tcp_connected
    {
        return None;
    }
    entry.tcp_connected = true;
    Some(entry.stop_tx.subscribe())
}

async fn handle_adb_connection(weak: Weak<Inner>, mut socket: TcpStream) {
    let Ok(hs) = read_adb_mic_handshake(&mut socket).await else {
        let _ = socket.shutdown().await;
        return;
    };

    let Some(inner) = weak.upgrade() else {
        let _ = socket.shutdown().await;
        return;
    };
    if !authorize_adb_mic_handshake(&inner.authorizer, &hs) {
        let _ = socket.shutdown().await;
        return;
    }

    let Some(mut stop_rx) = try_acquire_adb_connection(&inner, &hs) else {
        let _ = socket.shutdown().await;
        return;
    };

    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Cancellation-safe framing: `AsyncReadExt::read` never consumes bytes without
    // returning them in that poll, and partial frames stay in `frame_buf` across
    // select branches instead of being dropped mid-`read_exact`.
    let mut frame_buf = vec![0u8; 4 + MAX_AUDIO_PACKET_LEN];
    let mut filled = 0usize;
    let mut stopped_by_us = false;

    loop {
        let mut should_close = false;
        while filled >= 4 {
            let len = u32::from_be_bytes([
                frame_buf[0],
                frame_buf[1],
                frame_buf[2],
                frame_buf[3],
            ]) as usize;
            if !(MIN_AUDIO_PACKET_LEN..=MAX_AUDIO_PACKET_LEN).contains(&len) {
                should_close = true;
                break;
            }
            let total = 4 + len;
            if filled < total {
                break;
            }
            let Some(pkt) = parse_mic_audio_packet(&frame_buf[4..total]) else {
                should_close = true;
                break;
            };
            if !inner.authorizer.is_current(
                &hs.device_id,
                StreamDirection::PhoneToPc,
                hs.generation,
            ) {
                should_close = true;
                break;
            }
            {
                let mut sessions = match inner.sessions.lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        should_close = true;
                        break;
                    }
                };
                match sessions.get_mut(&hs.device_id) {
                    Some(entry)
                        if entry.generation == hs.generation.0
                            && entry.mode == ConnectionMode::Adb =>
                    {
                        if entry.producer.try_push(pkt).is_ok() {
                            entry.packets_received += 1;
                        } else {
                            tracing::warn!(
                                "microphone ADB ring buffer full for device {}; dropping packet",
                                hs.device_id.0
                            );
                        }
                    }
                    _ => {
                        should_close = true;
                        break;
                    }
                }
            }
            frame_buf.copy_within(total..filled, 0);
            filled -= total;
        }
        if should_close {
            break;
        }

        tokio::select! {
            _ = stop_rx.changed() => {
                stopped_by_us = true;
                break;
            }
            _ = tick.tick() => {
                if !inner.authorizer.is_current(
                    &hs.device_id,
                    StreamDirection::PhoneToPc,
                    hs.generation,
                ) {
                    break;
                }
            }
            res = socket.read(&mut frame_buf[filled..]) => {
                match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => filled += n,
                }
            }
        }
    }

    drop(stop_rx);
    let _ = socket.shutdown().await;
    let should_notify = !stopped_by_us
        && inner.authorizer.is_current(
            &hs.device_id,
            StreamDirection::PhoneToPc,
            hs.generation,
        );
    let failure_tx = inner.failure_tx.clone();
    if let Ok(mut sessions) = inner.sessions.lock() {
        if let Some(entry) = sessions.get_mut(&hs.device_id) {
            if entry.generation == hs.generation.0 {
                entry.tcp_connected = false;
                if should_notify {
                    if let Some(tx) = failure_tx {
                        let _ = tx.send((hs.device_id.clone(), "手机麦克风数据连接已中断".to_string()));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc as std_mpsc;
    use std::thread;

    use ringbuf::traits::Consumer;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::audio::{OPUS_FRAME_SAMPLES, create_opus_decoder};
    use crate::stream::mic::encoder::MicFrameEncoder;
    use crate::stream::mic::packet::encode_mic_udp_datagram;
    use crate::network::adb::mic_handshake::encode_adb_mic_handshake;
    use crate::control::types::StreamDirection;

    struct TestSink {
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl VirtualMicSink for TestSink {
        fn stop(&mut self) -> Result<(), String> {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            Ok(())
        }
    }

    impl Drop for TestSink {
        fn drop(&mut self) {
            let _ = self.stop();
        }
    }

    struct TestSinkFactory {
        tx: std_mpsc::Sender<Vec<f32>>,
        fail_create: AtomicBool,
    }

    impl TestSinkFactory {
        fn new() -> (Self, std_mpsc::Receiver<Vec<f32>>) {
            let (tx, rx) = std_mpsc::channel();
            (
                Self {
                    tx,
                    fail_create: AtomicBool::new(false),
                },
                rx,
            )
        }
    }

    impl VirtualMicSinkFactory for TestSinkFactory {
        fn create(
            &self,
            mut consumer: ringbuf::HeapCons<RawPacket>,
            _is_tcp_mode: bool,
        ) -> Result<Box<dyn VirtualMicSink>, String> {
            if self.fail_create.load(Ordering::Relaxed) {
                return Err("simulated missing virtual endpoint".to_string());
            }
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = stop.clone();
            let tx = self.tx.clone();
            let handle = thread::spawn(move || {
                let Ok(mut decoder) = create_opus_decoder() else {
                    return;
                };
                let mut pcm = vec![0.0f32; OPUS_FRAME_SAMPLES];
                while !thread_stop.load(Ordering::Relaxed) {
                    match consumer.try_pop() {
                        Some(pkt) => {
                            if pkt.is_silence || pkt.payload_len == 0 {
                                continue;
                            }
                            pcm.fill(0.0);
                            if decoder
                                .decode_float(&pkt.payload_data[..pkt.payload_len], &mut pcm, false)
                                .is_ok()
                            {
                                let _ = tx.send(pcm.clone());
                            }
                        }
                        None => thread::sleep(Duration::from_millis(2)),
                    }
                }
            });
            Ok(Box::new(TestSink {
                stop,
                handle: Some(handle),
            }))
        }
    }

    fn make_opus_frames(count: usize) -> Vec<Vec<u8>> {
        let mut encoder = MicFrameEncoder::new(48_000).unwrap();
        let total = count * 480 + 64;
        let samples: Vec<f32> = (0..total)
            .map(|i| {
                (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin() * 0.5
            })
            .collect();
        encoder.push_mono_samples(&samples);
        let mut frames = Vec::new();
        for _ in 0..count {
            frames.push(encoder.pop_encoded_frame(false).unwrap().unwrap());
        }
        frames
    }

    async fn make_manager(
        authorizer: SessionAuthorizer,
        factory: Arc<TestSinkFactory>,
    ) -> Arc<MicrophoneManager> {
        MicrophoneManager::with_bind_addrs(
            authorizer,
            Arc::new(AtomicBool::new(true)),
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            factory,
        )
        .await
        .unwrap()
    }

    fn udp_spec(device_id: &DeviceId, token: &str, generation: SessionGeneration, addr: SocketAddr) -> MicrophoneSessionSpec {
        MicrophoneSessionSpec {
            device_id: device_id.clone(),
            mode: ConnectionMode::Wifi,
            remote_addr: addr,
            session_token: token.to_string(),
            session_generation: generation,
        }
    }

    fn count_nonzero_pcm(rx: &std_mpsc::Receiver<Vec<f32>>, window: Duration) -> usize {
        let deadline = std::time::Instant::now() + window;
        let mut found = 0;
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            match rx.recv_timeout(deadline - now) {
                Ok(pcm) if pcm.iter().any(|s| s.abs() > 0.001) => found += 1,
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        found
    }

    #[tokio::test]
    async fn udp_valid_packets_produce_pcm_and_bad_inputs_are_dropped() {
        let authorizer = SessionAuthorizer::default();
        let device_id = DeviceId("udp-phone-1".into());
        let (token, generation) = authorizer
            .issue(device_id.clone(), StreamDirection::PhoneToPc)
            .unwrap();
        let (factory, rx) = TestSinkFactory::new();
        let manager = make_manager(authorizer.clone(), Arc::new(factory)).await;
        let (udp_addr, _) = manager.local_addrs();

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client.local_addr().unwrap();
        manager
            .start_session(udp_spec(&device_id, &token, generation, client_addr))
            .await
            .unwrap();
        assert!(manager.is_active(&device_id));

        let frames = make_opus_frames(20);
        for pkt in &frames {
            let dgram = encode_mic_udp_datagram(
                &device_id,
                &token,
                generation,
                StreamDirection::PhoneToPc,
                pkt,
            )
            .unwrap();
            client.send_to(&dgram, udp_addr).await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            count_nonzero_pcm(&rx, Duration::from_millis(600)) >= 3,
            "expected non-zero decoded PCM from valid UDP packets"
        );
        while rx.try_recv().is_ok() {}

        // Wrong token
        for pkt in &frames[..4] {
            let dgram = encode_mic_udp_datagram(
                &device_id,
                "wrong-token-value",
                generation,
                StreamDirection::PhoneToPc,
                pkt,
            )
            .unwrap();
            client.send_to(&dgram, udp_addr).await.unwrap();
        }
        // Wrong generation
        for pkt in &frames[..4] {
            let dgram = encode_mic_udp_datagram(
                &device_id,
                &token,
                SessionGeneration(generation.0 + 50),
                StreamDirection::PhoneToPc,
                pkt,
            )
            .unwrap();
            client.send_to(&dgram, udp_addr).await.unwrap();
        }
        // Wrong direction
        for pkt in &frames[..4] {
            let dgram = encode_mic_udp_datagram(
                &device_id,
                &token,
                generation,
                StreamDirection::PcToPhone,
                pkt,
            )
            .unwrap();
            client.send_to(&dgram, udp_addr).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(count_nonzero_pcm(&rx, Duration::from_millis(100)), 0);

        // Revoke token -> further valid datagrams are ignored.
        assert!(authorizer.revoke(&device_id, StreamDirection::PhoneToPc, None));
        for pkt in &frames {
            let dgram = encode_mic_udp_datagram(
                &device_id,
                &token,
                generation,
                StreamDirection::PhoneToPc,
                pkt,
            )
            .unwrap();
            client.send_to(&dgram, udp_addr).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(count_nonzero_pcm(&rx, Duration::from_millis(100)), 0);
    }

    #[tokio::test]
    async fn udp_source_ip_mismatch_and_sink_failure_leave_no_session() {
        let authorizer = SessionAuthorizer::default();
        let device_id = DeviceId("udp-phone-ip".into());
        let (token, generation) = authorizer
            .issue(device_id.clone(), StreamDirection::PhoneToPc)
            .unwrap();
        let (factory, rx) = TestSinkFactory::new();
        let factory_arc = Arc::new(factory);
        let manager = MicrophoneManager::with_bind_addrs(
            authorizer,
            Arc::new(AtomicBool::new(true)),
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            factory_arc.clone(),
        )
        .await
        .unwrap();
        let (udp_addr, _) = manager.local_addrs();

        // Expected IP differs from actual loopback sender IP.
        let expected_ip_addr: SocketAddr = "127.0.0.2:45678".parse().unwrap();
        manager
            .start_session(udp_spec(&device_id, &token, generation, expected_ip_addr))
            .await
            .unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for pkt in &make_opus_frames(10) {
            let dgram = encode_mic_udp_datagram(
                &device_id,
                &token,
                generation,
                StreamDirection::PhoneToPc,
                pkt,
            )
            .unwrap();
            client.send_to(&dgram, udp_addr).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(count_nonzero_pcm(&rx, Duration::from_millis(100)), 0);

        // Missing virtual endpoint: start fails and does not leave an active session.
        factory_arc.fail_create.store(true, Ordering::Relaxed);
        let other = DeviceId("udp-phone-missing".into());
        let (tok2, gen2) = SessionAuthorizer::default()
            .issue(other.clone(), StreamDirection::PhoneToPc)
            .unwrap();
        let err = manager
            .start_session(udp_spec(&other, &tok2, gen2, "127.0.0.1:1234".parse().unwrap()))
            .await
            .unwrap_err();
        assert!(err.contains("virtual endpoint"));
        assert!(!manager.is_active(&other));
    }

    async fn tcp_handshake(
        adb_addr: SocketAddr,
        device_id: &DeviceId,
        token: &str,
        generation: SessionGeneration,
        direction: StreamDirection,
    ) -> TcpStream {
        let mut stream = TcpStream::connect(adb_addr).await.unwrap();
        stream
            .write_all(&encode_adb_mic_handshake(device_id, token, generation, direction).unwrap())
            .await
            .unwrap();
        stream
    }

    async fn tcp_send_frames(stream: &mut TcpStream, frames: &[Vec<u8>]) {
        for pkt in frames {
            let mut frame = Vec::with_capacity(4 + pkt.len());
            frame.extend_from_slice(&(pkt.len() as u32).to_be_bytes());
            frame.extend_from_slice(pkt);
            if stream.write_all(&frame).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn assert_eof_within(stream: &mut TcpStream, timeout_dur: Duration) {
        let mut buf = [0u8; 64];
        let result = tokio::time::timeout(timeout_dur, stream.read(&mut buf)).await;
        match result {
            Ok(Ok(0)) | Ok(Err(_)) => {}
            other => panic!("expected closed ADB socket, got {other:?}"),
        }
    }

    async fn wait_tcp_connected(manager: &MicrophoneManager, device_id: &DeviceId, want: bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let current = manager
                .inner
                .sessions
                .lock()
                .ok()
                .and_then(|s| s.get(device_id).map(|e| e.tcp_connected));
            if current == Some(want) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for tcp_connected={want}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn adb_valid_stream_and_duplicate_socket_handling() {
        let authorizer = SessionAuthorizer::default();
        let device_id = DeviceId("adb-phone-1".into());
        let (token, generation) = authorizer
            .issue(device_id.clone(), StreamDirection::PhoneToPc)
            .unwrap();
        let (factory, rx) = TestSinkFactory::new();
        let manager = make_manager(authorizer, Arc::new(factory)).await;
        let (_, adb_addr) = manager.local_addrs();

        manager
            .start_session(MicrophoneSessionSpec {
                device_id: device_id.clone(),
                mode: ConnectionMode::Adb,
                remote_addr: "127.0.0.1:23561".parse().unwrap(),
                session_token: token.clone(),
                session_generation: generation,
            })
            .await
            .unwrap();

        let mut first = tcp_handshake(adb_addr, &device_id, &token, generation, StreamDirection::PhoneToPc).await;
        wait_tcp_connected(&manager, &device_id, true).await;

        // Second concurrent socket with identical credentials is rejected without preempting first.
        let mut second = tcp_handshake(adb_addr, &device_id, &token, generation, StreamDirection::PhoneToPc).await;
        assert_eof_within(&mut second, Duration::from_secs(1)).await;
        assert!(manager.is_active(&device_id));

        tcp_send_frames(&mut first, &make_opus_frames(15)).await;
        assert!(count_nonzero_pcm(&rx, Duration::from_millis(600)) >= 2);
    }

    #[tokio::test]
    async fn adb_rejects_bad_credentials_and_direction() {
        for (token_override, gen_delta, direction) in [
            (Some("bad-token"), 0u64, StreamDirection::PhoneToPc),
            (None, 10u64, StreamDirection::PhoneToPc),
            (None, 0u64, StreamDirection::PcToPhone),
        ] {
            let authorizer = SessionAuthorizer::default();
            let device_id = DeviceId("adb-phone-bad".into());
            let (token, generation) = authorizer
            .issue(device_id.clone(), StreamDirection::PhoneToPc)
            .unwrap();
            let (factory, rx) = TestSinkFactory::new();
            let manager = make_manager(authorizer, Arc::new(factory)).await;
            let (_, adb_addr) = manager.local_addrs();

            manager
                .start_session(MicrophoneSessionSpec {
                    device_id: device_id.clone(),
                    mode: ConnectionMode::Adb,
                    remote_addr: "127.0.0.1:23561".parse().unwrap(),
                    session_token: token.clone(),
                    session_generation: generation,
                })
                .await
                .unwrap();

            let use_token = token_override.unwrap_or(&token);
            let use_gen = SessionGeneration(generation.0 + gen_delta);
            let mut client = tcp_handshake(adb_addr, &device_id, use_token, use_gen, direction).await;
            assert_eof_within(&mut client, Duration::from_secs(1)).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(count_nonzero_pcm(&rx, Duration::from_millis(50)), 0);
            assert!(!manager
                .inner
                .sessions
                .lock()
                .unwrap()
                .get(&device_id)
                .unwrap()
                .tcp_connected);
        }
    }

    #[tokio::test]
    async fn adb_malformed_length_closes_socket_and_resets_flag() {
        for bad_len in [u32::MAX, 2u32] {
            let authorizer = SessionAuthorizer::default();
            let device_id = DeviceId("adb-malformed".into());
            let (token, generation) = authorizer
            .issue(device_id.clone(), StreamDirection::PhoneToPc)
            .unwrap();
            let (factory, rx) = TestSinkFactory::new();
            let manager = make_manager(authorizer, Arc::new(factory)).await;
            let (_, adb_addr) = manager.local_addrs();

            manager
                .start_session(MicrophoneSessionSpec {
                    device_id: device_id.clone(),
                    mode: ConnectionMode::Adb,
                    remote_addr: "127.0.0.1:23561".parse().unwrap(),
                    session_token: token.clone(),
                    session_generation: generation,
                })
                .await
                .unwrap();

            let mut client = tcp_handshake(adb_addr, &device_id, &token, generation, StreamDirection::PhoneToPc).await;
            wait_tcp_connected(&manager, &device_id, true).await;
            client.write_all(&bad_len.to_be_bytes()).await.unwrap();
            assert_eof_within(&mut client, Duration::from_secs(1)).await;
            wait_tcp_connected(&manager, &device_id, false).await;
            assert_eq!(count_nonzero_pcm(&rx, Duration::from_millis(100)), 0);

            // Client can reconnect cleanly after flag reset, then abrupt client close also resets flag.
            let mut reconnect = tcp_handshake(adb_addr, &device_id, &token, generation, StreamDirection::PhoneToPc).await;
            wait_tcp_connected(&manager, &device_id, true).await;
            tcp_send_frames(&mut reconnect, &make_opus_frames(5)).await;
            drop(reconnect);
            wait_tcp_connected(&manager, &device_id, false).await;
            assert!(count_nonzero_pcm(&rx, Duration::from_millis(500)) >= 1);
        }
    }

    #[tokio::test]
    async fn adb_fragmented_and_coalesced_frames_decode_without_loss() {
        let authorizer = SessionAuthorizer::default();
        let device_id = DeviceId("adb-fragmented".into());
        let (token, generation) = authorizer
            .issue(device_id.clone(), StreamDirection::PhoneToPc)
            .unwrap();
        let (factory, rx) = TestSinkFactory::new();
        let manager = make_manager(authorizer, Arc::new(factory)).await;
        let (_, adb_addr) = manager.local_addrs();

        manager
            .start_session(MicrophoneSessionSpec {
                device_id: device_id.clone(),
                mode: ConnectionMode::Adb,
                remote_addr: "127.0.0.1:23561".parse().unwrap(),
                session_token: token.clone(),
                session_generation: generation,
            })
            .await
            .unwrap();

        let mut client = tcp_handshake(
            adb_addr,
            &device_id,
            &token,
            generation,
            StreamDirection::PhoneToPc,
        )
        .await;
        wait_tcp_connected(&manager, &device_id, true).await;

        let mut stream_bytes = Vec::new();
        for pkt in make_opus_frames(8) {
            stream_bytes.extend_from_slice(&(pkt.len() as u32).to_be_bytes());
            stream_bytes.extend_from_slice(&pkt);
        }
        // Split mid-length and mid-payload, then send two coalesced frames in one write.
        client.write_all(&stream_bytes[..7]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        client.write_all(&stream_bytes[7..30]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        client.write_all(&stream_bytes[30..]).await.unwrap();

        let deadline = std::time::Instant::now() + Duration::from_millis(800);
        let mut decoded_nonzero = 0usize;
        let mut decoded_total = 0usize;
        while std::time::Instant::now() < deadline {
            while let Ok(pcm) = rx.try_recv() {
                decoded_total += 1;
                if pcm.iter().any(|s| s.abs() > 0.001) {
                    decoded_nonzero += 1;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (pushed, tcp_still_connected) = manager
            .inner
            .sessions
            .lock()
            .ok()
            .and_then(|s| {
                s.get(&device_id)
                    .map(|e| (e.packets_received, e.tcp_connected))
            })
            .unwrap_or((0, false));
        assert!(
            decoded_nonzero >= 4,
            "decoded_nonzero={decoded_nonzero} decoded_total={decoded_total} pushed_to_ring={pushed} tcp_connected={tcp_still_connected} active={} frames_len={:?}",
            manager.is_active(&device_id),
            make_opus_frames(8).iter().map(Vec::len).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn stop_session_and_stop_all_close_sockets_and_sessions() {
        let authorizer = SessionAuthorizer::default();
        let device_a = DeviceId("adb-stop-a".into());
        let device_b = DeviceId("adb-stop-b".into());
        let (token_a, gen_a) = authorizer
            .issue(device_a.clone(), StreamDirection::PhoneToPc)
            .unwrap();
        let (token_b, gen_b) = authorizer
            .issue(device_b.clone(), StreamDirection::PhoneToPc)
            .unwrap();
        let (factory, _rx) = TestSinkFactory::new();
        let manager = make_manager(authorizer, Arc::new(factory)).await;
        let (_, adb_addr) = manager.local_addrs();

        for (dev, tok, session_gen) in [
            (&device_a, &token_a, gen_a),
            (&device_b, &token_b, gen_b),
        ] {
            manager
                .start_session(MicrophoneSessionSpec {
                    device_id: dev.clone(),
                    mode: ConnectionMode::Adb,
                    remote_addr: "127.0.0.1:23561".parse().unwrap(),
                    session_token: tok.clone(),
                    session_generation: session_gen,
                })
                .await
                .unwrap();
        }

        let mut stream_a = tcp_handshake(adb_addr, &device_a, &token_a, gen_a, StreamDirection::PhoneToPc).await;
        let mut stream_b = tcp_handshake(adb_addr, &device_b, &token_b, gen_b, StreamDirection::PhoneToPc).await;
        wait_tcp_connected(&manager, &device_a, true).await;
        wait_tcp_connected(&manager, &device_b, true).await;

        manager.stop_session(&device_a).await.unwrap();
        assert!(!manager.is_active(&device_a));
        assert_eof_within(&mut stream_a, Duration::from_secs(1)).await;
        assert!(manager.is_active(&device_b));

        manager.stop_all().await.unwrap();
        assert!(!manager.is_active(&device_b));
        assert_eof_within(&mut stream_b, Duration::from_secs(1)).await;
        // Idempotent stop.
        manager.stop_session(&device_a).await.unwrap();
    }
}
