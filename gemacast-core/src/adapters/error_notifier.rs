//! Adapter: WebSocket-based error notification.
//!
//! Production implementation of [`ErrorNotifier`](crate::ports::error_notifier::ErrorNotifier)
//! that sends `WsEvent::Error` to connected players via the shared WebSocket
//! connection map.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::control::types::{StreamDirection, WsEvent};
use crate::domain::types::DeviceId;
use crate::ports::error_notifier::ErrorNotifier;

/// Type alias for the shared WebSocket connection map.
///
/// Maps `(DeviceId, StreamDirection)` → `mpsc::Sender<WsEvent>` for each active
/// WebSocket connection.
pub type WsConnectionMap = Arc<Mutex<HashMap<(DeviceId, StreamDirection), mpsc::Sender<WsEvent>>>>;

/// Notifies connected players about engine errors via WebSocket.
///
/// Uses `try_send` (non-blocking) to avoid stalling the engine's command loop
/// if a WebSocket consumer is slow. Dropped notifications are acceptable for
/// error messages — the player will detect the issue independently via
/// network timeout or heartbeat failure.
#[derive(Clone)]
pub struct WsErrorNotifier {
    ws_connections: WsConnectionMap,
}

impl WsErrorNotifier {
    pub fn new(ws_connections: WsConnectionMap) -> Self {
        Self { ws_connections }
    }

    /// Send an error to the active WebSocket connection for either direction,
    /// preferring the playback direction when both are present.
    pub fn notify_error_for_any_direction(&self, device_id: &DeviceId, message: String) {
        let ws_txs = {
            let connections = self.ws_connections.lock().unwrap();
            [
                connections
                    .get(&(device_id.clone(), StreamDirection::PcToPhone))
                    .cloned(),
                connections
                    .get(&(device_id.clone(), StreamDirection::PhoneToPc))
                    .cloned(),
            ]
        };

        let sent = ws_txs
            .iter()
            .flatten()
            .any(|tx| tx.try_send(WsEvent::Error { message: message.clone() }).is_ok());
        if !sent {
            tracing::debug!("[WsErrorNotifier] No active WebSocket for {device_id:?}");
        }
    }
}

impl ErrorNotifier for WsErrorNotifier {
    fn notify_error(&self, device_id: &DeviceId, message: String) {
        self.notify_error_for_any_direction(device_id, message);
    }
}
