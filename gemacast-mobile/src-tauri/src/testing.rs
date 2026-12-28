pub mod mocks {
    use std::net::IpAddr;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use gemacast_core::control::auth::SessionGeneration;
    use gemacast_core::control::types::{ConnectReq, PresenceResponse, StreamDirection};
    use gemacast_core::domain::types::{
        AudioSource, ConnectionMode, DeviceId, DiscoveredDevice, JitterConfig, ProcessInfo,
        StreamerCapabilities,
    };

    use crate::traits::{
        FrontendNotifier, InterfaceInfo, MicrophoneSessionParams, MicrophoneSessionStatus,
        NetworkInfoProvider, PlatformService, SessionInfo, SessionManager, SessionParams,
        StreamerControlClient, StreamerControlClientFactory,
    };

    #[allow(dead_code)]
    #[derive(Debug, Clone)]
    pub enum FrontendEvent {
        StreamerDiscovered(DiscoveredDevice),
        StreamerTimeout(DeviceId),
        ForceDisconnect,
        LinkLost,
        LinkRecovered {
            device_registered: Option<bool>,
        },
        LinkRecoveryGaveUp,
        StreamerConnected(String),
        AudioTelemetry {
            latency: f32,
            is_active: bool,
            jitter_ms: f32,
        },
        PlaybackError(String),
        NetworkRtt(f32),
        WsDisconnect,
        WsError(String),
        PcVolumeChanged(f32),
        ServiceCommand(String),
    }

    pub struct MockFrontendNotifier {
        pub events: Mutex<Vec<FrontendEvent>>,
    }

    impl MockFrontendNotifier {
        pub fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
            }
        }

        pub fn take_events(&self) -> Vec<FrontendEvent> {
            self.events.lock().unwrap().drain(..).collect()
        }
    }

    impl FrontendNotifier for MockFrontendNotifier {
        fn emit_streamer_discovered(&self, device: DiscoveredDevice) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::StreamerDiscovered(device));
        }

        fn emit_streamer_timeout(&self, streamer_id: &DeviceId) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::StreamerTimeout(streamer_id.clone()));
        }

        fn emit_force_disconnect(&self) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::ForceDisconnect);
        }

        fn emit_link_lost(&self) {
            self.events.lock().unwrap().push(FrontendEvent::LinkLost);
        }

        fn emit_link_recovered(&self, device_registered: Option<bool>) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::LinkRecovered { device_registered });
        }

        fn emit_link_recovery_gave_up(&self) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::LinkRecoveryGaveUp);
        }

        fn emit_streamer_connected(&self, ip: String) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::StreamerConnected(ip));
        }

        fn emit_audio_telemetry(&self, latency: f32, is_active: bool, jitter_ms: f32) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::AudioTelemetry {
                    latency,
                    is_active,
                    jitter_ms,
                });
        }

        fn emit_playback_error(&self, error: String) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::PlaybackError(error));
        }

        fn emit_network_rtt(&self, rtt_ms: f32) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::NetworkRtt(rtt_ms));
        }

        fn emit_ws_disconnect(&self) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::WsDisconnect);
        }

        fn emit_ws_error(&self, message: String) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::WsError(message));
        }

        fn emit_pc_volume_changed(&self, level: f32) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::PcVolumeChanged(level));
        }

        fn emit_service_command(&self, command: String) {
            self.events
                .lock()
                .unwrap()
                .push(FrontendEvent::ServiceCommand(command));
        }
    }

    #[allow(dead_code)]
    #[derive(Debug, Clone)]
    pub enum SessionCall {
        StartSession {
            mode: ConnectionMode,
            exclusive_mode: bool,
            is_tcp: bool,
        },
        StopSession,
        SetPlaying {
            playing: bool,
        },
        PausePlayback,
        ResumePlayback,
        RefreshPlayback,
        UpdateJitterConfig,
        SessionInfo,
        UpdateBitrate {
            bitrate: Option<i32>,
        },
        SetVolume {
            linear: f32,
        },
        StartWsClient,
        StopWsClient,
        StartMicrophoneSession,
        StopMicrophoneSession,
        SetMicrophoneMuted {
            muted: bool,
        },
        MicrophoneSessionStatus,
    }

    pub struct MockSessionManager {
        pub calls: Mutex<Vec<SessionCall>>,
        start_result: Mutex<Result<(), String>>,
        refresh_result: Mutex<Result<(), String>>,
        session_info_value: Mutex<Option<SessionInfo>>,
        mic_session: Mutex<Option<MicrophoneSessionParams>>,
        mic_muted: Mutex<bool>,
        mic_start_error: Mutex<Option<String>>,
    }

    impl MockSessionManager {
        pub fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                start_result: Mutex::new(Ok(())),
                refresh_result: Mutex::new(Ok(())),
                session_info_value: Mutex::new(None),
                mic_session: Mutex::new(None),
                mic_muted: Mutex::new(false),
                mic_start_error: Mutex::new(None),
            }
        }

        pub fn with_session_info(self, info: SessionInfo) -> Self {
            *self.session_info_value.lock().unwrap() = Some(info);
            self
        }

        #[allow(dead_code)]
        pub fn with_start_error(self, error: String) -> Self {
            *self.start_result.lock().unwrap() = Err(error);
            self
        }

        pub fn with_refresh_error(self, error: &str) -> Self {
            *self.refresh_result.lock().unwrap() = Err(error.to_string());
            self
        }

        pub fn with_microphone_start_error(self, error: &str) -> Self {
            *self.mic_start_error.lock().unwrap() = Some(error.to_string());
            self
        }

        pub fn set_microphone_start_error(&self, error: Option<&str>) {
            *self.mic_start_error.lock().unwrap() = error.map(str::to_string);
        }

        pub fn take_calls(&self) -> Vec<SessionCall> {
            self.calls.lock().unwrap().drain(..).collect()
        }

        pub fn microphone_session_params(&self) -> Option<MicrophoneSessionParams> {
            self.mic_session.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SessionManager for MockSessionManager {
        async fn start_session(&self, params: SessionParams) -> Result<(), String> {
            self.calls.lock().unwrap().push(SessionCall::StartSession {
                mode: params.mode,
                exclusive_mode: params.exclusive_mode,
                is_tcp: params.is_tcp,
            });
            self.start_result.lock().unwrap().clone()
        }

        async fn stop_session(&self) {
            self.calls.lock().unwrap().push(SessionCall::StopSession);
            *self.session_info_value.lock().unwrap() = None;
        }

        async fn set_playing(&self, playing: bool) {
            self.calls
                .lock()
                .unwrap()
                .push(SessionCall::SetPlaying { playing });
        }

        async fn pause_playback(&self) -> Result<(), String> {
            self.calls.lock().unwrap().push(SessionCall::PausePlayback);
            Ok(())
        }

        async fn resume_playback(&self) -> Result<(), String> {
            self.calls.lock().unwrap().push(SessionCall::ResumePlayback);
            Ok(())
        }

        async fn refresh_playback(&self) -> Result<(), String> {
            self.calls.lock().unwrap().push(SessionCall::RefreshPlayback);
            self.refresh_result.lock().unwrap().clone()
        }

        async fn update_jitter_config(&self, _config: JitterConfig) {
            self.calls
                .lock()
                .unwrap()
                .push(SessionCall::UpdateJitterConfig);
        }

        async fn session_info(&self) -> Option<SessionInfo> {
            self.calls.lock().unwrap().push(SessionCall::SessionInfo);
            self.session_info_value.lock().unwrap().clone()
        }

        async fn update_bitrate(&self, bitrate: Option<i32>) {
            self.calls
                .lock()
                .unwrap()
                .push(SessionCall::UpdateBitrate { bitrate });
        }

        async fn start_ws_client(&self, task: tokio::task::JoinHandle<()>) {
            task.abort();
            self.calls.lock().unwrap().push(SessionCall::StartWsClient);
        }

        async fn stop_ws_client(&self) {
            self.calls.lock().unwrap().push(SessionCall::StopWsClient);
        }

        async fn set_volume(&self, linear: f32) {
            self.calls
                .lock()
                .unwrap()
                .push(SessionCall::SetVolume { linear });
        }

        async fn start_microphone_session(
            &self,
            params: MicrophoneSessionParams,
        ) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(SessionCall::StartMicrophoneSession);
            if let Some(error) = self.mic_start_error.lock().unwrap().clone() {
                return Err(error);
            }
            *self.mic_muted.lock().unwrap() = false;
            *self.mic_session.lock().unwrap() = Some(params);
            Ok(())
        }

        async fn stop_microphone_session(&self) {
            self.calls
                .lock()
                .unwrap()
                .push(SessionCall::StopMicrophoneSession);
            *self.mic_session.lock().unwrap() = None;
            *self.mic_muted.lock().unwrap() = false;
        }

        async fn set_microphone_muted(&self, muted: bool) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(SessionCall::SetMicrophoneMuted { muted });
            if self.mic_session.lock().unwrap().is_none() {
                return Err("no active microphone session".to_string());
            }
            *self.mic_muted.lock().unwrap() = muted;
            Ok(())
        }

        async fn microphone_session_status(&self) -> MicrophoneSessionStatus {
            self.calls
                .lock()
                .unwrap()
                .push(SessionCall::MicrophoneSessionStatus);
            let guard = self.mic_session.lock().unwrap();
            match guard.as_ref() {
                Some(params) => MicrophoneSessionStatus {
                    active: true,
                    muted: *self.mic_muted.lock().unwrap(),
                    input_level: 0.0,
                    device_id: Some(params.device_id.to_string()),
                    device_name: Some(params.device_name.clone()),
                    mode: Some(params.mode),
                    ip: Some(params.target_ip.to_string()),
                },
                None => MicrophoneSessionStatus::default(),
            }
        }
    }

    #[allow(dead_code)]
    #[derive(Debug, Clone)]
    pub enum ControlClientCall {
        Connect {
            device_id: DeviceId,
            direction: StreamDirection,
        },
        Disconnect {
            device_id: DeviceId,
            direction: StreamDirection,
        },
        SetPlaybackPaused {
            device_id: DeviceId,
            paused: bool,
        },
        GetAudioSources,
        Probe {
            device_id: Option<DeviceId>,
        },
        ChangeSource {
            device_id: DeviceId,
            source: AudioSource,
        },
        ChangeBitrate {
            device_id: DeviceId,
            bitrate: Option<i32>,
        },
        GetProcessList,
    }

    pub struct MockStreamerControlClient {
        pub calls: Mutex<Vec<ControlClientCall>>,
        connect_result: Mutex<Result<(), String>>,
        disconnect_result: Mutex<Result<(), String>>,
        change_bitrate_result: Mutex<Result<(), String>>,
        playback_pause_result: Mutex<Result<(), String>>,
        probe_failures: Mutex<u32>,
        probe_device_registered: Mutex<Option<bool>>,
        pc_output_volume: Mutex<Option<f32>>,
        session_credentials: Mutex<Option<(String, SessionGeneration)>>,
    }

    impl MockStreamerControlClient {
        pub fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                connect_result: Mutex::new(Ok(())),
                disconnect_result: Mutex::new(Ok(())),
                change_bitrate_result: Mutex::new(Ok(())),
                playback_pause_result: Mutex::new(Ok(())),
                probe_failures: Mutex::new(0),
                probe_device_registered: Mutex::new(Some(true)),
                pc_output_volume: Mutex::new(None),
                session_credentials: Mutex::new(None),
            }
        }

        /// Make `connect` return session credentials, as the PC does for a
        /// phone microphone connection.
        pub fn with_session_credentials(self, token: &str, generation: u64) -> Self {
            *self.session_credentials.lock().unwrap() =
                Some((token.to_string(), SessionGeneration(generation)));
            self
        }

        pub fn set_session_credentials(&self, credentials: Option<(&str, u64)>) {
            *self.session_credentials.lock().unwrap() =
                credentials.map(|(token, generation)| (token.to_string(), SessionGeneration(generation)));
        }

        pub fn with_pc_output_volume(self, level: f32) -> Self {
            *self.pc_output_volume.lock().unwrap() = Some(level);
            self
        }

        pub fn with_probe_failures(self, n: u32) -> Self {
            *self.probe_failures.lock().unwrap() = n;
            self
        }

        pub fn with_unreachable_probe(self) -> Self {
            *self.probe_failures.lock().unwrap() = u32::MAX;
            self
        }

        pub fn with_probe_registration(self, registered: Option<bool>) -> Self {
            *self.probe_device_registered.lock().unwrap() = registered;
            self
        }

        #[allow(dead_code)]
        pub fn with_connect_error(self, err: String) -> Self {
            *self.connect_result.lock().unwrap() = Err(err);
            self
        }

        pub fn with_change_bitrate_error(self, err: String) -> Self {
            *self.change_bitrate_result.lock().unwrap() = Err(err);
            self
        }

        pub fn with_playback_pause_error(self, err: String) -> Self {
            *self.playback_pause_result.lock().unwrap() = Err(err);
            self
        }

        pub fn set_playback_pause_error(&self, err: Option<&str>) {
            *self.playback_pause_result.lock().unwrap() =
                err.map(str::to_string).map_or(Ok(()), Err);
        }

        pub fn set_disconnect_error(&self, err: Option<&str>) {
            *self.disconnect_result.lock().unwrap() =
                err.map(str::to_string).map_or(Ok(()), Err);
        }

        pub fn take_calls(&self) -> Vec<ControlClientCall> {
            self.calls.lock().unwrap().drain(..).collect()
        }
    }

    #[async_trait]
    impl StreamerControlClient for MockStreamerControlClient {
        async fn connect(&self, req: ConnectReq) -> Result<PresenceResponse, String> {
            self.calls.lock().unwrap().push(ControlClientCall::Connect {
                device_id: req.device_id.clone(),
                direction: req.direction,
            });
            self.connect_result
                .lock()
                .unwrap()
                .clone()
                .map(|_| {
                    let (session_token, session_generation) = match self
                        .session_credentials
                        .lock()
                        .unwrap()
                        .clone()
                    {
                        Some((token, generation)) => (Some(token), Some(generation)),
                        None => (None, None),
                    };
                    PresenceResponse {
                        device_id: DeviceId("test-streamer".to_string()),
                        streamer_name: "Test Streamer".to_string(),
                        is_offline: false,
                        pc_network_link: None,
                        device_registered: Some(true),
                        session_token,
                        session_generation,
                        pending_request_id: None,
                        device_auth_challenge: None,
                        pc_certificate_fingerprint: None,
                        pc_output_volume: *self.pc_output_volume.lock().unwrap(),
                    }
                })
        }

        async fn disconnect(
            &self,
            device_id: DeviceId,
            direction: StreamDirection,
        ) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(ControlClientCall::Disconnect {
                    device_id: device_id.clone(),
                    direction,
                });
            self.disconnect_result.lock().unwrap().clone()
        }

        async fn set_playback_paused(
            &self,
            device_id: DeviceId,
            paused: bool,
        ) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(ControlClientCall::SetPlaybackPaused { device_id, paused });
            self.playback_pause_result.lock().unwrap().clone()
        }

        async fn get_audio_sources(
            &self,
        ) -> Result<(Vec<AudioSource>, StreamerCapabilities), String> {
            self.calls
                .lock()
                .unwrap()
                .push(ControlClientCall::GetAudioSources);
            Ok((
                vec![],
                StreamerCapabilities {
                    supports_process_capture: false,
                    supports_volume_sync: false,
                },
            ))
        }

        async fn probe(&self, device_id: Option<DeviceId>) -> Result<PresenceResponse, String> {
            self.calls.lock().unwrap().push(ControlClientCall::Probe {
                device_id: device_id.clone(),
            });

            {
                let mut remaining = self.probe_failures.lock().unwrap();
                if *remaining > 0 {
                    if *remaining != u32::MAX {
                        *remaining -= 1;
                    }
                    return Err("connection refused".to_string());
                }
            }

            Ok(PresenceResponse {
                device_id: DeviceId("test-streamer".to_string()),
                streamer_name: "Test Streamer".to_string(),
                is_offline: false,
                pc_network_link: None,
                device_registered: *self.probe_device_registered.lock().unwrap(),
                session_token: None,
                session_generation: None,
                pending_request_id: None,
                device_auth_challenge: None,
                pc_certificate_fingerprint: None,
                pc_output_volume: None,
            })
        }

        async fn change_source(
            &self,
            device_id: DeviceId,
            source: AudioSource,
        ) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(ControlClientCall::ChangeSource { device_id, source });
            Ok(())
        }

        async fn change_bitrate(
            &self,
            device_id: DeviceId,
            bitrate: Option<i32>,
        ) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(ControlClientCall::ChangeBitrate { device_id, bitrate });
            self.change_bitrate_result.lock().unwrap().clone()
        }

        async fn get_process_list(&self) -> Result<Vec<ProcessInfo>, String> {
            self.calls
                .lock()
                .unwrap()
                .push(ControlClientCall::GetProcessList);
            Ok(vec![])
        }
    }

    pub struct MockStreamerControlClientFactory {
        pub client: Arc<MockStreamerControlClient>,
    }

    impl MockStreamerControlClientFactory {
        pub fn new(client: Arc<MockStreamerControlClient>) -> Self {
            Self { client }
        }
    }

    impl StreamerControlClientFactory for MockStreamerControlClientFactory {
        fn create(&self, _ip: IpAddr) -> Arc<dyn StreamerControlClient> {
            self.client.clone()
        }
    }

    #[allow(dead_code)]
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum PlatformCall {
        GetTransportType,
        DevicePublicKey,
        SignDeviceAuth,
        PairedPcIds,
        ForgetPcIdentity {
            pc_id: DeviceId,
        },
        SyncService {
            state: crate::traits::PlaybackState,
            is_exclusive: bool,
        },
        SetStreamingFlag {
            active: bool,
        },
        RequestMicrophonePermission,
        SyncMicrophoneService {
            active: bool,
        },
    }

    pub struct MockPlatformService {
        pub calls: Mutex<Vec<PlatformCall>>,
        transport_type: Mutex<Result<String, String>>,
        paired_pc_ids: Mutex<Result<Vec<DeviceId>, String>>,
        microphone_permission_error: Mutex<Option<String>>,
        microphone_service_error: Mutex<Option<String>>,
    }

    impl MockPlatformService {
        pub fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                transport_type: Mutex::new(Err("not android".to_string())),
                paired_pc_ids: Mutex::new(Ok(Vec::new())),
                microphone_permission_error: Mutex::new(None),
                microphone_service_error: Mutex::new(None),
            }
        }

        pub fn with_transport_type(self, transport: &str) -> Self {
            *self.transport_type.lock().unwrap() = Ok(transport.to_string());
            self
        }

        pub fn with_paired_pc_ids(self, ids: Vec<DeviceId>) -> Self {
            *self.paired_pc_ids.lock().unwrap() = Ok(ids);
            self
        }

        pub fn with_microphone_permission_error(self, error: &str) -> Self {
            *self.microphone_permission_error.lock().unwrap() = Some(error.to_string());
            self
        }

        pub fn with_microphone_service_error(self, error: &str) -> Self {
            *self.microphone_service_error.lock().unwrap() = Some(error.to_string());
            self
        }

        pub fn set_microphone_permission_error(&self, error: Option<&str>) {
            *self.microphone_permission_error.lock().unwrap() = error.map(str::to_string);
        }

        pub fn set_microphone_service_error(&self, error: Option<&str>) {
            *self.microphone_service_error.lock().unwrap() = error.map(str::to_string);
        }

        pub fn take_calls(&self) -> Vec<PlatformCall> {
            self.calls.lock().unwrap().drain(..).collect()
        }
    }

    impl PlatformService for MockPlatformService {
        fn get_transport_type(&self) -> Result<String, String> {
            self.calls
                .lock()
                .unwrap()
                .push(PlatformCall::GetTransportType);
            self.transport_type.lock().unwrap().clone()
        }

        fn sync_service(&self, state: crate::traits::PlaybackState, is_exclusive: bool) {
            self.calls.lock().unwrap().push(PlatformCall::SyncService {
                state,
                is_exclusive,
            });
        }

        fn device_public_key(&self) -> Result<String, String> {
            self.calls
                .lock()
                .unwrap()
                .push(PlatformCall::DevicePublicKey);
            Err("test device identity is not configured".into())
        }

        fn sign_device_auth(&self, _transcript: &[u8]) -> Result<String, String> {
            self.calls
                .lock()
                .unwrap()
                .push(PlatformCall::SignDeviceAuth);
            Err("test device identity is not configured".into())
        }

        fn trusted_pc_fingerprint(&self, _pc_id: &DeviceId) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn paired_pc_ids(&self) -> Result<Vec<DeviceId>, String> {
            self.calls.lock().unwrap().push(PlatformCall::PairedPcIds);
            self.paired_pc_ids.lock().unwrap().clone()
        }

        fn confirm_pc_identity(
            &self,
            _pc_id: &DeviceId,
            _pc_name: &str,
            _fingerprint: &str,
            _pairing_code: &str,
            _requires_approval: bool,
        ) -> Result<bool, String> {
            Ok(true)
        }

        fn remember_pc_identity(
            &self,
            _pc_id: &DeviceId,
            _fingerprint: &str,
        ) -> Result<(), String> {
            Ok(())
        }

        fn forget_pc_identity(&self, pc_id: &DeviceId) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(PlatformCall::ForgetPcIdentity {
                    pc_id: pc_id.clone(),
                });
            Ok(())
        }

        fn set_streaming_flag(&self, active: bool) {
            self.calls
                .lock()
                .unwrap()
                .push(PlatformCall::SetStreamingFlag { active });
        }

        fn request_microphone_permission(&self) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(PlatformCall::RequestMicrophonePermission);
            match self.microphone_permission_error.lock().unwrap().clone() {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }

        fn sync_microphone_service(&self, active: bool) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(PlatformCall::SyncMicrophoneService { active });
            match self.microphone_service_error.lock().unwrap().clone() {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
    }

    pub struct MockNetworkInfoProvider {
        local_ip: Mutex<Result<IpAddr, String>>,
        default_interface: Mutex<Result<InterfaceInfo, String>>,
        interfaces: Mutex<Vec<InterfaceInfo>>,
    }

    impl MockNetworkInfoProvider {
        pub fn new() -> Self {
            Self {
                local_ip: Mutex::new(Ok("192.168.1.100".parse().unwrap())),
                default_interface: Mutex::new(Err("no default interface".to_string())),
                interfaces: Mutex::new(Vec::new()),
            }
        }

        pub fn with_default_interface(self, iface: InterfaceInfo) -> Self {
            *self.default_interface.lock().unwrap() = Ok(iface);
            self
        }

        pub fn with_interfaces(self, interfaces: Vec<InterfaceInfo>) -> Self {
            *self.interfaces.lock().unwrap() = interfaces;
            self
        }
    }

    impl NetworkInfoProvider for MockNetworkInfoProvider {
        fn get_local_ip(&self) -> Result<IpAddr, String> {
            self.local_ip.lock().unwrap().clone()
        }

        fn get_default_interface(&self) -> Result<InterfaceInfo, String> {
            self.default_interface.lock().unwrap().clone()
        }

        fn get_interfaces(&self) -> Vec<InterfaceInfo> {
            self.interfaces.lock().unwrap().clone()
        }
    }
}
