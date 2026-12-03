// SPDX-License-Identifier: Apache-2.0

//! Owned decoding, output, and playback worker.

mod decoder;
mod file;
mod output;
mod spectrum;

use std::fs::File;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::errors::{AppError, AppResult};

pub(crate) use decoder::{StackedId3Footer, id3_mp3_prefix};
pub(crate) use file::open_verified_media;
use spectrum::SpectrumLane;
pub(crate) use spectrum::{AudioSpectrum, SPECTRUM_BANDS};

/// Runs the isolated decoder entry point selected by the hidden CLI command.
#[must_use]
pub fn decoder_helper_main(position_micros: u64) -> i32 {
    decoder::helper_main(position_micros)
}

/// Exercises the bounded decoder adapter for fuzzing.
pub fn fuzz_decode(input: &[u8]) {
    decoder::fuzz_decode(input);
}

const COMMAND_CAPACITY: usize = 32;
const WORKER_POLL: Duration = Duration::from_millis(5);
/// A paused track only needs the worker for a seek or a deferred backend pause,
/// so it checks in at the terminal's frame rate instead of `WORKER_POLL`.
const PAUSED_POLL: Duration = Duration::from_millis(100);
const POSITION_INTERVAL: Duration = Duration::from_millis(250);
/// A seek arriving this soon after a restart waits for the seeks to stop. A held
/// key then restarts the decoder and output once, at its final position, instead
/// of on every key repeat.
const SEEK_SETTLE: Duration = Duration::from_millis(150);

/// Match the decoder protocol's whole-microsecond position representation.
pub(crate) fn decoder_position(position: Duration) -> Duration {
    Duration::from_micros(u64::try_from(position.as_micros()).unwrap_or(u64::MAX))
}

/// Counters that can be read without touching the audio callback's control path.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct AudioDiagnostics {
    pub(crate) underrun_samples: u64,
    pub(crate) xruns: u64,
    pub(crate) realtime_denied: u64,
    pub(crate) device_changes: u64,
}

/// The counters behind [`AudioDiagnostics`], written by the audio callback and
/// the CPAL error callback, and read by the terminal loop.
///
/// These accumulate for the whole life of the runtime and must never be reset
/// when a stream is prepared, unlike the per-stream `consumed`, `written_samples`
/// and `failure` cells that sit beside them in `CpalOutput`. The terminal reports
/// them as deltas against its own last snapshot, so zeroing one here would make
/// that snapshot larger than the counter it is subtracted from.
#[derive(Default)]
pub(crate) struct AudioMetrics {
    pub(crate) underrun_samples: AtomicU64,
    pub(crate) xruns: AtomicU64,
    pub(crate) realtime_denied: AtomicU64,
    pub(crate) device_changes: AtomicU64,
}

impl AudioMetrics {
    fn snapshot(&self) -> AudioDiagnostics {
        AudioDiagnostics {
            underrun_samples: self.underrun_samples.load(Ordering::Relaxed),
            xruns: self.xruns.load(Ordering::Relaxed),
            realtime_denied: self.realtime_denied.load(Ordering::Relaxed),
            device_changes: self.device_changes.load(Ordering::Relaxed),
        }
    }
}

/// One decoded PCM format accepted by the current pipeline.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

/// App-owned playback settings applied to each newly opened track.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaybackSettings {
    pub volume_percent: u8,
    pub muted: bool,
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        Self {
            volume_percent: 100,
            muted: false,
        }
    }
}

/// Latest coalesced source position for one playback generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPosition {
    pub generation: u64,
    pub timeline_revision: u64,
    pub position: Duration,
    pub duration: Option<Duration>,
}

/// Reliable commands sent by the app-owned terminal loop.
#[derive(Debug)]
pub enum AudioCommand {
    Play {
        generation: u64,
        file: File,
        position: Duration,
        settings: PlaybackSettings,
        paused: bool,
    },
    /// Supersedes previous playback even when opening the replacement failed.
    LoadFailed {
        generation: u64,
        message: String,
    },
    Pause {
        generation: u64,
    },
    Resume {
        generation: u64,
    },
    Stop {
        generation: u64,
    },
    SetGain {
        generation: u64,
        volume_percent: u8,
        muted: bool,
    },
    Seek {
        generation: u64,
        position: Duration,
    },
    Shutdown,
}

/// Reliable state changes returned to the app-owned terminal loop.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioEvent {
    Started {
        generation: u64,
        timeline_revision: u64,
        format: AudioFormat,
        duration: Option<Duration>,
        position: Duration,
    },
    Paused {
        generation: u64,
    },
    Resumed {
        generation: u64,
    },
    Stopped {
        generation: u64,
    },
    Seeked {
        generation: u64,
        timeline_revision: u64,
        position: Duration,
    },
    Finished {
        generation: u64,
    },
    Failed {
        generation: u64,
        message: String,
    },
}

/// Owns the audio worker and awaits it on every shutdown path.
pub struct AudioRuntime {
    commands: Option<SyncSender<AudioCommand>>,
    seeks: Arc<SeekLane>,
    events: Receiver<AudioEvent>,
    positions: Arc<PositionLane>,
    spectrum: Arc<SpectrumLane>,
    metrics: Arc<AudioMetrics>,
    worker: Option<JoinHandle<AppResult<()>>>,
}

impl AudioRuntime {
    /// Starts the idle worker without opening an audio device.
    ///
    /// # Errors
    ///
    /// Returns an audio error when the owned worker thread cannot start.
    pub fn start() -> AppResult<Self> {
        let (command_tx, command_rx) = sync_channel(COMMAND_CAPACITY);
        // State events must not backpressure the worker that keeps the PCM ring fed.
        let (event_tx, event_rx) = channel();
        let seeks = Arc::new(SeekLane::default());
        let worker_seeks = Arc::clone(&seeks);
        let positions = Arc::new(PositionLane::default());
        let worker_positions = Arc::clone(&positions);
        let spectrum = Arc::new(SpectrumLane::default());
        let worker_spectrum = Arc::clone(&spectrum);
        let metrics = Arc::new(AudioMetrics::default());
        let worker_metrics = Arc::clone(&metrics);
        let worker = thread::Builder::new()
            .name("suzumushi-audio".into())
            .spawn(move || {
                let result = worker_main(
                    &command_rx,
                    &worker_seeks,
                    &event_tx,
                    &worker_positions,
                    ProductionBackend {
                        spectrum: worker_spectrum,
                        metrics: worker_metrics,
                    },
                );
                worker_seeks.close();
                result
            })
            .map_err(|error| AppError::Audio(format!("cannot start worker: {error}")))?;
        Ok(Self {
            commands: Some(command_tx),
            seeks,
            events: event_rx,
            positions,
            spectrum,
            metrics,
            worker: Some(worker),
        })
    }

    /// Sends one playback command without queueing obsolete absolute seeks.
    ///
    /// # Errors
    ///
    /// Returns an audio error when the worker has stopped.
    pub fn send(&self, command: AudioCommand) -> AppResult<()> {
        let commands = self
            .commands
            .as_ref()
            .ok_or_else(|| AppError::Audio("worker is already stopped".into()))?;
        match command {
            AudioCommand::Seek {
                generation,
                position,
            } => {
                let accepted = self.seeks.replace(SeekRequest {
                    generation,
                    position,
                });
                if accepted {
                    Ok(())
                } else {
                    Err(AppError::Audio("worker seek lane disconnected".into()))
                }
            }
            command => commands
                .send(command)
                .map_err(|_| AppError::Audio("worker command lane disconnected".into())),
        }
    }

