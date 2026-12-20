//! Clip trimming and cutting with cancellable ffmpeg exports.
use crate::clip::{AudioTrack, AudioTrackKind, ClipMeta};
use crate::config::{Codec, Config, KEYFRAME_INTERVAL_SECS};
use crate::library::{probe, Library};
use anyhow::{ensure, Context};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
/// A time range of the source clip to keep, in seconds.
pub struct Segment {
    pub start_secs: f64,
    pub end_secs: f64,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportRequest {
    pub source_id: String,
    /// Ranges to keep, in output order.
    pub keep: Vec<Segment>,
    pub title: String,
    /// Re-encode for frame-accurate cuts; otherwise copy streams at keyframes.
    pub precise: bool,
    /// Replace the source video and metadata while retaining its id.
    pub replace_source: bool,
    #[serde(default)]
    pub track_gains: Vec<TrackGain>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackGain {
    pub kind: AudioTrackKind,
    /// Linear amplitude; zero mutes, one preserves the original amplitude.
    pub gain: f32,
}

/// Export kept ranges. Progress stays in 0..=1; cancellation removes temporary output.
pub fn export(
    lib: &Library,
    req: &ExportRequest,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> anyhow::Result<ClipMeta> {
    ensure!(!cancel.load(Ordering::Relaxed), "export cancelled");
    crate::audio::validate_gains(&req.track_gains)?;
    let source = lib.get(&req.source_id)?;
    let input = lib.checked_video_path(&source)?;
    ensure!(
        source.duration_secs.is_finite() && source.duration_secs > 0.0,
        "invalid source duration"
    );
    let segments: Vec<_> = req
        .keep
        .iter()
        .filter_map(|s| {
            if !s.start_secs.is_finite() || !s.end_secs.is_finite() {
                return None;
            }
            let start_secs = s.start_secs.clamp(0.0, source.duration_secs);
            let end_secs = s.end_secs.clamp(0.0, source.duration_secs);
            (end_secs > start_secs).then_some(Segment {
                start_secs,
                end_secs,
            })
        })
        .collect();
    ensure!(!segments.is_empty(), "no nonempty segments to export");
    let total: f64 = segments.iter().map(|s| s.end_secs - s.start_secs).sum();
    let probed = probe(&input, &source.id)?;
    let audio_count = probed.audio_tracks.len();
    let tracks = if source.audio_tracks.is_empty() {
        probed.audio_tracks
    } else {
        source.audio_tracks.clone()
    };
    ensure!(
        tracks.len() == audio_count,
        "audio track metadata does not match the file"
    );
    ensure!(
        tracks.iter().enumerate().all(|(i, t)| t.index == i as u32),
        "invalid audio track indices"
    );
    crate::audio::validate_gains(&source.mix_gains)?;
    let mut mix_gains = source.mix_gains.clone();
    for gain in &req.track_gains {
        if let Some(existing) = mix_gains.iter_mut().find(|g| g.kind == gain.kind) {
            *existing = gain.clone();
        } else {
            mix_gains.push(gain.clone());
        }
    }
    let remix = !tracks.is_empty() && req.track_gains.iter().any(|g| g.gain != source.mix_gain(g.kind));
    let output_tracks = if remix && tracks.len() > 1 && tracks[0].kind != AudioTrackKind::Mix {
        std::iter::once(AudioTrack::new(0, AudioTrackKind::Mix))
            .chain(tracks.iter().enumerate().map(|(i, t)| AudioTrack {
                index: i as u32 + 1,
                ..t.clone()
            }))
            .collect()
    } else {
        tracks.clone()
    };
    let work = tempfile::tempdir_in(lib.dir())?;
    let output = work.path().join(
        if req.replace_source && input.extension().is_some_and(|e| e == "mkv") {
            "output.mkv"
        } else {
            "output.mp4"
        },
    );
    progress(0.0);
    let mut cut_progress = |p| progress(p * if remix { 0.9f32 } else { 1.0f32 });
    let cut_progress = &mut cut_progress as &mut dyn FnMut(f32);
    if req.precise {
        // Preserve the source codec on hardware rather than expanding HEVC/AV1
        // into H.264. Exports use the same Medium budget/quality rules as capture.
        let mut encoding = Config::default();
        encoding.video.codec = match source.codec.as_str() {
            "hevc" => Codec::Hevc,
            "av1" => Codec::Av1,
            _ => Codec::H264,
        };
        encoding.video.fps = source.fps.clamp(1, 240);
        for hardware in [true, false] {
            let mut filter = String::new();
            let mut labels = String::new();
            for (i, s) in segments.iter().enumerate() {
                filter.push_str(&format!(
                    "[0:v:0]trim=start={}:end={},setpts=PTS-STARTPTS[v{i}];",
                    s.start_secs, s.end_secs
                ));
                labels.push_str(&format!("[v{i}]"));
                for track in &tracks {
                    let t = track.index;
                    filter.push_str(&format!("[0:a:{t}]aresample=async=1:first_pts=0,apad,atrim=start={}:end={},asetpts=PTS-STARTPTS[a{i}_{t}];", s.start_secs, s.end_secs));
                    labels.push_str(&format!("[a{i}_{t}]"));
                }
            }
            let audio_labels: String = tracks.iter().map(|t| format!("[a{}]", t.index)).collect();
            filter.push_str(&format!(
                "{labels}concat=n={}:v=1:a={}[base]{audio_labels};[base]{}[v]",
                segments.len(),
                tracks.len(),
                if hardware {
                    "format=nv12,hwupload"
                } else {
                    "format=yuv420p"
                }
            ));
            let mut cmd = ffmpeg();
            if hardware {
                cmd.args(["-vaapi_device", "/dev/dri/renderD128"]);
            }
            cmd.arg("-i")
                .arg(&input)
                .args(["-filter_complex", &filter, "-map", "[v]"]);
            for track in &tracks {
                cmd.args(["-map", &format!("[a{}]", track.index)]);
            }
            cmd.args(["-c:a", "aac", "-b:a", "160k"]);
            track_metadata(&mut cmd, &tracks);
            if hardware {
                let codec = match encoding.video.codec {
                    Codec::H264 => "h264_vaapi",
                    Codec::Hevc => "hevc_vaapi",
                    Codec::Av1 => "av1_vaapi",
                };
                cmd.args(["-c:v", codec, "-rc_mode", "VBR", "-quality", "1", "-qmin"])
                    .arg(encoding.video.quality_quantizer().unwrap_or(20).to_string());
            } else {
                encoding.video.codec = Codec::H264;
                cmd.args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "20"]);
            }
            let bitrate = encoding.video_bitrate_kbps(source.height);
            cmd.args([
                "-b:v",
                &format!("{bitrate}k"),
                "-maxrate",
                &format!("{bitrate}k"),
            ])
            .args(["-bufsize", &format!("{}k", bitrate * 2), "-bf", "0", "-g"])
            .arg((encoding.video.fps * KEYFRAME_INTERVAL_SECS).to_string())
            .args(["-fps_mode", "passthrough", "-movflags", "+faststart"])
            .arg(&output);
            match run(cmd, total, cut_progress, cancel) {
                Ok(()) => break,
                Err(e) if hardware && !cancel.load(Ordering::Relaxed) => {
                    eprintln!("clippr: VAAPI export failed, using libx264: {e:#}");
                }
                Err(e) => return Err(e),
            }
        }
    } else {
        let mut manifest = std::fs::File::create(work.path().join("concat.txt"))?;
        let mut elapsed = 0.0;
        for (i, s) in segments.iter().enumerate() {
            let name = format!("segment{i}.mp4");
            let duration = s.end_secs - s.start_secs;
            let mut cmd = ffmpeg();
            cmd.arg("-ss")
                .arg(s.start_secs.to_string())
                .arg("-i")
                .arg(&input)
                .arg("-t")
                .arg(duration.to_string())
                .args([
                    "-map",
                    "0:v:0",
                    "-map",
                    "0:a?",
                    "-c",
                    "copy",
                    "-avoid_negative_ts",
                    "make_zero",
                ])
                .arg(work.path().join(&name));
            run(
                cmd,
                duration,
                &mut |p| cut_progress(((elapsed + f64::from(p) * duration) / total * 0.8) as f32),
                cancel,
            )?;
            elapsed += duration;
            writeln!(manifest, "file '{name}'")?;
        }
        drop(manifest);
        let mut cmd = ffmpeg();
        cmd.args(["-f", "concat", "-safe", "1", "-i"])
            .arg(work.path().join("concat.txt"))
            .args([
                "-map",
                "0:v:0",
                "-map",
                "0:a?",
                "-c",
                "copy",
                "-movflags",
                "+faststart",
            ]);
        track_metadata(&mut cmd, &tracks);
        cmd.arg(&output);
        run(cmd, total, &mut |p| cut_progress(0.8 + p * 0.2), cancel)?;
    }
    if remix {
        let cut = work.path().join("cut.mp4");
        std::fs::rename(&output, &cut)?;
        let mut cmd = ffmpeg();
        cmd.arg("-i").arg(&cut).args([
            "-filter_complex",
            &crate::audio::mix_filter(&tracks, &mix_gains)?,
            "-map",
            "0:v:0",
            "-map",
            "[mix]",
        ]);
        for track in tracks
            .iter()
            .skip(usize::from(tracks[0].kind == AudioTrackKind::Mix))
        {
            if tracks.len() > 1 {
                cmd.args(["-map", &format!("0:a:{}", track.index)]);
            }
        }
        cmd.args([
            "-c",
            "copy",
            "-c:a:0",
            "aac",
            "-b:a:0",
            "160k",
            "-movflags",
            "+faststart",
        ]);
        track_metadata(&mut cmd, &output_tracks);
        cmd.arg(&output);
        run(cmd, total, &mut |p| progress(0.9 + p * 0.09), cancel)?;
    }
    ensure!(!cancel.load(Ordering::Relaxed), "export cancelled");
    let id = if req.replace_source {
        source.id.clone()
    } else {
        let base = format!("{}_edit", source.id);
        let mut candidate = base.clone();
        let mut suffix = 2;
        loop {
            ensure!(
                crate::clip::is_valid_id(&candidate),
                "edited clip id exceeds maximum length"
            );
            if !lib.dir().join(format!("{candidate}.json")).exists()
                && !lib.dir().join(format!("{candidate}.mp4")).exists()
                && !lib.dir().join(format!("{candidate}.mkv")).exists()
            {
                break candidate;
            }
            candidate = format!("{base}-{suffix}");
            suffix += 1;
        }
    };
    let mut clip = probe(&output, &id)?;
    clip.audio_tracks = output_tracks;
    clip.mix_gains = mix_gains;
    clip.title = req.title.clone();
    clip.app = source.app.clone();
    clip.tags = source.tags.clone();
    clip.favorite = source.favorite;
    clip.edited_from = Some(source.id.clone());
    let destination = if req.replace_source {
        input
    } else {
        lib.dir().join(format!("{id}.mp4"))
    };
    clip.file = destination
        .file_name()
        .context("missing filename")?
        .to_str()
        .context("non UTF8 filename")?
        .into();
    if req.replace_source {
        clip.created_at = source.created_at;
    }
    ensure!(!cancel.load(Ordering::Relaxed), "export cancelled");
    // Back up a replaced source until its sidecar is committed, allowing rollback on failure.
    let backup = work.path().join("original");
    if req.replace_source {
        std::fs::hard_link(&destination, &backup)?;
    }
    if req.replace_source {
        std::fs::rename(&output, &destination)?;
    } else {
        std::fs::hard_link(&output, &destination)?;
    }
    if let Err(e) = lib.update(&clip) {
        if req.replace_source {
            std::fs::rename(backup, &destination)?;
        } else {
            let _ = std::fs::remove_file(&destination);
        }
        return Err(e);
    }
    progress(1.0);
    Ok(clip)
}

/// Hard size ceiling for Discord share exports (15 MB = 15,000,000 bytes, safely under 15 MiB).
pub const DISCORD_MAX_BYTES: u64 = 15_000_000;

fn default_discord_max_bytes() -> u64 {
    DISCORD_MAX_BYTES
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShareRequest {
    pub source_id: String,
    /// Ranges to keep, in output order. Empty means the entire clip.
    #[serde(default)]
    pub keep: Vec<Segment>,
    #[serde(default)]
    pub track_gains: Vec<TrackGain>,
    /// Maximum output file size in bytes. Defaults to [`DISCORD_MAX_BYTES`].
    #[serde(default = "default_discord_max_bytes")]
    pub max_bytes: u64,
    /// Explicit destination path. When `None`, writes to `paths::shares_dir()`.
    #[serde(default)]
    pub output_path: Option<PathBuf>,
}

impl ShareRequest {
    /// Share the entire clip compressed for Discord (under 15 MB).
    pub fn for_discord(source_id: impl Into<String>) -> Self {
        Self {
            source_id: source_id.into(),
            keep: Vec::new(),
            track_gains: Vec::new(),
            max_bytes: DISCORD_MAX_BYTES,
            output_path: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareResult {
    pub path: PathBuf,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SharePlan {
    target_bytes: u64,
    video_kbps: u32,
    audio_kbps: u32,
    width: u32,
    height: u32,
    fps: u32,
    scale: bool,
    cap_fps: bool,
}

enum ShareAudioPlan {
    None,
    /// Single existing audio stream (already the combined Mix or the sole track).
    Single(u32),
    /// Combine all source tracks into one stereo Mix track using `audio::mix_filter`.
    Mix,
}

fn plan_share(
    duration_secs: f64,
    source_width: u32,
    source_height: u32,
    source_fps: u32,
    has_audio: bool,
    max_bytes: u64,
) -> anyhow::Result<SharePlan> {
    ensure!(
        duration_secs.is_finite() && duration_secs > 0.0,
        "invalid clip duration"
    );
    ensure!(max_bytes >= 256 * 1024, "target size limit is too small");
    // Leave 7% headroom for MP4 container overhead and rate-control variance.
    let target_bytes = (max_bytes as f64 * 0.93).floor() as u64;
    let total_kbps = ((target_bytes as f64 * 8.0) / (duration_secs * 1000.0)).floor() as u32;
    let min_total = if has_audio { 112 } else { 80 };
    ensure!(
        total_kbps >= min_total,
        "clip is too long to compress under {:.1} MB (try trimming it first)",
        max_bytes as f64 / 1_000_000.0
    );
    let audio_kbps = if !has_audio {
        0
    } else if total_kbps >= 1500 {
        128
    } else if total_kbps >= 700 {
        96
    } else if total_kbps >= 350 {
        64
    } else {
        (total_kbps / 4).clamp(32, 48)
    };
    let video_kbps = total_kbps.saturating_sub(audio_kbps).clamp(80, 12_000);
    let (max_height, max_fps) = if video_kbps >= 5000 {
        (1080, 60)
    } else if video_kbps >= 2500 {
        (720, 60)
    } else if video_kbps >= 1200 {
        (720, 30)
    } else if video_kbps >= 600 {
        (540, 30)
    } else {
        (360, 30)
    };
    let src_w = source_width.max(2);
    let src_h = source_height.max(2);
    let target_h = (src_h.min(max_height) & !1).max(2);
    let target_w = if target_h < src_h {
        let scaled = (f64::from(src_w) * f64::from(target_h) / f64::from(src_h) / 2.0).round() as u32 * 2;
        scaled.max(2)
    } else {
        (src_w & !1).max(2)
    };
    let src_fps = source_fps.clamp(1, 240);
    let target_fps = src_fps.min(max_fps);
    Ok(SharePlan {
        target_bytes,
        video_kbps,
        audio_kbps,
        width: target_w,
        height: target_h,
        fps: target_fps,
        scale: target_h < src_h || target_w < src_w,
        cap_fps: src_fps > target_fps,
    })
}

/// Export a Discord-compatible H.264/AAC MP4 strictly under `req.max_bytes` (default 15 MB),
/// combining all audio tracks into a single stereo Mix track.
pub fn share(
    lib: &Library,
    req: &ShareRequest,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> anyhow::Result<ShareResult> {
    ensure!(!cancel.load(Ordering::Relaxed), "export cancelled");
    ensure!(req.max_bytes >= 256 * 1024, "target size limit is too small");
    crate::audio::validate_gains(&req.track_gains)?;
    let source = lib.get(&req.source_id)?;
    let input = lib.checked_video_path(&source)?;
    ensure!(
        source.duration_secs.is_finite() && source.duration_secs > 0.0,
        "invalid source duration"
    );
    let (segments, is_full) = if req.keep.is_empty() {
        (
            vec![Segment {
                start_secs: 0.0,
                end_secs: source.duration_secs,
            }],
            true,
        )
    } else {
        let segs: Vec<_> = req
            .keep
            .iter()
            .filter_map(|s| {
                if !s.start_secs.is_finite() || !s.end_secs.is_finite() {
                    return None;
                }
                let start_secs = s.start_secs.clamp(0.0, source.duration_secs);
                let end_secs = s.end_secs.clamp(0.0, source.duration_secs);
                (end_secs > start_secs).then_some(Segment {
                    start_secs,
                    end_secs,
                })
            })
            .collect();
        ensure!(!segs.is_empty(), "no nonempty segments to share");
        let full = segs.len() == 1
            && segs[0].start_secs <= 0.01
            && (source.duration_secs - segs[0].end_secs).abs() <= 0.01;
        (segs, full)
    };
    let total: f64 = segments.iter().map(|s| s.end_secs - s.start_secs).sum();
    let probed = probe(&input, &source.id)?;
    let audio_count = probed.audio_tracks.len();
    let tracks = if source.audio_tracks.is_empty() {
        probed.audio_tracks
    } else {
        source.audio_tracks.clone()
    };
    ensure!(
        tracks.len() == audio_count,
        "audio track metadata does not match the file"
    );
    ensure!(
        tracks.iter().enumerate().all(|(i, t)| t.index == i as u32),
        "invalid audio track indices"
    );
    crate::audio::validate_gains(&source.mix_gains)?;
    let mut mix_gains = source.mix_gains.clone();
    for gain in &req.track_gains {
        if let Some(existing) = mix_gains.iter_mut().find(|g| g.kind == gain.kind) {
            *existing = gain.clone();
        } else {
            mix_gains.push(gain.clone());
        }
    }
    let gains_changed = req
        .track_gains
        .iter()
        .any(|g| g.gain != source.mix_gain(g.kind));
    let audio_plan = if tracks.is_empty() {
        ShareAudioPlan::None
    } else if tracks.len() == 1 {
        if gains_changed {
            ShareAudioPlan::Mix
        } else {
            ShareAudioPlan::Single(0)
        }
    } else if tracks[0].kind == AudioTrackKind::Mix && !gains_changed {
        ShareAudioPlan::Single(0)
    } else {
        ShareAudioPlan::Mix
    };

    let (dest, work) = if let Some(path) = &req.output_path {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        (path.clone(), tempfile::tempdir_in(parent)?)
    } else {
        let dir = crate::paths::shares_dir();
        std::fs::create_dir_all(&dir)?;
        (
            dir.join(format!("{}_discord.mp4", source.id)),
            tempfile::tempdir_in(&dir)?,
        )
    };
    let output = work.path().join("share.mp4");
    let single_mix_meta = [AudioTrack::new(0, AudioTrackKind::Mix)];
    progress(0.0);

    // Fast path: untrimmed H.264 clip already under the limit with a ready Mix track.
    if is_full
        && source.codec == "h264"
        && source.size_bytes < req.max_bytes
        && !matches!(audio_plan, ShareAudioPlan::Mix)
    {
        let mut cmd = ffmpeg_share();
        cmd.arg("-i").arg(&input).args(["-map", "0:v:0"]);
        if let ShareAudioPlan::Single(idx) = audio_plan {
            cmd.args(["-map", &format!("0:a:{idx}"), "-c:a", "copy"]);
            track_metadata(&mut cmd, &single_mix_meta);
        } else {
            cmd.arg("-an");
        }
        cmd.args(["-c:v", "copy", "-movflags", "+faststart"])
            .arg(&output);
        if run(cmd, total, progress, cancel).is_ok() {
            if let Ok(meta) = std::fs::metadata(&output) {
                if meta.len() < req.max_bytes {
                    ensure!(!cancel.load(Ordering::Relaxed), "export cancelled");
                    std::fs::rename(&output, &dest)?;
                    progress(1.0);
                    return Ok(ShareResult {
                        path: dest,
                        size_bytes: meta.len(),
                    });
                }
            }
        }
        ensure!(!cancel.load(Ordering::Relaxed), "export cancelled");
    }

    let mut plan = plan_share(
        total,
        source.width,
        source.height,
        source.fps,
        !matches!(audio_plan, ShareAudioPlan::None),
        req.max_bytes,
    )?;

    let build_video_filter = |plan: &SharePlan, hardware: bool| -> String {
        let mut filter = String::new();
        let source_label = if is_full {
            "[0:v:0]".to_string()
        } else {
            let mut labels = String::new();
            for (i, s) in segments.iter().enumerate() {
                filter.push_str(&format!(
                    "[0:v:0]trim=start={}:end={},setpts=PTS-STARTPTS[v{i}];",
                    s.start_secs, s.end_secs
                ));
                labels.push_str(&format!("[v{i}]"));
            }
            filter.push_str(&format!("{labels}concat=n={}:v=1:a=0[vcat];", segments.len()));
            "[vcat]".to_string()
        };
        let mut chain = Vec::new();
        if plan.cap_fps {
            chain.push(format!("fps={}", plan.fps));
        }
        if plan.scale {
            chain.push(format!("scale={}:{}", plan.width, plan.height));
        }
        chain.push(if hardware {
            "format=nv12,hwupload".to_string()
        } else {
            "format=yuv420p".to_string()
        });
        filter.push_str(&format!("{source_label}{}[v]", chain.join(",")));
        filter
    };

    let build_audio_filter = || -> anyhow::Result<Option<(String, &'static str)>> {
        match audio_plan {
            ShareAudioPlan::None => Ok(None),
            ShareAudioPlan::Single(idx) => {
                if is_full {
                    Ok(Some((
                        format!(
                            "[0:a:{idx}]aresample=48000:async=1:first_pts=0,aformat=channel_layouts=stereo[a]"
                        ),
                        "[a]",
                    )))
                } else if segments.len() == 1 {
                    let s = segments[0];
                    Ok(Some((
                        format!(
                            "[0:a:{idx}]aresample=48000:async=1:first_pts=0,aformat=channel_layouts=stereo,apad,atrim=start={}:end={},asetpts=PTS-STARTPTS[a]",
                            s.start_secs, s.end_secs
                        ),
                        "[a]",
                    )))
                } else {
                    let mut filter = String::new();
                    let mut labels = String::new();
                    for (i, s) in segments.iter().enumerate() {
                        filter.push_str(&format!(
                            "[0:a:{idx}]aresample=48000:async=1:first_pts=0,aformat=channel_layouts=stereo,apad,atrim=start={}:end={},asetpts=PTS-STARTPTS[a{i}];",
                            s.start_secs, s.end_secs
                        ));
                        labels.push_str(&format!("[a{i}]"));
                    }
                    filter.push_str(&format!("{labels}concat=n={}:v=0:a=1[a]", segments.len()));
                    Ok(Some((filter, "[a]")))
                }
            }
            ShareAudioPlan::Mix => {
                let mut filter = crate::audio::mix_filter(&tracks, &mix_gains)?;
                if is_full {
                    Ok(Some((filter, "[mix]")))
                } else if segments.len() == 1 {
                    let s = segments[0];
                    filter.push_str(&format!(
                        ";[mix]apad,atrim=start={}:end={},asetpts=PTS-STARTPTS[a]",
                        s.start_secs, s.end_secs
                    ));
                    Ok(Some((filter, "[a]")))
                } else {
                    let n = segments.len();
                    let splits: String = (0..n).map(|i| format!("[mx{i}]")).collect();
                    filter.push_str(&format!(";[mix]asplit={n}{splits};"));
                    let mut labels = String::new();
                    for (i, s) in segments.iter().enumerate() {
                        filter.push_str(&format!(
                            "[mx{i}]apad,atrim=start={}:end={},asetpts=PTS-STARTPTS[a{i}];",
                            s.start_secs, s.end_secs
                        ));
                        labels.push_str(&format!("[a{i}]"));
                    }
                    filter.push_str(&format!("{labels}concat=n={n}:v=0:a=1[a]"));
                    Ok(Some((filter, "[a]")))
                }
            }
        }
    };

    let audio_filter = build_audio_filter()?;

    // Attempt 1: VAAPI H.264 hardware encode for speed. If it fails or overshoots max_bytes,
    // fall back to libx264 2-pass which hits the size budget accurately.
    let mut size_bytes = None;
    {
        let mut filter = build_video_filter(&plan, true);
        let mut cmd = ffmpeg_share();
        cmd.args(["-vaapi_device", "/dev/dri/renderD128"])
            .arg("-i")
            .arg(&input);
        if let Some((af, _)) = &audio_filter {
            filter.push(';');
            filter.push_str(af);
        }
        cmd.args(["-filter_complex", &filter, "-map", "[v]"]);
        if let Some((_, label)) = &audio_filter {
            cmd.args([
                "-map",
                label,
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-b:a",
                &format!("{}k", plan.audio_kbps),
            ]);
            track_metadata(&mut cmd, &single_mix_meta);
        } else {
            cmd.arg("-an");
        }
        cmd.args([
            "-c:v",
            "h264_vaapi",
            "-rc_mode",
            "VBR",
            "-b:v",
            &format!("{}k", plan.video_kbps),
            "-maxrate",
            &format!("{}k", plan.video_kbps),
            "-bufsize",
            &format!("{}k", plan.video_kbps),
            "-bf",
            "0",
            "-g",
            &(plan.fps * KEYFRAME_INTERVAL_SECS).to_string(),
        ]);
        if !plan.cap_fps {
            cmd.args(["-fps_mode", "passthrough"]);
        }
        cmd.args(["-movflags", "+faststart"]).arg(&output);
        match run(cmd, total, &mut |p| progress(p * 0.95), cancel) {
            Ok(()) => {
                let len = std::fs::metadata(&output)?.len();
                if len < req.max_bytes {
                    size_bytes = Some(len);
                } else {
                    let ratio = (plan.target_bytes as f64 / len as f64).min(0.92);
                    plan.video_kbps = ((plan.video_kbps as f64 * ratio).floor() as u32).max(64);
                }
            }
            Err(e) if !cancel.load(Ordering::Relaxed) => {
                eprintln!("clippr: VAAPI share encode failed, using libx264 2-pass: {e:#}");
            }
            Err(e) => return Err(e),
        }
    }

    // Attempt 2 (& 3 if still over): libx264 2-pass for exact size control and high efficiency.
    let passlog = work.path().join("x264pass");
    for attempt in 0..2 {
        if size_bytes.is_some() {
            break;
        }
        ensure!(!cancel.load(Ordering::Relaxed), "export cancelled");
        let vfilter = build_video_filter(&plan, false);
        let maxrate = (plan.video_kbps as f64 * 1.25).round() as u32;
        let bufsize = plan.video_kbps * 2;
        let gop = (plan.fps * KEYFRAME_INTERVAL_SECS).to_string();

        // Pass 1 (video analysis only)
        let mut p1 = ffmpeg_share();
        p1.arg("-i")
            .arg(&input)
            .args([
                "-filter_complex",
                &vfilter,
                "-map",
                "[v]",
                "-an",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-b:v",
                &format!("{}k", plan.video_kbps),
                "-maxrate",
                &format!("{maxrate}k"),
                "-bufsize",
                &format!("{bufsize}k"),
                "-g",
                &gop,
                "-pass",
                "1",
                "-passlogfile",
            ])
            .arg(&passlog);
        if !plan.cap_fps {
            p1.args(["-fps_mode", "passthrough"]);
        }
        p1.args(["-f", "null", "/dev/null"]);
        run(p1, total, &mut |p| progress(p * 0.4), cancel)?;

        // Pass 2 (video + single combined audio track)
        let mut filter = vfilter;
        if let Some((af, _)) = &audio_filter {
            filter.push(';');
            filter.push_str(af);
        }
        let mut p2 = ffmpeg_share();
        p2.arg("-i")
            .arg(&input)
            .args(["-filter_complex", &filter, "-map", "[v]"]);
        if let Some((_, label)) = &audio_filter {
            p2.args([
                "-map",
                label,
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-b:a",
                &format!("{}k", plan.audio_kbps),
            ]);
            track_metadata(&mut p2, &single_mix_meta);
        } else {
            p2.arg("-an");
        }
        p2.args([
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-b:v",
            &format!("{}k", plan.video_kbps),
            "-maxrate",
            &format!("{maxrate}k"),
            "-bufsize",
            &format!("{bufsize}k"),
            "-g",
            &gop,
            "-pass",
            "2",
            "-passlogfile",
        ])
        .arg(&passlog);
        if !plan.cap_fps {
            p2.args(["-fps_mode", "passthrough"]);
        }
        p2.args(["-movflags", "+faststart"]).arg(&output);
        run(p2, total, &mut |p| progress(0.4 + p * 0.55), cancel)?;

        let len = std::fs::metadata(&output)?.len();
        if len < req.max_bytes {
            size_bytes = Some(len);
        } else if attempt == 0 {
            let ratio = ((req.max_bytes as f64 * 0.88) / len as f64).min(0.88);
            plan.video_kbps = ((plan.video_kbps as f64 * ratio).floor() as u32).max(48);
            if plan.audio_kbps > 64 {
                plan.audio_kbps = 64;
            }
        } else {
            anyhow::bail!(
                "compressed clip ({:.1} MB) exceeded the {:.1} MB limit",
                len as f64 / 1_000_000.0,
                req.max_bytes as f64 / 1_000_000.0
            );
        }
    }

    let size_bytes = size_bytes.context("share encode produced no output")?;
    ensure!(!cancel.load(Ordering::Relaxed), "export cancelled");
    std::fs::rename(&output, &dest)?;
    progress(1.0);
    Ok(ShareResult {
        path: dest,
        size_bytes,
    })
}

fn ffmpeg_share() -> Command {
    let mut cmd = Command::new("nice");
    cmd.args([
        "-n",
        "10",
        "ffmpeg",
        "-nostdin",
        "-v",
        "error",
        "-y",
        "-progress",
        "pipe:1",
        "-nostats",
    ]);
    cmd
}

fn track_metadata(cmd: &mut Command, tracks: &[AudioTrack]) {
    for track in tracks {
        let index = track.index;
        cmd.args([
            &format!("-metadata:s:a:{index}"),
            &format!("title={}", track.label),
            &format!("-metadata:s:a:{index}"),
            &format!("handler_name={}", track.label),
            &format!("-disposition:a:{index}"),
            &String::from(if index == 0 { "default" } else { "0" }),
        ]);
    }
}

fn ffmpeg() -> Command {
    let mut cmd = Command::new("nice");
    cmd.args([
        "-n",
        "10",
        "ffmpeg",
        "-nostdin",
        "-v",
        "error",
        "-y",
        "-progress",
        "pipe:1",
        "-nostats",
        "-filter_complex_threads",
        "1",
        "-threads",
        "1",
    ]);
    cmd
}

fn run(
    mut cmd: Command,
    total: f64,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> anyhow::Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "export cancelled");
    let mut errors = tempfile::tempfile()?;
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(errors.try_clone()?)
        .spawn()
        .context("starting ffmpeg")?;
    let stdout = child.stdout.take().context("missing progress pipe")?;
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(time) = line
                .strip_prefix("out_time_us=")
                .and_then(|s| s.parse::<f64>().ok())
            {
                if tx.send(time).is_err() {
                    break;
                }
            }
        }
    });
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            anyhow::bail!("export cancelled");
        }
        for time in rx.try_iter() {
            progress((time / 1_000_000.0 / total).clamp(0.0, 0.99) as f32);
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = reader.join();
    if !status.success() {
        use std::io::{Seek, SeekFrom};
        errors.seek(SeekFrom::Start(0))?;
        let mut message = String::new();
        errors.read_to_string(&mut message)?;
        anyhow::bail!("ffmpeg failed: {message}");
    }
    progress(1.0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_kills_running_ffmpeg() -> anyhow::Result<()> {
        let cancel = AtomicBool::new(false);
        let mut cmd = ffmpeg();
        cmd.args([
            "-re",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x64:rate=10",
            "-t",
            "60",
            "-f",
            "null",
            "-",
        ]);
        let started = std::time::Instant::now();
        let result = run(
            cmd,
            60.0,
            &mut |p| {
                if p > 0.0 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &cancel,
        );
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(started.elapsed() < Duration::from_secs(5));
        Ok(())
    }

    #[test]
    fn share_plan_adapts_bitrate_resolution_and_fps() -> anyhow::Result<()> {
        // 30s 1440p60 clip under 15 MB -> ~3.7 Mbps total, 128k audio, 720p60
        let plan = plan_share(30.0, 2560, 1440, 60, true, DISCORD_MAX_BYTES)?;
        assert_eq!(plan.audio_kbps, 128);
        assert!(plan.video_kbps >= 2500 && plan.video_kbps < 5000);
        assert_eq!((plan.width, plan.height, plan.fps), (1280, 720, 60));
        assert!(plan.scale && !plan.cap_fps);

        // 120s 1080p60 clip under 15 MB -> drops to 540p30
        let long = plan_share(120.0, 1920, 1080, 60, true, DISCORD_MAX_BYTES)?;
        assert_eq!(long.audio_kbps, 96);
        assert_eq!((long.width, long.height, long.fps), (960, 540, 30));
        assert!(long.scale && long.cap_fps);

        // Never upscales a small low-fps source
        let small = plan_share(10.0, 640, 360, 24, false, DISCORD_MAX_BYTES)?;
        assert_eq!(small.audio_kbps, 0);
        assert_eq!((small.width, small.height, small.fps), (640, 360, 24));
        assert!(!small.scale && !small.cap_fps);

        // Rejects clips too long to fit under the limit
        assert!(plan_share(3600.0, 1920, 1080, 60, true, DISCORD_MAX_BYTES).is_err());
        assert!(plan_share(10.0, 1920, 1080, 60, true, 1024).is_err());
        Ok(())
    }
}
