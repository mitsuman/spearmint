//! External command plugins and the built-in audio playback plugin.
//!
//! Plugins are intentionally process-based so that adding one never requires
//! rebuilding Spearmint or loading native code into the process. Each plugin
//! maps file extensions to either the built-in audio player or an argv-style
//! external command.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use encoding_rs::SHIFT_JIS;
use serde::Deserialize;

/// File extensions handled by the built-in audio plugin.
const AUDIO_FADE_SECS: f64 = 0.3;

pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "mp2", "wma", "wav", "flac", "m4a", "aac", "ogg", "oga", "opus", "aiff", "aif", "caf",
    "ape", "wv", "mka", "dsf", "dff", "mod", "s3m", "xm", "it",
];

const TRACKER_EXTENSIONS: &[&str] = &["mod", "s3m", "xm", "it"];

/// Extensions that macOS's bundled `afplay` can open without FFmpeg.
#[cfg(target_os = "macos")]
const AFPLAY_EXTENSIONS: &[&str] = &[
    "mp3", "wav", "aiff", "aif", "caf", "m4a", "aac", "flac", "opus",
];

#[derive(Clone, Debug)]
pub enum PluginAction {
    Audio,
    /// Program and fixed arguments. Placeholders are expanded per launch.
    Command(Vec<String>),
}

#[derive(Clone, Debug)]
pub struct Plugin {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub extensions: Vec<String>,
    pub action: PluginAction,
    pub builtin: bool,
}

#[derive(Clone, Debug)]
pub struct PluginStore {
    pub dir: Option<PathBuf>,
    pub plugins: Vec<Plugin>,
    pub errors: Vec<String>,
}

impl PluginStore {
    pub fn load() -> Self {
        Self::load_from(crate::config::plugins_dir())
    }

    /// Load all `*.json` plugin manifests from `dir`, then append the built-in
    /// audio plugin. External plugins are tried before the built-in one, so a
    /// user can override an audio extension with another player.
    pub fn load_from(dir: Option<PathBuf>) -> Self {
        let mut plugins = Vec::new();
        let mut errors = Vec::new();
        if let Some(dir) = dir.as_deref() {
            if let Err(err) = fs::create_dir_all(dir) {
                errors.push(format!(
                    "プラグインフォルダを作成できません: {} ({err})",
                    dir.display()
                ));
            }
            let mut paths: Vec<PathBuf> = Vec::new();
            match fs::read_dir(dir) {
                Ok(entries) => {
                    for entry in entries {
                        match entry {
                            Ok(entry) => {
                                let path = entry.path();
                                if path.is_file()
                                    && path
                                        .extension()
                                        .and_then(|ext| ext.to_str())
                                        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                                {
                                    paths.push(path);
                                }
                            }
                            Err(err) => errors.push(format!(
                                "プラグインフォルダを読み取れません: {} ({err})",
                                dir.display()
                            )),
                        }
                    }
                }
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => errors.push(format!(
                    "プラグインフォルダを読み取れません: {} ({err})",
                    dir.display()
                )),
                Err(_) => {}
            }
            paths.sort_by_key(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default()
            });
            let mut seen_ids = HashSet::new();
            for path in paths {
                let label = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                let text = match fs::read_to_string(&path) {
                    Ok(text) => text,
                    Err(err) => {
                        errors.push(format!("{label}: 読み込めません: {err}"));
                        continue;
                    }
                };
                let manifest: Manifest = match serde_json::from_str(&text) {
                    Ok(manifest) => manifest,
                    Err(err) => {
                        errors.push(format!("{label}: JSON を解釈できません: {err}"));
                        continue;
                    }
                };
                match manifest.into_plugin(&path, &mut seen_ids) {
                    Ok(plugin) => plugins.push(plugin),
                    Err(err) => errors.push(format!("{label}: {err}")),
                }
            }
        }
        plugins.push(builtin_audio_plugin());
        Self {
            dir,
            plugins,
            errors,
        }
    }

    pub fn reload(&mut self) {
        *self = Self::load();
    }

    pub fn find_for_path(&self, path: &Path) -> Option<&Plugin> {
        let ext = extension_lower(path)?;
        self.plugins
            .iter()
            .find(|plugin| plugin.extensions.iter().any(|wanted| wanted == &ext))
    }
}

fn builtin_audio_plugin() -> Plugin {
    Plugin {
        id: "audio".to_owned(),
        name: "オーディオ再生".to_owned(),
        description: Some(
            "音声ファイルを再生します。ffplay を優先し、環境に応じて openmpt123 / afplay / mpv / VLC などを使います。MOD / S3M / XM / IT は openmpt123 を使います。"
                .to_owned(),
        ),
        extensions: AUDIO_EXTENSIONS.iter().map(|ext| (*ext).to_owned()).collect(),
        action: PluginAction::Audio,
        builtin: true,
    }
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    description: Option<String>,
    extensions: Vec<String>,
    command: Vec<String>,
}