    /// Returns the next pending state change without blocking the terminal.
    ///
    /// # Errors
    ///
    /// Returns an audio error when the worker event lane has disconnected.
    pub fn try_event(&self) -> AppResult<Option<AudioEvent>> {
        match self.events.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                Err(AppError::Audio("worker event lane disconnected".into()))
            }
        }
    }

    /// Returns the newest available coalesced playback position without blocking.
    #[must_use]
    pub fn try_position(&self) -> Option<AudioPosition> {
        self.positions.take()
    }

    /// Returns the newest lock-free spectrum snapshot without blocking.
    pub(crate) fn spectrum(&self) -> AudioSpectrum {
        self.spectrum.latest()
    }

    /// Returns callback and backend diagnostics without waiting for the worker.
    pub(crate) fn diagnostics(&self) -> AudioDiagnostics {
        self.metrics.snapshot()
    }

    /// Cancels active playback and awaits every owned thread and helper.
    ///
    /// # Errors
    ///
    /// Returns the worker's cleanup failure or panic.
    pub fn shutdown(mut self) -> AppResult<()> {
        self.stop()
    }

    fn stop(&mut self) -> AppResult<()> {
        self.seeks.clear();
        if let Some(commands) = self.commands.take() {
            let _ = commands.try_send(AudioCommand::Shutdown);
            drop(commands);
        }
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        worker
            .join()
            .map_err(|_| AppError::Audio("worker panicked during shutdown".into()))?
    }
}

#[derive(Default)]
struct PositionLane {
    latest: Mutex<Option<AudioPosition>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SeekRequest {
    generation: u64,
    position: Duration,
}

#[derive(Default)]
struct SeekLane {
    state: Mutex<SeekLaneState>,
}

#[derive(Default)]
struct SeekLaneState {
    latest: Option<SeekRequest>,
    closed: bool,
}

impl SeekLane {
    fn replace(&self, request: SeekRequest) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            return false;
        }
        state.latest = Some(request);
        true
    }

    fn take(&self) -> Option<SeekRequest> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest
            .take()
    }

    fn clear(&self) {
        let _ = self.take();
    }

    fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.latest = None;
        state.closed = true;
    }
}

impl PositionLane {
    fn replace(&self, position: AudioPosition) {
        *self
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(position);
    }

