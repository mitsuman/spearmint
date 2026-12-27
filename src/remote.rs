//! SSH / SCP remote browsing integrated into a normal filer pane.
//!
//! Remote locations are encoded into `PathBuf` values in the same way archive
//! virtual folders are. OpenSSH itself handles authentication and host-key
//! policy: Spearmint only runs `ssh` / `scp` with `BatchMode=yes`, so it never
//! stores or prompts for passwords. Keys, ssh-agent and `~/.ssh/config` are
//! used exactly as they are configured for the user's OpenSSH client.

use crate::fs::{
    self, Entry, EntryKind, Listing, TransferOutcome, TransferPhase, TransferProgress,
    TransferSummary,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const REMOTE_PREFIX: &str = "spearmint-remote://";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLocation {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    /// `.` means the login home directory. Paths returned by `list_dir` are
    /// canonical absolute remote paths; earlier paths may be home-relative.
    pub path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
}

impl Direction {
    fn label(self) -> &'static str {
        match self {
            Direction::Upload => "アップロード",
            Direction::Download => "ダウンロード",
        }
    }
}

fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && !user.starts_with('-')
        && !user
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '@' | ':' | '/' | '\\'))
}

fn valid_host(host: &str) -> bool {
    if host.is_empty()
        || host.starts_with('-')
        || host
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '@' | '/' | '\\'))
    {
        return false;
    }
    if host.contains(':') {
        // Bare IPv6 literals are accepted in URI form; scp brackets them.
        host.chars()
            .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.' | '%'))
    } else {
        true
    }
}

fn parse_route(
    authority: &str,
    allow_port: bool,
) -> Result<(Option<String>, String, Option<u16>), String> {
    let (user, host_port) = match authority.rsplit_once('@') {
        Some((user, host)) => {
            if !valid_user(user) {
                return Err("SSH ユーザー名が正しくありません".to_owned());
            }
            (Some(user.to_owned()), host)
        }
        None => (None, authority),
    };
    if host_port.is_empty() {
        return Err("接続先ホストを入力してください".to_owned());
    }
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return Err("IPv6 アドレスの ] がありません".to_owned());
        };
        let host = &rest[..end];
        let tail = &rest[end + 1..];
        let port = if tail.is_empty() {
            None
        } else if let Some(value) = tail.strip_prefix(':') {
            if !allow_port {
                return Err(
                    "この形式ではポートを指定できません。ssh://host:port/path を使ってください"
                        .to_owned(),
                );
            }
            Some(parse_port(value)?)
        } else {
            return Err("ホスト名の後に余分な文字があります".to_owned());
        };
        (host, port)
    } else if let Some((host, port_text)) = host_port.rsplit_once(':') {
        if !allow_port {
            return Err("ホスト名に : は使用できません".to_owned());
        }
        if port_text.is_empty() || !port_text.bytes().all(|b| b.is_ascii_digit()) {
            return Err("ポート番号は 1〜65535 の数字で入力してください".to_owned());
        }
        (host, Some(parse_port(port_text)?))
    } else {
        (host_port, None)
    };
    if !valid_host(host) {
        return Err("接続先ホスト名が正しくありません".to_owned());
    }
    Ok((user, host.to_owned(), port))
}

fn parse_port(value: &str) -> Result<u16, String> {
    value
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| "ポート番号は 1〜65535 の数字で入力してください".to_owned())
}

fn is_hex(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

fn percent_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() || !is_hex(bytes[index + 1]) || !is_hex(bytes[index + 2]) {
                return Err("URL の % エスケープが正しくありません".to_owned());
            }
            let high = (bytes[index + 1] as char).to_digit(16).unwrap_or(0) as u8;
            let low = (bytes[index + 2] as char).to_digit(16).unwrap_or(0) as u8;
            output.push(high * 16 + low);
            index += 3;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(output).map_err(|_| "URL のパスが UTF-8 ではありません".to_owned())
}

fn normalize_remote_path(path: &str) -> Result<String, String> {
    if path.contains('\0') {
        return Err("リモートパスに NUL は使用できません".to_owned());
    }
    let mut path = if path.is_empty() { "." } else { path };
    if path == "~" {
        path = ".";
    } else if let Some(rest) = path.strip_prefix("~/") {
        path = if rest.is_empty() { "." } else { rest };
    } else if let Some(rest) = path.strip_prefix("./") {
        path = if rest.is_empty() { "." } else { rest };
    }
    if path == "-" {
        return Err("リモートパスに - だけは指定できません".to_owned());
    }
    if path.starts_with('/') && path.len() > 1 {
        while path.len() > 1 && path.ends_with('/') {
            path = &path[..path.len() - 1];
        }
    }
    Ok(path.to_owned())
}

