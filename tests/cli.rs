// SPDX-License-Identifier: Apache-2.0

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child as ProcessChild, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{CWD, Mode, OFlags, mkfifoat};
use rustix::process::{PidfdFlags, pidfd_open};
use rustix::process::{Signal, kill_process, kill_process_group};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{LocalModes, Pid, Winsize, tcgetattr, tcsetwinsize};
use tempfile::TempDir;

const FOCUSED_PLAYER: &[u8] = b"> Player";
const FOCUSED_QUEUE: &[u8] = b"> Queue";
const FIRST_QUEUE_ITEM: &[u8] = b"1. Night";
/// The unplayed dew on an idle progress rail, as drawn for a dark and for a
/// light background in 24-bit color. ratatui sets the foreground together
/// with the default background.
const NIGHT_DEW: &[u8] = b"38;2;69;72;75;49m";
const DAY_DEW: &[u8] = b"38;2;181;183;185;49m";
const BACKGROUND_QUERY: &[u8] = b"\x1b]11;?";

// Assertions must not leave a terminal process or its leases alive.
struct Child {
    process: Option<ProcessChild>,
    exited: OwnedFd,
}

impl std::ops::Deref for Child {
    type Target = ProcessChild;
    fn deref(&self) -> &ProcessChild {
        self.process.as_ref().expect("owned test child")
    }
}

