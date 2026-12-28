use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gemacast_core::control::types::{ConnectReq, StreamDirection};
use gemacast_core::domain::types::{AudioSource, ConnectionMode, DeviceId, JitterConfig, LinkPair};

use crate::services::audio::volume::VolumeMix;
use crate::traits::{
    ConnectParams, FrontendNotifier, MicrophoneConnectParams, MicrophoneSessionParams,
    MicrophoneSessionStatus, PlatformService, PlaybackState, ResumeParams, SessionInfo,
    SessionManager, SessionParams, StreamerControlClientFactory,
};

async fn push_pc_level(
    volume_mix: &std::sync::Mutex<VolumeMix>,
    session: &dyn SessionManager,
    level: f32,
) {
    let effective = {
        let mut mix = volume_mix.lock().unwrap();
        mix.pc_level = Some(level);
        if mix.match_pc {
            Some(mix.effective())
        } else {
            None
        }
    };
    if let Some(effective) = effective {
        session.set_volume(effective).await;
    }
}

#[derive(Debug, Clone)]
pub struct AutoPausedPlayback {
    device_id: DeviceId,
    target_ip: IpAddr,
    generation: Option<gemacast_core::control::SessionGeneration>,
}

pub struct AudioService {
    pub session: Arc<dyn SessionManager>,
    pub client_factory: Arc<dyn StreamerControlClientFactory>,
    pub notifier: Arc<dyn FrontendNotifier>,
    pub platform: Arc<dyn PlatformService>,
    pub is_streaming: Arc<AtomicBool>,
    pub is_microphone_active: Arc<AtomicBool>,
    /// Last successfully started microphone request, kept so foreground
    /// recovery can rebuild the capture session without asking the user.
    pub last_microphone_params: std::sync::Mutex<Option<MicrophoneConnectParams>>,
    pub playback_state: std::sync::Mutex<PlaybackState>,
    pub auto_paused_playback: std::sync::Mutex<Option<AutoPausedPlayback>>,
    pub cached_link_pair: std::sync::Mutex<Option<LinkPair>>,
    pub recovery_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    pub volume_mix: Arc<std::sync::Mutex<VolumeMix>>,
}

const RECOVERY_PROBE_INTERVAL: Duration = Duration::from_secs(2);

const RECOVERY_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

const RECOVERY_BUDGET: Duration = Duration::from_secs(60);

async fn run_link_recovery(
    client: Arc<dyn crate::traits::StreamerControlClient>,
    device_id: DeviceId,
    notifier: Arc<dyn FrontendNotifier>,
    interval: Duration,
    budget: Duration,
) {
    let started = tokio::time::Instant::now();
    let mut ticker = tokio::time::interval(interval);
    let mut attempts: u32 = 0;

    loop {
        ticker.tick().await;

        if started.elapsed() >= budget {
            tracing::warn!(
                "[AudioService] Link recovery gave up after {} attempts in {:?}",
                attempts,
                budget,
            );
            notifier.emit_link_recovery_gave_up();
            return;
        }

        attempts += 1;
        match client.probe(Some(device_id.clone())).await {
            Ok(presence) => {
                tracing::info!(
                    "[AudioService] Link recovered after {} attempts: streamer={}, offline={}, registered={:?}",
                    attempts,
                    presence.streamer_name,
                    presence.is_offline,
                    presence.device_registered,
                );
                notifier.emit_link_recovered(presence.device_registered);
                return;
            }
            Err(e) => {
                tracing::debug!(
                    "[AudioService] Link recovery attempt {} failed: {}",
                    attempts,
                    e
                );
            }
        }
    }
}

impl AudioService {
    fn playback_state(&self) -> PlaybackState {
        self.playback_state
            .lock()
            .map(|state| *state)
            .unwrap_or(PlaybackState::Stopped)
    }

    fn set_playback_state(&self, state: PlaybackState) {
        if let Ok(mut guard) = self.playback_state.lock() {
            *guard = state;
        }
    }

