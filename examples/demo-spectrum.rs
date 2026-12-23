// SPDX-License-Identifier: Apache-2.0

//! Generate the website's 32-band animation data from its demo tracks.

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

// Compile the player's analyzer without exposing an audio API for build tooling.
#[path = "../src/audio/spectrum.rs"]
#[allow(dead_code)]
mod spectrum;

const RATE: u32 = 44_100;

fn analyze(mut pcm: impl BufRead) -> io::Result<Vec<u8>> {
    let mut analyzer = spectrum::SpectrumAnalyzer::new(RATE, 1);
    let mut levels = Vec::new();
    let mut bytes = [0; 4];

    while !pcm.fill_buf()?.is_empty() {
        pcm.read_exact(&mut bytes)?;
        let sample = f32::from_le_bytes(bytes) * 0.5;
        if let Some(frame) = analyzer.push_interleaved(sample) {
            levels.extend(frame.levels());
        }
    }

    if levels.is_empty() {
        return Err(io::Error::other("no complete spectrum window"));
    }
    Ok(levels)
}

fn decode(track: &Path) -> io::Result<Vec<u8>> {
    let mut child = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-xerror", "-i"])
        .arg(track)
        .args(["-map", "0:a:0", "-ac", "1", "-ar"])
        .arg(RATE.to_string())
        .args(["-f", "f32le", "pipe:1"])
        .stdout(Stdio::piped())
        .spawn()?;

    let stdout = child.stdout.take().expect("piped FFmpeg output");
    let levels = analyze(BufReader::new(stdout));
    let status = child.wait()?;
    if !status.success() {
        return Err(io::Error::other(format!("FFmpeg exited with {status}")));
    }
    levels
}

fn generate(track: &Path, check: bool) -> io::Result<()> {
    let output = track.with_extension("bin");
    let levels = decode(track)?;
    match fs::read(&output) {
        Ok(existing) if existing == levels => return Ok(()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ if check => return Err(io::Error::other("missing or stale spectrum")),
        _ => {}
    }

    // Only replace an asset after a complete, successful decode and write.
    let mut file = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o644))
        .tempfile_in(output.parent().unwrap_or(Path::new(".")))?;
    file.write_all(&levels)?;
    file.persist(&output)?;
    println!("Updated {}", output.display());
    Ok(())
}

fn main() -> io::Result<()> {
    let mut args = env::args_os().skip(1).peekable();
    let check = args.next_if(|arg| arg == "--check").is_some();
    let usage = || io::Error::other("usage: demo-spectrum [--check] <site-audio-directory>");
    let directory = args.next().ok_or_else(usage)?;
    if args.next().is_some() {
        return Err(usage());
    }

    let mut count = 0;
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "mp3") && !path.ends_with("bell.mp3") {
            generate(&path, check)
                .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))?;
            count += 1;
        }
    }
    if count == 0 {
        return Err(io::Error::other("no demo MP3s found"));
    }
    println!("Verified {count} demo spectra.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_windows_produce_bands() {
        let pcm = vec![0; (2 * 1024 + 1) * 4];
        assert_eq!(analyze(pcm.as_slice()).unwrap(), [0; 64]);
        assert!(analyze(&pcm[..1023 * 4]).is_err());
        assert!(analyze(&pcm[..1024 * 4 + 1]).is_err());
    }
}