impl Manifest {
    fn into_plugin(self, path: &Path, seen_ids: &mut HashSet<String>) -> Result<Plugin, String> {
        let name = self.name.trim().to_owned();
        if name.is_empty() {
            return Err("name を入力してください".to_owned());
        }
        let id = self
            .id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .or_else(|| {
                path.file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        if id.is_empty() {
            return Err("id を入力してください".to_owned());
        }
        if id == "audio" {
            return Err("id 'audio' は内蔵プラグインで予約されています".to_owned());
        }
        let mut extensions: Vec<String> = Vec::new();
        for raw in self.extensions {
            match normalize_extension(&raw) {
                Some(ext) => {
                    if !extensions.contains(&ext) {
                        extensions.push(ext);
                    }
                }
                None => return Err(format!("拡張子が不正です: {raw:?}")),
            }
        }
        if extensions.is_empty() {
            return Err("extensions を 1 つ以上指定してください".to_owned());
        }
        if self.command.is_empty() {
            return Err("command を 1 つ以上指定してください".to_owned());
        }
        if self.command[0].trim().is_empty() {
            return Err("command の実行ファイルが空です".to_owned());
        }
        if !seen_ids.insert(id.clone()) {
            return Err(format!("id が重複しています: {id}"));
        }
        let description = self
            .description
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        Ok(Plugin {
            id,
            name,
            description,
            extensions,
            action: PluginAction::Command(self.command),
            builtin: false,
        })
    }
}

fn normalize_extension(raw: &str) -> Option<String> {
    let mut ext = raw.trim();
    if let Some(rest) = ext.strip_prefix("*.") {
        ext = rest;
    } else {
        ext = ext.strip_prefix('.').unwrap_or(ext);
    }
    ext = ext.trim();
    if ext.is_empty()
        || ext
            .chars()
            .any(|ch| matches!(ch, '.' | '*' | '?' | '/' | '\\' | ' ' | '\t'))
    {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

fn extension_lower(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
}

fn is_tracker_extension(ext: &str) -> bool {
    TRACKER_EXTENSIONS.contains(&ext)
}

fn target_name(target: &Path) -> String {
    target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| target.to_string_lossy().into_owned())
}

/// Expand `{file}`, `{name}`, `{dir}`, and `{ext}` in one pass so placeholder
/// text inside a filename is never expanded again.
pub fn expand_placeholders(template: &str, target: &Path) -> String {
    let file = target.to_string_lossy().into_owned();
    let name = target_name(target);
    let dir = target
        .parent()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = target
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut output = String::with_capacity(template.len() + file.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        output.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find('}') {
            let value = match &after[..close] {
                "file" => Some(file.as_str()),
                "name" => Some(name.as_str()),
                "dir" => Some(dir.as_str()),
                "ext" => Some(ext.as_str()),
                _ => None,
            };
            if let Some(value) = value {
                output.push_str(value);
                rest = &after[close + 1..];
                continue;
            }
        }
        output.push('{');
        rest = after;
    }
    output.push_str(rest);
    output
}

/// Launch a non-audio plugin command. The process runs in the target file's
/// parent directory and is reaped on a detached waiter thread.
pub fn launch_plugin(plugin: &Plugin, target: &Path) -> Result<(), String> {
    let command = match &plugin.action {
        PluginAction::Command(command) => command,
        PluginAction::Audio => {
            return Err("内蔵オーディオプラグインは直接起動できません".to_owned())
        }
    };
    if command.is_empty() {
        return Err("プラグインの command が空です".to_owned());
    }
    let args: Vec<String> = command
        .iter()
        .map(|arg| expand_placeholders(arg, target))
        .collect();
    let program = &args[0];
    if program.trim().is_empty() {
        return Err("プラグインの実行ファイルが空です".to_owned());
    }
    let mut process = Command::new(program);
    process.args(&args[1..]);
    if let Some(dir) = target.parent() {
        process.current_dir(dir);
    }
    process.stdin(Stdio::null());
    let mut child = process
        .spawn()
        .map_err(|err| format!("プラグイン「{}」を起動できません: {err}", plugin.name))?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub struct ManagedAudio {
    pub player: String,
    pub child: Child,
    /// Set to fade the remaining PCM stream to silence over 0.1 seconds.
    pub fade_out: Option<Arc<AtomicBool>>,
}

#[allow(dead_code)] // `Detached` is constructed only on Windows
pub enum AudioStart {
    Managed(ManagedAudio),
    /// Used only by the Windows default-association fallback, which cannot be
    /// tied to a child process or stopped from Spearmint.
    Detached {
        player: String,
    },
}

fn executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.is_file()
            && path
                .metadata()
                .map(|meta| meta.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "exe" | "com"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.is_file()
    }
}

pub(crate) fn find_program(name: &str) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.exe"), format!("{name}.com")]
    } else {
        vec![name.to_owned()]
    };
    #[cfg_attr(target_os = "windows", allow(unused_mut))]
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|path| env::split_paths(&path).collect())
        .unwrap_or_default();
    #[cfg(target_os = "macos")]
    {
        for dir in [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/Applications/VLC.app/Contents/MacOS",
            "/Applications/mpv.app/Contents/MacOS",
        ] {
            dirs.push(PathBuf::from(dir));
        }
    }
    #[cfg(target_os = "linux")]
    {
        for dir in ["/usr/local/bin", "/usr/bin", "/bin", "/snap/bin"] {
            dirs.push(PathBuf::from(dir));
        }
    }
    let mut seen = HashSet::new();
    for dir in dirs {
        if dir.as_os_str().is_empty() || !seen.insert(dir.clone()) {
            continue;
        }
        for name in &names {
            let candidate = dir.join(name);
            if executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn is_afplay_extension(ext: &str) -> bool {
    AFPLAY_EXTENSIONS.contains(&ext)
}

fn spawn_managed(mut command: Command, player: &str, path: &Path) -> Result<AudioStart, String> {
    if let Some(dir) = path.parent() {
        command.current_dir(dir);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = command
        .spawn()
        .map_err(|err| format!("{player} を起動できません: {err}"))?;
    Ok(AudioStart::Managed(ManagedAudio {
        player: player.to_owned(),
        child,
        fade_out: None,
    }))
}

fn audio_missing_message(ext: &str) -> String {
    if is_tracker_extension(ext) {
        "MOD / S3M / XM / IT を再生するには openmpt123（libopenmpt）が必要です。Shift+P のプラグイン一覧から独自の再生プラグインも追加できます。".to_owned()
    } else if ext == "wma" {
        "WMA を再生するには ffplay（FFmpeg）、mpv、または VLC が必要です。Shift+P のプラグイン一覧から独自の再生プラグインも追加できます。".to_owned()
    } else {
        "再生できるオーディオプレーヤーが見つかりません。ffplay（FFmpeg）、mpv、または VLC をインストールしてください。".to_owned()
    }
}

fn audio_fade_filter(duration: Option<Duration>, fade_in: bool, fade_out: bool) -> Option<String> {
    let total = duration
        .map(|duration| duration.as_secs_f64())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0);
    let fade = total
        .map(|seconds| seconds.min(AUDIO_FADE_SECS))
        .unwrap_or(AUDIO_FADE_SECS);
    let mut filters = Vec::new();
    if fade_in {
        filters.push(format!("afade=t=in:st=0:d={fade:.3}"));
    }
    if fade_out {
        if let Some(total) = total {
            let start = (total - fade).max(0.0);
            filters.push(format!("afade=t=out:st={start:.3}:d={fade:.3}"));
        }
    }
    (!filters.is_empty()).then(|| filters.join(","))
}

const AUDIO_STREAM_RATE: u32 = 48_000;
const AUDIO_STREAM_CHANNELS: usize = 2;
const AUDIO_QUIT_FADE_SECS: f64 = 0.1;
const AUDIO_STREAM_CHUNK_BYTES: usize = 8_192;

fn audio_quit_fade_samples() -> usize {
    (AUDIO_QUIT_FADE_SECS * AUDIO_STREAM_RATE as f64 * AUDIO_STREAM_CHANNELS as f64).round()
        as usize
}

/// Scale the next `total_samples - *applied` samples down to silence with a
/// linear envelope. Returns the number of processed bytes.
fn apply_stream_fade(buffer: &mut [u8], total_samples: usize, applied: &mut usize) -> usize {
    if total_samples == 0 {
        return 0;
    }
    let mut processed = 0;
    for sample in buffer.as_chunks_mut::<4>().0 {
        if *applied >= total_samples {
            break;
        }
        let value = f32::from_le_bytes(*sample);
        let remaining = total_samples - *applied;
        let gain = remaining.saturating_sub(1) as f32 / total_samples as f32;
        *sample = (value * gain).to_le_bytes();
        *applied += 1;
        processed += 4;
    }
    processed
}

fn read_stream_chunk(reader: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn pump_ffplay_stream(mut source: impl Read, mut sink: impl Write, fade_out: &AtomicBool) {
    let total_samples = audio_quit_fade_samples();
    let mut applied = 0;
    let mut fading = false;
    let mut buffer = vec![0u8; AUDIO_STREAM_CHUNK_BYTES];
    loop {
        if !fading && fade_out.load(Ordering::Relaxed) {
            fading = true;
        }
        let read = match read_stream_chunk(&mut source, &mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => break,
        };
        if !fading && fade_out.load(Ordering::Relaxed) {
            fading = true;
        }
        if fading {
            let usable = read - read % 4;
            let written = apply_stream_fade(&mut buffer[..usable], total_samples, &mut applied);
            if written > 0 && sink.write_all(&buffer[..written]).is_err() {
                break;
            }
            if applied >= total_samples {
                break;
            }
        } else if sink.write_all(&buffer[..read]).is_err() {
            break;
        }
    }
    drop(sink);
}

fn start_ffplay_stream(
    ffplay: &Path,
    ffmpeg: &Path,
    path: &Path,
    duration: Option<Duration>,
    fade_in: bool,
    fade_out: bool,
    start_at: Duration,
) -> Result<AudioStart, String> {
    let dir = path.parent();
    let remaining = duration.map(|duration| duration.saturating_sub(start_at));
    let mut decoder = Command::new(ffmpeg);
    decoder.arg("-v").arg("error").arg("-nostdin");
    if !start_at.is_zero() {
        decoder
            .arg("-ss")
            .arg(format!("{:.3}", start_at.as_secs_f64()));
    }
    decoder
        .arg("-re")
        .arg("-i")
        .arg(path)
        .arg("-vn")
        .arg("-f")
        .arg("f32le")
        .arg("-ar")
        .arg(AUDIO_STREAM_RATE.to_string())
        .arg("-ch_layout")
        .arg("stereo")
        .arg("-");
    if let Some(dir) = dir {
        decoder.current_dir(dir);
    }
    decoder
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut decoder = decoder
        .spawn()
        .map_err(|err| format!("ffmpeg を起動できません: {err}"))?;

    let mut player = Command::new(ffplay);
    player
        .arg("-nodisp")
        .arg("-autoexit")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error");
    if let Some(filter) = audio_fade_filter(remaining, fade_in, fade_out) {
        player.arg("-af").arg(filter);
    }
    player
        .arg("-f")
        .arg("f32le")
        .arg("-ar")
        .arg(AUDIO_STREAM_RATE.to_string())
        .arg("-ch_layout")
        .arg("stereo")
        .arg("-i")
        .arg("-");
    if let Some(dir) = dir {
        player.current_dir(dir);
    }
    player
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = match player.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = decoder.kill();
            let _ = decoder.wait();
            return Err(format!("ffplay を起動できません: {err}"));
        }
    };
    let source = decoder.stdout.take().expect("ffmpeg stdout is piped");
    let sink = child.stdin.take().expect("ffplay stdin is piped");
    let fade = Arc::new(AtomicBool::new(false));
    let worker_fade = fade.clone();
    thread::spawn(move || {
        pump_ffplay_stream(source, sink, &worker_fade);
        if !matches!(decoder.try_wait(), Ok(Some(_))) {
            let _ = decoder.kill();
            let _ = decoder.wait();
        }
    });
    Ok(AudioStart::Managed(ManagedAudio {
        player: "ffplay".to_owned(),
        child,
        fade_out: Some(fade),
    }))
}

/// Spawn the best available player starting at `start_at`. Seeking is exact
/// for the ffplay + ffmpeg PCM pipeline; players that cannot seek are skipped
/// when `start_at` is non-zero so audio never restarts from the beginning.
pub fn start_audio_from(
    path: &Path,
    duration: Option<Duration>,
    fade_in: bool,
    fade_out: bool,
    start_at: Duration,
) -> Result<AudioStart, String> {
    let ext = extension_lower(path).unwrap_or_default();
    if is_tracker_extension(&ext) {
        if let Some(openmpt) = find_program("openmpt123") {
            let mut command = Command::new(openmpt);
            command.arg("--batch").arg("--quiet");
            if !start_at.is_zero() {
                command
                    .arg("--seek")
                    .arg(format!("{:.3}", start_at.as_secs_f64()));
            }
            command.arg("--").arg(path);
            return spawn_managed(command, "openmpt123", path);
        }
    }
    if let Some(ffplay) = find_program("ffplay") {
        if let Some(ffmpeg) = find_program("ffmpeg") {
            return start_ffplay_stream(
                &ffplay, &ffmpeg, path, duration, fade_in, fade_out, start_at,
            );
        }
        let mut command = Command::new(ffplay);
        command
            .arg("-nodisp")
            .arg("-autoexit")
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error");
        if !start_at.is_zero() {
            command
                .arg("-ss")
                .arg(format!("{:.3}", start_at.as_secs_f64()));
        }
        let remaining = duration.map(|duration| duration.saturating_sub(start_at));
        if let Some(filter) = audio_fade_filter(remaining, fade_in, fade_out) {
            command.arg("-af").arg(filter);
        }
        command.arg(path);
        return spawn_managed(command, "ffplay", path);
    }
    #[cfg(target_os = "macos")]
    {
        if start_at.is_zero() && is_afplay_extension(&ext) && Path::new("/usr/bin/afplay").is_file()
        {
            let mut command = Command::new("/usr/bin/afplay");
            command.arg(path);
            return spawn_managed(command, "afplay", path);
        }
    }
    if let Some(mpv) = find_program("mpv") {
        let mut command = Command::new(mpv);
        command.arg("--no-video").arg("--really-quiet");
        if !start_at.is_zero() {
            command.arg(format!("--start={:.3}", start_at.as_secs_f64()));
        }
        command.arg(path);
        return spawn_managed(command, "mpv", path);
    }
    if let Some(vlc) = find_program("vlc").or_else(|| find_program("cvlc")) {
        let mut command = Command::new(vlc);
        command
            .arg("--intf")
            .arg("dummy")
            .arg("--play-and-exit")
            .arg("--quiet");
        if !start_at.is_zero() {
            command.arg(format!("--start-time={:.3}", start_at.as_secs_f64()));
        }
        command.arg(path);
        return spawn_managed(command, "VLC", path);
    }
    if !start_at.is_zero() {
        return Err("シーク・一時停止後の音声再生には ffplay / mpv / VLC が必要です".to_owned());
    }
    #[cfg(target_os = "linux")]
    {
        if matches!(ext.as_str(), "mp1" | "mp2" | "mp3") {
            if let Some(mpg123) = find_program("mpg123") {
                let mut command = Command::new(mpg123);
                command.arg("-q").arg(path);
                return spawn_managed(command, "mpg123", path);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        match crate::fs::open_path(path) {
            Ok(()) => Ok(AudioStart::Detached {
                player: "既定のアプリ".to_owned(),
            }),
            Err(err) => Err(format!("{err}。{}", audio_missing_message(&ext))),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(audio_missing_message(&ext))
    }
}

/// Whether a managed backend can be paused and resumed from an offset. The
/// ffplay pipeline and openmpt123/mpv/VLC accept an explicit start position;
/// afplay, mpg123 and detached OS associations cannot.
pub fn audio_player_supports_pause(player: &str) -> bool {
    matches!(player, "ffplay" | "openmpt123" | "mpv" | "VLC")
}

/// Best-effort metadata read through FFprobe. Missing fields stay `None`, so
/// callers can fall back to the filename and an elapsed-only clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioMetadata {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub duration: Option<Duration>,
}

pub fn read_audio_metadata(path: &Path) -> Option<AudioMetadata> {
    let tracker = extension_lower(path).is_some_and(|ext| is_tracker_extension(&ext));
    let mut metadata = if tracker {
        read_openmpt_metadata(path)
    } else {
        None
    }
    .unwrap_or(AudioMetadata {
        title: None,
        artist: None,
        duration: None,
    });
    // OpenMPT is authoritative for tracker metadata (especially the title).
    // Only ask ffprobe for fields that openmpt123 could not provide.
    if metadata.title.is_none() || metadata.duration.is_none() {
        if let Some(probe) = read_ffprobe_metadata(path) {
            if metadata.title.is_none() {
                metadata.title = probe.title;
            }
            if metadata.artist.is_none() {
                metadata.artist = probe.artist;
            }
            if metadata.duration.is_none() {
                metadata.duration = probe.duration;
            }
        }
    }
    if let Some(raw) = read_id3v1_tags(path) {
        apply_id3v1_fallback(&mut metadata, raw);
    }
    discard_unusable(&mut metadata.title);
    discard_unusable(&mut metadata.artist);
    if metadata.title.is_none() && metadata.artist.is_none() && metadata.duration.is_none() {
        None
    } else {
        Some(metadata)
    }
}

fn read_ffprobe_metadata(path: &Path) -> Option<AudioMetadata> {
    let ffprobe = find_program("ffprobe")?;
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration:format_tags=title,artist:stream=duration:stream_tags=title,artist",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_audio_metadata(&text)
}

fn read_openmpt_metadata(path: &Path) -> Option<AudioMetadata> {
    let openmpt = find_program("openmpt123")?;
    read_openmpt_metadata_with(&openmpt, path)
}

fn read_openmpt_metadata_with(openmpt: &Path, path: &Path) -> Option<AudioMetadata> {
    let run = |arguments: &[&str]| -> Option<AudioMetadata> {
        let output = Command::new(openmpt)
            .args(arguments)
            .arg("--")
            .arg(path)
            .output()
            .ok()?;
        // Some wrappers/older builds print useful info even when returning a
        // non-zero status, so trust the parsed metadata rather than the code.
        parse_openmpt_output(&output.stdout, &output.stderr)
    };
    run(&[
        "--info",
        "--banner",
        "0",
        "--no-message",
        "--no-progress",
        "--no-meters",
    ])
    .or_else(|| {
        // Older openmpt123 versions can reject one of the suppression flags.
        // Plain --info still prints the metadata (banner lines are ignored).
        run(&["--info"])
    })
}

fn parse_openmpt_output(stdout: &[u8], stderr: &[u8]) -> Option<AudioMetadata> {
    let mut text = String::from_utf8_lossy(stdout).into_owned();
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(stderr));
    parse_openmpt_info(&text)
}

/// Remove ANSI/VT control sequences and carriage returns from captured CLI
/// output while keeping UTF-8 text intact.
fn strip_terminal_sequences(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b {
            index += 1;
            if index >= bytes.len() {
                break;
            }
            if bytes[index] == b'[' {
                // CSI: parameters/intermediates followed by a final byte.
                index += 1;
                while index < bytes.len() {
                    let byte = bytes[index];
                    index += 1;
                    if (0x40..=0x7e).contains(&byte) {
                        break;
                    }
                }
            } else if bytes[index] == b']' {
                // OSC: terminated by BEL or ST (ESC \).
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == 0x07 {
                        index += 1;
                        break;
                    }
                    if bytes[index] == 0x1b && index + 1 < bytes.len() && bytes[index + 1] == b'\\'
                    {
                        index += 2;
                        break;
                    }
                    index += 1;
                }
            } else {
                index += 1;
            }
        } else {
            if bytes[index] != b'\r' {
                output.push(bytes[index]);
            }
            index += 1;
        }
    }
    String::from_utf8(output).unwrap_or_else(|_| text.replace('\r', ""))
}

fn parse_openmpt_info(text: &str) -> Option<AudioMetadata> {
    let text = strip_terminal_sequences(text);
    let mut title = None;
    let mut artist = None;
    let mut duration = None;
    for line in text.lines() {
        let Some((label, value)) = line.split_once(':') else {
            continue;
        };
        let label = label.trim().trim_end_matches('.').trim();
        let value = value.trim();
        if label.eq_ignore_ascii_case("title") {
            if !value.is_empty() && !value.eq_ignore_ascii_case("untitled") {
                title = clean_metadata_text(value);
            }
        } else if label.eq_ignore_ascii_case("artist") {
            if !value.is_empty() {
                artist = clean_metadata_text(value);
            }
        } else if label.eq_ignore_ascii_case("duration") {
            duration = parse_openmpt_duration(value);
        }
    }
    if title.is_none() && artist.is_none() && duration.is_none() {
        None
    } else {
        Some(AudioMetadata {
            title,
            artist,
            duration,
        })
    }
}

fn parse_openmpt_duration(value: &str) -> Option<Duration> {
    let parts: Vec<&str> = value.trim().split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let seconds: f64 = parts.last()?.parse().ok()?;
    let minutes: f64 = parts[parts.len() - 2].parse().ok()?;
    let hours: f64 = if parts.len() == 3 {
        parts[0].parse().ok()?
    } else {
        0.0
    };
    let total = hours * 3600.0 + minutes * 60.0 + seconds;
    if !total.is_finite() || total <= 0.0 {
        None
    } else {
        Duration::try_from_secs_f64(total).ok()
    }
}

fn discard_unusable(slot: &mut Option<String>) {
    if slot
        .as_deref()
        .is_some_and(|text| text.contains('\u{FFFD}'))
    {
        *slot = None;
    }
}

fn apply_id3v1_fallback(metadata: &mut AudioMetadata, raw: AudioMetadata) {
    if metadata
        .title
        .as_deref()
        .is_none_or(|text| text.contains('\u{FFFD}'))
        && raw.title.is_some()
    {
        metadata.title = raw.title;
    }
    if metadata
        .artist
        .as_deref()
        .is_none_or(|text| text.contains('\u{FFFD}'))
        && raw.artist.is_some()
    {
        metadata.artist = raw.artist;
    }
}

fn read_id3v1_tags(path: &Path) -> Option<AudioMetadata> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len < 128 {
        return None;
    }
    file.seek(SeekFrom::End(-128)).ok()?;
    let mut tail = [0u8; 128];
    file.read_exact(&mut tail).ok()?;
    if &tail[..3] != b"TAG" {
        return None;
    }
    let title = decode_id3v1_field(&tail[3..33]);
    let artist = decode_id3v1_field(&tail[33..63]);
    if title.is_none() && artist.is_none() {
        return None;
    }
    Some(AudioMetadata {
        title,
        artist,
        duration: None,
    })
}

