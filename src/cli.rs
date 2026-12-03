// SPDX-License-Identifier: Apache-2.0

//! Command-line surface for root initialization and diagnostics.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::app;
use crate::audio;
use crate::config;
use crate::display::terminal_safe;
use crate::errors::{AppError, AppResult};
use crate::init;
use crate::metadata;
use crate::paths;
use crate::scan;

const TOP_HELP: &str = "\
A calm, fully local terminal audio player for Linux

Usage: suzumushi [OPTIONS] [COMMAND]

Commands:
  init      Create a safe Suzumushi root
  diagnose  Scan a root and report its local media
  help      Print this message or the help of the given subcommand(s)

Options:
      --root <PATH>  Use this Suzumushi root
  -h, --help         Print help
  -V, --version      Print version
";

const INIT_HELP: &str = "\
Create a safe Suzumushi root

Usage: suzumushi init <PATH>

Arguments:
  <PATH>

Options:
  -h, --help  Print help
";

const DIAGNOSE_HELP: &str = "\
Scan a root and report its local media

Usage: suzumushi diagnose [OPTIONS]

Options:
      --root <PATH>  Use this Suzumushi root
  -h, --help         Print help
";

const HELP_HELP: &str = "\
Print this message or the help of the given subcommand(s)

Usage: suzumushi help [COMMAND]

Options:
  -h, --help  Print help
";

const VERSION_OUTPUT: &str = concat!("suzumushi ", env!("CARGO_PKG_VERSION"), "\n");

