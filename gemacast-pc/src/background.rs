use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use tao::event_loop::EventLoopProxy;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;

use gemacast_core::adapters::capture::DefaultCaptureFactory;
use gemacast_core::adapters::error_notifier::WsErrorNotifier;
use gemacast_core::adapters::output_volume::PlatformOutputVolumeReader;
use gemacast_core::adapters::process_lister::DefaultProcessLister;
use gemacast_core::control::SessionAuthorizer;
use gemacast_core::control::http::{ControlCommand, ControlServerState};
use gemacast_core::control::messages::ControlMessage;
use gemacast_core::domain::types::DeviceId;
use gemacast_core::network::adb::{
    PresenceProvider, adb_command, kill_adb_server, spawn_adb_audio_tcp_server,
    spawn_adb_discovery_tcp_server, spawn_adb_port_forwarding_watchdog,
};
use gemacast_core::stream::streamer::engine::AudioStreamEngine;
use gemacast_core::stream::streamer::engine::StreamSessionFailure;

use crate::adapters::device::WsConnectionMap;
use crate::adapters::{
    ChannelAudioController, EventLoopTrayNotifier, MicrophoneControllerAdapter,
    MultiTransportDeviceNotifier,
};
use crate::events::{AppCommand, TrayEvent};
use crate::state::SharedMapDeviceRegistry;
use crate::tasks::{
    audio_engine, command_handler, control_dispatcher, device_watchdog, udp_listener,
    volume_watcher,
};
use crate::traits::{DeviceRegistry, MicrophoneController};
use crate::trusted_devices::TrustedDeviceStore;

struct PcPresenceProvider {
    is_broadcasting: Arc<AtomicBool>,
    streamer_id: DeviceId,
    streamer_name: String,
}

