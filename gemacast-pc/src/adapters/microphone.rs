use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use async_trait::async_trait;
use gemacast_core::control::SessionAuthorizer;
use gemacast_core::domain::types::DeviceId;
use gemacast_core::stream::mic::{MicrophoneManager, MicrophoneSessionSpec};
use tokio::sync::Mutex;

use crate::traits::{MicrophoneController, MicrophoneSessionParams};

/// Adapts the core reverse-audio session manager to the PC controller trait.
///
/// Binds the reverse UDP/TCP listeners lazily on the first authorized microphone
/// session so normal speaker-only usage never opens the microphone ports.
pub struct MicrophoneControllerAdapter {
    authorizer: SessionAuthorizer,
    is_broadcasting: Arc<AtomicBool>,
    manager: Mutex<Option<Arc<MicrophoneManager>>>,
}

impl MicrophoneControllerAdapter {
    pub fn new(authorizer: SessionAuthorizer, is_broadcasting: Arc<AtomicBool>) -> Self {
        Self {
            authorizer,
            is_broadcasting,
            manager: Mutex::new(None),
        }
    }
}

#[async_trait]
impl MicrophoneController for MicrophoneControllerAdapter {
    async fn start(&self, params: MicrophoneSessionParams) -> Result<(), String> {
        let mut guard = self.manager.lock().await;
        if guard.is_none() {
            let manager = MicrophoneManager::new(
                self.authorizer.clone(),
                self.is_broadcasting.clone(),
            )
            .await?;
            *guard = Some(manager);
        }
        if let Some(manager) = guard.as_ref() {
            manager
                .start_session(MicrophoneSessionSpec {
                    device_id: params.device_id,
                    mode: params.mode,
                    remote_addr: params.remote_addr,
                    session_token: params.session_token,
                    session_generation: params.session_generation,
                })
                .await
        } else {
            Err("microphone manager is unavailable".to_string())
        }
    }

    async fn stop(&self, device_id: &DeviceId) -> Result<(), String> {
        let guard = self.manager.lock().await;
        match guard.as_ref() {
            Some(manager) => manager.stop_session(device_id).await,
            None => Ok(()),
        }
    }

    async fn stop_all(&self) -> Result<(), String> {
        let guard = self.manager.lock().await;
        match guard.as_ref() {
            Some(manager) => manager.stop_all().await,
            None => Ok(()),
        }
    }

    fn is_active(&self, device_id: &DeviceId) -> bool {
        self.manager
            .try_lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|m| m.is_active(device_id)))
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn uninitialized_adapter_is_inactive_and_stop_is_noop() {
        let adapter = MicrophoneControllerAdapter::new(
            SessionAuthorizer::default(),
            Arc::new(AtomicBool::new(true)),
        );
        let device_id = DeviceId("phone-1".into());
        assert!(!adapter.is_active(&device_id));
        adapter.stop(&device_id).await.unwrap();
        adapter.stop_all().await.unwrap();
    }
}