#[derive(Debug, Eq, PartialEq)]
enum ParsedCommand {
    Help(&'static str),
    Version,
    MetadataHelper,
    AudioDecodeHelper { position_micros: u64 },
    Init { path: PathBuf },
    Diagnose { root: Option<PathBuf> },
    Run { root: Option<PathBuf> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SubcommandKind {
    Init,
    Diagnose,
    Help,
    MetadataHelper,
    AudioDecodeHelper,
}

fn parse_arguments<I, T>(arguments: I) -> AppResult<ParsedCommand>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut args = arguments.into_iter().map(Into::into);
    // Skip argv[0], matching standard process argument parsing.
    let _program = args.next();

    let mut global_root: Option<PathBuf> = None;
    let mut subcommand_root: Option<PathBuf> = None;
    let mut subcommand: Option<SubcommandKind> = None;
    let mut positional: Option<OsString> = None;
    let mut after_double_dash = false;

    while let Some(arg) = args.next() {
        let bytes = arg.as_bytes();
        if !after_double_dash {
            if bytes == b"--" {
                after_double_dash = true;
                continue;
            }
            if bytes == b"--help" {
                if subcommand == Some(SubcommandKind::Help) && positional.is_some() {
                    return Err(AppError::InvalidArguments(
                        "unexpected argument '--help'".into(),
                    ));
                }
                return Ok(ParsedCommand::Help(help_for(subcommand)));
            }
            if subcommand.is_none() && bytes == b"--version" {
                return Ok(ParsedCommand::Version);
            }
            if bytes == b"--root" {
                let value = args
                    .next()
                    .filter(|next| {
                        let next_bytes = next.as_bytes();
                        !next_bytes.starts_with(b"-") || next_bytes == b"-"
                    })
                    .ok_or_else(|| {
                        AppError::InvalidArguments(
                            "a value is required for '--root <PATH>' but none was supplied".into(),
                        )
                    })?;
                assign_root(subcommand, &mut global_root, &mut subcommand_root, value)?;
                continue;
            }
            if let Some(value) = bytes.strip_prefix(b"--root=") {
                assign_root(
                    subcommand,
                    &mut global_root,
                    &mut subcommand_root,
                    OsStr::from_bytes(value).to_os_string(),
                )?;
                continue;
            }
            if bytes.starts_with(b"-") && !bytes.starts_with(b"--") && bytes.len() > 1 {
                if subcommand == Some(SubcommandKind::Help) && positional.is_some() {
                    return Err(AppError::InvalidArguments(format!(
                        "unexpected argument '{}'",
                        terminal_safe(bytes, 128)
                    )));
                }
                return parse_short_group(&bytes[1..], subcommand);
            }
            if bytes.starts_with(b"-") && bytes != b"-" {
                return Err(AppError::InvalidArguments(format!(
                    "unexpected argument '{}'",
                    terminal_safe(bytes, 128)
                )));
            }
        }

        if subcommand.is_none() && !after_double_dash {
            subcommand = Some(match bytes {
                b"init" => SubcommandKind::Init,
                b"diagnose" => SubcommandKind::Diagnose,
                b"help" => SubcommandKind::Help,
                b"__metadata-helper" => SubcommandKind::MetadataHelper,
                b"__audio-decode-helper" => SubcommandKind::AudioDecodeHelper,
                _ => {
                    return Err(AppError::InvalidArguments(format!(
                        "unrecognized subcommand '{}'",
                        terminal_safe(bytes, 128)
                    )));
                }
            });
            continue;
        }
        accept_positional(subcommand, &mut positional, arg)?;
    }

    finish_command(subcommand, subcommand_root.or(global_root), positional)
}

fn help_for(subcommand: Option<SubcommandKind>) -> &'static str {
    match subcommand {
        Some(SubcommandKind::Init) => INIT_HELP,
        Some(SubcommandKind::Diagnose) => DIAGNOSE_HELP,
        Some(SubcommandKind::Help) => HELP_HELP,
        _ => TOP_HELP,
    }
}

fn parse_short_group(flags: &[u8], subcommand: Option<SubcommandKind>) -> AppResult<ParsedCommand> {
    let allow_version = subcommand.is_none();
    for &flag in flags {
        let valid = flag == b'h' || (allow_version && flag == b'V');
        if !valid {
            return Err(AppError::InvalidArguments(format!(
                "unexpected argument '-{}'",
                terminal_safe(&[flag], 8)
            )));
        }
    }
    match flags[0] {
        b'h' => Ok(ParsedCommand::Help(help_for(subcommand))),
        b'V' => Ok(ParsedCommand::Version),
        _ => unreachable!("validated short option group"),
    }
}

fn assign_root(
    subcommand: Option<SubcommandKind>,
    global_root: &mut Option<PathBuf>,
    subcommand_root: &mut Option<PathBuf>,
    value: OsString,
) -> AppResult<()> {
    if matches!(
        subcommand,
        Some(SubcommandKind::MetadataHelper | SubcommandKind::AudioDecodeHelper)
    ) {
        return Err(AppError::InvalidArguments(
            "unexpected argument '--root'".into(),
        ));
    }
    let slot = if subcommand.is_some() {
        subcommand_root
    } else {
        global_root
    };
    set_root(slot, value)
}

fn accept_positional(
    subcommand: Option<SubcommandKind>,
    slot: &mut Option<OsString>,
    arg: OsString,
) -> AppResult<()> {
    let bytes = arg.as_bytes();
    let unexpected = || {
        Err(AppError::InvalidArguments(format!(
            "unexpected argument '{}'",
            terminal_safe(bytes, 128)
        )))
    };
    match subcommand {
        None | Some(SubcommandKind::Diagnose | SubcommandKind::MetadataHelper) => unexpected(),
        Some(SubcommandKind::Init) => {
            if slot.is_some() {
                return unexpected();
            }
            if bytes.is_empty() {
                return Err(AppError::InvalidArguments(
                    "a value is required for '<PATH>' but none was supplied".into(),
                ));
            }
            *slot = Some(arg);
            Ok(())
        }
        Some(SubcommandKind::Help) => {
            if slot.is_some() {
                return unexpected();
            }
            if !matches!(bytes, b"init" | b"diagnose" | b"help") {
                return Err(AppError::InvalidArguments(format!(
                    "unrecognized subcommand '{}'",
                    terminal_safe(bytes, 128)
                )));
            }
            *slot = Some(arg);
            Ok(())
        }
        Some(SubcommandKind::AudioDecodeHelper) => {
            if slot.is_some() {
                return unexpected();
            }
            if arg
                .to_str()
                .and_then(|text| text.parse::<u64>().ok())
                .is_none()
            {
                return Err(AppError::InvalidArguments(format!(
                    "invalid value '{}' for '<position-micros>'",
                    terminal_safe(bytes, 128)
                )));
            }
            *slot = Some(arg);
            Ok(())
        }
    }
}

fn finish_command(
    subcommand: Option<SubcommandKind>,
    root: Option<PathBuf>,
    positional: Option<OsString>,
) -> AppResult<ParsedCommand> {
    match subcommand {
        None => Ok(ParsedCommand::Run { root }),
        Some(SubcommandKind::Help) => Ok(ParsedCommand::Help(match positional {
            None => TOP_HELP,
            Some(ref topic) => match topic.as_bytes() {
                b"init" => INIT_HELP,
                b"diagnose" => DIAGNOSE_HELP,
                b"help" => HELP_HELP,
                _ => TOP_HELP,
            },
        })),
        Some(SubcommandKind::MetadataHelper) => {
            if root.is_some() {
                return Err(AppError::InvalidArguments(
                    "unexpected argument '--root'".into(),
                ));
            }
            Ok(ParsedCommand::MetadataHelper)
        }
        Some(SubcommandKind::AudioDecodeHelper) => {
            if root.is_some() {
                return Err(AppError::InvalidArguments(
                    "unexpected argument '--root'".into(),
                ));
            }
            let position_micros = positional.map_or(0, |raw| {
                raw.to_str()
                    .and_then(|text| text.parse::<u64>().ok())
                    .expect("validated position-micros")
            });
            Ok(ParsedCommand::AudioDecodeHelper { position_micros })
        }
        Some(SubcommandKind::Init) => {
            let Some(path) = positional else {
                return Err(AppError::InvalidArguments(
                    "one or more required arguments were not provided: <PATH>".into(),
                ));
            };
            if root.is_some() {
                return Err(AppError::InvalidArguments(
                    "`init` takes its destination as a positional path; do not combine it with --root"
                        .into(),
                ));
            }
            Ok(ParsedCommand::Init {
                path: PathBuf::from(path),
            })
        }
        Some(SubcommandKind::Diagnose) => Ok(ParsedCommand::Diagnose { root }),
    }
}

fn set_root(slot: &mut Option<PathBuf>, value: OsString) -> AppResult<()> {
    if slot.is_some() {
        return Err(AppError::InvalidArguments(
            "the argument '--root <PATH>' cannot be used multiple times".into(),
        ));
    }
    if value.is_empty() {
        return Err(AppError::InvalidArguments(
            "a value is required for '--root <PATH>' but none was supplied".into(),
        ));
    }
    *slot = Some(PathBuf::from(value));
    Ok(())
}

/// Runs the process arguments and returns an application result.
///
/// `current_dir` is resolved only by commands that discover a root from it, so
/// helpers keep working after a session's working directory is deleted.
///
/// # Errors
///
/// Returns a typed error when arguments, the working directory, root
/// selection, initialization, configuration, scanning, or helper execution
/// fails.
pub fn run_from<I, T>(
    arguments: I,
    current_dir: impl FnOnce() -> std::io::Result<PathBuf>,
) -> AppResult<()>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    match parse_arguments(arguments)? {
        ParsedCommand::Help(text) => print_report(|out| out.write_all(text.as_bytes())),
        ParsedCommand::Version => print_report(|out| out.write_all(VERSION_OUTPUT.as_bytes())),
        ParsedCommand::MetadataHelper => {
            if metadata::helper_main() == 0 {
                Ok(())
            } else {
                Err(AppError::MetadataHelper("helper reported an error".into()))
            }
        }
        ParsedCommand::AudioDecodeHelper { position_micros } => {
            if audio::decoder_helper_main(position_micros) == 0 {
                Ok(())
            } else {
                Err(AppError::Audio("decoder helper reported an error".into()))
            }
        }
        ParsedCommand::Init { path } => {
            let initialized = init::initialize(&path)?;
            print_report(|out| {
                writeln!(out, "initialized {}", safe_path(&initialized.root, 4_096))?;
                writeln!(
                    out,
                    "add audio below {}",
                    safe_path(&initialized.library, 4_096)
                )?;
                writeln!(
                    out,
                    "then run `suzumushi --root <ROOT>` using the initialized path"
                )
            })
        }
        ParsedCommand::Diagnose { root } => diagnose(
            root.as_deref(),
            &current_dir().map_err(AppError::CurrentDirectory)?,
        ),
        ParsedCommand::Run { root } => terminal_session(
            root.as_deref(),
            &current_dir().map_err(AppError::CurrentDirectory)?,
        ),
    }
}

