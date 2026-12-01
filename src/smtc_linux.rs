//! Linux desktop media integration.
//!
//! MPRIS is the Wayland/KDE/GNOME equivalent of SMTC. The host-facing shape
//! matches the Windows controller: a bounded command queue plus metadata,
//! status and timeline updates. The D-Bus service runs on its own thread so a
//! missing session bus or a slow player never blocks the UI.

use std::sync::mpsc::{sync_channel, Receiver, Sender, SyncSender, TryRecvError, TrySendError};
use std::time::Duration;

use mpris_server::{Metadata, PlaybackStatus as MprisStatus, Player, Time, Volume};

use crate::media_keys::MediaCommand;
use crate::mini_player::TransportState;

pub const COMMAND_CAPACITY: usize = 16;
const UPDATE_INTERVAL: Duration = Duration::from_millis(250);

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

    fn to_mpris(self) -> MprisStatus {
        match self {
            Self::Playing => MprisStatus::Playing,
            Self::Paused => MprisStatus::Paused,
            Self::Closed | Self::Stopped => MprisStatus::Stopped,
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

enum Update {
    Metadata {
        title: String,
        artist: String,
        album: String,
        length: f64,
    },
    Status(PlaybackStatus),
    Timeline(f64),
    Volume(f32),
    Shutdown,
}

/// MPRIS service handle for the host. Drop stops the D-Bus thread.
pub struct Smtc {
    queue: CommandQueue,
    updates: Sender<Update>,
}

impl Smtc {
    pub fn new() -> Result<Self, String> {
        let queue = CommandQueue::new(COMMAND_CAPACITY);
        let commands = queue.sender();
        let (updates, update_rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("nova-mpris".to_owned())
            .spawn(move || {
                if let Err(error) = run_service(commands, update_rx) {
                    crate::diag::warn(format_args!("MPRIS unavailable: {error}"));
                }
            })
            .map_err(|error| format!("start MPRIS thread: {error}"))?;
        Ok(Self { queue, updates })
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

    pub fn set_metadata(&self, title: &str, artist: &str, album: &str) {
        self.send(Update::Metadata {
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: album.to_owned(),
            length: 0.0,
        });
    }

    pub fn set_status(&self, status: PlaybackStatus) {
        self.send(Update::Status(status));
    }

    pub fn set_timeline(&self, position_secs: f64, _duration_secs: f64) {
        self.send(Update::Timeline(position_secs));
    }

    pub fn update_transport(&self, state: &TransportState, artist: &str, album: &str) {
        self.send(Update::Metadata {
            title: state.title.clone(),
            artist: artist.to_owned(),
            album: album.to_owned(),
            length: state.duration_secs,
        });
        self.send(Update::Status(PlaybackStatus::from_transport(state)));
        self.send(Update::Timeline(state.position_secs));
        self.send(Update::Volume(state.volume));
    }

    pub fn shutdown(&self) {
        self.send(Update::Shutdown);
    }

    fn send(&self, update: Update) {
        let _ = self.updates.send(update);
    }
}

impl Drop for Smtc {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_service(
    commands: SyncSender<MediaCommand>,
    updates: Receiver<Update>,
) -> Result<(), String> {
    async_io::block_on(async move {
        let player = Player::builder("nova-player")
            .identity("Nova Player")
            .desktop_entry("nova-player")
            .supported_uri_schemes(["file", "http", "https", "magnet"])
            .supported_mime_types([
                "video/mp4",
                "video/x-matroska",
                "video/webm",
                "audio/mpeg",
                "audio/flac",
                "audio/ogg",
            ])
            .can_play(true)
            .can_pause(true)
            .can_seek(true)
            .can_go_next(true)
            .can_go_previous(true)
            .build()
            .await
            .map_err(|error| error.to_string())?;

        let tx = commands.clone();
        player.connect_play_pause(move |_| {
            let _ = tx.try_send(MediaCommand::PlayPause);
        });
        let tx = commands.clone();
        player.connect_play(move |_| {
            let _ = tx.try_send(MediaCommand::PlayPause);
        });
        let tx = commands.clone();
        player.connect_pause(move |_| {
            let _ = tx.try_send(MediaCommand::PlayPause);
        });
        let tx = commands.clone();
        player.connect_stop(move |_| {
            let _ = tx.try_send(MediaCommand::Stop);
        });
        let tx = commands.clone();
        player.connect_next(move |_| {
            let _ = tx.try_send(MediaCommand::Next);
        });
        let tx = commands.clone();
        player.connect_previous(move |_| {
            let _ = tx.try_send(MediaCommand::Previous);
        });
        let tx = commands;
        player.connect_seek(move |_, offset: Time| {
            let command = if offset.as_micros() < 0 {
                MediaCommand::SeekBack
            } else {
                MediaCommand::SeekForward
            };
            let _ = tx.try_send(command);
        });

        let run = player.run();
        let pump = update_loop(&player, updates);
        futures_lite::future::race(run, pump).await;
        Ok(())
    })
}

async fn update_loop(player: &Player, updates: Receiver<Update>) {
    let mut timer = async_io::Timer::interval(UPDATE_INTERVAL);
    loop {
        timer.tick().await;
        loop {
            match updates.try_recv() {
                Ok(Update::Metadata {
                    title,
                    artist,
                    album,
                    length,
                }) => {
                    if title.is_empty() && artist.is_empty() && album.is_empty() && length <= 0.0 {
                        continue;
                    }
                    let mut builder = Metadata::builder();
                    if !title.is_empty() {
                        builder = builder.title(title);
                    }
                    if !artist.is_empty() {
                        builder = builder.artist([artist]);
                    }
                    if !album.is_empty() {
                        builder = builder.album(album);
                    }
                    if length > 0.0 && length.is_finite() {
                        builder = builder
                            .length(Time::from_micros((length * 1_000_000.0).round() as i64));
                    }
                    let _ = player.set_metadata(builder.build()).await;
                }
                Ok(Update::Status(status)) => {
                    let _ = player.set_playback_status(status.to_mpris()).await;
                }
                Ok(Update::Timeline(position)) => {
                    if position.is_finite() && position >= 0.0 {
                        player.set_position(Time::from_micros(
                            (position * 1_000_000.0).round() as i64
                        ));
                    }
                }
                Ok(Update::Volume(volume)) => {
                    let _ = player.set_volume(volume as Volume).await;
                }
                Ok(Update::Shutdown) | Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => break,
            }
        }
    }
}
