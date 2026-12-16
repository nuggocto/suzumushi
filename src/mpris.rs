// SPDX-License-Identifier: Apache-2.0

//! Bounded MPRIS bridge for the active terminal session.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use zbus::connection;
use zbus::object_server::SignalEmitter;
use zbus::{ObjectPath, OwnedVariant, Variant};

use crate::app::{AppState, PlaybackStatus, RepeatMode};
use crate::errors::{AppError, AppResult};
use crate::input::AppAction;

const BUS_NAME: &str = "org.mpris.MediaPlayer2.suzumushi";
const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const TRACK_PATH_PREFIX: &str = "/io/github/nuggocto/suzumushi/track/";
const NO_TRACK_PATH: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";
pub(crate) const REQUEST_CAPACITY: usize = 32;
const BUS_MESSAGE_CAPACITY: NonZeroUsize = NonZeroUsize::new(8).unwrap();
const NAME_TAKEN: &str = "another player owns the MPRIS name";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const TEXT_MAX_BYTES: usize = 1_024;
const CAN_GO_NEXT: u8 = 1 << 0;
const CAN_GO_PREVIOUS: u8 = 1 << 1;
const CAN_PLAY: u8 = 1 << 2;
const CAN_PAUSE: u8 = 1 << 3;
const CAN_SEEK: u8 = 1 << 4;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MprisProjection {
    playback_status: PlaybackStatus,
    repeat: RepeatMode,
    shuffle: bool,
    volume_percent: u8,
    title: String,
    creator: String,
    track_token: Option<(u64, u64)>,
    position: Duration,
    duration: Option<Duration>,
    capabilities: u8,
    seek_revision: u64,
}

impl MprisProjection {
    #[must_use]
    pub(crate) fn from_app(app: &AppState) -> Self {
        let track_token = app.current_track_token();
        let (title, creator) = if track_token.is_some() {
            let (title, creator) = app.state_identity(TEXT_MAX_BYTES);
            (
                mpris_text(&title, TEXT_MAX_BYTES),
                mpris_text(&creator, TEXT_MAX_BYTES),
            )
        } else {
            (String::new(), String::new())
        };
        let active = matches!(
            app.playback_status(),
            PlaybackStatus::Playing | PlaybackStatus::Paused
        );
        let mut capabilities = 0;
        capabilities |= u8::from(app.can_go_next()) * CAN_GO_NEXT;
        capabilities |= u8::from(app.current_track_token().is_some()) * CAN_GO_PREVIOUS;
        capabilities |=
            u8::from(!app.queue().is_empty() || (active && track_token.is_some())) * CAN_PLAY;
        capabilities |= u8::from(track_token.is_some()) * CAN_PAUSE;
        capabilities |= u8::from(active) * CAN_SEEK;
        Self {
            playback_status: app.playback_status(),
            repeat: app.repeat,
            shuffle: app.shuffle_enabled(),
            // MPRIS defines Volume 0.0 as mute; the app keeps the unmuted level.
            volume_percent: if app.muted { 0 } else { app.volume_percent },
            title,
            creator,
            track_token,
            position: app.playback_position(),
            duration: app.playback_duration(),
            capabilities,
            seek_revision: app.seek_revision(),
        }
    }
}

/// Every app value that [`MprisProjection::from_app`] reads, as plain copies.
///
/// The terminal loop turns up to 60 times a second, while these change a few
/// times a second at most (the position moves every 250 ms). Comparing them
/// first skips rebuilding the title and creator strings and rescanning the
/// queue for `CanGoNext` on every frame. Title and creator follow the track
/// token, because the scan index is immutable during a session; navigation
/// follows the queue generation, track token, repeat mode, and shuffle order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ProjectionInputs {
    playback_status: PlaybackStatus,
    repeat: RepeatMode,
    shuffle: bool,
    volume_percent: u8,
    muted: bool,
    track_token: Option<(u64, u64)>,
    position: Duration,
    duration: Option<Duration>,
    seek_revision: u64,
    queue_generation: u64,
    shuffle_revision: u64,
}

impl ProjectionInputs {
    fn from_app(app: &AppState) -> Self {
        Self {
            playback_status: app.playback_status(),
            repeat: app.repeat,
            shuffle: app.shuffle_enabled(),
            volume_percent: app.volume_percent,
            muted: app.muted,
            track_token: app.current_track_token(),
            position: app.playback_position(),
            duration: app.playback_duration(),
            seek_revision: app.seek_revision(),
            queue_generation: app.queue_generation(),
            shuffle_revision: app.shuffle_revision(),
        }
    }
}