/// Accepts `user@host:/path`, `user@host:path`, `user@host`, and
/// `ssh://[user@]host[:port]/path` (also `scp://`).
pub fn parse_target(input: &str) -> Result<RemoteLocation, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("接続先を入力してください（例: user@host:/path）".to_owned());
    }
    if input.chars().any(|c| c == '\0' || c == '\r' || c == '\n') {
        return Err("接続先に改行や NUL は使用できません".to_owned());
    }
    if input.starts_with('/') || input.starts_with('.') || input.starts_with('~') {
        return Err("SSH / SCP の接続先を入力してください（例: user@host:/path）".to_owned());
    }

    if let Some(rest) = input
        .strip_prefix("ssh://")
        .or_else(|| input.strip_prefix("scp://"))
    {
        let (authority, raw_path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        let (user, host, port) = parse_route(authority, true)?;
        let path = if raw_path.is_empty() {
            ".".to_owned()
        } else {
            if raw_path.contains('?') || raw_path.contains('#') {
                return Err(
                    "ssh:// のパスに ? や # は使用できません（%3F / %23 と入力）".to_owned(),
                );
            }
            let decoded = percent_decode(raw_path)?;
            if !decoded.starts_with('/') {
                return Err("ssh:// のパスは / から始まります".to_owned());
            }
            normalize_remote_path(&decoded)?
        };
        return Ok(RemoteLocation {
            user,
            host,
            port,
            path,
        });
    }

    // SCP-style `[user@]host:path`. A colon inside a bracketed IPv6 literal is
    // part of the host, not the separator.
    let mut bracket = false;
    let mut split = None;
    for (index, ch) in input.char_indices() {
        match ch {
            '[' => bracket = true,
            ']' => bracket = false,
            ':' if !bracket => {
                split = Some(index);
                break;
            }
            _ => {}
        }
    }
    let (authority, path) = match split {
        Some(index) => (&input[..index], &input[index + 1..]),
        None => (input, ""),
    };
    let (user, host, port) = parse_route(authority, false)?;
    let path = normalize_remote_path(path)?;
    Ok(RemoteLocation {
        user,
        host,
        port,
        path,
    })
}

fn encode_location(location: &RemoteLocation) -> PathBuf {
    let json = serde_json::to_vec(location).unwrap_or_else(|_| b"{}".to_vec());
    PathBuf::from(format!("{REMOTE_PREFIX}{}", URL_SAFE_NO_PAD.encode(json)))
}

/// Encode a parsed target as the virtual location stored in a pane.
pub fn encode(location: &RemoteLocation) -> PathBuf {
    encode_location(location)
}

pub fn decode(path: &Path) -> Option<RemoteLocation> {
    let text = path.to_str()?;
    let encoded = text.strip_prefix(REMOTE_PREFIX)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let location: RemoteLocation = serde_json::from_slice(&bytes).ok()?;
    if !valid_host(&location.host)
        || location.user.as_deref().is_some_and(|u| !valid_user(u))
        || location.port == Some(0)
        || location.path.contains('\0')
        || location.path.is_empty()
    {
        return None;
    }
    Some(location)
}

pub fn is_remote(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|text| text.starts_with(REMOTE_PREFIX))
}

/// Parent remote directory of a canonical absolute remote path. Remote paths
/// are wrapped in an encoded virtual URI, so `Path::parent` cannot be used.
pub fn parent(path: &Path) -> Option<PathBuf> {
    let mut location = decode(path)?;
    location.path = absolute_parent(&location.path)?;
    Some(encode_location(&location))
}