fn terminal_session(explicit: Option<&Path>, current_dir: &Path) -> AppResult<()> {
    let selected = paths::discover_root(explicit, current_dir)?;
    let config = config::load_from(selected.descriptor(), &selected.path)?;
    app::run(&selected, &config)
}

fn diagnose(explicit: Option<&Path>, current_dir: &Path) -> AppResult<()> {
    let selected = paths::discover_root(explicit, current_dir)?;
    let config = config::load_from(selected.descriptor(), &selected.path)?;
    let index = scan::scan_from(selected.descriptor(), &selected.path, &config, 1)?;
    print_report(|out| write_diagnosis(out, &selected.path, &config, &index))
}

/// Writes a command's report to stdout. A reader that closes the pipe early,
/// as `suzumushi diagnose | head` does, has taken all it wanted.
fn print_report(write: impl FnOnce(&mut io::StdoutLock<'_>) -> io::Result<()>) -> AppResult<()> {
    let mut out = io::stdout().lock();
    match write(&mut out).and_then(|()| out.flush()) {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
            Err(AppError::io("write report", "stdout", error))
        }
        _ => Ok(()),
    }
}

fn write_diagnosis(
    out: &mut impl Write,
    root: &Path,
    config: &config::Config,
    index: &crate::model::ScanIndex,
) -> io::Result<()> {
    writeln!(
        out,
        "root: {}",
        safe_path(root, config.runtime.status_text_max_bytes)
    )?;
    writeln!(out, "complete: {}", index.complete)?;
    writeln!(out, "assets: {}", index.assets.len())?;
    writeln!(out, "tracks: {}", index.entries.len())?;
    writeln!(out, "playlists: {}", index.playlists.len())?;
    writeln!(out, "warnings: {}", index.warnings.len())?;
    if index.entries.is_empty() {
        writeln!(out, "hint: add audio below audio/library/")?;
    }
    for entry in &index.entries {
        let asset = index.asset_for_entry(entry);
        let title = asset
            .and_then(|asset| asset.tags.title.as_deref())
            .map_or_else(
                || entry.search.filename.clone(),
                |title| terminal_safe(title.as_bytes(), config.scan.max_metadata_field_bytes),
            );
        if let Some(artist) = asset.and_then(|asset| asset.tags.artist.as_deref()) {
            let artist = terminal_safe(artist.as_bytes(), config.scan.max_metadata_field_bytes);
            writeln!(
                out,
                "track: {artist} - {title} [{}]",
                entry.search.relative_path
            )?;
        } else {
            writeln!(out, "track: {title} [{}]", entry.search.relative_path)?;
        }
    }
    for warning in &index.warnings {
        writeln!(
            out,
            "warning: {:?}: {}: {}",
            warning.code,
            safe_path(&warning.path, config.scan.max_path_bytes),
            warning.message
        )?;
    }
    Ok(())
}

