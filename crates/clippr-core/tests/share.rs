use clippr_core::{
    clip::AudioTrackKind,
    edit::{share, Segment, ShareRequest, TrackGain},
    library::Library,
};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;

fn duration(path: &Path) -> f64 {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn probe_streams(path: &Path) -> Vec<serde_json::Value> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_streams",
            "-i",
        ])
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    value["streams"].as_array().cloned().unwrap_or_default()
}

fn decoded_audio(path: &Path, stream: usize) -> Vec<f32> {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args([
            "-map",
            &format!("0:a:{stream}"),
            "-ac",
            "1",
            "-ar",
            "48000",
            "-f",
            "f32le",
            "-",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    output
        .stdout
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect()
}

fn tone_amplitude(samples: &[f32], freq: f64) -> f64 {
    let n = samples.len() as f64;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, &s) in samples.iter().enumerate() {
        let angle = 2.0 * std::f64::consts::PI * freq * i as f64 / 48000.0;
        re += f64::from(s) * angle.cos();
        im += f64::from(s) * angle.sin();
    }
    2.0 * (re * re + im * im).sqrt() / n
}

#[test]
fn discord_share_compresses_and_combines_audio() -> anyhow::Result<()> {
    // Runs in its own process so XDG_CACHE_HOME and LIBVA_DRIVER_NAME are fully isolated.
    std::env::set_var("LIBVA_DRIVER_NAME", "clippr_test_no_vaapi");
    let tmp = tempfile::tempdir()?;
    std::env::set_var("XDG_CACHE_HOME", tmp.path().join("cache"));
    let clips = tmp.path().join("clips");
    std::fs::create_dir(&clips)?;
    let lib = Library::open(&clips);
    let input = clips.join("multi.mp4");

    // Generate a 4s clip with high-bitrate noisy video (> 500 KB) and 3 separate source audio
    // tracks (no pre-built Mix) so share must combine all audio tracks into one AND compress.
    let status = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=size=1280x720:rate=30,geq=random(1)*255:128:128",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=660:sample_rate=48000",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "4",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-map",
            "3:a",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-b:v",
            "3000k",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-metadata:s:a:0",
            "title=Game",
            "-metadata:s:a:1",
            "title=Microphone",
            "-metadata:s:a:2",
            "title=Voice chat",
        ])
        .arg(&input)
        .status()?;
    assert!(status.success());

    let clip = lib.list()?.remove(0);
    assert!(
        clip.size_bytes > 500_000,
        "expected large source clip, got {} bytes",
        clip.size_bytes
    );
    assert_eq!(clip.audio_tracks.len(), 3);

    // Compress strictly under 400 KB (exercises 2-pass size targeting and combining all 3 tracks).
    let cancel = AtomicBool::new(false);
    let mut progress_values = Vec::new();
    let req = ShareRequest {
        source_id: clip.id.clone(),
        keep: vec![],
        track_gains: vec![],
        max_bytes: 400_000,
        output_path: None,
    };
    let shared = share(&lib, &req, &mut |p| progress_values.push(p), &cancel)?;
    assert!(shared.path.is_file());
    assert!(shared.path.starts_with(tmp.path().join("cache")));
    assert!(
        shared.size_bytes < 400_000,
        "shared file {} bytes exceeded 400_000 limit",
        shared.size_bytes
    );
    assert_eq!(progress_values.last(), Some(&1.0));

    // Output must be H.264 with exactly 1 combined audio track containing all 3 tones.
    let streams = probe_streams(&shared.path);
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video")
        .expect("video stream");
    assert_eq!(video["codec_name"], "h264");
    let audio_streams: Vec<_> = streams
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .collect();
    assert_eq!(audio_streams.len(), 1, "expected 1 combined audio stream");
    let mixed = decoded_audio(&shared.path, 0);
    for freq in [440.0, 660.0, 880.0] {
        assert!(
            tone_amplitude(&mixed, freq) > 0.05,
            "missing {freq} Hz tone in combined share audio"
        );
    }

    // Trimmed + muted track share to an explicit output path.
    let custom_out = tmp.path().join("trimmed_discord.mp4");
    let trimmed_req = ShareRequest {
        source_id: clip.id.clone(),
        keep: vec![
            Segment {
                start_secs: 0.5,
                end_secs: 1.5,
            },
            Segment {
                start_secs: 2.5,
                end_secs: 3.5,
            },
        ],
        track_gains: vec![TrackGain {
            kind: AudioTrackKind::Mic,
            gain: 0.0,
        }],
        max_bytes: 400_000,
        output_path: Some(custom_out.clone()),
    };
    let trimmed = share(&lib, &trimmed_req, &mut |_| (), &cancel)?;
    assert_eq!(trimmed.path, custom_out);
    assert!(trimmed.size_bytes < 400_000);
    assert!((duration(&trimmed.path) - 2.0).abs() < 0.2);
    let trimmed_audio = decoded_audio(&trimmed.path, 0);
    assert!(tone_amplitude(&trimmed_audio, 440.0) > 0.05);
    assert!(tone_amplitude(&trimmed_audio, 660.0) < 0.005);
    assert!(tone_amplitude(&trimmed_audio, 880.0) > 0.05);

    // Deleting the clip also removes its cached share file.
    lib.delete_permanently(&clip.id)?;
    assert!(!shared.path.exists());
    Ok(())
}