    fn clear_auto_paused_playback(&self) -> Option<AutoPausedPlayback> {
        self.auto_paused_playback
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    async fn restore_auto_paused_playback(&self) -> Result<(), String> {
        let Some(auto) = self.clear_auto_paused_playback() else {
            return Ok(());
        };
        let Some(info) = self.session.session_info().await else {
            tracing::info!("[AudioService] Playback session is gone; skipping automatic resume");
            return Ok(());
        };
        if info.device_id != auto.device_id.0
            || info.session_generation != auto.generation
            || info.target_ip != Some(auto.target_ip)
        {
            tracing::info!("[AudioService] Playback session changed; skipping automatic resume");
            return Ok(());
        }
        if self.playback_state() == PlaybackState::Stopped {
            return Ok(());
        }
        let client = self.client_factory.create(auto.target_ip);
        client
            .set_playback_paused(auto.device_id, false)
            .await
            .map_err(|error| {
                tracing::error!(
                    "[AudioService] Failed to resume PC playback after microphone stop: {error}"
                );
                format!("恢复电脑声音播放失败：{error}")
            })
    }

    async fn set_current_playback_paused(&self, paused: bool) -> Result<(), String> {
        let Some(info) = self.session.session_info().await else {
            return Ok(());
        };
        let Some(target_ip) = info.target_ip else {
            return Ok(());
        };
        let client = self.client_factory.create(target_ip);
        client
            .set_playback_paused(DeviceId(info.device_id), paused)
            .await
            .map_err(|error| {
                if paused {
                    format!("暂停电脑声音失败：{error}")
                } else {
                    format!("恢复电脑声音播放失败：{error}")
                }
            })
    }

    pub async fn connect_to_streamer(&self, params: ConnectParams) -> Result<(), String> {
        tracing::info!(
            "[AudioService] Connect: ip={}, device={:?}, mode={:?}, jitter_preset=min_{}ms/cap_{}ms",
            params.ip,
            params.device_id,
            params.mode,
            params.jitter_config.min_depth_ms,
            params.jitter_config.comfort_cap_ms,
        );
        self.stop_link_recovery();

        let ip_addr: IpAddr = params
            .ip
            .parse()
            .map_err(|e: std::net::AddrParseError| e.to_string())?;
        let client = self.client_factory.create(ip_addr);

        let response = client
            .connect(ConnectReq {
                device_id: params.device_id.clone(),
                device_name: params.device_name.clone(),
                source: None,
                mode: params.mode,
                direction: StreamDirection::PcToPhone,
                jitter_config: params.jitter_config.clone(),
                bitrate: params.bitrate,
                network_link: params.phone_network_link,
                pending_request_id: None,
                device_auth: None,
            })
            .await?;

        let phone_link = params
            .phone_network_link
            .unwrap_or(gemacast_core::domain::types::NetworkLink::Unknown);
        let pc_link = response
            .pc_network_link
            .unwrap_or(gemacast_core::domain::types::NetworkLink::Unknown);
        let link_pair = LinkPair {
            phone: phone_link,
            pc: pc_link,
        };
        *self.cached_link_pair.lock().unwrap() = Some(link_pair);

        if let Some(level) = response.pc_output_volume {
            self.apply_pc_output_volume(level).await?;
            self.notifier.emit_pc_volume_changed(level);
        }

        tracing::info!(
            "Network link pair: phone={:?}, pc={:?}, effective={:?}",
            link_pair.phone,
            link_pair.pc,
            link_pair.effective_link()
        );

        let effective_jitter_config = if params.jitter_config.is_auto_sentinel() {
            JitterConfig::for_link_pair(link_pair)
        } else {
            params.jitter_config
        };

        let is_tcp = params.mode == ConnectionMode::Adb;

        if let Err(error) = self
            .session
            .start_session(SessionParams {
                jitter_config: effective_jitter_config,
                is_tcp,
                exclusive_mode: params.exclusive_mode,
                target_ip: Some(ip_addr),
                mode: params.mode,
                device_id: params.device_id.to_string(),
                bitrate: params.bitrate,
                network_link: link_pair.effective_link(),
                session_token: response.session_token.clone(),
                session_generation: response.session_generation,
            })
            .await
        {
            let _ = client
                .disconnect(params.device_id.clone(), StreamDirection::PcToPhone)
                .await;
            *self.cached_link_pair.lock().unwrap() = None;
            return Err(error);
        }

        self.clear_auto_paused_playback();
        self.set_playback_state(PlaybackState::Playing);
        self.is_streaming.store(true, Ordering::Relaxed);
        self.platform.set_streaming_flag(true);
        self.platform
            .sync_service(PlaybackState::Playing, params.exclusive_mode);

        Ok(())
    }

    pub async fn disconnect_from_streamer(
        &self,
        ip: IpAddr,
        device_id: DeviceId,
    ) -> Result<(), String> {
        tracing::info!(
            "[AudioService] Disconnect: ip={}, device={:?}",
            ip,
            device_id
        );
        self.stop_link_recovery();
        self.clear_auto_paused_playback();

        let client = self.client_factory.create(ip);
        let _ = client
            .disconnect(device_id, StreamDirection::PcToPhone)
            .await;

        self.session.stop_session().await;

        *self.cached_link_pair.lock().unwrap() = None;

        self.set_playback_state(PlaybackState::Stopped);
        self.is_streaming.store(false, Ordering::Relaxed);
        if !self.is_microphone_active.load(Ordering::Relaxed) {
            self.platform.set_streaming_flag(false);
        }
        self.platform.sync_service(PlaybackState::Stopped, false);
        Ok(())
    }

    pub async fn start_audio_playback(&self, _resume: Option<ResumeParams>) -> Result<(), String> {
        tracing::info!("[AudioService] Resume playback");
        self.session.resume_playback().await?;
        let info = self.session.session_info().await;
        let exclusive = info.as_ref().is_some_and(|i| i.exclusive_mode);
        self.set_playback_state(PlaybackState::Playing);

        self.platform
            .sync_service(PlaybackState::Playing, exclusive);
        if self.is_microphone_active.load(Ordering::Relaxed) {
            self.clear_auto_paused_playback();
            self.set_current_playback_paused(false).await?;
        }
        Ok(())
    }

    pub async fn stop_audio_playback(
        &self,
        _ip: Option<IpAddr>,
        _device_id: Option<DeviceId>,
    ) -> Result<(), String> {
        tracing::info!("[AudioService] Pause playback");
        self.session.pause_playback().await?;
        self.set_playback_state(PlaybackState::Paused);

        self.platform.sync_service(PlaybackState::Paused, false);
        if self.is_microphone_active.load(Ordering::Relaxed) {
            self.clear_auto_paused_playback();
            self.set_current_playback_paused(true).await?;
        }
        Ok(())
    }

    pub async fn kill_playback(&self) -> Result<(), String> {
        tracing::warn!("[AudioService] Kill playback (forced teardown)");
        self.stop_link_recovery();
        self.clear_auto_paused_playback();
        self.session.stop_session().await;

        *self.cached_link_pair.lock().unwrap() = None;

        self.set_playback_state(PlaybackState::Stopped);
        self.is_streaming.store(false, Ordering::Relaxed);
        if !self.is_microphone_active.load(Ordering::Relaxed) {
            self.platform.set_streaming_flag(false);
        }
        self.platform.sync_service(PlaybackState::Stopped, false);
        Ok(())
    }

    pub fn notify_streaming_stopped(&self) {
        self.stop_link_recovery();
        self.clear_auto_paused_playback();
        self.set_playback_state(PlaybackState::Stopped);
        self.is_streaming.store(false, Ordering::Relaxed);
        if !self.is_microphone_active.load(Ordering::Relaxed) {
            self.platform.set_streaming_flag(false);
        }
        self.platform.sync_service(PlaybackState::Stopped, false);
    }

    /// Start the reverse audio path: phone microphone -> PC virtual input.
    pub async fn start_microphone_to_pc(
        &self,
        params: MicrophoneConnectParams,
    ) -> Result<(), String> {
        self.start_microphone_to_pc_with_auto_pause(params, true).await
    }

    /// Start the microphone direction. `auto_pause_playback` keeps the existing
    /// echo-avoidance behavior for a user-initiated start; explicit coexistence
    /// flows (for example the default microphone opened right after connecting)
    /// pass `false` so the PC keeps streaming playback alongside the microphone.
    pub async fn start_microphone_to_pc_with_auto_pause(
        &self,
        params: MicrophoneConnectParams,
        auto_pause_playback: bool,
    ) -> Result<(), String> {
        let stored_params = params.clone();
        let ip_addr: IpAddr = params
            .ip
            .parse()
            .map_err(|e: std::net::AddrParseError| e.to_string())?;

        // Permission must be granted before any HTTP connect or capture starts.
        self.platform.request_microphone_permission()?;

        if self.is_microphone_active.load(Ordering::Relaxed)
            || self.session.microphone_session_status().await.active
        {
            // Replacing an existing microphone session must not resume the
            // playback direction for one frame before we pause it again.
            self.stop_microphone_session_local().await;
        }

        // When the PC is actively sending audio, pause its transmission for the
        // lifetime of the microphone session so the two directions do not echo.
        let playback_info = if auto_pause_playback
            && self.playback_state() == PlaybackState::Playing
        {
            self.session.session_info().await
        } else {
            None
        };
        if let Some(info) = playback_info
            && let Some(target_ip) = info.target_ip
        {
            let device_id = DeviceId(info.device_id.clone());
            let client = self.client_factory.create(target_ip);
            client
                .set_playback_paused(device_id.clone(), true)
                .await
                .map_err(|error| format!("暂停电脑声音失败：{error}"))?;
            let auto = AutoPausedPlayback {
                device_id,
                target_ip,
                generation: info.session_generation,
            };
            if let Ok(mut guard) = self.auto_paused_playback.lock() {
                *guard = Some(auto);
            }
        }

        match self.start_microphone_session_inner(params, ip_addr).await {
            Ok(()) => {
                if let Ok(mut guard) = self.last_microphone_params.lock() {
                    *guard = Some(stored_params);
                }
                Ok(())
            }
            Err(error) => {
                let restore_error = self.restore_auto_paused_playback().await.err();
                Err(match restore_error {
                    Some(restore_error) => format!("{error}；{restore_error}"),
                    None => error,
                })
            }
        }
    }

    async fn start_microphone_session_inner(
        &self,
        params: MicrophoneConnectParams,
        ip_addr: IpAddr,
    ) -> Result<(), String> {
        let client = self.client_factory.create(ip_addr);
        let response = client
            .connect(ConnectReq {
                device_id: params.device_id.clone(),
                device_name: params.device_name.clone(),
                mode: params.mode,
                direction: StreamDirection::PhoneToPc,
                jitter_config: JitterConfig::default(),
                bitrate: Some(64_000),
                source: None,
                network_link: params.phone_network_link,
                pending_request_id: None,
                device_auth: None,
            })
            .await?;

        let (Some(session_token), Some(session_generation)) =
            (response.session_token, response.session_generation)
        else {
            let _ = client
                .disconnect(params.device_id.clone(), StreamDirection::PhoneToPc)
                .await;
            return Err("PC 未返回麦克风会话凭据，请重试".to_string());
        };

        // Android 14+ forbids starting a microphone foreground service from
        // the background; start FGS before Oboe capture so a refusal never
        // leaves an open input stream.
        if let Err(error) = self.platform.sync_microphone_service(true) {
            let _ = client
                .disconnect(params.device_id.clone(), StreamDirection::PhoneToPc)
                .await;
            return Err(error);
        }

        if let Err(error) = self
            .session
            .start_microphone_session(MicrophoneSessionParams {
                target_ip: ip_addr,
                mode: params.mode,
                device_id: params.device_id.clone(),
                device_name: params.device_name,
                session_token,
                session_generation,
            })
            .await
        {
            if let Err(stop_error) = self.platform.sync_microphone_service(false) {
                tracing::warn!(
                    "[AudioService] Failed to stop microphone service after capture failure: {stop_error}"
                );
            }
            let _ = client
                .disconnect(params.device_id.clone(), StreamDirection::PhoneToPc)
                .await;
            return Err(error);
        }

        self.is_microphone_active.store(true, Ordering::Relaxed);
        self.platform.set_streaming_flag(true);
        Ok(())
    }

    async fn stop_microphone_session_local(&self) {
        self.session.stop_microphone_session().await;
        if let Err(error) = self.platform.sync_microphone_service(false) {
            tracing::warn!("[AudioService] Failed to stop microphone service: {error}");
        }
        self.is_microphone_active.store(false, Ordering::Relaxed);
        if let Ok(mut guard) = self.last_microphone_params.lock() {
            *guard = None;
        }
        if !self.is_streaming.load(Ordering::Relaxed) {
            self.platform.set_streaming_flag(false);
        }
    }

    pub async fn stop_microphone_to_pc(&self) -> Result<(), String> {
        let status = self.session.microphone_session_status().await;
        let mut disconnect_error: Option<String> = None;
        if let (Some(ip), Some(device_id)) = (status.ip, status.device_id)
            && let Ok(ip_addr) = ip.parse::<IpAddr>()
        {
            let client = self.client_factory.create(ip_addr);
            if let Err(error) = client
                .disconnect(DeviceId(device_id), StreamDirection::PhoneToPc)
                .await
            {
                // PC may already have dropped the session; still stop local
                // capture immediately instead of leaving the mic hot.
                tracing::warn!("[AudioService] Failed to disconnect microphone session on PC: {error}");
                disconnect_error = Some(format!("通知电脑结束麦克风会话失败：{error}"));
            }
        }

        self.stop_microphone_session_local().await;
        let restore_error = self.restore_auto_paused_playback().await.err();
        match (disconnect_error, restore_error) {
            (Some(disconnect), Some(restore)) => Err(format!("{disconnect}；{restore}")),
            (Some(disconnect), None) => Err(disconnect),
            (None, Some(restore)) => Err(restore),
            (None, None) => Ok(()),
        }
    }

    pub async fn set_microphone_muted(&self, muted: bool) -> Result<(), String> {
        self.session.set_microphone_muted(muted).await
    }

    pub async fn microphone_status(&self) -> MicrophoneSessionStatus {
        let status = self.session.microphone_session_status().await;
        if status.active || !self.is_microphone_active.load(Ordering::Relaxed) {
            return status;
        }
        // Foreground recovery swaps the capture backend in place. Report the
        // logical session while the swap is in flight so the UI does not flicker
        // off during the short window where no backend session exists yet.
        match self
            .last_microphone_params
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
        {
            Some(params) => MicrophoneSessionStatus {
                active: true,
                muted: status.muted,
                input_level: status.input_level,
                device_id: Some(params.device_id.0),
                device_name: Some(params.device_name),
                mode: Some(params.mode),
                ip: Some(params.ip),
            },
            None => status,
        }
    }

    pub fn start_link_recovery(&self, ip: IpAddr, device_id: DeviceId) {
        self.start_link_recovery_paced(ip, device_id, RECOVERY_PROBE_INTERVAL, RECOVERY_BUDGET);
    }

    pub fn start_link_recovery_paced(
        &self,
        ip: IpAddr,
        device_id: DeviceId,
        interval: Duration,
        budget: Duration,
    ) {
        self.stop_link_recovery();

        let client = self
            .client_factory
            .create_with_timeout(ip, RECOVERY_PROBE_TIMEOUT);
        let notifier = self.notifier.clone();

        tracing::warn!(
            "[AudioService] Link lost — probing {} every {:?} for up to {:?}",
            ip,
            interval,
            budget,
        );

        let handle = tokio::spawn(async move {
            run_link_recovery(client, device_id, notifier, interval, budget).await;
        });

        *self.recovery_task.lock().unwrap() = Some(handle);
    }

    pub fn stop_link_recovery(&self) {
        if let Some(handle) = self.recovery_task.lock().unwrap().take() {
            handle.abort();
            tracing::info!("[AudioService] Link recovery cancelled");
        }
    }

    async fn start_session_from_info(
        &self,
        info: SessionInfo,
        exclusive_mode: bool,
    ) -> Result<(), String> {
        let jitter_config = if info.jitter_config.is_auto_sentinel() {
            if let Some(pair) = *self.cached_link_pair.lock().unwrap() {
                JitterConfig::for_link_pair(pair)
            } else {
                info.jitter_config
            }
        } else {
            info.jitter_config
        };

        let is_tcp = info.mode == ConnectionMode::Adb;

        self.session
            .start_session(SessionParams {
                jitter_config,
                is_tcp,
                exclusive_mode,
                target_ip: info.target_ip,
                mode: info.mode,
                device_id: info.device_id,
                bitrate: info.bitrate,
                network_link: info.network_link,
                session_token: info.session_token,
                session_generation: info.session_generation,
            })
            .await
    }

    pub async fn restart_session(&self, exclusive_mode: bool) -> Result<(), String> {
        let info = self
            .session
            .session_info()
            .await
            .ok_or("No active session to restart")?;

        tracing::info!(
            "[AudioService] Restart session: exclusive_mode={} (was {})",
            exclusive_mode,
            info.exclusive_mode,
        );

        self.start_session_from_info(info, exclusive_mode).await?;

        self.set_playback_state(PlaybackState::Playing);
        self.platform
            .sync_service(PlaybackState::Playing, exclusive_mode);

        Ok(())
    }

    async fn restart_playback_session_preserving_state(&self) -> Result<(), String> {
        let info = self
            .session
            .session_info()
            .await
            .ok_or("No active session to restart")?;
        let exclusive_mode = info.exclusive_mode;
        let state = self.playback_state();

        tracing::info!(
            "[AudioService] Rebuild playback session: exclusive_mode={}, state={:?}",
            exclusive_mode,
            state,
        );

        self.start_session_from_info(info, exclusive_mode).await?;
        if state == PlaybackState::Paused {
            self.session.pause_playback().await?;
        }
        self.platform.sync_service(state, exclusive_mode);

        Ok(())
    }

    /// Recover audio directions after returning to the foreground.
    ///
    /// MIUI/HyperOS can close an AAudio output stream and mute an existing
    /// AudioRecord while the app is backgrounded or the screen is locked.
    /// Reconcile playback (rebuilding the stream if needed) and rebuild an
    /// active microphone session so both directions resume without a manual
    /// reconnect.
    pub async fn recover_after_foreground(&self) -> Result<(), String> {
        let mut errors: Vec<String> = Vec::new();

        if self.session.session_info().await.is_some() {
            match self.session.refresh_playback().await {
                Ok(()) => {}
                Err(error) => {
                    tracing::warn!(
                        "[AudioService] Foreground playback refresh failed: {error}; rebuilding session"
                    );
                    if let Err(restart_error) =
                        self.restart_playback_session_preserving_state().await
                    {
                        tracing::warn!(
                            "[AudioService] Foreground playback rebuild failed: {restart_error}"
                        );
                        errors.push(restart_error);
                    }
                }
            }
        }

        if self.is_microphone_active.load(Ordering::Relaxed) {
            let params = self
                .last_microphone_params
                .lock()
                .ok()
                .and_then(|guard| guard.clone());
            match params {
                Some(params) => {
                    if let Err(error) = self.restart_microphone_after_foreground(params).await {
                        tracing::warn!(
                            "[AudioService] Foreground microphone restart failed: {error}"
                        );
                        errors.push(error);
                    }
                }
                None => {
                    tracing::warn!(
                        "[AudioService] Microphone is active but no restart parameters are stored"
                    );
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("；"))
        }
    }

    /// Rebuild an active microphone capture after returning to the foreground.
    ///
    /// Does not touch the PC playback pause state: an explicit coexist session
    /// keeps playing, and an auto-paused PC stream is already paused (the pause
    /// state survives reconnecting the PhoneToPc direction). Keeping the logical
    /// active flag and stored params in place lets `microphone_status` report the
    /// session continuously while the backend is replaced.
    async fn restart_microphone_after_foreground(
        &self,
        params: MicrophoneConnectParams,
    ) -> Result<(), String> {
        let ip_addr: IpAddr = params
            .ip
            .parse()
            .map_err(|e: std::net::AddrParseError| e.to_string())?;
        self.platform.request_microphone_permission()?;

        match self.start_microphone_session_inner(params.clone(), ip_addr).await {
            Ok(()) => {
                if let Ok(mut guard) = self.last_microphone_params.lock() {
                    *guard = Some(params);
                }
                Ok(())
            }
            Err(error) => {
                self.stop_microphone_session_local().await;
                let restore_error = self.restore_auto_paused_playback().await.err();
                Err(match restore_error {
                    Some(restore_error) => format!("{error}；{restore_error}"),
                    None => error,
                })
            }
        }
    }

    pub async fn update_jitter_config(&self, config: JitterConfig) -> Result<(), String> {
        let effective_config = if config.is_auto_sentinel() {
            if let Some(pair) = *self.cached_link_pair.lock().unwrap() {
                tracing::info!(
                    "[AudioService] Jitter config update: Auto sentinel → link-pair override ({:?})",
                    pair.effective_link(),
                );
                JitterConfig::for_link_pair(pair)
            } else {
                tracing::info!(
                    "[AudioService] Jitter config update: Auto sentinel (no cached link pair)"
                );
                config
            }
        } else {
            tracing::info!(
                "[AudioService] Jitter config update: min_depth={}ms, comfort_cap={}ms, static={:?}",
                config.min_depth_ms,
                config.comfort_cap_ms,
                config.static_target_ms,
            );
            config
        };

        self.session.update_jitter_config(effective_config).await;
        Ok(())
    }

    pub async fn set_volume(&self, linear: f32) -> Result<(), String> {
        let effective = {
            let mut mix = self.volume_mix.lock().unwrap();
            mix.user_gain = linear;
            mix.effective()
        };
        self.session.set_volume(effective).await;
        Ok(())
    }

    pub async fn set_match_pc_volume(&self, enabled: bool) -> Result<(), String> {
        let effective = {
            let mut mix = self.volume_mix.lock().unwrap();
            mix.match_pc = enabled;
            mix.effective()
        };
        self.session.set_volume(effective).await;
        Ok(())
    }

    pub async fn apply_pc_output_volume(&self, level: f32) -> Result<(), String> {
        push_pc_level(&self.volume_mix, self.session.as_ref(), level).await;
        Ok(())
    }

    #[cfg(test)]
    pub fn volume_mix(&self) -> VolumeMix {
        *self.volume_mix.lock().unwrap()
    }

    pub fn get_cached_link_pair(&self) -> Option<LinkPair> {
        *self.cached_link_pair.lock().unwrap()
    }

    pub async fn get_audio_sources(
        &self,
        ip: IpAddr,
    ) -> Result<
        (
            Vec<AudioSource>,
            gemacast_core::domain::types::StreamerCapabilities,
        ),
        String,
    > {
        let client = self.client_factory.create(ip);
        client.get_audio_sources().await
    }

    pub async fn probe_streamer(
        &self,
        ip: IpAddr,
        device_id: DeviceId,
    ) -> Result<gemacast_core::control::types::PresenceResponse, String> {
        let client = self.client_factory.create(ip);
        client.probe(Some(device_id)).await
    }

    pub async fn change_audio_source(
        &self,
        ip: IpAddr,
        device_id: DeviceId,
        source: AudioSource,
    ) -> Result<(), String> {
        let client = self.client_factory.create(ip);
        client.change_source(device_id, source).await
    }

    pub async fn change_audio_bitrate(
        &self,
        ip: IpAddr,
        device_id: DeviceId,
        bitrate: Option<i32>,
    ) -> Result<(), String> {
        let client = self.client_factory.create(ip);
        client.change_bitrate(device_id, bitrate).await?;
        self.session.update_bitrate(bitrate).await;
        Ok(())
    }

    pub async fn get_process_list(
        &self,
        ip: IpAddr,
    ) -> Result<Vec<gemacast_core::domain::types::ProcessInfo>, String> {
        let client = self.client_factory.create(ip);
        client.get_process_list().await
    }

    pub async fn establish_websocket(
        &self,
        streamer_ip: IpAddr,
        device_id: String,
    ) -> Result<(), String> {
        let client_factory = self.client_factory.clone();
        let session = self.session.clone();
        let notifier = self.notifier.clone();
        let volume_mix = self.volume_mix.clone();
        let task = tokio::spawn(async move {
            const RETRY_DELAYS: [std::time::Duration; 4] = [
                std::time::Duration::from_millis(250),
                std::time::Duration::from_millis(500),
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(2),
            ];

            for retry_delay in RETRY_DELAYS
                .into_iter()
                .chain(std::iter::once(std::time::Duration::ZERO))
            {
                if session.session_info().await.is_none() {
                    return;
                }
                let credentials = client_factory.session_credentials(
                    streamer_ip,
                    &DeviceId(device_id.clone()),
                    StreamDirection::PcToPhone,
                );
                let ws_client = match gemacast_core::control::WsControlClient::new_with_credentials(
                    streamer_ip,
                    &device_id,
                    credentials
                        .as_ref()
                        .map(|credentials| credentials.token.as_str()),
                    credentials
                        .as_ref()
                        .map(|credentials| credentials.pc_certificate_fingerprint.as_str()),
                )
                .await
                {
                    Ok(client) => client,
                    Err(error) => {
                        tracing::warn!("WebSocket connection failed: {error}");
                        if retry_delay.is_zero() {
                            return;
                        }
                        tokio::time::sleep(retry_delay).await;
                        continue;
                    }
                };

                loop {
                    match ws_client.recv_event().await {
                        Ok(gemacast_core::control::types::WsEvent::Disconnect) => {
                            notifier.emit_ws_disconnect();
                            return;
                        }
                        Ok(gemacast_core::control::types::WsEvent::Error { message }) => {
                            notifier.emit_ws_error(message);
                            notifier.emit_ws_disconnect();
                            return;
                        }
                        Ok(gemacast_core::control::types::WsEvent::VolumeChanged { level }) => {
                            push_pc_level(&volume_mix, session.as_ref(), level).await;
                            notifier.emit_pc_volume_changed(level);
                        }
                        Err(error) => {
                            tracing::warn!("WebSocket control channel dropped: {error}");
                            if retry_delay.is_zero() {
                                return;
                            }
                            tokio::time::sleep(retry_delay).await;
                            break;
                        }
                    }
                }
            }
        });

        self.session.start_ws_client(task).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::mocks::*;
    use crate::traits::SessionInfo;

    fn make_service(
        session: Arc<MockSessionManager>,
        client: Arc<MockStreamerControlClient>,
        platform: Arc<MockPlatformService>,
    ) -> AudioService {
        make_service_with_notifier(
            session,
            client,
            platform,
            Arc::new(MockFrontendNotifier::new()),
        )
    }

    fn make_service_with_notifier(
        session: Arc<MockSessionManager>,
        client: Arc<MockStreamerControlClient>,
        platform: Arc<MockPlatformService>,
        notifier: Arc<MockFrontendNotifier>,
    ) -> AudioService {
        let factory = Arc::new(MockStreamerControlClientFactory::new(client));
        AudioService {
            session,
            client_factory: factory,
            notifier,
            platform,
            is_streaming: Arc::new(AtomicBool::new(false)),
            is_microphone_active: Arc::new(AtomicBool::new(false)),
            last_microphone_params: std::sync::Mutex::new(None),
            playback_state: std::sync::Mutex::new(PlaybackState::Stopped),
            auto_paused_playback: std::sync::Mutex::new(None),
            cached_link_pair: std::sync::Mutex::new(None),
            recovery_task: std::sync::Mutex::new(None),
            volume_mix: Arc::new(std::sync::Mutex::new(VolumeMix::default())),
        }
    }

    #[tokio::test]
    async fn connect_should_send_http_then_start_session() {
        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        service
            .connect_to_streamer(ConnectParams {
                ip: "192.168.1.5".to_string(),
                device_id: DeviceId("phone-1".into()),
                device_name: "My Phone".into(),
                mode: ConnectionMode::Wifi,
                exclusive_mode: false,
                jitter_config: JitterConfig::default(),
                bitrate: None,
                phone_network_link: None,
            })
            .await
            .unwrap();

        let client_calls = client.take_calls();
        assert_eq!(client_calls.len(), 1);
        assert!(
            matches!(
                &client_calls[0],
                ControlClientCall::Connect { device_id, .. } if device_id.0 == "phone-1"
            )
        );

        let session_calls = session.take_calls();
        assert!(
            session_calls
                .iter()
                .any(|c| matches!(c, SessionCall::StartSession { .. }))
        );

        let platform_calls = platform.take_calls();
        assert!(
            platform_calls
                .iter()
                .any(|c| matches!(c, PlatformCall::SetStreamingFlag { active: true }))
        );
        assert!(platform_calls.iter().any(|c| matches!(
            c,
            PlatformCall::SyncService {
                state: PlaybackState::Playing,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn connect_should_disconnect_streamer_when_local_playback_start_fails() {
        let session =
            Arc::new(MockSessionManager::new().with_start_error("audio output failed".into()));
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session, client.clone(), platform);

        let result = service
            .connect_to_streamer(ConnectParams {
                ip: "192.168.1.5".to_string(),
                device_id: DeviceId("phone-1".into()),
                device_name: "My Phone".into(),
                mode: ConnectionMode::Wifi,
                exclusive_mode: false,
                jitter_config: JitterConfig::default(),
                bitrate: Some(128000),
                phone_network_link: None,
            })
            .await;

        assert_eq!(result.unwrap_err(), "audio output failed");
        assert!(client.take_calls().iter().any(|call| matches!(
            call,
            ControlClientCall::Disconnect {
                device_id,
                direction: StreamDirection::PcToPhone,
            } if device_id.0 == "phone-1"
        )));
        assert!(!service.is_streaming.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn disconnect_should_stop_session_and_sync() {
        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        service
            .disconnect_from_streamer("192.168.1.5".parse().unwrap(), DeviceId("phone-1".into()))
            .await
            .unwrap();

        let client_calls = client.take_calls();
        assert!(matches!(
            &client_calls[0],
            ControlClientCall::Disconnect {
                device_id,
                direction: StreamDirection::PcToPhone,
            } if device_id.0 == "phone-1"
        ));

        let session_calls = session.take_calls();
        assert!(
            session_calls
                .iter()
                .any(|c| matches!(c, SessionCall::StopSession))
        );

        let platform_calls = platform.take_calls();
        assert!(
            platform_calls
                .iter()
                .any(|c| matches!(c, PlatformCall::SetStreamingFlag { active: false }))
        );
    }

    #[tokio::test]
    async fn start_playback_should_call_resume_playback() {
        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        service.start_audio_playback(None).await.unwrap();

        let session_calls = session.take_calls();
        assert!(
            session_calls
                .iter()
                .any(|c| matches!(c, SessionCall::ResumePlayback))
        );
    }

    #[tokio::test]
    async fn start_playback_should_not_send_http_reconnect() {
        let session = Arc::new(MockSessionManager::new().with_session_info(SessionInfo {
            exclusive_mode: false,
            exclusive_granted: false,
            mode: ConnectionMode::Wifi,
            bitrate: Some(128000),
            jitter_config: JitterConfig::default(),
            target_ip: Some("192.168.1.5".parse().unwrap()),
            device_id: "phone-1".into(),
            network_link: gemacast_core::domain::types::NetworkLink::Unknown,
            session_token: None,
            session_generation: None,
        }));
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        service
            .start_audio_playback(Some(ResumeParams {
                ip: "192.168.1.5".parse().unwrap(),
                device_id: DeviceId("phone-1".into()),
                device_name: "My Phone".into(),
            }))
            .await
            .unwrap();

        let client_calls = client.take_calls();
        assert_eq!(client_calls.len(), 0);
    }

    #[tokio::test]
    async fn stop_playback_should_pause_not_stop_session() {
        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        service
            .stop_audio_playback(
                Some("192.168.1.5".parse().unwrap()),
                Some(DeviceId("phone-1".into())),
            )
            .await
            .unwrap();

        let session_calls = session.take_calls();
        assert!(
            session_calls
                .iter()
                .any(|c| matches!(c, SessionCall::PausePlayback))
        );
        assert!(
            !session_calls
                .iter()
                .any(|c| matches!(c, SessionCall::StopSession))
        );

        let client_calls = client.take_calls();
        assert_eq!(client_calls.len(), 0);

        let platform_calls = platform.take_calls();
        assert!(platform_calls.iter().any(|c| matches!(
            c,
            PlatformCall::SyncService {
                state: PlaybackState::Paused,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn kill_playback_should_stop_everything() {
        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        service.kill_playback().await.unwrap();

        let session_calls = session.take_calls();
        assert!(
            session_calls
                .iter()
                .any(|c| matches!(c, SessionCall::StopSession))
        );

        let platform_calls = platform.take_calls();
        assert!(
            platform_calls
                .iter()
                .any(|c| matches!(c, PlatformCall::SetStreamingFlag { active: false }))
        );
        assert!(platform_calls.iter().any(|c| matches!(
            c,
            PlatformCall::SyncService {
                state: PlaybackState::Stopped,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn notify_streaming_stopped_should_sync_the_service_to_stopped() {
        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        service.notify_streaming_stopped();

        let platform_calls = platform.take_calls();
        assert!(
            platform_calls
                .iter()
                .any(|c| matches!(c, PlatformCall::SetStreamingFlag { active: false })),
            "the streaming flag must still be cleared"
        );
        assert!(
            platform_calls.iter().any(|c| matches!(
                c,
                PlatformCall::SyncService {
                    state: PlaybackState::Stopped,
                    ..
                }
            )),
            "notify_streaming_stopped must sync the service, got {platform_calls:?}"
        );
        assert!(!service.is_streaming.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn every_stop_path_should_sync_the_service() {
        fn synced_stopped(calls: &[PlatformCall]) -> bool {
            calls.iter().any(|c| {
                matches!(
                    c,
                    PlatformCall::SyncService {
                        state: PlaybackState::Stopped,
                        ..
                    }
                )
            })
        }

        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(
            Arc::new(MockSessionManager::new()),
            Arc::new(MockStreamerControlClient::new()),
            platform.clone(),
        );
        service
            .disconnect_from_streamer("192.168.1.5".parse().unwrap(), DeviceId("phone-1".into()))
            .await
            .unwrap();
        assert!(
            synced_stopped(&platform.take_calls()),
            "disconnect_from_streamer must sync the service"
        );

        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(
            Arc::new(MockSessionManager::new()),
            Arc::new(MockStreamerControlClient::new()),
            platform.clone(),
        );
        service.kill_playback().await.unwrap();
        assert!(
            synced_stopped(&platform.take_calls()),
            "kill_playback must sync the service"
        );

        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(
            Arc::new(MockSessionManager::new()),
            Arc::new(MockStreamerControlClient::new()),
            platform.clone(),
        );
        service.notify_streaming_stopped();
        assert!(
            synced_stopped(&platform.take_calls()),
            "notify_streaming_stopped must sync the service"
        );
    }

    #[tokio::test]
    async fn change_bitrate_should_update_session_and_send_http() {
        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        service
            .change_audio_bitrate(
                "192.168.1.5".parse().unwrap(),
                DeviceId("phone-1".into()),
                Some(256000),
            )
            .await
            .unwrap();

        let session_calls = session.take_calls();
        assert!(session_calls.iter().any(|c| matches!(
            c,
            SessionCall::UpdateBitrate {
                bitrate: Some(256000)
            }
        )));

        let client_calls = client.take_calls();
        assert!(matches!(
            &client_calls[0],
            ControlClientCall::ChangeBitrate {
                bitrate: Some(256000),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn failed_bitrate_change_should_preserve_session_bitrate() {
        let session = Arc::new(MockSessionManager::new());
        let client =
            Arc::new(MockStreamerControlClient::new().with_change_bitrate_error("rejected".into()));
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client, platform);

        let result = service
            .change_audio_bitrate(
                "192.168.1.5".parse().unwrap(),
                DeviceId("phone-1".into()),
                Some(256000),
            )
            .await;

        assert_eq!(result.unwrap_err(), "rejected");
        assert!(
            !session
                .take_calls()
                .iter()
                .any(|call| matches!(call, SessionCall::UpdateBitrate { .. }))
        );
    }

    #[tokio::test]
    async fn update_jitter_config_should_reapply_cached_link_pair_for_auto_sentinel() {
        use gemacast_core::domain::types::NetworkLink;

        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        let pair = LinkPair {
            phone: NetworkLink::Wifi5Ghz,
            pc: NetworkLink::Wifi5Ghz,
        };
        *service.cached_link_pair.lock().unwrap() = Some(pair);

        let auto_config = JitterConfig {
            min_depth_ms: 25,
            comfort_cap_ms: 1000,
            peak_decay_halflife_ms: 0,
            resume_threshold_pct: 0.25,
            static_target_ms: None,
        };

        service.update_jitter_config(auto_config).await.unwrap();

        let calls = session.take_calls();
        assert!(
            calls
                .iter()
                .any(|c| matches!(c, SessionCall::UpdateJitterConfig)),
            "Expected UpdateJitterConfig call"
        );
    }

    #[tokio::test]
    async fn update_jitter_config_should_passthrough_non_auto_config() {
        use gemacast_core::domain::types::NetworkLink;

        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        let pair = LinkPair {
            phone: NetworkLink::Wifi5Ghz,
            pc: NetworkLink::Wifi5Ghz,
        };
        *service.cached_link_pair.lock().unwrap() = Some(pair);

        let balanced_config = JitterConfig {
            min_depth_ms: 10,
            comfort_cap_ms: 200,
            peak_decay_halflife_ms: 3500,
            resume_threshold_pct: 0.75,
            static_target_ms: None,
        };

        service.update_jitter_config(balanced_config).await.unwrap();

        let calls = session.take_calls();
        assert!(
            calls
                .iter()
                .any(|c| matches!(c, SessionCall::UpdateJitterConfig))
        );
    }

    #[tokio::test]
    async fn update_jitter_config_should_passthrough_auto_when_no_cache() {
        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        assert!(service.cached_link_pair.lock().unwrap().is_none());

        let auto_config = JitterConfig {
            min_depth_ms: 25,
            comfort_cap_ms: 1000,
            peak_decay_halflife_ms: 0,
            resume_threshold_pct: 0.25,
            static_target_ms: None,
        };

        service.update_jitter_config(auto_config).await.unwrap();

        let calls = session.take_calls();
        assert!(
            calls
                .iter()
                .any(|c| matches!(c, SessionCall::UpdateJitterConfig))
        );
    }

    #[tokio::test]
    async fn disconnect_should_clear_cached_link_pair() {
        use gemacast_core::domain::types::NetworkLink;

        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        *service.cached_link_pair.lock().unwrap() = Some(LinkPair {
            phone: NetworkLink::Wifi5Ghz,
            pc: NetworkLink::Ethernet,
        });

        service
            .disconnect_from_streamer("192.168.1.5".parse().unwrap(), DeviceId("phone-1".into()))
            .await
            .unwrap();

        assert!(service.cached_link_pair.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn kill_playback_should_clear_cached_link_pair() {
        use gemacast_core::domain::types::NetworkLink;

        let session = Arc::new(MockSessionManager::new());
        let client = Arc::new(MockStreamerControlClient::new());
        let platform = Arc::new(MockPlatformService::new());
        let service = make_service(session.clone(), client.clone(), platform.clone());

        *service.cached_link_pair.lock().unwrap() = Some(LinkPair {
            phone: NetworkLink::Adb,
            pc: NetworkLink::Ethernet,
        });

        service.kill_playback().await.unwrap();

        assert!(service.cached_link_pair.lock().unwrap().is_none());
    }

    mod link_recovery {
        use super::*;

        const IP: &str = "192.168.1.5";
        const INTERVAL: Duration = Duration::from_secs(2);
        const BUDGET: Duration = Duration::from_secs(60);

        fn probe_count(calls: &[ControlClientCall]) -> usize {
            calls
                .iter()
                .filter(|c| matches!(c, ControlClientCall::Probe { .. }))
                .count()
        }

        async fn drain(service: &AudioService) {
            let handle = service.recovery_task.lock().unwrap().take();
            if let Some(handle) = handle {
                let _ = handle.await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn link_recovery_should_report_the_pc_registration_once_it_answers() {
            let session = Arc::new(MockSessionManager::new());
            let client = Arc::new(
                MockStreamerControlClient::new()
                    .with_probe_failures(3)
                    .with_probe_registration(Some(true)),
            );
            let platform = Arc::new(MockPlatformService::new());
            let notifier = Arc::new(MockFrontendNotifier::new());
            let service =
                make_service_with_notifier(session, client.clone(), platform, notifier.clone());

            service.start_link_recovery_paced(
                IP.parse().unwrap(),
                DeviceId("phone-1".into()),
                INTERVAL,
                BUDGET,
            );
            drain(&service).await;

            assert_eq!(probe_count(&client.take_calls()), 4);
            assert!(matches!(
                notifier.take_events().as_slice(),
                [FrontendEvent::LinkRecovered {
                    device_registered: Some(true)
                }]
            ));
        }

        #[tokio::test(start_paused = true)]
        async fn a_recovery_probe_should_carry_our_device_id() {
            let session = Arc::new(MockSessionManager::new());
            let client = Arc::new(MockStreamerControlClient::new());
            let platform = Arc::new(MockPlatformService::new());
            let service = make_service(session, client.clone(), platform);

            service.start_link_recovery_paced(
                IP.parse().unwrap(),
                DeviceId("phone-1".into()),
                INTERVAL,
                BUDGET,
            );
            drain(&service).await;

            let calls = client.take_calls();
            assert!(matches!(
                calls.as_slice(),
                [ControlClientCall::Probe { device_id: Some(id) }] if id.0 == "phone-1"
            ));
        }

        #[tokio::test(start_paused = true)]
        async fn link_recovery_should_give_up_once_its_budget_is_spent() {
            let session = Arc::new(MockSessionManager::new());
            let client = Arc::new(MockStreamerControlClient::new().with_unreachable_probe());
            let platform = Arc::new(MockPlatformService::new());
            let notifier = Arc::new(MockFrontendNotifier::new());
            let service =
                make_service_with_notifier(session, client.clone(), platform, notifier.clone());

            service.start_link_recovery_paced(
                IP.parse().unwrap(),
                DeviceId("phone-1".into()),
                INTERVAL,
                BUDGET,
            );
            drain(&service).await;

            assert_eq!(probe_count(&client.take_calls()), 30);
            assert!(matches!(
                notifier.take_events().as_slice(),
                [FrontendEvent::LinkRecoveryGaveUp]
            ));
        }

        #[tokio::test(start_paused = true)]
        async fn a_forced_teardown_should_cancel_link_recovery() {
            let session = Arc::new(MockSessionManager::new());
            let client = Arc::new(MockStreamerControlClient::new().with_unreachable_probe());
            let platform = Arc::new(MockPlatformService::new());
            let notifier = Arc::new(MockFrontendNotifier::new());
            let service =
                make_service_with_notifier(session, client.clone(), platform, notifier.clone());

            service.start_link_recovery_paced(
                IP.parse().unwrap(),
                DeviceId("phone-1".into()),
                INTERVAL,
                BUDGET,
            );

            tokio::time::sleep(INTERVAL * 3).await;
            let probes_before = probe_count(&client.take_calls());
            assert!(probes_before > 0);

            service.kill_playback().await.unwrap();

            tokio::time::sleep(BUDGET * 2).await;
            assert_eq!(probe_count(&client.take_calls()), 0);
            assert!(
                !notifier
                    .take_events()
                    .iter()
                    .any(|e| matches!(e, FrontendEvent::LinkRecoveryGaveUp)),
            );
            assert!(service.recovery_task.lock().unwrap().is_none());
        }

        #[tokio::test(start_paused = true)]
        async fn a_second_link_loss_should_not_stack_a_second_prober() {
            let session = Arc::new(MockSessionManager::new());
            let client = Arc::new(MockStreamerControlClient::new().with_unreachable_probe());
            let platform = Arc::new(MockPlatformService::new());
            let service = make_service(session, client.clone(), platform);

            service.start_link_recovery_paced(
                IP.parse().unwrap(),
                DeviceId("phone-1".into()),
                INTERVAL,
                BUDGET,
            );
            service.start_link_recovery_paced(
                IP.parse().unwrap(),
                DeviceId("phone-1".into()),
                INTERVAL,
                BUDGET,
            );
            drain(&service).await;

            assert_eq!(probe_count(&client.take_calls()), 30);
        }
    }

    mod pc_volume_matching {
        use super::*;

        fn volumes(calls: &[SessionCall]) -> Vec<f32> {
            calls
                .iter()
                .filter_map(|c| match c {
                    SessionCall::SetVolume { linear } => Some(*linear),
                    _ => None,
                })
                .collect()
        }

        fn service() -> (Arc<MockSessionManager>, AudioService) {
            let session = Arc::new(MockSessionManager::new());
            let client = Arc::new(MockStreamerControlClient::new());
            let platform = Arc::new(MockPlatformService::new());
            let service = make_service(session.clone(), client, platform);
            (session, service)
        }

        #[tokio::test]
        async fn the_user_gain_reaches_the_session_untouched_while_matching_is_off() {
            let (session, service) = service();

            service.set_volume(0.5).await.unwrap();

            assert_eq!(volumes(&session.take_calls()), vec![0.5]);
        }

        #[tokio::test]
        async fn a_pc_level_arriving_while_matching_is_off_is_remembered_but_not_applied() {
            let (session, service) = service();

            service.set_volume(1.0).await.unwrap();
            session.take_calls();
            service.apply_pc_output_volume(0.25).await.unwrap();

            assert!(volumes(&session.take_calls()).is_empty());
            assert_eq!(service.volume_mix().pc_level, Some(0.25));
        }

        #[tokio::test]
        async fn turning_matching_on_applies_the_remembered_pc_level_immediately() {
            let (session, service) = service();

            service.set_volume(1.0).await.unwrap();
            service.apply_pc_output_volume(0.25).await.unwrap();
            session.take_calls();
            service.set_match_pc_volume(true).await.unwrap();

            assert_eq!(volumes(&session.take_calls()), vec![0.25]);
        }

        #[tokio::test]
        async fn a_pc_level_arriving_while_matching_is_on_scales_the_user_gain() {
            let (session, service) = service();

            service.set_volume(0.8).await.unwrap();
            service.set_match_pc_volume(true).await.unwrap();
            session.take_calls();
            service.apply_pc_output_volume(0.5).await.unwrap();

            assert_eq!(volumes(&session.take_calls()), vec![0.4]);
        }

        #[tokio::test]
        async fn turning_matching_off_restores_the_unscaled_user_gain() {
            let (session, service) = service();

            service.set_volume(0.8).await.unwrap();
            service.apply_pc_output_volume(0.5).await.unwrap();
            service.set_match_pc_volume(true).await.unwrap();
            session.take_calls();
            service.set_match_pc_volume(false).await.unwrap();

            assert_eq!(volumes(&session.take_calls()), vec![0.8]);
        }

        async fn connect(service: &AudioService) {
            service
                .connect_to_streamer(ConnectParams {
                    ip: "192.168.1.5".to_string(),
                    device_id: DeviceId("phone-1".into()),
                    device_name: "My Phone".into(),
                    mode: ConnectionMode::Wifi,
                    exclusive_mode: false,
                    jitter_config: JitterConfig::default(),
                    bitrate: None,
                    phone_network_link: None,
                })
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn the_handshake_seeds_the_pc_level_and_announces_it_to_the_frontend() {
            let session = Arc::new(MockSessionManager::new());
            let client = Arc::new(MockStreamerControlClient::new().with_pc_output_volume(0.35));
            let platform = Arc::new(MockPlatformService::new());
            let notifier = Arc::new(MockFrontendNotifier::new());
            let service = make_service_with_notifier(session, client, platform, notifier.clone());

            connect(&service).await;

            assert_eq!(service.volume_mix().pc_level, Some(0.35));
            assert!(
                notifier
                    .take_events()
                    .iter()
                    .any(|e| matches!(e, FrontendEvent::PcVolumeChanged(level) if *level == 0.35))
            );
        }

        #[tokio::test]
        async fn a_streamer_that_reports_no_pc_level_leaves_the_mix_unseeded() {
            let session = Arc::new(MockSessionManager::new());
            let client = Arc::new(MockStreamerControlClient::new());
            let platform = Arc::new(MockPlatformService::new());
            let notifier = Arc::new(MockFrontendNotifier::new());
            let service = make_service_with_notifier(session, client, platform, notifier.clone());

            connect(&service).await;

            assert_eq!(service.volume_mix().pc_level, None);
            assert!(
                !notifier
                    .take_events()
                    .iter()
                    .any(|e| matches!(e, FrontendEvent::PcVolumeChanged(_)))
            );
        }

        #[tokio::test]
        async fn moving_the_gain_slider_while_matching_keeps_the_pc_scaling() {
            let (session, service) = service();

            service.apply_pc_output_volume(0.5).await.unwrap();
            service.set_match_pc_volume(true).await.unwrap();
            session.take_calls();
            service.set_volume(0.6).await.unwrap();

            assert_eq!(volumes(&session.take_calls()), vec![0.3]);
        }
    }

    mod microphone {
        use super::*;
        use gemacast_core::control::types::StreamDirection;

        fn mic_params() -> MicrophoneConnectParams {
            MicrophoneConnectParams {
                ip: "192.168.1.5".to_string(),
                device_id: DeviceId("phone-1".into()),
                device_name: "My Phone".into(),
                mode: ConnectionMode::Wifi,
                phone_network_link: None,
            }
        }

        fn make_mic_service(
            permission_error: Option<&str>,
            service_error: Option<&str>,
            capture_error: Option<&str>,
            with_credentials: bool,
        ) -> (
            Arc<MockSessionManager>,
            Arc<MockStreamerControlClient>,
            Arc<MockPlatformService>,
            AudioService,
        ) {
            let session = Arc::new(MockSessionManager::new());
            if let Some(error) = capture_error {
                session.set_microphone_start_error(Some(error));
            }
            let client = Arc::new(MockStreamerControlClient::new());
            if with_credentials {
                client.set_session_credentials(Some(("mic-token", 42)));
            }
            let platform = Arc::new(MockPlatformService::new());
            if let Some(error) = permission_error {
                platform.set_microphone_permission_error(Some(error));
            }
            if let Some(error) = service_error {
                platform.set_microphone_service_error(Some(error));
            }
            let service = make_service(session.clone(), client.clone(), platform.clone());
            (session, client, platform, service)
        }

        #[tokio::test]
        async fn denied_permission_never_connects_or_starts_capture() {
            let (session, client, platform, service) = make_mic_service(
                Some("麦克风权限被拒绝"),
                None,
                None,
                true,
            );

            let error = service
                .start_microphone_to_pc(mic_params())
                .await
                .expect_err("permission denial must fail");
            assert!(error.contains("麦克风权限"));

            assert!(
                !client
                    .take_calls()
                    .iter()
                    .any(|c| matches!(c, ControlClientCall::Connect { .. }))
            );
            assert!(
                !session
                    .take_calls()
                    .iter()
                    .any(|c| matches!(c, SessionCall::StartMicrophoneSession))
            );
            assert!(
                !platform
                    .take_calls()
                    .iter()
                    .any(|c| matches!(c, PlatformCall::SyncMicrophoneService { active: true }))
            );
            assert!(!service.is_microphone_active.load(Ordering::Relaxed));
            assert!(!service.microphone_status().await.active);
        }

        #[tokio::test]
        async fn successful_start_uses_phone_to_pc_direction_and_starts_fgs_before_capture() {
            let (session, client, platform, service) = make_mic_service(None, None, None, true);

            service.start_microphone_to_pc(mic_params()).await.unwrap();

            let client_calls = client.take_calls();
            assert_eq!(client_calls.len(), 1);
            assert!(matches!(
                &client_calls[0],
                ControlClientCall::Connect {
                    device_id,
                    direction: StreamDirection::PhoneToPc,
                } if device_id.0 == "phone-1"
            ));

            let platform_calls = platform.take_calls();
            let permission_idx = platform_calls
                .iter()
                .position(|c| matches!(c, PlatformCall::RequestMicrophonePermission))
                .expect("permission requested");
            let fgs_idx = platform_calls
                .iter()
                .position(|c| matches!(c, PlatformCall::SyncMicrophoneService { active: true }))
                .expect("microphone FGS started");
            assert!(permission_idx < fgs_idx);

            let session_calls = session.take_calls();
            assert!(
                session_calls
                    .iter()
                    .any(|c| matches!(c, SessionCall::StartMicrophoneSession))
            );
            let params = session.microphone_session_params().unwrap();
            assert_eq!(params.session_token, "mic-token");
            assert_eq!(params.session_generation.0, 42);
            assert!(!service.is_streaming.load(Ordering::Relaxed));
            assert!(service.is_microphone_active.load(Ordering::Relaxed));
            assert!(service.microphone_status().await.active);
        }

        #[tokio::test]
        async fn fgs_failure_disconnects_pc_and_never_starts_capture() {
            let (session, client, platform, service) =
                make_mic_service(None, Some("Android 14 后台限制"), None, true);

            let error = service
                .start_microphone_to_pc(mic_params())
                .await
                .expect_err("FGS failure must abort microphone start");
            assert!(error.contains("Android 14"));

            let client_calls = client.take_calls();
            assert!(matches!(
                &client_calls[..],
                [
                    ControlClientCall::Connect { .. },
                    ControlClientCall::Disconnect {
                        device_id,
                        direction: StreamDirection::PhoneToPc,
                    }
                ] if device_id.0 == "phone-1"
            ));
            assert!(
                !session
                    .take_calls()
                    .iter()
                    .any(|c| matches!(c, SessionCall::StartMicrophoneSession))
            );
            assert!(!service.is_microphone_active.load(Ordering::Relaxed));
        }

        #[tokio::test]
        async fn capture_failure_rolls_back_fgs_and_disconnects_pc() {
            let (session, client, platform, service) =
                make_mic_service(None, None, Some("Oboe unavailable"), true);

            let error = service
                .start_microphone_to_pc(mic_params())
                .await
                .expect_err("capture failure must abort microphone start");
            assert!(error.contains("Oboe"));

            let platform_calls = platform.take_calls();
            assert_eq!(
                platform_calls
                    .iter()
                    .filter(|c| matches!(c, PlatformCall::SyncMicrophoneService { .. }))
                    .collect::<Vec<_>>(),
                vec![
                    &PlatformCall::SyncMicrophoneService { active: true },
                    &PlatformCall::SyncMicrophoneService { active: false },
                ]
            );
            assert!(
                client
                    .take_calls()
                    .iter()
                    .any(|c| matches!(c, ControlClientCall::Disconnect { .. }))
            );
            assert!(session.microphone_session_params().is_none());
            assert!(!service.is_microphone_active.load(Ordering::Relaxed));
        }

        #[tokio::test]
        async fn mute_and_stop_release_microphone_and_followup_paths_work() {
            let (session, client, platform, service) = make_mic_service(None, None, None, true);

            service.start_microphone_to_pc(mic_params()).await.unwrap();
            service.set_microphone_muted(true).await.unwrap();
            assert!(service.microphone_status().await.muted);

            let status_before_stop = service.microphone_status().await;
            assert_eq!(status_before_stop.device_id.as_deref(), Some("phone-1"));
            assert_eq!(status_before_stop.ip.as_deref(), Some("192.168.1.5"));

            service.stop_microphone_to_pc().await.unwrap();

            assert!(!service.is_microphone_active.load(Ordering::Relaxed));
            assert!(!service.microphone_status().await.active);
            assert!(platform
                .take_calls()
                .contains(&PlatformCall::SyncMicrophoneService { active: false }));
            assert!(client.take_calls().iter().any(|c| matches!(
                c,
                ControlClientCall::Disconnect {
                    device_id,
                    direction: StreamDirection::PhoneToPc,
                } if device_id.0 == "phone-1"
            )));

            // Stopping again and switching to playback / disconnect must be safe.
            service.stop_microphone_to_pc().await.unwrap();
            service
                .disconnect_from_streamer("192.168.1.5".parse().unwrap(), DeviceId("phone-1".into()))
                .await
                .unwrap();
            assert!(!session.take_calls().is_empty() || !client.take_calls().is_empty());
        }

        #[tokio::test]
        async fn starting_playback_keeps_an_active_microphone_session() {
            let (session, client, platform, service) = make_mic_service(None, None, None, true);

            service.start_microphone_to_pc(mic_params()).await.unwrap();
            client.take_calls();
            service
                .connect_to_streamer(ConnectParams {
                    ip: "192.168.1.5".to_string(),
                    device_id: DeviceId("phone-1".into()),
                    device_name: "My Phone".into(),
                    mode: ConnectionMode::Wifi,
                    exclusive_mode: false,
                    jitter_config: JitterConfig::default(),
                    bitrate: None,
                    phone_network_link: None,
                })
                .await
                .unwrap();

            assert!(service.is_microphone_active.load(Ordering::Relaxed));
            assert!(service.is_streaming.load(Ordering::Relaxed));
            assert!(session.microphone_session_params().is_some());
            assert!(!platform
                .take_calls()
                .contains(&PlatformCall::SyncMicrophoneService { active: false }));
            assert!(!client.take_calls().iter().any(|c| matches!(
                c,
                ControlClientCall::Disconnect {
                    direction: StreamDirection::PhoneToPc,
                    ..
                }
            )));
        }

        fn playing_session_info(generation: u64) -> SessionInfo {
            SessionInfo {
                exclusive_mode: false,
                exclusive_granted: false,
                mode: ConnectionMode::Wifi,
                bitrate: Some(128000),
                jitter_config: JitterConfig::default(),
                target_ip: Some("192.168.1.5".parse().unwrap()),
                device_id: "phone-1".into(),
                network_link: gemacast_core::domain::types::NetworkLink::Unknown,
                session_token: Some("play-token".into()),
                session_generation: Some(gemacast_core::control::SessionGeneration(generation)),
            }
        }

        async fn connect_playback(service: &AudioService) {
            service
                .connect_to_streamer(ConnectParams {
                    ip: "192.168.1.5".to_string(),
                    device_id: DeviceId("phone-1".into()),
                    device_name: "My Phone".into(),
                    mode: ConnectionMode::Wifi,
                    exclusive_mode: false,
                    jitter_config: JitterConfig::default(),
                    bitrate: None,
                    phone_network_link: None,
                })
                .await
                .unwrap();
        }

        fn make_playing_mic_service(
            client: Arc<MockStreamerControlClient>,
        ) -> (
            Arc<MockSessionManager>,
            Arc<MockPlatformService>,
            AudioService,
        ) {
            let session = Arc::new(
                MockSessionManager::new().with_session_info(playing_session_info(7)),
            );
            let platform = Arc::new(MockPlatformService::new());
            let service = make_service(session.clone(), client, platform.clone());
            (session, platform, service)
        }

        #[tokio::test]
        async fn microphone_pauses_pc_playback_and_stopping_resumes_it() {
            let client = Arc::new(
                MockStreamerControlClient::new().with_session_credentials("mic-token", 42),
            );
            let (session, _platform, service) = make_playing_mic_service(client.clone());
            connect_playback(&service).await;
            client.take_calls();

            service.start_microphone_to_pc(mic_params()).await.unwrap();

            let calls = client.take_calls();
            assert!(matches!(
                calls.as_slice(),
                [
                    ControlClientCall::SetPlaybackPaused {
                        device_id: paused_device,
                        paused: true,
                    },
                    ControlClientCall::Connect {
                        direction: StreamDirection::PhoneToPc,
                        ..
                    }
                ] if paused_device.0 == "phone-1"
            ));
            assert!(session.session_info().await.is_some());
            assert!(service.is_streaming.load(Ordering::Relaxed));

            service.stop_microphone_to_pc().await.unwrap();

            let calls = client.take_calls();
            assert!(matches!(
                calls.as_slice(),
                [
                    ControlClientCall::Disconnect {
                        direction: StreamDirection::PhoneToPc,
                        ..
                    },
                    ControlClientCall::SetPlaybackPaused {
                        device_id: resumed_device,
                        paused: false,
                    }
                ] if resumed_device.0 == "phone-1"
            ));
            assert!(session.session_info().await.is_some());
        }

        #[tokio::test]
        async fn microphone_does_not_change_an_already_paused_playback_session() {
            let client = Arc::new(
                MockStreamerControlClient::new().with_session_credentials("mic-token", 42),
            );
            let (_session, _platform, service) = make_playing_mic_service(client.clone());
            connect_playback(&service).await;
            service.stop_audio_playback(None, None).await.unwrap();
            client.take_calls();

            service.start_microphone_to_pc(mic_params()).await.unwrap();
            service.stop_microphone_to_pc().await.unwrap();

            let calls = client.take_calls();
            assert!(
                !calls
                    .iter()
                    .any(|call| matches!(call, ControlClientCall::SetPlaybackPaused { .. })),
                "an originally paused session must not be touched, got {calls:?}"
            );
        }

        #[tokio::test]
        async fn microphone_start_failure_restores_the_automatic_pause() {
            let client = Arc::new(
                MockStreamerControlClient::new().with_session_credentials("mic-token", 42),
            );
            let (session, _platform, service) = make_playing_mic_service(client.clone());
            connect_playback(&service).await;
            session.set_microphone_start_error(Some("Oboe unavailable"));
            client.take_calls();

            let error = service
                .start_microphone_to_pc(mic_params())
                .await
                .expect_err("capture failure must fail microphone start");
            assert!(error.contains("Oboe"));

            let calls = client.take_calls();
            assert!(matches!(
                calls.as_slice(),
                [
                    ControlClientCall::SetPlaybackPaused { paused: true, .. },
                    ControlClientCall::Connect {
                        direction: StreamDirection::PhoneToPc,
                        ..
                    },
                    ControlClientCall::Disconnect {
                        direction: StreamDirection::PhoneToPc,
                        ..
                    },
                    ControlClientCall::SetPlaybackPaused { paused: false, .. }
                ]
            ));
            assert!(session.session_info().await.is_some());
            assert_eq!(service.playback_state(), PlaybackState::Playing);
            assert!(!service.is_microphone_active.load(Ordering::Relaxed));
        }

        #[tokio::test]
        async fn manual_playback_disconnect_prevents_automatic_resume() {
            let client = Arc::new(
                MockStreamerControlClient::new().with_session_credentials("mic-token", 42),
            );
            let (session, _platform, service) = make_playing_mic_service(client.clone());
            connect_playback(&service).await;
            service.start_microphone_to_pc(mic_params()).await.unwrap();
            client.take_calls();

            service
                .disconnect_from_streamer(
                    "192.168.1.5".parse().unwrap(),
                    DeviceId("phone-1".into()),
                )
                .await
                .unwrap();
            assert!(
                session.microphone_session_params().is_some(),
                "disconnecting playback must leave the microphone direction running"
            );
            client.take_calls();

            service.stop_microphone_to_pc().await.unwrap();
            let calls = client.take_calls();
            assert!(
                !calls.iter().any(|call| matches!(
                    call,
                    ControlClientCall::SetPlaybackPaused { paused: false, .. }
                )),
                "a manually disconnected playback session must not be resumed, got {calls:?}"
            );
        }

        #[tokio::test]
        async fn manual_pause_during_microphone_updates_the_restore_intent() {
            let client = Arc::new(
                MockStreamerControlClient::new().with_session_credentials("mic-token", 42),
            );
            let (_session, _platform, service) = make_playing_mic_service(client.clone());
            connect_playback(&service).await;
            service.start_microphone_to_pc(mic_params()).await.unwrap();
            client.take_calls();

            service.stop_audio_playback(None, None).await.unwrap();
            let calls = client.take_calls();
            assert!(matches!(
                calls.as_slice(),
                [ControlClientCall::SetPlaybackPaused { paused: true, .. }]
            ));
            assert_eq!(service.playback_state(), PlaybackState::Paused);

            service.stop_microphone_to_pc().await.unwrap();
            let calls = client.take_calls();
            assert!(
                !calls.iter().any(|call| matches!(
                    call,
                    ControlClientCall::SetPlaybackPaused { paused: false, .. }
                )),
                "microphone stop must not override the user's manual pause, got {calls:?}"
            );
        }

        #[tokio::test]
        async fn resume_failure_after_microphone_stop_is_visible() {
            let client = Arc::new(
                MockStreamerControlClient::new().with_session_credentials("mic-token", 42),
            );
            let (_session, _platform, service) = make_playing_mic_service(client.clone());
            connect_playback(&service).await;
            service.start_microphone_to_pc(mic_params()).await.unwrap();
            client.set_playback_pause_error(Some("PC rejected resume"));

            let error = service
                .stop_microphone_to_pc()
                .await
                .expect_err("resume control failure must not be swallowed");
            assert!(error.contains("PC rejected resume"));
            assert!(!service.is_microphone_active.load(Ordering::Relaxed));
        }

        #[tokio::test]
        async fn disconnect_failure_still_stops_local_microphone_and_reports_error() {
            let client = Arc::new(
                MockStreamerControlClient::new().with_session_credentials("mic-token", 42),
            );
            let (_session, _platform, service) = make_playing_mic_service(client.clone());
            connect_playback(&service).await;
            service.start_microphone_to_pc(mic_params()).await.unwrap();
            client.take_calls();
            client.set_disconnect_error(Some("PC unreachable"));

            let error = service
                .stop_microphone_to_pc()
                .await
                .expect_err("disconnect failure must be surfaced");
            assert!(error.contains("PC unreachable"));
            assert!(!service.is_microphone_active.load(Ordering::Relaxed));
            assert!(!service.microphone_status().await.active);

            let calls = client.take_calls();
            assert!(
                calls.iter().any(|call| matches!(
                    call,
                    ControlClientCall::SetPlaybackPaused { paused: false, .. }
                )),
                "playback must still resume after local microphone teardown, got {calls:?}"
            );
        }

        #[tokio::test]
        async fn restarting_microphone_does_not_resume_playback_between_sessions() {
            let client = Arc::new(
                MockStreamerControlClient::new().with_session_credentials("mic-token", 42),
            );
            let (_session, _platform, service) = make_playing_mic_service(client.clone());
            connect_playback(&service).await;
            service.start_microphone_to_pc(mic_params()).await.unwrap();
            client.take_calls();

            service.start_microphone_to_pc(mic_params()).await.unwrap();

            let calls = client.take_calls();
            assert!(
                !calls.iter().any(|call| matches!(
                    call,
                    ControlClientCall::SetPlaybackPaused { paused: false, .. }
                )),
                "restarting mic must not flash playback back on, got {calls:?}"
            );
            assert!(service.is_microphone_active.load(Ordering::Relaxed));
        }

        #[tokio::test]
        async fn foreground_recovery_refreshes_playback_and_rebuilds_microphone() {
            let client = Arc::new(
                MockStreamerControlClient::new().with_session_credentials("mic-token", 42),
            );
            let (session, _platform, service) = make_playing_mic_service(client.clone());
            connect_playback(&service).await;
            service.start_microphone_to_pc(mic_params()).await.unwrap();
            session.take_calls();
            client.take_calls();

            service.recover_after_foreground().await.unwrap();

            let session_calls = session.take_calls();
            assert!(session_calls
                .iter()
                .any(|call| matches!(call, SessionCall::RefreshPlayback)));
            assert!(session_calls
                .iter()
                .any(|call| matches!(call, SessionCall::StartMicrophoneSession)));

            let client_calls = client.take_calls();
            assert!(
                !client_calls.iter().any(|call| matches!(
                    call,
                    ControlClientCall::SetPlaybackPaused { .. }
                )),
                "recovery must keep the existing PC pause state instead of re-sending it, got {client_calls:?}"
            );
            assert!(client_calls.iter().any(|call| matches!(
                call,
                ControlClientCall::Connect {
                    direction: StreamDirection::PhoneToPc,
                    ..
                }
            )));
            assert!(service.is_microphone_active.load(Ordering::Relaxed));
            assert!(service.microphone_status().await.active);
        }

        #[tokio::test]
        async fn foreground_recovery_does_not_repause_explicit_coexist_playback() {
            let client = Arc::new(
                MockStreamerControlClient::new().with_session_credentials("mic-token", 42),
            );
            let (session, _platform, service) = make_playing_mic_service(client.clone());
            connect_playback(&service).await;
            service
                .start_microphone_to_pc_with_auto_pause(mic_params(), false)
                .await
                .unwrap();
            session.take_calls();
            client.take_calls();

            service.recover_after_foreground().await.unwrap();

            let client_calls = client.take_calls();
            assert!(
                !client_calls.iter().any(|call| matches!(
                    call,
                    ControlClientCall::SetPlaybackPaused { .. }
                )),
                "recovery must not pause an explicitly coexisting playback, got {client_calls:?}"
            );
            assert!(service.auto_paused_playback.lock().unwrap().is_none());
            assert!(service.is_microphone_active.load(Ordering::Relaxed));
            assert!(service.microphone_status().await.active);
        }

        #[tokio::test]
        async fn microphone_start_can_skip_auto_pausing_playback() {
            let client = Arc::new(
                MockStreamerControlClient::new().with_session_credentials("mic-token", 42),
            );
            let (_session, _platform, service) = make_playing_mic_service(client.clone());
            connect_playback(&service).await;
            client.take_calls();

            service
                .start_microphone_to_pc_with_auto_pause(mic_params(), false)
                .await
                .unwrap();

            let calls = client.take_calls();
            assert!(
                !calls.iter().any(|call| matches!(
                    call,
                    ControlClientCall::SetPlaybackPaused { .. }
                )),
                "explicit coexist start must not pause PC playback, got {calls:?}"
            );
            assert!(service.auto_paused_playback.lock().unwrap().is_none());
            assert!(service.is_microphone_active.load(Ordering::Relaxed));
        }

        #[tokio::test]
        async fn foreground_recovery_rebuilds_playback_session_when_refresh_fails() {
            let session = Arc::new(
                MockSessionManager::new()
                    .with_session_info(playing_session_info(7))
                    .with_refresh_error("playback control unavailable"),
            );
            let client = Arc::new(MockStreamerControlClient::new());
            let platform = Arc::new(MockPlatformService::new());
            let service = make_service(session.clone(), client, platform);
            connect_playback(&service).await;
            session.take_calls();

            service.recover_after_foreground().await.unwrap();

            let calls = session.take_calls();
            assert!(calls
                .iter()
                .any(|call| matches!(call, SessionCall::RefreshPlayback)));
            assert!(calls
                .iter()
                .any(|call| matches!(call, SessionCall::StartSession { .. })));
            assert_eq!(service.playback_state(), PlaybackState::Playing);
        }
    }
}
