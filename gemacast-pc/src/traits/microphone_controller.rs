use async_trait::async_trait;
use gemacast_core::control::SessionGeneration;
use gemacast_core::domain::types::{ConnectionMode, DeviceId};
use std::net::SocketAddr;

/// Authenticated parameters for one reverse (phone -> PC) audio session.
#[derive(Debug, Clone)]
pub struct MicrophoneSessionParams {
    pub device_id: DeviceId,
    pub mode: ConnectionMode,
    pub remote_addr: SocketAddr,
    pub session_token: String,
    pub session_generation: SessionGeneration,
}

/// Starts and stops PC-side microphone receivers and their virtual mic sink.
#[async_trait]
pub trait MicrophoneController: Send + Sync {
    async fn start(&self, params: MicrophoneSessionParams) -> Result<(), String>;

    async fn stop(&self, device_id: &DeviceId) -> Result<(), String>;

    async fn stop_all(&self) -> Result<(), String>;

    fn is_active(&self, device_id: &DeviceId) -> bool;
}
