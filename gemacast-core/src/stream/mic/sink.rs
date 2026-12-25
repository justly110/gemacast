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
        #[cfg(target_os = "macos")]
        {
            create_macos_sink(consumer, is_tcp_mode)
        }
        #[cfg(target_os = "linux")]
        {
            create_linux_sink(consumer, is_tcp_mode)
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            let _ = (consumer, is_tcp_mode);
            Err(
                "当前平台不支持虚拟麦克风端点；需要 Windows (VB-CABLE)、\
                 macOS (BlackHole 2ch) 或 Linux (PipeWire) 环境。"
                    .to_string(),
            )
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
struct CpalVirtualMicSink {
    stream: Option<cpal::Stream>,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl VirtualMicSink for CpalVirtualMicSink {
    fn stop(&mut self) -> Result<(), String> {
        if let Some(stream) = self.stream.take() {
            let _ = cpal::traits::StreamTrait::pause(&stream);
            drop(stream);
        }
        Ok(())
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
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
    let supports_48k_stereo = |range: &cpal::SupportedStreamConfigRange| {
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

#[cfg(target_os = "macos")]
fn matches_blackhole_output_name(candidate: &str, target: &str) -> bool {
    candidate.contains("BlackHole 2ch") && target.contains("BlackHole 2ch")
}

#[cfg(target_os = "macos")]
fn macos_blackhole_missing_message() -> String {
    "未找到 BlackHole 2ch 虚拟音频输出端点。\
     请自行从官方地址 https://existential.audio/blackhole/ 下载并安装 BlackHole 2ch 驱动，\
     安装完成后重启本应用并重新选择麦克风模式。\
     为保护音频输出安全，不会回退到默认扬声器。"
        .to_string()
}

#[cfg(target_os = "macos")]
fn create_macos_sink(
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
        if matches_blackhole_output_name(&name, "BlackHole 2ch") {
            found = Some(device);
            break;
        }
    }
    let device = found.ok_or_else(macos_blackhole_missing_message)?;

    let configs: Vec<_> = device
        .supported_output_configs()
        .map_err(|e| format!("failed to query BlackHole 2ch supported output configs: {e}"))?
        .collect();
    let supports_48k_stereo = |range: &cpal::SupportedStreamConfigRange| {
        range.channels() == OPUS_CHANNELS
            && range.min_sample_rate() <= OPUS_SAMPLE_RATE
            && range.max_sample_rate() >= OPUS_SAMPLE_RATE
    };
    if !configs
        .iter()
        .any(|r| supports_48k_stereo(r) && r.sample_format() == cpal::SampleFormat::F32)
    {
        return Err(
            "BlackHole 2ch 不支持 48 kHz F32 双声道输出配置，无法用作虚拟麦克风。"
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
                tracing::error!("BlackHole 2ch virtual microphone stream error: {err}");
            },
            None,
        )
        .map_err(|e| format!("failed to open BlackHole 2ch output stream: {e}"))?;

    stream
        .play()
        .map_err(|e| format!("failed to start BlackHole 2ch output stream: {e}"))?;

    Ok(Box::new(CpalVirtualMicSink { stream: Some(stream) }))
}

#[cfg(target_os = "linux")]
mod linux_fifo {
    use std::fs::{File, OpenOptions};
    use std::io::{ErrorKind, Write};
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, RwLock};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use ringbuf::HeapCons;

    use crate::audio::{OPUS_FRAME_SAMPLES, create_opus_decoder};
    use crate::domain::types::{JitterConfig, NetworkLink};
    use crate::jitter::{JitterBufferManager, RawPacket};

    use super::VirtualMicSink;

    const FIFO_OPEN_TIMEOUT: Duration = Duration::from_secs(8);
    const FIFO_OPEN_RETRY: Duration = Duration::from_millis(50);
    const PUMP_TICK: Duration = Duration::from_millis(10);
    const FIFO_PREFIX: &str = "gemacast-mic-";
    // Linux ABI constants (x86_64 / aarch64): O_NONBLOCK = 0o4000, ENXIO = 6.
    // Used instead of `libc` because gemacast-core only declares `libc` for Android.
    const LINUX_O_NONBLOCK: i32 = 0o4000;
    const LINUX_ENXIO: i32 = 6;
    static FIFO_COUNTER: AtomicU32 = AtomicU32::new(0);

    pub(super) fn linux_pipewire_check_error() -> String {
        "无法确认当前桌面会话正在运行 PipeWire (pipewire-pulse)。\
         请安装并启动 PipeWire 及其 PulseAudio 兼容层，确保 `pactl info` 可用，\
         然后重试；为保护音频输出安全，不会回退到默认扬声器。"
            .to_string()
    }

    pub(super) fn linux_missing_message() -> String {
        "Linux 虚拟麦克风需要当前会话运行 PipeWire (pipewire-pulse) 与 `pactl`。\
         请先安装并启动 PipeWire 及 pipewire-pulse，确保 `pactl info` 可用后重试。\
         为保护音频输出安全，不会回退到默认扬声器。"
            .to_string()
    }

    fn linux_pipewire_check_failed(detail: &str) -> String {
        format!(
            "{} {} 诊断信息: {}",
            linux_missing_message(),
            linux_pipewire_check_error(),
            detail
        )
    }

    fn linux_module_load_failed(detail: &str) -> String {
        format!(
            "无法加载 PipeWire PulseAudio 兼容模块 module-pipe-source（需要 `pactl` 与运行中的 PipeWire/pipewire-pulse）。\
             请确认当前会话已启动 PipeWire 与 pipewire-pulse 后重试；不会回退到默认扬声器。\
             诊断信息: {detail}"
        )
    }

    pub(super) fn extract_module_id(stdout: &str) -> Option<u32> {
        stdout.trim().lines().next()?.trim().parse::<u32>().ok()
    }

    pub(super) fn fifo_path_for_session(runtime_dir: &Path, pid: u32, counter: u64) -> PathBuf {
        runtime_dir.join(format!("{FIFO_PREFIX}{pid}-{counter}.fifo"))
    }

    fn next_fifo_path() -> (PathBuf, PathBuf) {
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .filter(|p| p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let counter = FIFO_COUNTER.fetch_add(1, Ordering::Relaxed) as u64;
        (runtime_dir.clone(), fifo_path_for_session(&runtime_dir, std::process::id(), counter))
    }

    /// Remove a stale FIFO only when its name is clearly ours (`gemacast-mic-*`).
    fn remove_stale_fifo(path: &Path) {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        if !name.starts_with(FIFO_PREFIX) {
            return;
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_fifo() => {
                let _ = std::fs::remove_file(path);
            }
            _ => {}
        }
    }

    fn create_fifo(path: &Path) -> Result<(), String> {
        let output = Command::new("mkfifo")
            .arg("-m")
            .arg("600")
            .arg(path)
            .output()
            .map_err(|e| format!("failed to run mkfifo for {}: {e}", path.display()))?;
        if !output.status.success() {
            return Err(format!(
                "failed to create FIFO {}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(())
    }

    /// Open the FIFO write end without blocking indefinitely. `module-pipe-source`
    /// opens the read end asynchronously after `pactl load-module` returns, so
    /// `ENXIO` is expected until the source consumer connects.
    fn open_fifo_write(path: &Path) -> Result<File, String> {
        let deadline = Instant::now() + FIFO_OPEN_TIMEOUT;
        loop {
            // Without a reader, a blocking open would hang; O_NONBLOCK makes it
            // fail immediately with ENXIO so we can retry with a bounded deadline.
            match OpenOptions::new()
                .write(true)
                .custom_flags(LINUX_O_NONBLOCK)
                .open(path)
            {
                Ok(mut file) => {
                    // `OpenOptionsExt::custom_flags` only sets bits; reopen the
                    // same FIFO without O_NONBLOCK so subsequent writes apply
                    // normal backpressure instead of returning WouldBlock.
                    file = OpenOptions::new().write(true).open(path).map_err(|e| {
                        format!("failed to reopen FIFO {} blocking: {e}", path.display())
                    })?;
                    return Ok(file);
                }
                Err(err)
                    if err.raw_os_error() == Some(LINUX_ENXIO)
                        || err.kind() == ErrorKind::WouldBlock =>
                {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "等待 PipeWire 虚拟音源读取 FIFO {} 超时（{} 秒）: {err}",
                            path.display(),
                            FIFO_OPEN_TIMEOUT.as_secs()
                        ));
                    }
                    thread::sleep(FIFO_OPEN_RETRY);
                }
                Err(err) => {
                    return Err(format!(
                        "failed to open FIFO {} for writing: {err}",
                        path.display()
                    ));
                }
            }
        }
    }

    fn unload_module(module_id: u32) {
        match Command::new("pactl")
            .args(["unload-module", &module_id.to_string()])
            .output()
        {
            Ok(out) if out.status.success() => {}
            Ok(out) => tracing::warn!(
                "pactl unload-module {module_id} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(err) => tracing::warn!("failed to run pactl unload-module {module_id}: {err}"),
        }
    }

    pub(super) fn cleanup_fifo(path: &Path) {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_fifo() => {
                if let Err(err) = std::fs::remove_file(path) {
                    tracing::warn!("failed to remove FIFO {}: {err}", path.display());
                }
            }
            _ => {}
        }
    }

    struct LinuxFifoMicSink {
        module_id: Option<u32>,
        fifo_path: PathBuf,
        stop: Arc<AtomicBool>,
        thread: Mutex<Option<JoinHandle<()>>>,
    }

    impl LinuxFifoMicSink {
        fn cleanup(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(module_id) = self.module_id.take() {
                unload_module(module_id);
            }
            if let Ok(mut guard) = self.thread.lock() {
                if let Some(handle) = guard.take() {
                    if handle.join().is_err() {
                        tracing::warn!("Linux microphone FIFO pumping thread panicked");
                    }
                }
            }
            cleanup_fifo(&self.fifo_path);
        }
    }

    impl VirtualMicSink for LinuxFifoMicSink {
        fn stop(&mut self) -> Result<(), String> {
            self.cleanup();
            Ok(())
        }
    }

    impl Drop for LinuxFifoMicSink {
        fn drop(&mut self) {
            self.cleanup();
        }
    }

    fn spawn_pump_thread(
        mut fifo_file: File,
        mut consumer: HeapCons<RawPacket>,
        is_tcp_mode: bool,
        stop: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        thread::Builder::new()
            .name("gemacast-linux-mic-fifo".to_string())
            .spawn(move || {
                use crate::audio::OPUS_CHANNELS;

                let decoder = match create_opus_decoder() {
                    Ok(decoder) => decoder,
                    Err(err) => {
                        tracing::warn!("failed to create Opus decoder for Linux FIFO mic: {err}");
                        return;
                    }
                };
                let mut jitter_manager = JitterBufferManager::new(
                    decoder,
                    Arc::new(AtomicU32::new(0)),
                    Arc::new(AtomicU32::new(0)),
                    Arc::new(RwLock::new(JitterConfig::default())),
                    Arc::new(AtomicBool::new(is_tcp_mode)),
                    if is_tcp_mode { NetworkLink::Adb } else { NetworkLink::WifiUnknown },
                );
                let mut pcm = [0.0f32; OPUS_FRAME_SAMPLES];
                debug_assert_eq!(OPUS_CHANNELS, 2);

                while !stop.load(Ordering::Relaxed) {
                    jitter_manager.ingest_packets(&mut consumer);
                    jitter_manager.fill_output(&mut pcm[..], 1.0);

                    // Safe: f32 is little-endian on every supported Linux target
                    // (x86_64 / aarch64) and float32le is what module-pipe-source
                    // expects. Reuses the stack buffer without per-frame allocation.
                    let bytes: &[u8] = unsafe {
                        std::slice::from_raw_parts(
                            pcm.as_ptr() as *const u8,
                            pcm.len() * std::mem::size_of::<f32>(),
                        )
                    };
                    if let Err(err) = fifo_file.write_all(bytes) {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        tracing::warn!("Linux microphone FIFO write failed: {err}");
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                    thread::sleep(PUMP_TICK);
                }
            })
            .expect("failed to spawn gemacast-linux-mic-fifo thread")
    }

    pub(super) fn create_linux_sink(
        consumer: HeapCons<RawPacket>,
        is_tcp_mode: bool,
    ) -> Result<Box<dyn VirtualMicSink>, String> {
        let info = Command::new("pactl")
            .arg("info")
            .output()
            .map_err(|e| linux_pipewire_check_failed(&e.to_string()))?;
        let info_text = String::from_utf8_lossy(&info.stdout);
        let is_pipewire = info.status.success()
            && info_text.lines().any(|line| {
                let value = line.trim_start();
                value.starts_with("Server Name: PulseAudio (on PipeWire")
                    || value.starts_with("Server Name: pipewire")
            });
        if !is_pipewire {
            let detail = String::from_utf8_lossy(&info.stderr).trim().to_string();
            let detail = if detail.is_empty() {
                info_text.trim().to_string()
            } else {
                detail
            };
            return Err(linux_pipewire_check_failed(&detail));
        }

        let (_runtime_dir, fifo_path) = next_fifo_path();
        remove_stale_fifo(&fifo_path);
        if let Err(err) = create_fifo(&fifo_path) {
            cleanup_fifo(&fifo_path);
            return Err(err);
        }

        let mut module_id: Option<u32> = None;
        let result = (|| -> Result<LinuxFifoMicSink, String> {
            let output = Command::new("pactl")
                .args([
                    "load-module",
                    "module-pipe-source",
                    &format!("file={}", fifo_path.display()),
                    "source_name=gemacast_mic",
                    "source_properties=device.description=Gemacast_Mic",
                    "format=float32le",
                    "rate=48000",
                    "channels=2",
                ])
                .output()
                .map_err(|e| linux_module_load_failed(&e.to_string()))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return Err(linux_module_load_failed(&stderr));
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let id = extract_module_id(&stdout)
                .ok_or_else(|| linux_module_load_failed(&format!("unexpected pactl output: {stdout:?}")))?;
            module_id = Some(id);

            let fifo_file = open_fifo_write(&fifo_path)?;
            let stop = Arc::new(AtomicBool::new(false));
            let thread = spawn_pump_thread(fifo_file, consumer, is_tcp_mode, Arc::clone(&stop));
            Ok(LinuxFifoMicSink {
                module_id: Some(id),
                fifo_path: fifo_path.clone(),
                stop,
                thread: Mutex::new(Some(thread)),
            })
        })();

        match result {
            Ok(sink) => Ok(Box::new(sink)),
            Err(err) => {
                if let Some(id) = module_id {
                    unload_module(id);
                }
                cleanup_fifo(&fifo_path);
                Err(err)
            }
        }
    }

    #[cfg(test)]
    pub(super) mod tests {
        use super::*;

        #[test]
        fn pipewire_check_and_missing_messages_are_actionable() {
            for msg in [linux_pipewire_check_error(), linux_missing_message()] {
                assert!(msg.contains("pactl"));
                assert!(msg.contains("PipeWire"));
                assert!(msg.contains("不会回退到默认扬声器"));
            }
        }

        #[test]
        fn extracts_pactl_module_id() {
            assert_eq!(extract_module_id("42\n"), Some(42));
            assert_eq!(extract_module_id("  7  \n"), Some(7));
            assert_eq!(extract_module_id("error"), None);
            assert_eq!(extract_module_id(""), None);
            assert_eq!(extract_module_id("-1\n"), None);
        }

        #[test]
        fn cleanup_removes_only_our_fifo_paths() {
            let dir = std::env::temp_dir();
            let counter = FIFO_COUNTER.fetch_add(1, Ordering::Relaxed) as u64;
            let ours = fifo_path_for_session(&dir, std::process::id(), counter);
            let other = dir.join(format!("not-gemacast-mic-fifo-{}-{}", std::process::id(), counter));
            assert!(Command::new("mkfifo")
                .arg("-m")
                .arg("600")
                .arg(&ours)
                .status()
                .unwrap()
                .success());
            assert!(Command::new("mkfifo")
                .arg("-m")
                .arg("600")
                .arg(&other)
                .status()
                .unwrap()
                .success());
            cleanup_fifo(&ours);
            cleanup_fifo(&other);
            assert!(!ours.exists());
            assert!(other.exists());
            let _ = std::fs::remove_file(&other);
        }

        #[test]
        fn fifo_path_lives_in_runtime_dir_with_gemacast_prefix() {
            let runtime_dir = Path::new("/run/user/1000");
            let path = fifo_path_for_session(runtime_dir, 4242, 7);
            assert_eq!(path.parent(), Some(runtime_dir));
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with("gemacast-mic-"));
            assert!(name.contains("4242"));
            assert!(name.contains('7'));
            assert!(name.ends_with(".fifo"));
        }
    }
}

#[cfg(target_os = "linux")]
use linux_fifo::create_linux_sink;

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

    #[cfg(target_os = "macos")]
    #[test]
    fn blackhole_output_name_matching() {
        assert!(matches_blackhole_output_name("BlackHole 2ch", "BlackHole 2ch"));
        assert!(matches_blackhole_output_name(
            "BlackHole 2ch (Virtual Audio)",
            "BlackHole 2ch"
        ));
        assert!(!matches_blackhole_output_name("BlackHole 16ch", "BlackHole 2ch"));
        assert!(!matches_blackhole_output_name("MacBook Pro Speakers", "BlackHole 2ch"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_blackhole_missing_message_has_official_guidance() {
        let msg = macos_blackhole_missing_message();
        assert!(msg.contains("BlackHole 2ch"));
        assert!(msg.contains("https://existential.audio/blackhole/"));
        assert!(msg.contains("自行"));
        assert!(msg.contains("不会回退到默认扬声器"));
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    #[test]
    fn unsupported_platform_factory_returns_explicit_error() {
        use ringbuf::traits::Split;
        let rb = ringbuf::HeapRb::<RawPacket>::new(16);
        let (_, consumer) = rb.split();
        let err = PlatformMicSinkFactory
            .create(consumer, false)
            .err()
            .expect("unsupported platform factory must fail");
        assert!(err.contains("不支持"));
    }
}
