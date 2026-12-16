# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.4.6] - 2026-12-16

### Fixed

- Closing a detached terminal now ends the player and releases the library
  lock even when the terminal sends no `SIGHUP`. The input reader could
  otherwise keep using a full CPU core after the window closed.
- Desktop controls now report the applied volume, shuffle and repeat settings
  without first sending their previous values.

### Changed

- The spectrum analyzer uses hardware fused multiply-add on compatible x86-64
  CPUs and keeps the portable implementation for other machines.
- Avoid extra path and audio configuration allocations. Share the shuffle,
  session checkpoint and Braille rendering logic.

## [1.4.5] - 2026-12-12

### Fixed

- Reject symlink roots even when the path ends in a slash or `/.`.
- Resume from the beginning when a replacement track ends at or before the
  saved position.
- Rewind the saved position when stopping immediately before quitting or
  after a playback error.
- Keep scanning with a warning if the metadata helper's output thread cannot
  start.

### Changed

- Reuse cached tags across releases with compatible metadata parsers. Scans
  reuse the verified file identity and a buffer for writing cache records.
- Update Serde to 1.0.230 to replace the withdrawn 1.0.229 packages.

### Security

- Update `serde_json` to 1.0.157 to address RUSTSEC-2026-0649,
  RUSTSEC-2026-0650, and RUSTSEC-2026-0659.

## [1.4.4] - 2026-12-03

### Fixed

- Seeking is now rejected while a stop request is still in flight to the audio
  worker, so a seek right after stopping cannot overwrite the playback position
  or leave a stale seek target.
- MP3 playback and metadata scanning now accept up to four stacked leading
  ID3v2 tags and up to 16 KiB of zero padding before the first MPEG Layer III
  frame, including stacked ID3v2.4 tags with footers.
- Session log write warnings on stderr now escape and bound the log path and
  the OS error reason separately, so long or backslash-heavy paths cannot
  truncate the error reason or emit raw terminal control bytes.

### Changed

- Replaced `clap` with a small hand-written `args_os()` parser and dispatched
  metadata parsing directly to FLAC, MP3, Ogg Vorbis, and WAV, reducing the
  stripped Linux release binary from 3.3 MiB to 3.0 MiB while keeping
  PipeWire and ALSA real-time scheduling unchanged.
- Unsupported audio containers renamed to a scanned extension (such as Opus
  renamed to `.ogg`) and ID3v2-prefixed MP3 files exceeding the prefix limits
  now report a bounded metadata warning during scanning instead of masking
  files playback will refuse.
- Reused the decoder helper's PCM receive buffer across blocks and flushed
  decaying spectrum biquad filter states below `1e-30` to zero.

## [1.4.3] - 2026-11-22

### Fixed

- Closing the terminal window ends the player at once again, as it did before
  1.4.2. In 1.4.2 the player could keep running at full CPU on one core with
  its root lock held, so the next launch failed with "root writer lease is
  already held". The 1.4.2 `SIGHUP` handler sent the player back into
  crossterm 0.29's input reader, which retries a hung-up terminal forever.
  `SIGHUP` now keeps its default action again. The next launch uses the last
  saved Queue, track, and position. During playback, a moving position is
  saved about every five seconds.
- Drawing and restoring the terminal now discard output once a write reports
  that the terminal is gone. This can happen when the player and terminal
  emulator both shut down. Error messages no longer panic when stderr is closed.
- The final checkpoint is written before desktop controls shut down, so a slow
  session bus cannot keep it from being saved.
- A metadata cache full of records for deleted or changed files no longer
  blocks new records. Before, such a start read fresh tags and then saved an
  empty cache.

### Changed

- The metadata cache holds up to 50,000 files, up from 10,000. It also limits
  tag text to 16 MiB and caps the size of the encoded JSON.
- The metadata cache is no longer rewritten when nothing in it changed.
- Desktop controls rebuild their published state when the player changes,
  including when shuffle rebuilds the play order.
- The 1.4.2 notes overstated the shuffle change. Advancing reuses the tracked
  shuffle position, but finding that track in the Queue is still a linear scan
  of at most 10,000 items.

## [1.4.2] - 2026-11-22

### Fixed

- `SIGTERM`, `SIGHUP`, and `SIGINT` now trigger an orderly shutdown that
  restores terminal modes and saves the resume checkpoint instead of leaving
  the terminal in raw mode and alternate screen.