impl PresenceProvider for PcPresenceProvider {
    fn is_broadcasting(&self) -> bool {
        self.is_broadcasting
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn streamer_id(&self) -> DeviceId {
        self.streamer_id.clone()
    }

    fn streamer_name(&self) -> String {
        self.streamer_name.clone()
    }
}

pub fn spawn_background_engine(
    event_loop_proxy: EventLoopProxy<TrayEvent>,
    command_rx: mpsc::Receiver<AppCommand>,
) {
    std::thread::spawn(move || {
        tracing::info!("Spawning background engine runtime...");
        let rt = match build_tokio_runtime(&event_loop_proxy) {
            Some(rt) => rt,
            None => return,
        };

        rt.block_on(async {
            run_background_tasks(event_loop_proxy, command_rx).await;
        });
    });
}

fn build_tokio_runtime(proxy: &EventLoopProxy<TrayEvent>) -> Option<tokio::runtime::Runtime> {
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .on_thread_start(|| {
            let _ =
                thread_priority::set_current_thread_priority(thread_priority::ThreadPriority::Max);
        })
        .build()
    {
        Ok(rt) => Some(rt),
        Err(e) => {
            tracing::error!(
                "Fatal error: Failed to build background Tokio runtime: {}",
                e
            );
            let _ = proxy.send_event(TrayEvent::FatalError(e.to_string()));
            None
        }
    }
}

async fn run_background_tasks(
    event_loop_proxy: EventLoopProxy<TrayEvent>,
    command_rx: mpsc::Receiver<AppCommand>,
) {
    let result = BackgroundEngine::new(event_loop_proxy)
        .create_channels(command_rx)
        .create_adapters()
        .init_infrastructure()
        .await;

    let Some(engine) = result else { return };

    engine.spawn_tasks_and_run().await;
}

#[allow(dead_code)]
struct BackgroundEngine {
    registry: Arc<SharedMapDeviceRegistry>,
    is_broadcasting: Arc<AtomicBool>,
    ws_connections: WsConnectionMap,
    authorizer: SessionAuthorizer,
    trusted_devices: TrustedDeviceStore,
    pc_identity: crate::pc_identity::PcIdentity,
    event_loop_proxy: EventLoopProxy<TrayEvent>,
}

impl BackgroundEngine {
    fn new(event_loop_proxy: EventLoopProxy<TrayEvent>) -> Self {
        let pc_identity = crate::pc_identity::PcIdentity::load_default().unwrap_or_else(|error| {
            tracing::error!("[BackgroundEngine] Failed to load PC identity: {error}");
            std::process::exit(1);
        });
        Self {
            registry: Arc::new(SharedMapDeviceRegistry::new()),
            is_broadcasting: Arc::new(AtomicBool::new(true)),
            ws_connections: Arc::new(Mutex::new(Default::default())),
            authorizer: SessionAuthorizer::default(),
            trusted_devices: TrustedDeviceStore::load_default(),
            pc_identity,
            event_loop_proxy,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_snapshot(
        registry: &SharedMapDeviceRegistry,
        is_broadcasting: &AtomicBool,
        authorizer: &SessionAuthorizer,
        trusted_devices: &TrustedDeviceStore,
        ws_connections: &WsConnectionMap,
        pc_identity: &crate::pc_identity::PcIdentity,
        microphone: &dyn MicrophoneController,
    ) -> crate::events::PcUiState {
        use crate::events::{DeviceUiState, PcUiState, TrustedDeviceUiState};
        use crate::traits::DeviceRegistry;
        use gemacast_core::control::types::StreamDirection;
        use gemacast_core::ports::output_volume::OutputVolumeReader;

        let devices = registry
            .all_devices()
            .into_iter()
            .map(|(device_id, device)| DeviceUiState {
                name: device.device_name,
                device_id: device_id.0.clone(),
                addr: device.addr.to_string(),
                transport: format!("{:?}", device.transport),
                playback_active: authorizer
                    .has_session(&device_id, StreamDirection::PcToPhone),
                microphone_active: microphone.is_active(&device_id)
                    || authorizer
                        .has_session(&device_id, StreamDirection::PhoneToPc),
                ws_connected: ws_connections
                    .lock()
                    .map(|map| {
                        map.contains_key(&(device_id.clone(), StreamDirection::PcToPhone))
                            || map.contains_key(&(device_id.clone(), StreamDirection::PhoneToPc))
                    })
                    .unwrap_or(false),
            })
            .collect();
        let trusted_devices = trusted_devices
            .all_trusted()
            .into_iter()
            .map(|device| TrustedDeviceUiState {
                device_id: device.device_id.0,
                name: device.device_name,
                key_fingerprint: crate::pc_identity::short_fingerprint(&device.public_key),
            })
            .collect();

        #[cfg(target_os = "windows")]
        let (default_output_name, default_output_is_virtual, virtual_output_warning) = {
            use gemacast_core::adapters::output_volume::default_output::{
                default_render_endpoint, is_virtual_output_name, virtual_output_warning,
            };
            match default_render_endpoint() {
                Some(endpoint) => {
                    let is_virtual = is_virtual_output_name(&endpoint.name);
                    let warning = if is_virtual && crate::config::load_config().warn_virtual_default_output {
                        Some(virtual_output_warning(&endpoint.name))
                    } else {
                        None
                    };
                    (Some(endpoint.name), is_virtual, warning)
                }
                None => (None, false, None),
            }
        };
        #[cfg(not(target_os = "windows"))]
        let (default_output_name, default_output_is_virtual, virtual_output_warning) =
            (None, false, None);

        PcUiState {
            version: env!("CARGO_PKG_VERSION").to_string(),
            is_broadcasting: is_broadcasting.load(Ordering::Relaxed),
            pc_device_id: pc_identity.device_id().0.clone(),
            pc_certificate_fingerprint: pc_identity.fingerprint().to_string(),
            local_ip: gemacast_core::network::interface::get_local_ip()
                .map(|ip| ip.to_string())
                .ok(),
            pc_output_volume: gemacast_core::adapters::output_volume::PlatformOutputVolumeReader::new()
                .read(),
            default_output_name,
            default_output_is_virtual,
            virtual_output_warning,
            devices,
            trusted_devices,
            update_status: String::new(),
        }
    }

    fn create_channels(self, command_rx: mpsc::Receiver<AppCommand>) -> EngineWithChannels {
        let (presence_tx, presence_rx) = mpsc::channel(8);
        let (inbound_control_tx, inbound_control_rx) = mpsc::channel(32);
        let (http_command_tx, http_command_rx) = mpsc::channel::<ControlCommand>(32);
        let (audio_command_tx, audio_command_rx) =
            mpsc::channel::<gemacast_core::stream::streamer::AudioStreamCommand>(32);
        let (adb_shutdown_tx, _) = broadcast::channel::<()>(16);
        let (adb_outbound_control_tx, _) = broadcast::channel::<ControlMessage>(16);
        let (fatal_error_tx, fatal_error_rx) = mpsc::channel::<String>(8);

        EngineWithChannels {
            registry: self.registry,
            is_broadcasting: self.is_broadcasting,
            ws_connections: self.ws_connections,
            authorizer: self.authorizer,
            trusted_devices: self.trusted_devices,
            event_loop_proxy: self.event_loop_proxy,
            command_rx,
            presence_tx,
            presence_rx,
            inbound_control_tx,
            inbound_control_rx,
            http_command_tx,
            http_command_rx,
            audio_command_tx,
            audio_command_rx,
            adb_shutdown_tx,
            adb_outbound_control_tx,
            fatal_error_tx,
            fatal_error_rx,
        }
    }
}

struct EngineWithChannels {
    registry: Arc<SharedMapDeviceRegistry>,
    is_broadcasting: Arc<AtomicBool>,
    ws_connections: WsConnectionMap,
    authorizer: SessionAuthorizer,
    trusted_devices: TrustedDeviceStore,
    event_loop_proxy: EventLoopProxy<TrayEvent>,

    command_rx: mpsc::Receiver<AppCommand>,
    presence_tx: mpsc::Sender<(ControlMessage, SocketAddr)>,
    presence_rx: mpsc::Receiver<(ControlMessage, SocketAddr)>,
    inbound_control_tx: mpsc::Sender<(ControlMessage, SocketAddr)>,
    inbound_control_rx: mpsc::Receiver<(ControlMessage, SocketAddr)>,
    http_command_tx: mpsc::Sender<ControlCommand>,
    http_command_rx: mpsc::Receiver<ControlCommand>,
    audio_command_tx: mpsc::Sender<gemacast_core::stream::streamer::AudioStreamCommand>,
    audio_command_rx: mpsc::Receiver<gemacast_core::stream::streamer::AudioStreamCommand>,
    adb_shutdown_tx: broadcast::Sender<()>,
    adb_outbound_control_tx: broadcast::Sender<ControlMessage>,
    fatal_error_tx: mpsc::Sender<String>,
    fatal_error_rx: mpsc::Receiver<String>,
}

impl EngineWithChannels {
    fn create_adapters(self) -> EngineWithAdapters {
        let tray: Arc<dyn crate::traits::TrayNotifier> =
            Arc::new(EventLoopTrayNotifier::new(self.event_loop_proxy.clone()));
        let audio: Arc<dyn crate::traits::AudioController> =
            Arc::new(ChannelAudioController::new(self.audio_command_tx.clone()));
        let notifier: Arc<dyn crate::traits::DeviceNotifier> =
            Arc::new(MultiTransportDeviceNotifier::new(
                self.ws_connections.clone(),
                self.adb_outbound_control_tx.clone(),
                self.adb_shutdown_tx.clone(),
            ));

        EngineWithAdapters {
            registry: self.registry,
            is_broadcasting: self.is_broadcasting,
            ws_connections: self.ws_connections,
            authorizer: self.authorizer,
            trusted_devices: self.trusted_devices,
            event_loop_proxy: self.event_loop_proxy,
            command_rx: self.command_rx,
            presence_tx: self.presence_tx,
            presence_rx: self.presence_rx,
            inbound_control_tx: self.inbound_control_tx,
            inbound_control_rx: self.inbound_control_rx,
            http_command_tx: self.http_command_tx,
            http_command_rx: self.http_command_rx,
            audio_command_tx: self.audio_command_tx,
            audio_command_rx: self.audio_command_rx,
            adb_shutdown_tx: self.adb_shutdown_tx,
            adb_outbound_control_tx: self.adb_outbound_control_tx,
            fatal_error_tx: self.fatal_error_tx,
            fatal_error_rx: self.fatal_error_rx,
            tray,
            audio,
            notifier,
        }
    }
}

struct EngineWithAdapters {
    registry: Arc<SharedMapDeviceRegistry>,
    is_broadcasting: Arc<AtomicBool>,
    ws_connections: WsConnectionMap,
    authorizer: SessionAuthorizer,
    trusted_devices: TrustedDeviceStore,
    event_loop_proxy: EventLoopProxy<TrayEvent>,

    command_rx: mpsc::Receiver<AppCommand>,
    presence_tx: mpsc::Sender<(ControlMessage, SocketAddr)>,
    presence_rx: mpsc::Receiver<(ControlMessage, SocketAddr)>,
    inbound_control_tx: mpsc::Sender<(ControlMessage, SocketAddr)>,
    inbound_control_rx: mpsc::Receiver<(ControlMessage, SocketAddr)>,
    http_command_tx: mpsc::Sender<ControlCommand>,
    http_command_rx: mpsc::Receiver<ControlCommand>,
    audio_command_tx: mpsc::Sender<gemacast_core::stream::streamer::AudioStreamCommand>,
    audio_command_rx: mpsc::Receiver<gemacast_core::stream::streamer::AudioStreamCommand>,
    adb_shutdown_tx: broadcast::Sender<()>,
    adb_outbound_control_tx: broadcast::Sender<ControlMessage>,
    fatal_error_tx: mpsc::Sender<String>,
    fatal_error_rx: mpsc::Receiver<String>,

    tray: Arc<dyn crate::traits::TrayNotifier>,
    audio: Arc<dyn crate::traits::AudioController>,
    notifier: Arc<dyn crate::traits::DeviceNotifier>,
}

impl EngineWithAdapters {
    async fn init_infrastructure(self) -> Option<EngineReady> {
        if adb_command().arg("version").output().await.is_err() {
            let msg = "Failed to launch bundled ADB! Please ensure the application was installed correctly.";
            tracing::error!("{}", msg);
            self.tray.notify_fatal_error(msg.to_string());
            return None;
        }

        let device_name = whoami::devicename().unwrap_or_else(|_| "Desktop PC".to_string());
        let pc_identity = match crate::pc_identity::PcIdentity::load_default() {
            Ok(identity) => identity,
            Err(error) => {
                let msg = format!("Failed to load the PC security identity: {error}");
                tracing::error!("{msg}");
                self.tray.notify_fatal_error(msg);
                return None;
            }
        };
        let streamer_id = pc_identity.device_id();
        let pc_certificate_fingerprint = pc_identity.fingerprint().to_string();
        if let Err(error) = self
            .trusted_devices
            .bind_pc_identity(&pc_certificate_fingerprint)
        {
            let msg = format!("Failed to bind trusted phones to the PC identity: {error}");
            tracing::error!("{msg}");
            self.tray.notify_fatal_error(msg);
            return None;
        }
        let tls_config = match pc_identity.tls_config() {
            Ok(config) => config,
            Err(error) => {
                let msg = format!("Failed to configure encrypted control transport: {error}");
                tracing::error!("{msg}");
                self.tray.notify_fatal_error(msg);
                return None;
            }
        };

        tracing::info!("Initializing UDP Presence Listener...");
        let listener = match gemacast_core::network::PresenceListener::new(self.presence_tx).await {
            Ok(l) => l,
            Err(e) => {
                let msg = friendly_bind_error(e, "Discovery port");
                tracing::error!("Fatal error: {}", msg);
                self.tray.notify_fatal_error(msg);
                return None;
            }
        };

        #[cfg(target_os = "linux")]
        if let Some(msg) = crate::firewall::firewall_warning() {
            self.tray.notify_firewall_warning(msg);
        }

        let control_state = ControlServerState {
            command_tx: self.http_command_tx,
            is_broadcasting: self.is_broadcasting.clone(),
            streamer_id: streamer_id.clone(),
            streamer_name: device_name.clone(),
            ws_connections: self.ws_connections.clone(),
            process_lister: DefaultProcessLister,
            authorizer: self.authorizer.clone(),
            pc_certificate_fingerprint: pc_certificate_fingerprint.clone(),
        };

        let _mdns_broadcaster = match gemacast_core::discovery::MdnsBroadcaster::new(
            streamer_id.clone(),
            device_name.clone(),
            gemacast_core::network::Ports::CONTROL,
        ) {
            Ok(b) => {
                tracing::info!("Started mDNS broadcaster");
                Some(b)
            }
            Err(e) => {
                tracing::warn!("Failed to start mDNS broadcaster: {}", e);
                None
            }
        };

        let presence_provider = Arc::new(PcPresenceProvider {
            is_broadcasting: self.is_broadcasting.clone(),
            streamer_id: streamer_id.clone(),
            streamer_name: device_name.clone(),
        });

        Some(EngineReady {
            registry: self.registry,
            is_broadcasting: self.is_broadcasting,
            ws_connections: self.ws_connections,
            authorizer: self.authorizer,
            trusted_devices: self.trusted_devices,
            event_loop_proxy: self.event_loop_proxy,
            command_rx: self.command_rx,
            presence_rx: self.presence_rx,
            inbound_control_tx: self.inbound_control_tx,
            inbound_control_rx: self.inbound_control_rx,
            http_command_rx: self.http_command_rx,
            audio_command_tx: self.audio_command_tx,
            audio_command_rx: self.audio_command_rx,
            adb_shutdown_tx: self.adb_shutdown_tx,
            adb_outbound_control_tx: self.adb_outbound_control_tx,
            fatal_error_tx: self.fatal_error_tx,
            fatal_error_rx: self.fatal_error_rx,
            tray: self.tray,
            audio: self.audio,
            notifier: self.notifier,
            listener,
            control_state,
            _mdns_broadcaster,
            presence_provider,
            streamer_id,
            device_name,
            pc_certificate_fingerprint,
            tls_config,
        })
    }
}

struct EngineReady {
    registry: Arc<SharedMapDeviceRegistry>,
    is_broadcasting: Arc<AtomicBool>,
    ws_connections: WsConnectionMap,
    authorizer: SessionAuthorizer,
    trusted_devices: TrustedDeviceStore,
    #[allow(dead_code)]
    event_loop_proxy: EventLoopProxy<TrayEvent>,

    command_rx: mpsc::Receiver<AppCommand>,
    presence_rx: mpsc::Receiver<(ControlMessage, SocketAddr)>,
    inbound_control_tx: mpsc::Sender<(ControlMessage, SocketAddr)>,
    inbound_control_rx: mpsc::Receiver<(ControlMessage, SocketAddr)>,
    http_command_rx: mpsc::Receiver<ControlCommand>,
    audio_command_tx: mpsc::Sender<gemacast_core::stream::streamer::AudioStreamCommand>,
    audio_command_rx: mpsc::Receiver<gemacast_core::stream::streamer::AudioStreamCommand>,
    adb_shutdown_tx: broadcast::Sender<()>,
    adb_outbound_control_tx: broadcast::Sender<ControlMessage>,
    fatal_error_tx: mpsc::Sender<String>,
    fatal_error_rx: mpsc::Receiver<String>,

    tray: Arc<dyn crate::traits::TrayNotifier>,
    audio: Arc<dyn crate::traits::AudioController>,
    notifier: Arc<dyn crate::traits::DeviceNotifier>,

    listener: gemacast_core::network::PresenceListener,
    control_state: ControlServerState<DefaultProcessLister>,
    #[allow(dead_code)]
    _mdns_broadcaster: Option<gemacast_core::discovery::MdnsBroadcaster>,
    presence_provider: Arc<PcPresenceProvider>,
    streamer_id: DeviceId,
    device_name: String,
    pc_certificate_fingerprint: String,
    tls_config: Arc<rustls::ServerConfig>,
}

impl EngineReady {
    async fn spawn_tasks_and_run(self) {
        let mut set = JoinSet::new();

        tracing::info!("Spawning all background tasks...");

        let tray_for_errors = self.tray.clone();
        let mut fatal_error_rx = self.fatal_error_rx;
        set.spawn(async move {
            while let Some(msg) = fatal_error_rx.recv().await {
                tracing::error!("Fatal background error received: {}", msg);
                tray_for_errors.notify_fatal_error(msg);
            }
        });

        let (control_shutdown_tx, control_shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let tray_for_control = self.tray.clone();
        let control_state = self.control_state;
        let tls_config = self.tls_config.clone();
        set.spawn(async move {
            if let Err(e) = gemacast_core::control::start_control_server(
                control_state,
                tls_config,
                control_shutdown_rx,
            )
            .await
            {
                let msg = friendly_bind_error(
                    e,
                    &format!("Control port ({})", gemacast_core::network::Ports::CONTROL),
                );
                tracing::error!("Fatal error: {}", msg);
                tray_for_control.notify_fatal_error(msg);
            }
        });

        udp_listener::spawn_udp_listener(
            &mut set,
            self.listener,
            self.presence_rx,
            self.inbound_control_tx.clone(),
            self.tray.clone(),
        );

        let error_notifier = WsErrorNotifier::new(self.ws_connections.clone());
        let mic_error_notifier = error_notifier.clone();
        let (session_failure_tx, mut session_failure_rx) =
            tokio::sync::mpsc::unbounded_channel::<StreamSessionFailure>();
        let engine = AudioStreamEngine::new(DefaultCaptureFactory, true, error_notifier)
            .with_session_failure_sender(session_failure_tx);
        audio_engine::spawn_audio_engine(
            &mut set,
            engine,
            self.audio_command_rx,
            self.tray.clone(),
        );

        let (microphone_adapter, mut mic_failure_rx) = MicrophoneControllerAdapter::new(
            self.authorizer.clone(),
            self.is_broadcasting.clone(),
        );
        let microphone: Arc<dyn MicrophoneController> = Arc::new(microphone_adapter);
        let microphone_arc = microphone.clone();
        let mic_failure_registry = self.registry.clone();
        let mic_failure_tray = self.tray.clone();
        let mic_failure_notifier = self.notifier.clone();
        let mic_failure_authorizer = self.authorizer.clone();
        let mic_failure_audio = self.audio.clone();
        let mic_failure_microphone = microphone.clone();
        set.spawn(async move {
            while let Some((device_id, message)) = mic_failure_rx.recv().await {
                let generation = mic_failure_authorizer
                    .current_generation(&device_id, gemacast_core::control::types::StreamDirection::PhoneToPc);
                let _ = control_dispatcher::stop_direction_session(
                    mic_failure_registry.as_ref(),
                    mic_failure_tray.as_ref(),
                    mic_failure_audio.as_ref(),
                    mic_failure_microphone.as_ref(),
                    mic_failure_notifier.as_ref(),
                    &mic_failure_authorizer,
                    device_id.clone(),
                    gemacast_core::control::types::StreamDirection::PhoneToPc,
                )
                .await;
                mic_failure_authorizer.revoke(
                    &device_id,
                    gemacast_core::control::types::StreamDirection::PhoneToPc,
                    generation,
                );
                mic_error_notifier.notify_error_for_any_direction(&device_id, message);
            }
        });

        let failure_registry = self.registry.clone();
        let failure_tray = self.tray.clone();
        let failure_notifier = self.notifier.clone();
        let failure_authorizer = self.authorizer.clone();
        let failure_audio = self.audio.clone();
        let failure_microphone = microphone.clone();
        set.spawn(async move {
            while let Some(failure) = session_failure_rx.recv().await {
                let generation = gemacast_core::control::SessionGeneration(failure.generation);
                if !failure_authorizer.is_current(
                    &failure.device_id,
                    gemacast_core::control::types::StreamDirection::PcToPhone,
                    generation,
                ) {
                    continue;
                }
                let _ = control_dispatcher::stop_direction_session(
                    failure_registry.as_ref(),
                    failure_tray.as_ref(),
                    failure_audio.as_ref(),
                    failure_microphone.as_ref(),
                    failure_notifier.as_ref(),
                    &failure_authorizer,
                    failure.device_id.clone(),
                    gemacast_core::control::types::StreamDirection::PcToPhone,
                )
                .await;
                failure_authorizer.revoke(
                    &failure.device_id,
                    gemacast_core::control::types::StreamDirection::PcToPhone,
                    Some(generation),
                );
            }
        });

        spawn_adb_audio_tcp_server(
            &mut set,
            self.audio_command_tx.clone(),
            self.adb_shutdown_tx.clone(),
            self.fatal_error_tx.clone(),
            self.authorizer.clone(),
        );

        spawn_adb_discovery_tcp_server(
            &mut set,
            self.presence_provider,
            self.inbound_control_tx.clone(),
            self.adb_shutdown_tx.clone(),
            self.adb_outbound_control_tx.clone(),
            self.fatal_error_tx.clone(),
        );

        let adb_watchdog =
            spawn_adb_port_forwarding_watchdog(self.adb_shutdown_tx.clone());

        device_watchdog::spawn_device_watchdog(
            &mut set,
            self.registry.clone(),
            self.tray.clone(),
            self.audio.clone(),
            microphone.clone(),
            self.notifier.clone(),
            self.authorizer.clone(),
        );

        volume_watcher::spawn_volume_watcher(
            &mut set,
            PlatformOutputVolumeReader::new(),
            self.registry.clone(),
            self.ws_connections.clone(),
        );

        let streamer_id = self.streamer_id;
        let streamer_name = self.device_name;
        let device_auth = crate::device_auth::DeviceAuthManager::default();
        let dispatcher = Arc::new(control_dispatcher::ControlDispatcher {
            registry: self.registry.clone(),
            tray: self.tray.clone(),
            audio: self.audio.clone(),
            microphone: microphone.clone(),
            notifier: self.notifier.clone(),
            streamer_id: streamer_id.clone(),
            streamer_name: streamer_name.clone(),
            pc_certificate_fingerprint: self.pc_certificate_fingerprint,
            is_broadcasting: self.is_broadcasting.clone(),
            authorizer: self.authorizer.clone(),
            device_auth: device_auth.clone(),
            trusted_devices: self.trusted_devices.clone(),
        });

        control_dispatcher::spawn_control_dispatcher(
            &mut set,
            self.inbound_control_rx,
            self.http_command_rx,
            dispatcher,
            self.registry.clone(),
        );

        let handler = Arc::new(command_handler::CommandHandler {
            is_broadcasting: self.is_broadcasting.clone(),
            streamer_id,
            streamer_name,
            registry: self.registry.clone(),
            tray: self.tray.clone(),
            audio: self.audio,
            microphone: microphone.clone(),
            notifier: self.notifier,
            authorizer: self.authorizer.clone(),
            trusted_devices: self.trusted_devices.clone(),
            device_auth,
        });

        let (engine_shutdown_tx, mut engine_shutdown_rx) = tokio::sync::oneshot::channel();
        command_handler::spawn_command_handler(
            &mut set,
            self.command_rx,
            handler,
            engine_shutdown_tx,
        );

        crate::tasks::updater::spawn_update_checker(&mut set, self.tray.clone());

        let ui_registry = self.registry.clone();
        let ui_broadcasting = self.is_broadcasting.clone();
        let ui_authorizer = self.authorizer.clone();
        let ui_trusted = self.trusted_devices.clone();
        let ui_ws = self.ws_connections.clone();
        let ui_identity = self.pc_identity.clone();
        let ui_proxy = self.event_loop_proxy.clone();
        let ui_microphone = microphone_arc.clone();
        let mut last_warning: Option<String> = None;
        let mut ui_ticker = tokio::time::interval(std::time::Duration::from_secs(1));
        ui_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = &mut engine_shutdown_rx => break,
                _ = ui_ticker.tick() => {
                    let snapshot = BackgroundEngine::build_snapshot(
                        &ui_registry,
                        &ui_broadcasting,
                        &ui_authorizer,
                        &ui_trusted,
                        &ui_ws,
                        &ui_identity,
                        ui_microphone.as_ref(),
                    );
                    if let Some(warning) = snapshot.virtual_output_warning.clone()
                        && last_warning.as_ref() != Some(&warning)
                    {
                        last_warning = Some(warning.clone());
                        let _ = ui_proxy.send_event(TrayEvent::VirtualOutputWarning(warning));
                    } else if snapshot.virtual_output_warning.is_none() {
                        last_warning = None;
                    }
                    let _ = ui_proxy.send_event(TrayEvent::StateSnapshot(snapshot));
                }
                completed = set.join_next() => {
                    match completed {
                        Some(Ok(())) => {}
                        Some(Err(error)) if error.is_cancelled() => {}
                        Some(Err(error)) => tracing::error!("Background task failed: {error}"),
                        None => break,
                    }
                }
            }
        }

        let _ = control_shutdown_tx.send(());
        // Wake the ADB tasks, then wait for the forwarding watchdog specifically:
        // it is the only task that creates adb.exe, and it must not see the
        // server disappear on the exit path and start a new one.
        let _ = self.adb_shutdown_tx.send(());
        stop_adb_watchdog(adb_watchdog).await;

        let graceful_drain = async {
            while let Some(result) = set.join_next().await {
                if let Err(error) = result
                    && !error.is_cancelled()
                {
                    tracing::error!("Background task failed during shutdown: {error}");
                }
            }
        };
        if tokio::time::timeout(std::time::Duration::from_secs(2), graceful_drain)
            .await
            .is_err()
        {
            set.abort_all();
            while set.join_next().await.is_some() {}
        }

        kill_adb_server().await;

        self.tray.notify_shutdown_complete();

        tracing::info!("Background engine has fully shut down");
    }
}

/// Wait for the ADB forwarding watchdog to observe the shutdown broadcast.
///
/// Aborts it if a stuck `adb` command is holding it, so process exit never
/// waits on the watchdog.
async fn stop_adb_watchdog(mut watchdog: tokio::task::JoinHandle<()>) {
    tokio::select! {
        _ = &mut watchdog => {}
        _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {
            tracing::warn!("ADB forwarding watchdog did not stop in time; aborting it");
            watchdog.abort();
        }
    }
}

fn friendly_bind_error(e: impl std::fmt::Display, port_name: &str) -> String {
    let e_str = e.to_string();
    if e_str.contains("Address already in use")
        || e_str.contains("10048")
        || e_str.contains("98")
        || e_str.contains("WSAEADDRINUSE")
    {
        format!(
            "{port_name} is already in use. Is GemaCast already running in the background? \
             Please check your system tray or Task Manager."
        )
    } else {
        format!("{port_name} failed: {e_str}")
    }
}
