use crate::traits::types::{MicrophoneSessionParams, MicrophoneSessionStatus, SessionInfo, SessionParams};
use async_trait::async_trait;
use gemacast_core::domain::types::JitterConfig;

/// A running phone microphone capture + Opus/UDP/ADB transmitter.
pub trait MicrophoneCaptureBackend: Send + Sync {
    fn stop(&self);
    fn set_muted(&self, muted: bool);
    fn is_muted(&self) -> bool;
    fn input_level(&self) -> f32;
    fn is_active(&self) -> bool;
}

/// Creates [`MicrophoneCaptureBackend`] instances from core capture config.
pub trait MicrophoneCaptureFactory: Send + Sync {
    fn start(
        &self,
        config: gemacast_core::stream::mic::MicrophoneCaptureConfig,
    ) -> Result<Box<dyn MicrophoneCaptureBackend>, String>;
}

/// Manages the lifecycle of audio playback sessions and WebSocket clients.
///
/// Encapsulates all `ActiveSession` state, `JoinHandle` tracking,
/// and shutdown signaling.
///
/// **Production**: [`crate::adapters::TokioSessionManager`]
/// **Tests**: [`crate::testing::mocks::MockSessionManager`]
#[async_trait]
pub trait SessionManager: Send + Sync {
    /// Tear down any existing session, then spawn a new audio player.
    async fn start_session(&self, params: SessionParams) -> Result<(), String>;

    /// Gracefully shut down the active session and WebSocket client.
    async fn stop_session(&self);

    /// Start or pause the active output stream.
    async fn set_playing(&self, playing: bool);

    /// Pause the audio output stream without tearing down the session.
    ///
    /// Pauses and flushes Oboe while keeping the network receive thread,
    /// heartbeat, and WebSocket alive.
    async fn pause_playback(&self) -> Result<(), String>;

    /// Resume the audio output stream after a pause.
    ///
    /// Restarts Oboe and resumes playback from a freshly reset jitter buffer.
    async fn resume_playback(&self) -> Result<(), String>;

    /// Reconcile the output stream with the system state.
    ///
    /// Rebuilds an Oboe stream the OS closed while the app was backgrounded
    /// and starts/stops it to match the current user and source-idle state.
    async fn refresh_playback(&self) -> Result<(), String>;

    /// Update the jitter configuration on the active session.
    async fn update_jitter_config(&self, config: JitterConfig);

    /// Get a snapshot of the active session's metadata.
    async fn session_info(&self) -> Option<SessionInfo>;

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }

    /// Update the stored bitrate on the active session.
    async fn update_bitrate(&self, bitrate: Option<i32>);

    /// Set the audio output volume as a linear multiplier (1.0 = unity gain).
    async fn set_volume(&self, linear: f32);

    /// Track a WebSocket client task. Aborts any previous WS task.
    async fn start_ws_client(&self, task: tokio::task::JoinHandle<()>);

    /// Abort the tracked WebSocket client task.
    async fn stop_ws_client(&self);

    /// Start phone microphone capture and keep the PC session alive.
    async fn start_microphone_session(&self, params: MicrophoneSessionParams) -> Result<(), String>;

    /// Stop phone microphone capture and its heartbeat task.
    async fn stop_microphone_session(&self);

    /// Mute or unmute the active microphone capture.
    async fn set_microphone_muted(&self, muted: bool) -> Result<(), String>;

    /// Snapshot of the active microphone session.
    async fn microphone_session_status(&self) -> MicrophoneSessionStatus;
}
