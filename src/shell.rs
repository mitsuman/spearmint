//! Shell command execution and terminal launching for the current folder.
//!
//! Command output is captured without blocking the UI. The worker polls the
//! child so that the modal can still offer cancellation; output is limited to
//! a bounded prefix so that a noisy command cannot make the result modal
//! unbounded.

use std::env;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use encoding_rs::{EUC_JP, SHIFT_JIS};

/// Maximum captured output (stdout + stderr) shown in the result modal.
pub const OUTPUT_LIMIT: usize = 128 * 1024;

#[derive(Clone, Debug)]
pub struct CommandResult {
    pub output: String,
    pub truncated: bool,
    /// Human-readable completion status, e.g. `終了コード: 0`.
    pub status: String,
    pub success: bool,
    pub cancelled: bool,
}

/// Quote a single argument for the shell used on this platform.
fn quote_argument(value: &str) -> String {
    #[cfg(not(target_os = "windows"))]
    {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
    #[cfg(target_os = "windows")]
    {
        // `"` is not a valid Windows filename character, so wrapping the value
        // in double quotes is sufficient for the target path itself.
        format!("\"{value}\"")
    }
}

fn target_name(target: &Path) -> String {
    target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| target.to_string_lossy().into_owned())
}

/// Build the shell command that X executes.
///
/// `%f` expands to the shell-quoted full path of the current item and `%n` to
/// its shell-quoted name. If neither appears, the quoted full path is appended
/// so that commands such as `mdls` or `file` target the current item directly.
pub fn build_shell_command(template: &str, target: &Path, append_target: bool) -> String {
    let target_path = target.to_string_lossy().into_owned();
    let name = target_name(target);
    let mut output = String::with_capacity(template.len() + target_path.len() + 8);
    let mut used_placeholder = false;
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.peek().copied() {
                Some('f') => {
                    chars.next();
                    output.push_str(&quote_argument(&target_path));
                    used_placeholder = true;
                }
                Some('n') => {
                    chars.next();
                    output.push_str(&quote_argument(&name));
                    used_placeholder = true;
                }
                _ => output.push('%'),
            }
        } else {
            output.push(ch);
        }
    }
    if !used_placeholder && append_target {
        output.push(' ');
        output.push_str(&quote_argument(&target_path));
    }
    output
}

fn shell_command(command: &str) -> Command {
    #[cfg(target_os = "windows")]
    {
        let comspec = env::var_os("COMSPEC")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| OsString::from("cmd.exe"));
        let mut child = Command::new(comspec);
        child.arg("/D").arg("/C").arg(command);
        child
    }
    #[cfg(not(target_os = "windows"))]
    {
        let shell = env::var_os("SHELL")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| OsString::from("/bin/sh"));
        let mut child = Command::new(shell);
        child.arg("-l").arg("-c").arg(command);
        child
    }
}

fn decode_output(bytes: &[u8], truncated: bool) -> String {
    let candidates: Vec<&[u8]> = if truncated {
        (0..=3)
            .filter_map(|cut| bytes.len().checked_sub(cut).map(|len| &bytes[..len]))
            .collect()
    } else {
        vec![bytes]
    };
    for candidate in &candidates {
        if let Ok(text) = std::str::from_utf8(candidate) {
            return text.strip_prefix('\u{feff}').unwrap_or(text).to_owned();
        }
    }
    for candidate in &candidates {
        if let Some(text) = SHIFT_JIS.decode_without_bom_handling_and_without_replacement(candidate)
        {
            return text.into_owned();
        }
    }
    for candidate in &candidates {
        if let Some(text) = EUC_JP.decode_without_bom_handling_and_without_replacement(candidate) {
            return text.into_owned();
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

struct TempOutput {
    path: PathBuf,
}

impl Drop for TempOutput {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn create_temp_output() -> Result<(TempOutput, File), String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = env::temp_dir();
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for _ in 0..100 {
        let path = dir.join(format!(
            "spearmint-command-{pid}-{nanos}-{}.out",
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((TempOutput { path }, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("コマンド出力の一時ファイルを作成できません: {err}")),
        }
    }
    Err("コマンド出力の一時ファイルを作成できません".to_owned())
}

fn read_limited(path: &Path, limit: usize) -> Result<(Vec<u8>, bool), String> {
    let file = File::open(path).map_err(|err| format!("コマンド出力を開けません: {err}"))?;
    let mut bytes = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("コマンド出力を読み取れません: {err}"))?;
    let truncated = bytes.len() > limit;
    bytes.truncate(limit);
    Ok((bytes, truncated))
}

/// Run a shell command in `cwd`, capturing stdout and stderr.
///
/// The child runs with stdin connected to null. Polling `try_wait` allows the
/// UI's cancel button to terminate the immediate child promptly.
pub fn execute_command(
    cwd: &Path,
    command: &str,
    cancel: &AtomicBool,
) -> Result<CommandResult, String> {
    let (stdout_guard, stdout_file) = create_temp_output()?;
    let (_stderr_guard, stderr_file) = create_temp_output()?;
    let mut process = shell_command(command);
    process
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    let mut child = process
        .spawn()
        .map_err(|err| format!("コマンドを起動できません: {err}"))?;
    let mut cancelled = false;
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            let _ = child.kill();
            break child
                .wait()
                .map_err(|err| format!("コマンドを中止できません: {err}"))?;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(30)),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("コマンドの終了を確認できません: {err}"));
            }
        }
    };

    let (out_bytes, out_truncated) =
        read_limited(&stdout_guard.path, OUTPUT_LIMIT).unwrap_or_default();
    let remaining = OUTPUT_LIMIT.saturating_sub(out_bytes.len());
    let (err_bytes, err_truncated) =
        read_limited(&_stderr_guard.path, remaining).unwrap_or_default();
    let mut combined = out_bytes;
    if !err_bytes.is_empty() {
        if !combined.is_empty() && !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(&err_bytes);
    }
    let mut truncated = out_truncated || err_truncated;
    if combined.len() > OUTPUT_LIMIT {
        combined.truncate(OUTPUT_LIMIT);
        truncated = true;
    }
    let output = decode_output(&combined, truncated);
    let (status_text, success) = if cancelled {
        ("中止しました".to_owned(), false)
    } else if status.success() {
        ("終了コード: 0".to_owned(), true)
    } else if let Some(code) = status.code() {
        (format!("終了コード: {code}"), false)
    } else {
        (format!("異常終了: {status}"), false)
    };
    Ok(CommandResult {
        output,
        truncated,
        status: status_text,
        success,
        cancelled,
    })
}