- Failed launches, unsupported session schema versions, missing tracks, and
  partial session restores leave the saved `state/session.json` file untouched
  until you edit the Queue.
- CBR MP3 duration estimation and seeking now subtract leading ID3v2 tag bytes
  before probing and seeking, fixing inflated durations and seek offsets on
  MP3 files with large embedded tags or cover art.
- Helper processes now clamp their `RLIMIT_CPU` and `RLIMIT_AS` caps against
  inherited soft and hard limits instead of failing with `EPERM` under stricter
  container, systemd, or shell `ulimit` environments.
- Hardened `install.sh` against partial-download truncation on the final line
  by wrapping the entrypoint call in `{ main "$@"; }`, and expanded installer
  verification to test every byte offset of the final line.

### Changed

- Shuffle playback now advances in O(1) via a tracked cursor instead of
  scanning the shuffle order on each track change.
- Removed a redundant full library sort at the end of scanning (entries are
  already emitted in natural traversal order) and avoided extra per-read work
  in the decoder when no hidden FLAC headers are active.
- Documented the one-minute per-startup metadata budget, preserved session
  checkpoint behavior, and signal-triggered shutdown in the README and
  architecture guide.

## [1.4.1] - 2026-11-21

### Fixed

- Resizing the terminal during playback no longer aborts the track when
  `SIGWINCH` interrupts the decoder output poller.
- An interrupted poll while asking the terminal for its background color at
  startup now retries polling instead of falling through into a blocking read
  past the 300 ms deadline.
- Terminal integration tests detach from an inherited controlling `/dev/tty`
  when run from an interactive terminal, and avoid a redraw race on static
  startup cells.

### Changed

- Removed the leftover `async-io` and `futures-lite` dependencies and their
  extra reactor thread; the D-Bus startup timeout now uses `zruntime`, already
  provided by `zbus` 6.
- Release builds optimize for size (`opt-level = "s"`), reducing the stripped
  Linux binary by about 1 MiB (~23%).
- Metadata cache saves estimate their buffer size from entry count instead of
  reserving the full 4 MiB ceiling unconditionally.
- Bound the metadata helper process lifetime to its parent with
  `PR_SET_PDEATHSIG`, matching the audio decoder helper.

## [1.4.0] - 2026-11-12

### Fixed

- On a light terminal, the moon, the fireflies, the stalk lights, and the
  progress rail's light no longer vanish into the background, and the elapsed
  time is readable. The Player asks the terminal for its background color and
  draws deeper versions of its colors on a light one. The faintest glow fades
  into the background instead of turning into dark specks.
- The unplayed dots of the progress rail show on a dark terminal. Their color
  almost matched the background.
- Fireflies no longer stutter when they lift off at a pause or fly home at a
  resume, and both flights are shorter. The Player draws them at about 60
  frames per second instead of 20 and 30, and each flight eases in and out over
  1.2 seconds. A light moves one or two braille dots per frame instead of up to
  six, and the meadow is whole again 1.6 seconds after resuming instead of 1.7.

### Added

- `background = "auto"`, `"dark"`, or `"light"` in `config.toml`. `auto` asks
  the terminal and falls back to `COLORFGBG`, then to dark.

### Security

- Updated `rustix` to 1.1.6 for RUSTSEC-2026-0486, an unsound xattr call.
  Suzumushi's own code doesn't call the affected functions.

## [1.3.0] - 2026-11-10

### Fixed

- Resizing the terminal beyond about 105,000 cells (for example 500x250 on a
  zoomed-out 5K display) no longer ends the session. The player follows any
  terminal size.
- `suzumushi diagnose | head` and `suzumushi --help | head` no longer panic when
  the reader closes the pipe early.
- Log lines carry a UTC timestamp, and a failed session logs its error.
- The key guide lines up every description in one column.
- Scan warnings name the built-in limit that stopped the scan, such as
  `built-in file count limit reached`, instead of a config key.

### Changed

- `config.toml` holds only `theme`, `default_view`, and the `[scan]` options
  `cross_mounts`, `follow_file_symlinks`, and `ignore_hidden_audio`. Capacity
  limits, the memory budget, and the logging queue settings are compiled in.
  Existing files keep loading and their retired keys are ignored.
- Removed `state/now-playing.json`. Nothing in Suzumushi read it, and MPRIS
  publishes the same information. The file is deleted at the next start.