fn decode_id3v1_field(field: &[u8]) -> Option<String> {
    let mut end = field
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(field.len());
    while end > 0 && field[end - 1] == b' ' {
        end -= 1;
    }
    let field = &field[..end];
    if field.is_empty() {
        return None;
    }
    let utf8 = std::str::from_utf8(field).ok();
    if let Some(text) = utf8 {
        if text.chars().any(is_japanese_char) {
            return clean_metadata_text(text);
        }
    }
    let (sjis, _, had_errors) = SHIFT_JIS.decode(field);
    if !had_errors && sjis.chars().any(is_japanese_char) {
        return clean_metadata_text(&sjis);
    }
    if let Some(text) = utf8 {
        return clean_metadata_text(text);
    }
    let latin1: String = field.iter().map(|&byte| byte as char).collect();
    clean_metadata_text(&latin1)
}

fn is_japanese_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xFF66..=0xFF9F
    )
}

/// Legacy ID3 tags often contain Shift_JIS bytes in a Latin-1 frame. FFprobe
/// exposes those bytes as U+0080..U+00FF, which looks like mojibake in the UI.
/// Recover the original Japanese text when the byte string is unambiguous.
fn repair_misdecoded_japanese_text(value: &str) -> String {
    if !value.chars().all(|c| (c as u32) <= 0xFF) || !value.chars().any(|c| (c as u32) >= 0x80) {
        return value.to_owned();
    }
    let bytes: Vec<u8> = value.chars().map(|c| c as u8).collect();
    let has_c1 = value.chars().any(|c| (0x80..=0x9F).contains(&(c as u32)));

    if let Ok(decoded) = std::str::from_utf8(&bytes) {
        let jp_count = decoded.chars().filter(|c| is_japanese_char(*c)).count();
        if decoded != value && jp_count > 0 && (has_c1 || jp_count >= 2) {
            return decoded.to_owned();
        }
    }

    let (decoded, _, had_errors) = SHIFT_JIS.decode(&bytes);
    if !had_errors {
        let jp_count = decoded.chars().filter(|c| is_japanese_char(*c)).count();
        if decoded != value && jp_count > 0 && (has_c1 || jp_count >= 2) {
            return decoded.into_owned();
        }
    }
    value.to_owned()
}

