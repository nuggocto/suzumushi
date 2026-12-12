// SPDX-License-Identifier: Apache-2.0

//! Bounded metadata parsing and helper-process isolation.

use std::borrow::Cow;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use lofty::config::ParseOptions;
use lofty::file::{AudioFile, FileType, TaggedFile, TaggedFileExt};
use lofty::flac::FlacFile;
use lofty::iff::wav::WavFile;
use lofty::mpeg::MpegFile;
use lofty::ogg::VorbisFile;
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, PidfdFlags, Resource, pidfd_open};
use serde::{Deserialize, Serialize};

use crate::audio::StackedId3Footer;
use crate::errors::{AppError, AppResult};
use crate::model::TrackTags;

const ID3V2_FOOTER_LEN: u64 = 10;

const MAX_READ_BYTES: u64 = 8 * 1_048_576;
const MAX_READ_OPERATIONS: u64 = 4_096;
const MAX_HELPER_OUTPUT: usize = 65_536;
const HELPER_TIMEOUT: Duration = Duration::from_secs(3);

/// Metadata seam used to keep scanner tests deterministic.
pub trait MetadataReader {
    /// Returns previously parsed tags without starting a parser or consuming its time budget.
    fn cached(&mut self, _file: &File) -> Option<TrackTags> {
        None
    }

    /// Looks up tags using the scanner's snapshot of this descriptor.
    fn cached_at(&mut self, file: &File, _stat: &rustix::fs::Stat) -> Option<TrackTags> {
        self.cached(file)
    }

    /// Parses a cache miss after the scanner admits it to the parser budget.
    ///
    /// # Errors
    ///
    /// Returns the same bounded diagnostic as [`Self::read`].
    fn read_uncached(
        &mut self,
        file: &File,
        _stat: &rustix::fs::Stat,
    ) -> Result<TrackTags, String> {
        self.read(file)
    }

    /// Reads bounded tags from one already verified regular descriptor.
    ///
    /// # Errors
    ///
    /// Returns a bounded diagnostic when parsing cannot safely produce tags.
    fn read(&mut self, file: &File) -> Result<TrackTags, String>;
}

/// Production reader that owns the kill-and-reap helper lifecycle.
#[derive(Debug, Default)]
pub struct HelperMetadataReader;

