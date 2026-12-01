//! Linux desktop media integration.
//!
//! MPRIS is the Wayland/KDE/GNOME equivalent of SMTC. The host-facing shape
//! matches the Windows controller so the window layer stays platform-neutral.
//! The D-Bus service is attached in `mpris.rs`; this module owns the command
//! queue and the pure transport mapping.

use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError, TrySendError};

use crate::media_keys::MediaCommand;
use crate::mini_player::TransportState;

pub const COMMAND_CAPACITY: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackStatus {
    Closed,
    Playing,
    Paused,
    Stopped,
}

impl PlaybackStatus {
    pub fn from_transport(state: &TransportState) -> Self {
        if state.current_track.is_none() {
            Self::Closed
        } else if state.playing {
            Self::Playing
        } else {
            Self::Paused
        }
    }
}

#[derive(Debug)]
pub struct CommandQueue {
    tx: SyncSender<MediaCommand>,
    rx: Receiver<MediaCommand>,
}

impl CommandQueue {
    pub fn new(capacity: usize) -> Self {
        let (tx, rx) = sync_channel(capacity.max(1));
        Self { tx, rx }
    }

    pub fn sender(&self) -> SyncSender<MediaCommand> {
        self.tx.clone()
    }

    pub fn try_send(&self, command: MediaCommand) -> Result<(), TrySendError<MediaCommand>> {
        self.tx.try_send(command)
    }

    pub fn try_recv(&self) -> Result<MediaCommand, TryRecvError> {
        self.rx.try_recv()
    }

    pub fn receiver(&self) -> &Receiver<MediaCommand> {
        &self.rx
    }
}

/// Placeholder controller for the host; MPRIS delivery is wired through the
/// shared command queue.
pub struct Smtc {
    queue: CommandQueue,
}

impl Smtc {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            queue: CommandQueue::new(COMMAND_CAPACITY),
        })
    }

    pub fn commands(&self) -> &Receiver<MediaCommand> {
        self.queue.receiver()
    }

    pub fn try_recv_command(&self) -> Result<MediaCommand, TryRecvError> {
        self.queue.try_recv()
    }

    pub fn is_shutdown(&self) -> bool {
        false
    }

    pub fn set_metadata(&self, _: &str, _: &str, _: &str) {}

    pub fn set_status(&self, _: PlaybackStatus) {}

    pub fn set_timeline(&self, _: f64, _: f64) {}

    pub fn update_transport(&self, _: &TransportState, _: &str, _: &str) {}

    pub fn shutdown(&self) {}
}