fn safe_path(path: &Path, max_bytes: usize) -> String {
    terminal_safe(path.as_os_str().as_bytes(), max_bytes)
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    use super::{DIAGNOSE_HELP, HELP_HELP, INIT_HELP, ParsedCommand, TOP_HELP, parse_arguments};

    fn parse(args: &[&str]) -> crate::errors::AppResult<ParsedCommand> {
        parse_arguments(args.iter().copied())
    }

    #[test]
    fn parses_default_and_root_variants() {
        assert_eq!(
            parse(&["suzumushi"]).unwrap(),
            ParsedCommand::Run { root: None }
        );
        assert_eq!(
            parse(&["suzumushi", "--root", "/tmp/lib"]).unwrap(),
            ParsedCommand::Run {
                root: Some(PathBuf::from("/tmp/lib")),
            }
        );
        assert_eq!(
            parse(&["suzumushi", "--root=/tmp/lib"]).unwrap(),
            ParsedCommand::Run {
                root: Some(PathBuf::from("/tmp/lib")),
            }
        );
    }

    #[test]
    fn parses_diagnose_with_global_root_before_or_after() {
        assert_eq!(
            parse(&["suzumushi", "diagnose"]).unwrap(),
            ParsedCommand::Diagnose { root: None }
        );
        assert_eq!(
            parse(&["suzumushi", "--root", "/tmp/lib", "diagnose"]).unwrap(),
            ParsedCommand::Diagnose {
                root: Some(PathBuf::from("/tmp/lib")),
            }
        );
        assert_eq!(
            parse(&["suzumushi", "diagnose", "--root", "/tmp/lib"]).unwrap(),
            ParsedCommand::Diagnose {
                root: Some(PathBuf::from("/tmp/lib")),
            }
        );
        assert_eq!(
            parse(&["suzumushi", "diagnose", "--root=/tmp/lib"]).unwrap(),
            ParsedCommand::Diagnose {
                root: Some(PathBuf::from("/tmp/lib")),
            }
        );
        assert_eq!(
            parse(&[
                "suzumushi",
                "--root",
                "/tmp/a",
                "diagnose",
                "--root",
                "/tmp/b"
            ])
            .unwrap(),
            ParsedCommand::Diagnose {
                root: Some(PathBuf::from("/tmp/b")),
            }
        );
        assert_eq!(
            parse(&["suzumushi", "diagnose", "--root=--help"]).unwrap(),
            ParsedCommand::Diagnose {
                root: Some(PathBuf::from("--help")),
            }
        );
    }

    #[test]
    fn parses_init_and_double_dash_destination() {
        assert_eq!(
            parse(&["suzumushi", "init", "./suzumushi"]).unwrap(),
            ParsedCommand::Init {
                path: PathBuf::from("./suzumushi"),
            }
        );
        assert_eq!(
            parse(&["suzumushi", "init", "--", "-dash-root"]).unwrap(),
            ParsedCommand::Init {
                path: PathBuf::from("-dash-root"),
            }
        );
    }

    #[test]
    fn parses_help_and_version() {
        assert_eq!(
            parse(&["suzumushi", "--help"]).unwrap(),
            ParsedCommand::Help(TOP_HELP)
        );
        assert_eq!(
            parse(&["suzumushi", "-h"]).unwrap(),
            ParsedCommand::Help(TOP_HELP)
        );
        assert_eq!(
            parse(&["suzumushi", "init", "--help"]).unwrap(),
            ParsedCommand::Help(INIT_HELP)
        );
        assert_eq!(
            parse(&["suzumushi", "diagnose", "-h"]).unwrap(),
            ParsedCommand::Help(DIAGNOSE_HELP)
        );
        assert_eq!(
            parse(&["suzumushi", "help", "init"]).unwrap(),
            ParsedCommand::Help(INIT_HELP)
        );
        assert_eq!(
            parse(&["suzumushi", "help", "help"]).unwrap(),
            ParsedCommand::Help(HELP_HELP)
        );
        assert_eq!(
            parse(&["suzumushi", "help", "--help"]).unwrap(),
            ParsedCommand::Help(HELP_HELP)
        );
        assert_eq!(
            parse(&["suzumushi", "--version"]).unwrap(),
            ParsedCommand::Version
        );
        assert_eq!(parse(&["suzumushi", "-V"]).unwrap(), ParsedCommand::Version);
        assert_eq!(
            parse(&["suzumushi", "-hV"]).unwrap(),
            ParsedCommand::Help(TOP_HELP)
        );
        assert_eq!(
            parse(&["suzumushi", "-Vh"]).unwrap(),
            ParsedCommand::Version
        );
        assert_eq!(
            parse(&["suzumushi", "-hh"]).unwrap(),
            ParsedCommand::Help(TOP_HELP)
        );
        assert_eq!(
            parse(&["suzumushi", "-VV"]).unwrap(),
            ParsedCommand::Version
        );
        assert_eq!(
            parse(&["suzumushi", "init", "-hh"]).unwrap(),
            ParsedCommand::Help(INIT_HELP)
        );
    }

    #[test]
    fn parses_hidden_helpers() {
        assert_eq!(
            parse(&["suzumushi", "__metadata-helper"]).unwrap(),
            ParsedCommand::MetadataHelper
        );
        assert_eq!(
            parse(&["suzumushi", "__audio-decode-helper"]).unwrap(),
            ParsedCommand::AudioDecodeHelper { position_micros: 0 }
        );
        assert_eq!(
            parse(&["suzumushi", "__audio-decode-helper", "123456"]).unwrap(),
            ParsedCommand::AudioDecodeHelper {
                position_micros: 123_456,
            }
        );
    }

    #[test]
    fn preserves_non_utf8_paths_in_root_and_init() {
        let non_utf8 = OsStr::from_bytes(b"/tmp/suzu-\xff-root");
        let parsed = parse_arguments([
            OsString::from("suzumushi"),
            OsString::from("init"),
            non_utf8.to_os_string(),
        ])
        .unwrap();
        assert_eq!(
            parsed,
            ParsedCommand::Init {
                path: PathBuf::from(non_utf8),
            }
        );

        let mut root_eq = b"--root=".to_vec();
        root_eq.extend_from_slice(b"/tmp/suzu-\xff-root");
        let parsed = parse_arguments([
            OsString::from("suzumushi"),
            OsStr::from_bytes(&root_eq).to_os_string(),
            OsString::from("diagnose"),
        ])
        .unwrap();
        assert_eq!(
            parsed,
            ParsedCommand::Diagnose {
                root: Some(PathBuf::from(non_utf8)),
            }
        );
    }

    #[test]
    fn rejects_invalid_argument_combinations() {
        let missing_init = parse(&["suzumushi", "init"]).unwrap_err().to_string();
        assert!(missing_init.starts_with("one or more required arguments were not provided"));

        let init_with_root = parse(&["suzumushi", "--root", "/tmp/a", "init", "/tmp/b"])
            .unwrap_err()
            .to_string();
        assert!(init_with_root.starts_with("`init` takes its destination as a positional path"));

        let init_after_root = parse(&["suzumushi", "init", "/tmp/b", "--root", "/tmp/a"])
            .unwrap_err()
            .to_string();
        assert!(init_after_root.starts_with("`init` takes its destination as a positional path"));

        assert!(parse(&["suzumushi", "--root"]).is_err());
        assert!(parse(&["suzumushi", "--root="]).is_err());
        assert!(parse(&["suzumushi", "diagnose", "--root", "--help"]).is_err());
        assert!(parse(&["suzumushi", "diagnose", "--root", "--"]).is_err());
        assert!(parse(&["suzumushi", "diagnose", "--root", "-x"]).is_err());
        assert!(parse(&["suzumushi", "--root", "/tmp/a", "--root", "/tmp/b"]).is_err());
        assert!(
            parse(&[
                "suzumushi",
                "diagnose",
                "--root",
                "/tmp/a",
                "--root",
                "/tmp/b"
            ])
            .is_err()
        );
        assert!(parse(&["suzumushi", "--unknown"]).is_err());
        assert!(parse(&["suzumushi", "-hZ"]).is_err());
        assert!(parse(&["suzumushi", "diagnose", "-hV"]).is_err());
        assert!(parse(&["suzumushi", "unknown"]).is_err());
        assert!(parse(&["suzumushi", "diagnose", "extra"]).is_err());
        assert!(parse(&["suzumushi", "diagnose", "extra", "--help"]).is_err());
        assert!(parse(&["suzumushi", "init", "a", "b"]).is_err());
        assert!(parse(&["suzumushi", "init", "a", "b", "--help"]).is_err());
        assert!(parse(&["suzumushi", "help", "unknown", "--help"]).is_err());
        assert!(parse(&["suzumushi", "help", "init", "--help"]).is_err());
        assert!(parse(&["suzumushi", "help", "init", "-h"]).is_err());
        assert!(parse(&["suzumushi", "__audio-decode-helper", "not-a-number"]).is_err());
        assert!(
            parse(&[
                "suzumushi",
                "__audio-decode-helper",
                "not-a-number",
                "--help"
            ])
            .is_err()
        );
        assert!(parse(&["suzumushi", "--root", "/tmp/a", "__metadata-helper"]).is_err());
        assert!(
            parse(&[
                "suzumushi",
                "__metadata-helper",
                "--root",
                "/tmp/a",
                "--help"
            ])
            .is_err()
        );
    }
}