fn clean_metadata_text(value: &str) -> Option<String> {
    let repaired = repair_misdecoded_japanese_text(value);
    let mut cleaned = String::new();
    let mut pending_ascii_space = false;
    for ch in repaired.chars() {
        if ch.is_ascii() && ch.is_whitespace() {
            if !cleaned.is_empty() {
                pending_ascii_space = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if pending_ascii_space {
            cleaned.push(' ');
            pending_ascii_space = false;
        }
        cleaned.push(ch);
    }
    if cleaned.is_empty() || cleaned.eq_ignore_ascii_case("N/A") {
        None
    } else {
        Some(cleaned.chars().take(200).collect())
    }
}

fn metadata_tag(tags: Option<&serde_json::Value>, key: &str) -> Option<String> {
    let object = tags?.as_object()?;
    for (tag, value) in object {
        if tag.eq_ignore_ascii_case(key) {
            if let Some(text) = value.as_str().and_then(clean_metadata_text) {
                return Some(text);
            }
        }
    }
    None
}

fn parse_duration_value(value: &serde_json::Value) -> Option<Duration> {
    let seconds = value
        .as_str()
        .and_then(|text| text.trim().parse::<f64>().ok())
        .or_else(|| value.as_f64())?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(seconds).ok()
}

fn parse_audio_metadata(json: &str) -> Option<AudioMetadata> {
    let root: serde_json::Value = serde_json::from_str(json).ok()?;
    let format = root.get("format");
    let format_tags = format.and_then(|format| format.get("tags"));
    let streams = root
        .get("streams")
        .and_then(|streams| streams.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let title = metadata_tag(format_tags, "title").or_else(|| {
        streams
            .iter()
            .find_map(|stream| metadata_tag(stream.get("tags"), "title"))
    });
    let artist = metadata_tag(format_tags, "artist").or_else(|| {
        streams
            .iter()
            .find_map(|stream| metadata_tag(stream.get("tags"), "artist"))
    });
    let duration = format
        .and_then(|format| format.get("duration"))
        .and_then(parse_duration_value)
        .or_else(|| {
            streams
                .iter()
                .find_map(|stream| stream.get("duration").and_then(parse_duration_value))
        });
    if title.is_none() && artist.is_none() && duration.is_none() {
        None
    } else {
        Some(AudioMetadata {
            title,
            artist,
            duration,
        })
    }
}

/// Wait for a managed player process. Returns `true` when playback was
/// cancelled by Spearmint.
pub fn wait_audio(mut child: Child, cancel: &AtomicBool) -> Result<bool, String> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(true);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(false);
                }
                return Err(format!(
                    "オーディオプレーヤーが異常終了しました（終了コード {}）",
                    status
                        .code()
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "不明".to_owned())
                ));
            }
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("オーディオプレーヤーを待機できません: {err}"));
            }
        }
    }
}

