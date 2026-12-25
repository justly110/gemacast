//! Events and commands exchanged between the tray UI and the background engine.
//!
//! - [`TrayEvent`]: Sent *from* background tasks *to* the tray event loop.
//! - [`AppCommand`]: Sent *from* the tray UI *to* the background engine.

use gemacast_core::domain::types::{DeviceId, TransportType};
use std::net::SocketAddr;

/// Snapshot of PC-side runtime state shown in the settings/status window.
#[derive(Debug, Clone, Default)]
pub struct PcUiState {
    pub version: String,
    pub is_broadcasting: bool,
    pub pc_device_id: String,
    pub pc_certificate_fingerprint: String,
    pub local_ip: Option<String>,
    pub pc_output_volume: Option<f32>,
    pub default_output_name: Option<String>,
    pub default_output_is_virtual: bool,
    pub virtual_output_warning: Option<String>,
    pub devices: Vec<DeviceUiState>,
    pub trusted_devices: Vec<TrustedDeviceUiState>,
    pub update_status: String,
}

#[derive(Debug, Clone)]
pub struct DeviceUiState {
    pub device_id: String,
    pub name: String,
    pub addr: String,
    pub transport: String,
    pub playback_active: bool,
    pub microphone_active: bool,
    pub ws_connected: bool,
}

#[derive(Debug, Clone)]
pub struct TrustedDeviceUiState {
    pub device_id: String,
    pub name: String,
    pub key_fingerprint: String,
}

/// Events sent to the tray UI from background tasks.
///
/// These drive the system tray menu, the status/settings window, and dialogs.
pub enum TrayEvent {
    /// A first-time LAN player is waiting for local approval.
    ConnectionApproval {
        request_id: String,
        name: String,
        addr: SocketAddr,
        key_fingerprint: String,
        pairing_code: String,
        replaces_existing_identity: bool,
        response_tx: tokio::sync::oneshot::Sender<bool>,
    },
    /// A native approval dialog completed without blocking Tao's event loop.
    ConnectionApprovalResult {
        response_tx: tokio::sync::oneshot::Sender<bool>,
        approved: bool,
    },
    /// A new version has been downloaded and is ready to install.
    UpdateReady {
        version: String,
        installer_path: std::path::PathBuf,
    },
    /// An update check or download failed.
    UpdateFailed(String),
    /// A manual update check is in progress.
    UpdateChecking,
    /// The app is already up to date (response to a manual check).
    UpdateUpToDate,
    /// Timer-driven: remove any temporary update status item from the tray.
    ClearUpdateStatus,
    /// A new device connected or an existing device changed its IP.
    DiscoveredDevice {
        device_id: DeviceId,
        name: String,
        addr: SocketAddr,
        transport: Option<TransportType>,
    },
    /// A device disconnected or was evicted by the watchdog.
    DeviceLost {
        device_id: DeviceId,
        #[allow(dead_code)]
        addr: SocketAddr,
    },
    /// An unrecoverable error occurred in the background engine.
    FatalError(String),
    /// A Linux firewall looks like it is blocking discovery and streaming.
    FirewallWarning(String),
    /// The OS or user requested a process shutdown (e.g. Ctrl+C).
    ShutdownRequested,
    /// The background engine has finished tearing down resources.
    ShutdownComplete,
    /// Periodic snapshot for the status/settings window.
    StateSnapshot(PcUiState),
    /// The virtual default output warning needs to be shown to the user.
    VirtualOutputWarning(String),
}

/// Commands sent from the tray UI to the background engine.
///
/// Processed by the [`CommandHandler`](crate::tasks::command_handler::CommandHandler).
#[derive(Debug, Clone)]
pub enum AppCommand {
    /// Disconnect a specific device and stop streaming to it.
    KickDevice(DeviceId),
    /// Gracefully shut down all streams and disconnect all devices.
    StopAllStreams,
    /// Begin broadcasting presence and accepting connections.
    StartBroadcasting,
    /// Stop broadcasting and unsubscribe all devices from audio.
    StopBroadcasting,
    /// Trigger a complete shutdown of the background engine.
    ExitApp,
    /// Manually trigger an update check from the tray menu.
    CheckForUpdates,
    /// Forget a trusted phone identity.
    ForgetTrustedDevice(DeviceId),
    /// Set the microphone output isolation preference.
    SetIsolateMicrophoneOutput(bool),
    /// Set the virtual default output warning preference.
    SetWarnVirtualDefaultOutput(bool),
    /// Set the update proxy string.
    SetUpdateProxy(String),
    /// Set launch-on-startup preference.
    SetLaunchOnStartup(bool),
    /// Request a fresh state snapshot.
    RequestStateSnapshot,
}