fn bracketed_host(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

impl RemoteLocation {
    fn destination(&self) -> String {
        let host = bracketed_host(&self.host);
        match &self.user {
            Some(user) => format!("{user}@{host}"),
            None => host,
        }
    }

    fn display_path(path: &str) -> String {
        if path == "." {
            "~".to_owned()
        } else if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("~/{path}")
        }
    }

    pub fn display(&self) -> String {
        let path = Self::display_path(&self.path);
        match self.port {
            Some(port) if path.starts_with('/') => {
                format!("ssh://{}:{port}{path}", self.destination())
            }
            Some(port) => format!("ssh://{}:{port}/{path}", self.destination()),
            None => format!("{}:{path}", self.destination()),
        }
    }

    fn scp_remote(&self) -> String {
        format!("{}:{}", self.destination(), self.path)
    }

    fn remote_command(&self, args: &[&str]) -> String {
        let mut command = String::from("sh -s --");
        for arg in args {
            command.push(' ');
            command.push_str(&shell_quote(arg));
        }
        command
    }

    fn ssh_command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .arg("-T")
            .args(["-o", "BatchMode=yes"])
            .args(["-o", "ConnectTimeout=10"]);
        if let Some(port) = self.port {
            command.arg("-p").arg(port.to_string());
        }
        if let Some(user) = &self.user {
            command.arg("-l").arg(user);
        }
        command.arg("--").arg(&self.host);
        command
    }

    fn scp_command(&self, program: &Path, recursive: bool) -> Command {
        let mut command = Command::new(program);
        command
            .arg("-q")
            // Preserve timestamps and, for directories, recurse. `-r` is
            // harmless for files.
            .arg("-p");
        if recursive {
            command.arg("-r");
        }
        command
            .args(["-o", "BatchMode=yes"])
            .args(["-o", "ConnectTimeout=10"]);
        if let Some(port) = self.port {
            command.arg("-P").arg(port.to_string());
        }
        command
    }
}

fn shell_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub fn display_location(path: &Path) -> Option<String> {
    decode(path).map(|location| location.display())
}

pub fn location_name(path: &Path) -> Option<String> {
    let location = decode(path)?;
    Some(match location.path.rsplit('/').next() {
        Some(name) if !name.is_empty() && name != "." => name.to_owned(),
        _ => location.host,
    })
}

/// Return the final component of a decoded remote path. This is also used to
/// validate names before joining them to a local download directory.
pub fn remote_file_name(path: &Path) -> Option<String> {
    let location = decode(path)?;
    if location.path == "." || location.path.ends_with('/') {
        return None;
    }
    location
        .path
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// A local destination name must be a single normal component on every
/// platform. A remote POSIX name containing `\` or `/` is never accepted as a
/// local filename, avoiding traversal when downloading to Windows.
pub fn download_file_name(path: &Path) -> Result<String, String> {
    let name =
        remote_file_name(path).ok_or_else(|| "リモートの項目名を取得できません".to_owned())?;
    if name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(format!("ダウンロードできない名前です: {name}"));
    }
    Ok(name)
}

fn ssh_target(location: &RemoteLocation, program: &Path, argument_tail: &[&str]) -> Command {
    let mut command = location.ssh_command(program);
    command.arg(location.remote_command(argument_tail));
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn stderr_summary(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr).trim().to_owned()
}

fn connection_error(location: &RemoteLocation, output: &std::process::Output) -> String {
    let stderr = stderr_summary(&output.stderr);
    if output.status.code() == Some(255) || stderr.contains("Permission denied") {
        format!(
            "SSH 接続に失敗しました（{}）。鍵・ssh-agent・~/.ssh/config と known_hosts を確認してください。{}",
            location.destination(),
            if stderr.is_empty() {
                String::new()
            } else {
                format!(" {stderr}")
            }
        )
    } else {
        format!(
            "SSH 接続に失敗しました（終了コード {}）",
            output.status.code().unwrap_or(-1)
        )
    }
}

fn run_ssh_script_with(
    location: &RemoteLocation,
    program: &Path,
    script: &str,
    args: &[&str],
) -> Result<std::process::Output, String> {
    let mut command = ssh_target(location, program, args);
    let mut child = command
        .spawn()
        .map_err(|err| format!("ssh を起動できません。OpenSSH クライアントが必要です: {err}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(write_err) = stdin.write_all(script.as_bytes()) {
            drop(stdin);
            let output = child
                .wait_with_output()
                .map_err(|err| format!("SSH の実行に失敗しました: {err}"))?;
            if !output.status.success() {
                return Err(connection_error(location, &output));
            }
            return Err(format!("SSH にコマンドを送れません: {write_err}"));
        }
    }
    child
        .wait_with_output()
        .map_err(|err| format!("SSH の実行に失敗しました: {err}"))
}

fn run_remote_script(
    location: &RemoteLocation,
    script: &str,
    args: &[&str],
) -> Result<std::process::Output, String> {
    run_ssh_script_with(location, Path::new("ssh"), script, args)
}