/// Human-readable list of detected audio backends for the plugin manager.
pub fn audio_backend_summary() -> String {
    let mut names: Vec<&str> = Vec::new();
    if find_program("ffplay").is_some() {
        names.push("ffplay");
    }
    if find_program("openmpt123").is_some() {
        names.push("openmpt123");
    }
    #[cfg(target_os = "macos")]
    if Path::new("/usr/bin/afplay").is_file() {
        names.push("afplay");
    }
    if find_program("mpv").is_some() {
        names.push("mpv");
    }
    if find_program("vlc").is_some() || find_program("cvlc").is_some() {
        names.push("VLC");
    }
    #[cfg(target_os = "linux")]
    if find_program("mpg123").is_some() {
        names.push("mpg123");
    }
    if names.is_empty() {
        #[cfg(target_os = "windows")]
        {
            return "OS の既定のアプリ".to_owned();
        }
        #[cfg(not(target_os = "windows"))]
        {
            return "見つかりません".to_owned();
        }
    }
    names.join(" / ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn test_dir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "spearmint-plugin-{name}-{}-{}",
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn plugin_manifests_load_and_extensions_match() {
        let dir = test_dir("load");
        fs::write(
            dir.join("10-second.json"),
            r#"{
              "id": "second",
              "name": "Second Plugin",
              "extensions": ["*.FOO", ".bar"],
              "command": ["my-tool", "{file}", "{name}", "{dir}", "{ext}"]
            }"#,
        )
        .unwrap();
        fs::write(
            dir.join("00-first.json"),
            r#"{"name":"First Plugin","extensions":["foo"],"command":["first"]}"#,
        )
        .unwrap();
        let store = PluginStore::load_from(Some(dir.clone()));
        assert!(store.errors.is_empty(), "{:?}", store.errors);
        let names: Vec<&str> = store
            .plugins
            .iter()
            .map(|plugin| plugin.name.as_str())
            .collect();
        assert_eq!(names, ["First Plugin", "Second Plugin", "オーディオ再生"]);
        assert!(store.plugins[0].id == "00-first");
        assert_eq!(
            store.find_for_path(Path::new("/tmp/a.foo")).unwrap().name,
            "First Plugin"
        );
        assert_eq!(
            store.find_for_path(Path::new("/tmp/a.BAR")).unwrap().name,
            "Second Plugin"
        );
        assert_eq!(
            store.find_for_path(Path::new("/tmp/a.WMA")).unwrap().id,
            "audio"
        );
        assert!(store.find_for_path(Path::new("/tmp/a.unknown")).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_plugin_manifests_are_reported_without_hiding_audio() {
        let dir = test_dir("errors");
        fs::write(dir.join("bad.json"), "{not json").unwrap();
        fs::write(
            dir.join("reserved.json"),
            r#"{"id":"audio","name":"Mine","extensions":["mp3"],"command":["x"]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("bad-ext.json"),
            r#"{"name":"Bad","extensions":["*.tar.gz"],"command":["x"]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("dupe-a.json"),
            r#"{"id":"same","name":"A","extensions":["a"],"command":["x"]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("dupe-b.json"),
            r#"{"id":"same","name":"B","extensions":["b"],"command":["x"]}"#,
        )
        .unwrap();
        let store = PluginStore::load_from(Some(dir.clone()));
        assert!(store.errors.len() >= 4, "{:?}", store.errors);
        // The first plugin using a duplicated id is valid; the later one is
        // reported and skipped. The built-in audio plugin is always present.
        assert_eq!(store.plugins.len(), 2);
        assert_eq!(store.plugins[0].id, "same");
        assert_eq!(store.plugins[1].id, "audio");
        assert!(store.find_for_path(Path::new("x.wma")).is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn placeholder_expansion_does_not_recurse_into_the_path() {
        let target = env::temp_dir().join("%n name.test");
        assert_eq!(
            expand_placeholders("{file}|{name}|{dir}|{ext}|{unknown}", &target),
            format!(
                "{}|{}|{}|test|{{unknown}}",
                target.to_string_lossy(),
                "%n name.test",
                target.parent().unwrap().to_string_lossy()
            )
        );
    }

    #[test]
    fn id3v1_shift_jis_tags_are_read_from_raw_bytes() {
        let path = env::temp_dir().join(format!("spearmint-id3v1-{}.mp3", std::process::id()));
        let mut tail = vec![b' '; 128];
        tail[..3].copy_from_slice(b"TAG");
        let (title, _, _) = SHIFT_JIS.encode("野生の風");
        let (artist, _, _) = SHIFT_JIS.encode("今井　美樹");
        tail[3..3 + title.len()].copy_from_slice(&title);
        tail[33..33 + artist.len()].copy_from_slice(&artist);
        fs::write(&path, &tail).unwrap();
        let metadata = read_id3v1_tags(&path).expect("ID3v1 tags");
        assert_eq!(metadata.title.as_deref(), Some("野生の風"));
        assert_eq!(metadata.artist.as_deref(), Some("今井　美樹"));
        assert_eq!(metadata.duration, None);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn id3v1_fallback_replaces_lossy_ffprobe_tags() {
        let mut metadata = AudioMetadata {
            title: Some("\u{FFFD}҂\u{FFFD}".to_owned()),
            artist: Some("\u{FFFD}\u{FFFD}\u{FFFD}".to_owned()),
            duration: Some(Duration::from_secs(265)),
        };
        let raw = AudioMetadata {
            title: Some("待つわ".to_owned()),
            artist: Some("あみん".to_owned()),
            duration: None,
        };
        apply_id3v1_fallback(&mut metadata, raw);
        assert_eq!(metadata.title.as_deref(), Some("待つわ"));
        assert_eq!(metadata.artist.as_deref(), Some("あみん"));
        assert_eq!(metadata.duration, Some(Duration::from_secs(265)));

        let mut valid = AudioMetadata {
            title: Some("Original".to_owned()),
            artist: None,
            duration: None,
        };
        apply_id3v1_fallback(
            &mut valid,
            AudioMetadata {
                title: Some("Stale ID3v1".to_owned()),
                artist: Some("ID3v1 Artist".to_owned()),
                duration: None,
            },
        );
        assert_eq!(valid.title.as_deref(), Some("Original"));
        assert_eq!(valid.artist.as_deref(), Some("ID3v1 Artist"));
    }

    #[test]
    fn audio_metadata_parses_tags_artists_and_duration() {
        let json = r#"{
            "streams": [{"duration": "4.5", "tags": {"artist": "Stream Artist"}}],
            "format": {
                "duration": "125.5",
                "tags": {"TITLE": "  Song\nName ", "artist": "Artist"}
            }
        }"#;
        let metadata = parse_audio_metadata(json).expect("metadata");
        assert_eq!(metadata.title.as_deref(), Some("Song Name"));
        assert_eq!(metadata.artist.as_deref(), Some("Artist"));
        assert_eq!(metadata.duration, Some(Duration::from_secs_f64(125.5)));

        let stream_only = r#"{
            "streams": [{"duration": "4.5", "tags": {"title": "T", "artist": "A"}}]
        }"#;
        let metadata = parse_audio_metadata(stream_only).expect("metadata");
        assert_eq!(metadata.title.as_deref(), Some("T"));
        assert_eq!(metadata.artist.as_deref(), Some("A"));
        assert_eq!(metadata.duration, Some(Duration::from_secs_f64(4.5)));

        assert!(parse_audio_metadata("not json").is_none());
        assert!(parse_audio_metadata(r#"{"format": {}}"#).is_none());
    }

    #[test]
    fn openmpt_info_parses_tracker_metadata() {
        let info = "Title......: My Module\nArtist.....: Module Artist\nDuration...: 03:45.123\n";
        let metadata = parse_openmpt_info(info).expect("OpenMPT info");
        assert_eq!(metadata.title.as_deref(), Some("My Module"));
        assert_eq!(metadata.artist.as_deref(), Some("Module Artist"));
        assert_eq!(metadata.duration, Some(Duration::from_secs_f64(225.123)));

        let long = parse_openmpt_info("Duration...: 1:02:03.500\n").expect("duration");
        assert_eq!(long.title, None);
        assert_eq!(long.duration, Some(Duration::from_secs_f64(3723.5)));

        assert!(parse_openmpt_info("Title......: untitled\nDuration...: 00:00.000\n").is_none());
    }

    #[test]
    fn openmpt_info_parses_ansi_combined_streams_and_colons_in_title() {
        let stdout = b"\x1b[32mTitle......\x1b[0m: Cafe: Remix\r\n";
        let stderr = b"\x1b[1mArtist.....:\x1b[0m Module Artist\nDuration...: 1:02:03.500\n";
        let metadata = parse_openmpt_output(stdout, stderr).expect("combined OpenMPT info");
        assert_eq!(metadata.title.as_deref(), Some("Cafe: Remix"));
        assert_eq!(metadata.artist.as_deref(), Some("Module Artist"));
        assert_eq!(metadata.duration, Some(Duration::from_secs_f64(3723.5)));
        assert_eq!(
            strip_terminal_sequences("a\x1b]0;window title\x07b\r\n"),
            "ab\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn openmpt_info_retries_without_unsupported_suppression_flags() {
        use std::os::unix::fs::PermissionsExt;

        let dir = test_dir("openmpt-retry");
        let script = dir.join("openmpt123");
        fs::write(
            &script,
            "#!/bin/sh\n\
             case \" $* \" in *\" --no-meters \"*) exit 2;; esac\n\
             printf 'Title......: Retry Title\\nDuration...: 00:01.500\\n'\n\
             printf 'Artist.....: Retry Artist\\n' >&2\n\
             exit 3\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        let metadata = read_openmpt_metadata_with(&script, Path::new("song.mod"))
            .expect("fallback OpenMPT invocation");
        assert_eq!(metadata.title.as_deref(), Some("Retry Title"));
        assert_eq!(metadata.artist.as_deref(), Some("Retry Artist"));
        assert_eq!(metadata.duration, Some(Duration::from_millis(1500)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_shift_jis_metadata_is_repaired() {
        let (sjis, _, _) = SHIFT_JIS.encode("日本語の曲名");
        let mojibake: String = sjis.iter().map(|byte| *byte as char).collect();
        assert_eq!(
            clean_metadata_text(&mojibake).as_deref(),
            Some("日本語の曲名")
        );

        let utf8_mojibake: String = "日本語の曲名"
            .as_bytes()
            .iter()
            .map(|byte| *byte as char)
            .collect();
        assert_eq!(
            clean_metadata_text(&utf8_mojibake).as_deref(),
            Some("日本語の曲名")
        );
        assert_eq!(
            clean_metadata_text("日本語の曲名").as_deref(),
            Some("日本語の曲名")
        );
        assert_eq!(
            clean_metadata_text("今井　美樹").as_deref(),
            Some("今井　美樹")
        );
    }

    #[test]
    fn audio_fade_filter_uses_300ms_at_track_edges() {
        assert_eq!(
            audio_fade_filter(Some(Duration::from_secs(10)), true, true).as_deref(),
            Some("afade=t=in:st=0:d=0.300,afade=t=out:st=9.700:d=0.300")
        );
        assert_eq!(
            audio_fade_filter(Some(Duration::from_secs(10)), false, true).as_deref(),
            Some("afade=t=out:st=9.700:d=0.300")
        );
        assert_eq!(
            audio_fade_filter(Some(Duration::from_secs(10)), true, false).as_deref(),
            Some("afade=t=in:st=0:d=0.300")
        );
        assert_eq!(
            audio_fade_filter(None, true, false).as_deref(),
            Some("afade=t=in:st=0:d=0.300")
        );
        assert_eq!(audio_fade_filter(None, false, true), None);
        assert_eq!(
            audio_fade_filter(Some(Duration::from_millis(200)), true, true).as_deref(),
            Some("afade=t=in:st=0:d=0.200,afade=t=out:st=0.000:d=0.200")
        );
    }

    #[test]
    fn pause_support_matches_backends_that_can_restart_at_an_offset() {
        for player in ["ffplay", "openmpt123", "mpv", "VLC"] {
            assert!(audio_player_supports_pause(player), "{player}");
        }
        for player in ["afplay", "mpg123", "既定のアプリ"] {
            assert!(!audio_player_supports_pause(player), "{player}");
        }
    }

    #[test]
    fn quit_fade_is_100ms_and_ramps_samples_to_silence() {
        assert_eq!(audio_quit_fade_samples(), 9_600);
        let mut buffer: Vec<u8> = [1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let mut applied = 0;
        let written = apply_stream_fade(&mut buffer, 4, &mut applied);
        assert_eq!(applied, 4);
        assert_eq!(written, 16);
        let values: Vec<f32> = buffer
            .as_chunks::<4>()
            .0
            .iter()
            .map(|sample| f32::from_le_bytes(*sample))
            .collect();
        assert_eq!(values, [0.75, 1.0, 0.75, 0.0, 5.0, 6.0]);
    }

    #[test]
    fn builtin_audio_plugin_covers_mp3_and_wma() {
        let store = PluginStore::load_from(None);
        assert_eq!(store.plugins.len(), 1);
        let audio = &store.plugins[0];
        assert!(audio.builtin);
        assert!(audio.extensions.contains(&"mp3".to_owned()));
        assert!(audio.extensions.contains(&"wma".to_owned()));
        assert!(audio.extensions.contains(&"mod".to_owned()));
        assert!(audio.extensions.contains(&"s3m".to_owned()));
        assert!(audio.extensions.contains(&"xm".to_owned()));
        assert!(audio.extensions.contains(&"it".to_owned()));
        assert!(audio.extensions.contains(&"dsf".to_owned()));
        assert!(audio.extensions.contains(&"dff".to_owned()));
        assert!(store.find_for_path(Path::new("song.it")).is_some());
        assert!(store.find_for_path(Path::new("SONG.IT")).is_some());
    }
}