impl MetadataReader for HelperMetadataReader {
    fn read(&mut self, file: &File) -> Result<TrackTags, String> {
        parse_in_helper(file).map_err(|error| error.to_string())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HelperReply {
    tags: Option<TrackTags>,
    error: Option<String>,
}

/// Parses a verified descriptor in the isolated helper mode of this executable.
///
/// # Errors
///
/// Returns a helper error for spawn, timeout, crash, oversized/malformed reply,
/// parser refusal, or cleanup failure.
pub fn parse_in_helper(file: &File) -> AppResult<TrackTags> {
    let mut command = Command::new(crate::HELPER_EXECUTABLE);
    command.arg("__metadata-helper");
    run_helper(command, file, HELPER_TIMEOUT)
}

fn run_helper(mut command: Command, file: &File, timeout: Duration) -> AppResult<TrackTags> {
    let mut child = command
        .stdin(Stdio::from(file.try_clone().map_err(|error| {
            AppError::MetadataHelper(format!("cannot duplicate media descriptor: {error}"))
        })?))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| AppError::MetadataHelper(format!("cannot start helper: {error}")))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::MetadataHelper("helper stdout is unavailable".into()))?;
    let reader = thread::Builder::new()
        .name("suzumushi-metadata-output".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            stdout
                .take((MAX_HELPER_OUTPUT + 1) as u64)
                .read_to_end(&mut bytes)
                .map(|_| bytes)
        });
    let reader = match reader {
        Ok(reader) => reader,
        Err(error) => {
            terminate_and_reap(&mut child, None)?;
            return Err(AppError::MetadataHelper(format!(
                "cannot start metadata output reader: {error}"
            )));
        }
    };

    let status = match wait_for_exit(&mut child, timeout) {
        Ok(Some(status)) => status,
        Ok(None) => {
            terminate_and_reap(&mut child, Some(reader))?;
            return Err(AppError::MetadataHelper(
                "helper timed out and was killed and reaped".into(),
            ));
        }
        Err(error) => {
            terminate_and_reap(&mut child, Some(reader))?;
            return Err(error);
        }
    };
    let output = reader
        .join()
        .map_err(|_| AppError::MetadataHelper("helper output reader panicked".into()))?
        .map_err(|error| AppError::MetadataHelper(format!("cannot read helper output: {error}")))?;
    if output.len() > MAX_HELPER_OUTPUT {
        return Err(AppError::MetadataHelper(
            "helper output exceeded 65536 bytes".into(),
        ));
    }
    if !status.success() {
        return Err(AppError::MetadataHelper(format!(
            "helper exited with {status}"
        )));
    }
    parse_reply(&output)
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> AppResult<Option<ExitStatus>> {
    // pidfds arrived in Linux 5.3 and may also be blocked by a sandbox policy.
    let Ok(pidfd) = pidfd_open(Pid::from_child(child), PidfdFlags::empty()) else {
        return wait_for_exit_with_sleep(child, timeout);
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) => {}
            Err(error) => {
                return Err(AppError::MetadataHelper(format!(
                    "cannot wait for helper: {error}"
                )));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let timeout = Timespec {
            tv_sec: i64::try_from(remaining.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(remaining.subsec_nanos()),
        };
        let mut descriptor = [PollFd::new(&pidfd, PollFlags::IN)];
        match poll(&mut descriptor, Some(&timeout)) {
            Ok(0) => return Ok(None),
            Ok(_) => {
                return child.wait().map(Some).map_err(|error| {
                    AppError::MetadataHelper(format!("cannot reap helper: {error}"))
                });
            }
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => {
                return Err(AppError::MetadataHelper(format!(
                    "cannot poll helper process: {error}"
                )));
            }
        }
    }
}

fn wait_for_exit_with_sleep(child: &mut Child, timeout: Duration) -> AppResult<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) => {}
            Err(error) => {
                return Err(AppError::MetadataHelper(format!(
                    "cannot wait for helper: {error}"
                )));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        thread::sleep(remaining.min(Duration::from_millis(5)));
    }
}

fn terminate_and_reap(
    child: &mut Child,
    reader: Option<thread::JoinHandle<std::io::Result<Vec<u8>>>>,
) -> AppResult<()> {
    let kill_error = child
        .kill()
        .err()
        .filter(|error| error.kind() != std::io::ErrorKind::InvalidInput);
    let wait_error = child.wait().err();
    let reader_error = reader.and_then(|reader| match reader.join() {
        Ok(Ok(_)) => None,
        Ok(Err(error)) => Some(format!("output cleanup failed: {error}")),
        Err(_) => Some("output cleanup thread panicked".into()),
    });
    if kill_error.is_none() && wait_error.is_none() && reader_error.is_none() {
        return Ok(());
    }
    let mut details = Vec::new();
    if let Some(error) = kill_error {
        details.push(format!("kill failed: {error}"));
    }
    if let Some(error) = wait_error {
        details.push(format!("reap failed: {error}"));
    }
    if let Some(error) = reader_error {
        details.push(error);
    }
    Err(AppError::MetadataHelper(format!(
        "helper cleanup failed: {}",
        details.join("; ")
    )))
}

/// Runs the internal metadata helper, reading only its inherited standard input descriptor.
#[must_use]
pub fn helper_main() -> i32 {
    // Release builds abort on panic. Answer with an ordinary error reply and
    // exit before that, so a malformed file is a scan warning and never a
    // crash report. The hook also runs first in unwinding builds.
    std::panic::set_hook(Box::new(|_| {
        let _ = emit_reply(&HelperReply {
            tags: None,
            error: Some("metadata parser panicked".into()),
        });
        std::process::exit(0);
    }));
    if let Err(error) = apply_helper_limits() {
        let _ = emit_reply(&HelperReply {
            tags: None,
            error: Some(error),
        });
        return 1;
    }
    let stdin = std::io::stdin();
    let fd = match rustix::io::dup(stdin.as_fd()) {
        Ok(fd) => fd,
        Err(error) => {
            let _ = emit_reply(&HelperReply {
                tags: None,
                error: Some(format!("cannot duplicate input descriptor: {error}")),
            });
            return 1;
        }
    };
    let file = File::from(fd);
    let reply = match parse_reader(file) {
        Ok(tags) => HelperReply {
            tags: Some(tags),
            error: None,
        },
        Err(error) => HelperReply {
            tags: None,
            error: Some(error),
        },
    };
    i32::from(emit_reply(&reply).is_err())
}