- The resume checkpoint is written only when it changes, instead of every five
  seconds while the queue is not empty.
- Removed the per-user lock and its `XDG_RUNTIME_DIR` requirement. Each root
  still admits one player; a second player on another root takes an MPRIS
  instance name.
- Replaced the threaded, rotating logger and the `tracing` crates with a small
  synchronous file logger that keeps one 1 MiB archive.
- The MPRIS worker sleeps until the player state changes instead of waking
  every 25 ms, and the audio worker checks in every 100 ms while paused instead
  of every 5 ms.
- A first scan of a large library shows a running track count on the terminal.
- Release builds use fat LTO and abort on panic. A panic hook restores the
  terminal first, and helper processes exit quietly instead of aborting.
- Audio output renders F32, I16, I24, and I32 samples. Devices that offered only
  other formats need a server or plug layer that converts.
- Dependencies are no longer pinned to exact versions; `Cargo.lock` pins them.
- Built with Rust 1.99.1.

## [1.2.2] - 2026-10-27

### Added

- Install with `curl -fsS https://suzumushi.org/install.sh | sh`. The installer
  puts `suzumushi` and `suzu` in `~/.local/bin` without sudo, checks the archive
  against its recorded SHA-256, and runs nothing if the download stops partway.
  Each release now publishes its `install.sh`.

### Changed

- Migrated desktop controls to zbus 6 and its async API, removing the unmaintained
  zbus_names, zvariant, and zvariant_derive dependencies. Updated rustix to 1.1.5
  for the new runtime, and added an isolated live D-Bus regression test.
- Built final track entries during scanning instead of retaining an intermediate
  model and converting it afterward, with memory accounting updated accordingly.
- Removed unused terminal dimensions, unreachable audio-runtime states, and
  repeated queue byte checks while preserving startup reservations and limits.
- Shared terminal-test setup without removing behavior coverage, and strengthened
  the cache read-only check to detect identical rewrites as well as changed contents.

## [1.2.1] - 2026-10-01

### Fixed

- Showed every character of wide and combining titles and artist names in
  the Player. Japanese, Chinese, emoji, and accented names lost characters
  since 1.2.0 because the title was drawn one character per cell.
- Muting, unmuting, and volume changes now glide over 8 ms instead of cutting
  the sound at once, and muted audio keeps its place in the track.
- A seek that reaches the end of a track, even while an earlier seek is still
  restarting the decoder, now finishes the track and moves on instead of
  reporting that the track contains no audio.
- Held seeking stays silent until it settles: an intermediate position can no
  longer briefly start playing while a later seek is pending.
- Corrected the parser isolation notes, which still described a 16-band
  analyzer.

## [1.2.0] - 2026-09-30

### Added

- Turned the Player into a night meadow around Suzu. Each of 32 frequency
  bands is a hairline grass stalk tipped with a glowing light that the music
  throws up and gravity brings back, in pastels from peach for bass through
  rose and lilac to mint for treble. On pause the lights lift off as blinking fireflies and
  drift around Suzu. On resume they keep drifting while home gently draws them
  in, gliding back in a wave from bass to treble as their stalks grow up to
  catch them. When playback stops, the meadow settles into dewy grass.
- Filled the room above the title in a tall Player with a night sky: faint
  twinkling stars and a crescent moon that crosses the sky as the track plays.
  Paused fireflies drift up among the stars.
- Drew the progress line as a firefly's path through the dew: a beaded trail
  in the meadow's pastels behind a small light that breathes while playing and
  blinks firefly yellow while paused, with faint dew ahead. The light glides
  continuously instead of jumping cell by cell, and the elapsed time takes its
  color.

### Changed

- Analyzed the spectrum in 32 bands with full level resolution, normalized
  against a slowly relaxing loudness reference so quiet and loud recordings
  move across the same range.
- Redrew about 30 times per second while the meadow moves, 20 while fireflies
  drift, and at the previous rate once everything is still.
- Combined the Player's state and volume on one line to give the meadow room.

## [1.1.8] - 2026-09-30

### Fixed

- Removed the crackling, static-like noise when Space or play-pause is held or
  pressed rapidly. Since 1.1.7 each toggle reached the audio device at once, and
  toggles faster than one device cycle emitted millisecond fragments of audio.
  The backend stream now stays running through rapid toggles.