impl std::ops::DerefMut for Child {
    fn deref_mut(&mut self) -> &mut ProcessChild {
        self.process.as_mut().expect("owned test child")
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(process) = &mut self.process {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

trait SpawnOwned {
    fn spawn_owned(&mut self) -> std::io::Result<Child>;
}

impl SpawnOwned for Command {
    fn spawn_owned(&mut self) -> std::io::Result<Child> {
        let mut process = self.spawn()?;
        match pidfd_open(Pid::from_child(&process), PidfdFlags::empty()) {
            Ok(exited) => Ok(Child {
                process: Some(process),
                exited,
            }),
            Err(error) => {
                let _ = process.kill();
                let _ = process.wait();
                Err(error.into())
            }
        }
    }
}

fn wait_readable(fd: impl AsFd, deadline: Instant) {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec {
            tv_sec: i64::try_from(remaining.as_secs()).expect("bounded test timeout"),
            tv_nsec: i64::from(remaining.subsec_nanos()),
        };
        match poll(&mut [PollFd::new(&fd, PollFlags::IN)], Some(&timeout)) {
            Ok(_) => return,
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => panic!("wait for test readiness: {error}"),
        }
    }
}

#[test]
fn help_succeeds_and_names_the_canonical_command() {
    let output = output_with_timeout(Command::new(env!("CARGO_BIN_EXE_suzumushi")).arg("--help"));

    assert!(
        output.status.success(),
        "--help failed with status {}",
        output.status
    );

    let stdout = String::from_utf8(output.stdout).expect("help output should be valid UTF-8");

    assert!(
        stdout.contains("Usage: suzumushi"),
        "help did not name the canonical command:\n{stdout}"
    );
    assert!(
        stdout.contains("--help"),
        "help did not describe its help option:\n{stdout}"
    );
    assert!(
        output.stderr.is_empty(),
        "--help wrote to stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn version_succeeds_without_selecting_a_root() {
    let output =
        output_with_timeout(Command::new(env!("CARGO_BIN_EXE_suzumushi")).arg("--version"));

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).expect("version output is UTF-8"),
        format!("suzumushi {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(output.stderr, b"");
}

#[test]
fn internal_audio_helper_decodes_only_its_inherited_descriptor() {
    let fixture = File::open("tests/fixtures/audio/tone.flac").expect("open audio fixture");
    let output = output_with_input(
        Command::new(env!("CARGO_BIN_EXE_suzumushi")).arg("__audio-decode-helper"),
        Stdio::from(fixture),
    );

    assert!(output.status.success(), "helper status: {}", output.status);
    assert_eq!(output.stderr, b"");
    assert!(output.stdout.starts_with(b"SUZPCM02"));
    assert_eq!(&output.stdout[8..12], &48_000_u32.to_le_bytes());
    assert_eq!(&output.stdout[12..14], &2_u16.to_le_bytes());
    assert_eq!(&output.stdout[14..16], &[0, 0]);
    assert!(u64::from_le_bytes(output.stdout[16..24].try_into().expect("duration")) > 0);
    assert_eq!(
        u64::from_le_bytes(output.stdout[24..32].try_into().expect("position")),
        0
    );
    assert_eq!(&output.stdout[output.stdout.len() - 4..], &[0, 0, 0, 0]);
    assert!(output.stdout.len() < 128 * 1_024);
}

#[test]
fn helpers_do_not_need_the_working_directory() {
    let temp = TempDir::new().expect("temporary directory");
    let working = temp.path().join("deleted");
    fs::create_dir(&working).expect("working directory");
    let fixture = File::open("tests/fixtures/audio/tone.flac").expect("open audio fixture");

    // A session whose working directory was deleted still restarts decoders.
    let output = output_with_input(
        Command::new("sh").args([
            OsStr::new("-c"),
            OsStr::new(r#"cd "$0" && rmdir "$0" && exec "$1" __audio-decode-helper"#),
            working.as_os_str(),
            OsStr::new(env!("CARGO_BIN_EXE_suzumushi")),
        ]),
        Stdio::from(fixture),
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!working.exists());
    assert!(output.stdout.starts_with(b"SUZPCM02"));
    assert_eq!(&output.stdout[output.stdout.len() - 4..], &[0, 0, 0, 0]);
}

#[test]
fn command_deadline_covers_descendants_holding_its_output() {
    let started = Instant::now();
    // The shell exits at once, but its background child keeps both pipes open.
    let result = std::panic::catch_unwind(|| {
        output_with_timeout(Command::new("sh").args(["-c", "sleep 30 & exit 0"]))
    });

    assert!(result.is_err(), "a held output pipe must fail the deadline");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn bare_command_requires_a_selected_root() {
    let temp = TempDir::new().expect("temporary directory");
    let output = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .current_dir(temp.path())
            .env_remove("SUZUMUSHI_ROOT"),
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 error");
    assert!(stderr.contains("suzumushi init ./suzumushi"), "{stderr}");
}

#[test]
fn unresponsive_session_bus_does_not_prevent_terminal_use_or_shutdown() {
    let fixture = Fixture::new();
    let bus_path = fixture.temp.path().join("bus");
    let listener = UnixListener::bind(&bus_path).expect("isolated bus");
    listener.set_nonblocking(true).expect("bounded accept");
    let (mut master, mut child) = spawn_in_pty(
        fixture.command().env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", bus_path.display()),
        ),
        80,
        24,
    );

    // The listener accepts no authentication data. Its open socket stays alive
    // through startup and shutdown, so only the player's deadline can unblock it.
    read_pty_until_with_timeout(&mut master, &mut child, b"Library", Duration::from_secs(5));
    let (mut connection, _) = listener.accept().expect("player contacted the fake bus");
    connection
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read deadline");
    let mut authentication = Vec::new();
    connection
        .read_to_end(&mut authentication)
        .expect("timed-out connection was closed");
    assert!(authentication.starts_with(b"\0AUTH"));
    master.write_all(b"q").expect("quit");
    read_pty_to_exit(&mut master, &mut child);
    let log = fs::read_to_string(fixture.root.join("logs/suzumushi.log")).expect("startup log");
    assert!(log.contains("session bus connection timed out"), "{log}");
}

#[test]
fn terminal_session_restores_the_pty_and_holds_the_root_lease() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    seed_old_log_archives(root);

    let (mut master, mut child) = fixture.spawn_terminal();
    let mut transcript = read_pty_until(&mut master, &mut child, b"Library");

    master.write_all(b"?").expect("open terminal help");
    transcript.extend(read_pty_until(&mut master, &mut child, b"quit anywhere"));
    master.write_all(b"\x1b").expect("close terminal help");
    transcript.extend(read_pty_until(&mut master, &mut child, b"Library"));

    master.write_all(b"\t").expect("send focus key");
    transcript.extend(read_pty_until(&mut master, &mut child, FOCUSED_PLAYER));
    assert!(byte_contains(&transcript, "·".as_bytes()));

    let second = output_with_timeout(&mut fixture.command());
    assert!(!second.status.success());
    let conflict = String::from_utf8(second.stderr).expect("UTF-8 lock error");
    assert!(
        conflict.contains("root writer lease is already held"),
        "{conflict}"
    );

    master.write_all(b"q").expect("send quit key");
    transcript.extend(read_pty_to_exit(&mut master, &mut child));
    assert!(byte_contains(&transcript, b"\x1b[?1049h"));
    assert!(byte_contains(&transcript, b"\x1b[?1049l"));
    assert!(!byte_contains(&transcript, b"terminal session starting"));

    let current = root.join("logs/suzumushi.log");
    let log = fs::read_to_string(&current).expect("read current log");
    let first = log.lines().next().expect("a startup record");
    // 2026-11-10T04:20:00Z INFO terminal session starting
    assert_eq!(first.len(), 51, "{first}");
    assert!(
        first.ends_with("Z INFO terminal session starting"),
        "{first}"
    );
    assert!(
        log.contains("INFO terminal session stopped cleanly"),
        "{log}"
    );
    assert_eq!(
        fs::metadata(&current)
            .expect("current log metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(root.join("logs/suzumushi.log.1").is_file());
    for index in 2..=4 {
        assert!(
            !root.join(format!("logs/suzumushi.log.{index}")).exists(),
            "archive {index} from an older release is removed"
        );
    }

    suzumushi::locks::RootWriterLease::acquire(root).expect("root lease is released after quit");
    suzumushi::init::initialize(root)
        .expect("the persistent root lock remains an owned initialization entry");
}

#[test]
fn terminal_user_can_search_and_build_a_queue_without_audio() {
    let fixture = Fixture::new();
    fixture.add_tagged_track("JDR/Campaign One/night.mp3");

    let (mut master, mut child) = fixture.spawn_terminal();
    let mut transcript = read_pty_until(&mut master, &mut child, b"Night Song");

    master
        .write_all(b"/Night\r")
        .expect("search for and queue the track");
    transcript.extend(read_pty_until(&mut master, &mut child, FIRST_QUEUE_ITEM));
    resize_terminal(&master, &child, 81, 24);
    transcript.extend(read_pty_until(&mut master, &mut child, b"Queue"));

    master.write_all(b"\t\t").expect("focus the queue");
    transcript.extend(read_pty_until(&mut master, &mut child, FOCUSED_QUEUE));
    master.write_all(b"d").expect("remove the queued track");
    transcript.extend(read_pty_until(&mut master, &mut child, b"Queue is empty"));

    master.write_all(b"q").expect("quit the terminal");
    transcript.extend(read_pty_to_exit(&mut master, &mut child));
    assert!(byte_contains(&transcript, b"JDR"));
    assert!(byte_contains(&transcript, b"Campaign"));
    assert!(byte_contains(&transcript, b"\x1b[?1049l"));
    assert!(
        !fixture.root.join("state/session.json").exists(),
        "an emptied queue leaves nothing to resume"
    );
    assert!(!fixture.root.join("state/now-playing.json").exists());
}

#[test]
fn terminal_user_can_collapse_and_expand_a_library_folder() {
    let fixture = Fixture::new();
    fixture.add_tagged_track("JDR/Campaign One/night.mp3");

    let (mut master, mut child) = fixture.spawn_terminal();
    read_pty_until(&mut master, &mut child, b"Night Song");

    master
        .write_all(b"kk\r")
        .expect("select and collapse the JDR folder");
    read_pty_until(&mut master, &mut child, "▸".as_bytes());

    master.write_all(b"\r").expect("expand the JDR folder");
    read_pty_until(&mut master, &mut child, "▾".as_bytes());

    master.write_all(b"q").expect("quit the terminal");
    let transcript = read_pty_to_exit(&mut master, &mut child);
    assert!(byte_contains(&transcript, b"\x1b[?1049l"));
}

#[test]
fn terminal_reopens_the_last_queue_without_autoplay() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    fixture.add_tagged_track("night.mp3");

    let (mut first_master, mut first) = fixture.spawn_terminal();
    read_pty_until(&mut first_master, &mut first, b"Night Song");
    first_master.write_all(b"\r").expect("queue the track");
    read_pty_until(&mut first_master, &mut first, FIRST_QUEUE_ITEM);
    first_master
        .write_all(b"q")
        .expect("close the first session");
    read_pty_to_exit(&mut first_master, &mut first);

    let cache_path = root.join("state/metadata.jsonl");
    let cache = fs::read(&cache_path).expect("terminal startup saves metadata cache");
    assert!(
        cache
            .windows(b"Night Song".len())
            .any(|bytes| bytes == b"Night Song")
    );
    // An identical rewrite keeps the bytes, so compare the file's identity too:
    // a replacement changes the inode and an in-place write the modification time.
    let identity = |path: &std::path::Path| {
        let metadata = fs::metadata(path).expect("cache metadata");
        (
            metadata.ino(),
            metadata.modified().expect("cache modification time"),
        )
    };
    let cache_identity = identity(&cache_path);
    let diagnosis = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("--root")
            .arg(root)
            .arg("diagnose"),
    );
    assert!(diagnosis.status.success());
    assert_eq!(
        fs::read(&cache_path).expect("cache remains"),
        cache,
        "diagnose must not change cache contents"
    );
    assert_eq!(
        identity(&cache_path),
        cache_identity,
        "diagnose must not rewrite cache"
    );

    let saved: serde_json::Value = serde_json::from_slice(
        &fs::read(root.join("state/session.json")).expect("read saved session"),
    )
    .expect("saved session is valid JSON");
    assert_eq!(saved["queue_entry_ids"].as_array().map(Vec::len), Some(1));

    let (mut second_master, mut second) = fixture.spawn_terminal();
    let mut transcript = read_pty_until(&mut second_master, &mut second, b"Stopped");
    second_master
        .write_all(b"q")
        .expect("close restored session");
    transcript.extend(read_pty_to_exit(&mut second_master, &mut second));

    assert!(byte_contains(&transcript, b"Night"));
    assert!(byte_contains(&transcript, b"Stopped"));

    let saved: serde_json::Value = serde_json::from_slice(
        &fs::read(root.join("state/session.json")).expect("read final session"),
    )
    .expect("final session is valid JSON");
    assert_eq!(saved["queue_entry_ids"].as_array().map(Vec::len), Some(1));
}

#[test]
#[ignore = "requires a real Linux default audio output device"]
fn terminal_user_can_play_a_queued_file_on_the_real_device() {
    let fixture = Fixture::new();
    fs::copy(
        "tests/fixtures/audio/tone.mp3",
        fixture.root.join("audio/library/tone.mp3"),
    )
    .expect("copy playable fixture");
    let real_runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .expect("real-device QA requires XDG_RUNTIME_DIR");

    let (mut master, mut child) = spawn_in_pty(
        fixture.command().env("XDG_RUNTIME_DIR", real_runtime),
        160,
        24,
    );
    let mut transcript = read_pty_until(&mut master, &mut child, b"tone");
    master
        .write_all(b"\r")
        .expect("queue and start the selected track");
    transcript.extend(read_pty_until(&mut master, &mut child, b"4800"));
    master.write_all(b"q").expect("quit terminal");
    transcript.extend(read_pty_to_exit(&mut master, &mut child));

    assert!(byte_contains(&transcript, b"4800"));
    assert!(byte_contains(&transcript, b"\x1b[?1049l"));
}

#[test]
fn a_very_large_terminal_keeps_the_session_running() {
    let fixture = Fixture::new();

    let (mut master, mut child) = fixture.spawn_terminal();
    let mut transcript = read_pty_until(&mut master, &mut child, b"Library");

    // 1.2.2 exited here: 500x250 needed more than its fixed 8 MiB of buffers.
    resize_terminal(&master, &child, 500, 250);
    // Wait for a frame that reaches row 250. A key pressed before it lands in
    // the redraw after the resize, which skips blank cells and splits the
    // focus marker from its title.
    transcript.extend(read_pty_until(&mut master, &mut child, b"\x1b[250;"));
    master.write_all(b"\t").expect("focus the Player");
    transcript.extend(read_pty_until(&mut master, &mut child, FOCUSED_PLAYER));

    resize_terminal(&master, &child, 80, 24);
    // Wait for the clear that starts the 80x24 redraw, then one more frame.
    // crossterm 0.29 can hold back a key that arrives in the same wakeup as
    // the resize signal until the next keypress.
    transcript.extend(read_pty_until(&mut master, &mut child, b"\x1b[2J"));
    transcript.extend(read_pty_until(&mut master, &mut child, b"\x1b[?25l"));
    master.write_all(b"q").expect("quit");
    let (tail, status) = read_pty_to_status(&mut master, &mut child);
    transcript.extend(tail);
    assert!(status.success(), "{status}");
    assert!(byte_contains(&transcript, b"\x1b[?1049l"));
}

#[test]
fn the_player_takes_light_colors_from_the_terminal_reply() {
    let fixture = Fixture::new();
    let mut command = fixture.command();
    command
        .env("COLORTERM", "truecolor")
        .env_remove("COLORFGBG");
    let (mut master, mut child) = spawn_in_pty(&mut command, 80, 24);
    read_pty_until(&mut master, &mut child, BACKGROUND_QUERY);

    // Read as keys, this reply would open search (/), type into it, and
    // toggle repeat (r).
    master
        .write_all(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[?62;22c")
        .expect("answer as a light terminal");
    let mut transcript = read_pty_until(&mut master, &mut child, DAY_DEW);
    master.write_all(b"\t").expect("focus the Player");
    transcript.extend(read_pty_until(&mut master, &mut child, FOCUSED_PLAYER));
    master.write_all(b"q").expect("quit");
    transcript.extend(read_pty_to_exit(&mut master, &mut child));

    assert!(!byte_contains(&transcript, NIGHT_DEW));
    assert!(
        !byte_contains(&transcript, b"Type to search"),
        "the reply opened search"
    );
    assert!(
        !byte_contains(&transcript, b"Repeat queue"),
        "the reply toggled repeat"
    );
    let log = fs::read_to_string(fixture.root.join("logs/suzumushi.log")).expect("read log");
    assert!(
        log.contains("player colors for a light background (#ffffff)"),
        "{log}"
    );
}

#[test]
fn without_a_color_reply_colorfgbg_then_dark_decide() {
    for (colorfgbg, expected, unexpected) in [
        (Some("0;15"), DAY_DEW, NIGHT_DEW),
        (None, NIGHT_DEW, DAY_DEW),
    ] {
        let fixture = Fixture::new();
        let mut command = fixture.command();
        command
            .env("COLORTERM", "truecolor")
            .env_remove("COLORFGBG");
        if let Some(value) = colorfgbg {
            command.env("COLORFGBG", value);
        }
        let (mut master, mut child) = spawn_in_pty(&mut command, 80, 24);
        read_pty_until(&mut master, &mut child, BACKGROUND_QUERY);
        // Like GNU screen: device attributes, but no background color.
        let asked = Instant::now();
        master
            .write_all(b"\x1b[?62;22c")
            .expect("answer only the device attributes");
        let mut transcript = read_pty_until(&mut master, &mut child, expected);
        assert!(
            asked.elapsed() < Duration::from_millis(250),
            "the end marker, not the timeout, ended the exchange"
        );
        master.write_all(b"q").expect("quit");
        transcript.extend(read_pty_to_exit(&mut master, &mut child));
        assert!(!byte_contains(&transcript, unexpected), "{colorfgbg:?}");
    }
}

#[test]
fn a_chosen_background_or_mono_theme_asks_the_terminal_nothing() {
    for (config, expected) in [
        ("background = \"light\"\n", Some(DAY_DEW)),
        ("background = \"dark\"\n", Some(NIGHT_DEW)),
        ("theme = \"mono\"\n", None),
    ] {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("config.toml"), config).expect("write config");
        let mut command = fixture.command();
        command
            .env("COLORTERM", "truecolor")
            .env_remove("COLORFGBG");
        let (mut master, mut child) = spawn_in_pty(&mut command, 80, 24);
        let mut transcript = read_pty_until(&mut master, &mut child, b"Library");
        if let Some(dew) = expected {
            read_pty_into_until(&mut master, &mut child, &mut transcript, dew);
        }
        master.write_all(b"q").expect("quit");
        transcript.extend(read_pty_to_exit(&mut master, &mut child));
        assert!(!byte_contains(&transcript, BACKGROUND_QUERY), "{config}");
        if expected.is_none() {
            assert!(!byte_contains(&transcript, b"38;2;"), "mono draws no color");
        }
    }
}

#[test]
fn fifo_log_entry_never_blocks_terminal_startup() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let fifo = root.join("logs/suzumushi.log");
    mkfifoat(CWD, &fifo, Mode::from_raw_mode(0o600)).expect("create log FIFO");
    let _reader = rustix::fs::open(
        &fifo,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .expect("hold FIFO reader");

    let output = output_with_timeout(&mut fixture.command());
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 logging error");
    assert!(stderr.contains("single-link regular file"), "{stderr}");
    suzumushi::locks::RootWriterLease::acquire(root)
        .expect("root lease is released after startup failure");
}

#[test]
fn diagnose_output_into_a_closed_pipe_is_not_an_error() {
    let fixture = Fixture::new();
    fixture.add_tagged_track("night.mp3");
    let (reader, writer) = std::io::pipe().expect("pipe");
    // The reader is gone before the first write, as with `diagnose | head -0`.
    drop(reader);

    let output = Command::new(env!("CARGO_BIN_EXE_suzumushi"))
        .arg("--root")
        .arg(&fixture.root)
        .arg("diagnose")
        .stdin(Stdio::null())
        .stdout(writer)
        .output()
        .expect("run diagnose");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}: {stderr}", output.status);
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn sigterm_restores_terminal_modes_and_saves_session() {
    let fixture = Fixture::new();
    fixture.add_tagged_track("night.mp3");

    let (mut master, mut child) = fixture.spawn_terminal();
    let mut transcript = read_pty_until(&mut master, &mut child, b"Night Song");
    master.write_all(b"\r").expect("queue the track");
    read_pty_into_until(&mut master, &mut child, &mut transcript, FIRST_QUEUE_ITEM);

    let during = tcgetattr(&master).expect("termios during raw mode");
    assert!(
        !during.local_modes.contains(LocalModes::ICANON),
        "raw mode disables canonical input while running"
    );

    let raw_pid = i32::try_from(child.id()).expect("child PID fits i32");
    let pid = Pid::from_raw(raw_pid).expect("child PID is positive");
    kill_process(pid, Signal::TERM).expect("send SIGTERM");

    transcript.extend(read_pty_to_exit(&mut master, &mut child));
    let after = tcgetattr(&master).expect("termios after SIGTERM");
    assert!(
        after.local_modes.contains(LocalModes::ICANON)
            && after.local_modes.contains(LocalModes::ECHO),
        "SIGTERM must restore terminal canonical and echo modes: {:?}",
        after.local_modes
    );
    assert!(
        byte_contains(&transcript, b"\x1b[?1049l"),
        "SIGTERM must leave alternate screen"
    );
    let saved: serde_json::Value = serde_json::from_slice(
        &fs::read(fixture.root.join("state/session.json")).expect("saved session after SIGTERM"),
    )
    .expect("valid session JSON");
    assert_eq!(saved["queue_entry_ids"].as_array().map(Vec::len), Some(1));
}

/// No controlling terminal and no signal. Crossterm can spin inside poll
/// after the master closes, so a flag checked by the event loop is not enough.
#[test]
fn detached_terminal_hangup_releases_the_root_without_a_signal() {
    let fixture = Fixture::new();
    fixture.add_tagged_track("night.mp3");
    let (mut master, mut child) = fixture.spawn_terminal();
    read_pty_until(&mut master, &mut child, b"Night Song");
    // Let the player enter its input wait before taking the terminal away.
    std::thread::sleep(Duration::from_millis(25));
    drop(master);
    wait_for_exit(&mut child, Duration::from_secs(2));
    suzumushi::locks::RootWriterLease::acquire(&fixture.root)
        .expect("a closed terminal must not keep the library locked");
}

/// A controlling terminal normally sends SIGHUP to the foreground group.
#[test]
fn closing_the_terminal_ends_the_player_and_keeps_its_session() {
    use std::os::unix::process::ExitStatusExt as _;

    let fixture = Fixture::new();
    fixture.add_tagged_track("night.mp3");

    let (mut master, mut child) = fixture.spawn_terminal();
    let mut transcript = read_pty_until(&mut master, &mut child, b"Night Song");
    master.write_all(b"\r").expect("queue the track");
    read_pty_into_until(&mut master, &mut child, &mut transcript, FIRST_QUEUE_ITEM);

    let raw_pid = i32::try_from(child.id()).expect("child PID fits i32");
    let pid = Pid::from_raw(raw_pid).expect("child PID is positive");
    kill_process(pid, Signal::HUP).expect("deliver the terminal hangup");
    let status = wait_for_exit(&mut child, Duration::from_secs(3));

    assert_eq!(
        status.signal(),
        Some(Signal::HUP.as_raw()),
        "a hangup ends the player at once, got {status}"
    );
    let saved: serde_json::Value = serde_json::from_slice(
        &fs::read(fixture.root.join("state/session.json")).expect("saved session"),
    )
    .expect("valid session JSON");
    assert_eq!(saved["queue_entry_ids"].as_array().map(Vec::len), Some(1));
    suzumushi::locks::RootWriterLease::acquire(&fixture.root)
        .expect("the next session can take the root lease");
}

#[test]
fn failed_launch_and_inconclusive_restore_preserve_saved_session() {
    let fixture = Fixture::new();
    let track = fixture.root.join("audio/library/night.mp3");
    fixture.add_tagged_track("night.mp3");

    // Save a session with one track.
    let (mut master, mut child) = fixture.spawn_terminal();
    let mut transcript = read_pty_until(&mut master, &mut child, b"Night Song");
    master.write_all(b"\r").expect("queue the track");
    read_pty_into_until(&mut master, &mut child, &mut transcript, FIRST_QUEUE_ITEM);
    master.write_all(b"q").expect("quit");
    read_pty_to_exit(&mut master, &mut child);

    let session_path = fixture.root.join("state/session.json");
    let saved_bytes = fs::read(&session_path).expect("saved session");

    // Temporarily move the track away and launch without a TTY (fails entering raw mode).
    // Mirror `spawn_in_pty`: only wrap in `setsid` when this test process has `/dev/tty`,
    // so sandboxes without `setsid` or `/dev/tty` run the binary directly.
    let moved = fixture.root.join("night.mp3.bak");
    fs::rename(&track, &moved).expect("temporarily move track");
    let run_without_tty = || {
        if File::open("/dev/tty").is_ok() {
            let mut command = Command::new("setsid");
            command
                .arg("--wait")
                .arg("--")
                .arg(env!("CARGO_BIN_EXE_suzumushi"))
                .arg("--root")
                .arg(&fixture.root)
                .env("XDG_RUNTIME_DIR", &fixture.runtime)
                .env("TERM", "xterm-256color")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .env_remove("NO_COLOR");
            output_with_timeout(&mut command)
        } else {
            let mut command = fixture.command();
            output_with_timeout(&mut command)
        }
    };
    let failed = run_without_tty();
    assert!(!failed.status.success(), "non-TTY launch should fail");
    assert_eq!(
        fs::read(&session_path).expect("session must survive failed launch"),
        saved_bytes
    );

    // Put the track back and verify the saved queue restores cleanly.
    fs::rename(&moved, &track).expect("restore track");
    let (mut master, mut child) = fixture.spawn_terminal();
    let mut transcript = read_pty_until(&mut master, &mut child, b"Stopped");
    master.write_all(b"q").expect("quit");
    transcript.extend(read_pty_to_exit(&mut master, &mut child));
    assert!(byte_contains(&transcript, b"1."));
    assert!(byte_contains(&transcript, b"Night"));
    assert!(!byte_contains(&transcript, b"Queue is empty"));

    // An unsupported session version must also survive a failed launch untouched.
    let future_session =
        br#"{"version":2,"queue_entry_ids":[1],"current_index":0,"position_ms":0}"#;
    fs::write(&session_path, future_session).expect("write future version session");
    fs::set_permissions(&session_path, fs::Permissions::from_mode(0o600))
        .expect("private session permissions");
    let failed = run_without_tty();
    assert!(!failed.status.success());
    assert_eq!(
        fs::read(&session_path).expect("unsupported version session must survive"),
        future_session
    );
}

#[test]
fn helpers_succeed_under_stricter_inherited_cpu_limit() {
    let fixture = Fixture::new();
    let mp3 = fixture.root.join("audio/library/tone.mp3");
    fs::copy("tests/fixtures/audio/tone.mp3", &mp3).expect("copy audio fixture");
    let exe = env!("CARGO_BIN_EXE_suzumushi");

    let mut diagnose = Command::new("sh");
    diagnose.args([
        "-c",
        r#"ulimit -S -t 10 && ulimit -H -t 10 && exec "$1" --root "$2" diagnose"#,
        "sh",
        exe,
    ]);
    diagnose.arg(&fixture.root);
    let output = output_with_timeout(&mut diagnose);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "diagnose failed under strict CPU limit: {stderr}"
    );
    assert!(stdout.contains("warnings: 0"), "{stdout}");

    let mut decode = Command::new("sh");
    decode.args([
        "-c",
        r#"ulimit -S -t 10 && ulimit -H -t 10 && exec "$1" __audio-decode-helper 0 < "$2""#,
        "sh",
        exe,
    ]);
    decode.arg(&mp3);
    let output = output_with_timeout(&mut decode);
    assert!(
        output.status.success(),
        "decoder helper failed under strict CPU limit: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.starts_with(b"SUZPCM02"),
        "decoder helper must emit PCM header under strict CPU limit"
    );
}

#[test]
fn invalid_arguments_have_one_clean_error_prefix() {
    let output = output_with_timeout(Command::new(env!("CARGO_BIN_EXE_suzumushi")).arg("init"));

    assert_eq!(output.status.code(), Some(2));
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).expect("argument error should be valid UTF-8");
    assert!(
        stderr.starts_with("error: one or more required arguments were not provided"),
        "{stderr:?}"
    );
    assert_eq!(stderr.matches("error:").count(), 1, "{stderr:?}");
    assert!(!stderr.contains("invalid config"), "{stderr:?}");
    assert!(!stderr.contains(r"\x0A"), "{stderr:?}");
    assert!(stderr.ends_with('\n'));

    let temp = TempDir::new().expect("temporary directory");
    let output = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("--root")
            .arg(temp.path())
            .arg("init")
            .arg(temp.path().join("root")),
    );
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).expect("argument error should be valid UTF-8");
    assert!(
        stderr.starts_with("error: `init` takes its destination as a positional path"),
        "{stderr:?}"
    );
    assert!(
        !temp.path().join("root").exists(),
        "rejected init writes nothing"
    );
}

