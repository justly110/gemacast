use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gemacast_core::control::SessionAuthorizer;
use gemacast_core::control::http::ControlCommand;
use gemacast_core::control::messages::ControlMessage;
use gemacast_core::control::types::{PresenceResponse, StreamDirection};
use gemacast_core::domain::types::{DeviceId, DiscoveredDevice};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::device_auth::{DeviceAuthManager, VerifiedDeviceIdentity};
use crate::traits::{
    AudioController, ConnectionApprovalRequest, DeviceNotifier, DeviceRegistry,
    MicrophoneController, MicrophoneSessionParams, RegistrationOutcome, TrayNotifier,
};
use crate::trusted_devices::TrustedDeviceStore;

pub struct ControlDispatcher {
    pub registry: Arc<dyn DeviceRegistry>,
    pub tray: Arc<dyn TrayNotifier>,
    pub audio: Arc<dyn AudioController>,
    pub microphone: Arc<dyn MicrophoneController>,
    pub notifier: Arc<dyn DeviceNotifier>,
    pub streamer_id: DeviceId,
    pub streamer_name: String,
    pub pc_certificate_fingerprint: String,
    pub is_broadcasting: Arc<AtomicBool>,
    pub authorizer: SessionAuthorizer,
    pub device_auth: DeviceAuthManager,
    pub trusted_devices: TrustedDeviceStore,
}