- Removed the click at every pause, resume, track start, seek, and stop: output
  now fades in and out over 8 ms instead of cutting abruptly.
- Held seeking stays quiet and restarts the decoder once at the final position,
  instead of tearing down and rebuilding the audio stream on every key repeat.

## [1.1.7] - 2026-09-30

### Fixed

- Kept play, pause, stop, and navigation requests in order when several arrive
  before the audio worker acknowledges the previous one. A pause followed
  quickly by play now resumes, a double play-pause toggle returns to playing,
  and Next or Previous pressed while a paused track is still loading keeps it
  paused. Play and pause while a track loads now choose how it starts instead
  of being refused.
- Made Previous return to the track before a playing item that was removed
  from the Queue, instead of following the Queue selection.
- Stopped an ignored hidden directory beyond `scan.max_depth` from ending the
  scan early and hiding the visible tracks after it.
- Kept playback, seeking, and metadata helpers working after the session's
  working directory is deleted.
- Reported a muted player's desktop-control volume as 0, and paused playback
  when a desktop client sets the playback rate to 0, as MPRIS requires.

### Changed

- Removed unused internal state: the active lease's runtime path and the
  playlist name retained by path classification.
- Let the metadata fuzz target report parser panics directly, and checked each
  scan limit against what the scan retains rather than only its completeness.
- Bounded every CLI test command, including output held open by its
  descendants, by one deadline, and ran each in its own process group so a
  timeout cleans up the whole command.

## [1.1.6] - 2026-09-23

### Fixed

- Kept playback, seeking, and metadata reads working after the installed
  executable is replaced while a session is open. Helpers now start from the
  running image instead of its installed path, which a package upgrade deletes.
- Reported misused `init` arguments as argument errors instead of configuration
  errors, and unsafe log storage as a root problem instead of a lock failure.

### Changed

- Removed the unused path-based `scan` and `scan_with_options` entry points.
- Checked the queue item size against the configured byte accounting at compile
  time, and replaced duplicated bounded-text and lint-workaround code with the
  shared helpers.
- Stopped counting file symlinks as mount decisions, since they make none.
- Removed tests that repeated other coverage or asserted copy text, merged the
  overlapping natural-order tests, and renamed tests whose names overstated
  their checks. Added a regression for helpers started after an upgrade.

## [1.1.5] - 2026-09-15

### Fixed

- Kept stereo and multichannel output aligned during audio underruns by
  publishing and consuming complete frames.
- Preserved paused playback when seeking exactly to a track's end and advancing
  to the next track or repeating the current one.

### Changed

- Separated browser/search, queue, and playback state into focused modules.
  Queue operations own duplicate checks, limits, identity counters, and shuffle
  updates; playback transitions reset track timing together.
- Replaced side-effecting boolean chains and nested decoder-header writes with
  explicit steps, and simplified desktop volume rounding.
- Strengthened logging shutdown and queue-drop tests, checked decoded sample
  content after seeks in every supported container, and removed assertions
  that could not establish the behavior they claimed to test.

## [1.1.4] - 2026-09-12

### Fixed

- Preserved the final audio buffer before reporting track completion, using
  backend playback timing and a drain deadline that resets on pause and resume.
- Kept newly loaded tracks silent until playback is requested, including next,
  previous, and seeking while paused on native PipeWire.
- Kept desktop play/pause and resume working after the queue is cleared while
  its current track remains active.
- Counted rejected paths against the scan entry limit so overlong filenames
  cannot bypass the enumeration budget.
- Rejected unsupported WAV channel counts before Symphonia parses them,
  preventing the malformed-header overflow found by decoder fuzzing.

### Added

- Included the Nix flake in a stable release, with both `suzumushi` and `suzu`
  commands and package installation checks.
- Added regressions for output draining, paused callbacks, desktop controls
  after queue removal, rejected scan entries, and malformed WAV headers.

### Changed

- Built Linux release archives with Rust 1.98.1 while retaining Rust 1.95 as
  the minimum supported version.

## [1.1.3] - 2026-09-05

### Fixed

- Counted audio underruns when the decoder falls behind after all committed
  samples have played. Explicit decoder completion keeps normal end-of-track
  silence out of the underrun count.

### Changed

- Cached metadata for unchanged files across terminal sessions, avoiding a new
  parser process per cached track. The disposable private cache is bounded to
  4 MiB and 10,000 entries; changed files are reparsed and diagnose only reads it.