/// Exercises the same bounded adapter directly for fuzzing, without filesystem path lookup.
///
/// Parser panics escape so the fuzzer records them; only the helper contains them.
pub fn fuzz_parse(input: &[u8]) {
    let _ = parse_reader(std::io::Cursor::new(input));
}

/// Exercises bounded helper reply framing for fuzzing.
pub fn fuzz_reply(input: &[u8]) {
    if input.len() <= MAX_HELPER_OUTPUT {
        let _ = parse_reply(input);
    }
}

fn parse_reply(output: &[u8]) -> AppResult<TrackTags> {
    let reply: HelperReply = serde_json::from_slice(output).map_err(|error| {
        AppError::MetadataHelper(format!("invalid bounded helper reply: {error}"))
    })?;
    match (reply.tags, reply.error) {
        (Some(tags), None) => Ok(tags),
        (None, Some(error)) => Err(AppError::MetadataHelper(error)),
        _ => Err(AppError::MetadataHelper(
            "helper reply has invalid state".into(),
        )),
    }
}

fn emit_reply(reply: &HelperReply) -> Result<(), String> {
    let bytes = serde_json::to_vec(&reply).map_err(|error| error.to_string())?;
    if bytes.len() > MAX_HELPER_OUTPUT {
        return Err("reply too large".into());
    }
    std::io::stdout()
        .write_all(&bytes)
        .map_err(|error| error.to_string())
}

fn apply_helper_limits() -> Result<(), String> {
    crate::apply_helper_limits(
        "metadata",
        &[
            (Resource::Cpu, 2),
            (Resource::As, 256 * 1_048_576),
            (Resource::Nofile, 16),
            (Resource::Core, 0),
            (Resource::Fsize, 1_048_576),
        ],
    )
}

fn parse_reader<R: Read + Seek>(reader: R) -> Result<TrackTags, String> {
    let reader = BudgetedReader::new(reader)?;
    let source_len = reader.length;
    let options = ParseOptions::new()
        .read_properties(false)
        .read_cover_art(false);
    let mut buffered = BufReader::new(reader);
    let id3_prefix = crate::audio::id3_mp3_prefix(&mut buffered, Some(source_len));
    buffered
        .seek(SeekFrom::Start(0))
        .map_err(|error| error.to_string())?;
    let (file_type, stacked_footers) = match id3_prefix {
        Ok(Some(prefix)) => (FileType::Mpeg, prefix.stacked_footers),
        Ok(None) => {
            let probe = Probe::new(buffered)
                .options(options)
                .guess_file_type()
                .map_err(|error| error.to_string())?;
            let detected = probe
                .file_type()
                .ok_or_else(|| "Unable to determine a format".to_owned())?;
            buffered = probe.into_inner();
            (detected, Vec::new())
        }
        Err(id3_error) => {
            let probe = Probe::new(buffered)
                .options(options)
                .guess_file_type()
                .map_err(|error| error.to_string())?;
            let detected = probe.file_type().ok_or_else(|| id3_error.clone())?;
            if detected == FileType::Mpeg {
                return Err(id3_error);
            }
            buffered = probe.into_inner();
            (detected, Vec::new())
        }
    };
    let tagged: TaggedFile = match file_type {
        FileType::Flac => FlacFile::read_from(&mut buffered, options)
            .map_err(|error| error.to_string())?
            .into(),
        FileType::Mpeg => {
            let mut reader = ElidedFooterReader::new(buffered, source_len, stacked_footers);
            MpegFile::read_from(&mut reader, options)
                .map_err(|error| error.to_string())?
                .into()
        }
        FileType::Vorbis => VorbisFile::read_from(&mut buffered, options)
            .map_err(|error| error.to_string())?
            .into(),
        FileType::Wav => WavFile::read_from(&mut buffered, options)
            .map_err(|error| error.to_string())?
            .into(),
        _ => return Err("unsupported audio format for metadata".into()),
    };
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    Ok(tag.map_or_else(TrackTags::default, |tag| TrackTags {
        artist: tag.artist().map(Cow::into_owned),
        album_artist: tag.get_string(ItemKey::AlbumArtist).map(ToOwned::to_owned),
        album: tag.album().map(Cow::into_owned),
        title: tag.title().map(Cow::into_owned),
    }))
}