#[test]
fn init_and_diagnose_work_through_the_real_executable() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("root");
    let init = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .args(["init", root.to_str().expect("UTF-8 fixture path")]),
    );
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let init_stdout = String::from_utf8(init.stdout).expect("init output is UTF-8");
    assert!(init_stdout.contains("add audio below"), "{init_stdout}");
    assert!(
        init_stdout.contains("suzumushi --root <ROOT>"),
        "{init_stdout}"
    );
    let root_lock = root.join(".suzumushi-root.lock");
    let lock_identity = fs::read(&root_lock).expect("initialization leaves the owned root lock");

    fs::write(root.join("audio/library/tagged.mp3"), id3_fixture()).expect("write tagged fixture");
    let playlist = root.join("audio/playlists/links");
    fs::create_dir(&playlist).expect("create playlist");
    symlink(
        root.join("audio/library/tagged.mp3"),
        playlist.join("tagged.mp3"),
    )
    .expect("create file symlink");
    symlink(
        root.join("audio/library/missing.mp3"),
        playlist.join("broken.mp3"),
    )
    .expect("create broken symlink");

    let diagnose = output_with_timeout(Command::new(env!("CARGO_BIN_EXE_suzumushi")).args([
        "diagnose",
        "--root",
        root.to_str().expect("UTF-8 fixture path"),
    ]));
    assert!(
        diagnose.status.success(),
        "{}",
        String::from_utf8_lossy(&diagnose.stderr)
    );
    let stdout = String::from_utf8(diagnose.stdout).expect("diagnose output is UTF-8");
    for expected in [
        "assets: 1",
        "tracks: 2",
        "Calm Artist - Night Song",
        "BrokenSymlink",
    ] {
        assert!(stdout.contains(expected), "missing {expected:?}:\n{stdout}");
    }
    assert_eq!(
        fs::read(&root_lock).expect("root lock remains after diagnostics"),
        lock_identity,
        "diagnose must not claim the writer lease"
    );
}

