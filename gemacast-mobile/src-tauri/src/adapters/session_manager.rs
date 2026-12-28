use crate::traits::{
    FrontendNotifier, MicrophoneCaptureBackend, MicrophoneCaptureFactory, MicrophoneSessionParams,
    MicrophoneSessionStatus, SessionInfo, SessionManager, SessionParams,
    StreamerControlClientFactory,
};
use async_trait::async_trait;
use gemacast_core::domain::types::{ConnectionMode, DeviceId, JitterConfig};
use gemacast_core::stream::mic::MicrophoneCaptureConfig;
use gemacast_core::stream::player::PlaybackControl;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Production microphone capture backend backed by `gemacast-core`.
pub struct CoreMicrophoneCaptureFactory;

struct CoreMicrophoneCaptureBackend(gemacast_core::stream::mic::MicrophoneCaptureHandle);

impl MicrophoneCaptureBackend for CoreMicrophoneCaptureBackend {
    fn stop(&self) {
        self.0.stop();
    }

    fn set_muted(&self, muted: bool) {
        self.0.set_muted(muted);
    }

    fn is_muted(&self) -> bool {
        self.0.is_muted()
    }

    fn input_level(&self) -> f32 {
        self.0.input_level()
    }

    fn is_active(&self) -> bool {
        self.0.is_active()
    }
}

impl MicrophoneCaptureFactory for CoreMicrophoneCaptureFactory {
    fn start(
        &self,
        config: MicrophoneCaptureConfig,
    ) -> Result<Box<dyn MicrophoneCaptureBackend>, String> {
        let handle = gemacast_core::stream::mic::start_microphone_capture(config)?;
        Ok(Box::new(CoreMicrophoneCaptureBackend(handle)))
    }
}

struct ActiveMicrophoneSession {
    backend: Box<dyn MicrophoneCaptureBackend>,
    probe_task: Option<JoinHandle<()>>,
    device_id: String,
    device_name: String,
    mode: ConnectionMode,
    ip: String,
}

/// Internal session state, analogous to the old `state::ActiveSession`.
struct ActiveSession {
    exclusive_mode: bool,
    exclusive_granted: bool,
    mode: ConnectionMode,
    bitrate: Option<i32>,
    playback_control: PlaybackControl,
    volume: Arc<AtomicU32>,
    jitter_config: Arc<RwLock<JitterConfig>>,
    shutdown_tx: oneshot::Sender<()>,
    playback_task: JoinHandle<()>,
    probe_task: Option<JoinHandle<()>>,
    target_ip: Option<std::net::IpAddr>,
    device_id: String,
    network_link: gemacast_core::domain::types::NetworkLink,
    session_token: Option<String>,
    session_generation: Option<gemacast_core::control::SessionGeneration>,
}

/// Manages playback sessions and WebSocket client tasks using Tokio primitives.
pub struct TokioSessionManager {
    notifier: Arc<dyn FrontendNotifier>,
    client_factory: Arc<dyn StreamerControlClientFactory>,
    session: tokio::sync::Mutex<Option<ActiveSession>>,
    ws_client_task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    microphone_session: tokio::sync::Mutex<Option<ActiveMicrophoneSession>>,
    microphone_factory: Arc<dyn MicrophoneCaptureFactory>,
}

impl TokioSessionManager {
    pub fn new(
        notifier: Arc<dyn FrontendNotifier>,
        client_factory: Arc<dyn StreamerControlClientFactory>,
    ) -> Self {
        Self {
            notifier,
            client_factory,
            session: tokio::sync::Mutex::new(None),
            ws_client_task: tokio::sync::Mutex::new(None),
            microphone_session: tokio::sync::Mutex::new(None),
            microphone_factory: Arc::new(CoreMicrophoneCaptureFactory),
        }
    }

    /// Override the microphone capture backend (used in host unit tests).
    pub fn with_microphone_factory(
        mut self,
        factory: Arc<dyn MicrophoneCaptureFactory>,
    ) -> Self {
        self.microphone_factory = factory;
        self
    }

    pub fn microphone_status_snapshot(&self) -> MicrophoneSessionStatus {
        match self.microphone_session.try_lock() {
            Ok(guard) => match guard.as_ref() {
                Some(entry) => MicrophoneSessionStatus {
                    active: entry.backend.is_active(),
                    muted: entry.backend.is_muted(),
                    input_level: entry.backend.input_level(),
                    device_id: Some(entry.device_id.clone()),
                    device_name: Some(entry.device_name.clone()),
                    mode: Some(entry.mode),
                    ip: Some(entry.ip.clone()),
                },
                None => MicrophoneSessionStatus::default(),
            },
            Err(_) => MicrophoneSessionStatus::default(),
        }
    }
}