- Parked the audio worker while no track is active, eliminating its idle polling.
- Limited position-only now-playing file updates to once per second while
  preserving immediate control changes and the existing idle heartbeat.
- Removed duplicate playlist membership storage, unused track generations and
  serialization derives, trivial wrappers, and the unused live-rescan reservation.
  Memory validation now reserves one index plus explicit parser and cache space.
- Removed tests that only repeated assignments or snapshot coverage. Strengthened
  scanner limit assertions and added cache, state-write, and underrun regressions.
- Replaced terminal-test busy polling with readiness waits and ensured test child
  processes are killed and reaped when an assertion fails.

## [1.1.2] - 2026-09-05

### Fixed

- Stopped previous playback before reporting a failed track replacement, so a
  missing or changed next file cannot leave audio playing behind an error state.
- Matched seek targets to the decoder protocol's microsecond precision so
  successful seeks keep updating playback progress and saved positions.
- Rendered progress safely for valid tracks shorter than one millisecond.
- Restarted the completed last track from the beginning when Play is pressed.
- Preserved the next queue item when the playing item and earlier entries are
  removed while playback continues.
- Retained admitted tracks when directory enumeration reaches its entry or
  path-byte limit, while continuing to enforce the remaining scan budgets.
- Cancelled session-bus connection setup after two seconds so an unresponsive
  desktop service cannot indefinitely block terminal startup.
- Updated rtrb to 0.3.5 in both dependency lockfiles for RUSTSEC-2026-0274.

## [1.1.1] - 2026-08-18

### Fixed

- Materialised the pinned Rust toolchain in one process before the parallel
  `cargo install` steps in the release workflow, eliminating the rustup
  download race that failed the 1.1.0 release run.

## [1.1.0] - 2026-08-18

### Changed

- Updated Symphonia to 0.6.1 for its malformed-input hardening and decoder fixes.
- Limited cumulative metadata-helper work to one minute per scan, then continued
  discovery with filename-only entries and one visible warning.
- Removed unused canonical-path, source-path, media-ID, mount-status, and scanner
  counter data from the retained library index.
- Replaced internal symlink policy, scan progress, and log-record lifecycle
  boolean pairs with enums while keeping version-1 configuration files
  compatible.
- Disabled release-tool caching, stopped checkout credential persistence, and
  moved the validated release version out of inline shell expansion.
- Preferred CPAL's native PipeWire backend with RTKit scheduling when available,
  while retaining ALSA as the fallback backend.
- Removed bounded audio-event backpressure so terminal event delivery cannot
  stall the PCM-producing worker.

### Fixed

- Opened the output stream at the track's own sample rate when the device
  advertises only its current graph rate, so 44.1 kHz tracks keep playing on a
  48 kHz PipeWire graph instead of being refused as unsupported.
- Kept recoverable CPAL XRUN, device-change, and real-time-denial reports from
  terminating playback, counting and logging each one while preserving fatal
  stream-error handling.
- Counted and logged genuine PCM-ring underruns without treating expected
  end-of-track padding as a dropout, rate limiting the reports so a sustained
  dropout cannot rotate the bounded log files clean of other records.

## [1.0.2] - 2026-08-13

### Changed

- Marked the application crate as non-publishable through Cargo.
- Removed per-comparison allocations from natural path sorting without changing
  its numeric, case, or raw-byte tie breakers.
- Added compact starting inputs for every fuzz target so clean checkouts begin
  with valid configuration, protocol, path, terminal, and audio samples.
- Limited CI to pull requests and `shrek` pushes, cancelled superseded runs,
  and reused pruned Rust dependency builds from the default branch without
  caching workspace or incremental artifacts.
- Replaced metadata-helper sleep polling with Linux process-descriptor
  notification while retaining bounded cleanup and a compatibility fallback.
- Reduced release binary size with ThinLTO, one code-generation unit, and
  symbol stripping while preserving panic unwinding.

### Fixed

- Deduplicated hard-linked paths by verified device and inode so every name
  shares one asset, one metadata parse, and one Queue identity.
- Updated the parser-isolation contract to include the fixed 16-band analyzer
  that runs inside the allocation-free audio callback.

## [1.0.1] - 2026-08-12

### Added