const LIST_SCRIPT: &str = r#"CDPATH= cd -P -- "$1" 2>/dev/null || exit 1
printf 'S\000%s\000' "$PWD"
find . ! -name . -prune -exec sh -c '
for p do
  n=${p#./}
  if [ -L "$p" ]; then
    if [ -d "$p" ]; then k=lD; else k=l; fi
  elif [ -d "$p" ]; then k=d
  elif [ -f "$p" ]; then k=f
  else k=o
  fi
  case "$k" in
    d|lD) sz= ;;
    *) sz=$(stat -c %s "$p" 2>/dev/null || stat -f %z "$p" 2>/dev/null || printf 0) ;;
  esac
  mt=$(stat -c %Y "$p" 2>/dev/null || stat -f %m "$p" 2>/dev/null || printf 0)
  printf "%s\000%s\000%s\000%s\000" "$k" "$n" "$sz" "$mt"
done
' sh {} +
"#;

fn decode_time(seconds: &str) -> Option<SystemTime> {
    let value: u64 = seconds.trim().parse().ok()?;
    Some(UNIX_EPOCH + Duration::from_secs(value))
}

fn absolute_parent(path: &str) -> Option<String> {
    if !path.starts_with('/') || path == "/" {
        return None;
    }
    let trimmed = path.trim_end_matches('/');
    Some(match trimmed.rfind('/') {
        Some(0) => "/".to_owned(),
        Some(index) => trimmed[..index].to_owned(),
        None => "/".to_owned(),
    })
}

fn path_child(location: &RemoteLocation, name: &str) -> RemoteLocation {
    let mut child = location.clone();
    child.path = if location.path == "/" {
        format!("/{name}")
    } else if location.path.ends_with('/') {
        format!("{}{name}", location.path)
    } else {
        format!("{}/{name}", location.path)
    };
    child
}

fn parse_listing(output: &[u8], requested: &RemoteLocation) -> Result<Listing, String> {
    let mut fields = output.split(|byte| *byte == 0);
    let header = fields.next().unwrap_or_default();
    if header != b"S" {
        return Err(format!(
            "一覧の応答を解釈できません: {}",
            requested.display()
        ));
    }
    let raw_pwd = fields.next().unwrap_or_default();
    let pwd = String::from_utf8(raw_pwd.to_vec())
        .map_err(|_| "リモートのフォルダ名が UTF-8 ではありません".to_owned())?;
    if !pwd.starts_with('/') {
        return Err("リモートのカレントフォルダを特定できません".to_owned());
    }
    let mut current = requested.clone();
    current.path = pwd;
    let mut entries = Vec::new();
    while let Some(kind) = fields.next() {
        if kind.is_empty() {
            break;
        }
        // A record has four NUL-terminated fields. The first was consumed
        // above, then name, size, and mtime follow.
        let name = fields
            .next()
            .ok_or_else(|| "一覧のファイル名が欠落しています".to_owned())?;
        let size = fields
            .next()
            .ok_or_else(|| "一覧のサイズが欠落しています".to_owned())?;
        let modified = fields
            .next()
            .ok_or_else(|| "一覧の更新時刻が欠落しています".to_owned())?;
        let name = String::from_utf8(name.to_vec())
            .map_err(|_| "リモートのファイル名が UTF-8 ではありません".to_owned())?;
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\0')
        {
            return Err(format!("リモートの項目名が正しくありません: {name:?}"));
        }
        let size = String::from_utf8_lossy(size);
        let modified = String::from_utf8_lossy(modified);
        let (kind, link_is_dir, size) = match kind {
            b"d" => (EntryKind::Directory, false, None),
            b"lD" => (EntryKind::Symlink, true, None),
            b"l" => (
                EntryKind::Symlink,
                false,
                Some(size.trim().parse::<u64>().unwrap_or(0)),
            ),
            b"f" => (
                EntryKind::File,
                false,
                Some(size.trim().parse::<u64>().unwrap_or(0)),
            ),
            b"o" => (
                EntryKind::Other,
                false,
                Some(size.trim().parse::<u64>().unwrap_or(0)),
            ),
            _ => return Err("一覧の項目種別が不正です".to_owned()),
        };
        let hidden = name.starts_with('.');
        let path = encode_location(&path_child(&current, &name));
        entries.push(Entry {
            sort_key: fs::natural_sort_key(&name),
            name,
            path,
            kind,
            link_is_dir,
            size,
            modified: decode_time(&modified),
            hidden,
            parent_link: false,
        });
    }
    let parent = absolute_parent(&current.path).map(|parent| {
        let mut location = current.clone();
        location.path = parent;
        encode_location(&location)
    });
    Ok(Listing {
        path: encode_location(&current),
        parent,
        entries,
        disk: None,
    })
}