pub(crate) struct MprisRuntime {
    actions: Receiver<AppAction>,
    latest: Arc<Mutex<Option<MprisProjection>>>,
    published: Option<MprisProjection>,
    /// The inputs behind `published`, when it came from [`Self::publish_app`].
    published_inputs: Option<ProjectionInputs>,
    /// Wakes the worker after `latest` changes. Dropping it stops the worker.
    wake: Option<SyncSender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl MprisRuntime {
    /// Claims the player's session-bus name and starts its worker.
    ///
    /// When another Suzumushi already owns the name, this one takes an instance
    /// name, as the MPRIS specification describes for a second running player.
    pub(crate) fn start(initial: MprisProjection) -> AppResult<Self> {
        // zbus otherwise requests names with REPLACE_EXISTING, and a second
        // player would silently take the name from the first.
        let session = |name: String| {
            connection::Builder::session()
                .name(name)
                .allow_name_replacements(false)
                .replace_existing_names(false)
        };
        match Self::start_with(initial.clone(), session(BUS_NAME.to_owned())) {
            Err(AppError::Mpris(message)) if message == NAME_TAKEN => {
                let instance = format!("{BUS_NAME}.instance{}", std::process::id());
                Self::start_with(initial, session(instance))
            }
            result => result,
        }
    }

    fn start_with(
        initial: MprisProjection,
        builder: connection::Builder<'static>,
    ) -> AppResult<Self> {
        let (action_sender, actions) = mpsc::sync_channel(REQUEST_CAPACITY);
        let latest = Arc::new(Mutex::new(None));
        let worker_latest = Arc::clone(&latest);
        let (wake, wake_receiver) = mpsc::sync_channel(1);
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("suzumushi-mpris".into())
            .spawn(move || {
                worker_main(
                    builder,
                    initial,
                    action_sender,
                    &worker_latest,
                    &wake_receiver,
                    &ready_sender,
                );
            })
            .map_err(|error| AppError::Mpris(format!("cannot start worker: {error}")))?;
        match ready_receiver.recv() {
            Ok(Ok(())) => Ok(Self {
                actions,
                latest,
                published: None,
                published_inputs: None,
                wake: Some(wake),
                worker: Some(worker),
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(AppError::Mpris(error))
            }
            Err(_) => {
                let _ = worker.join();
                Err(AppError::Mpris("worker stopped during startup".into()))
            }
        }
    }

    /// Publishes the app's current projection, rebuilding it only when one of
    /// its inputs changed.
    pub(crate) fn publish_app(&mut self, app: &AppState) {
        let inputs = ProjectionInputs::from_app(app);
        if self.published_inputs == Some(inputs) {
            debug_assert_eq!(
                self.published.as_ref(),
                Some(&MprisProjection::from_app(app)),
                "ProjectionInputs must cover every value the projection reads"
            );
            return;
        }
        self.publish(MprisProjection::from_app(app));
        self.published_inputs = Some(inputs);
    }

    /// Hands the worker a new projection. An unchanged projection does nothing.
    pub(crate) fn publish(&mut self, projection: MprisProjection) {
        self.published_inputs = None;
        if self.published.as_ref() == Some(&projection) {
            return;
        }
        *self
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(projection.clone());
        self.published = Some(projection);
        if let Some(wake) = &self.wake {
            // A full channel already holds a wake-up the worker has not taken.
            let _ = wake.try_send(());
        }
    }

    pub(crate) fn try_action(&self) -> Option<AppAction> {
        self.actions.try_recv().ok()
    }

    pub(crate) fn shutdown(mut self) -> AppResult<()> {
        self.shutdown_inner()
    }

    fn shutdown_inner(&mut self) -> AppResult<()> {
        self.wake.take();
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        worker
            .join()
            .map_err(|_| AppError::Mpris("worker panicked during shutdown".into()))
    }
}

impl Drop for MprisRuntime {
    fn drop(&mut self) {
        let _ = self.shutdown_inner();
    }
}

fn worker_main(
    builder: connection::Builder<'static>,
    initial: MprisProjection,
    actions: SyncSender<AppAction>,
    latest: &Mutex<Option<MprisProjection>>,
    wake: &Receiver<()>,
    ready: &SyncSender<Result<(), String>>,
) {
    let state = Arc::new(RwLock::new(initial));
    let root = RootInterface {
        actions: actions.clone(),
    };
    let player = PlayerInterface {
        actions,
        state: Arc::clone(&state),
    };
    let builder = builder
        .max_queued(BUS_MESSAGE_CAPACITY)
        .serve_at(OBJECT_PATH, root)
        .serve_at(OBJECT_PATH, player);
    // zbus serves desktop requests on its own executor thread, so this thread
    // only needs to run while there is a new projection to announce.
    let connection = match zbus::block_on(connect_with_timeout(builder, CONNECT_TIMEOUT)) {
        Ok(connection) => connection,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if ready.send(Ok(())).is_err() {
        return;
    }

    // `recv` fails once the runtime drops its sender, after any queued wake-up.
    let mut stopping = false;
    while !stopping {
        stopping = wake.recv().is_err();
        let next = latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(next) = next else {
            continue;
        };
        let previous = match state.write() {
            Ok(mut current) => std::mem::replace(&mut *current, next.clone()),
            Err(_) => break,
        };
        if let Err(error) = zbus::block_on(emit_changes(&connection, &previous, &next)) {
            crate::logging::warn(format_args!("MPRIS property update failed: {error}"));
        }
    }
}

async fn connect_with_timeout(
    builder: connection::Builder<'_>,
    timeout: Duration,
) -> Result<zbus::Connection, String> {
    let runtime = zruntime::SharedRuntime::current()
        .map_err(|error| format!("cannot start session bus timer: {error}"))?;
    // Dropping the losing build future closes its socket and cancels setup.
    // The worker then returns its startup error and can be joined normally.
    match runtime.timeout(timeout, builder.build()).await {
        Ok(Ok(connection)) => Ok(connection),
        Ok(Err(zbus::Error::NameTaken)) => Err(NAME_TAKEN.to_owned()),
        Ok(Err(other)) => Err(other.to_string()),
        Err(_) => Err("session bus connection timed out".into()),
    }
}

struct RootInterface {
    actions: SyncSender<AppAction>,
}

#[allow(clippy::unused_self)]
#[zbus::interface(name = "org.mpris.MediaPlayer2", introspection_docs = false)]
impl RootInterface {
    fn raise(&self) {}

    fn quit(&self) -> zbus::fdo::Result<()> {
        enqueue(&self.actions, AppAction::Quit)
    }

    #[zbus(property(emits_changed_signal = "const"))]
    const fn can_quit(&self) -> bool {
        true
    }

    #[zbus(property(emits_changed_signal = "const"))]
    const fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property(emits_changed_signal = "const"))]
    const fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property(emits_changed_signal = "const"))]
    const fn identity(&self) -> &'static str {
        "Suzumushi"
    }

    #[zbus(property(emits_changed_signal = "const"))]
    const fn desktop_entry(&self) -> &'static str {
        ""
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    const fn fullscreen(&self) -> bool {
        false
    }

    #[zbus(property)]
    const fn set_fullscreen(&self, fullscreen: bool) {
        let _ = fullscreen;
    }

    #[zbus(property(emits_changed_signal = "const"))]
    const fn can_set_fullscreen(&self) -> bool {
        false
    }
}

