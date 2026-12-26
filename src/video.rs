//! In-viewer video playback through ffmpeg's decoded-frame pipe.
//!
//! Frames are normalized to a 16:9 RGBA stream so egui can upload them as a
//! texture regardless of the source pixel format or aspect ratio. Audio is
//! handled separately by the existing audio backend.

use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use eframe::egui;

use crate::plugin;

pub const FRAME_WIDTH: usize = 1280;
pub const FRAME_HEIGHT: usize = 720;
pub const FRAME_BYTES: usize = FRAME_WIDTH * FRAME_HEIGHT * 4;
pub const VIDEO_FPS: u32 = 30;
const FRAME_CHANNEL_CAPACITY: usize = 2;
const VIDEO_FILTER: &str = "scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2:black,fps=30";

#[derive(Clone, Debug, PartialEq)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub duration: Option<Duration>,
    pub has_audio: bool,
    pub format: String,
    pub size: u64,
}

pub enum VideoMessage {
    Frame { pixels: Vec<u8>, index: u64 },
    Finished,
    Error(String),
}

/// Playback timestamp of a decoded frame, relative to the start of the file.
pub fn frame_timestamp(seek_start: Duration, index: u64) -> Duration {
    seek_start + Duration::from_secs_f64(index as f64 / f64::from(VIDEO_FPS))
}

pub struct VideoDecoder {
    frames: Receiver<VideoMessage>,
    cancel: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    thread: Option<JoinHandle<()>>,
}