#[async_trait]
impl SessionManager for TokioSessionManager {
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    async fn start_session(&self, params: SessionParams) -> Result<(), String> {
        // Playback and microphone directions coexist; replace only playback.
        self.stop_session().await;

        let (
            playback_control,
            _is_tcp_mode,
            config_ref,
            volume,
            shutdown_tx,
            playback_task,
            exclusive_granted,
        ) = crate::services::audio::playback::spawn_session_player(
            params.jitter_config.clone(),
            params.is_tcp,
            params.exclusive_mode,
            self.notifier.clone(),
            params.target_ip,
            params.mode,
            params.device_id.clone(),
            params.network_link,
            params.session_token.clone(),
            params.session_generation,
        )?;

        let probe_task = match params.target_ip {
            Some(ip) if !ip.is_loopback() => {
                let client = self.client_factory.create(ip);
                let device_id = DeviceId(params.device_id.clone());
                Some(tokio::spawn(run_probe_loop(client, device_id)))
            }
            _ => None,
        };

        *self.session.lock().await = Some(ActiveSession {
            exclusive_mode: params.exclusive_mode,
            exclusive_granted,
            mode: params.mode,
            bitrate: params.bitrate,
            playback_control,
            volume,
            jitter_config: config_ref,
            shutdown_tx,
            playback_task,
            probe_task,
            target_ip: params.target_ip,
            device_id: params.device_id,
            network_link: params.network_link,
            session_token: params.session_token,
            session_generation: params.session_generation,
        });

        Ok(())
    }