impl ControlDispatcher {
    pub async fn handle_http_command(&self, cmd: ControlCommand) {
        match cmd {
            ControlCommand::Connect {
                device_id,
                device_name,
                direction,
                mode,
                source,
                remote_addr,
                bitrate,
                response_tx,
                authorized,
                pending_request_id,
                device_auth,
            } => {
                tracing::info!(
                    "ControlCommand::Connect from {:?} at {}",
                    device_id.clone(),
                    remote_addr
                );
                let mut audio_addr = remote_addr;
                audio_addr.set_port(gemacast_core::network::Ports::AUDIO_UDP);

                let (approved_request_id, identity_to_trust) = if authorized {
                    (None, None)
                } else if let Some(request_id) = pending_request_id {
                    let auth = match device_auth.as_ref() {
                        Some(auth) => auth,
                        None => {
                            let _ = response_tx
                                .send(Err("LAN device authentication proof is missing".into()));
                            return;
                        }
                    };
                    let identity = match self.device_auth.pending_pairing(
                        &request_id,
                        &device_id,
                        &auth.public_key,
                    ) {
                        Some(identity) => identity,
                        None => {
                            let _ = response_tx.send(Err(format!(
                                "connection request {request_id} does not match this device key"
                            )));
                            return;
                        }
                    };
                    match self.authorizer.pending_status(&request_id, &device_id) {
                        Some(gemacast_core::control::PendingApprovalStatus::Pending) => {
                            let _ = response_tx.send(Ok(PresenceResponse {
                                device_id: self.streamer_id.clone(),
                                streamer_name: self.streamer_name.clone(),
                                is_offline: false,
                                pc_network_link: None,
                                device_registered: Some(false),
                                session_token: None,
                                session_generation: None,
                                pending_request_id: Some(request_id),
                                device_auth_challenge: None,
                                pc_certificate_fingerprint: Some(
                                    self.pc_certificate_fingerprint.clone(),
                                ),
                                pc_output_volume: read_pc_output_volume(),
                            }));
                            return;
                        }
                        Some(gemacast_core::control::PendingApprovalStatus::Approved) => {
                            (Some(request_id), Some(identity))
                        }
                        Some(gemacast_core::control::PendingApprovalStatus::Rejected) => {
                            self.authorizer.remove_pending(&request_id);
                            self.device_auth.remove_pending_pairing(&request_id);
                            let _ = response_tx.send(Err(format!(
                                "connection request {request_id} was rejected on the PC"
                            )));
                            return;
                        }
                        None => {
                            let _ = response_tx.send(Err(format!(
                                "connection request {request_id} is invalid or expired"
                            )));
                            return;
                        }
                    }
                } else {
                    let Some(auth) = device_auth else {
                        let _ = response_tx
                            .send(Err("LAN device authentication identity is missing".into()));
                        return;
                    };
                    if auth.challenge_id.is_none() && auth.signature.is_none() {
                        let requires_approval = !self
                            .trusted_devices
                            .is_trusted(&device_id, &auth.public_key);
                        let challenge = match self.device_auth.begin(
                            device_id.clone(),
                            self.streamer_id.clone(),
                            self.pc_certificate_fingerprint.clone(),
                            requires_approval,
                            auth.public_key,
                            auth.phone_nonce,
                        ) {
                            Ok(challenge) => challenge,
                            Err(error) => {
                                let _ = response_tx.send(Err(error));
                                return;
                            }
                        };
                        let _ = response_tx.send(Ok(PresenceResponse {
                            device_id: self.streamer_id.clone(),
                            streamer_name: self.streamer_name.clone(),
                            is_offline: false,
                            pc_network_link: None,
                            device_registered: Some(false),
                            session_token: None,
                            session_generation: None,
                            pending_request_id: None,
                            device_auth_challenge: Some(challenge),
                            pc_certificate_fingerprint: Some(
                                self.pc_certificate_fingerprint.clone(),
                            ),
                            pc_output_volume: read_pc_output_volume(),
                        }));
                        return;
                    }
                    let identity = match self.device_auth.verify(
                        &device_id,
                        &self.streamer_id,
                        &self.pc_certificate_fingerprint,
                        &auth,
                    ) {
                        Ok(identity) => identity,
                        Err(error) => {
                            let _ = response_tx.send(Err(error));
                            return;
                        }
                    };
                    let already_trusted = self
                        .trusted_devices
                        .is_trusted(&device_id, &identity.public_key);
                    if already_trusted && auth.phone_confirmation.is_none() {
                        (None, None)
                    } else {
                        match auth.phone_confirmation {
                            Some(true) => {}
                            Some(false) => {
                                let _ = response_tx
                                    .send(Err("pairing was cancelled on the phone".into()));
                                return;
                            }
                            None => {
                                let _ = response_tx
                                    .send(Err("phone confirmation is required for pairing".into()));
                                return;
                            }
                        }
                        let replaces_existing_identity = self
                            .trusted_devices
                            .public_key(&device_id)
                            .is_some_and(|trusted_key| trusted_key != identity.public_key);
                        if replaces_existing_identity {
                            tracing::warn!(
                                ?device_id,
                                "Device presented a new public key; waiting for explicit re-pair approval"
                            );
                        }
                        let request_id = match self.authorizer.create_pending(device_id.clone()) {
                            Ok(request_id) => request_id,
                            Err(error) => {
                                let _ = response_tx.send(Err(error));
                                return;
                            }
                        };
                        if let Err(error) = self.device_auth.hold_pending_pairing(
                            request_id.clone(),
                            device_id.clone(),
                            identity.clone(),
                        ) {
                            self.authorizer.remove_pending(&request_id);
                            let _ = response_tx.send(Err(error));
                            return;
                        }
                        let tray = self.tray.clone();
                        let authorizer = self.authorizer.clone();
                        let approval_device_id = device_id.clone();
                        let approval_device_name = device_name.clone();
                        let approval_request_id = request_id.clone();
                        let key_fingerprint = identity.fingerprint.clone();
                        let pairing_code = identity.pairing_code.clone();
                        tokio::spawn(async move {
                            let approved = tray
                                .request_connection_approval(ConnectionApprovalRequest {
                                    request_id: approval_request_id.clone(),
                                    device_id: approval_device_id,
                                    name: approval_device_name,
                                    addr: remote_addr,
                                    key_fingerprint,
                                    pairing_code,
                                    replaces_existing_identity,
                                })
                                .await;
                            authorizer.resolve_pending(&approval_request_id, approved);
                        });
                        let _ = response_tx.send(Ok(PresenceResponse {
                            device_id: self.streamer_id.clone(),
                            streamer_name: self.streamer_name.clone(),
                            is_offline: false,
                            pc_network_link: None,
                            device_registered: Some(false),
                            session_token: None,
                            session_generation: None,
                            pending_request_id: Some(request_id),
                            device_auth_challenge: None,
                            pc_certificate_fingerprint: Some(
                                self.pc_certificate_fingerprint.clone(),
                            ),
                            pc_output_volume: read_pc_output_volume(),
                        }));
                        return;
                    }
                };

                if !self.is_broadcasting.load(Ordering::Relaxed) {
                    let _ = response_tx.send(Err("streamer is offline".into()));
                    return;
                }

                // Each direction is an independent session. Reconnecting the same
                // direction replaces only its own stream; the other direction stays
                // connected and keeps its token.
                match direction {
                    StreamDirection::PcToPhone => {
                        if self
                            .authorizer
                            .has_session(&device_id, StreamDirection::PcToPhone)
                            && let Err(error) = self.audio.unsubscribe(&device_id).await
                        {
                            let _ = response_tx.send(Err(error));
                            return;
                        }
                        self.authorizer
                            .revoke(&device_id, StreamDirection::PcToPhone, None);
                    }
                    StreamDirection::PhoneToPc => {
                        if self.microphone.is_active(&device_id)
                            && let Err(error) = self.microphone.stop(&device_id).await
                        {
                            let _ = response_tx.send(Err(error));
                            return;
                        }
                        self.authorizer
                            .revoke(&device_id, StreamDirection::PhoneToPc, None);
                    }
                }

                let pending_session = match self.authorizer.prepare(device_id.clone(), direction) {
                    Ok(session) => session,
                    Err(error) => {
                        let _ = response_tx.send(Err(error));
                        return;
                    }
                };
                let generation = pending_session.generation().0;
                let is_reverse = direction == StreamDirection::PhoneToPc;
                let result = if is_reverse {
                    let mic_params = MicrophoneSessionParams {
                        device_id: device_id.clone(),
                        mode,
                        remote_addr,
                        session_token: pending_session.token().to_string(),
                        session_generation: pending_session.generation(),
                    };
                    match self.microphone.start(mic_params).await {
                        Ok(()) => {
                            register_device_presence(
                                self.registry.as_ref(),
                                self.tray.as_ref(),
                                device_id.clone(),
                                device_name.clone(),
                                audio_addr,
                                None,
                            );
                            Ok(())
                        }
                        Err(error) => {
                            let _ = stop_direction_session(
                                self.registry.as_ref(),
                                self.tray.as_ref(),
                                self.audio.as_ref(),
                                self.microphone.as_ref(),
                                self.notifier.as_ref(),
                                &self.authorizer,
                                device_id.clone(),
                                direction,
                            )
                            .await;
                            self.tray.notify_fatal_error(error.clone());
                            Err(error)
                        }
                    }
                } else {
                    register_device(
                        self.registry.as_ref(),
                        self.tray.as_ref(),
                        self.audio.as_ref(),
                        device_id.clone(),
                        generation,
                        device_name.clone(),
                        audio_addr,
                        remote_addr,
                        None,
                        source,
                        bitrate,
                    )
                    .await
                };

                let result = match result {
                    Err(error) => Err(error),
                    Ok(()) => {
                        if let Some(VerifiedDeviceIdentity { public_key, .. }) = identity_to_trust
                            && let Err(error) = self.trusted_devices.trust(
                                device_id.clone(),
                                device_name,
                                public_key,
                            )
                        {
                            let _ = stop_direction_session(
                                self.registry.as_ref(),
                                self.tray.as_ref(),
                                self.audio.as_ref(),
                                self.microphone.as_ref(),
                                self.notifier.as_ref(),
                                &self.authorizer,
                                device_id.clone(),
                                direction,
                            )
                            .await;
                            self.authorizer.revoke(&device_id, direction, None);
                            Err(format!("failed to remember the approved device: {error}"))
                        } else {
                            match self.authorizer.commit(pending_session) {
                                Ok((session_token, session_generation)) => Ok(PresenceResponse {
                                    device_id: self.streamer_id.clone(),
                                    streamer_name: self.streamer_name.clone(),
                                    is_offline: false,
                                    pc_network_link: None,
                                    device_registered: Some(true),
                                    session_token: Some(session_token),
                                    session_generation: Some(session_generation),
                                    pending_request_id: approved_request_id.clone(),
                                    device_auth_challenge: None,
                                    pc_certificate_fingerprint: Some(
                                        self.pc_certificate_fingerprint.clone(),
                                    ),
                                    pc_output_volume: if is_reverse {
                                        None
                                    } else {
                                        read_pc_output_volume()
                                    },
                                }),
                                Err(error) => {
                                    let _ = stop_direction_session(
                                        self.registry.as_ref(),
                                        self.tray.as_ref(),
                                        self.audio.as_ref(),
                                        self.microphone.as_ref(),
                                        self.notifier.as_ref(),
                                        &self.authorizer,
                                        device_id.clone(),
                                        direction,
                                    )
                                    .await;
                                    self.authorizer.revoke(&device_id, direction, None);
                                    Err(error)
                                }
                            }
                        }
                    }
                };
                if let Some(request_id) = approved_request_id {
                    self.authorizer.remove_pending(&request_id);
                    self.device_auth.remove_pending_pairing(&request_id);
                }
                let _ = response_tx.send(result);
            }
            ControlCommand::Disconnect {
                device_id,
                direction,
                remote_addr: _,
                generation,
                response_tx,
            } => {
                tracing::info!(
                    "ControlCommand::Disconnect from {:?} direction={:?}",
                    device_id,
                    direction
                );
                if generation.is_some_and(|generation| {
                    !self
                        .authorizer
                        .is_current(&device_id, direction, generation)
                }) {
                    let _ = response_tx.send(Ok(()));
                    return;
                }
                let result = stop_direction_session(
                    self.registry.as_ref(),
                    self.tray.as_ref(),
                    self.audio.as_ref(),
                    self.microphone.as_ref(),
                    self.notifier.as_ref(),
                    &self.authorizer,
                    device_id.clone(),
                    direction,
                )
                .await;
                if result.is_ok() {
                    self.authorizer.revoke(&device_id, direction, generation);
                }
                let _ = response_tx.send(result);
            }
            ControlCommand::SetPlaybackPaused {
                device_id,
                paused,
                generation,
                response_tx,
            } => {
                tracing::info!(
                    "ControlCommand::SetPlaybackPaused device={:?} paused={}",
                    device_id,
                    paused
                );
                if !self.authorizer.is_current(
                    &device_id,
                    StreamDirection::PcToPhone,
                    generation,
                ) {
                    let _ = response_tx
                        .send(Err("no active PC-to-phone playback session".into()));
                    return;
                }
                let result = self.audio.set_playback_paused(device_id, paused).await;
                let _ = response_tx.send(result);
            }
            ControlCommand::GetSources { response_tx } => {
                let (sources, caps) = get_platform_sources();

                let _ = response_tx.send(gemacast_core::control::types::SourcesResponse {
                    sources,
                    capabilities: caps,
                });
            }
            ControlCommand::ChangeSource {
                device_id,
                source,
                response_tx,
            } => {
                tracing::info!(
                    "ControlCommand::ChangeSource for {:?} to {:?}",
                    device_id,
                    source
                );
                let _ = response_tx.send(self.audio.change_source(device_id, source).await);
            }
            ControlCommand::ChangeBitrate {
                device_id,
                bitrate,
                response_tx,
            } => {
                tracing::info!(
                    "ControlCommand::ChangeBitrate for {:?} to {:?}",
                    device_id,
                    bitrate
                );
                let _ = response_tx.send(self.audio.change_bitrate(device_id, bitrate).await);
            }
            ControlCommand::Probe {
                device_id,
                response_tx,
            } => {
                let device_registered = device_id.map(|id| self.registry.update_last_seen(&id));

                let _ = response_tx.send(PresenceResponse {
                    device_id: self.streamer_id.clone(),
                    streamer_name: self.streamer_name.clone(),
                    is_offline: !self.is_broadcasting.load(Ordering::Relaxed),
                    pc_network_link: None,
                    device_registered,
                    session_token: None,
                    session_generation: None,
                    pending_request_id: None,
                    device_auth_challenge: None,
                    pc_certificate_fingerprint: Some(self.pc_certificate_fingerprint.clone()),
                    pc_output_volume: read_pc_output_volume(),
                });
            }
        }
    }
}