#[test]
fn helpers_still_start_after_the_installed_executable_is_replaced() {
    use std::os::fd::AsRawFd;

    let binary = std::path::Path::new(env!("CARGO_BIN_EXE_suzumushi"));
    let temp = TempDir::new_in(binary.parent().expect("binary directory"))
        .expect("temporary directory on the executable's filesystem");
    let root = temp.path().join("root");
    initialize_root(&root);
    fs::write(root.join("audio/library/tagged.mp3"), id3_fixture()).expect("write tagged fixture");

    // A package upgrade unlinks the running file, so /proc/self/exe then names
    // "<path> (deleted)". Run the executable through a held descriptor to the
    // unlinked name: metadata tags appear only if the helper still starts.
    // A hard link avoids opening the image for writing, which parallel test
    // subprocesses could inherit across fork and cause ETXTBSY during exec.
    let installed = temp.path().join("suzumushi");
    fs::hard_link(binary, &installed).expect("install executable link");
    let running_image = File::open(&installed).expect("hold the installed image");
    fs::remove_file(&installed).expect("replace the installed executable");
    let executable = format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        running_image.as_raw_fd()
    );

    let diagnose = output_with_timeout(Command::new(executable).args([
        OsStr::new("diagnose"),
        OsStr::new("--root"),
        root.as_os_str(),
    ]));

    assert!(
        diagnose.status.success(),
        "{}",
        String::from_utf8_lossy(&diagnose.stderr)
    );
    let stdout = String::from_utf8(diagnose.stdout).expect("diagnose output is UTF-8");
    assert!(stdout.contains("Calm Artist - Night Song"), "{stdout}");
    assert!(!stdout.contains("MetadataRead"), "{stdout}");
}