struct PlayerInterface {
    actions: SyncSender<AppAction>,
    state: Arc<RwLock<MprisProjection>>,
}

impl PlayerInterface {
    fn with_state<T>(&self, read: impl FnOnce(&MprisProjection) -> T) -> zbus::fdo::Result<T> {
        self.state
            .read()
            .map(|state| read(&state))
            .map_err(|_| zbus::fdo::Error::Failed("player projection unavailable".into()))
    }

    fn enqueue_if(
        &self,
        allowed: impl FnOnce(&MprisProjection) -> bool,
        action: AppAction,
    ) -> zbus::fdo::Result<()> {
        if self.with_state(allowed)? {
            enqueue(&self.actions, action)
        } else {
            Ok(())
        }
    }
}

#[allow(clippy::unused_self)]
#[zbus::interface(name = "org.mpris.MediaPlayer2.Player", introspection_docs = false)]
impl PlayerInterface {
    fn next(&self) -> zbus::fdo::Result<()> {
        self.enqueue_if(|state| has_capability(state, CAN_GO_NEXT), AppAction::Next)
    }

    fn previous(&self) -> zbus::fdo::Result<()> {
        self.enqueue_if(
            |state| has_capability(state, CAN_GO_PREVIOUS),
            AppAction::Previous,
        )
    }

    fn pause(&self) -> zbus::fdo::Result<()> {
        self.enqueue_if(|state| has_capability(state, CAN_PAUSE), AppAction::Pause)
    }

    fn play_pause(&self) -> zbus::fdo::Result<()> {
        self.enqueue_if(
            |state| {
                has_capability(
                    state,
                    if state.playback_status == PlaybackStatus::Playing {
                        CAN_PAUSE
                    } else {
                        CAN_PLAY
                    },
                )
            },
            AppAction::PlayPause,
        )
    }

    fn stop(&self) -> zbus::fdo::Result<()> {
        enqueue(&self.actions, AppAction::Stop)
    }

    fn play(&self) -> zbus::fdo::Result<()> {
        self.enqueue_if(|state| has_capability(state, CAN_PLAY), AppAction::Play)
    }

    fn seek(&self, offset: i64) -> zbus::fdo::Result<()> {
        if offset == 0 {
            return Ok(());
        }
        self.enqueue_if(
            |state| has_capability(state, CAN_SEEK),
            AppAction::SeekRelative {
                forward: offset.is_positive(),
                distance: Duration::from_micros(offset.unsigned_abs()),
            },
        )
    }

    #[allow(clippy::needless_pass_by_value)]
    fn set_position(&self, track_id: ObjectPath<'_>, position: i64) -> zbus::fdo::Result<()> {
        let Some((playback_generation, queue_instance)) = parse_track_path(&track_id) else {
            return Ok(());
        };
        let Ok(position) = u64::try_from(position) else {
            return Ok(());
        };
        enqueue(
            &self.actions,
            AppAction::SeekAbsolute {
                playback_generation,
                queue_instance,
                position: Duration::from_micros(position),
            },
        )
    }

    fn open_uri(&self, uri: &str) -> zbus::fdo::Result<()> {
        let _ = uri;
        Err(zbus::fdo::Error::NotSupported(
            "Suzumushi plays only its scanned local library".into(),
        ))
    }