    fn take(&self) -> Option<AudioPosition> {
        self.latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

impl Drop for AudioRuntime {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[derive(Debug)]
enum DecoderPoll {
    Pending,
    Ready(DecodedInfo),
    Samples(Vec<f32>),
    End,
    Failed(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DecodedInfo {
    format: AudioFormat,
    duration: Option<Duration>,
    position: Duration,
}

trait DecoderStream: Send {
    fn poll(&mut self) -> DecoderPoll;
    fn shutdown(&mut self) -> Result<(), String>;
}

trait OutputStream: Send {
    fn prepare(&mut self, source: AudioFormat) -> Result<(), String>;
    fn set_gain(&mut self, volume_percent: u8, muted: bool);
    fn write(&mut self, samples: &[f32]) -> Result<usize, String>;
    fn finish_input(&mut self);
    fn play(&mut self) -> Result<(), String>;
    fn pause(&mut self) -> Result<(), String>;
    fn resume(&mut self) -> Result<(), String>;
    /// Fades output to silence without changing the pause state.
    fn silence(&mut self);
    /// Performs deferred device work; called on every worker iteration.
    fn service(&mut self) -> Result<(), String>;
    fn stop(&mut self) -> Result<(), String>;
    fn consumed_frames(&self) -> u64;
    fn drained(&mut self) -> bool;
    fn failure(&self) -> Option<String>;
}

type PlaybackParts = (Box<dyn DecoderStream>, Box<dyn OutputStream>);

trait Backend: Send {
    fn open(&mut self, file: &File, position: Duration) -> Result<PlaybackParts, String>;
}

struct ProductionBackend {
    spectrum: Arc<SpectrumLane>,
    metrics: Arc<AudioMetrics>,
}

impl Backend for ProductionBackend {
    fn open(&mut self, file: &File, position: Duration) -> Result<PlaybackParts, String> {
        Ok((
            Box::new(decoder::HelperDecoder::start(file, position)?),
            Box::new(output::CpalOutput::with_metrics(
                Arc::clone(&self.spectrum),
                Arc::clone(&self.metrics),
            )),
        ))
    }
}

#[derive(Clone, Copy, Debug)]
enum StartNotice {
    Started,
    Seeked,
}

/// A decoded block the output has not taken in full, and how much it has taken.
struct PendingPcm {
    samples: Vec<f32>,
    offset: usize,
}

/// How far one decoder's timeline has come.
///
/// The phase decides whether the worker may poll the decoder, write to the
/// output, start it, or finish the track. Pause is not a phase: a track can be
/// paused in any of them, including before its first sample reaches the output.
enum Phase {
    /// The decoder has not sent its format header yet.
    AwaitingFormat,
    /// The output is prepared for `info`, but no sample has reached it yet.
    Priming {
        info: DecodedInfo,
        pending: Option<PendingPcm>,
    },
    /// Samples have reached the output and `Started` or `Seeked` was sent.
    /// The decoder is polled only once `pending` is empty.
    Streaming {
        info: DecodedInfo,
        pending: Option<PendingPcm>,
    },
    /// The decoder has ended and the output holds every sample. The track
    /// finishes once the device has played them, not when the ring empties.
    Draining { info: DecodedInfo },
}

impl Phase {
    const fn info(&self) -> Option<DecodedInfo> {
        match self {
            Self::AwaitingFormat => None,
            Self::Priming { info, .. } | Self::Streaming { info, .. } | Self::Draining { info } => {
                Some(*info)
            }
        }
    }

    const fn started(&self) -> bool {
        matches!(self, Self::Streaming { .. } | Self::Draining { .. })
    }
}

struct ActivePlayback {
    generation: u64,
    timeline_revision: u64,
    file: File,
    decoder: Box<dyn DecoderStream>,
    output: Box<dyn OutputStream>,
    phase: Phase,
    /// The track's length once any decoder has reported it. Unlike `phase`, it
    /// survives seek restarts, so a seek that arrives before the replacement
    /// decoder's header still recognizes the end of the track.
    duration: Option<Duration>,
    settings: PlaybackSettings,
    paused: bool,
    base_position: Duration,
    last_reported_position: Duration,
    start_notice: StartNotice,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingSeek {
    generation: u64,
    position: Duration,
    due: Instant,
}

struct WorkerCore<B: Backend> {
    backend: B,
    active: Option<ActivePlayback>,
    pending_seek: Option<PendingSeek>,
    last_restart: Option<Instant>,
}

impl<B: Backend> WorkerCore<B> {
    fn new(backend: B) -> Self {
        Self {
            backend,
            active: None,
            pending_seek: None,
            last_restart: None,
        }
    }

    fn command(
        &mut self,
        command: AudioCommand,
        events: &Sender<AudioEvent>,
        positions: &PositionLane,
    ) -> Result<bool, String> {
        match command {
            AudioCommand::Play {
                generation,
                file,
                position,
                settings,
                paused,
            } => self.play(generation, file, position, settings, paused, events),
            AudioCommand::LoadFailed {
                generation,
                mut message,
            } => {
                if let Err(error) = self.stop_active() {
                    message.push_str("; playback cleanup failed: ");
                    message.push_str(&error);
                }
                emit(
                    events,
                    AudioEvent::Failed {
                        generation,
                        message,
                    },
                );
            }
            AudioCommand::Pause { generation } => {
                self.pause(generation, events, positions);
            }
            AudioCommand::Resume { generation } => self.resume(generation, events),
            AudioCommand::Stop { generation } => self.stop(generation, events),
            AudioCommand::SetGain {
                generation,
                volume_percent,
                muted,
            } => {
                if let Some(active) = self.matching_active(generation) {
                    active.settings.volume_percent = volume_percent.min(100);
                    active.settings.muted = muted;
                    active
                        .output
                        .set_gain(active.settings.volume_percent, active.settings.muted);
                }
            }
            AudioCommand::Seek {
                generation,
                position,
            } => self.seek(generation, position, events, positions, Instant::now()),
            AudioCommand::Shutdown => {
                self.stop_active()?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn play(
        &mut self,
        generation: u64,
        file: File,
        position: Duration,
        mut settings: PlaybackSettings,
        paused: bool,
        events: &Sender<AudioEvent>,
    ) {
        settings.volume_percent = settings.volume_percent.min(100);
        if let Err(message) = self.stop_active() {
            emit(
                events,
                AudioEvent::Failed {
                    generation,
                    message,
                },
            );
            return;
        }
        match self.backend.open(&file, position) {
            Ok((decoder, mut output)) => {
                output.set_gain(settings.volume_percent, settings.muted);
                self.active = Some(ActivePlayback {
                    generation,
                    timeline_revision: 1,
                    file,
                    decoder,
                    output,
                    phase: Phase::AwaitingFormat,
                    duration: None,
                    settings,
                    paused,
                    base_position: position,
                    last_reported_position: position,
                    start_notice: StartNotice::Started,
                });
            }
            Err(message) => emit(
                events,
                AudioEvent::Failed {
                    generation,
                    message,
                },
            ),
        }
    }

    fn pause(&mut self, generation: u64, events: &Sender<AudioEvent>, positions: &PositionLane) {
        if let Some(active) = self.matching_active(generation)
            && !active.paused
        {
            let result = if active.phase.started() {
                active.output.pause()
            } else {
                Ok(())
            };
            match result {
                Ok(()) => {
                    active.paused = true;
                    emit(events, AudioEvent::Paused { generation });
                }
                Err(message) => self.fail(events, generation, &message),
            }
        }
        self.publish_position(positions, true);
    }

    fn resume(&mut self, generation: u64, events: &Sender<AudioEvent>) {
        if let Some(active) = self.matching_active(generation)
            && active.paused
        {
            let result = if active.phase.started() {
                active.output.resume()
            } else {
                Ok(())
            };
            match result {
                Ok(()) => {
                    active.paused = false;
                    emit(events, AudioEvent::Resumed { generation });
                }
                Err(message) => self.fail(events, generation, &message),
            }
        }
    }

    fn stop(&mut self, generation: u64, events: &Sender<AudioEvent>) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.generation == generation)
        {
            match self.stop_active() {
                Ok(()) => emit(events, AudioEvent::Stopped { generation }),
                Err(message) => emit(
                    events,
                    AudioEvent::Failed {
                        generation,
                        message,
                    },
                ),
            }
        }
    }

    fn seek(
        &mut self,
        generation: u64,
        position: Duration,
        events: &Sender<AudioEvent>,
        positions: &PositionLane,
        now: Instant,
    ) {
        if self
            .active
            .as_ref()
            .is_none_or(|active| active.generation != generation)
        {
            return;
        }
        if self.finish_at_end(generation, position, events, positions) {
            return;
        }
        if self.pending_seek.is_some()
            || self
                .last_restart
                .is_some_and(|restart| now.saturating_duration_since(restart) < SEEK_SETTLE)
        {
            if let Some(active) = self.active.as_mut() {
                active.output.silence();
            }
            self.pending_seek = Some(PendingSeek {
                generation,
                position,
                due: now + SEEK_SETTLE,
            });
        } else {
            self.restart_for_seek(generation, position, events, now);
        }
    }

    /// Completes the track when a seek reaches its known end, as playing to
    /// the end would; a decoder started there would have nothing to play.
    fn finish_at_end(
        &mut self,
        generation: u64,
        position: Duration,
        events: &Sender<AudioEvent>,
        positions: &PositionLane,
    ) -> bool {
        let Some((duration, timeline_revision)) = self
            .active
            .as_ref()
            .filter(|active| active.generation == generation)
            .and_then(|active| {
                active
                    .duration
                    .map(|duration| (duration, active.timeline_revision))
            })
        else {
            return false;
        };
        if position < duration {
            return false;
        }
        self.pending_seek = None;
        Self::publish_specific_position(
            positions,
            generation,
            timeline_revision,
            duration,
            Some(duration),
        );
        self.finish(events, generation);
        true
    }

    /// Applies a held seek once no newer seek has arrived for [`SEEK_SETTLE`].
    /// The track's length may have become known meanwhile, so the target is
    /// checked against it again.
    fn settle_seek(
        &mut self,
        events: &Sender<AudioEvent>,
        positions: &PositionLane,
        now: Instant,
    ) -> bool {
        let Some(pending) = self.pending_seek.filter(|pending| now >= pending.due) else {
            return false;
        };
        self.pending_seek = None;
        if !self.finish_at_end(pending.generation, pending.position, events, positions) {
            self.restart_for_seek(pending.generation, pending.position, events, now);
        }
        true
    }

    fn restart_for_seek(
        &mut self,
        generation: u64,
        position: Duration,
        events: &Sender<AudioEvent>,
        now: Instant,
    ) {
        self.last_restart = Some(now);
        if let Err(message) = self.restart_active(generation, position) {
            emit(
                events,
                AudioEvent::Failed {
                    generation,
                    message,
                },
            );
        }
    }

    fn drive(&mut self, events: &Sender<AudioEvent>, positions: &PositionLane) -> bool {
        let Some(active) = self.active.as_ref() else {
            return false;
        };
        let generation = active.generation;
        if self.output_failed(events, generation) {
            return true;
        }
        let serviced = self
            .active
            .as_mut()
            .expect("active playback is retained")
            .output
            .service();
        if let Err(message) = serviced {
            self.fail(events, generation, &message);
            return true;
        }

        self.publish_position(positions, false);
        // A settling seek will replace this decoder: feeding it would only
        // start or finish a timeline that is about to be discarded.
        if self.pending_seek.is_some() {
            return false;
        }
        if self.write_pending(events, generation) {
            return true;
        }
        if self.poll_decoder(events, positions, generation) {
            return true;
        }
        self.finish_drained(events, positions, generation)
    }

    /// Offers the pending block to the output. The first sample it accepts
    /// starts the timeline: output plays unless paused, and `Started` or
    /// `Seeked` is sent.
    fn write_pending(&mut self, events: &Sender<AudioEvent>, generation: u64) -> bool {
        let active = self.active.as_mut().expect("active playback is retained");
        let priming = matches!(active.phase, Phase::Priming { .. });
        let (info, pending) = match &mut active.phase {
            Phase::Priming { info, pending } | Phase::Streaming { info, pending } => {
                (*info, pending)
            }
            Phase::AwaitingFormat | Phase::Draining { .. } => return false,
        };
        let Some(mut block) = pending.take() else {
            return false;
        };
        match active.output.write(&block.samples[block.offset..]) {
            Ok(0) => {
                *pending = Some(block);
                false
            }
            Ok(written) => {
                block.offset += written;
                let pending = (block.offset < block.samples.len()).then_some(block);
                if priming {
                    if !active.paused
                        && let Err(message) = active.output.play()
                    {
                        self.fail(events, generation, &message);
                        return true;
                    }
                    emit_started(active, info, events);
                }
                active.phase = Phase::Streaming { info, pending };
                true
            }
            Err(message) => {
                self.fail(events, generation, &message);
                true
            }
        }
    }

    fn poll_decoder(
        &mut self,
        events: &Sender<AudioEvent>,
        positions: &PositionLane,
        generation: u64,
    ) -> bool {
        let active = self.active.as_mut().expect("active playback is retained");
        let wants_input = match &active.phase {
            Phase::AwaitingFormat => true,
            Phase::Priming { pending, .. } | Phase::Streaming { pending, .. } => pending.is_none(),
            Phase::Draining { .. } => false,
        };
        if !wants_input {
            return false;
        }
        match active.decoder.poll() {
            DecoderPoll::Pending => false,
            DecoderPoll::Ready(info) => {
                self.decoder_ready(events, generation, info);
                true
            }
            DecoderPoll::Samples(samples) => {
                self.decoder_samples(events, generation, samples);
                true
            }
            DecoderPoll::End => {
                self.decoder_end(events, positions, generation);
                true
            }
            DecoderPoll::Failed(message) => {
                self.fail(events, generation, &message);
                true
            }
        }
    }

    fn decoder_ready(&mut self, events: &Sender<AudioEvent>, generation: u64, info: DecodedInfo) {
        let active = self.active.as_mut().expect("active playback is retained");
        if !matches!(active.phase, Phase::AwaitingFormat) {
            self.fail(events, generation, "decoder sent two format headers");
        } else if let Err(message) = active.output.prepare(info.format) {
            self.fail(events, generation, &message);
        } else {
            active
                .output
                .set_gain(active.settings.volume_percent, active.settings.muted);
            active.base_position = info.position;
            active.last_reported_position = info.position;
            active.duration = info.duration.or(active.duration);
            active.phase = Phase::Priming {
                info,
                pending: None,
            };
        }
    }

    fn decoder_samples(&mut self, events: &Sender<AudioEvent>, generation: u64, samples: Vec<f32>) {
        let active = self.active.as_mut().expect("active playback is retained");
        let pending = match &mut active.phase {
            Phase::Priming { pending, .. } | Phase::Streaming { pending, .. } => pending,
            Phase::AwaitingFormat => {
                self.fail(events, generation, "decoder sent samples before its format");
                return;
            }
            Phase::Draining { .. } => {
                self.fail(events, generation, "decoder sent samples after its end");
                return;
            }
        };
        let invalid = if samples.is_empty() {
            Some("decoder sent an empty PCM block")
        } else if samples.iter().any(|sample| !sample.is_finite()) {
            Some("decoder sent a non-finite PCM sample")
        } else {
            None
        };
        if let Some(message) = invalid {
            self.fail(events, generation, message);
        } else {
            *pending = Some(PendingPcm { samples, offset: 0 });
        }
    }

    fn decoder_end(
        &mut self,
        events: &Sender<AudioEvent>,
        positions: &PositionLane,
        generation: u64,
    ) {
        let active = self.active.as_mut().expect("active playback is retained");
        if let Phase::Streaming { info, .. } = active.phase {
            active.output.finish_input();
            active.phase = Phase::Draining { info };
        } else if matches!(active.start_notice, StartNotice::Seeked) {
            // A restart that decodes nothing was a seek to the very end, which
            // completes the track.
            let duration = active.duration;
            Self::publish_specific_position(
                positions,
                generation,
                active.timeline_revision,
                duration.unwrap_or(active.base_position),
                duration,
            );
            self.finish(events, generation);
        } else {
            self.fail(
                events,
                generation,
                "track contained no decodable audio samples",
            );
        }
    }

    fn finish_drained(
        &mut self,
        events: &Sender<AudioEvent>,
        positions: &PositionLane,
        generation: u64,
    ) -> bool {
        let active = self.active.as_mut().expect("active playback is retained");
        let Phase::Draining { info } = active.phase else {
            return false;
        };
        if !active.output.drained() {
            return false;
        }
        let final_position = info.duration.unwrap_or_else(|| position_for(active));
        Self::publish_specific_position(
            positions,
            generation,
            active.timeline_revision,
            final_position,
            info.duration,
        );
        self.finish(events, generation);
        true
    }

    fn restart_active(&mut self, generation: u64, position: Duration) -> Result<(), String> {
        let Some(mut old) = self.active.take() else {
            return Ok(());
        };
        if old.generation != generation {
            self.active = Some(old);
            return Ok(());
        }
        let output_error = old.output.stop().err();
        let decoder_error = old.decoder.shutdown().err();
        let timeline_revision = old.timeline_revision + 1;
        let paused = old.paused;
        let file = old.file;
        if let Some(message) = combine_cleanup_errors(output_error, decoder_error) {
            return Err(message);
        }
        let (decoder, mut output) = self.backend.open(&file, position)?;
        output.set_gain(old.settings.volume_percent, old.settings.muted);
        self.active = Some(ActivePlayback {
            generation,
            timeline_revision,
            file,
            decoder,
            output,
            phase: Phase::AwaitingFormat,
            duration: old.duration,
            settings: old.settings,
            paused,
            base_position: position,
            last_reported_position: position,
            start_notice: StartNotice::Seeked,
        });
        Ok(())
    }

    fn publish_position(&mut self, positions: &PositionLane, force: bool) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let position = position_for(active);
        let changed = position
            .checked_sub(active.last_reported_position)
            .is_some_and(|delta| delta >= POSITION_INTERVAL)
            || position < active.last_reported_position;
        if !force && !changed {
            return;
        }
        let update = AudioPosition {
            generation: active.generation,
            timeline_revision: active.timeline_revision,
            position,
            duration: active.phase.info().and_then(|info| info.duration),
        };
        positions.replace(update);
        active.last_reported_position = position;
    }

    fn publish_specific_position(
        positions: &PositionLane,
        generation: u64,
        timeline_revision: u64,
        position: Duration,
        duration: Option<Duration>,
    ) {
        positions.replace(AudioPosition {
            generation,
            timeline_revision,
            position,
            duration,
        });
    }

    fn output_failed(&mut self, events: &Sender<AudioEvent>, generation: u64) -> bool {
        let message = self
            .active
            .as_ref()
            .and_then(|active| active.output.failure());
        if let Some(message) = message {
            self.fail(events, generation, &message);
            true
        } else {
            false
        }
    }

    fn matching_active(&mut self, generation: u64) -> Option<&mut ActivePlayback> {
        self.active
            .as_mut()
            .filter(|active| active.generation == generation)
    }

    fn fail(&mut self, events: &Sender<AudioEvent>, generation: u64, message: &str) {
        let cleanup = self.stop_active().err();
        let message = cleanup.map_or_else(
            || message.to_owned(),
            |cleanup| format!("{message}; {cleanup}"),
        );
        emit(
            events,
            AudioEvent::Failed {
                generation,
                message,
            },
        );
    }

    /// Ends the track as complete, or as failed if its cleanup fails.
    fn finish(&mut self, events: &Sender<AudioEvent>, generation: u64) {
        let event = match self.stop_active() {
            Ok(()) => AudioEvent::Finished { generation },
            Err(message) => AudioEvent::Failed {
                generation,
                message,
            },
        };
        emit(events, event);
    }

    fn stop_active(&mut self) -> Result<(), String> {
        self.pending_seek = None;
        let Some(mut active) = self.active.take() else {
            return Ok(());
        };
        let output_error = active.output.stop().err();
        let decoder_error = active.decoder.shutdown().err();
        combine_cleanup_errors(output_error, decoder_error).map_or(Ok(()), Err)
    }
}

fn emit_started(active: &ActivePlayback, info: DecodedInfo, events: &Sender<AudioEvent>) {
    let generation = active.generation;
    let timeline_revision = active.timeline_revision;
    let event = match active.start_notice {
        StartNotice::Started => AudioEvent::Started {
            generation,
            timeline_revision,
            format: info.format,
            duration: info.duration,
            position: info.position,
        },
        StartNotice::Seeked => AudioEvent::Seeked {
            generation,
            timeline_revision,
            position: info.position,
        },
    };
    emit(events, event);
}

fn combine_cleanup_errors(left: Option<String>, right: Option<String>) -> Option<String> {
    match (left, right) {
        (None, None) => None,
        (Some(error), None) | (None, Some(error)) => Some(error),
        (Some(left), Some(right)) => Some(format!("{left}; {right}")),
    }
}

fn position_for(active: &ActivePlayback) -> Duration {
    let Some(info) = active.phase.info() else {
        return active.base_position;
    };
    let frames = u128::from(active.output.consumed_frames());
    let denominator = u128::from(info.format.sample_rate);
    let nanos = frames
        .saturating_mul(1_000_000_000)
        .checked_div(denominator)
        .unwrap_or(0)
        .min(u128::from(u64::MAX));
    let position = active.base_position.saturating_add(Duration::from_nanos(
        u64::try_from(nanos).expect("source position was clamped to u64"),
    ));
    info.duration
        .map_or(position, |duration| position.min(duration))
}

fn worker_main<B: Backend>(
    commands: &Receiver<AudioCommand>,
    seeks: &SeekLane,
    events: &Sender<AudioEvent>,
    positions: &PositionLane,
    backend: B,
) -> AppResult<()> {
    let mut core = WorkerCore::new(backend);
    loop {
        match commands.try_recv() {
            Ok(command) => {
                if core
                    .command(command, events, positions)
                    .map_err(AppError::Audio)?
                {
                    return Ok(());
                }
                continue;
            }
            Err(TryRecvError::Disconnected) => {
                core.stop_active().map_err(AppError::Audio)?;
                return Ok(());
            }
            Err(TryRecvError::Empty) => {}
        }
        if let Some(request) = seeks.take() {
            core.seek(
                request.generation,
                request.position,
                events,
                positions,
                Instant::now(),
            );
            continue;
        }
        if core.settle_seek(events, positions, Instant::now()) {
            continue;
        }
        if core.drive(events, positions) {
            continue;
        }
        let command = match &core.active {
            None => commands
                .recv()
                .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
            Some(active) if active.paused && core.pending_seek.is_none() => {
                commands.recv_timeout(PAUSED_POLL)
            }
            Some(_) => commands.recv_timeout(WORKER_POLL),
        };
        match command {
            Ok(command) => {
                if core
                    .command(command, events, positions)
                    .map_err(AppError::Audio)?
                {
                    return Ok(());
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                core.stop_active().map_err(AppError::Audio)?;
                return Ok(());
            }
        }
    }
}

fn emit(events: &Sender<AudioEvent>, event: AudioEvent) {
    let _ = events.send(event);
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs::File;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::mpsc::TryRecvError;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::{
        AudioCommand, AudioEvent, AudioFormat, AudioMetrics, AudioPosition, AudioRuntime, Backend,
        DecoderPoll, DecoderStream, OutputStream, PlaybackParts, PlaybackSettings, PositionLane,
        SeekLane, SeekRequest, WorkerCore, channel, sync_channel,
    };

    #[derive(Default)]
    struct FakeDecoder {
        script: VecDeque<DecoderPoll>,
        stopped: Arc<AtomicBool>,
    }

    impl DecoderStream for FakeDecoder {
        fn poll(&mut self) -> DecoderPoll {
            self.script.pop_front().unwrap_or(DecoderPoll::Pending)
        }

        fn shutdown(&mut self) -> Result<(), String> {
            self.stopped.store(true, Ordering::Release);
            Ok(())
        }
    }

    struct FakeOutput {
        calls: Arc<Mutex<Vec<&'static str>>>,
        /// The most samples one write accepts, so a test can fill the ring.
        accepts: Arc<AtomicUsize>,
        drained: Arc<AtomicBool>,
        consumed_frames: Arc<AtomicU64>,
        gains: Arc<Mutex<Vec<(u8, bool)>>>,
    }

    impl OutputStream for FakeOutput {
        fn prepare(&mut self, _source: AudioFormat) -> Result<(), String> {
            self.calls.lock().expect("fake output log").push("prepare");
            self.consumed_frames.store(0, Ordering::Release);
            Ok(())
        }

        fn set_gain(&mut self, volume_percent: u8, muted: bool) {
            self.gains
                .lock()
                .expect("fake gain log")
                .push((volume_percent, muted));
        }

        fn write(&mut self, samples: &[f32]) -> Result<usize, String> {
            self.calls.lock().expect("fake output log").push("write");
            Ok(samples.len().min(self.accepts.load(Ordering::Acquire)))
        }

        fn finish_input(&mut self) {
            self.calls
                .lock()
                .expect("fake output log")
                .push("finish_input");
        }

        fn play(&mut self) -> Result<(), String> {
            self.calls.lock().expect("fake output log").push("play");
            Ok(())
        }

        fn pause(&mut self) -> Result<(), String> {
            self.calls.lock().expect("fake output log").push("pause");
            Ok(())
        }

        fn resume(&mut self) -> Result<(), String> {
            self.calls.lock().expect("fake output log").push("resume");
            Ok(())
        }

        fn silence(&mut self) {
            self.calls.lock().expect("fake output log").push("silence");
        }

        fn service(&mut self) -> Result<(), String> {
            Ok(())
        }

        fn stop(&mut self) -> Result<(), String> {
            self.calls.lock().expect("fake output log").push("stop");
            Ok(())
        }

        fn consumed_frames(&self) -> u64 {
            self.consumed_frames.load(Ordering::Acquire)
        }

        fn drained(&mut self) -> bool {
            self.drained.load(Ordering::Acquire)
        }

        fn failure(&self) -> Option<String> {
            None
        }
    }

    struct FakeBackend {
        scripts: VecDeque<VecDeque<DecoderPoll>>,
        decoder_stopped: Arc<AtomicBool>,
        calls: Arc<Mutex<Vec<&'static str>>>,
        accepts: Arc<AtomicUsize>,
        drained: Arc<AtomicBool>,
        consumed_frames: Arc<AtomicU64>,
        gains: Arc<Mutex<Vec<(u8, bool)>>>,
        opened_positions: Arc<Mutex<Vec<Duration>>>,
    }

    impl Backend for FakeBackend {
        fn open(&mut self, _file: &File, position: Duration) -> Result<PlaybackParts, String> {
            self.opened_positions
                .lock()
                .expect("fake open log")
                .push(position);
            Ok((
                Box::new(FakeDecoder {
                    script: self.scripts.pop_front().unwrap_or_default(),
                    stopped: Arc::clone(&self.decoder_stopped),
                }),
                Box::new(FakeOutput {
                    calls: Arc::clone(&self.calls),
                    accepts: Arc::clone(&self.accepts),
                    drained: Arc::clone(&self.drained),
                    consumed_frames: Arc::clone(&self.consumed_frames),
                    gains: Arc::clone(&self.gains),
                }),
            ))
        }
    }

    fn fixture_backend(script: VecDeque<DecoderPoll>) -> (FakeBackend, FakeFixture) {
        let fixture = FakeFixture {
            decoder_stopped: Arc::new(AtomicBool::new(false)),
            calls: Arc::new(Mutex::new(Vec::new())),
            accepts: Arc::new(AtomicUsize::new(usize::MAX)),
            drained: Arc::new(AtomicBool::new(false)),
            consumed_frames: Arc::new(AtomicU64::new(0)),
            gains: Arc::new(Mutex::new(Vec::new())),
            opened_positions: Arc::new(Mutex::new(Vec::new())),
        };
        (
            FakeBackend {
                scripts: VecDeque::from([script]),
                decoder_stopped: Arc::clone(&fixture.decoder_stopped),
                calls: Arc::clone(&fixture.calls),
                accepts: Arc::clone(&fixture.accepts),
                drained: Arc::clone(&fixture.drained),
                consumed_frames: Arc::clone(&fixture.consumed_frames),
                gains: Arc::clone(&fixture.gains),
                opened_positions: Arc::clone(&fixture.opened_positions),
            },
            fixture,
        )
    }

    struct FakeFixture {
        decoder_stopped: Arc<AtomicBool>,
        calls: Arc<Mutex<Vec<&'static str>>>,
        accepts: Arc<AtomicUsize>,
        drained: Arc<AtomicBool>,
        consumed_frames: Arc<AtomicU64>,
        gains: Arc<Mutex<Vec<(u8, bool)>>>,
        opened_positions: Arc<Mutex<Vec<Duration>>>,
    }

    fn harmless_file() -> File {
        File::open("/dev/null").expect("open harmless fake media")
    }

    fn decoded(format: AudioFormat) -> super::DecodedInfo {
        decoded_at(format, Duration::ZERO)
    }

    fn decoded_at(format: AudioFormat, position: Duration) -> super::DecodedInfo {
        super::DecodedInfo {
            format,
            duration: Some(Duration::from_secs(1)),
            position,
        }
    }

    fn drive_steps<B: Backend>(
        core: &mut WorkerCore<B>,
        events: &std::sync::mpsc::Sender<AudioEvent>,
        positions: &PositionLane,
        steps: usize,
    ) {
        for _ in 0..steps {
            core.drive(events, positions);
        }
    }

    #[test]
    fn failed_replacement_stops_the_previous_generation_before_reporting_failure() {
        let (backend, fixture) = fixture_backend(VecDeque::new());
        let mut core = WorkerCore::new(backend);
        let (events, received) = channel();
        let positions = PositionLane::default();
        core.command(
            AudioCommand::Play {
                generation: 1,
                file: harmless_file(),
                position: Duration::ZERO,
                settings: PlaybackSettings::default(),
                paused: false,
            },
            &events,
            &positions,
        )
        .expect("previous track");

        core.command(
            AudioCommand::LoadFailed {
                generation: 2,
                message: "replacement disappeared".into(),
            },
            &events,
            &positions,
        )
        .expect("failed replacement is handled");

        assert_eq!(
            received.try_recv().expect("failure"),
            AudioEvent::Failed {
                generation: 2,
                message: "replacement disappeared".into(),
            }
        );
        assert!(fixture.decoder_stopped.load(Ordering::Acquire));
        assert_eq!(*fixture.calls.lock().expect("output calls"), ["stop"]);
        assert!(core.active.is_none());
        assert!(received.try_recv().is_err(), "no obsolete stopped event");
    }

    #[test]
    fn repeated_seeks_bypass_the_reliable_command_backlog() {
        let (command_tx, commands) = sync_channel(2);
        let seeks = Arc::new(SeekLane::default());
        let runtime = AudioRuntime {
            commands: Some(command_tx),
            seeks: Arc::clone(&seeks),
            events: channel().1,
            positions: Arc::default(),
            spectrum: Arc::default(),
            metrics: Arc::new(AudioMetrics::default()),
            worker: None,
        };

        runtime
            .send(AudioCommand::Seek {
                generation: 4,
                position: Duration::from_secs(15),
            })
            .expect("first seek target");
        runtime
            .send(AudioCommand::Seek {
                generation: 4,
                position: Duration::from_secs(110),
            })
            .expect("latest seek target");

        assert!(matches!(commands.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(
            seeks.take(),
            Some(SeekRequest {
                generation: 4,
                position: Duration::from_secs(110),
            })
        );
        assert_eq!(seeks.take(), None);

        seeks.close();
        assert!(
            runtime
                .send(AudioCommand::Seek {
                    generation: 4,
                    position: Duration::from_secs(115),
                })
                .is_err()
        );
    }

    #[test]
    fn initial_play_opens_the_decoder_at_the_requested_resume_position() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 2,
        };
        let position = Duration::from_millis(750);
        let (backend, fixture) = fixture_backend(VecDeque::from([
            DecoderPoll::Ready(decoded_at(format, position)),
            DecoderPoll::Samples(vec![0.1, -0.1]),
        ]));
        let mut core = WorkerCore::new(backend);
        let (events, received) = channel();
        let positions = PositionLane::default();

        core.command(
            AudioCommand::Play {
                generation: 6,
                file: harmless_file(),
                position,
                settings: PlaybackSettings::default(),
                paused: false,
            },
            &events,
            &positions,
        )
        .expect("start resumed playback");
        drive_steps(&mut core, &events, &positions, 4);

        assert_eq!(
            fixture
                .opened_positions
                .lock()
                .expect("open position log")
                .as_slice(),
            [position]
        );
        assert!(matches!(
            received.try_recv(),
            Ok(AudioEvent::Started {
                generation: 6,
                position: started,
                ..
            }) if started == position
        ));
    }

    #[test]
    fn initially_paused_playback_waits_for_resume_before_starting_output() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 2,
        };
        let (backend, fixture) = fixture_backend(VecDeque::from([
            DecoderPoll::Ready(decoded(format)),
            DecoderPoll::Samples(vec![0.1, -0.1]),
        ]));
        let mut core = WorkerCore::new(backend);
        let (events, received) = channel();
        let positions = PositionLane::default();

        core.command(
            AudioCommand::Play {
                generation: 8,
                file: harmless_file(),
                position: Duration::ZERO,
                settings: PlaybackSettings::default(),
                paused: true,
            },
            &events,
            &positions,
        )
        .expect("load paused playback");
        drive_steps(&mut core, &events, &positions, 4);

        assert!(matches!(
            received.try_recv(),
            Ok(AudioEvent::Started { generation: 8, .. })
        ));
        assert_eq!(
            fixture.calls.lock().expect("fake output calls").as_slice(),
            ["prepare", "write"]
        );

        core.command(AudioCommand::Resume { generation: 8 }, &events, &positions)
            .expect("resume paused playback");
        assert_eq!(
            received.try_recv().expect("resumed event"),
            AudioEvent::Resumed { generation: 8 }
        );
        assert_eq!(
            fixture.calls.lock().expect("fake output calls").as_slice(),
            ["prepare", "write", "resume"]
        );
    }

    #[test]
    fn fake_device_observes_ordered_play_pause_resume_and_stop() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 2,
        };
        let (backend, fixture) = fixture_backend(VecDeque::from([
            DecoderPoll::Ready(decoded(format)),
            DecoderPoll::Samples(vec![0.1, -0.1, 0.2, -0.2]),
        ]));
        let mut core = WorkerCore::new(backend);
        let (events, received) = channel();
        let positions = PositionLane::default();

        core.command(
            AudioCommand::Play {
                generation: 7,
                file: harmless_file(),
                position: Duration::ZERO,
                settings: PlaybackSettings::default(),
                paused: false,
            },
            &events,
            &positions,
        )
        .expect("start fake playback");
        assert!(core.drive(&events, &positions));
        assert!(core.drive(&events, &positions));
        assert!(core.drive(&events, &positions));
        assert_eq!(
            received.try_recv().expect("started event"),
            AudioEvent::Started {
                generation: 7,
                timeline_revision: 1,
                format,
                duration: Some(Duration::from_secs(1)),
                position: Duration::ZERO,
            }
        );

        core.command(AudioCommand::Pause { generation: 7 }, &events, &positions)
            .expect("pause fake playback");
        core.command(AudioCommand::Resume { generation: 7 }, &events, &positions)
            .expect("resume fake playback");
        core.command(AudioCommand::Stop { generation: 7 }, &events, &positions)
            .expect("stop fake playback");

        assert_eq!(
            fixture.calls.lock().expect("fake output calls").as_slice(),
            ["prepare", "write", "play", "pause", "resume", "stop"]
        );
        assert!(fixture.decoder_stopped.load(Ordering::Acquire));
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            [
                AudioEvent::Paused { generation: 7 },
                AudioEvent::Resumed { generation: 7 },
                AudioEvent::Stopped { generation: 7 }
            ]
        );
    }

    #[test]
    fn completion_waits_for_the_fake_device_to_drain() {
        let format = AudioFormat {
            sample_rate: 44_100,
            channels: 1,
        };
        let (backend, fixture) = fixture_backend(VecDeque::from([
            DecoderPoll::Ready(decoded(format)),
            DecoderPoll::Samples(vec![0.1, 0.2]),
            DecoderPoll::End,
        ]));
        let mut core = WorkerCore::new(backend);
        let (events, received) = channel();
        let positions = PositionLane::default();
        core.command(
            AudioCommand::Play {
                generation: 9,
                file: harmless_file(),
                position: Duration::ZERO,
                settings: PlaybackSettings::default(),
                paused: false,
            },
            &events,
            &positions,
        )
        .expect("start fake playback");
        for _ in 0..5 {
            core.drive(&events, &positions);
        }
        assert_eq!(
            received.try_recv().expect("started event"),
            AudioEvent::Started {
                generation: 9,
                timeline_revision: 1,
                format,
                duration: Some(Duration::from_secs(1)),
                position: Duration::ZERO,
            }
        );
        assert!(received.try_recv().is_err(), "finish must wait for drain");

        fixture.drained.store(true, Ordering::Release);
        assert!(core.drive(&events, &positions));
        assert_eq!(
            received.try_recv().expect("finished event"),
            AudioEvent::Finished { generation: 9 }
        );
        assert!(fixture.decoder_stopped.load(Ordering::Acquire));
    }

    #[test]
    fn gain_changes_reach_the_fake_output() {
        let (backend, fixture) = fixture_backend(VecDeque::new());
        let mut core = WorkerCore::new(backend);
        let (events, _received) = channel();
        let positions = PositionLane::default();
        core.command(
            AudioCommand::Play {
                generation: 10,
                file: harmless_file(),
                position: Duration::ZERO,
                settings: PlaybackSettings::default(),
                paused: false,
            },
            &events,
            &positions,
        )
        .expect("start fake playback");

        core.command(
            AudioCommand::SetGain {
                generation: 10,
                volume_percent: 65,
                muted: true,
            },
            &events,
            &positions,
        )
        .expect("set fake gain");

        assert_eq!(
            fixture.gains.lock().expect("gain log").last(),
            Some(&(65, true))
        );
    }

    #[test]
    fn pause_and_resume_survive_a_seek_decoder_restart() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let first = VecDeque::from([
            DecoderPoll::Ready(decoded(format)),
            DecoderPoll::Samples(vec![0.1; 512]),
        ]);
        let (mut backend, fixture) = fixture_backend(first);
        backend.scripts.push_back(VecDeque::from([
            DecoderPoll::Ready(decoded_at(format, Duration::from_millis(750))),
            DecoderPoll::Samples(vec![0.1; 512]),
        ]));
        let mut core = WorkerCore::new(backend);
        let (events, received) = channel();
        let positions = PositionLane::default();
        core.command(
            AudioCommand::Play {
                generation: 11,
                file: harmless_file(),
                position: Duration::ZERO,
                settings: PlaybackSettings::default(),
                paused: false,
            },
            &events,
            &positions,
        )
        .expect("start fake playback");
        drive_steps(&mut core, &events, &positions, 6);
        assert!(matches!(
            received.try_recv(),
            Ok(AudioEvent::Started { generation: 11, .. })
        ));

        core.command(
            AudioCommand::Seek {
                generation: 11,
                position: Duration::from_millis(750),
            },
            &events,
            &positions,
        )
        .expect("restart at seek target");
        core.command(AudioCommand::Pause { generation: 11 }, &events, &positions)
            .expect("pause during restart");
        assert_eq!(
            received.try_recv().expect("paused event"),
            AudioEvent::Paused { generation: 11 }
        );
        drive_steps(&mut core, &events, &positions, 6);
        assert!(matches!(
            received.try_recv(),
            Ok(AudioEvent::Seeked {
                generation: 11,
                position,
                ..
            }) if position == Duration::from_millis(750)
        ));
        assert_eq!(
            fixture.calls.lock().expect("fake output calls").as_slice(),
            ["prepare", "write", "play", "stop", "prepare", "write"]
        );

        core.command(AudioCommand::Resume { generation: 11 }, &events, &positions)
            .expect("resume after restart");
        assert_eq!(
            received.try_recv().expect("resumed event"),
            AudioEvent::Resumed { generation: 11 }
        );
        assert_eq!(
            fixture.calls.lock().expect("fake output calls").as_slice(),
            [
                "prepare", "write", "play", "stop", "prepare", "write", "resume"
            ]
        );
    }

    #[test]
    fn held_seeks_restart_once_at_the_final_position() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let (backend, fixture) = fixture_backend(VecDeque::from([
            DecoderPoll::Ready(decoded(format)),
            DecoderPoll::Samples(vec![0.1; 512]),
        ]));
        let mut core = WorkerCore::new(backend);
        let (events, received) = channel();
        let positions = PositionLane::default();
        core.command(
            AudioCommand::Play {
                generation: 11,
                file: harmless_file(),
                position: Duration::ZERO,
                settings: PlaybackSettings::default(),
                paused: false,
            },
            &events,
            &positions,
        )
        .expect("start fake playback");
        drive_steps(&mut core, &events, &positions, 6);
        assert!(matches!(
            received.try_recv(),
            Ok(AudioEvent::Started { generation: 11, .. })
        ));

        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        // A single press restarts at once; key repeats then settle together.
        core.seek(11, Duration::from_millis(100), &events, &positions, at(0));
        for (millis, target) in [(25, 200), (50, 300), (75, 400)] {
            core.seek(
                11,
                Duration::from_millis(target),
                &events,
                &positions,
                at(millis),
            );
        }
        fixture.drained.store(true, Ordering::Release);
        drive_steps(&mut core, &events, &positions, 4);
        assert!(
            !core.settle_seek(&events, &positions, at(200)),
            "a repeat is still due"
        );
        assert!(core.settle_seek(&events, &positions, at(225)));

        assert_eq!(
            fixture
                .opened_positions
                .lock()
                .expect("open log")
                .as_slice(),
            [
                Duration::ZERO,
                Duration::from_millis(100),
                Duration::from_millis(400)
            ]
        );
        assert!(
            fixture
                .calls
                .lock()
                .expect("fake output calls")
                .contains(&"silence"),
            "held seeks fade out the stale timeline"
        );
        assert!(
            received
                .try_iter()
                .all(|event| !matches!(event, AudioEvent::Finished { .. })),
            "a settling seek never finishes the muted track"
        );

        core.seek(11, Duration::from_millis(500), &events, &positions, at(250));
        core.command(AudioCommand::Stop { generation: 11 }, &events, &positions)
            .expect("stop during a settling seek");
        assert!(
            !core.settle_seek(&events, &positions, at(1_000)),
            "stop drops the held seek"
        );
    }