#[test]
fn missing_root_reports_how_to_initialize_it() {
    let temp = TempDir::new().expect("temporary directory");
    let output = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("diagnose")
            .current_dir(temp.path())
            .env_remove("SUZUMUSHI_ROOT"),
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 error");
    assert!(stderr.contains("suzumushi init ./suzumushi"));
}

#[test]
fn diagnostics_never_emit_raw_terminal_escape_bytes() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("root");
    let init = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("init")
            .arg(&root),
    );
    assert!(init.status.success());
    fs::write(root.join("audio/library/bad\u{1b}[31m.mp3"), b"not media")
        .expect("write hostile filename fixture");

    let output = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("diagnose")
            .arg("--root")
            .arg(&root),
    );
    assert!(output.status.success());
    assert!(!output.stdout.contains(&0x1b));
    assert!(!output.stderr.contains(&0x1b));
}

#[test]
fn native_linux_paths_do_not_require_utf8() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join(OsString::from_vec(b"root-\xff".to_vec()));
    let init = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("init")
            .arg(&root),
    );
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );

    let diagnose = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("diagnose")
            .arg("--root")
            .arg(&root),
    );
    assert!(
        diagnose.status.success(),
        "{}",
        String::from_utf8_lossy(&diagnose.stderr)
    );
    assert!(String::from_utf8(diagnose.stdout).is_ok());
}

