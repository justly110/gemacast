#[cfg(target_os = "windows")]
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use async_trait::async_trait;
use gemacast_core::control::SessionAuthorizer;
use gemacast_core::domain::types::DeviceId;
use gemacast_core::stream::mic::{MicrophoneManager, MicrophoneSessionSpec};
use tokio::sync::Mutex;

#[cfg(target_os = "windows")]
use gemacast_core::adapters::output_volume::default_output::{
    DefaultOutputGuard, isolate_default_output, virtual_output_warning,
};

use crate::traits::{MicrophoneController, MicrophoneSessionParams};

/// Adapts the core reverse-audio session manager to the PC controller trait.
///
/// Binds the reverse UDP/TCP listeners lazily on the first authorized microphone
/// session so normal speaker-only usage never opens the microphone ports.
pub struct MicrophoneControllerAdapter {
    authorizer: SessionAuthorizer,
    is_broadcasting: Arc<AtomicBool>,
    manager: Mutex<Option<Arc<MicrophoneManager>>>,
    #[cfg(target_os = "windows")]
    output_guards: Mutex<HashMap<DeviceId, DefaultOutputGuard>>,
    failure_tx: tokio::sync::mpsc::UnboundedSender<(DeviceId, String)>,
}

impl MicrophoneControllerAdapter {
    pub fn new(
        authorizer: SessionAuthorizer,
        is_broadcasting: Arc<AtomicBool>,
    ) -> (Self, tokio::sync::mpsc::UnboundedReceiver<(DeviceId, String)>) {
        let (failure_tx, failure_rx) = tokio::sync::mpsc::unbounded_channel();
        (
            Self {
                authorizer,
                is_broadcasting,
                manager: Mutex::new(None),
                #[cfg(target_os = "windows")]
                output_guards: Mutex::new(HashMap::new()),
                failure_tx,
            },
            failure_rx,
        )
    }

    #[cfg(target_os = "windows")]
    fn begin_output_isolation(&self, device_id: &DeviceId) -> Result<(), String> {
        if !crate::config::load_config().isolate_microphone_output {
            return Ok(());
        }
        let mut guard = isolate_default_output().map_err(|error| {
            if error.contains("CABLE Input")
                || error.contains("BlackHole")
                || error.contains("Gemacast Mic")
            {
                virtual_output_warning(&error)
            } else {
                error
            }
        })?;
        if guard.switched() {
            if let Ok(mut guards) = self.output_guards.try_lock() {
                guards.insert(device_id.clone(), guard);
                Ok(())
            } else {
                // Drop the guard immediately to restore the original default
                // output instead of leaking a switched system setting.
                let _ = guard.restore();
                Err("麦克风会话状态正在变更，请重试".to_string())
            }
        } else {
            // Not a virtual cable: no system setting was changed.
            let _ = guard.restore();
            Ok(())
        }
    }

    #[cfg(target_os = "windows")]
    async fn end_output_isolation(&self, device_id: &DeviceId) {
        if let Ok(mut guards) = self.output_guards.lock().await
            && let Some(mut guard) = guards.remove(device_id)
        {
            let _ = guard.restore();
        }
    }

    #[cfg(target_os = "windows")]
    async fn clear_output_isolation(&self) {
        if let Ok(mut guards) = self.output_guards.lock().await {
            guards.clear();
        }
    }
}

#[async_trait]
impl MicrophoneController for MicrophoneControllerAdapter {
    async fn start(&self, params: MicrophoneSessionParams) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        self.begin_output_isolation(&params.device_id)?;

        let mut guard = self.manager.lock().await;
        if guard.is_none() {
            let manager = MicrophoneManager::with_bind_addrs_and_failure_tx(
                self.authorizer.clone(),
                self.is_broadcasting.clone(),
                std::net::SocketAddr::from(([0, 0, 0, 0], gemacast_core::network::Ports::MIC_AUDIO_UDP)),
                std::net::SocketAddr::from(([127, 0, 0, 1], gemacast_core::network::Ports::ADB_MIC_AUDIO_TCP)),
                std::sync::Arc::new(gemacast_core::stream::mic::PlatformMicSinkFactory),
                Some(self.failure_tx.clone()),
            )
            .await?;
            *guard = Some(manager);
        }
        let result = if let Some(manager) = guard.as_ref() {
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
        };
        drop(guard);

        if result.is_err() {
            #[cfg(target_os = "windows")]
            self.end_output_isolation(&params.device_id).await;
        }
        result
    }

    async fn stop(&self, device_id: &DeviceId) -> Result<(), String> {
        let result = {
            let guard = self.manager.lock().await;
            match guard.as_ref() {
                Some(manager) => manager.stop_session(device_id).await,
                None => Ok(()),
            }
        };
        #[cfg(target_os = "windows")]
        self.end_output_isolation(device_id).await;
        result
    }

    async fn stop_all(&self) -> Result<(), String> {
        let result = {
            let guard = self.manager.lock().await;
            match guard.as_ref() {
                Some(manager) => manager.stop_all().await,
                None => Ok(()),
            }
        };
        #[cfg(target_os = "windows")]
        self.clear_output_isolation().await;
        result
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
        let (adapter, _failure_rx) = MicrophoneControllerAdapter::new(
            SessionAuthorizer::default(),
            Arc::new(AtomicBool::new(true)),
        );
        let device_id = DeviceId("phone-1".into());
        assert!(!adapter.is_active(&device_id));
        adapter.stop(&device_id).await.unwrap();
        adapter.stop_all().await.unwrap();
    }
}