    /// Starts a one-second track of generation 11 and drives it to Started.
    fn started_core(
        scripts: Vec<VecDeque<DecoderPoll>>,
    ) -> (
        WorkerCore<FakeBackend>,
        FakeFixture,
        std::sync::mpsc::Sender<AudioEvent>,
        std::sync::mpsc::Receiver<AudioEvent>,
        PositionLane,
    ) {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let (mut backend, fixture) = fixture_backend(VecDeque::from([
            DecoderPoll::Ready(decoded(format)),
            DecoderPoll::Samples(vec![0.1; 512]),
        ]));
        backend.scripts.extend(scripts);
        let mut core = WorkerCore::new(backend);
        let (events, received) = channel();
        let positions = PositionLane::default();
        core.command(
            AudioCommand::Play {
                generation: 11,
                file: harmless_file(),
                position: Duration::ZERO,
                settings: PlaybackSettings::default(),
                paused: false,
            },
            &events,
            &positions,
        )
        .expect("start fake playback");
        drive_steps(&mut core, &events, &positions, 6);
        assert!(matches!(
            received.try_recv(),
            Ok(AudioEvent::Started { generation: 11, .. })
        ));
        (core, fixture, events, received, positions)
    }

    #[test]
    fn a_seek_to_the_end_before_the_replacement_header_completes_the_track() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let (mut core, _fixture, events, received, positions) =
            started_core(vec![VecDeque::from([
                DecoderPoll::Ready(decoded_at(format, Duration::from_millis(100))),
                DecoderPoll::Samples(vec![0.1; 512]),
            ])]);
        let start = Instant::now();