#[test]
fn fifo_media_targets_never_wait_for_a_writer() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("root");
    let init = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("init")
            .arg(&root),
    );
    assert!(init.status.success());

    let fifo = temp.path().join("media.fifo");
    mkfifoat(CWD, &fifo, Mode::from_raw_mode(0o600)).expect("create media FIFO");
    symlink(&fifo, root.join("audio/library/song.mp3")).expect("create FIFO symlink");

    let output = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("diagnose")
            .arg("--root")
            .arg(&root),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 diagnostics");
    assert!(stdout.contains("NonRegularTarget"), "{stdout}");
}

#[test]
fn fifo_config_never_waits_for_a_writer() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("root");
    let init = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("init")
            .arg(&root),
    );
    assert!(init.status.success());

    fs::remove_file(root.join("config.toml")).expect("remove regular config");
    mkfifoat(CWD, root.join("config.toml"), Mode::from_raw_mode(0o600))
        .expect("create config FIFO");

    let output = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("diagnose")
            .arg("--root")
            .arg(&root),
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 error");
    assert!(stderr.contains("single-link regular file"), "{stderr}");
}

#[test]
fn fifo_readme_never_blocks_repeated_initialization() {
    let temp = TempDir::new().expect("temporary directory");
    let root = temp.path().join("root");
    let init = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("init")
            .arg(&root),
    );
    assert!(init.status.success());

    let readme = root.join("audio/playlists/demo/README.txt");
    fs::remove_file(&readme).expect("remove regular README");
    mkfifoat(CWD, &readme, Mode::from_raw_mode(0o644)).expect("create README FIFO");

    let output = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("init")
            .arg(&root),
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 error");
    assert!(stderr.contains("not a regular file"), "{stderr}");
    assert!(
        stderr.contains(readme.to_string_lossy().as_ref()),
        "{stderr}"
    );
}