impl VideoDecoder {
    /// Spawn a decoder at `seek_start`. When `first_frame_only` is true, the
    /// worker decodes exactly one frame (used to preview a paused seek) and
    /// then waits until the caller stops it.
    pub fn spawn(
        path: &Path,
        ctx: egui::Context,
        seek_start: Duration,
        first_frame_only: bool,
    ) -> Result<Self, String> {
        let ffmpeg = plugin::find_program("ffmpeg")
            .ok_or_else(|| "動画の再生には ffmpeg（FFmpeg）が必要です".to_owned())?;
        let mut command = Command::new(ffmpeg);
        command.arg("-v").arg("error").arg("-nostdin");
        if !seek_start.is_zero() {
            command
                .arg("-ss")
                .arg(format!("{:.3}", seek_start.as_secs_f64()));
        }
        command
            .arg("-re")
            .arg("-i")
            .arg(path)
            .arg("-an")
            .arg("-sn")
            .arg("-dn")
            .arg("-vf")
            .arg(VIDEO_FILTER)
            .arg("-pix_fmt")
            .arg("rgba")
            .arg("-f")
            .arg("rawvideo")
            .arg("-");
        if let Some(dir) = path.parent() {
            command.current_dir(dir);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command
            .spawn()
            .map_err(|err| format!("ffmpeg を起動できません: {err}"))?;
        let mut stdout = child.stdout.take().expect("ffmpeg stdout is piped");
        let child = Arc::new(Mutex::new(Some(child)));
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let frame_only = Arc::new(AtomicBool::new(first_frame_only));
        let worker_frame_only = frame_only.clone();
        let worker_child = child.clone();
        let (tx, frames) = sync_channel(FRAME_CHANNEL_CAPACITY);
        let thread = thread::spawn(move || {
            let mut buffer = vec![0u8; FRAME_BYTES];
            let mut error = None;
            let mut frame_index = 0u64;
            let mut primed = false;
            loop {
                if worker_cancel.load(Ordering::Relaxed) {
                    break;
                }
                // A single-frame decoder emits its first frame, then stops
                // reading until the UI stops the thread.
                if primed && worker_frame_only.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                match stdout.read_exact(&mut buffer) {
                    Ok(()) => {
                        let index = frame_index;
                        frame_index = frame_index.saturating_add(1);
                        primed = true;
                        let frame = std::mem::take(&mut buffer);
                        match tx.try_send(VideoMessage::Frame {
                            pixels: frame,
                            index,
                        }) {
                            Ok(()) => buffer = vec![0u8; FRAME_BYTES],
                            Err(TrySendError::Full(VideoMessage::Frame { pixels, .. })) => {
                                buffer = pixels;
                            }
                            Err(_) => break,
                        }
                        ctx.request_repaint();
                    }
                    Err(err) => {
                        if err.kind() != ErrorKind::UnexpectedEof
                            && !worker_cancel.load(Ordering::Relaxed)
                        {
                            error = Some(format!("動画を読み込めません: {err}"));
                        }
                        break;
                    }
                }
            }
            if !worker_cancel.load(Ordering::Relaxed) {
                let mut slot = worker_child.lock().expect("video child mutex poisoned");
                if let Some(mut child) = slot.take() {
                    match child.wait() {
                        Ok(status) if status.success() => {}
                        Ok(status) => {
                            error = Some(format!(
                                "動画を再生できませんでした（終了コード {}）",
                                status
                                    .code()
                                    .map(|code| code.to_string())
                                    .unwrap_or_else(|| "不明".to_owned())
                            ));
                        }
                        Err(err) => error = Some(format!("動画プレーヤーを待機できません: {err}")),
                    }
                }
                let message = match error {
                    Some(error) => VideoMessage::Error(error),
                    None => VideoMessage::Finished,
                };
                // Never block a final message forever: `stop()` joins this
                // thread and drains the channel while waiting. Retry while
                // the channel is full, but give cancellation priority.
                let mut pending = Some(message);
                while let Some(message) = pending.take() {
                    if worker_cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    match tx.try_send(message) {
                        Ok(()) => {
                            ctx.request_repaint();
                        }
                        Err(TrySendError::Full(message)) => {
                            pending = Some(message);
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                }
            }
        });
        Ok(Self {
            frames,
            cancel,
            child,
            thread: Some(thread),
        })
    }

    pub fn try_next(&self) -> Option<VideoMessage> {
        self.frames.try_recv().ok()
    }

    pub fn stop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(mut child) = self
            .child
            .lock()
            .expect("video child mutex poisoned")
            .take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(thread) = self.thread.take() {
            // The worker may be blocked sending a final message into a full
            // channel. Drain it so `join` cannot deadlock on viewer close.
            while self.frames.try_recv().is_ok() {}
            let _ = thread.join();
        }
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn probe(path: &Path) -> Result<VideoInfo, String> {
    let ffprobe = plugin::find_program("ffprobe")
        .ok_or_else(|| "動画の情報を取得するには ffprobe（FFmpeg）が必要です".to_owned())?;
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .map_err(|err| format!("ffprobe を起動できません: {err}"))?;
    if !output.status.success() {
        return Err("動画の情報を取得できませんでした".to_owned());
    }
    let mut info = parse_probe_json(&output.stdout)?;
    info.format = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_uppercase())
        .unwrap_or_else(|| "VIDEO".to_owned());
    info.size = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    Ok(info)
}

fn parse_probe_json(bytes: &[u8]) -> Result<VideoInfo, String> {
    let json: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|err| format!("動画情報を解析できません: {err}"))?;
    let streams = json
        .get("streams")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "動画の情報を取得できませんでした".to_owned())?;
    let video = streams
        .iter()
        .find(|stream| {
            stream.get("codec_type").and_then(serde_json::Value::as_str) == Some("video")
                && stream
                    .get("disposition")
                    .and_then(|disposition| disposition.get("attached_pic"))
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0)
                    == 0
        })
        .or_else(|| {
            streams.iter().find(|stream| {
                stream.get("codec_type").and_then(serde_json::Value::as_str) == Some("video")
            })
        })
        .ok_or_else(|| "映像ストリームが見つかりません".to_owned())?;
    let width = video
        .get("width")
        .and_then(serde_json::Value::as_u64)
        .and_then(|width| u32::try_from(width).ok())
        .filter(|width| *width > 0)
        .ok_or_else(|| "動画の画像サイズが不正です".to_owned())?;
    let height = video
        .get("height")
        .and_then(serde_json::Value::as_u64)
        .and_then(|height| u32::try_from(height).ok())
        .filter(|height| *height > 0)
        .ok_or_else(|| "動画の画像サイズが不正です".to_owned())?;
    let duration = json
        .get("format")
        .and_then(|format| format.get("duration"))
        .and_then(serde_json::Value::as_str)
        .and_then(|seconds| seconds.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
    let has_audio = streams.iter().any(|stream| {
        stream.get("codec_type").and_then(serde_json::Value::as_str) == Some("audio")
    });
    Ok(VideoInfo {
        width,
        height,
        duration,
        has_audio,
        format: String::new(),
        size: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_metadata_prefers_the_movie_stream_over_cover_art() {
        let json = r#"{
            "streams": [
                {"codec_type": "audio", "codec_name": "aac"},
                {"codec_type": "video", "width": 160, "height": 120,
                 "disposition": {"attached_pic": 1}},
                {"codec_type": "video", "width": 1920, "height": 1080,
                 "disposition": {"attached_pic": 0}}
            ],
            "format": {"duration": "12.500000"}
        }"#;
        let info = parse_probe_json(json.as_bytes()).unwrap();
        assert_eq!((info.width, info.height), (1920, 1080));
        assert_eq!(info.duration, Some(Duration::from_millis(12_500)));
        assert!(info.has_audio);
        assert!(parse_probe_json(br#"{"streams":[{"codec_type":"audio"}]}"#).is_err());
        assert!(parse_probe_json(b"not json").is_err());
    }

    #[test]
    fn frame_timestamps_follow_the_output_frame_rate_and_seek_offset() {
        let start = Duration::from_secs(7);
        assert_eq!(frame_timestamp(start, 0), start);
        assert_eq!(
            frame_timestamp(start, 15),
            start + Duration::from_millis(500)
        );
        assert_eq!(frame_timestamp(start, 30), start + Duration::from_secs(1));
        assert_eq!(
            frame_timestamp(Duration::ZERO, 449),
            Duration::from_secs_f64(449.0 / 30.0)
        );
    }
}