/// Masks the `0x10` footer flag and elides the 10-byte `3DI...` footer on
/// stacked `ID3v2.4` tags after the first tag.
///
/// `lofty 0.24.0`'s MPEG reader continues immediately after merging a second
/// `ID3v2` tag without skipping its footer, which otherwise abandons any
/// subsequent stacked tag. Masking the flag as well keeps this reader
/// compatible if a future `lofty` release skips footers on merged tags.
struct ElidedFooterReader<R> {
    inner: R,
    footers: Vec<StackedId3Footer>,
    logical_len: u64,
    logical_pos: u64,
    physical_pos: u64,
}

impl<R> ElidedFooterReader<R> {
    fn new(inner: R, physical_len: u64, footers: Vec<StackedId3Footer>) -> Self {
        let elided = (footers.len() as u64).saturating_mul(ID3V2_FOOTER_LEN);
        Self {
            inner,
            footers,
            logical_len: physical_len.saturating_sub(elided),
            logical_pos: 0,
            physical_pos: 0,
        }
    }

    fn logical_to_physical(&self, logical: u64) -> u64 {
        let mut physical = logical;
        for footer in &self.footers {
            if physical >= footer.footer_start {
                physical += ID3V2_FOOTER_LEN;
            } else {
                break;
            }
        }
        physical
    }
}

impl<R: Read + Seek> Read for ElidedFooterReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.footers.is_empty() {
            return self.inner.read(buffer);
        }
        if buffer.is_empty() || self.logical_pos >= self.logical_len {
            return Ok(0);
        }
        let physical = self.logical_to_physical(self.logical_pos);
        if self.physical_pos != physical {
            self.inner.seek(SeekFrom::Start(physical))?;
            self.physical_pos = physical;
        }
        let mut max_bytes = self.logical_len - self.logical_pos;
        if let Some(next_footer) = self
            .footers
            .iter()
            .find(|footer| footer.footer_start > physical)
        {
            max_bytes = max_bytes.min(next_footer.footer_start - physical);
        }
        let allowed = buffer
            .len()
            .min(usize::try_from(max_bytes).unwrap_or(usize::MAX));
        let read = self.inner.read(&mut buffer[..allowed])?;
        let end = physical + read as u64;
        for footer in &self.footers {
            if footer.flags_offset >= physical && footer.flags_offset < end {
                let index = usize::try_from(footer.flags_offset - physical)
                    .expect("footer flag offset fits read buffer");
                buffer[index] &= !0x10;
            }
        }
        self.physical_pos = end;
        self.logical_pos += read as u64;
        Ok(read)
    }
}

impl<R: Read + Seek> Seek for ElidedFooterReader<R> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        if self.footers.is_empty() {
            return self.inner.seek(position);
        }
        let target = match position {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.logical_pos.checked_add_signed(delta),
            SeekFrom::End(delta) => self.logical_len.checked_add_signed(delta),
        }
        .filter(|target| *target <= self.logical_len)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "metadata seek outside logical input length",
            )
        })?;
        let physical = self.logical_to_physical(target);
        self.inner.seek(SeekFrom::Start(physical))?;
        self.physical_pos = physical;
        self.logical_pos = target;
        Ok(target)
    }
}