- Added a compact, dependency-free 16-band spectrum to the Player that follows
  the played PCM and clears cleanly on pause or stop.

### Fixed

- Preserved the visible energy of stereo-width and opposite-polarity audio by
  combining independently filtered channel energy instead of averaging the
  stereo waveforms before analysis.

## [1.0.0] - 2026-08-12

### Added

- Published the verified `suzumushi-bin` package to AUR for Arch Linux.
- Added session-only Library folder collapse without hiding search results or
  changing the Queue or playback.

### Changed

- Aligned the Library, Player, and Queue panel titles to the top-left edge.
- Marked the focused panel with `>` and a bold single-line border instead of
  changing the border shape.
- Made `Enter` play or pause outside Library and separated footer bindings with
  calm middle dots, with distinct `p` previous and `n` next labels.

### Fixed

- Prevented the same underlying audio asset from being added to the Queue more
  than once while keeping playlist insertion atomic.
- Cleared transient informational footer notices after three seconds while
  keeping warnings and errors visible.
- Made release publication read annotated notes from GitHub without checking
  executable source into the write-capable job.
- Updated artifact transfer actions to their pinned Node 24 releases.

## [1.0.0-rc.1] - 2026-08-11

### Added

- Added tag-driven, checksummed Linux release archives built with Rust 1.97.1.
- Added the canonical `suzumushi` executable and relative `suzu -> suzumushi` packaging symlink to release archives.

### Fixed

- Kept unsupported AAC and M4A files out of the library while retaining Ogg audio discovered through the `.oga` extension.
- Made atomic state writes skip a bounded number of abandoned temporary names without deleting unknown files.
- Released root and active-session leases explicitly before closing their descriptors so concurrent same-process handoffs remain deterministic.

## [0.4.0] - 2026-08-10

### Added

- Added one MPRIS identity for the active terminal session with global media-key and `playerctl` control for playback, navigation, seeking, volume, shuffle, and repeat.
- Added bounded text metadata and generation-aware track identities without artwork or file URLs.
- Added a complete built-in key guide, explicit empty and failure guidance, command version output, and clearer initialization instructions.
- Added a reproducible local-install check that installs the current checkout, initializes a root, and scans a real fixture through the installed binary.

### Changed

- Routed every desktop control through the existing app-owned actions and published app state through a capacity-one latest projection instead of creating a second playback state.
- Made Space respond immediately by removing the unused command-palette leader delay. Released configuration containing the old timeout remains narrowly compatible.
- Stored metadata once per canonical asset and gave contextual library and playlist entries a direct immutable relationship to it.
- Named informational, warning, and error notices in text and kept loading, playback, help, empty, and small-terminal states useful at the supported minimum size.

### Fixed

- Made the MPRIS worker release its D-Bus connection and join promptly when the terminal quits.
- Preserved paused and stopped playback across MPRIS navigation, kept paused tracks pausable, advanced oversized relative seeks like Next, and ignored oversized absolute positions.
- Made the CPAL stream lifecycle idempotent so consecutive navigation while paused cannot fail by pausing an inactive replacement stream.

## [0.3.0] - 2026-08-10

### Added

- Added a nested local library and folder-playlist browser backed by the existing descriptor-rooted scan index.
- Added bounded local search over metadata, filenames, and relative paths.
- Added app-owned queue selection, insertion, removal, reordering, and clearing with checked item and byte limits.
- Added basic `1.0x` play, pause, stop, next, previous, and automatic queue advancement.
- Added one isolated Symphonia decoder, one CPAL output path, a lock-free PCM ring, and deterministic fake-device tests.
- Added verified MP3, FLAC, WAV/PCM, and Ogg/Vorbis compatibility fixtures and a bounded decoder fuzz target.
- Added volume, mute, five-second seeking, progress, shuffle, and repeat off/queue/one.
- Added a bounded, private, versioned `state/now-playing.json` playback projection.
- Added bounded automatic restoration of the last Queue, current track, and playback position in a paused state.
- Added an original terminal-native Suzu animation that dances during playback and rests in every non-playing state.

### Changed

