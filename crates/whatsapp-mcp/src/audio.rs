//! Voice notes: send Ogg Opus as it is, convert with `FFmpeg` when it is there, otherwise refuse.

use std::{io::Write as _, path::Path, process::Command};

/// What to do with a recording before it can go out as a voice note.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioPlan {
    /// Already Ogg Opus. Send it as a voice note.
    Send,
    /// `FFmpeg` can convert it to Ogg Opus.
    Convert,
    /// It isn't Ogg Opus, and `FFmpeg` isn't installed.
    NeedFfmpeg,
}

/// `Send` when the bytes are already Ogg Opus, `Convert` when `FFmpeg` is available, otherwise
/// [`AudioPlan::NeedFfmpeg`].
#[must_use]
pub const fn audio_plan(ogg_opus: bool, ffmpeg: bool) -> AudioPlan {
    if ogg_opus {
        AudioPlan::Send
    } else if ffmpeg {
        AudioPlan::Convert
    } else {
        AudioPlan::NeedFfmpeg
    }
}

/// Whether `bytes` is an Ogg container with an Opus header in the first kilobyte.
#[must_use]
pub fn is_ogg_opus(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(1024)];
    head.starts_with(b"OggS") && head.windows(8).any(|window| window == b"OpusHead")
}

/// Whether `path_var` (`PATH`) contains an `ffmpeg` file. The file is not executed.
#[must_use]
pub fn ffmpeg_on_path(path_var: Option<&str>) -> bool {
    let Some(path_var) = path_var else {
        return false;
    };
    std::env::split_paths(path_var)
        .any(|dir| dir.join("ffmpeg").is_file() || dir.join("ffmpeg.exe").is_file())
}

/// What a tool says when a voice note needs `FFmpeg`.
#[must_use]
pub fn ffmpeg_needed() -> String {
    "This isn't an Ogg Opus voice note, and FFmpeg isn't installed. Install FFmpeg, or give an Ogg Opus file.".to_owned()
}

/// Converts `bytes` to Ogg Opus with `FFmpeg`.
///
/// # Errors
/// `FFmpeg` is missing, or it couldn't write a voice note.
pub fn convert_to_opus(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let dir = std::env::temp_dir();
    let input = dir.join(format!("whatsapp-mcp-{stamp}.in"));
    let output = dir.join(format!("whatsapp-mcp-{stamp}.ogg"));
    write_input(&input, bytes)?;
    let ran = Command::new("ffmpeg")
        .arg("-y")
        .arg("-i")
        .arg(&input)
        .args(["-c:a", "libopus", "-vn", "-f", "ogg"])
        .arg(&output)
        .output();
    let _ = std::fs::remove_file(&input);
    let written = std::fs::read(&output);
    let _ = std::fs::remove_file(&output);
    match ran {
        Ok(done) if done.status.success() => written.map_err(|_| ffmpeg_failed()),
        _ => Err(ffmpeg_failed()),
    }
}

fn write_input(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = std::fs::File::create(path)
        .map_err(|_| "Couldn't prepare the recording for FFmpeg.".to_owned())?;
    file.write_all(bytes)
        .map_err(|_| "Couldn't prepare the recording for FFmpeg.".to_owned())?;
    Ok(())
}

fn ffmpeg_failed() -> String {
    "FFmpeg couldn't convert this to a voice note. Give an Ogg Opus file, or try a different recording.".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ogg_opus_is_sent_and_anything_else_needs_ffmpeg_or_a_conversion() {
        assert_eq!(audio_plan(true, false), AudioPlan::Send);
        assert_eq!(audio_plan(true, true), AudioPlan::Send);
        assert_eq!(audio_plan(false, true), AudioPlan::Convert);
        assert_eq!(audio_plan(false, false), AudioPlan::NeedFfmpeg);
    }

    #[test]
    fn an_ogg_page_with_an_opus_header_is_a_voice_note() {
        let mut bytes = b"OggS".to_vec();
        bytes.extend_from_slice(&[0; 20]);
        bytes.extend_from_slice(b"OpusHead");
        assert!(is_ogg_opus(&bytes));
        assert!(!is_ogg_opus(b"OggSnot-opus"));
        assert!(!is_ogg_opus(b"ID3not-ogg"));
    }

    #[test]
    fn ffmpeg_is_found_by_name_on_path_and_not_run() {
        let root = std::env::temp_dir().join(format!(
            "whatsapp-mcp-ffmpeg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let binary = root.join("ffmpeg");
        std::fs::write(&binary, b"not executed").unwrap();
        assert!(ffmpeg_on_path(Some(root.to_str().unwrap())));
        assert!(!ffmpeg_on_path(Some("/no/such/dir")));
        assert!(!ffmpeg_on_path(None));
        let _ = std::fs::remove_dir_all(root);
    }
}