/// List one remote folder over the SSH connection using a POSIX shell script.
/// Records are NUL-delimited, so spaces, quotes and newlines in names survive.
pub fn list_dir(path: &Path) -> Result<Listing, String> {
    let location =
        decode(path).ok_or_else(|| "SSH / SCP のリモートパスではありません".to_owned())?;
    let output = run_remote_script(&location, LIST_SCRIPT, &[&location.path])?;
    if !output.status.success() {
        if output.status.code() == Some(1) {
            let stderr = stderr_summary(&output.stderr);
            return Err(format!(
                "リモートのフォルダを開けません: {}{}",
                location.display(),
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(" ({stderr})")
                }
            ));
        }
        return Err(connection_error(&location, &output));
    }
    parse_listing(&output.stdout, &location)
}

const EXISTS_SCRIPT: &str = r#"if [ -e "$1" ] || [ -L "$1" ]; then printf '1\n'; else printf '0\n'; fi
"#;

/// Ask the SSH server whether a remote path exists. Only used for top-level
/// transfer targets whose name was validated by the caller.
pub fn path_exists(path: &Path) -> Result<bool, String> {
    let location =
        decode(path).ok_or_else(|| "SSH / SCP のリモートパスではありません".to_owned())?;
    let output = run_remote_script(&location, EXISTS_SCRIPT, &[&location.path])?;
    if !output.status.success() {
        return Err(connection_error(&location, &output));
    }
    match output.stdout {
        bytes if bytes.starts_with(b"1") => Ok(true),
        bytes if bytes.starts_with(b"0") => Ok(false),
        _ => Err("リモートの存在確認に失敗しました".to_owned()),
    }
}

const REMOVE_SCRIPT: &str = r#"rm -rf -- "$1"
"#;

fn remove_remote_path(path: &Path) -> Result<(), String> {
    let location =
        decode(path).ok_or_else(|| "SSH / SCP のリモートパスではありません".to_owned())?;
    if !location.path.starts_with('/') || location.path == "/" {
        return Err("リモートの削除対象が正しくありません".to_owned());
    }
    let output = run_remote_script(&location, REMOVE_SCRIPT, &[&location.path])?;
    if !output.status.success() {
        let stderr = stderr_summary(&output.stderr);
        return Err(format!(
            "リモートの既存項目を削除できません: {} ({stderr})",
            location.display()
        ));
    }
    Ok(())
}

fn fs_error(path: &Path, err: &std::io::Error) -> String {
    format!("{}: {err}", path.display())
}

enum ScpOutcome {
    Finished(ExitStatus, String),
    Cancelled,
}

fn wait_scp(
    mut child: std::process::Child,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<ScpOutcome, String> {
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(ScpOutcome::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                return Ok(ScpOutcome::Finished(status, stderr.trim().to_owned()));
            }
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(err) => return Err(format!("scp の完了待ちに失敗しました: {err}")),
        }
    }
}

fn spawn_scp(
    location: &RemoteLocation,
    program: &Path,
    recursive: bool,
    source: OsString,
    destination: OsString,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<ScpOutcome, String> {
    let mut command = location.scp_command(program, recursive);
    command
        .arg("--")
        .arg(source)
        .arg(destination)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let child = command
        .spawn()
        .map_err(|err| format!("scp を起動できません。OpenSSH クライアントが必要です: {err}"))?;
    wait_scp(child, cancel)
}

fn scp_failure(
    location: &RemoteLocation,
    direction: Direction,
    name: &str,
    status: ExitStatus,
    stderr: &str,
) -> String {
    if status.code() == Some(255) || stderr.contains("Permission denied") {
        format!(
            "{}に失敗しました（{name}）: {}",
            direction.label(),
            connection_error(
                location,
                &std::process::Output {
                    status,
                    stdout: Vec::new(),
                    stderr: stderr.as_bytes().to_vec(),
                }
            )
        )
    } else {
        format!(
            "{}に失敗しました（{name}、終了コード {}）{}",
            direction.label(),
            status.code().unwrap_or(-1),
            if stderr.is_empty() {
                String::new()
            } else {
                format!(": {stderr}")
            }
        )
    }
}

fn local_target_name(path: &Path) -> Result<String, String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
        .map(str::to_owned)
        .ok_or_else(|| format!("このローカル項目名は転送できません: {}", path.display()))
}

