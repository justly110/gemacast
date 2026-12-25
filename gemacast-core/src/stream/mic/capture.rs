use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::control::SessionGeneration;
use crate::domain::types::{ConnectionMode, DeviceId};

#[derive(Debug, Clone)]
pub struct MicrophoneCaptureConfig {
    pub target_ip: std::net::IpAddr,
    pub mode: ConnectionMode,
    pub device_id: DeviceId,
    pub session_token: String,
    pub session_generation: SessionGeneration,
}

pub struct MicrophoneCaptureHandle {
    active: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    input_level: Arc<AtomicU32>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl MicrophoneCaptureHandle {
    pub fn stop(&self) {
        self.active.store(false, Ordering::Release);
        if let Ok(mut guard) = self.worker.lock() {
            if let Some(handle) = guard.take() {
                if handle.thread().id() != std::thread::current().id() {
                    let _ = handle.join();
                }
            }
        }
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    pub fn input_level(&self) -> f32 {
        f32::from_bits(self.input_level.load(Ordering::Relaxed))
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

impl Drop for MicrophoneCaptureHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(not(target_os = "android"))]
pub fn start_microphone_capture(config: MicrophoneCaptureConfig) -> Result<MicrophoneCaptureHandle, String> {
    let _ = config;
    Err("phone microphone capture requires Android".to_string())
}

#[cfg(target_os = "android")]
pub fn start_microphone_capture(config: MicrophoneCaptureConfig) -> Result<MicrophoneCaptureHandle, String> {
    use std::sync::mpsc;
    use std::time::Duration;
    use ringbuf::{HeapRb, traits::*};

    let active = Arc::new(AtomicBool::new(true));
    let muted = Arc::new(AtomicBool::new(false));
    let input_level = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    let overflow = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stream_failed = Arc::new(AtomicBool::new(false));

    let ring = HeapRb::<f32>::new(48_000 * 2);
    let (producer, consumer) = ring.split();

    let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let worker_active = active.clone();
    let worker_muted = muted.clone();
    let worker_level = input_level.clone();
    let worker_overflow = overflow.clone();
    let worker_failed = stream_failed.clone();

    let worker_handle = std::thread::Builder::new()
        .name("gemacast-mic-capture".to_string())
        .spawn(move || {
            android::run_worker(
                config,
                producer,
                consumer,
                worker_active,
                worker_muted,
                worker_level,
                worker_overflow,
                worker_failed,
                init_tx,
            );
        })
        .map_err(|e| format!("failed to spawn microphone capture thread: {e}"))?;

    match init_rx.recv_timeout(Duration::from_secs(8)) {
        Ok(Ok(())) => Ok(MicrophoneCaptureHandle {
            active,
            muted,
            input_level,
            worker: Mutex::new(Some(worker_handle)),
        }),
        Ok(Err(e)) => {
            active.store(false, Ordering::Release);
            let _ = worker_handle.join();
            Err(e)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            active.store(false, Ordering::Release);
            let _ = worker_handle.join();
            Err("timed out starting Android microphone capture".to_string())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            active.store(false, Ordering::Release);
            let _ = worker_handle.join();
            Err("microphone capture worker exited during startup".to_string())
        }
    }
}

#[cfg(target_os = "android")]
mod android {
    use std::io::Write;
    use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpStream, UdpSocket};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::Duration;

    use oboe::{
        AudioInputCallback, AudioInputStreamSafe, AudioStream, AudioStreamBase, AudioStreamBuilder,
        DataCallbackResult, InputPreset, PerformanceMode, SampleRateConversionQuality, SharingMode,
    };
    use ringbuf::{HeapCons, HeapProd, traits::*};

    use super::MicrophoneCaptureConfig;
    use crate::audio::OPUS_SAMPLE_RATE;
    use crate::control::types::StreamDirection;
    use crate::domain::types::{ConnectionMode, DeviceId};
    use crate::network::adb::mic_handshake::encode_adb_mic_handshake;
    use crate::network::ports::Ports;
    use crate::stream::mic::encoder::MicFrameEncoder;
    use crate::stream::mic::packet::encode_mic_udp_datagram;

    struct MicInputCallback {
        producer: HeapProd<f32>,
        overflow: Arc<AtomicUsize>,
        stream_failed: Arc<AtomicBool>,
    }

    impl AudioInputCallback for MicInputCallback {
        type FrameType = (f32, oboe::Mono);

        fn on_audio_ready(
            &mut self,
            _stream: &mut dyn AudioInputStreamSafe,
            audio_data: &[f32],
        ) -> DataCallbackResult {
            for &sample in audio_data {
                if self.producer.try_push(sample).is_err() {
                    self.overflow.fetch_add(1, Ordering::Relaxed);
                }
            }
            DataCallbackResult::Continue
        }

        fn on_error_before_close(
            &mut self,
            _stream: &mut dyn AudioInputStreamSafe,
            _error: oboe::Error,
        ) {
            self.stream_failed.store(true, Ordering::Relaxed);
        }

        fn on_error_after_close(
            &mut self,
            _stream: &mut dyn AudioInputStreamSafe,
            _error: oboe::Error,
        ) {
            self.stream_failed.store(true, Ordering::Relaxed);
        }
    }

    enum MicTransport {
        Udp(UdpSocket),
        Tcp(TcpStream),
    }

    impl MicTransport {
        fn connect(config: &MicrophoneCaptureConfig) -> Result<Self, String> {
            if config.mode == ConnectionMode::Adb {
                let addr = SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    Ports::ADB_MIC_AUDIO_TCP,
                );
                let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(2500))
                    .map_err(|e| format!("failed to connect ADB microphone TCP {addr}: {e}"))?;
                stream
                    .set_nodelay(true)
                    .map_err(|e| format!("failed to set TCP nodelay: {e}"))?;
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .map_err(|e| format!("failed to set TCP write timeout: {e}"))?;
                let handshake = encode_adb_mic_handshake(
                    &config.device_id,
                    &config.session_token,
                    config.session_generation,
                    StreamDirection::PhoneToPc,
                )?;
                stream
                    .write_all(&handshake)
                    .map_err(|e| format!("failed to write ADB microphone handshake: {e}"))?;
                Ok(Self::Tcp(stream))
            } else {
                let socket = UdpSocket::bind("0.0.0.0:0")
                    .map_err(|e| format!("failed to bind microphone UDP socket: {e}"))?;
                socket
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .map_err(|e| format!("failed to set UDP write timeout: {e}"))?;
                let target = SocketAddr::new(config.target_ip, Ports::MIC_AUDIO_UDP);
                socket
                    .connect(target)
                    .map_err(|e| format!("failed to connect microphone UDP target {target}: {e}"))?;
                Ok(Self::Udp(socket))
            }
        }

        fn send_frame(
            &mut self,
            device_id: &DeviceId,
            token: &str,
            generation: crate::control::SessionGeneration,
            inner_packet: &[u8],
        ) -> Result<(), String> {
            match self {
                Self::Udp(socket) => {
                    let datagram = encode_mic_udp_datagram(
                        device_id,
                        token,
                        generation,
                        StreamDirection::PhoneToPc,
                        inner_packet,
                    )?;
                    socket
                        .send(&datagram)
                        .map_err(|e| format!("microphone UDP send failed: {e}"))?;
                }
                Self::Tcp(stream) => {
                    let mut frame = Vec::with_capacity(4 + inner_packet.len());
                    frame.extend_from_slice(&(inner_packet.len() as u32).to_be_bytes());
                    frame.extend_from_slice(inner_packet);
                    stream
                        .write_all(&frame)
                        .map_err(|e| format!("microphone ADB TCP write failed: {e}"))?;
                }
            }
            Ok(())
        }

        fn close(self) {
            match self {
                Self::Udp(_) => {}
                Self::Tcp(stream) => {
                    let _ = stream.shutdown(Shutdown::Both);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_worker(
        config: MicrophoneCaptureConfig,
        producer: HeapProd<f32>,
        mut consumer: HeapCons<f32>,
        active: Arc<AtomicBool>,
        muted: Arc<AtomicBool>,
        input_level: Arc<AtomicU32>,
        overflow: Arc<AtomicUsize>,
        stream_failed: Arc<AtomicBool>,
        init_tx: mpsc::SyncSender<Result<(), String>>,
    ) {
        let mut init_sent = false;
        let mut stream: Option<oboe::AudioStreamAsync<oboe::Input, MicInputCallback>> = None;

        let run_result = (|| -> Result<(), String> {
            let mut transport = MicTransport::connect(&config)?;
            let callback = MicInputCallback {
                producer,
                overflow: overflow.clone(),
                stream_failed: stream_failed.clone(),
            };
            let mut oboe_stream = AudioStreamBuilder::default()
                .set_direction::<oboe::Input>()
                .set_performance_mode(PerformanceMode::LowLatency)
                .set_sharing_mode(SharingMode::Shared)
                .set_input_preset(InputPreset::VoiceCommunication)
                .set_format::<f32>()
                .set_channel_count::<oboe::Mono>()
                .set_sample_rate(OPUS_SAMPLE_RATE as i32)
                .set_sample_rate_conversion_quality(SampleRateConversionQuality::Fastest)
                .set_format_conversion_allowed(true)
                .set_callback(callback)
                .open_stream()
                .map_err(|e| format!("failed to open Oboe microphone input: {e:?}"))?;

            let sample_rate = oboe_stream.get_sample_rate();
            if sample_rate <= 0 {
                let _ = oboe_stream.close();
                return Err(format!("invalid Oboe input sample rate: {sample_rate}"));
            }
            let mut encoder = MicFrameEncoder::new(sample_rate as u32)?;
            if let Err(e) = oboe_stream.start() {
                let _ = oboe_stream.close();
                return Err(format!("failed to start Oboe microphone input: {e:?}"));
            }

            if init_tx.send(Ok(())).is_err() {
                let _ = oboe_stream.stop();
                let _ = oboe_stream.close();
                transport.close();
                return Ok(());
            }
            init_sent = true;
            stream = Some(oboe_stream);

            let mut scratch = Vec::with_capacity(16_384);
            let mut last_overflow = overflow.load(Ordering::Relaxed);
            while active.load(Ordering::Acquire) {
                if stream_failed.load(Ordering::Relaxed) {
                    return Err("Oboe microphone input stream reported an error".to_string());
                }
                let current_overflow = overflow.load(Ordering::Relaxed);
                if current_overflow != last_overflow {
                    tracing::warn!(
                        overflow_samples = current_overflow - last_overflow,
                        "microphone capture ring buffer overflow; continuing with live input"
                    );
                    last_overflow = current_overflow;
                }

                scratch.clear();
                while let Some(sample) = consumer.try_pop() {
                    scratch.push(sample);
                }

                let is_muted = muted.load(Ordering::Acquire);
                let rms = if is_muted || scratch.is_empty() {
                    0.0
                } else {
                    let sum_sq: f32 = scratch.iter().map(|s| s * s).sum();
                    (sum_sq / scratch.len() as f32).sqrt()
                };
                input_level.store(rms.to_bits(), Ordering::Relaxed);

                encoder.push_mono_samples(&scratch);
                loop {
                    match encoder.pop_encoded_frame(is_muted) {
                        Ok(Some(inner_packet)) => {
                            transport.send_frame(
                                &config.device_id,
                                &config.session_token,
                                config.session_generation,
                                &inner_packet,
                            )?;
                        }
                        Ok(None) => break,
                        Err(e) => return Err(e),
                    }
                }

                // 10 ms tick cadence; never busy-wait when the ring is empty.
                thread::sleep(Duration::from_millis(10));
            }
            transport.close();
            Ok(())
        })();

        if let Some(mut s) = stream.take() {
            let _ = s.stop();
            let _ = s.close();
        }
        while consumer.try_pop().is_some() {}
        active.store(false, Ordering::Release);
        input_level.store(0.0f32.to_bits(), Ordering::Relaxed);

        if let Err(e) = run_result {
            if !init_sent {
                let _ = init_tx.send(Err(e));
            } else {
                tracing::error!("microphone capture worker stopped with error: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "android"))]
    #[test]
    fn start_microphone_capture_returns_err_off_android() {
        let config = MicrophoneCaptureConfig {
            target_ip: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            mode: ConnectionMode::Wifi,
            device_id: DeviceId("dev".to_string()),
            session_token: "token".to_string(),
            session_generation: SessionGeneration(1),
        };
        assert_eq!(
            start_microphone_capture(config).err().expect("must fail off Android"),
            "phone microphone capture requires Android"
        );
    }

    #[test]
    fn handle_tracks_flags_and_level_and_stops() {
        let active = Arc::new(AtomicBool::new(true));
        let muted = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0.25f32.to_bits()));
        let handle = MicrophoneCaptureHandle {
            active: active.clone(),
            muted: muted.clone(),
            input_level: level.clone(),
            worker: Mutex::new(None),
        };
        assert!(handle.is_active());
        assert!(!handle.is_muted());
        assert_eq!(handle.input_level(), 0.25);
        handle.set_muted(true);
        assert!(handle.is_muted());
        level.store(0.0f32.to_bits(), Ordering::Relaxed);
        assert_eq!(handle.input_level(), 0.0);
        handle.stop();
        assert!(!active.load(Ordering::Acquire));
        drop(handle);
    }
}
