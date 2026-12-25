use ringbuf::HeapCons;

use crate::jitter::RawPacket;

pub trait VirtualMicSink: Send {
    fn stop(&mut self) -> Result<(), String>;
}

pub trait VirtualMicSinkFactory: Send + Sync {
    fn create(
        &self,
        consumer: HeapCons<RawPacket>,
        is_tcp_mode: bool,
    ) -> Result<Box<dyn VirtualMicSink>, String>;
}

pub struct PlatformMicSinkFactory;

impl PlatformMicSinkFactory {
    pub fn new() -> Self {
        Self
    }
}

impl Default for PlatformMicSinkFactory {
    fn default() -> Self {
        Self::new()
    }
}

pub fn matches_virtual_output_name(candidate: &str, target: &str) -> bool {
    candidate.contains(target)
}

pub fn vb_cable_missing_message() -> String {
    "未找到 VB-CABLE 虚拟音频输出端点 \"CABLE Input\"。\
     请自行从官方地址 https://vb-audio.com/Cable/ 下载并安装 VB-CABLE 驱动，\
     安装完成后重启电脑或重启本应用后重试。\
     为保护音频输出安全，不会回退到默认扬声器。"
        .to_string()
}

impl VirtualMicSinkFactory for PlatformMicSinkFactory {
    fn create(
        &self,
        consumer: HeapCons<RawPacket>,
        is_tcp_mode: bool,
    ) -> Result<Box<dyn VirtualMicSink>, String> {
        #[cfg(target_os = "windows")]
        {
            create_windows_sink(consumer, is_tcp_mode)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (consumer, is_tcp_mode);
            Err(
                "当前版本仅支持在 Windows 上使用 VB-CABLE 虚拟麦克风端点；\
                 macOS BlackHole / Linux PipeWire 虚拟麦克风端点将在后续版本提供。"
                    .to_string(),
            )
        }
    }
}

#[cfg(target_os = "windows")]
struct CpalVirtualMicSink {
    stream: Option<cpal::Stream>,
}

#[cfg(target_os = "windows")]
impl VirtualMicSink for CpalVirtualMicSink {
    fn stop(&mut self) -> Result<(), String> {
        if let Some(stream) = self.stream.take() {
            let _ = cpal::traits::StreamTrait::pause(&stream);
            drop(stream);
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
impl Drop for CpalVirtualMicSink {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(target_os = "windows")]
fn create_windows_sink(
    mut consumer: HeapCons<RawPacket>,
    is_tcp_mode: bool,
) -> Result<Box<dyn VirtualMicSink>, String> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use std::sync::RwLock;

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    use crate::audio::{OPUS_CHANNELS, OPUS_SAMPLE_RATE, create_opus_decoder};
    use crate::domain::types::{JitterConfig, NetworkLink};
    use crate::jitter::JitterBufferManager;

    let host = cpal::default_host();
    let devices = host
        .output_devices()
        .map_err(|e| format!("failed to enumerate audio output devices: {e}"))?;

    let mut found = None;
    for device in devices {
        let name = device.description().map(|d| d.name().to_string()).unwrap_or_default();
        if matches_virtual_output_name(&name, "CABLE Input") {
            found = Some(device);
            break;
        }
    }
    let device = found.ok_or_else(vb_cable_missing_message)?;

    let configs: Vec<_> = device
        .supported_output_configs()
        .map_err(|e| format!("failed to query VB-CABLE supported output configs: {e}"))?
        .collect();
    let supports_48k_stereo = |range: &&cpal::SupportedStreamConfigRange| {
        range.channels() == OPUS_CHANNELS
            && range.min_sample_rate() <= OPUS_SAMPLE_RATE
            && range.max_sample_rate() >= OPUS_SAMPLE_RATE
    };
    if !configs
        .iter()
        .any(|r| supports_48k_stereo(r) && r.sample_format() == cpal::SampleFormat::F32)
    {
        return Err(
            "VB-CABLE (CABLE Input) 不支持 48 kHz F32 双声道输出配置，无法用作虚拟麦克风。"
                .to_string(),
        );
    }

    let stream_config = cpal::StreamConfig {
        channels: OPUS_CHANNELS,
        sample_rate: OPUS_SAMPLE_RATE,
        buffer_size: cpal::BufferSize::Default,
    };

    let decoder = create_opus_decoder()
        .map_err(|e| format!("failed to create Opus decoder for virtual microphone: {e}"))?;
    let mut jitter_manager = JitterBufferManager::new(
        decoder,
        Arc::new(AtomicU32::new(0)),
        Arc::new(AtomicU32::new(0)),
        Arc::new(RwLock::new(JitterConfig::default())),
        Arc::new(AtomicBool::new(is_tcp_mode)),
        if is_tcp_mode { NetworkLink::Adb } else { NetworkLink::WifiUnknown },
    );

    let stream = device
        .build_output_stream(
            &stream_config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                jitter_manager.ingest_packets(&mut consumer);
                jitter_manager.fill_output(data, 1.0);
            },
            |err| {
                tracing::error!("VB-CABLE virtual microphone stream error: {err}");
            },
            None,
        )
        .map_err(|e| format!("failed to open CABLE Input output stream: {e}"))?;

    stream
        .play()
        .map_err(|e| format!("failed to start CABLE Input output stream: {e}"))?;

    Ok(Box::new(CpalVirtualMicSink { stream: Some(stream) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cable_input_name_matching() {
        assert!(matches_virtual_output_name(
            "CABLE Input (VB-Audio Virtual Cable)",
            "CABLE Input"
        ));
        assert!(!matches_virtual_output_name(
            "CABLE Output (VB-Audio Virtual Cable)",
            "CABLE Input"
        ));
        assert!(!matches_virtual_output_name("Speakers (Realtek)", "CABLE Input"));
    }

    #[test]
    fn vb_cable_missing_message_has_official_guidance() {
        let msg = vb_cable_missing_message();
        assert!(msg.contains("VB-CABLE"));
        assert!(msg.contains("CABLE Input"));
        assert!(msg.contains("https://vb-audio.com/Cable/"));
        assert!(msg.contains("默认扬声器"));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn non_windows_platform_factory_returns_explicit_error() {
        use ringbuf::traits::Split;
        let rb = ringbuf::HeapRb::<RawPacket>::new(16);
        let (_, consumer) = rb.split();
        let err = PlatformMicSinkFactory
            .create(consumer, false)
            .err()
            .expect("non-Windows factory must fail");
        assert!(err.contains("Windows"));
        assert!(err.contains("VB-CABLE") || err.contains("macOS"));
    }
}