/// Upload local files/directories to a remote folder, or download remote
/// files/directories to a local folder. Only copy is supported. Overwriting
/// removes the existing top-level target before invoking scp, so replacing a
/// directory is a replacement rather than a merge.
pub fn transfer<F>(
    direction: Direction,
    sources: &[PathBuf],
    destination: &Path,
    skip_conflicts: bool,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<TransferOutcome, String>
where
    F: FnMut(TransferProgress),
{
    if sources.is_empty() {
        return Err("対象の項目がありません".to_owned());
    }
    let total = sources.len();
    let mut summary = TransferSummary::default();
    let emit = |on_progress: &mut F, phase: TransferPhase, current: String, done: usize| {
        on_progress(TransferProgress {
            phase,
            current,
            items_done: done,
            items_total: total,
            bytes_done: 0,
            bytes_total: 0,
        });
    };
    emit(
        &mut on_progress,
        TransferPhase::Scanning,
        "SSH 接続を準備しています".to_owned(),
        0,
    );

    match direction {
        Direction::Upload => {
            let dest_location = decode(destination)
                .ok_or_else(|| "アップロード先が SSH / SCP のリモートではありません".to_owned())?;
            if !dest_location.path.starts_with('/') {
                return Err("アップロード先のリモートパスを特定できません".to_owned());
            }
            for source in sources {
                if remote_is_virtual_or_remote(source) {
                    return Err(format!(
                        "ローカルの項目だけアップロードできます: {}",
                        source.display()
                    ));
                }
                std::fs::symlink_metadata(source).map_err(|err| fs_error(source, &err))?;
            }
            for (index, source) in sources.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(TransferOutcome::Cancelled(summary));
                }
                let name = local_target_name(source)?;
                let target_location = path_child(&dest_location, &name);
                let target_path = encode_location(&target_location);
                emit(
                    &mut on_progress,
                    TransferPhase::Working,
                    format!("アップロード: {name}"),
                    index,
                );
                let exists = match path_exists(&target_path) {
                    Ok(exists) => exists,
                    Err(_) if cancel.load(Ordering::Relaxed) => {
                        return Ok(TransferOutcome::Cancelled(summary));
                    }
                    Err(err) => return Err(err),
                };
                if cancel.load(Ordering::Relaxed) {
                    return Ok(TransferOutcome::Cancelled(summary));
                }
                if exists {
                    if skip_conflicts {
                        summary.skipped.push(name);
                        emit(
                            &mut on_progress,
                            TransferPhase::Working,
                            String::new(),
                            index + 1,
                        );
                        continue;
                    }
                    remove_remote_path(&target_path)?;
                }
                let source_os: OsString = source.as_os_str().to_os_string();
                let destination_os: OsString = target_location.scp_remote().into();
                match spawn_scp(
                    &dest_location,
                    Path::new("scp"),
                    true,
                    source_os,
                    destination_os,
                    Some(&cancel),
                )? {
                    ScpOutcome::Cancelled => return Ok(TransferOutcome::Cancelled(summary)),
                    ScpOutcome::Finished(status, stderr) => {
                        if !status.success() {
                            return Err(scp_failure(
                                &dest_location,
                                Direction::Upload,
                                &name,
                                status,
                                &stderr,
                            ));
                        }
                    }
                }
                summary.completed += 1;
                emit(
                    &mut on_progress,
                    TransferPhase::Working,
                    format!("アップロード: {name}"),
                    index + 1,
                );
            }
        }
        Direction::Download => {
            let dest_metadata =
                std::fs::metadata(destination).map_err(|err| fs_error(destination, &err))?;
            if !dest_metadata.is_dir() {
                return Err(format!(
                    "ダウンロード先がフォルダではありません: {}",
                    destination.display()
                ));
            }
            if crate::archive::is_virtual(destination) {
                return Err("書庫内へはダウンロードできません".to_owned());
            }
            let mut source_names = Vec::with_capacity(sources.len());
            let mut locations = Vec::with_capacity(sources.len());
            for source in sources {
                let location = decode(source).ok_or_else(|| {
                    format!("リモートの転送元が正しくありません: {}", source.display())
                })?;
                if !location.path.starts_with('/') {
                    return Err("ダウンロード元のリモートパスを特定できません".to_owned());
                }
                let name = download_file_name(source)?;
                source_names.push(name);
                locations.push(location);
            }
            for (index, (source_location, name)) in
                locations.into_iter().zip(source_names).enumerate()
            {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(TransferOutcome::Cancelled(summary));
                }
                let target = destination.join(&name);
                emit(
                    &mut on_progress,
                    TransferPhase::Working,
                    format!("ダウンロード: {name}"),
                    index,
                );
                if cancel.load(Ordering::Relaxed) {
                    return Ok(TransferOutcome::Cancelled(summary));
                }
                if std::fs::symlink_metadata(&target).is_ok() {
                    if skip_conflicts {
                        summary.skipped.push(name);
                        emit(
                            &mut on_progress,
                            TransferPhase::Working,
                            String::new(),
                            index + 1,
                        );
                        continue;
                    }
                    let metadata = std::fs::symlink_metadata(&target)
                        .map_err(|err| fs_error(&target, &err))?;
                    if metadata.file_type().is_dir() {
                        std::fs::remove_dir_all(&target).map_err(|err| fs_error(&target, &err))?;
                    } else {
                        std::fs::remove_file(&target).map_err(|err| fs_error(&target, &err))?;
                    }
                }
                let source_os: OsString = source_location.scp_remote().into();
                let destination_os: OsString = target.as_os_str().to_os_string();
                match spawn_scp(
                    &source_location,
                    Path::new("scp"),
                    true,
                    source_os,
                    destination_os,
                    Some(&cancel),
                )? {
                    ScpOutcome::Cancelled => return Ok(TransferOutcome::Cancelled(summary)),
                    ScpOutcome::Finished(status, stderr) => {
                        if !status.success() {
                            return Err(scp_failure(
                                &source_location,
                                Direction::Download,
                                &name,
                                status,
                                &stderr,
                            ));
                        }
                    }
                }
                summary.completed += 1;
                emit(
                    &mut on_progress,
                    TransferPhase::Working,
                    format!("ダウンロード: {name}"),
                    index + 1,
                );
            }
        }
    }
    Ok(TransferOutcome::Done(summary))
}