- Made local search linear in retained field bytes per query update and clarified its modal quit keys.
- Simplified the terminal to three full-height Library, Player, and Queue panels, with the Player receiving half the terminal width.
- Terminal startup now transfers its single scan result into the event loop before drawing the library.
- Reduced configuration to behavior that exists today; later phases will add settings with their features.
- Renamed the root mutation lease to the root writer lease to match its remaining state and logging role.
- Completed the Player panel with title, creator, progress, elapsed and total time, volume, mute, playback state, shuffle, and repeat.
- Made Enter start a newly queued selection when playback is idle while retaining normal append behavior during playback.
- Made next, previous, shuffle, and repeat controls permanently visible in the terminal footer.
- Made repeat control permanently visible and named whole-Queue repetition `queue`.
- Omitted the creator line when a track has no artist or album-artist metadata.

### Fixed

- Bounded playback-state identity fields for their worst-case JSON escaping and kept a five-second heartbeat while the TUI is alive.
- Published a final stopped state after event-loop failures whenever the state directory remains writable.
- Discarded decoder preroll on seeks and ordered reliable restart events against coalesced position updates.
- Coalesced held-arrow seek targets so decoder restarts cannot block the terminal, overwrite the newest target, or swallow pause and resume.
- Preserved shuffle history across queue edits and started new shuffled playlists at their first selected track without skipping the rest.
- Kept long timeline text visible at 80 columns and removed a scheduler-dependent PTY assertion.

### Removed

- Removed cover discovery, artwork state directories, artwork configuration, and every planned artwork cache, MPRIS art URL, and notification image requirement.
- Removed Kitty, Sixel, and iTerm2 probing, terminal image protocol state, and the terminal capability fuzz target.
- Removed the visualizer and tag-editing roadmap, configuration, backup tree, and mutation-journal plans.
- Removed the obsolete standalone documentation set and `SECURITY.md`; current contracts live in the project source of truth, with one focused parser-isolation decision.

## [0.2.0] - 2026-08-10

### Added

- Initial Rust package with a canonical `suzumushi` command and library target.
- Command-line help for the canonical executable.
- Reproducible formatting, linting, test, and MSRV checks through `mise` and CI.
- Safe root initialization with strict configuration, private state, logs, and backup storage.
- Descriptor-rooted local media diagnostics for library files, folder playlists, file symlinks, artwork candidates, metadata, and bounded warnings.
- Per-root mutation and per-user active-TUI lock primitives with verified runtime storage.
- Dependency security checks and bounded fuzz targets for current untrusted-input boundaries.
- Root security policy with private reporting guidance and the current trust-boundary register.
- A keyboard-only terminal interface with four focused panels, a compact help bar, deterministic small-terminal fallback, and clean `q` exit.
- Bounded private file logging with record truncation, counted queue drops, and retained-size rotation.
- Bounded terminal image-capability discovery with safe fallback when terminals or multiplexers do not answer.

### Changed

- Kept Now Playing and Art together in the middle column, with Queue using the full-height right panel.
- Centered panel titles and kept their labels stationary while focus moves.
- Defined Now Playing as a compact track identity and Art as the persistent cover, album, playback, progress, timer, and visualizer surface.

### Fixed

- Skipped hidden directory subtrees before their descendants can consume scan budgets.
- Rendered malformed command-line arguments with one clean error prefix.
- Prevented FIFO and raced special-file entries from blocking media scans, configuration loading, or repeated root initialization.
- Reported exact nested paths when repeated initialization encounters an invalid directory or file.
- Rejected process budgets that cannot hold both scan indexes and the required scanner/parser scratch space.
- Removed repeated full asset searches from scanning and large-library diagnostics.
- Applied deterministic natural ordering to each nested path component before the exact raw-path tie-breaker.
- Rendered invalid Linux filename bytes with reversible terminal-safe escapes distinct from literal escape text.
- Kept terminal capability replies out of keyboard input by issuing one query and accepting only a complete response frame.
- Drained and joined the owned logging worker before reporting background failures, emitted dropped-record warnings outside the lossy queue, and pruned archives above lowered retention settings.
- Resolved invalid, modified, and double-Space leader sequences to one action without accepting modified chord keys.
- Bounded both terminal cell buffers before initial allocation and resize, with clean restoration when a reported terminal size exceeds the UI reservation.
- Required initialization to verify and acquire the root writer lease before repairing an existing root.
- Reserved the terminal session's six-descriptor startup peak before opening locks or log storage.
- Disabled embedded cover-art parsing during text-only metadata scans.
- Kept the selected root descriptor and filesystem identity pinned across configuration, locking, scanning, and logging for the whole command or terminal session.