    async fn stop_session(&self) {
        if let Some(session) = self.session.lock().await.take() {
            if let Some(probe_task) = session.probe_task {
                probe_task.abort();
            }
            let _ = session.shutdown_tx.send(());
            // Upper bound, not a fixed per-teardown cost: the receive loop's
            // `select!` wakes on `shutdown_tx` immediately and its `ScopeGuard`
            // detaches (does not join) the worker threads, so this await normally
            // returns in well under a frame. The 1.5 s only elapses if the Oboe
            // stream's `Drop`/close hangs — and force-proceeding earlier would just
            // re-open the device into that same stuck close (worse under exclusive
            // mode). Left as a safety ceiling.
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(1500),
                session.playback_task,
            )
            .await;
        }
        self.stop_ws_client().await;
    }

    async fn set_playing(&self, playing: bool) {
        let control = self
            .session
            .lock()
            .await
            .as_ref()
            .map(|session| session.playback_control.clone());
        if let Some(control) = control {
            let result = if playing {
                control.resume().await
            } else {
                control.pause().await
            };
            if let Err(error) = result {
                tracing::warn!("[Playback] Failed to change playback state: {error}");
            }
        }
    }

    async fn pause_playback(&self) -> Result<(), String> {
        let control = self
            .session
            .lock()
            .await
            .as_ref()
            .map(|session| session.playback_control.clone())
            .ok_or("No active session")?;
        control.pause().await.map_err(|error| error.to_string())
    }

    async fn resume_playback(&self) -> Result<(), String> {
        let control = self
            .session
            .lock()
            .await
            .as_ref()
            .map(|session| session.playback_control.clone())
            .ok_or("No active session")?;
        control.resume().await.map_err(|error| error.to_string())
    }

    async fn refresh_playback(&self) -> Result<(), String> {
        let control = self
            .session
            .lock()
            .await
            .as_ref()
            .map(|session| session.playback_control.clone())
            .ok_or("No active session")?;
        control.refresh().await.map_err(|error| error.to_string())
    }

    async fn update_jitter_config(&self, config: JitterConfig) {
        if let Some(session) = self.session.lock().await.as_ref()
            && let Ok(mut guard) = session.jitter_config.write()
        {
            *guard = config;
        }
    }

    async fn session_info(&self) -> Option<SessionInfo> {
        let guard = self.session.lock().await;
        guard.as_ref().map(|s| SessionInfo {
            exclusive_mode: s.exclusive_mode,
            exclusive_granted: s.exclusive_granted,
            mode: s.mode,
            bitrate: s.bitrate,
            jitter_config: s
                .jitter_config
                .read()
                .ok()
                .map(|g| g.clone())
                .unwrap_or_default(),
            target_ip: s.target_ip,
            device_id: s.device_id.clone(),
            network_link: s.network_link,
            session_token: s.session_token.clone(),
            session_generation: s.session_generation,
        })
    }

    async fn update_bitrate(&self, bitrate: Option<i32>) {
        if let Some(session) = self.session.lock().await.as_mut() {
            session.bitrate = bitrate;
        }
    }

    async fn set_volume(&self, linear: f32) {
        if let Some(session) = self.session.lock().await.as_ref() {
            session
                .volume
                .store(f32::to_bits(linear), Ordering::Relaxed);
        }
    }

    async fn start_ws_client(&self, task: JoinHandle<()>) {
        let mut guard = self.ws_client_task.lock().await;
        if let Some(old_task) = guard.take() {
            old_task.abort();
        }
        *guard = Some(task);
    }

    async fn stop_ws_client(&self) {
        if let Some(task) = self.ws_client_task.lock().await.take() {
            task.abort();
        }
    }

    async fn start_microphone_session(
        &self,
        params: MicrophoneSessionParams,
    ) -> Result<(), String> {
        // Replace only a previous microphone session; playback keeps running.
        self.stop_microphone_session().await;

        let backend = self.microphone_factory.start(MicrophoneCaptureConfig {
            target_ip: params.target_ip,
            mode: params.mode,
            device_id: params.device_id.clone(),
            session_token: params.session_token,
            session_generation: params.session_generation,
        })?;

        // The PC device watchdog expires entries after 15s without a probe,
        // so ADB loopback sessions need the heartbeat too.
        let client = self.client_factory.create(params.target_ip);
        let probe_task = tokio::spawn(run_probe_loop(
            client,
            DeviceId(params.device_id.to_string()),
        ));

        *self.microphone_session.lock().await = Some(ActiveMicrophoneSession {
            backend,
            probe_task: Some(probe_task),
            device_id: params.device_id.to_string(),
            device_name: params.device_name,
            mode: params.mode,
            ip: params.target_ip.to_string(),
        });

        Ok(())
    }

    async fn stop_microphone_session(&self) {
        let entry = self.microphone_session.lock().await.take();
        if let Some(entry) = entry {
            if let Some(probe_task) = entry.probe_task {
                probe_task.abort();
            }
            entry.backend.stop();
        }
    }

    async fn set_microphone_muted(&self, muted: bool) -> Result<(), String> {
        let guard = self.microphone_session.lock().await;
        let entry = guard
            .as_ref()
            .ok_or_else(|| "no active microphone session".to_string())?;
        entry.backend.set_muted(muted);
        Ok(())
    }

    async fn microphone_session_status(&self) -> MicrophoneSessionStatus {
        let guard = self.microphone_session.lock().await;
        match guard.as_ref() {
            Some(entry) => MicrophoneSessionStatus {
                active: entry.backend.is_active(),
                muted: entry.backend.is_muted(),
                input_level: entry.backend.input_level(),
                device_id: Some(entry.device_id.clone()),
                device_name: Some(entry.device_name.clone()),
                mode: Some(entry.mode),
                ip: Some(entry.ip.clone()),
            },
            None => MicrophoneSessionStatus::default(),
        }
    }
}