fn initialize_root(root: &std::path::Path) {
    let output = output_with_timeout(
        Command::new(env!("CARGO_BIN_EXE_suzumushi"))
            .arg("init")
            .arg(root),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn seed_old_log_archives(root: &std::path::Path) {
    for index in 1..=4 {
        let archive = root.join(format!("logs/suzumushi.log.{index}"));
        fs::write(&archive, b"old archive").expect("seed old log archive");
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o600))
            .expect("make old archive private");
    }
}

/// An initialized root beside a private runtime directory for terminal runs.
struct Fixture {
    temp: TempDir,
    root: PathBuf,
    runtime: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().expect("temporary directory");
        let root = temp.path().join("root");
        initialize_root(&root);
        let runtime = temp.path().join("runtime");
        fs::create_dir(&runtime).expect("create runtime directory");
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700))
            .expect("make runtime directory private");
        Self {
            temp,
            root,
            runtime,
        }
    }

    /// Writes the tagged "Night Song" fixture below the library.
    fn add_tagged_track(&self, relative: &str) {
        let path = self.root.join("audio/library").join(relative);
        fs::create_dir_all(path.parent().expect("track directory"))
            .expect("create library folders");
        fs::write(path, id3_fixture()).expect("write tagged fixture");
    }

    /// A terminal-session command isolated from the caller's session bus.
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_suzumushi"));
        command
            .arg("--root")
            .arg(&self.root)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("TERM", "xterm-256color")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("NO_COLOR");
        command
    }

    fn spawn_terminal(&self) -> (File, Child) {
        spawn_in_pty(&mut self.command(), 80, 24)
    }
}

/// Starts `command` on a fresh pseudoterminal and returns its master side.
fn spawn_in_pty(command: &mut Command, width: u16, height: u16) -> (File, Child) {
    let (master, slave) = open_test_pty(width, height);
    // Reset `SIGHUP` to its default action so hangup tests stay independent of
    // a test runner that ignores it (for example under `nohup` or a background
    // supervisor). When the runner has `/dev/tty`, also start a new session
    // because crossterm queries `/dev/tty` before `stdout` for terminal size,
    // which would hide test PTY resizes.
    let mut launch = if File::open("/dev/tty").is_ok() {
        let mut detached = Command::new("setsid");
        detached
            .args(["--", "env", "--default-signal=HUP", "--"])
            .arg(command.get_program());
        detached
    } else {
        let mut reset = Command::new("env");
        reset
            .args(["--default-signal=HUP", "--"])
            .arg(command.get_program());
        reset
    };
    launch.args(command.get_args());
    if let Some(dir) = command.get_current_dir() {
        launch.current_dir(dir);
    }
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => launch.env(key, value),
            None => launch.env_remove(key),
        };
    }
    let child = launch
        .stdin(Stdio::from(duplicate_file(&slave)))
        .stdout(Stdio::from(duplicate_file(&slave)))
        .stderr(Stdio::from(slave))
        .spawn_owned()
        .expect("start terminal session");
    (master, child)
}