struct BudgetedReader<R> {
    inner: R,
    remaining_bytes: u64,
    remaining_operations: u64,
    length: u64,
}

impl<R: Read + Seek> BudgetedReader<R> {
    fn new(mut inner: R) -> Result<Self, String> {
        let current = inner.stream_position().map_err(|error| error.to_string())?;
        let length = inner
            .seek(SeekFrom::End(0))
            .map_err(|error| error.to_string())?;
        inner
            .seek(SeekFrom::Start(current))
            .map_err(|error| error.to_string())?;
        Ok(Self {
            inner,
            remaining_bytes: MAX_READ_BYTES,
            remaining_operations: MAX_READ_OPERATIONS,
            length,
        })
    }

    fn operation(&mut self) -> std::io::Result<()> {
        self.remaining_operations = self
            .remaining_operations
            .checked_sub(1)
            .ok_or_else(|| std::io::Error::other("metadata operation budget exhausted"))?;
        Ok(())
    }
}

impl<R: Read + Seek> Read for BudgetedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.operation()?;
        if self.remaining_bytes == 0 {
            return Err(std::io::Error::other("metadata read budget exhausted"));
        }
        let allowed = buffer
            .len()
            .min(usize::try_from(self.remaining_bytes).unwrap_or(usize::MAX));
        let read = self.inner.read(&mut buffer[..allowed])?;
        self.remaining_bytes -= read as u64;
        Ok(read)
    }
}