    #[zbus(property)]
    fn playback_status(&self) -> zbus::fdo::Result<&'static str> {
        self.with_state(|state| playback_status_label(state.playback_status))
    }

    // Setters for LoopStatus, Shuffle and Volume only queue requests. Disable
    // automatic getter echoes. emit_changes publishes the applied values.
    #[zbus(property(emits_changed_signal = "false"))]
    fn loop_status(&self) -> zbus::fdo::Result<&'static str> {
        self.with_state(|state| loop_status_label(state.repeat))
    }

    #[zbus(property)]
    fn set_loop_status(&self, value: &str) -> zbus::fdo::Result<()> {
        let action = match value {
            "None" => AppAction::RepeatOff,
            "Playlist" => AppAction::RepeatAll,
            "Track" => AppAction::RepeatOne,
            _ => {
                return Err(zbus::fdo::Error::InvalidArgs(
                    "LoopStatus must be None, Playlist, or Track".into(),
                ));
            }
        };
        enqueue(&self.actions, action)
    }

    #[zbus(property(emits_changed_signal = "const"))]
    const fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn set_rate(&self, value: f64) -> zbus::fdo::Result<()> {
        // MPRIS requires a Rate of 0.0 to act as Pause, even for fixed-rate players.
        if value == 0.0 {
            self.pause()
        } else if value.to_bits() == 1.0_f64.to_bits() {
            Ok(())
        } else {
            Err(zbus::fdo::Error::InvalidArgs(
                "Suzumushi supports only 1.0x playback".into(),
            ))
        }
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn shuffle(&self) -> zbus::fdo::Result<bool> {
        self.with_state(|state| state.shuffle)
    }

    #[zbus(property)]
    fn set_shuffle(&self, enabled: bool) -> zbus::fdo::Result<()> {
        enqueue(&self.actions, AppAction::SetShuffle(enabled))
    }

    #[zbus(property)]
    fn metadata(&self) -> zbus::fdo::Result<HashMap<String, OwnedVariant>> {
        self.with_state(metadata_from_projection)
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn volume(&self) -> zbus::fdo::Result<f64> {
        self.with_state(|state| f64::from(state.volume_percent) / 100.0)
    }

    #[zbus(property)]
    fn set_volume(&self, volume: f64) -> zbus::fdo::Result<()> {
        if !volume.is_finite() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "Volume must be a finite number".into(),
            ));
        }
        let scaled = volume.clamp(0.0, 1.0) * 100.0;
        // Finite input is clamped to 0..=100 before rounding and conversion.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let percent = scaled.round() as u8;
        enqueue(&self.actions, AppAction::SetVolume(percent))
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> zbus::fdo::Result<i64> {
        self.with_state(|state| duration_micros(state.position))
    }

    #[zbus(property(emits_changed_signal = "const"))]
    const fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property(emits_changed_signal = "const"))]
    const fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn can_go_next(&self) -> zbus::fdo::Result<bool> {
        self.with_state(|state| has_capability(state, CAN_GO_NEXT))
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> zbus::fdo::Result<bool> {
        self.with_state(|state| has_capability(state, CAN_GO_PREVIOUS))
    }

    #[zbus(property)]
    fn can_play(&self) -> zbus::fdo::Result<bool> {
        self.with_state(|state| has_capability(state, CAN_PLAY))
    }

    #[zbus(property)]
    fn can_pause(&self) -> zbus::fdo::Result<bool> {
        self.with_state(|state| has_capability(state, CAN_PAUSE))
    }

    #[zbus(property)]
    fn can_seek(&self) -> zbus::fdo::Result<bool> {
        self.with_state(|state| has_capability(state, CAN_SEEK))
    }

    #[zbus(property(emits_changed_signal = "const"))]
    const fn can_control(&self) -> bool {
        true
    }

    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;
}

async fn emit_changes(
    connection: &zbus::Connection,
    previous: &MprisProjection,
    current: &MprisProjection,
) -> zbus::Result<()> {
    let mut changed = HashMap::new();
    if previous.playback_status != current.playback_status {
        changed.insert(
            "PlaybackStatus",
            Variant::from(playback_status_label(current.playback_status)),
        );
    }
    if previous.repeat != current.repeat {
        changed.insert(
            "LoopStatus",
            Variant::from(loop_status_label(current.repeat)),
        );
    }
    if previous.shuffle != current.shuffle {
        changed.insert("Shuffle", Variant::from(current.shuffle));
    }
    if previous.volume_percent != current.volume_percent {
        changed.insert(
            "Volume",
            Variant::from(f64::from(current.volume_percent) / 100.0),
        );
    }
    if previous.track_token != current.track_token
        || previous.title != current.title
        || previous.creator != current.creator
        || previous.duration != current.duration
    {
        changed.insert("Metadata", Variant::from(metadata_from_projection(current)));
    }
    if has_capability(previous, CAN_GO_NEXT) != has_capability(current, CAN_GO_NEXT) {
        changed.insert(
            "CanGoNext",
            Variant::from(has_capability(current, CAN_GO_NEXT)),
        );
    }
    if has_capability(previous, CAN_GO_PREVIOUS) != has_capability(current, CAN_GO_PREVIOUS) {
        changed.insert(
            "CanGoPrevious",
            Variant::from(has_capability(current, CAN_GO_PREVIOUS)),
        );
    }
    if has_capability(previous, CAN_PLAY) != has_capability(current, CAN_PLAY) {
        changed.insert("CanPlay", Variant::from(has_capability(current, CAN_PLAY)));
    }
    if has_capability(previous, CAN_PAUSE) != has_capability(current, CAN_PAUSE) {
        changed.insert(
            "CanPause",
            Variant::from(has_capability(current, CAN_PAUSE)),
        );
    }
    if has_capability(previous, CAN_SEEK) != has_capability(current, CAN_SEEK) {
        changed.insert("CanSeek", Variant::from(has_capability(current, CAN_SEEK)));
    }
    if !changed.is_empty() {
        connection
            .emit_signal(
                None::<&str>,
                OBJECT_PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(PLAYER_INTERFACE, changed, Vec::<&str>::new()),
            )
            .await?;
    }
    if previous.track_token == current.track_token
        && previous.seek_revision != current.seek_revision
    {
        connection
            .emit_signal(
                None::<&str>,
                OBJECT_PATH,
                PLAYER_INTERFACE,
                "Seeked",
                &duration_micros(current.position),
            )
            .await?;
    }
    Ok(())
}