fn open_test_pty(width: u16, height: u16) -> (File, File) {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
        .expect("open pseudoterminal");
    grantpt(&master).expect("grant pseudoterminal");
    unlockpt(&master).expect("unlock pseudoterminal");
    let name = ptsname(&master, Vec::new()).expect("resolve pseudoterminal slave");
    let path = std::path::Path::new(OsStr::from_bytes(name.to_bytes()));
    let slave = rustix::fs::open(
        path,
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .expect("open pseudoterminal slave");
    tcsetwinsize(
        &slave,
        Winsize {
            ws_row: height,
            ws_col: width,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .expect("set pseudoterminal size");
    rustix::fs::fcntl_setfl(&master, OFlags::NONBLOCK).expect("make master nonblocking");
    (File::from(master), File::from(slave))
}

fn resize_terminal(master: &File, child: &Child, width: u16, height: u16) {
    tcsetwinsize(
        master,
        Winsize {
            ws_row: height,
            ws_col: width,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .expect("resize pseudoterminal");
    let raw_pid = i32::try_from(child.id()).expect("child PID fits i32");
    let pid = Pid::from_raw(raw_pid).expect("child PID is positive");
    kill_process(pid, Signal::WINCH).expect("deliver terminal resize");
}

fn duplicate_file(file: &File) -> File {
    File::from(rustix::io::dup(file).expect("duplicate pseudoterminal descriptor"))
}

fn read_pty_until(master: &mut File, child: &mut Child, needle: &[u8]) -> Vec<u8> {
    read_pty_until_with_timeout(master, child, needle, Duration::from_secs(2))
}

fn read_pty_into_until(master: &mut File, child: &mut Child, bytes: &mut Vec<u8>, needle: &[u8]) {
    read_pty_into_until_with_timeout(master, child, bytes, needle, Duration::from_secs(2));
}

fn read_pty_until_with_timeout(
    master: &mut File,
    child: &mut Child,
    needle: &[u8],
    timeout: Duration,
) -> Vec<u8> {
    let mut bytes = Vec::new();
    read_pty_into_until_with_timeout(master, child, &mut bytes, needle, timeout);
    bytes
}

fn read_pty_into_until_with_timeout(
    master: &mut File,
    child: &mut Child,
    bytes: &mut Vec<u8>,
    needle: &[u8],
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        read_available(master, bytes);
        if byte_contains(bytes, needle) {
            return;
        }
        if let Some(status) = child.try_wait().expect("inspect terminal child") {
            panic!(
                "terminal exited before UI with {status}: {}",
                String::from_utf8_lossy(bytes)
            );
        }
        wait_readable(&*master, deadline);
    }
    child.kill().expect("kill timed-out terminal");
    child.wait().expect("reap timed-out terminal");
    panic!(
        "terminal did not render {:?}: {}",
        String::from_utf8_lossy(needle),
        String::from_utf8_lossy(bytes)
    );
}

fn read_pty_to_exit(master: &mut File, child: &mut Child) -> Vec<u8> {
    let (bytes, status) = read_pty_to_status(master, child);
    assert!(status.success(), "terminal exited with {status}");
    bytes
}

fn read_pty_to_status(master: &mut File, child: &mut Child) -> (Vec<u8>, ExitStatus) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut bytes = Vec::new();
    loop {
        read_available(master, &mut bytes);
        match child.try_wait() {
            Ok(Some(status)) => {
                read_available(master, &mut bytes);
                return (bytes, status);
            }
            Ok(None) if Instant::now() < deadline => wait_readable(&*master, deadline),
            Ok(None) => {
                child.kill().expect("kill timed-out terminal");
                child.wait().expect("reap timed-out terminal");
                panic!("terminal did not quit: {}", String::from_utf8_lossy(&bytes));
            }
            Err(error) => panic!("cannot inspect terminal child: {error}"),
        }
    }
}

/// Waits for the child without reading its terminal, which may already be closed.
fn wait_for_exit(child: &mut Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("inspect terminal child") {
            return status;
        }
        if Instant::now() >= deadline {
            child.kill().expect("kill timed-out terminal");
            child.wait().expect("reap timed-out terminal");
            panic!("terminal process did not exit within {timeout:?}");
        }
        wait_readable(&child.exited, deadline);
    }
}

fn read_available(master: &mut File, output: &mut Vec<u8>) {
    let mut buffer = [0_u8; 4_096];
    loop {
        match master.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => output.extend_from_slice(&buffer[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return,
            // Linux PTYs return EIO after their final slave closes.
            Err(error) if error.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => {
                return;
            }
            Err(error) => panic!("read pseudoterminal: {error}"),
        }
    }
}

fn byte_contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn output_with_timeout(command: &mut Command) -> Output {
    output_with_input(command, Stdio::null())
}

/// Runs a command like `Command::output`, but bounds its exit and the
/// collection of its output by one deadline.
///
/// The command runs in its own process group. A descendant that still holds
/// an output pipe at the deadline is killed with the group and fails the test.
fn output_with_input(command: &mut Command, stdin: Stdio) -> Output {
    let mut child = command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn_owned()
        .expect("spawn command");
    let group = Pid::from_child(&child);
    let mut stdout = OutputPipe::new(child.stdout.take().expect("piped stdout"));
    let mut stderr = OutputPipe::new(child.stderr.take().expect("piped stderr"));
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut status = None;
    loop {
        if status.is_none() {
            status = child.try_wait().expect("inspect command status");
        }
        if status.is_some() && stdout.is_closed() && stderr.is_closed() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let _ = kill_process_group(group, Signal::KILL);
            if status.is_none() {
                child.wait().expect("reap timed-out command");
            }
            panic!(
                "command or a descendant holding its output exceeded two seconds\n\
                 exited: {}\nstdout: {}\nstderr: {}",
                status.is_some(),
                String::from_utf8_lossy(&stdout.bytes),
                String::from_utf8_lossy(&stderr.bytes)
            );
        }
        let timeout = Timespec {
            tv_sec: i64::try_from(remaining.as_secs()).expect("bounded test timeout"),
            tv_nsec: i64::from(remaining.subsec_nanos()),
        };
        let mut ready = Vec::with_capacity(3);
        if status.is_none() {
            ready.push(PollFd::new(&child.exited, PollFlags::IN));
        }
        for pipe in [&stdout, &stderr] {
            if let Some(fd) = &pipe.fd {
                ready.push(PollFd::new(fd, PollFlags::IN));
            }
        }
        match poll(&mut ready, Some(&timeout)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(error) => panic!("wait for command output: {error}"),
        }
        drop(ready);
        stdout.drain();
        stderr.drain();
    }
    Output {
        status: status.expect("command exited"),
        stdout: stdout.bytes,
        stderr: stderr.bytes,
    }
}

/// Nonblocking reader for one child output pipe.
struct OutputPipe {
    fd: Option<OwnedFd>,
    bytes: Vec<u8>,
}

impl OutputPipe {
    fn new(pipe: impl Into<OwnedFd>) -> Self {
        let fd = pipe.into();
        let flags = rustix::fs::fcntl_getfl(&fd).expect("read output pipe flags");
        rustix::fs::fcntl_setfl(&fd, flags | OFlags::NONBLOCK)
            .expect("make output pipe nonblocking");
        Self {
            fd: Some(fd),
            bytes: Vec::new(),
        }
    }

    const fn is_closed(&self) -> bool {
        self.fd.is_none()
    }

    /// Reads everything currently available and closes the pipe at end of file.
    fn drain(&mut self) {
        let mut buffer = [0; 8_192];
        loop {
            let Some(fd) = &self.fd else {
                return;
            };
            match rustix::io::read(fd, &mut buffer) {
                Ok(0) => self.fd = None,
                Ok(read) => self.bytes.extend_from_slice(&buffer[..read]),
                Err(rustix::io::Errno::AGAIN) => return,
                Err(rustix::io::Errno::INTR) => {}
                Err(error) => panic!("read command output: {error}"),
            }
        }
    }
}

fn id3_fixture() -> Vec<u8> {
    fn frame(id: [u8; 4], value: &str) -> Vec<u8> {
        let mut body = vec![3];
        body.extend_from_slice(value.as_bytes());
        let mut frame = id.to_vec();
        frame.extend_from_slice(
            &u32::try_from(body.len())
                .expect("small fixture")
                .to_be_bytes(),
        );
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&body);
        frame
    }
    let mut frames = Vec::new();
    frames.extend(frame(*b"TIT2", "Night Song"));
    frames.extend(frame(*b"TPE1", "Calm Artist"));
    frames.extend(frame(*b"TPE2", "Album Artist"));
    frames.extend(frame(*b"TALB", "Quiet Album"));
    let size = u32::try_from(frames.len()).expect("small fixture");
    let syncsafe = [
        ((size >> 21) & 0x7f) as u8,
        ((size >> 14) & 0x7f) as u8,
        ((size >> 7) & 0x7f) as u8,
        (size & 0x7f) as u8,
    ];
    let mut file = b"ID3\x03\x00\x00".to_vec();
    file.extend_from_slice(&syncsafe);
    file.extend(frames);
    // One complete MPEG-1 Layer III frame lets content probing establish the container.
    file.extend_from_slice(&[0xff, 0xfb, 0x90, 0x64]);
    file.resize(file.len() + 413, 0);
    file
}