impl<R: Read + Seek> Seek for BudgetedReader<R> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.operation()?;
        let next = self.inner.seek(position)?;
        if next > self.length {
            return Err(std::io::Error::other("metadata seek escaped input length"));
        }
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Cursor;
    use std::process::Command;
    use std::time::Duration;

    use super::{parse_reader, run_helper};

    #[test]
    fn parses_all_supported_audio_containers_and_rejects_unsupported_ones() {
        for (name, bytes) in [
            (
                "FLAC",
                include_bytes!("../tests/fixtures/audio/tone.flac").as_slice(),
            ),
            (
                "MP3",
                include_bytes!("../tests/fixtures/audio/tone.mp3").as_slice(),
            ),
            (
                "Ogg",
                include_bytes!("../tests/fixtures/audio/tone.ogg").as_slice(),
            ),
            (
                "WAV",
                include_bytes!("../tests/fixtures/audio/tone.wav").as_slice(),
            ),
        ] {
            parse_reader(Cursor::new(bytes))
                .unwrap_or_else(|error| panic!("parse {name} fixture: {error}"));
        }

        let unknown = parse_reader(Cursor::new(b"not audio at all".as_slice()))
            .expect_err("garbage must be refused");
        assert!(unknown.contains("Unable to determine"), "{unknown}");

        let aiff = b"FORM\x00\x00\x00\x0cAIFFCOMM\x00\x00\x00\x00";
        let unsupported = parse_reader(Cursor::new(aiff.as_slice()))
            .expect_err("AIFF must be refused as unsupported");
        assert!(
            unsupported.contains("unsupported audio format"),
            "{unsupported}"
        );
    }

    fn syncsafe_u32(value: usize) -> [u8; 4] {
        let value = u32::try_from(value).expect("small test ID3 size");
        [
            ((value >> 21) & 0x7f) as u8,
            ((value >> 14) & 0x7f) as u8,
            ((value >> 7) & 0x7f) as u8,
            (value & 0x7f) as u8,
        ]
    }

    fn id3v24_text_tag(frames: &[(&[u8; 4], &str)], with_footer: bool) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, value) in frames {
            let mut payload = Vec::with_capacity(1 + value.len());
            payload.push(3); // UTF-8 encoding
            payload.extend_from_slice(value.as_bytes());
            body.extend_from_slice(*id);
            body.extend_from_slice(&syncsafe_u32(payload.len()));
            body.extend_from_slice(&[0, 0]);
            body.extend_from_slice(&payload);
        }
        let flags = if with_footer { 0x10 } else { 0x00 };
        let size = syncsafe_u32(body.len());
        let mut tag = Vec::with_capacity(10 + body.len() + if with_footer { 10 } else { 0 });
        tag.extend_from_slice(&[b'I', b'D', b'3', 4, 0, flags]);
        tag.extend_from_slice(&size);
        tag.extend_from_slice(&body);
        if with_footer {
            tag.extend_from_slice(&[b'3', b'D', b'I', 4, 0, flags]);
            tag.extend_from_slice(&size);
        }
        tag
    }

    fn mp3_frames_without_id3() -> &'static [u8] {
        let fixture = include_bytes!("../tests/fixtures/audio/tone.mp3");
        let body_len = fixture[6..10]
            .iter()
            .fold(0_usize, |acc, byte| (acc << 7) | usize::from(*byte));
        &fixture[10 + body_len..]
    }

    #[test]
    fn padded_and_stacked_id3v2_mp3s_preserve_metadata_tags() {
        let audio = mp3_frames_without_id3();

        // Single ID3v2.4 tag + exact 16 KiB zero padding + MPEG frames.
        let mut padded = id3v24_text_tag(&[(b"TIT2", "Night Song"), (b"TPE1", "Suzu")], false);
        padded.resize(padded.len() + 16_384, 0);
        padded.extend_from_slice(audio);

        let tags = parse_reader(Cursor::new(padded)).expect("parse 16 KiB padded MP3");
        assert_eq!(tags.title.as_deref(), Some("Night Song"));
        assert_eq!(tags.artist.as_deref(), Some("Suzu"));

        // Three stacked ID3v2.4 tags where tag #2 has a footer + 16 KiB zero padding.
        let mut stacked = id3v24_text_tag(&[(b"TIT2", "Stacked Song")], false);
        stacked.extend_from_slice(&id3v24_text_tag(&[(b"TPE1", "Cricket")], true));
        stacked.extend_from_slice(&id3v24_text_tag(&[(b"TALB", "Night Meadow")], true));
        stacked.resize(stacked.len() + 16_384, 0);
        stacked.extend_from_slice(audio);

        let tags =
            parse_reader(Cursor::new(stacked)).expect("parse stacked padded MP3 with footer");
        assert_eq!(tags.title.as_deref(), Some("Stacked Song"));
        assert_eq!(tags.artist.as_deref(), Some("Cricket"));
        assert_eq!(tags.album.as_deref(), Some("Night Meadow"));

        // Over-limit padding (16 KiB + 1 byte) stays refused, matching the decoder.
        let mut too_much_padding = id3v24_text_tag(&[(b"TIT2", "Too Far")], false);
        too_much_padding.resize(too_much_padding.len() + 16_385, 0);
        too_much_padding.extend_from_slice(audio);

        assert!(
            parse_reader(Cursor::new(too_much_padding)).is_err(),
            "padding beyond 16 KiB must be refused"
        );

        // Five small stacked ID3v2.4 tags stay refused, matching the decoder's 4-tag cap.
        let mut five_tags = Vec::new();
        for title in ["One", "Two", "Three", "Four", "Five"] {
            five_tags.extend_from_slice(&id3v24_text_tag(&[(b"TIT2", title)], false));
        }
        five_tags.extend_from_slice(audio);

        let error = parse_reader(Cursor::new(five_tags))
            .expect_err("five small stacked ID3v2 tags must be refused");
        assert!(error.contains("MPEG Layer III frame"), "{error}");
    }

    #[test]
    fn crashed_helper_is_reaped_and_reported() {
        let file = File::open("/dev/null").expect("open harmless input");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 7"]);

        let error =
            run_helper(command, &file, Duration::from_secs(1)).expect_err("crash must be visible");
        assert!(error.to_string().contains("helper exited with"));
    }

    #[test]
    fn uncooperative_helper_is_killed_and_reaped() {
        let file = File::open("/dev/null").expect("open harmless input");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "while :; do :; done"]);

        let error = run_helper(command, &file, Duration::from_millis(20))
            .expect_err("timeout must be visible");
        assert!(
            error
                .to_string()
                .contains("helper timed out and was killed and reaped")
        );
    }
}