pub fn spawn_control_dispatcher(
    set: &mut JoinSet<()>,
    mut inbound_control_rx: mpsc::Receiver<(ControlMessage, SocketAddr)>,
    mut http_command_rx: mpsc::Receiver<ControlCommand>,
    dispatcher: Arc<ControlDispatcher>,
    registry_for_probes: Arc<dyn DeviceRegistry>,
) {
    set.spawn(async move {
        while let Some((message, _remote_addr)) = inbound_control_rx.recv().await {
            if let ControlMessage::Probe {
                device_id: Some(id),
            } = message
            {
                let _ = registry_for_probes.update_last_seen(&id);
            }
        }
    });

    set.spawn(async move {
        while let Some(cmd) = http_command_rx.recv().await {
            dispatcher.handle_http_command(cmd).await;
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub async fn register_device(
    registry: &dyn DeviceRegistry,
    tray: &dyn TrayNotifier,
    audio: &dyn AudioController,
    device_id: DeviceId,
    generation: u64,
    device_name: String,
    audio_addr: SocketAddr,
    remote_addr: SocketAddr,
    transport: Option<gemacast_core::domain::types::TransportType>,
    source: Option<gemacast_core::domain::types::AudioSource>,
    bitrate: Option<i32>,
) -> Result<(), String> {
    tracing::debug!(
        "Registering device: {} ({:?}) at {}",
        device_name,
        device_id,
        audio_addr
    );

    let effective_addr = if remote_addr.ip().is_loopback() {
        None
    } else {
        Some(audio_addr)
    };

    if let Err(error) = audio
        .subscribe(
            device_id.clone(),
            generation,
            effective_addr,
            source,
            bitrate,
        )
        .await
    {
        tracing::warn!("Audio subscription failed: {error}");
        return Err(error);
    }

    register_device_presence(
        registry,
        tray,
        device_id,
        device_name,
        audio_addr,
        transport,
    );
    Ok(())
}

fn register_device_presence(
    registry: &dyn DeviceRegistry,
    tray: &dyn TrayNotifier,
    device_id: DeviceId,
    device_name: String,
    audio_addr: SocketAddr,
    transport: Option<gemacast_core::domain::types::TransportType>,
) {
    let device = DiscoveredDevice::from_presence(
        device_id.clone(),
        device_name.clone(),
        false,
        audio_addr,
        transport,
    );
    match registry.register(device) {
        RegistrationOutcome::AddressChanged { old_addr } => {
            tray.notify_device_lost(device_id.clone(), old_addr);
            tray.notify_device_discovered(device_id, device_name, audio_addr, transport);
        }
        RegistrationOutcome::NewDevice => {
            tray.notify_device_discovered(device_id, device_name, audio_addr, transport);
        }
        RegistrationOutcome::AlreadyRegistered => {}
    }
}

/// Stop one direction's session and drop the shared device presence only when
/// the other direction is no longer running.
#[allow(clippy::too_many_arguments)]
pub async fn stop_direction_session(
    registry: &dyn DeviceRegistry,
    tray: &dyn TrayNotifier,
    audio: &dyn AudioController,
    microphone: &dyn MicrophoneController,
    notifier: &dyn DeviceNotifier,
    authorizer: &SessionAuthorizer,
    device_id: DeviceId,
    direction: StreamDirection,
) -> Result<(), String> {
    tracing::debug!(
        "Stopping {:?} session for device {:?}",
        direction,
        device_id
    );

    let stop_result = match direction {
        StreamDirection::PcToPhone => audio.unsubscribe(&device_id).await,
        StreamDirection::PhoneToPc => microphone.stop(&device_id).await,
    };
    let other = match direction {
        StreamDirection::PcToPhone => StreamDirection::PhoneToPc,
        StreamDirection::PhoneToPc => StreamDirection::PcToPhone,
    };
    let other_active = authorizer.has_session(&device_id, other)
        || (other == StreamDirection::PhoneToPc && microphone.is_active(&device_id));
    if !other_active
        && let Some(removed) = registry.unregister(&device_id)
    {
        tray.notify_device_lost(device_id.clone(), removed.addr);
        notifier
            .notify_disconnect(&device_id, Some(removed.addr))
            .await;
    }
    stop_result
}

fn read_pc_output_volume() -> Option<f32> {
    #[cfg(not(target_os = "android"))]
    {
        use gemacast_core::ports::output_volume::OutputVolumeReader;
        gemacast_core::adapters::output_volume::PlatformOutputVolumeReader::new().read()
    }
    #[cfg(target_os = "android")]
    {
        None
    }
}

fn platform_supports_process_capture() -> bool {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        gemacast_core::adapters::capture::pipewire_common::is_pipewire_available()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

fn get_platform_sources() -> (
    Vec<gemacast_core::domain::types::AudioSource>,
    gemacast_core::domain::types::StreamerCapabilities,
) {
    let supports_volume_sync = {
        #[cfg(not(target_os = "android"))]
        {
            gemacast_core::adapters::output_volume::PlatformOutputVolumeReader::new().is_supported()
        }
        #[cfg(target_os = "android")]
        {
            false
        }
    };

    (
        vec![gemacast_core::domain::types::AudioSource::Desktop],
        gemacast_core::domain::types::StreamerCapabilities {
            supports_process_capture: platform_supports_process_capture(),
            supports_volume_sync,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::mocks::*;
    use base64::Engine;
    use gemacast_core::control::device_auth::build_device_auth_transcript;
    use gemacast_core::control::types::DeviceAuthRequest;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair};

    fn make_addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[tokio::test]
    async fn register_should_notify_tray_for_new_device() {
        let registry = MockDeviceRegistry::new();
        let tray = MockTrayNotifier::new();
        let audio = MockAudioController::new();

        let _ = register_device(
            &registry,
            &tray,
            &audio,
            DeviceId("phone-1".into()),
            1,
            "My Phone".into(),
            make_addr("192.168.1.5:9000"),
            make_addr("192.168.1.5:23559"),
            None,
            None,
            None,
        )
        .await;

        let tray_calls = tray.take_calls();
        assert_eq!(tray_calls.len(), 1);
        assert!(
            matches!(&tray_calls[0], TrayCall::Discovered { device_id, name, .. } if device_id.0 == "phone-1" && name == "My Phone")
        );

        let audio_calls = audio.take_calls();
        assert_eq!(audio_calls.len(), 1);
        assert!(
            matches!(&audio_calls[0], AudioCall::Subscribe { device_id, .. } if device_id.0 == "phone-1")
        );
    }

    #[tokio::test]
    async fn register_should_handle_ip_change_correctly() {
        let registry = MockDeviceRegistry::with_device("phone-1", "192.168.1.1:9000");
        let tray = MockTrayNotifier::new();
        let audio = MockAudioController::new();

        let _ = register_device(
            &registry,
            &tray,
            &audio,
            DeviceId("phone-1".into()),
            1,
            "My Phone".into(),
            make_addr("192.168.1.2:9000"),
            make_addr("192.168.1.2:23559"),
            None,
            None,
            None,
        )
        .await;

        let tray_calls = tray.take_calls();
        assert_eq!(tray_calls.len(), 2);
        assert!(
            matches!(&tray_calls[0], TrayCall::Lost { device_id, addr } if device_id.0 == "phone-1" && *addr == make_addr("192.168.1.1:9000"))
        );
        assert!(
            matches!(&tray_calls[1], TrayCall::Discovered { device_id, .. } if device_id.0 == "phone-1")
        );

        let audio_calls = audio.take_calls();
        assert_eq!(audio_calls.len(), 1);
        assert!(matches!(
            &audio_calls[0],
            AudioCall::Subscribe { device_id, .. } if device_id.0 == "phone-1"
        ));
    }

    #[tokio::test]
    async fn register_should_use_none_addr_for_loopback() {
        let registry = MockDeviceRegistry::new();
        let tray = MockTrayNotifier::new();
        let audio = MockAudioController::new();

        let _ = register_device(
            &registry,
            &tray,
            &audio,
            DeviceId("adb-dev".into()),
            1,
            "ADB Phone".into(),
            make_addr("127.0.0.1:9000"),
            make_addr("127.0.0.1:23559"),
            None,
            None,
            None,
        )
        .await;

        let audio_calls = audio.take_calls();
        assert_eq!(audio_calls.len(), 1);
        assert!(matches!(
            &audio_calls[0],
            AudioCall::Subscribe {
                target_addr: None,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn register_should_not_re_notify_for_existing_device_at_same_addr() {
        let registry = MockDeviceRegistry::with_device("phone-1", "192.168.1.1:9000");
        let tray = MockTrayNotifier::new();
        let audio = MockAudioController::new();

        let _ = register_device(
            &registry,
            &tray,
            &audio,
            DeviceId("phone-1".into()),
            1,
            "My Phone".into(),
            make_addr("192.168.1.1:9000"),
            make_addr("192.168.1.1:23559"),
            None,
            None,
            None,
        )
        .await;

        assert!(tray.take_calls().is_empty());
        assert_eq!(audio.take_calls().len(), 1);
    }

    #[tokio::test]
    async fn unregister_should_notify_tray_and_unsubscribe() {
        let registry = MockDeviceRegistry::with_device("phone-1", "192.168.1.1:9000");
        let tray = MockTrayNotifier::new();
        let audio = MockAudioController::new();
        let notifier = MockDeviceNotifier::new();
        let authorizer = SessionAuthorizer::default();

        let _ = stop_direction_session(
            &registry,
            &tray,
            &audio,
            &MockMicrophoneController::new(),
            &notifier,
            &authorizer,
            DeviceId("phone-1".into()),
            StreamDirection::PcToPhone,
        )
        .await;

        let tray_calls = tray.take_calls();
        assert_eq!(tray_calls.len(), 1);
        assert!(
            matches!(&tray_calls[0], TrayCall::Lost { device_id, .. } if device_id.0 == "phone-1")
        );

        let audio_calls = audio.take_calls();
        assert_eq!(audio_calls.len(), 1);
        assert!(
            matches!(&audio_calls[0], AudioCall::Unsubscribe { device_id } if device_id.0 == "phone-1")
        );

        assert!(!registry.contains("phone-1"));
    }

    #[tokio::test]
    async fn unregister_should_do_nothing_for_unknown_device() {
        let registry = MockDeviceRegistry::new();
        let tray = MockTrayNotifier::new();
        let audio = MockAudioController::new();
        let notifier = MockDeviceNotifier::new();
        let authorizer = SessionAuthorizer::default();

        let _ = stop_direction_session(
            &registry,
            &tray,
            &audio,
            &MockMicrophoneController::new(),
            &notifier,
            &authorizer,
            DeviceId("ghost".into()),
            StreamDirection::PcToPhone,
        )
        .await;

        assert!(tray.take_calls().is_empty());
        assert_eq!(audio.take_calls().len(), 1);
    }

    #[tokio::test]
    async fn approved_lan_request_should_register_and_issue_a_bound_session() {
        let registry = Arc::new(MockDeviceRegistry::new());
        let tray = Arc::new(MockTrayNotifier::new());
        let audio = Arc::new(MockAudioController::new());
        let authorizer = SessionAuthorizer::default();
        let device_auth = DeviceAuthManager::default();
        let trusted_devices = TrustedDeviceStore::in_memory();
        let dispatcher = ControlDispatcher {
            registry: registry.clone(),
            tray,
            audio: audio.clone(),
            microphone: Arc::new(MockMicrophoneController::new()),
            notifier: Arc::new(MockDeviceNotifier::new()),
            streamer_id: DeviceId("pc-1".into()),
            streamer_name: "Test PC".into(),
            pc_certificate_fingerprint: "pc-certificate".into(),
            is_broadcasting: Arc::new(AtomicBool::new(true)),
            authorizer: authorizer.clone(),
            device_auth: device_auth.clone(),
            trusted_devices: trusted_devices.clone(),
        };
        let device_id = DeviceId("phone-1".into());
        let remote_addr = make_addr("192.168.1.5:23559");
        let request_id = authorizer.create_pending(device_id.clone()).unwrap();
        let public_key = "verified-public-key".to_string();
        device_auth
            .hold_pending_pairing(
                request_id.clone(),
                device_id.clone(),
                VerifiedDeviceIdentity {
                    public_key: public_key.clone(),
                    fingerprint: "fingerprint".into(),
                    pairing_code: "123456".into(),
                },
            )
            .unwrap();
        assert!(authorizer.resolve_pending(&request_id, true));

        let (approved_tx, approved_rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::Connect {
                device_id: device_id.clone(),
                device_name: "My Phone".into(),
                source: None,
                direction: StreamDirection::PcToPhone,
                mode: gemacast_core::domain::types::ConnectionMode::Wifi,
                remote_addr,
                bitrate: Some(128_000),
                response_tx: approved_tx,
                authorized: false,
                pending_request_id: Some(request_id.clone()),
                device_auth: Some(gemacast_core::control::types::DeviceAuthRequest {
                    public_key: public_key.clone(),
                    phone_nonce: "nonce".into(),
                    challenge_id: None,
                    signature: None,
                    phone_confirmation: Some(true),
                }),
            })
            .await;
        let approved = approved_rx.await.unwrap().unwrap();
        let token = approved
            .session_token
            .expect("approval must issue a device session token");
        let generation = approved
            .session_generation
            .expect("approval must issue a session generation");

        assert_eq!(approved.device_registered, Some(true));
        assert_eq!(
            approved.pending_request_id.as_deref(),
            Some(request_id.as_str())
        );
        assert!(registry.contains("phone-1"));
        assert!(
            authorizer
                .authenticate(&device_id, StreamDirection::PcToPhone, &token)
                .is_some()
        );
        assert!(authorizer.is_current(&device_id, StreamDirection::PcToPhone, generation));
        assert!(trusted_devices.is_trusted(&device_id, &public_key));
        assert_eq!(authorizer.pending_status(&request_id, &device_id), None);
        assert!(matches!(
            audio.take_calls().as_slice(),
            [AudioCall::Subscribe { device_id: subscribed, bitrate: Some(128_000), .. }]
                if subscribed == &device_id
        ));
    }

    #[tokio::test]
    async fn trusted_lan_key_should_reconnect_silently_but_phone_repair_requires_approval() {
        let registry = Arc::new(MockDeviceRegistry::new());
        let tray = Arc::new(MockTrayNotifier::new());
        let audio = Arc::new(MockAudioController::new());
        let device_auth = DeviceAuthManager::default();
        let trusted_devices = TrustedDeviceStore::in_memory();
        let dispatcher = ControlDispatcher {
            registry: registry.clone(),
            tray: tray.clone(),
            audio: audio.clone(),
            microphone: Arc::new(MockMicrophoneController::new()),
            notifier: Arc::new(MockDeviceNotifier::new()),
            streamer_id: DeviceId("pc-1".into()),
            streamer_name: "Test PC".into(),
            pc_certificate_fingerprint: "pc-certificate".into(),
            is_broadcasting: Arc::new(AtomicBool::new(true)),
            authorizer: SessionAuthorizer::default(),
            device_auth: device_auth.clone(),
            trusted_devices: trusted_devices.clone(),
        };
        let random = SystemRandom::new();
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING, &random)
                .unwrap();
        let key_pair = EcdsaKeyPair::from_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            pkcs8.as_ref(),
            &random,
        )
        .unwrap();
        let public_key = base64::engine::general_purpose::STANDARD.encode(key_pair.public_key());
        let phone_nonce = base64::engine::general_purpose::STANDARD.encode([7_u8; 32]);
        let device_id = DeviceId("phone-1".into());
        trusted_devices
            .trust(device_id.clone(), "My Phone".into(), public_key.clone())
            .unwrap();

        let (challenge_tx, challenge_rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::Connect {
                device_id: device_id.clone(),
                device_name: "My Phone".into(),
                source: None,
                direction: StreamDirection::PcToPhone,
                mode: gemacast_core::domain::types::ConnectionMode::Wifi,
                remote_addr: make_addr("192.168.1.5:23559"),
                bitrate: Some(128_000),
                response_tx: challenge_tx,
                authorized: false,
                pending_request_id: None,
                device_auth: Some(DeviceAuthRequest {
                    public_key: public_key.clone(),
                    phone_nonce: phone_nonce.clone(),
                    challenge_id: None,
                    signature: None,
                    phone_confirmation: None,
                }),
            })
            .await;
        let challenge = challenge_rx
            .await
            .unwrap()
            .unwrap()
            .device_auth_challenge
            .expect("LAN authentication must issue a proof challenge");
        assert!(!challenge.requires_approval);
        let transcript = build_device_auth_transcript(
            &device_id,
            &dispatcher.streamer_id,
            &dispatcher.pc_certificate_fingerprint,
            &public_key,
            &phone_nonce,
            &challenge.challenge_id,
            &challenge.challenge,
        );
        let signature = key_pair.sign(&random, &transcript).unwrap();

        let (connect_tx, connect_rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::Connect {
                device_id: device_id.clone(),
                device_name: "My Phone".into(),
                source: None,
                direction: StreamDirection::PcToPhone,
                mode: gemacast_core::domain::types::ConnectionMode::Wifi,
                remote_addr: make_addr("192.168.1.5:23559"),
                bitrate: Some(128_000),
                response_tx: connect_tx,
                authorized: false,
                pending_request_id: None,
                device_auth: Some(DeviceAuthRequest {
                    public_key: public_key.clone(),
                    phone_nonce: phone_nonce.clone(),
                    challenge_id: Some(challenge.challenge_id),
                    signature: Some(
                        base64::engine::general_purpose::STANDARD.encode(signature.as_ref()),
                    ),
                    phone_confirmation: None,
                }),
            })
            .await;
        let connected = connect_rx.await.unwrap().unwrap();

        assert_eq!(connected.device_registered, Some(true));
        assert!(connected.session_token.is_some());
        assert!(connected.pending_request_id.is_none());
        assert!(registry.contains("phone-1"));
        assert!(
            tray.take_calls()
                .iter()
                .all(|call| !matches!(call, TrayCall::ApprovalRequested { .. }))
        );
        assert!(matches!(
            audio.take_calls().as_slice(),
            [AudioCall::Subscribe { device_id: subscribed, .. }] if subscribed == &device_id
        ));

        let repair_registry = Arc::new(MockDeviceRegistry::new());
        let repair_tray = Arc::new(MockTrayNotifier::new());
        let repair_audio = Arc::new(MockAudioController::new());
        let repair_authorizer = SessionAuthorizer::default();
        let repair_device_auth = DeviceAuthManager::default();
        let repair_dispatcher = ControlDispatcher {
            registry: repair_registry,
            tray: repair_tray.clone(),
            audio: repair_audio.clone(),
            microphone: Arc::new(MockMicrophoneController::new()),
            notifier: Arc::new(MockDeviceNotifier::new()),
            streamer_id: DeviceId("pc-1".into()),
            streamer_name: "Test PC".into(),
            pc_certificate_fingerprint: "pc-certificate".into(),
            is_broadcasting: Arc::new(AtomicBool::new(true)),
            authorizer: repair_authorizer,
            device_auth: repair_device_auth,
            trusted_devices: trusted_devices.clone(),
        };
        let repair_nonce = base64::engine::general_purpose::STANDARD.encode([8_u8; 32]);
        let (repair_challenge_tx, repair_challenge_rx) = tokio::sync::oneshot::channel();
        repair_dispatcher
            .handle_http_command(ControlCommand::Connect {
                device_id: device_id.clone(),
                device_name: "My Phone".into(),
                source: None,
                direction: StreamDirection::PcToPhone,
                mode: gemacast_core::domain::types::ConnectionMode::Wifi,
                remote_addr: make_addr("192.168.1.5:23559"),
                bitrate: Some(128_000),
                response_tx: repair_challenge_tx,
                authorized: false,
                pending_request_id: None,
                device_auth: Some(DeviceAuthRequest {
                    public_key: public_key.clone(),
                    phone_nonce: repair_nonce.clone(),
                    challenge_id: None,
                    signature: None,
                    phone_confirmation: None,
                }),
            })
            .await;
        let repair_challenge = repair_challenge_rx
            .await
            .unwrap()
            .unwrap()
            .device_auth_challenge
            .expect("trusted repair must issue a proof challenge");
        assert!(!repair_challenge.requires_approval);
        let repair_transcript = build_device_auth_transcript(
            &device_id,
            &repair_dispatcher.streamer_id,
            &repair_dispatcher.pc_certificate_fingerprint,
            &public_key,
            &repair_nonce,
            &repair_challenge.challenge_id,
            &repair_challenge.challenge,
        );
        let repair_signature = key_pair.sign(&random, &repair_transcript).unwrap();
        let (repair_tx, repair_rx) = tokio::sync::oneshot::channel();
        repair_dispatcher
            .handle_http_command(ControlCommand::Connect {
                device_id: device_id.clone(),
                device_name: "My Phone".into(),
                source: None,
                direction: StreamDirection::PcToPhone,
                mode: gemacast_core::domain::types::ConnectionMode::Wifi,
                remote_addr: make_addr("192.168.1.5:23559"),
                bitrate: Some(128_000),
                response_tx: repair_tx,
                authorized: false,
                pending_request_id: None,
                device_auth: Some(DeviceAuthRequest {
                    public_key,
                    phone_nonce: repair_nonce,
                    challenge_id: Some(repair_challenge.challenge_id),
                    signature: Some(
                        base64::engine::general_purpose::STANDARD.encode(repair_signature.as_ref()),
                    ),
                    phone_confirmation: Some(true),
                }),
            })
            .await;
        let repair_pending = repair_rx.await.unwrap().unwrap();

        assert!(repair_pending.pending_request_id.is_some());
        assert_eq!(repair_pending.device_registered, Some(false));
        assert!(repair_audio.take_calls().is_empty());
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if repair_tray.calls.lock().unwrap().iter().any(|call| {
                    matches!(
                        call,
                        TrayCall::ApprovalRequested {
                            replaces_existing_identity: false,
                            ..
                        }
                    )
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("phone-requested re-pair must show PC approval");
        assert!(repair_tray.take_calls().iter().any(|call| matches!(
            call,
            TrayCall::ApprovalRequested {
                replaces_existing_identity: false,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn rotated_lan_key_should_require_approval_and_replace_the_old_key() {
        let registry = Arc::new(MockDeviceRegistry::new());
        let tray = Arc::new(MockTrayNotifier::new());
        let audio = Arc::new(MockAudioController::new());
        let authorizer = SessionAuthorizer::default();
        let device_auth = DeviceAuthManager::default();
        let trusted_devices = TrustedDeviceStore::in_memory();
        let dispatcher = ControlDispatcher {
            registry: registry.clone(),
            tray: tray.clone(),
            audio: audio.clone(),
            microphone: Arc::new(MockMicrophoneController::new()),
            notifier: Arc::new(MockDeviceNotifier::new()),
            streamer_id: DeviceId("pc-1".into()),
            streamer_name: "Test PC".into(),
            pc_certificate_fingerprint: "pc-certificate".into(),
            is_broadcasting: Arc::new(AtomicBool::new(true)),
            authorizer: authorizer.clone(),
            device_auth: device_auth.clone(),
            trusted_devices: trusted_devices.clone(),
        };
        let device_id = DeviceId("phone-1".into());
        let old_public_key = "old-public-key".to_string();
        trusted_devices
            .trust(device_id.clone(), "My Phone".into(), old_public_key.clone())
            .unwrap();

        let random = SystemRandom::new();
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING, &random)
                .unwrap();
        let key_pair = EcdsaKeyPair::from_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            pkcs8.as_ref(),
            &random,
        )
        .unwrap();
        let new_public_key =
            base64::engine::general_purpose::STANDARD.encode(key_pair.public_key());
        let phone_nonce = base64::engine::general_purpose::STANDARD.encode([11_u8; 32]);
        let remote_addr = make_addr("192.168.1.5:23559");

        let (challenge_tx, challenge_rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::Connect {
                device_id: device_id.clone(),
                device_name: "My Phone".into(),
                source: None,
                direction: StreamDirection::PcToPhone,
                mode: gemacast_core::domain::types::ConnectionMode::Wifi,
                remote_addr,
                bitrate: Some(128_000),
                response_tx: challenge_tx,
                authorized: false,
                pending_request_id: None,
                device_auth: Some(DeviceAuthRequest {
                    public_key: new_public_key.clone(),
                    phone_nonce: phone_nonce.clone(),
                    challenge_id: None,
                    signature: None,
                    phone_confirmation: None,
                }),
            })
            .await;
        let challenge = challenge_rx
            .await
            .unwrap()
            .unwrap()
            .device_auth_challenge
            .expect("a rotated key must receive a proof challenge");
        assert!(challenge.requires_approval);

        let transcript = build_device_auth_transcript(
            &device_id,
            &dispatcher.streamer_id,
            &dispatcher.pc_certificate_fingerprint,
            &new_public_key,
            &phone_nonce,
            &challenge.challenge_id,
            &challenge.challenge,
        );
        let signature = key_pair.sign(&random, &transcript).unwrap();
        let verified_auth = DeviceAuthRequest {
            public_key: new_public_key.clone(),
            phone_nonce,
            challenge_id: Some(challenge.challenge_id),
            signature: Some(base64::engine::general_purpose::STANDARD.encode(signature.as_ref())),
            phone_confirmation: Some(true),
        };

        let (pair_tx, pair_rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::Connect {
                device_id: device_id.clone(),
                device_name: "My Phone".into(),
                source: None,
                direction: StreamDirection::PcToPhone,
                mode: gemacast_core::domain::types::ConnectionMode::Wifi,
                remote_addr,
                bitrate: Some(128_000),
                response_tx: pair_tx,
                authorized: false,
                pending_request_id: None,
                device_auth: Some(verified_auth.clone()),
            })
            .await;
        let pending = pair_rx.await.unwrap().unwrap();
        let request_id = pending
            .pending_request_id
            .expect("rotated identity must wait for PC approval");
        assert!(trusted_devices.is_trusted(&device_id, &old_public_key));

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if matches!(
                    authorizer.pending_status(&request_id, &device_id),
                    Some(gemacast_core::control::PendingApprovalStatus::Approved)
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("mock PC approval should resolve");

        let (approved_tx, approved_rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::Connect {
                device_id: device_id.clone(),
                device_name: "My Phone".into(),
                source: None,
                direction: StreamDirection::PcToPhone,
                mode: gemacast_core::domain::types::ConnectionMode::Wifi,
                remote_addr,
                bitrate: Some(128_000),
                response_tx: approved_tx,
                authorized: false,
                pending_request_id: Some(request_id),
                device_auth: Some(verified_auth),
            })
            .await;
        let approved = approved_rx.await.unwrap().unwrap();

        assert_eq!(approved.device_registered, Some(true));
        assert!(approved.session_token.is_some());
        assert!(registry.contains("phone-1"));
        assert!(!trusted_devices.is_trusted(&device_id, &old_public_key));
        assert!(trusted_devices.is_trusted(&device_id, &new_public_key));
        assert!(tray.take_calls().iter().any(|call| matches!(
            call,
            TrayCall::ApprovalRequested {
                replaces_existing_identity: true,
                ..
            }
        )));
        assert!(matches!(
            audio.take_calls().as_slice(),
            [AudioCall::Subscribe { device_id: subscribed, .. }] if subscribed == &device_id
        ));
    }

    #[tokio::test]
    async fn forgotten_lan_key_should_require_approval_again() {
        let trusted_devices = TrustedDeviceStore::in_memory();
        let dispatcher = ControlDispatcher {
            registry: Arc::new(MockDeviceRegistry::new()),
            tray: Arc::new(MockTrayNotifier::new()),
            audio: Arc::new(MockAudioController::new()),
            microphone: Arc::new(MockMicrophoneController::new()),
            notifier: Arc::new(MockDeviceNotifier::new()),
            streamer_id: DeviceId("pc-1".into()),
            streamer_name: "Test PC".into(),
            pc_certificate_fingerprint: "pc-certificate".into(),
            is_broadcasting: Arc::new(AtomicBool::new(true)),
            authorizer: SessionAuthorizer::default(),
            device_auth: DeviceAuthManager::default(),
            trusted_devices: trusted_devices.clone(),
        };
        let random = SystemRandom::new();
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING, &random)
                .unwrap();
        let key_pair = EcdsaKeyPair::from_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            pkcs8.as_ref(),
            &random,
        )
        .unwrap();
        let public_key = base64::engine::general_purpose::STANDARD.encode(key_pair.public_key());
        let device_id = DeviceId("phone-1".into());
        trusted_devices
            .trust(device_id.clone(), "My Phone".into(), public_key.clone())
            .unwrap();
        assert!(trusted_devices.forget(&device_id).unwrap());

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::Connect {
                device_id,
                device_name: "My Phone".into(),
                source: None,
                direction: StreamDirection::PcToPhone,
                mode: gemacast_core::domain::types::ConnectionMode::Wifi,
                remote_addr: make_addr("192.168.1.5:23559"),
                bitrate: Some(128_000),
                response_tx,
                authorized: false,
                pending_request_id: None,
                device_auth: Some(DeviceAuthRequest {
                    public_key,
                    phone_nonce: base64::engine::general_purpose::STANDARD.encode([9_u8; 32]),
                    challenge_id: None,
                    signature: None,
                    phone_confirmation: None,
                }),
            })
            .await;
        let challenge = response_rx
            .await
            .unwrap()
            .unwrap()
            .device_auth_challenge
            .expect("forgotten LAN identity must issue a proof challenge");

        assert!(challenge.requires_approval);
    }

    #[tokio::test]
    async fn loopback_adb_connect_should_not_create_persistent_trust() {
        let registry = Arc::new(MockDeviceRegistry::new());
        let tray = Arc::new(MockTrayNotifier::new());
        let trusted_devices = TrustedDeviceStore::in_memory();
        let dispatcher = ControlDispatcher {
            registry: registry.clone(),
            tray: tray.clone(),
            audio: Arc::new(MockAudioController::new()),
            microphone: Arc::new(MockMicrophoneController::new()),
            notifier: Arc::new(MockDeviceNotifier::new()),
            streamer_id: DeviceId("pc-1".into()),
            streamer_name: "Test PC".into(),
            pc_certificate_fingerprint: "pc-certificate".into(),
            is_broadcasting: Arc::new(AtomicBool::new(true)),
            authorizer: SessionAuthorizer::default(),
            device_auth: DeviceAuthManager::default(),
            trusted_devices: trusted_devices.clone(),
        };
        let device_id = DeviceId("adb-phone".into());
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();

        dispatcher
            .handle_http_command(ControlCommand::Connect {
                device_id: device_id.clone(),
                device_name: "ADB Phone".into(),
                source: None,
                direction: StreamDirection::PcToPhone,
                mode: gemacast_core::domain::types::ConnectionMode::Wifi,
                remote_addr: make_addr("127.0.0.1:23559"),
                bitrate: Some(128_000),
                response_tx,
                authorized: true,
                pending_request_id: None,
                device_auth: None,
            })
            .await;
        let connected = response_rx.await.unwrap().unwrap();

        assert_eq!(connected.device_registered, Some(true));
        assert!(connected.session_token.is_some());
        assert!(registry.contains("adb-phone"));
        assert!(trusted_devices.public_key(&device_id).is_none());
        assert!(
            tray.take_calls()
                .iter()
                .all(|call| !matches!(call, TrayCall::ApprovalRequested { .. }))
        );
    }

    #[tokio::test]
    async fn ordinary_disconnect_should_preserve_persistent_device_trust() {
        let registry = Arc::new(MockDeviceRegistry::with_device(
            "phone-1",
            "192.168.1.5:9000",
        ));
        let trusted_devices = TrustedDeviceStore::in_memory();
        let device_id = DeviceId("phone-1".into());
        trusted_devices
            .trust(device_id.clone(), "Phone".into(), "public-key".into())
            .unwrap();
        let authorizer = SessionAuthorizer::default();
        let (_, generation) = authorizer
            .issue(device_id.clone(), StreamDirection::PcToPhone)
            .unwrap();
        let dispatcher = ControlDispatcher {
            registry,
            tray: Arc::new(MockTrayNotifier::new()),
            audio: Arc::new(MockAudioController::new()),
            microphone: Arc::new(MockMicrophoneController::new()),
            notifier: Arc::new(MockDeviceNotifier::new()),
            streamer_id: DeviceId("pc-1".into()),
            streamer_name: "Test PC".into(),
            pc_certificate_fingerprint: "pc-certificate".into(),
            is_broadcasting: Arc::new(AtomicBool::new(true)),
            authorizer,
            device_auth: DeviceAuthManager::default(),
            trusted_devices: trusted_devices.clone(),
        };
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();

        dispatcher
            .handle_http_command(ControlCommand::Disconnect {
                device_id: device_id.clone(),
                direction: StreamDirection::PcToPhone,
                remote_addr: make_addr("192.168.1.5:23559"),
                generation: Some(generation),
                response_tx,
            })
            .await;

        response_rx.await.unwrap().unwrap();
        assert!(trusted_devices.is_trusted(&device_id, "public-key"));
    }

    fn direction_test_dispatcher(
        registry: Arc<MockDeviceRegistry>,
        tray: Arc<MockTrayNotifier>,
        audio: Arc<MockAudioController>,
        microphone: Arc<MockMicrophoneController>,
        authorizer: SessionAuthorizer,
    ) -> ControlDispatcher {
        ControlDispatcher {
            registry,
            tray,
            audio,
            microphone,
            notifier: Arc::new(MockDeviceNotifier::new()),
            streamer_id: DeviceId("pc-mic".into()),
            streamer_name: "Mic PC".into(),
            pc_certificate_fingerprint: "pc-cert".into(),
            is_broadcasting: Arc::new(AtomicBool::new(true)),
            authorizer,
            device_auth: DeviceAuthManager::default(),
            trusted_devices: TrustedDeviceStore::in_memory(),
        }
    }

    fn direction_connect(
        device_id: &DeviceId,
        direction: StreamDirection,
        mode: gemacast_core::domain::types::ConnectionMode,
        authorized: bool,
        device_auth: Option<DeviceAuthRequest>,
        response_tx: tokio::sync::oneshot::Sender<Result<PresenceResponse, String>>,
    ) -> ControlCommand {
        ControlCommand::Connect {
            device_id: device_id.clone(),
            device_name: "Phone".into(),
            direction,
            mode,
            source: None,
            remote_addr: make_addr("192.168.1.50:23559"),
            bitrate: Some(128_000),
            response_tx,
            authorized,
            pending_request_id: None,
            device_auth,
        }
    }

    #[tokio::test]
    async fn unpaired_reverse_requests_never_start_microphone() {
        let mic = Arc::new(MockMicrophoneController::new());
        let audio = Arc::new(MockAudioController::new());
        let authorizer = SessionAuthorizer::default();
        let dispatcher = direction_test_dispatcher(
            Arc::new(MockDeviceRegistry::new()),
            Arc::new(MockTrayNotifier::new()),
            audio.clone(),
            mic.clone(),
            authorizer.clone(),
        );
        let device_id = DeviceId("phone-unpaired".into());

        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(direction_connect(
                &device_id,
                StreamDirection::PhoneToPc,
                gemacast_core::domain::types::ConnectionMode::Wifi,
                false,
                None,
                tx,
            ))
            .await;
        assert!(rx.await.unwrap().is_err());

        let random = SystemRandom::new();
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING, &random)
                .unwrap();
        let key_pair = EcdsaKeyPair::from_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            pkcs8.as_ref(),
            &random,
        )
        .unwrap();
        let public_key = base64::engine::general_purpose::STANDARD.encode(key_pair.public_key());
        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(direction_connect(
                &device_id,
                StreamDirection::PhoneToPc,
                gemacast_core::domain::types::ConnectionMode::Wifi,
                false,
                Some(DeviceAuthRequest {
                    public_key,
                    phone_nonce: base64::engine::general_purpose::STANDARD.encode([7_u8; 32]),
                    challenge_id: None,
                    signature: None,
                    phone_confirmation: None,
                }),
                tx,
            ))
            .await;
        let challenge_response = rx.await.unwrap().unwrap();
        assert!(challenge_response.session_token.is_none());
        assert!(!mic.is_active(&device_id));
        assert!(mic.take_calls().is_empty());
        assert!(audio.take_calls().is_empty());
        assert!(!authorizer.has_session(&device_id, StreamDirection::PhoneToPc));
        assert!(!authorizer.has_session(&device_id, StreamDirection::PcToPhone));
    }

    #[tokio::test]
    async fn both_directions_coexist_and_disconnect_only_stops_its_own_direction() {
        use gemacast_core::domain::types::ConnectionMode;

        let registry = Arc::new(MockDeviceRegistry::new());
        let mic = Arc::new(MockMicrophoneController::new());
        let audio = Arc::new(MockAudioController::new());
        let authorizer = SessionAuthorizer::default();
        let dispatcher = direction_test_dispatcher(
            registry.clone(),
            Arc::new(MockTrayNotifier::new()),
            audio.clone(),
            mic.clone(),
            authorizer.clone(),
        );
        let device_id = DeviceId("phone-switch".into());

        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(direction_connect(
                &device_id,
                StreamDirection::PcToPhone,
                ConnectionMode::Wifi,
                true,
                None,
                tx,
            ))
            .await;
        let speaker = rx.await.unwrap().unwrap();
        let speaker_token = speaker.session_token.clone().unwrap();
        let speaker_generation = speaker.session_generation.unwrap();
        assert!(!mic.is_active(&device_id));
        assert!(matches!(
            audio.take_calls().as_slice(),
            [AudioCall::Subscribe { .. }]
        ));
        mic.take_calls();

        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(direction_connect(
                &device_id,
                StreamDirection::PhoneToPc,
                ConnectionMode::Adb,
                true,
                None,
                tx,
            ))
            .await;
        let mic_presence = rx.await.unwrap().unwrap();
        let mic_token = mic_presence.session_token.clone().unwrap();
        let mic_generation = mic_presence.session_generation.unwrap();
        assert_ne!(mic_token, speaker_token);
        assert!(
            authorizer
                .authenticate(&device_id, StreamDirection::PcToPhone, &speaker_token)
                .is_some()
        );
        assert!(
            authorizer
                .authenticate(&device_id, StreamDirection::PhoneToPc, &mic_token)
                .is_some()
        );
        assert!(mic.is_active(&device_id));
        assert!(matches!(
            mic.take_calls().as_slice(),
            [MicrophoneCall::Start { device_id: started, mode: ConnectionMode::Adb, .. }] if started == &device_id
        ));
        assert!(audio.take_calls().is_empty());
        assert!(registry.contains("phone-switch"));
        assert!(matches!(
            authorizer.authenticate_token(&speaker_token).map(|s| s.direction),
            Some(StreamDirection::PcToPhone)
        ));
        assert!(matches!(
            authorizer.authenticate_token(&mic_token).map(|s| s.direction),
            Some(StreamDirection::PhoneToPc)
        ));

        // Disconnecting the microphone direction leaves the playback session and
        // its shared presence untouched.
        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::Disconnect {
                device_id: device_id.clone(),
                direction: StreamDirection::PhoneToPc,
                remote_addr: make_addr("192.168.1.50:23559"),
                generation: Some(mic_generation),
                response_tx: tx,
            })
            .await;
        rx.await.unwrap().unwrap();
        assert!(!mic.is_active(&device_id));
        assert!(
            authorizer
                .authenticate(&device_id, StreamDirection::PhoneToPc, &mic_token)
                .is_none()
        );
        assert!(
            authorizer
                .authenticate(&device_id, StreamDirection::PcToPhone, &speaker_token)
                .is_some()
        );
        assert!(authorizer.is_current(
            &device_id,
            StreamDirection::PcToPhone,
            speaker_generation
        ));
        assert!(registry.contains("phone-switch"));

        // Reconnecting the microphone direction keeps the playback token valid.
        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(direction_connect(
                &device_id,
                StreamDirection::PhoneToPc,
                ConnectionMode::Adb,
                true,
                None,
                tx,
            ))
            .await;
        let reconnected_mic = rx.await.unwrap().unwrap();
        let reconnected_mic_token = reconnected_mic.session_token.clone().unwrap();
        let reconnected_mic_generation = reconnected_mic.session_generation.unwrap();
        assert!(mic.is_active(&device_id));
        assert!(
            authorizer
                .authenticate(&device_id, StreamDirection::PcToPhone, &speaker_token)
                .is_some()
        );

        // Disconnecting playback leaves the reverse microphone session active.
        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::Disconnect {
                device_id: device_id.clone(),
                direction: StreamDirection::PcToPhone,
                remote_addr: make_addr("192.168.1.50:23559"),
                generation: Some(speaker_generation),
                response_tx: tx,
            })
            .await;
        rx.await.unwrap().unwrap();
        assert!(
            authorizer
                .authenticate(&device_id, StreamDirection::PcToPhone, &speaker_token)
                .is_none()
        );
        assert!(matches!(
            audio.take_calls().as_slice(),
            [AudioCall::Unsubscribe { .. }]
        ));
        assert!(mic.is_active(&device_id));
        assert!(
            authorizer
                .authenticate(
                    &device_id,
                    StreamDirection::PhoneToPc,
                    &reconnected_mic_token
                )
                .is_some()
        );
        assert!(authorizer.is_current(
            &device_id,
            StreamDirection::PhoneToPc,
            reconnected_mic_generation
        ));
        assert!(registry.contains("phone-switch"));

        // Reconnecting playback only replaces its own direction.
        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(direction_connect(
                &device_id,
                StreamDirection::PcToPhone,
                ConnectionMode::Wifi,
                true,
                None,
                tx,
            ))
            .await;
        let back_to_speaker = rx.await.unwrap().unwrap();
        assert!(mic.is_active(&device_id));
        assert!(
            authorizer
                .authenticate(
                    &device_id,
                    StreamDirection::PhoneToPc,
                    &reconnected_mic_token
                )
                .is_some()
        );
        assert!(
            authorizer
                .authenticate(
                    &device_id,
                    StreamDirection::PcToPhone,
                    back_to_speaker.session_token.as_deref().unwrap()
                )
                .is_some()
        );
        assert!(audio
            .take_calls()
            .iter()
            .any(|call| matches!(call, AudioCall::Subscribe { .. })));
    }

    #[tokio::test]
    async fn disconnect_and_mic_start_failure_clean_reverse_session() {
        use gemacast_core::domain::types::ConnectionMode;

        let mic = Arc::new(MockMicrophoneController::new());
        let authorizer = SessionAuthorizer::default();
        let device_id = DeviceId("phone-mic-disconnect".into());
        let dispatcher = direction_test_dispatcher(
            Arc::new(MockDeviceRegistry::new()),
            Arc::new(MockTrayNotifier::new()),
            Arc::new(MockAudioController::new()),
            mic.clone(),
            authorizer.clone(),
        );

        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(direction_connect(
                &device_id,
                StreamDirection::PhoneToPc,
                ConnectionMode::Wifi,
                true,
                None,
                tx,
            ))
            .await;
        let connected = rx.await.unwrap().unwrap();
        let token = connected.session_token.unwrap();
        let generation = connected.session_generation.unwrap();

        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::Disconnect {
                device_id: device_id.clone(),
                direction: StreamDirection::PhoneToPc,
                remote_addr: make_addr("192.168.1.50:23559"),
                generation: Some(generation),
                response_tx: tx,
            })
            .await;
        rx.await.unwrap().unwrap();
        assert!(!mic.is_active(&device_id));
        assert!(
            authorizer
                .authenticate(&device_id, StreamDirection::PhoneToPc, &token)
                .is_none()
        );

        let failing_mic = Arc::new(MockMicrophoneController::new().with_start_error(
            "VB-CABLE endpoint 'CABLE Input' not found. Install https://vb-audio.com/Cable/",
        ));
        let tray = Arc::new(MockTrayNotifier::new());
        let failing_dispatcher = direction_test_dispatcher(
            Arc::new(MockDeviceRegistry::new()),
            tray.clone(),
            Arc::new(MockAudioController::new()),
            failing_mic.clone(),
            SessionAuthorizer::default(),
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        failing_dispatcher
            .handle_http_command(direction_connect(
                &device_id,
                StreamDirection::PhoneToPc,
                ConnectionMode::Wifi,
                true,
                None,
                tx,
            ))
            .await;
        let error = rx.await.unwrap().unwrap_err();
        assert!(error.contains("VB-CABLE"));
        assert!(!failing_mic.is_active(&device_id));
        assert!(tray.take_calls().iter().any(|call| matches!(
            call,
            TrayCall::FatalError(message) if message.contains("vb-audio.com")
        )));
    }

    #[tokio::test]
    async fn playback_pause_requires_a_current_playback_session_and_forwards() {
        let audio = Arc::new(MockAudioController::new());
        let authorizer = SessionAuthorizer::default();
        let dispatcher = direction_test_dispatcher(
            Arc::new(MockDeviceRegistry::new()),
            Arc::new(MockTrayNotifier::new()),
            audio.clone(),
            Arc::new(MockMicrophoneController::new()),
            authorizer.clone(),
        );
        let device_id = DeviceId("phone-pause".into());

        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::SetPlaybackPaused {
                device_id: device_id.clone(),
                paused: true,
                generation: gemacast_core::control::SessionGeneration(1),
                response_tx: tx,
            })
            .await;
        assert!(rx.await.unwrap().is_err());
        assert!(audio.take_calls().is_empty());

        let (_, generation) = authorizer
            .issue(device_id.clone(), StreamDirection::PcToPhone)
            .unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::SetPlaybackPaused {
                device_id: device_id.clone(),
                paused: true,
                generation,
                response_tx: tx,
            })
            .await;
        rx.await.unwrap().unwrap();
        assert!(matches!(
            audio.take_calls().as_slice(),
            [AudioCall::SetPlaybackPaused { device_id: paused_device, paused: true }]
                if paused_device == &device_id
        ));

        let (tx, rx) = tokio::sync::oneshot::channel();
        dispatcher
            .handle_http_command(ControlCommand::SetPlaybackPaused {
                device_id: device_id.clone(),
                paused: false,
                generation: gemacast_core::control::SessionGeneration(generation.0 + 1),
                response_tx: tx,
            })
            .await;
        assert!(rx.await.unwrap().is_err());
        assert!(audio.take_calls().is_empty());
    }

    mod probe_registration_status {
        use super::*;
        use tokio::sync::oneshot;

        fn make_dispatcher(registry: Arc<dyn DeviceRegistry>) -> ControlDispatcher {
            ControlDispatcher {
                registry,
                tray: Arc::new(MockTrayNotifier::new()),
                audio: Arc::new(MockAudioController::new()),
                microphone: Arc::new(MockMicrophoneController::new()),
                notifier: Arc::new(MockDeviceNotifier::new()),
                streamer_id: DeviceId("test-streamer".into()),
                streamer_name: "Test Streamer".into(),
                pc_certificate_fingerprint: "pc-certificate".into(),
                is_broadcasting: Arc::new(AtomicBool::new(true)),
                authorizer: SessionAuthorizer::default(),
                device_auth: DeviceAuthManager::default(),
                trusted_devices: TrustedDeviceStore::in_memory(),
            }
        }

        async fn probe(
            dispatcher: &ControlDispatcher,
            device_id: Option<DeviceId>,
        ) -> PresenceResponse {
            let (response_tx, response_rx) = oneshot::channel();
            dispatcher
                .handle_http_command(ControlCommand::Probe {
                    device_id,
                    response_tx,
                })
                .await;
            response_rx.await.expect("probe must answer")
        }

        #[tokio::test]
        async fn the_probe_response_should_report_a_registered_device_as_registered() {
            let registry = Arc::new(MockDeviceRegistry::with_device(
                "phone-1",
                "192.168.1.5:9000",
            ));
            let dispatcher = make_dispatcher(registry);

            let presence = probe(&dispatcher, Some(DeviceId("phone-1".into()))).await;

            assert_eq!(presence.device_registered, Some(true));
            assert!(!presence.is_offline);
        }

        #[tokio::test]
        async fn the_probe_response_should_report_an_evicted_device_as_unregistered() {
            let registry = Arc::new(MockDeviceRegistry::new());
            let dispatcher = make_dispatcher(registry);

            let presence = probe(&dispatcher, Some(DeviceId("phone-1".into()))).await;

            assert_eq!(presence.device_registered, Some(false));
            assert!(!presence.is_offline);
        }

        #[tokio::test]
        async fn a_probe_without_a_device_id_should_make_no_registration_claim() {
            let registry = Arc::new(MockDeviceRegistry::with_device(
                "phone-1",
                "192.168.1.5:9000",
            ));
            let dispatcher = make_dispatcher(registry);

            let presence = probe(&dispatcher, None).await;

            assert_eq!(presence.device_registered, None);
        }

        #[tokio::test]
        async fn updating_last_seen_on_an_evicted_device_should_not_reregister_it() {
            let registry = MockDeviceRegistry::new();

            assert!(!registry.update_last_seen(&DeviceId("phone-1".into())));
            assert!(!registry.contains("phone-1"));
            assert!(registry.all_devices().is_empty());

            let live = MockDeviceRegistry::with_device("phone-1", "192.168.1.5:9000");
            assert!(live.update_last_seen(&DeviceId("phone-1".into())));
            assert!(live.contains("phone-1"));
        }
    }
}