/// Run the HTTPS probe heartbeat loop until cancelled.
///
/// Sends an HTTPS probe to the PC streamer every 5 seconds so the PC's
/// device watchdog keeps the connection alive. This replaces the old
/// WebView `setInterval` timer which Android would throttle when the
/// app was backgrounded or the screen was off.
///
/// Errors are logged but never terminate the loop — probes are best-effort.
async fn run_probe_loop(
    client: Arc<dyn crate::traits::StreamerControlClient>,
    device_id: DeviceId,
) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
    loop {
        interval.tick().await;
        if let Err(e) = client.probe(Some(device_id.clone())).await {
            tracing::warn!("[Probe] Failed to probe streamer: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::mocks::{
        MockFrontendNotifier, MockStreamerControlClient, MockStreamerControlClientFactory,
    };
    use gemacast_core::control::SessionGeneration;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    #[derive(Default)]
    struct FakeBackendState {
        active: AtomicBool,
        muted: AtomicBool,
        level: AtomicU32,
    }

    struct FakeBackend(Arc<FakeBackendState>);

    impl MicrophoneCaptureBackend for FakeBackend {
        fn stop(&self) {
            self.0.active.store(false, Ordering::Release);
        }

        fn set_muted(&self, muted: bool) {
            self.0.muted.store(muted, Ordering::Release);
        }

        fn is_muted(&self) -> bool {
            self.0.muted.load(Ordering::Acquire)
        }

        fn input_level(&self) -> f32 {
            f32::from_bits(self.0.level.load(Ordering::Relaxed))
        }

        fn is_active(&self) -> bool {
            self.0.active.load(Ordering::Acquire)
        }
    }

    struct FakeFactory {
        state: Arc<FakeBackendState>,
        starts: Arc<Mutex<usize>>,
    }

    impl MicrophoneCaptureFactory for FakeFactory {
        fn start(
            &self,
            _config: MicrophoneCaptureConfig,
        ) -> Result<Box<dyn MicrophoneCaptureBackend>, String> {
            *self.starts.lock().unwrap() += 1;
            self.state.active.store(true, Ordering::Release);
            self.state.muted.store(false, Ordering::Release);
            self.state.level.store(0.4f32.to_bits(), Ordering::Relaxed);
            Ok(Box::new(FakeBackend(self.state.clone())))
        }
    }

    fn mic_params() -> MicrophoneSessionParams {
        MicrophoneSessionParams {
            target_ip: "127.0.0.1".parse().unwrap(),
            mode: ConnectionMode::Adb,
            device_id: DeviceId("phone-1".into()),
            device_name: "My Phone".into(),
            session_token: "mic-token".into(),
            session_generation: SessionGeneration(7),
        }
    }

    fn make_manager() -> (TokioSessionManager, Arc<FakeBackendState>, Arc<Mutex<usize>>) {
        let state = Arc::new(FakeBackendState::default());
        let starts = Arc::new(Mutex::new(0));
        let factory = Arc::new(FakeFactory {
            state: state.clone(),
            starts: starts.clone(),
        });
        let client = Arc::new(MockStreamerControlClient::new());
        let manager = TokioSessionManager::new(
            Arc::new(MockFrontendNotifier::new()),
            Arc::new(MockStreamerControlClientFactory::new(client)),
        )
        .with_microphone_factory(factory);
        (manager, state, starts)
    }

    #[tokio::test]
    async fn microphone_session_tracks_mute_and_stops_backend() {
        let (manager, state, starts) = make_manager();

        manager.start_microphone_session(mic_params()).await.unwrap();
        assert_eq!(*starts.lock().unwrap(), 1);

        let status = manager.microphone_session_status().await;
        assert!(status.active);
        assert!(!status.muted);
        assert_eq!(status.input_level, 0.4);
        assert_eq!(status.device_id.as_deref(), Some("phone-1"));
        assert_eq!(status.ip.as_deref(), Some("127.0.0.1"));
        assert_eq!(status.mode, Some(ConnectionMode::Adb));
        assert!(manager.session_info().await.is_none());

        manager.set_microphone_muted(true).await.unwrap();
        assert!(manager.microphone_session_status().await.muted);
        assert!(state.muted.load(Ordering::Acquire));

        manager.stop_microphone_session().await;
        assert!(!state.active.load(Ordering::Acquire));
        assert!(!manager.microphone_session_status().await.active);
        assert!(manager.set_microphone_muted(true).await.is_err());
        // Stop is idempotent.
        manager.stop_microphone_session().await;
        assert_eq!(*starts.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn switching_between_microphone_and_playback_does_not_disguise_session() {
        let (manager, state, starts) = make_manager();

        manager.start_microphone_session(mic_params()).await.unwrap();
        assert!(state.active.load(Ordering::Acquire));
        assert!(manager.session_info().await.is_none());

        // Switching to another microphone session stops the first capture.
        manager.start_microphone_session(mic_params()).await.unwrap();
        assert_eq!(*starts.lock().unwrap(), 2);
        assert!(state.active.load(Ordering::Acquire));
        assert!(manager.session_info().await.is_none());

        manager.stop_microphone_session().await;
        assert!(!state.active.load(Ordering::Acquire));
        assert!(manager.session_info().await.is_none());
    }

    #[tokio::test]
    async fn status_keeps_metadata_when_capture_backend_stops_on_its_own() {
        let (manager, state, _starts) = make_manager();

        manager.start_microphone_session(mic_params()).await.unwrap();
        state.active.store(false, Ordering::Release);

        let status = manager.microphone_session_status().await;
        assert!(!status.active);
        assert_eq!(status.device_id.as_deref(), Some("phone-1"));
        assert_eq!(status.ip.as_deref(), Some("127.0.0.1"));
    }
}