const fn playback_status_label(status: PlaybackStatus) -> &'static str {
    match status {
        PlaybackStatus::Playing => "Playing",
        PlaybackStatus::Paused => "Paused",
        PlaybackStatus::Stopped | PlaybackStatus::Loading | PlaybackStatus::Error => "Stopped",
    }
}

const fn loop_status_label(repeat: RepeatMode) -> &'static str {
    match repeat {
        RepeatMode::Off => "None",
        RepeatMode::All => "Playlist",
        RepeatMode::One => "Track",
    }
}

fn enqueue(sender: &SyncSender<AppAction>, action: AppAction) -> zbus::fdo::Result<()> {
    match sender.try_send(action) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(_)) => Err(zbus::fdo::Error::LimitsExceeded(
            "desktop-control queue is full".into(),
        )),
        Err(TrySendError::Disconnected(_)) => Err(zbus::fdo::Error::Failed(
            "terminal session is stopping".into(),
        )),
    }
}

const fn has_capability(projection: &MprisProjection, capability: u8) -> bool {
    projection.capabilities & capability != 0
}

fn metadata_from_projection(projection: &MprisProjection) -> HashMap<String, OwnedVariant> {
    let mut metadata = HashMap::new();
    let track_path = projection
        .track_token
        .map_or_else(|| NO_TRACK_PATH.to_owned(), track_path);
    if let Ok(path) = ObjectPath::try_from(track_path) {
        metadata.insert("mpris:trackid".into(), OwnedVariant::from(path));
    }
    let Some(_) = projection.track_token else {
        return metadata;
    };
    if let Ok(title) = OwnedVariant::try_from(Variant::from(projection.title.clone())) {
        metadata.insert("xesam:title".into(), title);
    }
    if !projection.creator.is_empty()
        && let Ok(artist) = OwnedVariant::try_from(Variant::from(vec![projection.creator.clone()]))
    {
        metadata.insert("xesam:artist".into(), artist);
    }
    if let Some(duration) = projection.duration {
        metadata.insert("mpris:length".into(), duration_micros(duration).into());
    }
    metadata
}

fn track_path((playback_generation, queue_instance): (u64, u64)) -> String {
    format!("{TRACK_PATH_PREFIX}g{playback_generation}/q{queue_instance}")
}

fn parse_track_path(path: &ObjectPath<'_>) -> Option<(u64, u64)> {
    let suffix = path.as_str().strip_prefix(TRACK_PATH_PREFIX)?;
    let (generation, instance) = suffix.split_once('/')?;
    if generation.is_empty()
        || instance.is_empty()
        || !generation.starts_with('g')
        || !instance.starts_with('q')
        || generation[1..].is_empty()
        || instance[1..].is_empty()
        || generation[1..].starts_with('0')
        || instance[1..].starts_with('0')
        || !generation[1..].bytes().all(|byte| byte.is_ascii_digit())
        || !instance[1..].bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some((generation[1..].parse().ok()?, instance[1..].parse().ok()?))
}

fn duration_micros(duration: Duration) -> i64 {
    i64::try_from(duration.as_micros()).unwrap_or(i64::MAX)
}