/// Open the platform terminal at `cwd` (Shift+X).
pub fn open_terminal(cwd: &Path) -> Result<(), String> {
    if !cwd.is_dir() {
        return Err(format!("フォルダが見つかりません: {}", cwd.display()));
    }
    #[cfg(target_os = "macos")]
    {
        let mut child = Command::new("/usr/bin/open")
            .arg("-a")
            .arg("Terminal")
            .arg(cwd)
            .spawn()
            .map_err(|err| format!("Terminal を起動できません: {err}"))?;
        thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        let mut child = Command::new("cmd.exe")
            .arg("/K")
            .current_dir(cwd)
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn()
            .map_err(|err| format!("コマンドプロンプトを起動できません: {err}"))?;
        thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let mut candidates: Vec<(OsString, Vec<OsString>)> = Vec::new();
        if let Some(terminal) = env::var_os("TERMINAL").filter(|value| !value.is_empty()) {
            candidates.push((terminal, Vec::new()));
        }
        candidates.push((OsString::from("x-terminal-emulator"), Vec::new()));
        let mut arg = OsString::from("--working-directory=");
        arg.push(cwd);
        candidates.push((OsString::from("gnome-terminal"), vec![arg]));
        candidates.push((
            OsString::from("konsole"),
            vec![OsString::from("--workdir"), cwd.as_os_str().to_os_string()],
        ));
        let mut arg = OsString::from("--working-directory=");
        arg.push(cwd);
        candidates.push((OsString::from("xfce4-terminal"), vec![arg]));
        candidates.push((
            OsString::from("kitty"),
            vec![
                OsString::from("--directory"),
                cwd.as_os_str().to_os_string(),
            ],
        ));
        candidates.push((
            OsString::from("alacritty"),
            vec![
                OsString::from("--working-directory"),
                cwd.as_os_str().to_os_string(),
            ],
        ));
        candidates.push((
            OsString::from("wezterm"),
            vec![
                OsString::from("start"),
                OsString::from("--cwd"),
                cwd.as_os_str().to_os_string(),
            ],
        ));
        candidates.push((OsString::from("xterm"), Vec::new()));
        let mut last_error = None;
        for (program, args) in candidates {
            match Command::new(&program).args(args).current_dir(cwd).spawn() {
                Ok(mut child) => {
                    thread::spawn(move || {
                        let _ = child.wait();
                    });
                    return Ok(());
                }
                Err(err) => last_error = Some((program, err)),
            }
        }
        let detail = last_error
            .map(|(program, err)| format!("{}: {err}", program.to_string_lossy()))
            .unwrap_or_else(|| "利用できるターミナルが見つかりません".to_owned());
        Err(format!("ターミナルを起動できません（{detail}）"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_template_targets_the_current_item() {
        let target = Path::new("/tmp/%n named file.txt");
        let full = target.to_string_lossy().into_owned();
        let name = "%n named file.txt";
        assert_eq!(
            build_shell_command("echo %f", target, true),
            format!("echo {}", quote_argument(&full))
        );
        assert_eq!(
            build_shell_command("printf %s %n", target, true),
            format!("printf %s {}", quote_argument(name))
        );
        // Without a placeholder the quoted full path is appended. The `%n`
        // inside the path must not be expanded a second time.
        assert_eq!(
            build_shell_command("echo", target, true),
            format!("echo {}", quote_argument(&full))
        );
        assert_eq!(
            build_shell_command("echo 100%", target, true),
            format!("echo 100% {}", quote_argument(&full))
        );
        assert_eq!(build_shell_command("sleep 5", target, false), "sleep 5");
    }

    #[test]
    fn command_execution_captures_output_and_exit_status() {
        let cancel = AtomicBool::new(false);
        let cwd = env::temp_dir();
        let ok = execute_command(&cwd, "echo spearmint-command-ok", &cancel).unwrap();
        assert!(ok.success, "status: {}", ok.status);
        assert!(
            ok.output.contains("spearmint-command-ok"),
            "output: {:?}",
            ok.output
        );
        assert!(!ok.cancelled);
        let failing = if cfg!(target_os = "windows") {
            "exit /b 7"
        } else {
            "exit 7"
        };
        let failed = execute_command(&cwd, failing, &cancel).unwrap();
        assert!(!failed.success);
        assert!(!failed.cancelled);
        assert!(failed.status.contains('7'), "status: {}", failed.status);
    }
}