fn remote_is_virtual_or_remote(path: &Path) -> bool {
    crate::archive::is_virtual(path) || is_remote(path)
}

/// Fetch one remote file into the app's private temporary cache. Used by the
/// built-in viewer; the file is then opened by the ordinary local preview path.
pub fn download_file_to(remote: &Path, local: &Path) -> Result<(), String> {
    let location =
        decode(remote).ok_or_else(|| "SSH / SCP のリモートパスではありません".to_owned())?;
    if !location.path.starts_with('/') || remote_file_name(remote).is_none() {
        return Err("ダウンロードするリモートファイルを特定できません".to_owned());
    }
    let outcome = spawn_scp(
        &location,
        Path::new("scp"),
        false,
        location.scp_remote().into(),
        local.as_os_str().to_os_string(),
        None,
    )?;
    match outcome {
        ScpOutcome::Cancelled => Err("ダウンロードを中止しました".to_owned()),
        ScpOutcome::Finished(status, stderr) => {
            if status.success() {
                Ok(())
            } else {
                Err(scp_failure(
                    &location,
                    Direction::Download,
                    &location.path,
                    status,
                    &stderr,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scp_and_ssh_targets_and_round_trips_encoded_paths() {
        let target = parse_target("alice@example.com:/var/www").unwrap();
        assert_eq!(target.user.as_deref(), Some("alice"));
        assert_eq!(target.host, "example.com");
        assert_eq!(target.port, None);
        assert_eq!(target.path, "/var/www");
        assert_eq!(target.display(), "alice@example.com:/var/www");

        let home = parse_target("deploy@server").unwrap();
        assert_eq!(home.path, ".");
        assert_eq!(home.display(), "deploy@server:~");
        let home_with_port = parse_target("ssh://bob@example.com:2222").unwrap();
        assert_eq!(home_with_port.path, ".");
        assert_eq!(home_with_port.display(), "ssh://bob@example.com:2222/~");

        let relative = parse_target("server:projects/demo/").unwrap();
        assert_eq!(relative.path, "projects/demo/");
        assert_eq!(relative.display(), "server:~/projects/demo/");

        let uri = parse_target("ssh://bob@[2001:db8::1]:2222/srv/a%20b").unwrap();
        assert_eq!(uri.user.as_deref(), Some("bob"));
        assert_eq!(uri.host, "2001:db8::1");
        assert_eq!(uri.port, Some(2222));
        assert_eq!(uri.path, "/srv/a b");
        let encoded = encode(&uri);
        assert!(is_remote(&encoded));
        assert_eq!(decode(&encoded), Some(uri.clone()));
        assert_eq!(
            display_location(&encoded).as_deref(),
            Some("ssh://bob@[2001:db8::1]:2222/srv/a b")
        );
    }

    #[test]
    fn rejects_invalid_hosts_ports_and_schemes() {
        for input in [
            "",
            "   ",
            "-oProxyCommand=id",
            "user@-host:/tmp",
            "bad user@host:/tmp",
            "ssh://user@host:65536",
            "ssh://host:0/path",
            "ssh://host:abc/path",
            "ssh://host/%ZZ",
            "user@@host:/tmp",
            "user@host/path",
            "user@host:-",
            "/local/path",
            "~/local",
            "./local",
        ] {
            assert!(
                parse_target(input).is_err(),
                "input should be rejected: {input:?}"
            );
        }
        assert!(!is_remote(Path::new("/tmp/localhost")));
        assert!(decode(Path::new("spearmint-remote://not-base64")).is_none());
    }

    #[test]
    fn quotes_single_quotes_and_spaces_as_one_shell_argument() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("a\nb"), "'a\nb'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn parses_nul_listing_with_spaces_newlines_symlinks_and_metadata() {
        let target = parse_target("u@host:/work").unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(b"S\0/work/project\nname\n\0");
        raw.extend_from_slice(b"d\0sub dir\0\0");
        raw.extend_from_slice(b"1710000000\0");
        raw.extend_from_slice(b"f\x00notes\nline.txt\x001234\x00");
        raw.extend_from_slice(b"1710000001\0");
        raw.extend_from_slice(b"lD\0linkdir\0\0");
        raw.extend_from_slice(b"1710000002\0");
        raw.extend_from_slice(b"l\0linkfile\099\0");
        raw.extend_from_slice(b"bad\0");
        raw.extend_from_slice(b"o\x00fifo\x0012\x00");
        raw.extend_from_slice(b"1710000004\0");
        let listing = parse_listing(&raw, &target).unwrap();
        assert_eq!(decode(&listing.path).unwrap().path, "/work/project\nname\n");
        assert_eq!(
            decode(listing.parent.as_deref().unwrap()).unwrap().path,
            "/work"
        );
        assert_eq!(listing.entries.len(), 5);
        let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            ["sub dir", "notes\nline.txt", "linkdir", "linkfile", "fifo"]
        );
        assert_eq!(listing.entries[0].kind, EntryKind::Directory);
        assert_eq!(listing.entries[0].size, None);
        assert_eq!(listing.entries[1].size, Some(1234));
        let modified = listing.entries[1]
            .modified
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap();
        assert_eq!(modified.as_secs(), 1_710_000_001);
        assert!(listing.entries[2].is_dir_like());
        assert_eq!(listing.entries[2].kind, EntryKind::Symlink);
        assert!(!listing.entries[3].is_dir_like());
        assert_eq!(listing.entries[3].modified, None);
        assert_eq!(listing.entries[4].kind, EntryKind::Other);
        assert_eq!(
            listing.entries[4].modified,
            Some(UNIX_EPOCH + Duration::from_secs(1_710_000_004))
        );
        // Children point into the canonical physical folder.
        let child = decode(&listing.entries[1].path).unwrap();
        assert_eq!(child.host, "host");
        assert_eq!(child.path, "/work/project\nname\n/notes\nline.txt");
        assert_eq!(
            decode(&listing.entries[0].path).unwrap().path,
            "/work/project\nname\n/sub dir"
        );
        assert_eq!(
            decode(&listing.entries[3].path).unwrap().path,
            "/work/project\nname\n/linkfile"
        );
    }

    #[test]
    fn root_and_home_parent_rules_and_safe_download_names() {
        assert_eq!(absolute_parent("/"), None);
        assert_eq!(absolute_parent("/home"), Some("/".to_owned()));
        assert_eq!(absolute_parent("/home/user"), Some("/home".to_owned()));
        assert_eq!(absolute_parent("relative"), None);
        let target = parse_target("u@host:/home/user").unwrap();
        assert_eq!(path_child(&target, "a").path, "/home/user/a");
        let root = RemoteLocation {
            path: "/".to_owned(),
            ..target.clone()
        };
        assert_eq!(path_child(&root, "etc").path, "/etc");
        let file = path_child(&target, "photo.png");
        let encoded_file = encode(&file);
        assert_eq!(
            decode(&parent(&encoded_file).unwrap()).unwrap().path,
            "/home/user"
        );
        assert_eq!(
            absolute_parent(&decode(&parent(&encoded_file).unwrap()).unwrap().path),
            Some("/home".to_owned())
        );
        assert_eq!(
            remote_file_name(&encoded_file).as_deref(),
            Some("photo.png")
        );
        assert!(download_file_name(&encode(&file)).is_ok());
        let bad_backslash = path_child(&target, "..\\evil");
        assert!(download_file_name(&encode(&bad_backslash)).is_err());
        let bad_slash = path_child(&target, "..");
        assert!(download_file_name(&encode(&bad_slash)).is_err());
    }
}