        core.seek(11, Duration::from_millis(100), &events, &positions, start);
        // The replacement's header has not arrived when the second seek does.
        core.seek(
            11,
            Duration::from_secs(1),
            &events,
            &positions,
            start + Duration::from_millis(25),
        );
        drive_steps(&mut core, &events, &positions, 6);
        assert!(!core.settle_seek(&events, &positions, start + Duration::from_secs(1)));

        let delivered: Vec<_> = received.try_iter().collect();
        assert!(
            delivered.contains(&AudioEvent::Finished { generation: 11 }),
            "{delivered:?}"
        );
        assert!(
            !delivered
                .iter()
                .any(|event| matches!(event, AudioEvent::Failed { .. })),
            "{delivered:?}"
        );
    }

    #[test]
    fn a_restart_that_decodes_nothing_finishes_instead_of_failing() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        // Seeking a hair before the end: the decoder has no whole frame left.
        let (mut core, _fixture, events, received, positions) =
            started_core(vec![VecDeque::from([
                DecoderPoll::Ready(decoded_at(format, Duration::from_millis(999))),
                DecoderPoll::End,
            ])]);
        core.seek(
            11,
            Duration::from_millis(999),
            &events,
            &positions,
            Instant::now(),
        );
        drive_steps(&mut core, &events, &positions, 6);

        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            [AudioEvent::Finished { generation: 11 }]
        );
    }

    #[test]
    fn a_settling_seek_never_starts_the_replacement_it_will_discard() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let (mut core, fixture, events, _received, positions) = started_core(vec![
            VecDeque::from([
                DecoderPoll::Ready(decoded_at(format, Duration::from_millis(100))),
                DecoderPoll::Samples(vec![0.1; 512]),
            ]),
            VecDeque::from([
                DecoderPoll::Ready(decoded_at(format, Duration::from_millis(200))),
                DecoderPoll::Samples(vec![0.1; 512]),
            ]),
        ]);
        let start = Instant::now();
        core.seek(11, Duration::from_millis(100), &events, &positions, start);
        let before = fixture.calls.lock().expect("fake output calls").len();
        // A repeat arrives before the replacement's header and samples.
        core.seek(
            11,
            Duration::from_millis(200),
            &events,
            &positions,
            start + Duration::from_millis(25),
        );
        drive_steps(&mut core, &events, &positions, 8);

        assert_eq!(
            &fixture.calls.lock().expect("fake output calls")[before..],
            ["silence"],
            "the replacement is neither prepared, fed, nor played"
        );
        assert!(core.settle_seek(&events, &positions, start + Duration::from_millis(200)));
        assert_eq!(
            fixture.opened_positions.lock().expect("open log").last(),
            Some(&Duration::from_millis(200))
        );
    }

    #[test]
    fn seek_restarts_at_the_app_selected_source_position() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let first = VecDeque::from([
            DecoderPoll::Ready(decoded(format)),
            DecoderPoll::Samples(vec![0.1; 512]),
        ]);
        let (mut backend, fixture) = fixture_backend(first);
        backend.scripts.push_back(VecDeque::from([
            DecoderPoll::Ready(decoded_at(format, Duration::from_millis(750))),
            DecoderPoll::Samples(vec![0.1; 16_384]),
            DecoderPoll::End,
        ]));
        let mut core = WorkerCore::new(backend);
        let (events, received) = channel();
        let positions = PositionLane::default();
        core.command(
            AudioCommand::Play {
                generation: 11,
                file: harmless_file(),
                position: Duration::ZERO,
                settings: PlaybackSettings::default(),
                paused: false,
            },
            &events,
            &positions,
        )
        .expect("start fake playback");
        drive_steps(&mut core, &events, &positions, 6);
        assert!(matches!(
            received.try_recv(),
            Ok(AudioEvent::Started { generation: 11, .. })
        ));

        fixture.consumed_frames.store(24_000, Ordering::Release);
        core.drive(&events, &positions);
        assert_eq!(
            positions.take().expect("coalesced position"),
            AudioPosition {
                generation: 11,
                timeline_revision: 1,
                position: Duration::from_millis(500),
                duration: Some(Duration::from_secs(1)),
            }
        );
        core.command(
            AudioCommand::Seek {
                generation: 11,
                position: Duration::from_millis(750),
            },
            &events,
            &positions,
        )
        .expect("seek fake playback");
        drive_steps(&mut core, &events, &positions, 6);
        assert_eq!(
            received.try_recv().expect("seek event"),
            AudioEvent::Seeked {
                generation: 11,
                timeline_revision: 2,
                position: Duration::from_millis(750),
            }
        );

        assert_eq!(
            fixture
                .opened_positions
                .lock()
                .expect("open log")
                .as_slice(),
            [Duration::ZERO, Duration::from_millis(750)]
        );
    }

    fn play_fresh<B: Backend>(
        core: &mut WorkerCore<B>,
        events: &std::sync::mpsc::Sender<AudioEvent>,
        positions: &PositionLane,
        generation: u64,
    ) {
        core.command(
            AudioCommand::Play {
                generation,
                file: harmless_file(),
                position: Duration::ZERO,
                settings: PlaybackSettings::default(),
                paused: false,
            },
            events,
            positions,
        )
        .expect("start fake playback");
    }

    #[test]
    fn a_fresh_track_fails_when_its_decoder_breaks_the_stream_contract() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let no_audio = "track contained no decodable audio samples";
        let cases = [
            (no_audio, vec![DecoderPoll::End]),
            (
                no_audio,
                vec![DecoderPoll::Ready(decoded(format)), DecoderPoll::End],
            ),
            (
                "decoder sent two format headers",
                vec![
                    DecoderPoll::Ready(decoded(format)),
                    DecoderPoll::Ready(decoded(format)),
                ],
            ),
            (
                "decoder sent samples before its format",
                vec![DecoderPoll::Samples(vec![0.1])],
            ),
            (
                "decoder sent an empty PCM block",
                vec![
                    DecoderPoll::Ready(decoded(format)),
                    DecoderPoll::Samples(Vec::new()),
                ],
            ),
            (
                "decoder sent a non-finite PCM sample",
                vec![
                    DecoderPoll::Ready(decoded(format)),
                    DecoderPoll::Samples(vec![f32::NAN]),
                ],
            ),
        ];
        for (expected, script) in cases {
            let (backend, fixture) = fixture_backend(VecDeque::from(script));
            let mut core = WorkerCore::new(backend);
            let (events, received) = channel();
            let positions = PositionLane::default();
            play_fresh(&mut core, &events, &positions, 12);
            drive_steps(&mut core, &events, &positions, 4);

            assert_eq!(
                received.try_iter().collect::<Vec<_>>(),
                [AudioEvent::Failed {
                    generation: 12,
                    message: expected.into(),
                }],
                "{expected}"
            );
            assert!(core.active.is_none(), "{expected}");
            assert!(
                fixture.decoder_stopped.load(Ordering::Acquire),
                "{expected}"
            );
        }
    }

    #[test]
    fn a_full_output_holds_the_decoder_until_its_block_is_written() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let (backend, fixture) = fixture_backend(VecDeque::from([
            DecoderPoll::Ready(decoded(format)),
            DecoderPoll::Samples(vec![0.1; 4]),
            DecoderPoll::End,
        ]));
        let mut core = WorkerCore::new(backend);
        let (events, received) = channel();
        let positions = PositionLane::default();
        fixture.accepts.store(0, Ordering::Release);
        play_fresh(&mut core, &events, &positions, 13);
        drive_steps(&mut core, &events, &positions, 4);

        assert!(
            received.try_recv().is_err(),
            "nothing starts before a sample reaches the output"
        );
        assert!(
            !fixture
                .calls
                .lock()
                .expect("fake output calls")
                .contains(&"play")
        );

        // One sample per write: three writes leave the block's last sample.
        fixture.accepts.store(1, Ordering::Release);
        drive_steps(&mut core, &events, &positions, 3);
        assert!(matches!(
            received.try_recv(),
            Ok(AudioEvent::Started { generation: 13, .. })
        ));
        assert!(
            !fixture
                .calls
                .lock()
                .expect("fake output calls")
                .contains(&"finish_input"),
            "the decoder is not polled while part of its block is unwritten"
        );

        drive_steps(&mut core, &events, &positions, 2);
        assert_eq!(
            fixture.calls.lock().expect("fake output calls").last(),
            Some(&"finish_input")
        );
    }
}