fn mpris_text(input: &str, max_bytes: usize) -> String {
    let mut output = String::new();
    let _ = output.try_reserve(input.len().min(max_bytes));
    for character in input.chars() {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        if output.len().saturating_add(character.len_utf8()) > max_bytes {
            break;
        }
        output.push(character);
    }
    output
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, RwLock, mpsc};
    use std::time::Duration;

    use zbus::{ObjectPath, OwnedObjectPath};

    use super::{
        CAN_GO_NEXT, CAN_GO_PREVIOUS, CAN_PAUSE, CAN_PLAY, CAN_SEEK, MprisProjection,
        PlayerInterface, REQUEST_CAPACITY, TEXT_MAX_BYTES, metadata_from_projection, mpris_text,
        parse_track_path, track_path,
    };
    use crate::app::{PlaybackStatus, RepeatMode};
    use crate::input::AppAction;

    fn projection() -> MprisProjection {
        MprisProjection {
            playback_status: PlaybackStatus::Playing,
            repeat: RepeatMode::Off,
            shuffle: false,
            volume_percent: 80,
            title: "Title".into(),
            creator: "Artist".into(),
            track_token: Some((7, 11)),
            position: Duration::from_secs(3),
            duration: Some(Duration::from_mins(1)),
            capabilities: CAN_GO_NEXT | CAN_GO_PREVIOUS | CAN_PLAY | CAN_PAUSE | CAN_SEEK,
            seek_revision: 0,
        }
    }

    #[test]
    fn desktop_next_updates_when_two_shuffle_actions_share_a_turn() {
        use crate::app::AppState;
        use crate::config::Config;
        use crate::scan::{ScanObserver, ScanOptions, scan_with_components};

        struct Observer;
        impl ScanObserver for Observer {}

        let root = tempfile::tempdir().expect("temporary library");
        let library = root.path().join("audio/library");
        std::fs::create_dir_all(&library).expect("create library");
        for file in ["first.mp3", "second.mp3"] {
            std::fs::write(
                library.join(file),
                include_bytes!("../tests/fixtures/audio/tone.mp3"),
            )
            .expect("write track");
        }
        let config = Config::default();
        let index = scan_with_components(
            root.path(),
            &config,
            1,
            ScanOptions {
                metadata_time_budget: Duration::ZERO,
                ..ScanOptions::default()
            },
            &mut crate::metadata::HelperMetadataReader,
            &mut Observer,
        )
        .expect("scan tracks");
        let mut app = AppState::new(&config, index);
        app.apply(AppAction::SetShuffle(true));
        assert!(app.apply(AppAction::Activate).is_some());
        app.apply(AppAction::MoveNext);
        app.apply(AppAction::Activate);
        assert!(app.apply(AppAction::Next).is_some());
        assert!(
            !app.can_go_next(),
            "at the end of the initial shuffle order"
        );

        let (_, actions) = mpsc::channel();
        let mut runtime = super::MprisRuntime {
            actions,
            latest: Arc::default(),
            published: None,
            published_inputs: None,
            wake: None,
            worker: None,
        };
        runtime.publish_app(&app);
        app.apply(AppAction::SetShuffle(false));
        app.apply(AppAction::SetShuffle(true));
        runtime.publish_app(&app);

        let published = runtime.published.as_ref().expect("desktop projection");
        assert!(super::has_capability(published, CAN_GO_NEXT));
    }

    #[test]
    fn stalled_bus_authentication_times_out_and_closes_the_connection() {
        let (client, mut server) = UnixStream::pair().expect("isolated bus socket");
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("test deadline");
        let worker = std::thread::spawn(move || {
            zbus::block_on(super::connect_with_timeout(
                zbus::connection::Builder::unix_stream(client),
                Duration::from_millis(100),
            ))
        });
        let mut request = Vec::new();
        server
            .read_to_end(&mut request)
            .expect("cancelled setup closes its socket");
        assert!(
            request.starts_with(b"\0AUTH"),
            "real authentication was attempted"
        );
        assert_eq!(
            worker
                .join()
                .expect("connection worker")
                .expect_err("stalled bus"),
            "session bus connection timed out"
        );
    }

    async fn exercise_desktop_connection(client: UnixStream) {
        use std::collections::HashMap;
        use std::future::poll_fn;
        use std::pin::Pin;

        use futures_core::Stream;
        use zbus::{MessageStream, OwnedVariant};

        let connection = zbus::connection::Builder::unix_stream(client)
            .p2p()
            .build()
            .await
            .expect("connect desktop client");
        let mut messages = MessageStream::from(&connection);
        let reply = connection
            .call_method(
                None::<&str>,
                super::OBJECT_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(super::PLAYER_INTERFACE, "Metadata"),
            )
            .await
            .expect("read metadata over D-Bus");
        let value: OwnedVariant = reply.body().deserialize().expect("metadata variant");
        let metadata: HashMap<String, OwnedVariant> =
            value.try_into().expect("metadata dictionary");
        assert_eq!(
            <&str>::try_from(&metadata["xesam:title"]).expect("title string"),
            "Title"
        );
        connection
            .call_method(
                None::<&str>,
                super::OBJECT_PATH,
                Some(super::PLAYER_INTERFACE),
                "Pause",
                &(),
            )
            .await
            .expect("pause over D-Bus while the worker has no updates");
        for (name, value) in [
            ("Volume", zbus::Variant::from(0.4)),
            ("Shuffle", zbus::Variant::from(true)),
            ("LoopStatus", zbus::Variant::from("Track")),
        ] {
            connection
                .call_method(
                    None::<&str>,
                    super::OBJECT_PATH,
                    Some("org.freedesktop.DBus.Properties"),
                    "Set",
                    &(super::PLAYER_INTERFACE, name, value),
                )
                .await
                .expect("set property over D-Bus");
        }

        let mut changed = false;
        let mut seeked = false;
        while !changed || !seeked {
            let message = poll_fn(|context| Pin::new(&mut messages).poll_next(context))
                .await
                .expect("signal stream")
                .expect("message");
            let header = message.header();
            match header.member().map(zbus::names::MemberName::as_str) {
                Some("PropertiesChanged") => {
                    let (interface, properties, _): (
                        String,
                        HashMap<String, OwnedVariant>,
                        Vec<String>,
                    ) = message.body().deserialize().expect("property signal");
                    assert_eq!(interface, super::PLAYER_INTERFACE);
                    assert!(!changed, "only one applied projection should be published");
                    assert_eq!(properties.get("Volume"), Some(&OwnedVariant::from(0.4)));
                    assert_eq!(properties.get("Shuffle"), Some(&OwnedVariant::from(true)));
                    assert_eq!(
                        <&str>::try_from(&properties["LoopStatus"]).unwrap(),
                        "Track"
                    );
                    changed = true;
                }
                Some("Seeked") => {
                    let position: i64 = message.body().deserialize().expect("seek signal");
                    assert_eq!(position, 9_000_000);
                    seeked = true;
                }
                _ => {}
            }
        }
    }

    #[test]
    fn live_connection_serves_idle_requests_and_publishes_state_changes() {
        let (server, client) = UnixStream::pair().expect("isolated desktop connection");
        let client = std::thread::spawn(move || {
            let runtime = zruntime::SharedRuntime::current().expect("shared runtime");
            runtime
                .block_on(
                    runtime.timeout(Duration::from_secs(5), exercise_desktop_connection(client)),
                )
                .expect("desktop connection stopped making progress");
        });
        let builder = zbus::connection::Builder::unix_stream(server)
            .server(zbus::Guid::generate())
            .p2p();
        let mut runtime =
            super::MprisRuntime::start_with(projection(), builder).expect("desktop worker");
        assert_eq!(
            runtime
                .actions
                .recv_timeout(Duration::from_secs(2))
                .expect("desktop action"),
            AppAction::Pause
        );
        assert_eq!(
            runtime
                .actions
                .recv_timeout(Duration::from_secs(2))
                .expect("volume action"),
            AppAction::SetVolume(40)
        );
        for action in [AppAction::SetShuffle(true), AppAction::RepeatOne] {
            assert_eq!(
                runtime
                    .actions
                    .recv_timeout(Duration::from_secs(2))
                    .expect("property action"),
                action
            );
        }
        let mut updated = projection();
        updated.shuffle = true;
        updated.repeat = RepeatMode::One;
        updated.volume_percent = 40;
        updated.position = Duration::from_secs(9);
        updated.seek_revision = 1;
        runtime.publish(updated);
        client.join().expect("desktop client");
        runtime.shutdown().expect("join desktop worker");
    }

    #[test]
    fn metadata_is_bounded_sanitized_and_contains_no_artwork() {
        let input = format!("bad\0line\n{}", "é".repeat(TEXT_MAX_BYTES));
        let safe = mpris_text(&input, TEXT_MAX_BYTES);
        assert!(safe.len() <= TEXT_MAX_BYTES);
        assert!(!safe.chars().any(char::is_control));
        assert!(safe.starts_with("bad line "));

        let mut state = projection();
        state.title = safe;
        let metadata = metadata_from_projection(&state);
        assert!(metadata.contains_key("mpris:trackid"));
        assert!(metadata.contains_key("mpris:length"));
        assert!(metadata.contains_key("xesam:title"));
        assert!(metadata.contains_key("xesam:artist"));
        assert!(!metadata.contains_key("mpris:artUrl"));
    }

    #[test]
    fn track_paths_round_trip_and_reject_lookalikes() {
        let path = track_path((u64::MAX, 42));
        let path = ObjectPath::try_from(path).expect("valid owned track path");
        assert_eq!(parse_track_path(&path), Some((u64::MAX, 42)));
        for invalid in [
            "/io/github/nuggocto/suzumushi/track/g1/q2/extra",
            "/io/github/nuggocto/suzumushi/track/g1/q_2",
            "/io/github/nuggocto/suzumushi/track/g01/notq2",
            "/org/mpris/MediaPlayer2/TrackList/NoTrack",
        ] {
            let path = OwnedObjectPath::try_from(invalid).expect("valid object path syntax");
            assert_eq!(parse_track_path(&path), None, "{invalid}");
        }
    }

    #[test]
    fn method_arguments_become_bounded_app_actions() {
        let (sender, receiver) = mpsc::sync_channel(REQUEST_CAPACITY);
        let player = PlayerInterface {
            actions: sender,
            state: Arc::new(RwLock::new(projection())),
        };

        player.seek(i64::MIN).expect("minimum offset is bounded");
        assert_eq!(
            receiver.recv().expect("seek action"),
            AppAction::SeekRelative {
                forward: false,
                distance: Duration::from_micros(i64::MIN.unsigned_abs()),
            }
        );
        player.set_volume(0.376).expect("finite volume");
        assert_eq!(
            receiver.recv().expect("volume action"),
            AppAction::SetVolume(38)
        );
        assert!(player.set_volume(f64::NAN).is_err());

        let path = ObjectPath::try_from(track_path((7, 11))).expect("valid track path");
        player
            .set_position(path.clone(), 4_500_000)
            .expect("valid absolute position");
        assert_eq!(
            receiver.recv().expect("absolute seek action"),
            AppAction::SeekAbsolute {
                playback_generation: 7,
                queue_instance: 11,
                position: Duration::from_millis(4_500),
            }
        );
        player
            .set_position(path, -1)
            .expect("negative position is ignored");
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn clearing_the_queue_keeps_controls_for_the_current_track() {
        use crate::app::{AppState, Focus};
        use crate::audio::{AudioEvent, AudioFormat};
        use crate::config::Config;
        use crate::model::{
            FileIdentity, MediaAsset, ScanCounters, ScanIndex, SearchFields, TrackEntry,
            TrackEntryId, TrackEntrySource, TrackTags,
        };

        let index = ScanIndex {
            generation: 1,
            complete: true,
            assets: vec![MediaAsset {
                tags: TrackTags::default(),
                file_identity: FileIdentity {
                    device: 1,
                    inode: 1,
                    size: 1,
                    modified_seconds: 0,
                    modified_nanoseconds: 0,
                },
            }],
            entries: vec![TrackEntry {
                id: TrackEntryId(1),
                asset_index: 0,
                display_path: "library/tone.wav".into(),
                source: TrackEntrySource::LibraryFile,
                search: SearchFields {
                    filename: "tone".into(),
                    relative_path: "library/tone.wav".into(),
                },
            }],
            playlists: Vec::new(),
            warnings: Vec::new(),
            counters: ScanCounters {
                encountered_entries: 2,
                ..ScanCounters::default()
            },
        };
        let mut app = AppState::new(&Config::default(), index);
        app.apply(AppAction::Activate)
            .expect("start selected track");
        app.audio_event(AudioEvent::Started {
            generation: 1,
            timeline_revision: 1,
            format: AudioFormat {
                sample_rate: 48_000,
                channels: 2,
            },
            duration: Some(Duration::from_mins(1)),
            position: Duration::ZERO,
        });
        app.focus = Focus::Queue;
        app.apply(AppAction::QueueClear);
        assert_eq!(app.queue(), []);

        let (sender, receiver) = mpsc::sync_channel(REQUEST_CAPACITY);
        let player = PlayerInterface {
            actions: sender,
            state: Arc::new(RwLock::new(MprisProjection::from_app(&app))),
        };
        assert!(player.can_pause().expect("pause capability"));
        player.play_pause().expect("pause current track");
        assert_eq!(
            receiver.try_recv().expect("toggle action"),
            AppAction::PlayPause
        );

        app.audio_event(AudioEvent::Paused { generation: 1 });
        *player.state.write().expect("projection") = MprisProjection::from_app(&app);
        assert!(player.can_play().expect("resume capability"));
        player.play().expect("resume current track");
        assert_eq!(receiver.try_recv().expect("play action"), AppAction::Play);

        app.apply(AppAction::Stop);
        app.audio_event(AudioEvent::Stopped { generation: 1 });
        *player.state.write().expect("projection") = MprisProjection::from_app(&app);
        assert!(!player.can_play().expect("empty stopped queue"));
    }

    #[test]
    fn saturated_request_lane_fails_without_blocking() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let player = PlayerInterface {
            actions: sender,
            state: Arc::new(RwLock::new(projection())),
        };
        player.play().expect("first request fits");
        assert!(player.play().is_err());
    }

    #[test]
    fn zero_rate_pauses_and_other_unsupported_rates_are_refused() {
        let (sender, receiver) = mpsc::sync_channel(REQUEST_CAPACITY);
        let player = PlayerInterface {
            actions: sender,
            state: Arc::new(RwLock::new(projection())),
        };

        player.set_rate(1.0).expect("the fixed rate is accepted");
        assert!(receiver.try_recv().is_err());
        player.set_rate(0.0).expect("zero rate acts as Pause");
        assert_eq!(receiver.try_recv().expect("pause action"), AppAction::Pause);
        assert!(player.set_rate(2.0).is_err());
        assert!(player.set_rate(f64::NAN).is_err());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn muting_publishes_zero_volume_and_keeps_the_stored_level() {
        use crate::app::AppState;
        use crate::config::Config;
        use crate::model::{ScanCounters, ScanIndex};

        let index = ScanIndex {
            generation: 1,
            complete: true,
            assets: Vec::new(),
            entries: Vec::new(),
            playlists: Vec::new(),
            warnings: Vec::new(),
            counters: ScanCounters::default(),
        };
        let mut app = AppState::new(&Config::default(), index);
        app.apply(AppAction::SetVolume(40));
        let audible = MprisProjection::from_app(&app);
        app.apply(AppAction::ToggleMute);
        let muted = MprisProjection::from_app(&app);

        assert_eq!(audible.volume_percent, 40);
        assert_eq!(muted.volume_percent, 0);
        assert_eq!(app.volume_percent, 40, "unmuting restores the stored level");
        assert_ne!(audible, muted, "muting must emit a Volume change");
    }
}
