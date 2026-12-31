//! Filesystem primitives for Spearmint.
//!
//! Everything here is UI-agnostic and runs on worker threads where it can block.
//! Paths are kept absolute and lexical (symlinked directories are not resolved),
//! which keeps the location shown in the panes predictable.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use encoding_rs::{EUC_JP, SHIFT_JIS};

use crate::archive;

pub const TEXT_PREVIEW_LIMIT: usize = 512 * 1024;
pub const BINARY_PREVIEW_LIMIT: usize = TEXT_PREVIEW_LIMIT;
pub const EDIT_LIMIT: u64 = 2 * 1024 * 1024;
const COPY_BUFFER: usize = 1024 * 1024;
const PROGRESS_INTERVAL_MS: u128 = 50;
const IMAGE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const IMAGE_MAX_SIDE: u32 = 12_000;
const IMAGE_MAX_PIXELS: u64 = 64_000_000;
const IMAGE_MAX_ALLOC: u64 = 256 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Entries and sorting
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Directory,
    File,
    Symlink,
    Other,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    /// Pre-computed sort key: lowercase, with digit runs zero-padded so that
    /// "file2" sorts before "file10".
    pub sort_key: String,
    pub path: PathBuf,
    pub kind: EntryKind,
    /// For symlinks: does the target resolve to a directory?
    pub link_is_dir: bool,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
    pub parent_link: bool,
}

impl Entry {
    pub fn is_parent(&self) -> bool {
        self.parent_link
    }

    pub fn is_dir_like(&self) -> bool {
        self.kind == EntryKind::Directory || (self.kind == EntryKind::Symlink && self.link_is_dir)
    }

    pub fn parent_row(parent: &Path) -> Self {
        Self {
            name: "..".to_owned(),
            sort_key: "..".to_owned(),
            path: parent.to_path_buf(),
            kind: EntryKind::Directory,
            link_is_dir: false,
            size: None,
            modified: None,
            hidden: false,
            parent_link: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SortKey {
    Name,
    Size,
    Modified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SortSpec {
    pub key: SortKey,
    pub descending: bool,
}

impl Default for SortSpec {
    fn default() -> Self {
        Self {
            key: SortKey::Name,
            descending: false,
        }
    }
}

impl SortSpec {
    pub fn new(key: SortKey, descending: bool) -> Self {
        Self { key, descending }
    }

    /// Click behaviour for a column header: same column toggles direction,
    /// a different column starts ascending (or descending for Size/Modified,
    /// which is what people usually want to see first).
    pub fn click(self, key: SortKey) -> Self {
        if self.key == key {
            Self {
                key,
                descending: !self.descending,
            }
        } else {
            Self {
                key,
                descending: matches!(key, SortKey::Size | SortKey::Modified),
            }
        }
    }
}

/// Produce a collation key that is lowercase and sorts embedded numbers
/// naturally. This is computed once per entry, never inside a comparator.
pub fn natural_sort_key(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::with_capacity(lower.len() + 8);
    let mut chars = lower.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_digit() {
            let mut digits = String::new();
            digits.push(ch);
            while let Some(&next) = chars.peek() {
                if next.is_ascii_digit() {
                    digits.push(next);
                    chars.next();
                } else {
                    break;
                }
            }
            let trimmed = digits.trim_start_matches('0');
            let significant = if trimmed.is_empty() { "0" } else { trimmed };
            if significant.len() <= 20 {
                for _ in 0..(20 - significant.len()) {
                    out.push('0');
                }
                out.push_str(significant);
            } else {
                out.push_str(&digits);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn sort_entries(entries: &mut [Entry], sort: SortSpec) {
    entries.sort_by(|a, b| {
        // Directories are always grouped before files.
        let group = if a.is_dir_like() == b.is_dir_like() {
            std::cmp::Ordering::Equal
        } else if a.is_dir_like() {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        };
        if group != std::cmp::Ordering::Equal {
            return group;
        }

        let primary = match sort.key {
            SortKey::Name => a
                .sort_key
                .cmp(&b.sort_key)
                .then_with(|| a.name.cmp(&b.name)),
            SortKey::Size => a
                .size
                .unwrap_or(0)
                .cmp(&b.size.unwrap_or(0))
                .then_with(|| a.sort_key.cmp(&b.sort_key)),
            SortKey::Modified => a
                .modified
                .cmp(&b.modified)
                .then_with(|| a.sort_key.cmp(&b.sort_key)),
        };
        if sort.descending {
            primary.reverse()
        } else {
            primary
        }
    });
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct DiskInfo {
    pub free: u64,
    pub total: u64,
}

#[derive(Clone, Debug)]
pub struct Listing {
    pub path: PathBuf,
    pub parent: Option<PathBuf>,
    pub entries: Vec<Entry>,
    pub disk: Option<DiskInfo>,
}

pub fn home_dir() -> PathBuf {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").or_else(|| {
        let drive = std::env::var_os("HOMEDRIVE")?;
        let path = std::env::var_os("HOMEPATH")?;
        let mut result = drive;
        result.push(path);
        Some(result)
    });
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(unix)]
pub fn same_filesystem(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev(),
        _ => true,
    }
}

/// Compare the volume mount points of two Windows paths. This uses the stable
/// Win32 API directly because `MetadataExt::volume_serial_number` is still
/// unstable in std.
#[cfg(windows)]
pub fn same_filesystem(a: &Path, b: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;

    fn volume_root(path: &Path) -> Option<Vec<u16>> {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut buffer = vec![0u16; 1024];
        // SAFETY: both pointers are valid for the duration of the call, and
        // the buffer length is passed correctly.
        let ok =
            unsafe { GetVolumePathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
        if ok == 0 {
            return None;
        }
        let len = buffer
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(buffer.len());
        Some(buffer[..len].to_vec())
    }

    match (volume_root(a), volume_root(b)) {
        (Some(left), Some(right)) => left
            .iter()
            .map(|&ch| {
                if (b'A' as u16..=b'Z' as u16).contains(&ch) {
                    ch + 32
                } else {
                    ch
                }
            })
            .eq(right.iter().map(|&ch| {
                if (b'A' as u16..=b'Z' as u16).contains(&ch) {
                    ch + 32
                } else {
                    ch
                }
            })),
        _ => true,
    }
}

#[cfg(not(any(unix, windows)))]
pub fn same_filesystem(_a: &Path, _b: &Path) -> bool {
    true
}

/// Paths that must never be overwritten, renamed, moved away or trashed:
/// the home directory, every ancestor of it, and the filesystem root.
pub fn is_protected(path: &Path, home: &Path) -> bool {
    let home_c = canonical_or_self(home);
    let path_c = canonical_or_self(path);
    if path_c == home_c {
        return true;
    }
    let root = home_c
        .ancestors()
        .last()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"));
    if path_c == root {
        return true;
    }
    // /Users on macOS is an ancestor of /Users/name and must be protected too.
    home_c.starts_with(&path_c)
}

pub fn absolute_path(path: &Path) -> Result<PathBuf, String> {
    std::path::absolute(path).map_err(|e| format!("パスを解決できません: {} ({e})", path.display()))
}

pub fn parent_dir(path: &Path) -> Option<PathBuf> {
    path.parent().map(Path::to_path_buf)
}

fn fs_error(path: &Path, err: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match err.kind() {
        ErrorKind::NotFound => format!("見つかりません: {}", path.display()),
        ErrorKind::PermissionDenied => format!("アクセスが拒否されました: {}", path.display()),
        ErrorKind::AlreadyExists => format!("同名の項目が既にあります: {}", path.display()),
        _ => format!("{}: {err}", path.display()),
    }
}

pub fn list_dir(dir: &Path) -> Result<Listing, String> {
    if archive::is_virtual(dir) {
        return archive::list_virtual(dir);
    }
    let dir = absolute_path(dir)?;
    let md = fs::metadata(&dir).map_err(|e| fs_error(&dir, &e))?;
    if !md.is_dir() {
        return Err(format!("フォルダではありません: {}", dir.display()));
    }
    let read = fs::read_dir(&dir).map_err(|e| fs_error(&dir, &e))?;
    let mut entries = Vec::new();
    for dent in read.flatten() {
        let name = dent.file_name().to_string_lossy().into_owned();
        let path = dir.join(&name);
        let Ok(smd) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = smd.file_type();
        let (kind, link_is_dir, size, modified) = if ft.is_symlink() {
            let target_md = fs::metadata(&path).ok();
            let link_is_dir = target_md.as_ref().is_some_and(|m| m.is_dir());
            let size = target_md.as_ref().filter(|m| m.is_file()).map(|m| m.len());
            let modified = target_md
                .as_ref()
                .and_then(|m| m.modified().ok())
                .or_else(|| smd.modified().ok());
            (EntryKind::Symlink, link_is_dir, size, modified)
        } else if ft.is_dir() {
            (EntryKind::Directory, false, None, smd.modified().ok())
        } else if ft.is_file() {
            (EntryKind::File, false, Some(smd.len()), smd.modified().ok())
        } else {
            (
                EntryKind::Other,
                false,
                Some(smd.len()),
                smd.modified().ok(),
            )
        };
        let hidden = is_hidden(&name, &smd);
        entries.push(Entry {
            sort_key: natural_sort_key(&name),
            name,
            path,
            kind,
            link_is_dir,
            size,
            modified,
            hidden,
            parent_link: false,
        });
    }

    let disk = match (fs2::available_space(&dir), fs2::total_space(&dir)) {
        (Ok(free), Ok(total)) => Some(DiskInfo { free, total }),
        _ => None,
    };

    Ok(Listing {
        parent: parent_dir(&dir),
        path: dir,
        entries,
        disk,
    })
}

#[cfg(windows)]
fn is_hidden(name: &str, md: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    name.starts_with('.') || (md.file_attributes() & 0x2) != 0
}

#[cfg(not(windows))]
fn is_hidden(name: &str, _md: &fs::Metadata) -> bool {
    name.starts_with('.')
}

/// Filter hidden entries (when requested), sort, and put the synthetic parent
/// row at the top. The caller owns selection/cursor restoration.
pub fn build_rows(
    entries: &[Entry],
    parent: Option<&Path>,
    sort: SortSpec,
    show_hidden: bool,
) -> Vec<Entry> {
    let mut rows: Vec<Entry> = entries
        .iter()
        .filter(|e| show_hidden || !e.hidden)
        .cloned()
        .collect();
    sort_entries(&mut rows, sort);
    if let Some(parent) = parent {
        rows.insert(0, Entry::parent_row(parent));
    }
    rows
}

// ---------------------------------------------------------------------------
// Places
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub label: String,
    pub path: PathBuf,
    pub kind: PlaceKind,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceKind {
    Home,
    Root,
    Volume,
    Drive,
}

fn push_place(
    places: &mut Vec<Place>,
    seen: &mut HashSet<PathBuf>,
    label: String,
    path: PathBuf,
    kind: PlaceKind,
) {
    if path.is_dir() && seen.insert(path.clone()) {
        places.push(Place { label, path, kind });
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn push_places_in(places: &mut Vec<Place>, seen: &mut HashSet<PathBuf>, dir: &Path) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for dent in read.flatten() {
        let path = dent.path();
        let name = dent.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !path.is_dir() {
            continue;
        }
        push_place(places, seen, name, path, PlaceKind::Volume);
    }
}

pub fn list_places() -> Vec<Place> {
    let home = home_dir();
    let mut places = Vec::new();
    let mut seen = HashSet::new();
    push_place(
        &mut places,
        &mut seen,
        "ホーム".to_owned(),
        home.clone(),
        PlaceKind::Home,
    );
    let root = home
        .ancestors()
        .last()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"));
    if cfg!(windows) {
        for letter in b'A'..=b'Z' {
            let drive = format!("{}:\\", letter as char);
            let path = PathBuf::from(&drive);
            if path.exists() {
                push_place(
                    &mut places,
                    &mut seen,
                    format!("ドライブ {}:", letter as char),
                    path,
                    PlaceKind::Drive,
                );
            }
        }
    } else {
        push_place(
            &mut places,
            &mut seen,
            "ルート".to_owned(),
            root.clone(),
            PlaceKind::Root,
        );
        #[cfg(target_os = "macos")]
        push_places_in(&mut places, &mut seen, Path::new("/Volumes"));

        #[cfg(target_os = "linux")]
        {
            for base in ["/media", "/run/media", "/mnt"] {
                let base = Path::new(base);
                if let Ok(read) = fs::read_dir(base) {
                    for dent in read.flatten() {
                        let path = dent.path();
                        if !path.is_dir() {
                            continue;
                        }
                        let name = dent.file_name().to_string_lossy().into_owned();
                        if name.starts_with('.') {
                            continue;
                        }
                        // /media and /run/media usually contain a per-user folder.
                        let looks_like_user_mount = ["/media", "/run/media"]
                            .iter()
                            .any(|s| base == Path::new(s))
                            && path
                                .read_dir()
                                .map(|mut d| d.next().is_some())
                                .unwrap_or(false)
                            && fs::read_dir(&path)
                                .ok()
                                .map(|rd| rd.flatten().all(|e| e.path().is_dir()))
                                .unwrap_or(false);
                        if looks_like_user_mount {
                            push_places_in(&mut places, &mut seen, &path);
                        } else {
                            push_place(&mut places, &mut seen, name, path, PlaceKind::Volume);
                        }
                    }
                }
            }
        }
    }
    places
}

// ---------------------------------------------------------------------------
// Network locations
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkLocation {
    pub label: String,
    pub path: PathBuf,
    pub detail: String,
}

/// List mounted network filesystems (and GVFS shares on Linux), newest data
/// straight from the OS so freshly mounted shares appear on the next `N`.
pub fn list_network_locations() -> Vec<NetworkLocation> {
    #[cfg(target_os = "macos")]
    {
        return list_macos_network_locations();
    }
    #[cfg(windows)]
    {
        return list_windows_network_locations();
    }
    #[cfg(target_os = "linux")]
    {
        return list_linux_network_locations();
    }
    #[allow(unreachable_code)]
    Vec::new()
}

#[cfg(target_os = "macos")]
fn list_macos_network_locations() -> Vec<NetworkLocation> {
    let Ok(output) = Command::new("/sbin/mount").output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut locations = parse_macos_mounts(&text);
    locations.retain(|location| location.path.is_dir());
    locations
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_mounts(text: &str) -> Vec<NetworkLocation> {
    let mut seen = HashSet::new();
    let mut locations = Vec::new();
    for line in text.lines() {
        let Some((mount_text, options)) = line.rsplit_once(" (") else {
            continue;
        };
        let fs_type = options
            .trim_end_matches(')')
            .split(',')
            .next()
            .unwrap_or("")
            .trim();
        let Some(protocol) = macos_network_protocol(fs_type) else {
            continue;
        };
        let Some((source, mount_point)) = mount_text.rsplit_once(" on ") else {
            continue;
        };
        let path = PathBuf::from(mount_point.trim());
        if !seen.insert(path.clone()) {
            continue;
        }
        let label = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| path.display().to_string());
        let source = source.trim();
        locations.push(NetworkLocation {
            label,
            path,
            detail: format!("{protocol} ・ {source}"),
        });
    }
    locations
}

#[cfg(any(target_os = "macos", test))]
fn macos_network_protocol(fs_type: &str) -> Option<&'static str> {
    let fs_type = fs_type.to_ascii_lowercase();
    if fs_type.starts_with("smb") || fs_type == "cifs" {
        Some("SMB")
    } else if fs_type.starts_with("afp") {
        Some("AFP")
    } else if fs_type.starts_with("nfs") {
        Some("NFS")
    } else if fs_type.starts_with("webdav") || fs_type == "dav" {
        Some("WebDAV")
    } else if fs_type.starts_with("ftp") {
        Some("FTP")
    } else {
        None
    }
}

#[cfg(windows)]
fn list_windows_network_locations() -> Vec<NetworkLocation> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

    let mut locations = Vec::new();
    for letter in b'A'..=b'Z' {
        let drive = format!("{}:\\", letter as char);
        let wide: Vec<u16> = std::ffi::OsStr::new(&drive)
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated for the duration of the call.
        let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
        if kind == DRIVE_REMOTE {
            locations.push(NetworkLocation {
                label: format!("ネットワーク {}:", letter as char),
                path: PathBuf::from(&drive),
                detail: "ネットワーク ドライブ".to_owned(),
            });
        }
    }
    locations
}

#[cfg(target_os = "linux")]
fn list_linux_network_locations() -> Vec<NetworkLocation> {
    let mut locations = std::fs::read_to_string("/proc/self/mounts")
        .ok()
        .map(|text| parse_proc_mounts(&text))
        .unwrap_or_default();
    locations.retain(|location| location.path.is_dir());
    let mut seen: HashSet<PathBuf> = locations
        .iter()
        .map(|location| location.path.clone())
        .collect();
    if let Some(root) = gvfs_root() {
        if let Ok(read) = fs::read_dir(&root) {
            let mut dirs: Vec<PathBuf> = read
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect();
            dirs.sort();
            for path in dirs {
                if !seen.insert(path.clone()) {
                    continue;
                }
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let (label, detail) = gvfs_share_text(&name);
                locations.push(NetworkLocation {
                    label,
                    path,
                    detail,
                });
            }
        }
    }
    locations
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_mounts(text: &str) -> Vec<NetworkLocation> {
    let mut seen = HashSet::new();
    let mut locations = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(source) = fields.next() else {
            continue;
        };
        let Some(mount_point) = fields.next() else {
            continue;
        };
        let Some(fs_type) = fields.next() else {
            continue;
        };
        let Some(protocol) = linux_network_protocol(fs_type) else {
            continue;
        };
        let path = PathBuf::from(unescape_proc_path(mount_point));
        if !seen.insert(path.clone()) {
            continue;
        }
        let label = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| path.display().to_string());
        let source = unescape_proc_path(source);
        locations.push(NetworkLocation {
            label,
            path,
            detail: format!("{protocol} ・ {source}"),
        });
    }
    locations
}

#[cfg(any(target_os = "linux", test))]
fn linux_network_protocol(fs_type: &str) -> Option<&'static str> {
    let fs_type = fs_type.to_ascii_lowercase();
    match fs_type.as_str() {
        "nfs" | "nfs4" => Some("NFS"),
        "cifs" | "smb3" | "smbfs" => Some("SMB"),
        "afs" => Some("AFS"),
        "ceph" => Some("Ceph"),
        "glusterfs" => Some("GlusterFS"),
        "davfs" | "davfs2" => Some("WebDAV"),
        "sshfs" | "fuse.sshfs" => Some("SSHFS"),
        "9p" => Some("9P"),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", test))]
fn unescape_proc_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' && index + 3 < bytes.len() {
            let digits = &bytes[index + 1..index + 4];
            if digits.iter().all(|byte| (b'0'..=b'7').contains(byte)) {
                let value = (digits[0] - b'0') * 64 + (digits[1] - b'0') * 8 + (digits[2] - b'0');
                out.push(value);
                index += 4;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(any(target_os = "linux", test))]
fn gvfs_share_text(name: &str) -> (String, String) {
    if let Some(rest) = name.strip_prefix("smb-share:") {
        let mut server = None;
        let mut share = None;
        for field in rest.split(',') {
            if let Some(value) = field.strip_prefix("server=") {
                server = Some(value);
            } else if let Some(value) = field.strip_prefix("share=") {
                share = Some(value);
            }
        }
        if let Some(share) = share {
            let label = percent_decode(share);
            let detail = match server {
                Some(server) => format!("SMB ・ {}", percent_decode(server)),
                None => "SMB".to_owned(),
            };
            return (label, detail);
        }
    }
    (name.to_owned(), "GVFS".to_owned())
}

#[cfg(target_os = "linux")]
fn gvfs_root() -> Option<PathBuf> {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        let candidate = PathBuf::from(runtime).join("gvfs");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = fs::metadata("/proc/self").ok()?.uid();
        let candidate = PathBuf::from(format!("/run/user/{uid}/gvfs"));
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(any(windows, test))]
fn smb_url_to_unc(input: &str) -> Result<String, String> {
    let Some((scheme, rest)) = input.split_once("://") else {
        return Err("smb:// の形式で入力してください".to_owned());
    };
    if !scheme.eq_ignore_ascii_case("smb") {
        return Err("UNC パスに変換できるのは smb:// URL だけです".to_owned());
    }
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() {
        return Err("サーバー名がありません".to_owned());
    }
    if authority.contains('@') {
        return Err("Windows ではユーザー名付き URL は使えません。UNC パスかユーザー名なしの smb:// を入力してください".to_owned());
    }
    if authority.contains(':') {
        return Err("Windows の UNC パスではポート番号を指定できません".to_owned());
    }
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    let Some(share) = segments.next() else {
        return Err("共有名がありません（smb://server/share）".to_owned());
    };
    let mut unc = format!(r"\\{}\{}", percent_decode(authority), percent_decode(share));
    for segment in segments {
        unc.push('\\');
        unc.push_str(&percent_decode(segment));
    }
    Ok(unc)
}

fn percent_decode(input: &str) -> String {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn uri_scheme(input: &str) -> Option<String> {
    let (scheme, _) = input.split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    {
        return None;
    }
    Some(scheme.to_ascii_lowercase())
}

/// Resolve or mount a network destination. Blocking; call from a worker thread.
/// `base` and `home` are used for direct filesystem paths and UNC paths.
pub fn connect_network(input: &str, base: &Path, home: &Path) -> Result<NetworkConnection, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("ネットワークの接続先を入力してください".to_owned());
    }
    if let Some(scheme) = uri_scheme(input) {
        #[cfg(target_os = "macos")]
        if let Some(url) = webdav_http_url(input, &scheme) {
            let (jump, mount) = mount_macos_webdav(&url)?;
            return Ok(NetworkConnection {
                jump,
                webdav_mount: Some(mount),
            });
        }
        let jump = connect_network_uri(input, &scheme, base, home)?;
        Ok(NetworkConnection {
            jump,
            webdav_mount: None,
        })
    } else {
        Ok(NetworkConnection {
            jump: resolve_jump(input, base, home)?,
            webdav_mount: None,
        })
    }
}

/// A network connection may own an OS mount process that has to be released
/// when the application exits.
pub struct NetworkConnection {
    pub jump: JumpResult,
    pub webdav_mount: Option<WebdavMount>,
}

pub struct WebdavMount {
    pub path: PathBuf,
}

impl Drop for WebdavMount {
    fn drop(&mut self) {
        let _ = &self.path;
        #[cfg(target_os = "macos")]
        {
            cleanup_webdav_mount(&self.path);
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn webdav_http_url(input: &str, scheme: &str) -> Option<String> {
    let (_, rest) = input.split_once("://")?;
    match scheme {
        "webdav" | "dav" | "http" => Some(format!("http://{rest}")),
        "webdavs" | "davs" | "https" => Some(format!("https://{rest}")),
        _ => None,
    }
}

#[cfg(any(target_os = "macos", test))]
struct WebdavCredentials {
    username: String,
    password: String,
}

/// Split a WebDAV URL's userinfo from the URL passed to the mount helper.
/// The helper does not accept userinfo in its URL argument and instead reads
/// credentials from a file descriptor selected with its undocumented -a flag.
#[cfg(any(target_os = "macos", test))]
fn split_webdav_url_credentials(url: &str) -> (String, Option<WebdavCredentials>) {
    let Some((scheme, rest)) = url.split_once("://") else {
        return (url.to_owned(), None);
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return (url.to_owned(), None);
    };
    let userinfo = &authority[..at];
    let host = &authority[at + 1..];
    let clean = format!("{scheme}://{host}{}", &rest[authority_end..]);
    let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let credentials = WebdavCredentials {
        username: percent_decode(username),
        password: percent_decode(password),
    };
    (clean, Some(credentials))
}

/// Payload accepted by webdavfs_agent's private `-a <fd>` option: four
/// big-endian length-prefixed strings (username, password, domain, proxy
/// username), followed by a length-prefixed certificate blob (unused).
#[cfg(any(target_os = "macos", test))]
fn encode_webdav_credentials(credentials: &WebdavCredentials) -> Result<Vec<u8>, String> {
    let mut payload = Vec::new();
    for field in [
        credentials.username.as_str(),
        credentials.password.as_str(),
        "",
        "",
    ] {
        let bytes = field.as_bytes();
        if bytes.len() > 255 {
            return Err(
                "WebDAV のユーザー名またはパスワードが長すぎます（255 バイト以内）".to_owned(),
            );
        }
        payload.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        payload.extend_from_slice(bytes);
    }
    payload.extend_from_slice(&0u32.to_be_bytes());
    Ok(payload)
}

#[cfg(any(target_os = "linux", test))]
fn webdav_gio_url(input: &str, scheme: &str) -> Option<String> {
    let (_, rest) = input.split_once("://")?;
    match scheme {
        "webdav" | "dav" | "http" => Some(format!("dav://{rest}")),
        "webdavs" | "davs" | "https" => Some(format!("davs://{rest}")),
        _ => None,
    }
}

pub(crate) fn webdav_mount_root() -> PathBuf {
    let base = std::env::temp_dir();
    let base = fs::canonicalize(&base).unwrap_or(base);
    base.join(format!("spearmint-webdav-{}", std::process::id()))
}

/// True for mount points (and paths below them) created for a WebDAV session.
/// These locations are temporary and must not be persisted in config.
pub fn is_webdav_mount_path(path: &Path) -> bool {
    path.starts_with(webdav_mount_root())
}

#[cfg(target_os = "macos")]
fn force_unmount(mount_point: &Path) {
    use std::process::Stdio;
    let output = Command::new("/sbin/umount")
        .arg(mount_point)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if output.is_ok_and(|status| status.success()) {
        return;
    }
    let _ = Command::new("/usr/sbin/diskutil")
        .args(["unmount", "force"])
        .arg(mount_point)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(target_os = "macos")]
fn webdav_status_file(mount_point: &Path) -> PathBuf {
    mount_point.with_extension("status")
}

#[cfg(target_os = "macos")]
fn webdav_pid_file(mount_point: &Path) -> PathBuf {
    mount_point.with_extension("pid")
}

#[cfg(target_os = "macos")]
fn webdav_ready_file(mount_point: &Path) -> PathBuf {
    mount_point.with_extension("ready")
}

#[cfg(target_os = "macos")]
fn webdav_auth_file(mount_point: &Path) -> PathBuf {
    mount_point.with_extension("auth")
}

#[cfg(target_os = "macos")]
fn write_webdav_credentials(
    mount_point: &Path,
    credentials: &WebdavCredentials,
) -> Result<PathBuf, String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let payload = encode_webdav_credentials(credentials)?;
    let path = webdav_auth_file(mount_point);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|err| format!("WebDAV の認証情報ファイルを作成できません: {err}"))?;
    file.write_all(&payload)
        .and_then(|()| file.sync_all())
        .map_err(|err| format!("WebDAV の認証情報ファイルを書き込めません: {err}"))?;
    Ok(path)
}

#[cfg(target_os = "macos")]
fn cleanup_webdav_mount(mount_point: &Path) {
    force_unmount(mount_point);
    let status_file = webdav_status_file(mount_point);
    let pid_file = webdav_pid_file(mount_point);
    let ready_file = webdav_ready_file(mount_point);
    let auth_file = webdav_auth_file(mount_point);
    if !status_file.exists() {
        if let Ok(pid) = fs::read_to_string(&pid_file)
            .unwrap_or_default()
            .trim()
            .parse::<u32>()
        {
            let _ = Command::new("/bin/kill")
                .arg("-TERM")
                .arg(pid.to_string())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    // The detached wrapper writes its status after mount_webdav exits.
    for _ in 0..20 {
        if status_file.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = fs::remove_dir(mount_point);
    let _ = fs::remove_file(status_file);
    let _ = fs::remove_file(pid_file);
    let _ = fs::remove_file(ready_file);
    let _ = fs::remove_file(auth_file);
}

#[cfg(target_os = "macos")]
fn mount_macos_webdav(url: &str) -> Result<(JumpResult, WebdavMount), String> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let (url, credentials) = split_webdav_url_credentials(url);
    let root = webdav_mount_root();
    fs::create_dir_all(&root)
        .map_err(|err| format!("WebDAV のマウント先を作成できません: {err}"))?;
    let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o700));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mount_point = root.join(format!("{}", nanos));
    // Keep the app process away from the mount point until WebDAVFS is
    // registered. In particular, a vnode cached before mounting can keep
    // resolving to the underlying empty directory.
    let mkdir = Command::new("/bin/mkdir")
        .arg("-m")
        .arg("700")
        .arg(&mount_point)
        .status()
        .map_err(|err| format!("WebDAV のマウント先を作成できません: {err}"))?;
    if !mkdir.success() {
        return Err("WebDAV のマウント先を作成できません".to_owned());
    }
    let status_file = webdav_status_file(&mount_point);
    let pid_file = webdav_pid_file(&mount_point);
    let ready_file = webdav_ready_file(&mount_point);
    let auth_file = match credentials.as_ref() {
        Some(credentials) => match write_webdav_credentials(&mount_point, credentials) {
            Ok(path) => Some(path),
            Err(err) => {
                cleanup_webdav_mount(&mount_point);
                return Err(err);
            }
        },
        None => None,
    };
    // Start a detached wrapper so this app is not the mount helper's parent.
    // The wrapper watches the mount table, lets WebDAVFS settle, writes a
    // ready marker, and finally records the helper PID and exit status. The
    // app itself does not touch the mount point before the ready marker.
    //
    // When credentials came from the URL, open them on fd 3 and unlink the
    // file before starting mount_webdav. The helper reads the payload via its
    // private -a flag, avoiding both URL userinfo and a Keychain ACL prompt.
    let script = r#"( if [ -n "$6" ]; then exec 3<"$6"; rm -f -- "$6"; /sbin/mount_webdav -S -a 3 "$1" "$2" >/dev/null 2>&1 & child=$!; else /sbin/mount_webdav -S "$1" "$2" >/dev/null 2>&1 & child=$!; fi; printf '%s' "$child" > "$4"; i=0; ready=0; while [ "$i" -lt 180 ]; do if /sbin/mount | grep -F " on $2 (webdav" >/dev/null 2>&1; then ready=1; break; fi; if ! kill -0 "$child" 2>/dev/null; then sleep 0.5; if /sbin/mount | grep -F " on $2 (webdav" >/dev/null 2>&1; then ready=1; fi; break; fi; i=$((i+1)); sleep 0.5; done; if [ "$ready" = 1 ]; then sleep 3; printf ready > "$5"; fi; wait "$child" 2>/dev/null; printf '%s' "$?" > "$3" ) >/dev/null 2>&1 &"#;
    let started_helper = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("spearmint-webdav")
        .arg(&url)
        .arg(&mount_point)
        .arg(&status_file)
        .arg(&pid_file)
        .arg(&ready_file)
        .arg(auth_file.as_deref().unwrap_or_else(|| Path::new("")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|err| {
            cleanup_webdav_mount(&mount_point);
            format!("WebDAV のマウント処理を起動できません: {err}")
        })?;
    if !started_helper.success() {
        cleanup_webdav_mount(&mount_point);
        return Err("WebDAV のマウント処理を起動できませんでした".to_owned());
    }

    let started = Instant::now();
    let mut failure_status = None;
    let mounted = loop {
        if ready_file.exists() {
            break true;
        }
        if let Ok(status) = fs::read_to_string(&status_file) {
            let status = status.trim();
            if !status.is_empty() {
                failure_status = Some(status.to_owned());
                break false;
            }
        }
        if started.elapsed() >= std::time::Duration::from_secs(100) {
            break false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };

    if mounted {
        Ok((
            JumpResult {
                directory: mount_point.clone(),
                select: None,
            },
            WebdavMount { path: mount_point },
        ))
    } else {
        cleanup_webdav_mount(&mount_point);
        if let Some(status) = failure_status {
            Err(format!(
                "WebDAV に接続できませんでした。URL・認証・サーバーを確認してください（mount_webdav: exit status {status}）"
            ))
        } else {
            Err(
                "WebDAV への接続がタイムアウトしました。サーバーと認証ダイアログを確認してください"
                    .to_owned(),
            )
        }
    }
}

#[cfg(target_os = "macos")]
fn connect_network_uri(
    input: &str,
    scheme: &str,
    _base: &Path,
    _home: &Path,
) -> Result<JumpResult, String> {
    if !matches!(scheme, "smb" | "cifs" | "afp" | "nfs") {
        return Err(format!(
            "対応していないネットワーク URL です（{scheme}://）。smb:// / afp:// / nfs:// / webdav:// を使えます"
        ));
    }
    let url = if scheme == "cifs" {
        let rest = input.split_once("://").map(|(_, rest)| rest).unwrap_or("");
        format!("smb://{rest}")
    } else {
        input.to_owned()
    };
    let script = "on run argv\n    return POSIX path of (mount volume (item 1 of argv))\nend run";
    let output = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(script)
        .arg(&url)
        .output()
        .map_err(|err| format!("osascript を起動できません: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.trim();
        return Err(if message.is_empty() {
            "OS のネットワーク接続が失敗しました".to_owned()
        } else {
            message.to_owned()
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mounted = stdout.trim();
    if mounted.is_empty() || mounted == "missing value" {
        return Err("接続先のパスを取得できませんでした".to_owned());
    }
    let path = PathBuf::from(mounted);
    let metadata = fs::metadata(&path).map_err(|err| fs_error(&path, &err))?;
    if !metadata.is_dir() {
        return Err(format!(
            "接続先がフォルダではありません: {}",
            path.display()
        ));
    }
    Ok(JumpResult {
        directory: path,
        select: None,
    })
}

#[cfg(windows)]
fn connect_network_uri(
    input: &str,
    scheme: &str,
    _base: &Path,
    _home: &Path,
) -> Result<JumpResult, String> {
    if scheme != "smb" {
        return Err(format!(
            "Windows では {scheme}:// に直接接続できません。\\\\server\\share または smb://server/share を入力してください"
        ));
    }
    let unc = smb_url_to_unc(input)?;
    let path = PathBuf::from(&unc);
    let metadata = fs::metadata(&path).map_err(|err| fs_error(&path, &err))?;
    if metadata.is_dir() {
        Ok(JumpResult {
            directory: path,
            select: None,
        })
    } else {
        let parent = path
            .parent()
            .ok_or_else(|| format!("親フォルダを特定できません: {}", path.display()))?
            .to_path_buf();
        Ok(JumpResult {
            directory: parent,
            select: Some(path),
        })
    }
}

#[cfg(target_os = "linux")]
fn connect_network_uri(
    input: &str,
    scheme: &str,
    _base: &Path,
    _home: &Path,
) -> Result<JumpResult, String> {
    let gio_url = webdav_gio_url(input, scheme);
    let target = gio_url.as_deref().unwrap_or(input);
    let gvfs_before = gvfs_root();
    let before = gvfs_before
        .as_deref()
        .map(list_gvfs_dirs)
        .unwrap_or_default();
    let output = Command::new("gio")
        .args(["mount", target])
        .output()
        .map_err(|err| format!("gio を実行できません: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.trim();
        return Err(if message.is_empty() {
            "ネットワークへの接続に失敗しました".to_owned()
        } else {
            message.to_owned()
        });
    }
    let root = gvfs_before
        .or_else(gvfs_root)
        .ok_or_else(|| "GVFS のマウント先が見つかりません".to_owned())?;
    let mut added: Vec<PathBuf> = list_gvfs_dirs(&root)
        .into_iter()
        .filter(|path| !before.contains(path))
        .collect();
    added.sort();
    if let [path] = added.as_slice() {
        return Ok(JumpResult {
            directory: path.clone(),
            select: None,
        });
    }
    Err(
        "接続しましたが、保存先のフォルダを特定できませんでした。N の一覧から選んでください"
            .to_owned(),
    )
}

#[cfg(target_os = "linux")]
fn list_gvfs_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(read) = fs::read_dir(root) else {
        return Vec::new();
    };
    read.flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect()
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn connect_network_uri(
    input: &str,
    scheme: &str,
    _base: &Path,
    _home: &Path,
) -> Result<JumpResult, String> {
    Err(format!(
        "この環境では {scheme}:// に直接接続できません。OS でマウントしてからパスを入力してください（{input}）"
    ))
}

/// Resolve typed user input, including `~`, quoted paths, and paths relative
/// to the active pane. If the target is a file, returns its parent and the
/// file to select.
#[derive(Clone, Debug)]
pub struct JumpResult {
    pub directory: PathBuf,
    pub select: Option<PathBuf>,
}

pub fn expand_input(input: &str, base: &Path, home: &Path) -> Result<PathBuf, String> {
    let mut text = input.trim();
    if text.len() >= 2
        && ((text.starts_with('"') && text.ends_with('"'))
            || (text.starts_with('\'') && text.ends_with('\'')))
    {
        text = &text[1..text.len() - 1];
    }
    if text.is_empty() {
        return Err("パスを入力してください".to_owned());
    }
    if archive::is_virtual(base) {
        return Err("書庫内を基準にしたパスは入力できません".to_owned());
    }
    let joined = if text == "~" {
        home.to_path_buf()
    } else if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        home.join(rest)
    } else {
        let typed = PathBuf::from(text);
        if typed.is_absolute() {
            typed
        } else {
            base.join(typed)
        }
    };
    absolute_path(&joined)
}

pub fn resolve_jump(input: &str, base: &Path, home: &Path) -> Result<JumpResult, String> {
    let path = expand_input(input, base, home)?;
    let md = fs::metadata(&path).map_err(|e| fs_error(&path, &e))?;
    if md.is_dir() {
        Ok(JumpResult {
            directory: path,
            select: None,
        })
    } else {
        let parent = path
            .parent()
            .ok_or_else(|| format!("親フォルダを特定できません: {}", path.display()))?
            .to_path_buf();
        Ok(JumpResult {
            directory: parent,
            select: Some(path),
        })
    }
}

// ---------------------------------------------------------------------------
// Name validation and simple mutations
// ---------------------------------------------------------------------------

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.trim().is_empty() {
        return Err("名前を入力してください".to_owned());
    }
    if name == "." || name == ".." {
        return Err("その名前は使用できません".to_owned());
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err("名前に / や \\ は使用できません".to_owned());
    }
    Ok(())
}

pub fn create_folder(parent: &Path, name: &str) -> Result<PathBuf, String> {
    if archive::is_virtual(parent) {
        return Err("書庫内にフォルダは作成できません".to_owned());
    }
    validate_name(name)?;
    let parent = absolute_path(parent)?;
    let target = parent.join(name);
    if fs::symlink_metadata(&target).is_ok() {
        return Err(format!("同名の項目が既にあります: {name}"));
    }
    fs::create_dir(&target).map_err(|e| fs_error(&target, &e))?;
    Ok(target)
}

pub fn rename_path(source: &Path, new_name: &str, home: &Path) -> Result<PathBuf, String> {
    if archive::is_virtual(source) {
        return Err("書庫内の項目の名前は変更できません".to_owned());
    }
    validate_name(new_name)?;
    let source = absolute_path(source)?;
    if is_protected(&source, home) {
        return Err("ホームディレクトリやその上位フォルダの名前は変更できません".to_owned());
    }
    let parent = source
        .parent()
        .ok_or_else(|| "親フォルダを特定できません".to_owned())?;
    let target = parent.join(new_name);
    if target == source {
        return Ok(target);
    }
    if fs::symlink_metadata(&target).is_ok() {
        let case_only = source
            .file_name()
            .zip(target.file_name())
            .map(|(a, b)| a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase())
            .unwrap_or(false);
        if !case_only {
            return Err(format!("同名の項目が既にあります: {new_name}"));
        }
    }
    fs::rename(&source, &target).map_err(|e| fs_error(&target, &e))?;
    Ok(target)
}

/// Move paths to the OS trash. Returns one result per input path so that a
/// partial failure can still be reported accurately.
pub fn trash_paths(paths: &[PathBuf], home: &Path) -> Vec<(PathBuf, Result<(), String>)> {
    paths
        .iter()
        .map(|path| {
            if archive::is_virtual(path) {
                return (
                    path.clone(),
                    Err("書庫内の項目はゴミ箱へ移動できません".to_owned()),
                );
            }
            if is_protected(path, home) {
                return (
                    path.clone(),
                    Err("ホームディレクトリやその上位フォルダはゴミ箱へ移動できません".to_owned()),
                );
            }
            match trash::delete(path) {
                Ok(()) => (path.clone(), Ok(())),
                Err(e) => (
                    path.clone(),
                    Err(format!("ゴミ箱へ移動できません: {} ({e})", path.display())),
                ),
            }
        })
        .collect()
}

/// Permanently delete paths without using the OS trash. Returns one result
/// per input path so partial failures can still be reported accurately.
pub fn delete_paths(paths: &[PathBuf], home: &Path) -> Vec<(PathBuf, Result<(), String>)> {
    paths
        .iter()
        .map(|path| {
            if archive::is_virtual(path) {
                return (path.clone(), Err("書庫内の項目は削除できません".to_owned()));
            }
            if is_protected(path, home) {
                return (
                    path.clone(),
                    Err("ホームディレクトリやその上位フォルダは削除できません".to_owned()),
                );
            }
            let result = match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_dir() => fs::remove_dir_all(path),
                Ok(_) => fs::remove_file(path),
                Err(err) => Err(err),
            };
            match result {
                Ok(()) => (path.clone(), Ok(())),
                Err(err) => (
                    path.clone(),
                    Err(format!("完全に削除できません: {} ({err})", path.display())),
                ),
            }
        })
        .collect()
}

pub fn open_path(path: &Path) -> Result<(), String> {
    if archive::is_virtual(path) {
        return Err("書庫内の項目は関連付けアプリで開けません".to_owned());
    }
    open::that(path).map_err(|e| format!("既定のアプリで開けません: {} ({e})", path.display()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorPreset {
    VsCode,
    Zed,
}

fn is_executable_file(path: &Path) -> bool {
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

fn find_command_in_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        #[cfg(windows)]
        {
            if Path::new(name).extension().is_some() {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            } else {
                for ext in ["exe", "com"] {
                    let candidate = dir.join(format!("{name}.{ext}"));
                    if is_executable_file(&candidate) {
                        return Some(candidate);
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn first_executable(candidates: Vec<PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find(|path| is_executable_file(path))
}

fn find_vscode_editor() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(target_os = "macos")]
    {
        for base in [
            PathBuf::from("/Applications"),
            home_dir().join("Applications"),
        ] {
            candidates.push(
                base.join("Visual Studio Code.app")
                    .join("Contents/Resources/app/bin/code"),
            );
        }
        candidates.push(PathBuf::from("/usr/local/bin/code"));
        candidates.push(PathBuf::from("/opt/homebrew/bin/code"));
    }
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(
                PathBuf::from(local)
                    .join("Programs")
                    .join("Microsoft VS Code")
                    .join("Code.exe"),
            );
        }
        for variable in ["PROGRAMFILES", "PROGRAMFILES(X86)"] {
            if let Some(base) = std::env::var_os(variable) {
                candidates.push(
                    PathBuf::from(base)
                        .join("Microsoft VS Code")
                        .join("Code.exe"),
                );
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let home = home_dir();
        candidates.extend([
            PathBuf::from("/usr/bin/code"),
            PathBuf::from("/usr/share/code/bin/code"),
            PathBuf::from("/snap/bin/code"),
            PathBuf::from("/var/lib/flatpak/exports/bin/com.visualstudio.code"),
            home.join(".local/share/flatpak/exports/bin/com.visualstudio.code"),
        ]);
    }
    first_executable(candidates).or_else(|| find_command_in_path("code"))
}

fn find_zed_editor() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(target_os = "macos")]
    {
        for base in [
            PathBuf::from("/Applications"),
            home_dir().join("Applications"),
        ] {
            for app in ["Zed.app", "Zed Preview.app", "Zed Nightly.app"] {
                candidates.push(base.join(app).join("Contents/MacOS/cli"));
            }
        }
        candidates.push(PathBuf::from("/usr/local/bin/zed"));
        candidates.push(PathBuf::from("/opt/homebrew/bin/zed"));
    }
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let root = PathBuf::from(local);
            candidates.push(root.join("Programs").join("Zed").join("Zed.exe"));
            candidates.push(root.join("Programs").join("Zed").join("zed.exe"));
            candidates.push(root.join("Zed").join("Zed.exe"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        let home = home_dir();
        candidates.extend([
            PathBuf::from("/usr/bin/zed"),
            PathBuf::from("/usr/local/bin/zed"),
            PathBuf::from("/opt/zed/zed"),
            PathBuf::from("/var/lib/flatpak/exports/bin/dev.zed.Zed"),
            home.join(".local/bin/zed"),
            home.join(".local/share/flatpak/exports/bin/dev.zed.Zed"),
        ]);
    }
    first_executable(candidates).or_else(|| find_command_in_path("zed"))
}

pub fn find_editor_preset(preset: EditorPreset) -> Option<PathBuf> {
    match preset {
        EditorPreset::VsCode => find_vscode_editor(),
        EditorPreset::Zed => find_zed_editor(),
    }
}

fn expand_editor_input(input: &str) -> String {
    let mut text = input.trim();
    if text.len() >= 2 {
        let bytes = text.as_bytes();
        let quoted = (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'');
        if quoted {
            text = text[1..text.len() - 1].trim();
        }
    }
    if text == "~" {
        return home_dir().to_string_lossy().into_owned();
    }
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        return home_dir().join(rest).to_string_lossy().into_owned();
    }
    text.to_owned()
}

fn looks_like_path(text: &str) -> bool {
    #[cfg(windows)]
    let mut path_like = text.contains('/') || text.contains('\\') || text.starts_with('.');
    #[cfg(not(windows))]
    let path_like = text.contains('/') || text.contains('\\') || text.starts_with('.');
    #[cfg(windows)]
    {
        path_like |= text.contains(':');
    }
    path_like
}

fn is_macos_app_bundle(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        path.is_dir()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

/// Normalize and validate an editor setting. An empty input selects the
/// internal editor. A bare command name is resolved through `PATH`; a path
/// must be an absolute executable or a macOS `.app` bundle.
pub fn resolve_editor_setting(input: &str) -> Result<String, String> {
    let expanded = expand_editor_input(input);
    if expanded.is_empty() {
        return Ok(String::new());
    }
    if is_macos_app_bundle(Path::new(&expanded)) {
        return Ok(expanded);
    }
    if looks_like_path(&expanded) {
        let path = Path::new(&expanded);
        if !path.is_absolute() {
            return Err(format!("フルパスで指定してください: {expanded}"));
        }
        if !path.exists() {
            return Err(format!("外部エディタが見つかりません: {expanded}"));
        }
        if path.is_dir() {
            return Err(format!(
                "フォルダは指定できません（macOS では .app を指定できます）: {expanded}"
            ));
        }
        if !is_executable_file(path) {
            return Err(format!("実行できるファイルではありません: {expanded}"));
        }
        return Ok(expanded);
    }
    if let Some(found) = find_command_in_path(&expanded) {
        return Ok(found.to_string_lossy().into_owned());
    }
    Err(format!("コマンドが見つかりません: {expanded}"))
}

/// Launch an external editor for `path` without blocking the UI. The child is
/// waited on in a detached thread so long-running editors do not leave zombies.
pub fn open_external_editor(editor: &str, path: &Path) -> Result<(), String> {
    if archive::is_virtual(path) {
        return Err("書庫内の項目は外部エディタで開けません".to_owned());
    }
    let editor = resolve_editor_setting(editor)?;
    if editor.is_empty() {
        return Err("外部エディタが設定されていません".to_owned());
    }
    if !path.exists() {
        return Err(format!("ファイルが見つかりません: {}", path.display()));
    }
    #[cfg(target_os = "macos")]
    if is_macos_app_bundle(Path::new(&editor)) {
        let mut child = Command::new("/usr/bin/open")
            .arg("-a")
            .arg(&editor)
            .arg(path)
            .spawn()
            .map_err(|err| format!("外部エディタを起動できません: {editor} ({err})"))?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return Ok(());
    }
    let mut child = Command::new(&editor)
        .arg(path)
        .spawn()
        .map_err(|err| format!("外部エディタを起動できません: {editor} ({err})"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub fn reveal_path(path: &Path) -> Result<(), String> {
    if archive::is_virtual(path) {
        return Err("書庫内の項目はファイルマネージャーで表示できません".to_owned());
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Finder で表示できません: {e}"))
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg("/select,")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("エクスプローラーで表示できません: {e}"))
    }
    #[cfg(target_os = "linux")]
    {
        let parent = path.parent().unwrap_or(path);
        Command::new("xdg-open")
            .arg(parent)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("ファイルマネージャーで開けません: {e}"))
    }
}

// ---------------------------------------------------------------------------
// Transfer planning
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferOp {
    Copy,
    Move,
}

impl TransferOp {
    pub fn verb(self) -> &'static str {
        match self {
            TransferOp::Copy => "コピー",
            TransferOp::Move => "移動",
        }
    }

    pub fn gerund(self) -> &'static str {
        match self {
            TransferOp::Copy => "コピー中",
            TransferOp::Move => "移動中",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct TransferCheck {
    pub conflicts: Vec<String>,
    pub effective: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferPhase {
    Scanning,
    Working,
}

#[derive(Clone, Debug)]
pub struct TransferProgress {
    pub phase: TransferPhase,
    pub current: String,
    pub items_done: usize,
    pub items_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

#[derive(Clone, Debug, Default)]
pub struct TransferSummary {
    pub completed: usize,
    pub skipped: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum TransferOutcome {
    Done(TransferSummary),
    Cancelled(TransferSummary),
}

#[derive(Clone, Debug)]
struct PlanItem {
    source: PathBuf,
    target: PathBuf,
    target_exists: bool,
    noop: bool,
    skip: bool,
}

#[derive(Clone, Debug)]
struct TransferPlan {
    op: TransferOp,
    dest_dir: PathBuf,
    items: Vec<PlanItem>,
    skipped: Vec<String>,
}

impl TransferPlan {
    fn conflicts(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|i| !i.noop && !i.skip && i.target_exists)
            .map(|i| display_name(&i.target))
            .collect()
    }
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Choose a non-existing name like "report (コピー).txt" / "report (コピー 2).txt".
fn unique_copy_target(source: &Path, dest_dir: &Path) -> PathBuf {
    let name = display_name(source);
    let path = Path::new(&name);
    let is_dir = fs::symlink_metadata(source)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false);
    let (stem, ext) = if is_dir {
        (name.clone(), String::new())
    } else {
        (
            path.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| name.clone()),
            path.extension()
                .map(|s| format!(".{}", s.to_string_lossy()))
                .unwrap_or_default(),
        )
    };
    let mut candidate = dest_dir.join(format!("{stem} (コピー){ext}"));
    let mut n = 2u32;
    while path_exists(&candidate) {
        candidate = dest_dir.join(format!("{stem} (コピー {n}){ext}"));
        n += 1;
    }
    candidate
}

fn check_self_copy(source: &Path, dest_dir_canon: &Path) -> Result<(), String> {
    let is_dir = fs::symlink_metadata(source)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false);
    if !is_dir {
        return Ok(());
    }
    let source_canon = canonical_or_self(source);
    if dest_dir_canon == source_canon || dest_dir_canon.starts_with(&source_canon) {
        return Err(format!(
            "フォルダを自分自身の中へコピーまたは移動することはできません: {}",
            source.display()
        ));
    }
    Ok(())
}

/// Build the target list without modifying anything. When `skip_conflicts` is
/// true, existing targets are marked as skipped instead of overwritten.
fn build_plan(
    op: TransferOp,
    sources: &[PathBuf],
    dest_dir: &Path,
    skip_conflicts: bool,
) -> Result<TransferPlan, String> {
    if sources.is_empty() {
        return Err("対象の項目がありません".to_owned());
    }
    if archive::is_virtual(dest_dir) {
        return Err("書庫内へはコピーまたは移動できません".to_owned());
    }
    let dest_dir = absolute_path(dest_dir)?;
    let dest_md = fs::metadata(&dest_dir).map_err(|e| fs_error(&dest_dir, &e))?;
    if !dest_md.is_dir() {
        return Err(format!(
            "コピー先がフォルダではありません: {}",
            dest_dir.display()
        ));
    }
    let dest_canon = canonical_or_self(&dest_dir);

    let mut seen_sources = HashSet::new();
    let mut seen_targets = HashSet::new();
    let mut items = Vec::new();
    let mut skipped = Vec::new();

    for raw_source in sources {
        if archive::is_virtual(raw_source) {
            return Err("書庫内の項目はコピーまたは移動できません".to_owned());
        }
        let source = absolute_path(raw_source)?;
        if !seen_sources.insert(source.clone()) {
            continue;
        }
        let smd = fs::symlink_metadata(&source).map_err(|e| fs_error(&source, &e))?;
        let source_is_dir = smd.file_type().is_dir();
        let file_name = source
            .file_name()
            .ok_or_else(|| format!("この項目は移動できません: {}", source.display()))?
            .to_os_string();
        check_self_copy(&source, &dest_canon)?;

        let source_parent_canon =
            canonical_or_self(source.parent().unwrap_or_else(|| Path::new("")));
        let same_parent = source_parent_canon == dest_canon;
        let same_name = same_parent && source.file_name() == Some(file_name.as_os_str());

        let target = if op == TransferOp::Copy && same_name {
            unique_copy_target(&source, &dest_dir)
        } else {
            dest_dir.join(&file_name)
        };

        if !seen_targets.insert(target.clone()) {
            return Err(format!(
                "同じ名前の項目が複数含まれています: {}",
                display_name(&target)
            ));
        }

        // Moving a directory into the directory that already contains it is a no-op.
        let noop = op == TransferOp::Move && same_name;
        let target_exists = !noop && path_exists(&target);
        if op == TransferOp::Move && same_name && !source_is_dir {
            // In case a file is referenced through a symlinked parent path.
            let _ = source_is_dir;
        }

        let mut skip = false;
        if target_exists && skip_conflicts {
            skip = true;
            skipped.push(display_name(&target));
        }
        items.push(PlanItem {
            source,
            target,
            target_exists,
            noop,
            skip,
        });
    }

    Ok(TransferPlan {
        op,
        dest_dir,
        items,
        skipped,
    })
}

pub fn check_transfer(
    op: TransferOp,
    sources: &[PathBuf],
    dest_dir: &Path,
    home: &Path,
) -> Result<TransferCheck, String> {
    let _ = home; // reserved for future policy checks
    let plan = build_plan(op, sources, dest_dir, false)?;
    let effective = plan.items.iter().filter(|i| !i.noop).count();
    Ok(TransferCheck {
        conflicts: plan.conflicts(),
        effective,
    })
}

#[derive(Clone, Debug)]
enum TaskKind {
    Dir,
    File { size: u64 },
    Symlink { target: PathBuf, is_dir: bool },
}

#[derive(Clone, Debug)]
struct Task {
    source: PathBuf,
    target: PathBuf,
    kind: TaskKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkAction {
    Rename,
    Copy,
    CopyThenDelete,
}

#[derive(Clone, Debug)]
struct WorkItem {
    source: PathBuf,
    target: PathBuf,
    action: WorkAction,
    tasks: Vec<Task>,
}

#[derive(Debug)]
enum Abort {
    Cancelled,
    Failed(String),
}

impl From<std::io::Error> for Abort {
    fn from(value: std::io::Error) -> Self {
        Abort::Failed(value.to_string())
    }
}

fn io_ctx(path: &Path, err: std::io::Error) -> Abort {
    Abort::Failed(fs_error(path, &err))
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), Abort> {
    if cancel.load(AtomicOrdering::Relaxed) {
        Err(Abort::Cancelled)
    } else {
        Ok(())
    }
}

fn plan_tasks(
    source: &Path,
    target: &Path,
    tasks: &mut Vec<Task>,
    cancel: &AtomicBool,
) -> Result<(), Abort> {
    check_cancel(cancel)?;
    let md = fs::symlink_metadata(source).map_err(|e| io_ctx(source, e))?;
    let ft = md.file_type();
    if ft.is_symlink() {
        let link = fs::read_link(source).map_err(|e| io_ctx(source, e))?;
        let is_dir = fs::metadata(source).map(|m| m.is_dir()).unwrap_or(false);
        tasks.push(Task {
            source: source.to_path_buf(),
            target: target.to_path_buf(),
            kind: TaskKind::Symlink {
                target: link,
                is_dir,
            },
        });
    } else if ft.is_dir() {
        tasks.push(Task {
            source: source.to_path_buf(),
            target: target.to_path_buf(),
            kind: TaskKind::Dir,
        });
        let mut children = Vec::new();
        for dent in fs::read_dir(source).map_err(|e| io_ctx(source, e))? {
            let dent = dent.map_err(|e| io_ctx(source, e))?;
            children.push((dent.file_name(), dent.path()));
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path) in children {
            plan_tasks(&path, &target.join(name), tasks, cancel)?;
        }
    } else if ft.is_file() {
        tasks.push(Task {
            source: source.to_path_buf(),
            target: target.to_path_buf(),
            kind: TaskKind::File { size: md.len() },
        });
    } else {
        return Err(Abort::Failed(format!(
            "特殊ファイルはコピーできません: {}",
            source.display()
        )));
    }
    Ok(())
}

fn remove_existing(path: &Path, home: &Path) -> Result<(), Abort> {
    let Ok(md) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if is_protected(path, home) {
        return Err(Abort::Failed(format!(
            "ホームディレクトリやその上位フォルダは上書きできません: {}",
            path.display()
        )));
    }
    let result = if md.file_type().is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    result.map_err(|e| {
        Abort::Failed(format!(
            "既存の項目を置き換えられません: {} ({e})",
            path.display()
        ))
    })
}

fn remove_source_tree(path: &Path) -> Result<(), Abort> {
    let md = fs::symlink_metadata(path).map_err(|e| io_ctx(path, e))?;
    let result = if md.file_type().is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    result.map_err(|e| {
        Abort::Failed(format!(
            "コピーは完了しましたが、元の項目を削除できません: {} ({e})",
            path.display()
        ))
    })
}

struct ProgressEmitter<'a> {
    sink: &'a mut dyn FnMut(TransferProgress),
    last: Instant,
}

impl<'a> ProgressEmitter<'a> {
    fn new(sink: &'a mut dyn FnMut(TransferProgress), now: Instant) -> Self {
        Self { sink, last: now }
    }

    fn emit(&mut self, progress: TransferProgress, force: bool) {
        if force || self.last.elapsed().as_millis() >= PROGRESS_INTERVAL_MS {
            (self.sink)(progress);
            self.last = Instant::now();
        }
    }
}

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn temp_path_for(target: &Path) -> PathBuf {
    let seq = TEMP_SEQUENCE.fetch_add(1, AtomicOrdering::Relaxed);
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    target.with_file_name(format!(
        ".{name}.spearmint-{}-{stamp}-{seq}.part",
        std::process::id()
    ))
}

#[allow(clippy::too_many_arguments)]
fn copy_file_with_progress(
    task_source: &Path,
    task_target: &Path,
    cancel: &AtomicBool,
    bytes_done: &mut u64,
    items_done: &mut usize,
    items_total: usize,
    bytes_total: u64,
    emitter: &mut ProgressEmitter<'_>,
) -> Result<(), Abort> {
    let source_md = fs::metadata(task_source).map_err(|e| io_ctx(task_source, e))?;
    let mut source = File::open(task_source).map_err(|e| io_ctx(task_source, e))?;
    let temp = temp_path_for(task_target);
    let mut target_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| io_ctx(&temp, e))?;

    let mut buffer = vec![0u8; COPY_BUFFER];
    let result: Result<(), Abort> = (|| {
        loop {
            check_cancel(cancel)?;
            let n = source
                .read(&mut buffer)
                .map_err(|e| io_ctx(task_source, e))?;
            if n == 0 {
                break;
            }
            target_file
                .write_all(&buffer[..n])
                .map_err(|e| io_ctx(&temp, e))?;
            *bytes_done += n as u64;
            emitter.emit(
                TransferProgress {
                    phase: TransferPhase::Working,
                    current: display_name(task_target),
                    items_done: *items_done,
                    items_total,
                    bytes_done: *bytes_done,
                    bytes_total,
                },
                false,
            );
        }
        target_file.flush().map_err(|e| io_ctx(&temp, e))?;
        if let Ok(modified) = source_md.modified() {
            let _ = target_file.set_modified(modified);
        }
        let _ = fs::set_permissions(&temp, source_md.permissions());
        drop(target_file);
        fs::rename(&temp, task_target).map_err(|e| {
            let _ = fs::remove_file(&temp);
            Abort::Failed(format!(
                "ファイルを書き込めません: {} ({e})",
                task_target.display()
            ))
        })?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    if result.is_ok() {
        *items_done += 1;
    }
    result
}

fn copy_symlink(
    _task_source: &Path,
    task_target: &Path,
    link_target: &Path,
    _is_dir: bool,
) -> Result<(), Abort> {
    #[cfg(unix)]
    {
        let _ = _is_dir;
        std::os::unix::fs::symlink(link_target, task_target).map_err(|e| {
            Abort::Failed(format!(
                "シンボリックリンクを作成できません: {} ({e})",
                task_target.display()
            ))
        })
    }
    #[cfg(windows)]
    {
        if _is_dir {
            std::os::windows::fs::symlink_dir(link_target, task_target)
        } else {
            std::os::windows::fs::symlink_file(link_target, task_target)
        }
        .map_err(|e| {
            Abort::Failed(format!(
                "シンボリックリンクを作成できません: {} ({e})",
                task_target.display()
            ))
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (link_target, task_target, _is_dir);
        Err(Abort::Failed(
            "この OS ではシンボリックリンクをコピーできません".to_owned(),
        ))
    }
}

fn run_transfer_inner(
    plan: &TransferPlan,
    home: &Path,
    cancel: &AtomicBool,
    sink: &mut dyn FnMut(TransferProgress),
) -> Result<TransferOutcome, Abort> {
    let op = plan.op;
    let effective: Vec<&PlanItem> = plan.items.iter().filter(|i| !i.noop && !i.skip).collect();

    // Build work items. Copy operations and cross-device moves need a full tree
    // scan first; same-device moves are just renames.
    let start = Instant::now();
    let mut emitter = ProgressEmitter::new(sink, start);
    emitter.emit(
        TransferProgress {
            phase: TransferPhase::Scanning,
            current: String::new(),
            items_done: 0,
            items_total: 0,
            bytes_done: 0,
            bytes_total: 0,
        },
        true,
    );

    let mut work: Vec<WorkItem> = Vec::new();
    let mut items_total = 0usize;
    let mut bytes_total = 0u64;
    let mut summary = TransferSummary {
        completed: 0,
        skipped: plan.skipped.clone(),
    };

    for item in &effective {
        let action = match op {
            TransferOp::Copy => WorkAction::Copy,
            TransferOp::Move => {
                if same_filesystem(&item.source, &plan.dest_dir) {
                    WorkAction::Rename
                } else {
                    WorkAction::CopyThenDelete
                }
            }
        };
        let mut tasks = Vec::new();
        match action {
            WorkAction::Rename => {
                items_total += 1;
            }
            WorkAction::Copy | WorkAction::CopyThenDelete => {
                plan_tasks(&item.source, &item.target, &mut tasks, cancel)?;
                for task in &tasks {
                    items_total += 1;
                    if let TaskKind::File { size } = task.kind {
                        bytes_total += size;
                    }
                }
            }
        }
        work.push(WorkItem {
            source: item.source.clone(),
            target: item.target.clone(),
            action,
            tasks,
        });
    }

    if work.is_empty() {
        let done = TransferSummary {
            completed: 0,
            skipped: plan.skipped.clone(),
        };
        return Ok(TransferOutcome::Done(done));
    }

    let mut items_done = 0usize;
    let mut bytes_done = 0u64;

    emitter.emit(
        TransferProgress {
            phase: TransferPhase::Working,
            current: String::new(),
            items_done,
            items_total,
            bytes_done,
            bytes_total,
        },
        true,
    );

    for item in &work {
        check_cancel(cancel)?;

        if item.target_exists_before(plan) {
            remove_existing(&item.target, home)?;
        }

        match item.action {
            WorkAction::Rename => {
                // A no-op (source == target) is excluded from `effective` above.
                fs::rename(&item.source, &item.target).map_err(|e| {
                    Abort::Failed(format!(
                        "移動できません: {} → {} ({e})",
                        item.source.display(),
                        item.target.display()
                    ))
                })?;
                items_done += 1;
                emitter.emit(
                    TransferProgress {
                        phase: TransferPhase::Working,
                        current: display_name(&item.source),
                        items_done,
                        items_total,
                        bytes_done,
                        bytes_total,
                    },
                    true,
                );
            }
            WorkAction::Copy | WorkAction::CopyThenDelete => {
                for task in &item.tasks {
                    check_cancel(cancel)?;
                    match &task.kind {
                        TaskKind::Dir => {
                            fs::create_dir_all(&task.target)
                                .map_err(|e| io_ctx(&task.target, e))?;
                            items_done += 1;
                        }
                        TaskKind::File { size } => {
                            let _ = size;
                            copy_file_with_progress(
                                &task.source,
                                &task.target,
                                cancel,
                                &mut bytes_done,
                                &mut items_done,
                                items_total,
                                bytes_total,
                                &mut emitter,
                            )?;
                        }
                        TaskKind::Symlink { target, is_dir } => {
                            copy_symlink(&task.source, &task.target, target, *is_dir)?;
                            items_done += 1;
                        }
                    }
                    emitter.emit(
                        TransferProgress {
                            phase: TransferPhase::Working,
                            current: display_name(&task.target),
                            items_done,
                            items_total,
                            bytes_done,
                            bytes_total,
                        },
                        false,
                    );
                }
                if item.action == WorkAction::CopyThenDelete {
                    check_cancel(cancel)?;
                    remove_source_tree(&item.source)?;
                }
            }
        }
        summary.completed += 1;
    }

    emitter.emit(
        TransferProgress {
            phase: TransferPhase::Working,
            current: String::new(),
            items_done: items_total,
            items_total,
            bytes_done: bytes_total.max(bytes_done),
            bytes_total: bytes_total.max(bytes_done),
        },
        true,
    );

    // Refresh skipped list to reflect actual plan.
    summary.skipped = plan.skipped.clone();
    Ok(TransferOutcome::Done(summary))
}

impl WorkItem {
    fn target_exists_before(&self, plan: &TransferPlan) -> bool {
        plan.items
            .iter()
            .any(|p| p.target == self.target && p.target_exists)
    }
}

/// Perform a copy or move. `skip_conflicts` means "leave existing targets
/// alone"; otherwise existing targets are replaced. Cancellation leaves any
/// already completed items in place.
pub fn transfer(
    op: TransferOp,
    sources: &[PathBuf],
    dest_dir: &Path,
    home: &Path,
    skip_conflicts: bool,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(TransferProgress) + Send,
) -> Result<TransferOutcome, String> {
    let plan = build_plan(op, sources, dest_dir, skip_conflicts)?;

    let mut sink = |p: TransferProgress| on_progress(p);
    match run_transfer_inner(&plan, home, &cancel, &mut sink) {
        Ok(outcome) => Ok(outcome),
        Err(Abort::Cancelled) => {
            // Rebuild a conservative summary: items listed as skipped are known.
            Ok(TransferOutcome::Cancelled(TransferSummary {
                completed: 0,
                skipped: plan.skipped,
            }))
        }
        Err(Abort::Failed(message)) => Err(message),
    }
}

// ---------------------------------------------------------------------------
// Preview and editing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct TextPreview {
    pub text: String,
    pub encoding: &'static str,
    pub truncated: bool,
    pub size: u64,
    pub replaced: bool,
}

#[derive(Clone, Debug)]
pub struct BinaryPreview {
    pub bytes: Vec<u8>,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct BinaryChunk {
    pub bytes: Vec<u8>,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct ImagePreview {
    pub width: u32,
    pub height: u32,
    /// RGBA pixels, row-major, straight (un-premultiplied) alpha.
    pub pixels: Vec<u8>,
    pub size: u64,
    pub format: String,
    pub exif: ImageExif,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImageExif {
    pub fields: Vec<ExifField>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExifField {
    pub label: &'static str,
    pub value: String,
}

#[derive(Clone, Debug)]
pub enum Preview {
    Text(TextPreview),
    Binary(BinaryPreview),
    Image(ImagePreview),
    Video(crate::video::VideoInfo),
    Pdf(PdfPreview),
}

fn read_prefix(path: &Path, limit: usize) -> Result<(Vec<u8>, bool), String> {
    let file = File::open(path).map_err(|e| fs_error(path, &e))?;
    let mut buf = Vec::new();
    file.take((limit + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| fs_error(path, &e))?;
    let truncated = buf.len() > limit;
    buf.truncate(limit);
    Ok((buf, truncated))
}

fn classify_binary(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(8192)];
    if sample.contains(&0) {
        return true;
    }
    if sample.is_empty() {
        return false;
    }
    let suspicious = sample
        .iter()
        .filter(|&&b| b < 0x09 || (b > 0x0d && b < 0x20) || b == 0x7f)
        .count();
    suspicious * 10 > sample.len()
}

fn decode_with_encoding(bytes: &[u8], truncated: bool) -> (String, &'static str, bool) {
    // Try UTF-8, allowing a truncated final code point.
    let variants: Vec<&[u8]> = if truncated {
        (0..=3)
            .filter_map(|cut| bytes.len().checked_sub(cut).map(|n| &bytes[..n]))
            .collect()
    } else {
        vec![bytes]
    };
    for variant in &variants {
        if let Ok(text) = std::str::from_utf8(variant) {
            let text = text.strip_prefix('\u{feff}').unwrap_or(text);
            return (text.to_owned(), "UTF-8", false);
        }
    }
    for variant in &variants {
        if let Some(text) = SHIFT_JIS.decode_without_bom_handling_and_without_replacement(variant) {
            return (text.into_owned(), "Shift_JIS", false);
        }
    }
    for variant in &variants {
        if let Some(text) = EUC_JP.decode_without_bom_handling_and_without_replacement(variant) {
            return (text.into_owned(), "EUC-JP", false);
        }
    }
    (String::from_utf8_lossy(bytes).into_owned(), "UTF-8", true)
}

/// True for file names whose extension the built-in viewer decodes as an image.
pub fn is_image_name(name: &str) -> bool {
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "jfif"
            | "gif"
            | "webp"
            | "bmp"
            | "ico"
            | "tif"
            | "tiff"
            | "tga"
            | "pnm"
            | "ppm"
            | "pgm"
            | "pbm"
    )
}

/// True for file names the built-in viewer opens as video.
pub fn is_video_name(name: &str) -> bool {
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "mp4"
            | "m4v"
            | "mov"
            | "mkv"
            | "webm"
            | "avi"
            | "wmv"
            | "flv"
            | "mpg"
            | "mpeg"
            | "m2v"
            | "ts"
            | "m2ts"
            | "mts"
            | "ogv"
            | "3gp"
            | "3g2"
            | "asf"
            | "rm"
            | "rmvb"
            | "vob"
    )
}

/// True for file names the built-in viewer renders as a PDF document.
pub fn is_pdf_name(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("pdf"))
}

fn preview_text_or_binary(bytes: Vec<u8>, truncated: bool, size: u64) -> Preview {
    if classify_binary(&bytes) {
        let sample = bytes[..bytes.len().min(BINARY_PREVIEW_LIMIT)].to_vec();
        Preview::Binary(BinaryPreview {
            bytes: sample,
            size,
        })
    } else {
        let (text, encoding, replaced) = decode_with_encoding(&bytes, truncated);
        Preview::Text(TextPreview {
            text,
            encoding,
            truncated,
            size,
            replaced,
        })
    }
}

fn decode_image_dynamic(bytes: &[u8], size: u64) -> Result<(image::DynamicImage, String), String> {
    if size > IMAGE_MAX_BYTES {
        return Err(format!(
            "画像が大きすぎます（上限 {} MiB）",
            IMAGE_MAX_BYTES / 1024 / 1024
        ));
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(IMAGE_MAX_SIDE);
    limits.max_image_height = Some(IMAGE_MAX_SIDE);
    limits.max_alloc = Some(IMAGE_MAX_ALLOC);
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("画像を読み込めません: {e}"))?;
    reader.limits(limits);
    let format = reader
        .format()
        .map(|format| format!("{format:?}").to_ascii_uppercase())
        .unwrap_or_else(|| "IMAGE".to_owned());
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("画像を読み込めません: {e}"))?;
    use image::ImageDecoder as _;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = image::DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("画像を読み込めません: {e}"))?;
    image.apply_orientation(orientation);
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return Err("画像のサイズが不正です".to_owned());
    }
    if width > IMAGE_MAX_SIDE || height > IMAGE_MAX_SIDE {
        return Err(format!(
            "画像が大きすぎます（上限 {IMAGE_MAX_SIDE} × {IMAGE_MAX_SIDE}）"
        ));
    }
    if width as u64 * height as u64 > IMAGE_MAX_PIXELS {
        return Err("画像の画素数が多すぎます".to_owned());
    }
    Ok((image, format))
}

const EXIF_FIELDS: &[(exif::Tag, &str)] = &[
    (exif::Tag::DateTimeOriginal, "撮影日時"),
    (exif::Tag::DateTimeDigitized, "デジタル化日時"),
    (exif::Tag::DateTime, "ファイル日時"),
    (exif::Tag::ImageDescription, "説明"),
    (exif::Tag::Make, "メーカー"),
    (exif::Tag::Model, "モデル"),
    (exif::Tag::LensMake, "レンズメーカー"),
    (exif::Tag::LensModel, "レンズ"),
    (exif::Tag::FocalLength, "焦点距離"),
    (exif::Tag::FocalLengthIn35mmFilm, "35mm換算"),
    (exif::Tag::ExposureTime, "露出時間"),
    (exif::Tag::FNumber, "F値"),
    (exif::Tag::PhotographicSensitivity, "ISO感度"),
    (exif::Tag::ExposureBiasValue, "露出補正"),
    (exif::Tag::ExposureProgram, "露出プログラム"),
    (exif::Tag::ExposureMode, "露出モード"),
    (exif::Tag::MeteringMode, "測光方式"),
    (exif::Tag::Flash, "フラッシュ"),
    (exif::Tag::WhiteBalance, "ホワイトバランス"),
    (exif::Tag::LightSource, "光源"),
    (exif::Tag::SceneCaptureType, "撮影シーン"),
    (exif::Tag::DigitalZoomRatio, "デジタルズーム"),
    (exif::Tag::Software, "ソフトウェア"),
    (exif::Tag::Artist, "作者"),
    (exif::Tag::Copyright, "著作権"),
    (exif::Tag::CameraOwnerName, "カメラ所有者"),
    (exif::Tag::BodySerialNumber, "ボディシリアル"),
    (exif::Tag::LensSerialNumber, "レンズシリアル"),
    (exif::Tag::ColorSpace, "色空間"),
    (exif::Tag::GPSLatitude, "緯度"),
    (exif::Tag::GPSLongitude, "経度"),
    (exif::Tag::GPSAltitude, "高度"),
    (exif::Tag::GPSDateStamp, "GPS日付"),
    (exif::Tag::GPSTimeStamp, "GPS時刻"),
];

fn exif_text(raw: &str) -> String {
    let Some(inner) = raw
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
    else {
        return raw.to_owned();
    };
    let hex = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    };
    let mut bytes = Vec::with_capacity(inner.len());
    let mut iter = inner.bytes();
    while let Some(byte) = iter.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        match iter.next() {
            Some(b'\\') => bytes.push(b'\\'),
            Some(b'"') => bytes.push(b'"'),
            Some(b'x') => {
                let high = iter.next().and_then(hex);
                let low = iter.next().and_then(hex);
                if let (Some(high), Some(low)) = (high, low) {
                    bytes.push(high * 16 + low);
                } else {
                    bytes.extend_from_slice(b"\\x");
                }
            }
            Some(other) => {
                bytes.push(b'\\');
                bytes.push(other);
            }
            None => bytes.push(b'\\'),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn read_image_exif(bytes: &[u8]) -> ImageExif {
    let mut cursor = Cursor::new(bytes);
    let exif = match exif::Reader::new().read_from_container(&mut cursor) {
        Ok(exif) => exif,
        Err(exif::Error::NotFound(_)) | Err(exif::Error::InvalidFormat("Unknown image format")) => {
            return ImageExif::default();
        }
        Err(err) => {
            return ImageExif {
                fields: Vec::new(),
                error: Some(format!("EXIF を読み取れませんでした: {err}")),
            };
        }
    };
    let fields = EXIF_FIELDS
        .iter()
        .filter_map(|&(tag, label)| {
            let field = exif.get_field(tag, exif::In::PRIMARY)?;
            let value = field.display_value().with_unit(&exif).to_string();
            let value = value.trim();
            (!value.is_empty()).then(|| ExifField {
                label,
                value: exif_text(value),
            })
        })
        .collect();
    ImageExif {
        fields,
        error: None,
    }
}

fn decode_image_preview(bytes: &[u8], size: u64) -> Result<Preview, String> {
    let (image, format) = decode_image_dynamic(bytes, size)?;
    let (width, height) = (image.width(), image.height());
    let pixels = image.to_rgba8().into_raw();
    let exif = read_image_exif(bytes);
    Ok(Preview::Image(ImagePreview {
        width,
        height,
        pixels,
        size,
        format,
        exif,
    }))
}

#[derive(Clone, Debug)]
pub struct PdfPagePreview {
    pub page_index: usize,
    pub page_count: usize,
    pub width: usize,
    pub height: usize,
    /// RGBA pixels, row-major, straight (not premultiplied) alpha.
    pub pixels: Vec<u8>,
}

#[derive(Clone)]
pub struct PdfPreview {
    pub page: PdfPagePreview,
    pub file_size: u64,
    /// Raw PDF bytes retained so later pages can be rendered without rereading.
    pub data: Arc<Vec<u8>>,
}

impl std::fmt::Debug for PdfPreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PdfPreview")
            .field("pages", &self.page.page_count)
            .field("page_index", &self.page.page_index)
            .field("width", &self.page.width)
            .field("height", &self.page.height)
            .field("file_size", &self.file_size)
            .finish_non_exhaustive()
    }
}

const PDF_MAX_BYTES: u64 = 64 * 1024 * 1024;
const PDF_RENDER_SCALE: f32 = 2.0;
const PDF_MAX_RENDER_SIDE: f32 = 4096.0;
const PDF_MAX_RENDER_PIXELS: f32 = 16_000_000.0;

fn pdf_page_render_scale(width: f32, height: f32) -> f32 {
    let max_side = width.max(height).max(1.0);
    let pixels = (width.max(1.0) * height.max(1.0)).max(1.0);
    PDF_RENDER_SCALE
        .min(PDF_MAX_RENDER_SIDE / max_side)
        .min((PDF_MAX_RENDER_PIXELS / pixels).sqrt())
}

/// Render one page of an in-memory PDF document to RGBA pixels.
pub fn render_pdf_page(data: Arc<Vec<u8>>, page_index: usize) -> Result<PdfPagePreview, String> {
    let rendered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let pdf = hayro::hayro_syntax::Pdf::new(data)
            .map_err(|err| format!("PDF を読み込めません: {err}"))?;
        let pages = pdf.pages();
        let page_count = pages.len();
        if page_count == 0 {
            return Err("PDF にページがありません".to_owned());
        }
        let page = pages.get(page_index).ok_or_else(|| {
            format!(
                "ページ {} はありません（全 {} ページ）",
                page_index + 1,
                page_count
            )
        })?;
        let (page_width, page_height) = page.render_dimensions();
        if !page_width.is_finite()
            || !page_height.is_finite()
            || page_width <= 0.0
            || page_height <= 0.0
        {
            return Err("PDF のページサイズが不正です".to_owned());
        }
        let scale = pdf_page_render_scale(page_width, page_height);
        if !scale.is_finite() || scale <= 0.0 {
            return Err("PDF のページサイズが大きすぎます".to_owned());
        }
        let cache = hayro::RenderCache::new();
        let interpreter_settings = hayro::hayro_interpret::InterpreterSettings::default();
        let render_settings = hayro::RenderSettings::default();
        let pixmap_settings = hayro::PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: hayro::vello_cpu::color::palette::css::WHITE,
        };
        let pixmap = hayro::render(
            page,
            &cache,
            &interpreter_settings,
            &render_settings,
            &pixmap_settings,
        );
        let width = usize::from(pixmap.width());
        let height = usize::from(pixmap.height());
        if width == 0 || height == 0 {
            return Err("PDF のページが空です".to_owned());
        }
        let pixels = pixmap.take_rgba8(hayro::vello_cpu::peniko::ImageAlphaType::Alpha);
        if pixels.len() != width.saturating_mul(height).saturating_mul(4) {
            return Err("PDF の描画結果が不正です".to_owned());
        }
        Ok(PdfPagePreview {
            page_index,
            page_count,
            width,
            height,
            pixels,
        })
    }));
    rendered.unwrap_or_else(|_| Err("PDF の描画中にエラーが発生しました".to_owned()))
}

/// Searchable text extracted from one PDF page.
///
/// `bounds` has one entry per Unicode scalar in `text`; synthetic spaces and
/// line breaks have no bounds. Coordinates are top-left-origin page points at
/// 1x, matching `width` and `height`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PdfTextPage {
    pub text: String,
    pub bounds: Vec<Option<[f32; 4]>>,
    pub width: f32,
    pub height: f32,
}

struct ExtractedGlyph {
    text: String,
    bounds: Option<[f32; 4]>,
    origin: [f32; 2],
    height: f32,
    vertical: bool,
}

#[derive(Hash, PartialEq, Eq)]
struct GlyphKey {
    transform: [u64; 6],
    text: String,
}

#[derive(Default)]
struct PdfTextExtractor {
    glyphs: Vec<ExtractedGlyph>,
    seen: HashSet<GlyphKey>,
}

impl hayro::hayro_interpret::Device<'_> for PdfTextExtractor {
    fn draw_path(
        &mut self,
        _: &hayro::kurbo::BezPath,
        _: hayro::hayro_interpret::DrawProps<'_>,
        _: &hayro::hayro_interpret::DrawMode,
    ) {
    }

    fn push_clip_path(&mut self, _: &hayro::hayro_interpret::ClipPath) {}

    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<hayro::hayro_interpret::SoftMask<'_>>,
        _: hayro::hayro_interpret::BlendMode,
        _: bool,
        _: bool,
    ) {
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &hayro::hayro_interpret::font::GlyphRun<'_, '_>,
        props: hayro::hayro_interpret::DrawProps<'_>,
        _: &hayro::hayro_interpret::DrawMode,
    ) {
        use hayro::hayro_interpret::font::Glyph;
        use hayro::hayro_interpret::hayro_cmap::WritingMode;
        use hayro::kurbo::{Point, Shape as _};

        let vertical = glyph_run.writing_mode() == WritingMode::Vertical;
        for glyph in glyph_run.glyphs() {
            let Some(unicode) = glyph.as_unicode() else {
                continue;
            };
            let text = match unicode {
                hayro::hayro_interpret::hayro_cmap::BfString::Char(ch) => ch.to_string(),
                hayro::hayro_interpret::hayro_cmap::BfString::String(text) => text,
            };
            if text.is_empty() {
                continue;
            }
            let transform = props.transform * glyph.transform();
            let [a, b, c, d, e, f] = transform.as_coeffs();
            let key = GlyphKey {
                transform: [
                    a.to_bits(),
                    b.to_bits(),
                    c.to_bits(),
                    d.to_bits(),
                    e.to_bits(),
                    f.to_bits(),
                ],
                text: text.clone(),
            };
            if !self.seen.insert(key) {
                continue;
            }
            let bounds = match &**glyph {
                Glyph::Outline(outline) => {
                    let path = outline.outline();
                    let bbox = path.bounding_box();
                    if bbox.width() > 0.0 && bbox.height() > 0.0 {
                        let rect = transform.transform_rect_bbox(bbox);
                        (rect.width() > 0.0
                            && rect.height() > 0.0
                            && rect.x0.is_finite()
                            && rect.y0.is_finite()
                            && rect.x1.is_finite()
                            && rect.y1.is_finite())
                        .then_some([
                            rect.x0 as f32,
                            rect.y0 as f32,
                            rect.x1 as f32,
                            rect.y1 as f32,
                        ])
                    } else {
                        None
                    }
                }
                Glyph::Type3(_) => None,
            };
            let origin = transform * Point::ZERO;
            let height = bounds
                .map(|rect| rect[3] - rect[1])
                .filter(|height| *height > 0.0)
                .unwrap_or_else(|| (b * b + d * d).sqrt() as f32 * 1000.0);
            self.glyphs.push(ExtractedGlyph {
                text,
                bounds,
                origin: [origin.x as f32, origin.y as f32],
                height: height.max(1.0),
                vertical,
            });
        }
    }

    fn draw_image(
        &mut self,
        _: hayro::hayro_interpret::Image<'_, '_>,
        _: hayro::hayro_interpret::ImageDrawProps<'_>,
    ) {
    }

    fn pop_clip(&mut self) {}

    fn pop_transparency_group(&mut self) {}
}

fn assemble_pdf_text(glyphs: &[ExtractedGlyph]) -> (String, Vec<Option<[f32; 4]>>) {
    let mut text = String::new();
    let mut bounds = Vec::new();
    let mut previous: Option<&ExtractedGlyph> = None;
    let mut previous_box: Option<[f32; 4]> = None;
    for glyph in glyphs {
        let normalized: String = glyph
            .text
            .chars()
            .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
            .collect();
        let whitespace_only = normalized.chars().all(char::is_whitespace);
        let mut new_line = previous.is_some_and(|previous| previous.vertical != glyph.vertical);
        if let Some(previous) = previous {
            if previous.vertical != glyph.vertical {
                new_line = true;
            } else if glyph.vertical {
                let previous_x = previous
                    .bounds
                    .map(|bounds| (bounds[0] + bounds[2]) / 2.0)
                    .unwrap_or(previous.origin[0]);
                let current_x = glyph
                    .bounds
                    .map(|bounds| (bounds[0] + bounds[2]) / 2.0)
                    .unwrap_or(glyph.origin[0]);
                new_line = (current_x - previous_x).abs() > previous.height.max(glyph.height) * 0.6;
            } else {
                let baseline_change = (glyph.origin[1] - previous.origin[1]).abs();
                new_line = baseline_change > previous.height.max(glyph.height) * 0.55;
            }
        }
        if new_line {
            previous_box = None;
        }
        if !new_line
            && !glyph.vertical
            && !whitespace_only
            && !text.is_empty()
            && !text.ends_with(char::is_whitespace)
        {
            if let (Some(previous_box), Some(glyph_bounds)) = (previous_box, glyph.bounds) {
                let gap = glyph_bounds[0] - previous_box[2];
                let line_height = previous
                    .map_or(glyph.height, |previous| previous.height)
                    .max(glyph.height);
                // Helvetica and other outline fonts have noticeable ink gaps
                // inside a word because glyph boxes exclude side bearings.
                // Real inter-word gaps in the fixture are at least ~0.4 em,
                // while intra-word gaps stay below ~0.22 em.
                if gap > line_height * 0.3 {
                    text.push(' ');
                    bounds.push(None);
                }
            }
        }
        if new_line && !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
            bounds.push(None);
        }
        for ch in normalized.chars() {
            // Repeated glyphs can come from separate fill/stroke passes. Keep
            // one logical copy, without producing doubled spaces for explicit
            // space glyphs adjacent to a geometric gap.
            if ch == ' ' && (text.ends_with(' ') || text.ends_with('\n')) {
                continue;
            }
            text.push(ch);
            bounds.push(glyph.bounds);
        }
        if !whitespace_only {
            previous_box = glyph.bounds;
        }
        previous = Some(glyph);
    }
    (text, bounds)
}

/// Extract text and top-left-origin glyph bounds for every page.
pub fn extract_pdf_text(data: Arc<Vec<u8>>) -> Result<Vec<PdfTextPage>, String> {
    let extracted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        use hayro::hayro_interpret::{
            interpret_page, Context, InterpreterCache, InterpreterSettings, TransformExt,
        };
        use hayro::kurbo::Rect;

        let pdf = hayro::hayro_syntax::Pdf::new(data)
            .map_err(|err| format!("PDF を読み込めません: {err}"))?;
        let pages = pdf.pages();
        let cache = InterpreterCache::new();
        let settings = InterpreterSettings::default();
        let mut extracted = Vec::with_capacity(pages.len());
        for page in pages.iter() {
            let (width, height) = page.render_dimensions();
            let mut context = Context::new(
                page.initial_transform(true).to_kurbo(),
                Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
                &cache,
                pdf.xref(),
                settings.clone(),
            );
            let mut device = PdfTextExtractor::default();
            interpret_page(page, &mut context, &mut device);
            let (text, bounds) = assemble_pdf_text(&device.glyphs);
            extracted.push(PdfTextPage {
                text,
                bounds,
                width,
                height,
            });
        }
        Ok(extracted)
    }));
    extracted.unwrap_or_else(|_| Err("PDF の文字抽出中にエラーが発生しました".to_owned()))
}

fn preview_pdf(bytes: Vec<u8>, size: u64) -> Result<Preview, String> {
    let data = Arc::new(bytes);
    let page = render_pdf_page(data.clone(), 0)?;
    Ok(Preview::Pdf(PdfPreview {
        page,
        file_size: size,
        data,
    }))
}

pub const THUMBNAIL_MAX_SIDE: u32 = 320;

#[derive(Clone, Debug)]
pub struct ImageThumbnail {
    pub width: u32,
    pub height: u32,
    /// RGBA pixels, row-major, straight alpha, already scaled for the grid.
    pub pixels: Vec<u8>,
}

/// Decode an image file (or image inside an archive) into a small thumbnail.
/// Aspect ratio is preserved and small images are not upscaled.
pub fn decode_image_thumbnail(path: &Path, max_side: u32) -> Result<ImageThumbnail, String> {
    let max_side = max_side.max(1);
    let (bytes, size) = if let Some(location) = archive::decode_virtual(path) {
        let chunk = archive::read_entry(&location, IMAGE_MAX_BYTES as usize)?;
        if chunk.truncated || chunk.size > IMAGE_MAX_BYTES {
            return Err(format!(
                "画像が大きすぎます（上限 {} MiB）",
                IMAGE_MAX_BYTES / 1024 / 1024
            ));
        }
        (chunk.data, chunk.size)
    } else {
        let metadata = fs::metadata(path).map_err(|err| fs_error(path, &err))?;
        if metadata.is_dir() {
            return Err("フォルダは画像として読み込めません".to_owned());
        }
        if !metadata.is_file() {
            return Err("通常のファイルではありません".to_owned());
        }
        let size = metadata.len();
        if size > IMAGE_MAX_BYTES {
            return Err(format!(
                "画像が大きすぎます（上限 {} MiB）",
                IMAGE_MAX_BYTES / 1024 / 1024
            ));
        }
        let bytes = fs::read(path).map_err(|err| fs_error(path, &err))?;
        (bytes, size)
    };
    let (image, _format) = decode_image_dynamic(&bytes, size)?;
    let thumbnail = if image.width() > max_side || image.height() > max_side {
        image.thumbnail(max_side, max_side)
    } else {
        image
    };
    let rgba = thumbnail.into_rgba8();
    Ok(ImageThumbnail {
        width: rgba.width(),
        height: rgba.height(),
        pixels: rgba.into_raw(),
    })
}

fn preview_virtual(location: &archive::VirtualLocation) -> Result<Preview, String> {
    if location.inner.is_empty() {
        return Err("書庫のルートは閲覧できません".to_owned());
    }
    let name = location
        .inner
        .last()
        .map(String::as_str)
        .unwrap_or_default();
    if is_video_name(name) {
        return Err("書庫内の動画は再生できません。書庫を展開してから開いてください".to_owned());
    }
    if is_pdf_name(name) {
        let chunk = archive::read_entry(location, PDF_MAX_BYTES as usize)?;
        if chunk.truncated || chunk.size > PDF_MAX_BYTES {
            return Err(format!(
                "PDF が大きすぎます（上限 {} MiB）",
                PDF_MAX_BYTES / 1024 / 1024
            ));
        }
        return preview_pdf(chunk.data, chunk.size);
    }
    if is_image_name(name) {
        let chunk = archive::read_entry(location, IMAGE_MAX_BYTES as usize)?;
        if chunk.truncated || chunk.size > IMAGE_MAX_BYTES {
            return Err(format!(
                "画像が大きすぎます（上限 {} MiB）",
                IMAGE_MAX_BYTES / 1024 / 1024
            ));
        }
        decode_image_preview(&chunk.data, chunk.size)
    } else {
        let chunk = archive::read_entry(location, TEXT_PREVIEW_LIMIT)?;
        Ok(preview_text_or_binary(
            chunk.data,
            chunk.truncated,
            chunk.size,
        ))
    }
}

pub fn preview_file(path: &Path) -> Result<Preview, String> {
    if let Some(location) = archive::decode_virtual(path) {
        return preview_virtual(&location);
    }
    let md = fs::metadata(path).map_err(|e| fs_error(path, &e))?;
    if md.is_dir() {
        return Err("フォルダは閲覧できません".to_owned());
    }
    if !md.is_file() {
        return Err("通常のファイルではありません".to_owned());
    }

    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if is_image_name(&name) {
        if md.len() > IMAGE_MAX_BYTES {
            return Err(format!(
                "画像が大きすぎます（上限 {} MiB）",
                IMAGE_MAX_BYTES / 1024 / 1024
            ));
        }
        let bytes = fs::read(path).map_err(|e| fs_error(path, &e))?;
        return decode_image_preview(&bytes, md.len());
    }
    if is_video_name(&name) {
        return crate::video::probe(path).map(Preview::Video);
    }
    if is_pdf_name(&name) {
        if md.len() > PDF_MAX_BYTES {
            return Err(format!(
                "PDF が大きすぎます（上限 {} MiB）",
                PDF_MAX_BYTES / 1024 / 1024
            ));
        }
        let bytes = fs::read(path).map_err(|e| fs_error(path, &e))?;
        return preview_pdf(bytes, md.len());
    }

    let (bytes, truncated) = read_prefix(path, TEXT_PREVIEW_LIMIT)?;
    Ok(preview_text_or_binary(bytes, truncated, md.len()))
}

/// Read another binary range for the viewer. `offset` is the number of bytes
/// already loaded; the returned `size` is the current full size.
pub fn read_binary_chunk(
    path: &Path,
    offset: u64,
    max_bytes: usize,
) -> Result<BinaryChunk, String> {
    if let Some(location) = archive::decode_virtual(path) {
        let chunk = archive::read_entry_range(&location, offset, max_bytes)?;
        return Ok(BinaryChunk {
            bytes: chunk.data,
            size: chunk.size,
        });
    }
    let metadata = fs::metadata(path).map_err(|e| fs_error(path, &e))?;
    if metadata.is_dir() {
        return Err("フォルダは閲覧できません".to_owned());
    }
    if !metadata.is_file() {
        return Err("通常のファイルではありません".to_owned());
    }
    let mut file = File::open(path).map_err(|e| fs_error(path, &e))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| fs_error(path, &e))?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| fs_error(path, &e))?;
    Ok(BinaryChunk {
        bytes,
        size: metadata.len(),
    })
}

const BINARY_SEARCH_CHUNK: usize = 512 * 1024;

fn find_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    if needle_lower.is_empty() || haystack.len() < needle_lower.len() {
        return None;
    }
    haystack.windows(needle_lower.len()).position(|window| {
        window
            .iter()
            .zip(needle_lower)
            .all(|(byte, wanted)| byte.to_ascii_lowercase() == *wanted)
    })
}

fn search_binary_range(
    path: &Path,
    needle_lower: &[u8],
    start: u64,
    end: u64,
    last: bool,
) -> Result<Option<u64>, String> {
    if start >= end || needle_lower.is_empty() {
        return Ok(None);
    }
    let needle_len = needle_lower.len();
    let mut position = start;
    let mut carry: Vec<u8> = Vec::new();
    let mut found = None;
    while position < end {
        let take = (end - position).min(BINARY_SEARCH_CHUNK as u64) as usize;
        let chunk = read_binary_chunk(path, position, take)?;
        if chunk.bytes.is_empty() {
            break;
        }
        let chunk_len = chunk.bytes.len();
        let mut buffer = Vec::with_capacity(carry.len() + chunk_len);
        buffer.extend_from_slice(&carry);
        buffer.extend_from_slice(&chunk.bytes);
        let buffer_start = position.saturating_sub(carry.len() as u64);
        let mut cursor = 0usize;
        while let Some(relative) = find_ascii_ci(&buffer[cursor..], needle_lower) {
            let match_start = cursor + relative;
            let absolute = buffer_start + match_start as u64;
            let absolute_end = absolute.saturating_add(needle_len as u64);
            // Matches ending at or before `position` were already considered
            // in the previous chunk (whose buffer also ended at position).
            if absolute >= start && absolute_end <= end && absolute_end > position {
                if !last {
                    return Ok(Some(absolute));
                }
                found = Some(absolute);
            }
            cursor = match_start + 1;
        }
        position += chunk_len as u64;
        if needle_len > 1 {
            let keep = (needle_len - 1).min(buffer.len());
            carry = buffer[buffer.len() - keep..].to_vec();
        } else {
            carry.clear();
        }
        if chunk_len < take {
            break;
        }
    }
    Ok(found)
}

/// Search for a UTF-8 text pattern in a file (or an archive member).
///
/// ASCII letters are matched case-insensitively. The worker scans the file in
/// 512 KiB windows, including the reader's range support for archive members.
/// `forward` returns the first match at or after `anchor` (wrapping to the
/// beginning), while `false` returns the last match before `anchor` (wrapping
/// to the end). An empty query is rejected by the caller/UI.
pub fn search_binary(
    path: &Path,
    query: &str,
    anchor: u64,
    size: u64,
    forward: bool,
) -> Result<Option<u64>, String> {
    let needle: Vec<u8> = query
        .bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .collect();
    if needle.is_empty() {
        return Err("検索文字列を入力してください".to_owned());
    }
    if size == 0 {
        return Ok(None);
    }
    let anchor = anchor.min(size);
    if forward {
        if let Some(offset) = search_binary_range(path, &needle, anchor, size, false)? {
            return Ok(Some(offset));
        }
        search_binary_range(path, &needle, 0, size, false)
    } else {
        if let Some(offset) = search_binary_range(path, &needle, 0, anchor, true)? {
            return Ok(Some(offset));
        }
        search_binary_range(path, &needle, 0, size, true)
    }
}

pub fn read_text_for_edit(path: &Path) -> Result<String, String> {
    if archive::is_virtual(path) {
        return Err("書庫内のファイルは編集できません".to_owned());
    }
    let md = fs::metadata(path).map_err(|e| fs_error(path, &e))?;
    if !md.is_file() {
        return Err("テキストファイルではありません".to_owned());
    }
    if md.len() > EDIT_LIMIT {
        return Err(format!(
            "大きすぎるため編集できません（上限 {} MiB）",
            EDIT_LIMIT / 1024 / 1024
        ));
    }
    let bytes = fs::read(path).map_err(|e| fs_error(path, &e))?;
    if classify_binary(&bytes) {
        return Err("バイナリファイルは編集できません（Enter / V で閲覧）".to_owned());
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| "UTF-8 のテキストのみ編集できます（閲覧は Enter / V）".to_owned())?;
    Ok(text.trim_end_matches('\u{feff}').to_owned())
}

/// Save text atomically where possible. A symlink is written through rather
/// than replaced by a regular file.
pub fn write_text_atomic(path: &Path, content: &str) -> Result<(), String> {
    if archive::is_virtual(path) {
        return Err("書庫内のファイルには書き込めません".to_owned());
    }
    let symlink_md = fs::symlink_metadata(path).map_err(|e| fs_error(path, &e))?;
    if symlink_md.file_type().is_symlink() {
        return fs::write(path, content).map_err(|e| fs_error(path, &e));
    }
    let temp = temp_path_for(path);
    fs::write(&temp, content).map_err(|e| fs_error(&temp, &e))?;
    let _ = fs::set_permissions(&temp, symlink_md.permissions());
    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&temp);
            Err(fs_error(path, &e))
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "spearmint-test-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    #[test]
    fn natural_sort_orders_numbers() {
        let mut entries = vec![
            Entry {
                name: "file10".into(),
                sort_key: natural_sort_key("file10"),
                path: PathBuf::from("file10"),
                kind: EntryKind::File,
                link_is_dir: false,
                size: Some(1),
                modified: None,
                hidden: false,
                parent_link: false,
            },
            Entry {
                name: "file2".into(),
                sort_key: natural_sort_key("file2"),
                path: PathBuf::from("file2"),
                kind: EntryKind::File,
                link_is_dir: false,
                size: Some(1),
                modified: None,
                hidden: false,
                parent_link: false,
            },
            Entry {
                name: "alpha".into(),
                sort_key: natural_sort_key("Alpha"),
                path: PathBuf::from("alpha"),
                kind: EntryKind::Directory,
                link_is_dir: false,
                size: None,
                modified: None,
                hidden: false,
                parent_link: false,
            },
        ];
        sort_entries(&mut entries, SortSpec::default());
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["alpha", "file2", "file10"]);
    }

    #[test]
    fn preview_decodes_common_image_formats() {
        let root = tmpdir("imagepreview");
        let png = root.join("pixel.png");
        let image = image::RgbaImage::from_pixel(3, 2, image::Rgba([1, 2, 3, 255]));
        image.save(&png).unwrap();
        match preview_file(&png).unwrap() {
            Preview::Image(image) => {
                assert_eq!((image.width, image.height), (3, 2));
                assert_eq!(image.size, fs::metadata(&png).unwrap().len());
                assert_eq!(image.format, "PNG");
                assert_eq!(image.pixels.len(), 24);
                assert_eq!(&image.pixels[..4], &[1, 2, 3, 255]);
                assert!(image.exif.fields.is_empty());
                assert!(image.exif.error.is_none());
            }
            other => panic!("expected image, got {other:?}"),
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn image_preview_reads_exif_fields() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("exif")
            .join("sample.jpg");
        let Preview::Image(image) = preview_file(&path).unwrap() else {
            panic!("expected image");
        };
        assert_eq!((image.width, image.height), (32, 24));
        assert!(image.exif.error.is_none());
        let field = |label: &str| {
            image
                .exif
                .fields
                .iter()
                .find(|field| field.label == label)
                .map(|field| field.value.as_str())
        };
        assert_eq!(field("メーカー"), Some("Spearmint Camera Co."));
        assert_eq!(field("モデル"), Some("Model X1"));
        assert_eq!(field("レンズ"), Some("Test Lens 50mm f/2.8"));
        assert_eq!(field("ISO感度"), Some("200"));
        assert!(field("焦点距離").is_some_and(|value| value.contains("50")));
        assert!(field("F値").is_some_and(|value| value.contains("2.8")));
        assert!(field("露出時間").is_some_and(|value| value.contains("1/250")));
        assert!(field("撮影日時").is_some_and(|value| value.contains("2024")));
        assert!(field("緯度").is_some_and(|value| value.contains("35")));
        assert!(field("経度").is_some_and(|value| value.contains("139")));
        assert!(field("高度").is_some_and(|value| value.contains("40")));
        assert!(field("GPS日付").is_some_and(|value| value.contains("2024")));
    }

    #[test]
    fn exif_text_unquotes_ascii_values() {
        assert_eq!(exif_text("Spearmint Camera Co."), "Spearmint Camera Co.");
        assert_eq!(
            exif_text("\"Spearmint Camera Co.\""),
            "Spearmint Camera Co."
        );
        assert_eq!(
            exif_text("\"A \\\"quoted\\\" path\\\\name\""),
            "A \"quoted\" path\\name"
        );
        assert_eq!(exif_text("\"tab\\x09end\""), "tab\tend");
    }

    #[test]
    fn thumbnail_decode_preserves_aspect_and_does_not_upscale() {
        let root = tmpdir("thumbnail");
        let wide = root.join("wide.png");
        let large =
            image::RgbaImage::from_fn(640, 320, |x, _| image::Rgba([(x % 256) as u8, 20, 40, 255]));
        large.save(&wide).unwrap();
        let thumbnail = decode_image_thumbnail(&wide, THUMBNAIL_MAX_SIDE).unwrap();
        assert_eq!((thumbnail.width, thumbnail.height), (320, 160));
        assert_eq!(
            thumbnail.pixels.len(),
            (thumbnail.width * thumbnail.height * 4) as usize
        );

        let small = root.join("small.png");
        image::RgbaImage::from_pixel(3, 2, image::Rgba([1, 2, 3, 255]))
            .save(&small)
            .unwrap();
        let thumbnail = decode_image_thumbnail(&small, THUMBNAIL_MAX_SIDE).unwrap();
        assert_eq!((thumbnail.width, thumbnail.height), (3, 2));
        assert_eq!(&thumbnail.pixels[..4], &[1, 2, 3, 255]);

        assert!(decode_image_thumbnail(&root.join("missing.png"), THUMBNAIL_MAX_SIDE).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn virtual_locations_are_read_only() {
        let archive = PathBuf::from("/tmp/does-not-exist.zip");
        let virtual_file = archive::encode_virtual(&archive, &["inside.txt".into()]);
        assert!(read_text_for_edit(&virtual_file).is_err());
        assert!(write_text_atomic(&virtual_file, "x").is_err());
        assert!(create_folder(&virtual_file, "sub").is_err());
        assert!(rename_path(&virtual_file, "new.txt", &std::env::temp_dir()).is_err());
        assert!(open_path(&virtual_file).is_err());
        assert!(reveal_path(&virtual_file).is_err());
    }

    #[test]
    fn list_dir_reads_entries_and_parent() {
        let root = tmpdir("list");
        write(&root.join("a.txt"), "hello");
        fs::create_dir(root.join("sub")).unwrap();
        write(&root.join(".hidden"), "x");
        let listing = list_dir(&root).unwrap();
        assert_eq!(listing.entries.len(), 3);
        assert!(listing.parent.is_some());
        let rows_all = build_rows(
            &listing.entries,
            listing.parent.as_deref(),
            SortSpec::default(),
            true,
        );
        assert_eq!(rows_all[0].name, "..");
        let rows = build_rows(
            &listing.entries,
            listing.parent.as_deref(),
            SortSpec::default(),
            false,
        );
        assert!(!rows.iter().any(|e| e.name == ".hidden"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn names_are_validated() {
        assert!(validate_name("normal.txt").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("..").is_err());
        assert!(validate_name("a/b").is_err());
    }

    #[test]
    fn expand_tilde_and_relative() {
        let home = absolute_path(&std::env::temp_dir().join("spearmint-expand-home")).unwrap();
        assert_eq!(expand_input("~", &home, &home).unwrap(), home);
        assert_eq!(
            expand_input("~/docs", &home, &home).unwrap(),
            home.join("docs")
        );
        assert_eq!(
            expand_input("docs", &home, &home).unwrap(),
            home.join("docs")
        );
    }

    #[test]
    fn copy_conflict_check_and_skip() {
        let root = tmpdir("copy-conflict");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        write(&src.join("one.txt"), "new");
        write(&dst.join("one.txt"), "old");

        let check = check_transfer(TransferOp::Copy, &[src.join("one.txt")], &dst, &root).unwrap();
        assert_eq!(check.conflicts, vec!["one.txt"]);
        assert_eq!(check.effective, 1);

        let cancel = Arc::new(AtomicBool::new(false));
        let progress_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pc = progress_count.clone();
        let outcome = transfer(
            TransferOp::Copy,
            &[src.join("one.txt")],
            &dst,
            &root,
            true,
            cancel,
            move |_| {
                pc.fetch_add(1, AtomicOrdering::Relaxed);
            },
        )
        .unwrap();
        match outcome {
            TransferOutcome::Done(summary) => assert_eq!(summary.completed, 0),
            _ => panic!("expected done"),
        }
        assert_eq!(fs::read_to_string(dst.join("one.txt")).unwrap(), "old");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_overwrites_and_copies_tree_and_unique_same_dir() {
        let root = tmpdir("copy-tree");
        let src = root.join("src");
        let dst = root.join("dst");
        write(&src.join("folder/a.txt"), "a");
        write(&src.join("folder/deep/b.txt"), "b");
        write(&src.join("top.txt"), "top");
        fs::create_dir_all(&dst).unwrap();
        write(&dst.join("top.txt"), "old");
        write(&dst.join("top2.txt"), "old2");

        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = transfer(
            TransferOp::Copy,
            &[src.join("folder"), src.join("top.txt")],
            &dst,
            &root,
            false,
            cancel,
            |_| {},
        )
        .unwrap();
        assert!(matches!(outcome, TransferOutcome::Done(s) if s.completed == 2));
        assert_eq!(
            fs::read_to_string(dst.join("folder/deep/b.txt")).unwrap(),
            "b"
        );
        assert_eq!(fs::read_to_string(dst.join("top.txt")).unwrap(), "top");

        // Copying a file into its own directory creates a unique name.
        let other = root.join("same");
        write(&other.join("data.txt"), "x");
        let cancel = Arc::new(AtomicBool::new(false));
        transfer(
            TransferOp::Copy,
            &[other.join("data.txt")],
            &other,
            &root,
            false,
            cancel,
            |_| {},
        )
        .unwrap();
        assert!(other.join("data (コピー).txt").exists());
        assert_eq!(fs::read_to_string(other.join("data.txt")).unwrap(), "x");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn move_renames_and_skips_noop() {
        let root = tmpdir("move");
        let a = root.join("a");
        let b = root.join("b");
        write(&a.join("f.txt"), "f");
        write(&a.join("g.txt"), "g");
        write(&b.join("g.txt"), "old-g");
        fs::create_dir_all(&b).unwrap();

        let check = check_transfer(TransferOp::Move, &[a.join("g.txt")], &b, &root).unwrap();
        assert_eq!(check.conflicts, vec!["g.txt"]);
        let cancel = Arc::new(AtomicBool::new(false));
        transfer(
            TransferOp::Move,
            &[a.join("f.txt"), a.join("g.txt")],
            &b,
            &root,
            true,
            cancel,
            |_| {},
        )
        .unwrap();
        assert!(b.join("f.txt").exists());
        assert!(!a.join("f.txt").exists());
        assert_eq!(fs::read_to_string(b.join("g.txt")).unwrap(), "old-g");

        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = transfer(
            TransferOp::Move,
            &[b.join("f.txt")],
            &b,
            &root,
            false,
            cancel,
            |_| {},
        )
        .unwrap();
        assert!(matches!(outcome, TransferOutcome::Done(s) if s.completed == 0));
        assert!(b.join("f.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_copy_into_self_and_protected_home() {
        let root = tmpdir("protect");
        let home = root.join("home/user");
        let sub = home.join("docs");
        fs::create_dir_all(&sub).unwrap();
        write(&sub.join("x.txt"), "x");
        assert!(check_transfer(TransferOp::Copy, std::slice::from_ref(&sub), &sub, &home).is_err());

        let trashed = trash_paths(std::slice::from_ref(&home), &home);
        assert!(trashed[0].1.is_err());

        // Home ancestors are protected too.
        assert!(is_protected(home.parent().unwrap(), &home));
        assert!(!is_protected(&sub, &home));
        // Avoid actually moving the temp directory's "home" tree in other tests.
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn delete_paths_removes_files_directories_and_protects_home() {
        let root = tmpdir("direct-delete");
        let home = root.join("home/user");
        let docs = home.join("docs");
        write(&docs.join("keep.txt"), "keep");
        let file = root.join("file.txt");
        write(&file, "delete me");
        let dir = root.join("folder");
        write(&dir.join("nested.txt"), "delete me too");

        let results = delete_paths(&[file.clone(), dir.clone(), home.clone()], &home);
        assert_eq!(results.len(), 3);
        assert!(results[0].1.is_ok());
        assert!(!file.exists());
        assert!(results[1].1.is_ok());
        assert!(!dir.exists());
        assert!(results[2].1.is_err());
        assert!(home.is_dir());
        assert!(docs.join("keep.txt").is_file());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn preview_detects_text_and_binary() {
        let root = tmpdir("preview");
        write(&root.join("t.txt"), "こんにちは");
        let preview = preview_file(&root.join("t.txt")).unwrap();
        assert!(matches!(preview, Preview::Text(t) if t.text == "こんにちは"));

        fs::write(root.join("b.bin"), [0u8, 1, 2, 3]).unwrap();
        let preview = preview_file(&root.join("b.bin")).unwrap();
        assert!(matches!(preview, Preview::Binary(b) if b.bytes.len() == 4));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn binary_preview_loads_additional_chunks() {
        let root = tmpdir("binary-chunks");
        let path = root.join("data.bin");
        let total = BINARY_PREVIEW_LIMIT + 1000;
        let data: Vec<u8> = (0..total).map(|index| (index % 251) as u8).collect();
        fs::write(&path, &data).unwrap();
        let preview = preview_file(&path).unwrap();
        let Preview::Binary(binary) = preview else {
            panic!("expected binary preview");
        };
        assert_eq!(binary.bytes.len(), BINARY_PREVIEW_LIMIT);
        assert_eq!(binary.size, total as u64);
        let offset = binary.bytes.len() as u64;
        let chunk = read_binary_chunk(&path, offset, BINARY_PREVIEW_LIMIT).unwrap();
        assert_eq!(chunk.size, total as u64);
        assert_eq!(chunk.bytes.as_slice(), &data[BINARY_PREVIEW_LIMIT..]);
        let tail = read_binary_chunk(&path, total as u64, 16).unwrap();
        assert!(tail.bytes.is_empty());
        assert_eq!(tail.size, total as u64);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn binary_search_finds_text_across_chunk_boundaries() {
        let root = tmpdir("binary-search");
        let path = root.join("data.bin");
        let mut data = vec![0u8; BINARY_SEARCH_CHUNK + 32];
        data[3..8].copy_from_slice(b"AbCdE");
        let boundary = BINARY_SEARCH_CHUNK - 1;
        data[boundary..boundary + 3].copy_from_slice(b"XYZ");
        fs::write(&path, &data).unwrap();
        let size = data.len() as u64;
        assert_eq!(
            search_binary(&path, "abcde", 0, size, true).unwrap(),
            Some(3)
        );
        assert_eq!(
            search_binary(&path, "abcde", 8, size, true).unwrap(),
            Some(3)
        );
        assert_eq!(
            search_binary(&path, "xyz", 0, size, true).unwrap(),
            Some(boundary as u64)
        );
        assert_eq!(
            search_binary(&path, "xyz", (boundary + 3) as u64, size, true).unwrap(),
            Some(boundary as u64)
        );
        assert_eq!(
            search_binary(&path, "xyz", size, size, false).unwrap(),
            Some(boundary as u64)
        );
        assert_eq!(
            search_binary(&path, "abcde", 3, size, false).unwrap(),
            Some(3)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn edit_roundtrip() {
        let root = tmpdir("edit");
        let path = root.join("note.txt");
        write(&path, "before");
        write_text_atomic(&path, "after\n").unwrap();
        assert_eq!(read_text_for_edit(&path).unwrap(), "after\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn create_folder_and_rename() {
        let root = tmpdir("create-rename");
        let created = create_folder(&root, "new folder").unwrap();
        assert!(created.is_dir());
        write(&created.join("inner.txt"), "x");
        let renamed = rename_path(&created, "renamed folder", &root).unwrap();
        assert!(!created.exists());
        assert_eq!(fs::read_to_string(renamed.join("inner.txt")).unwrap(), "x");
        assert!(create_folder(&root, "renamed folder").is_err());
        assert!(create_folder(&root, "bad/name").is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn transfer_can_be_cancelled_before_copying() {
        let root = tmpdir("cancel");
        let src = root.join("src");
        let dst = root.join("dst");
        write(&src.join("big.txt"), "data");
        fs::create_dir_all(&dst).unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let outcome = transfer(
            TransferOp::Copy,
            &[src.join("big.txt")],
            &dst,
            &root,
            false,
            cancel,
            |_| {},
        )
        .unwrap();
        assert!(matches!(outcome, TransferOutcome::Cancelled(_)));
        assert!(!dst.join("big.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn video_extensions_are_recognized_case_insensitively() {
        for name in [
            "clip.mp4",
            "CLIP.MOV",
            "movie.mkv",
            "sample.webm",
            "old.avi",
            "tape.m2ts",
        ] {
            assert!(is_video_name(name), "{name} should be a video");
        }
        for name in ["photo.png", "song.mp3", "notes.txt", "archive.zip", "video"] {
            assert!(!is_video_name(name), "{name} should not be a video");
        }
    }

    #[test]
    fn preview_decodes_shift_jis() {
        let root = tmpdir("sjis");
        // "あ" in Shift_JIS.
        fs::write(root.join("japanese.txt"), [0x82, 0xA0]).unwrap();
        let preview = preview_file(&root.join("japanese.txt")).unwrap();
        match preview {
            Preview::Text(text) => {
                assert_eq!(text.text, "あ");
                assert_eq!(text.encoding, "Shift_JIS");
            }
            _ => panic!("expected text preview"),
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn macos_mount_parser_keeps_only_network_volumes() {
        let text = "//user@nas/Share on /Volumes/My Share (smbfs, nodev, nosuid, mounted by user)\nserver:/export on /mnt/nfs (nfs, nodev)\n/dev/disk1s1 on / (apfs, local)\n";
        let locations = parse_macos_mounts(text);
        assert_eq!(locations.len(), 2);
        assert_eq!(locations[0].label, "My Share");
        assert_eq!(locations[0].path, PathBuf::from("/Volumes/My Share"));
        assert_eq!(locations[0].detail, "SMB ・ //user@nas/Share");
        assert_eq!(locations[1].label, "nfs");
        assert_eq!(locations[1].detail, "NFS ・ server:/export");
    }

    #[test]
    fn proc_mount_parser_handles_remote_types_and_escapes() {
        let text = "//192.168.1.2/Team /mnt/my\\040share cifs rw,vers=3.0 0 0\nserver:/export /mnt/nfs nfs4 rw 0 0\n/dev/disk1 / ext4 rw 0 0\nnone /run/user/1000/gvfs fuse.gvfsd-fuse rw 0 0\n";
        let locations = parse_proc_mounts(text);
        assert_eq!(locations.len(), 2);
        assert_eq!(locations[0].label, "my share");
        assert_eq!(locations[0].path, PathBuf::from("/mnt/my share"));
        assert_eq!(locations[0].detail, "SMB ・ //192.168.1.2/Team");
        assert_eq!(locations[1].label, "nfs");
        assert_eq!(locations[1].path, PathBuf::from("/mnt/nfs"));
    }

    #[test]
    fn smb_urls_convert_to_unc_and_reject_unsupported_forms() {
        assert_eq!(
            smb_url_to_unc("smb://nas.local/Public/docs").unwrap(),
            r"\\nas.local\Public\docs"
        );
        assert_eq!(
            smb_url_to_unc("SMB://nas/My%20Share/a%20b").unwrap(),
            r"\\nas\My Share\a b"
        );
        assert!(smb_url_to_unc("smb://user@nas/Public").is_err());
        assert!(smb_url_to_unc("smb://nas:445/Public").is_err());
        assert!(smb_url_to_unc("afp://nas/Public").is_err());
    }

    #[test]
    fn gvfs_share_names_are_readable() {
        assert_eq!(
            gvfs_share_text("smb-share:server=nas.local,share=My%20Share"),
            ("My Share".to_owned(), "SMB ・ nas.local".to_owned())
        );
        assert_eq!(
            gvfs_share_text("sftp:host=nas"),
            ("sftp:host=nas".to_owned(), "GVFS".to_owned())
        );
    }

    #[test]
    fn uri_scheme_is_recognized_case_insensitively() {
        assert_eq!(uri_scheme("SMB://nas/Public"), Some("smb".to_owned()));
        assert_eq!(uri_scheme("smb://nas/Public"), Some("smb".to_owned()));
        assert_eq!(uri_scheme("/Volumes/Public"), None);
        assert_eq!(uri_scheme("bad scheme://x"), None);
    }

    #[test]
    fn webdav_schemes_map_to_native_mount_urls() {
        assert_eq!(
            webdav_http_url("webdav://nas.example/dav", "webdav").as_deref(),
            Some("http://nas.example/dav")
        );
        assert_eq!(
            webdav_http_url("WEBDAVS://nas.example/dav", "webdavs").as_deref(),
            Some("https://nas.example/dav")
        );
        assert_eq!(
            webdav_http_url("http://nas.example/dav", "http").as_deref(),
            Some("http://nas.example/dav")
        );
        assert_eq!(
            webdav_http_url("https://nas.example/dav", "https").as_deref(),
            Some("https://nas.example/dav")
        );
        assert_eq!(webdav_http_url("smb://nas/share", "smb"), None);
        assert_eq!(
            webdav_gio_url("webdav://nas.example/dav", "webdav").as_deref(),
            Some("dav://nas.example/dav")
        );
        assert_eq!(
            webdav_gio_url("webdavs://nas.example/dav", "webdavs").as_deref(),
            Some("davs://nas.example/dav")
        );
        assert_eq!(webdav_gio_url("smb://nas/share", "smb"), None);
        assert!(is_webdav_mount_path(&webdav_mount_root().join("1")));
        assert!(!is_webdav_mount_path(Path::new("/Volumes/Shared")));
    }

    #[test]
    fn webdav_url_credentials_are_removed_and_percent_decoded() {
        let (url, credentials) =
            split_webdav_url_credentials("https://alice:p%40ss@nas.example:8443/dav?x=1");
        assert_eq!(url, "https://nas.example:8443/dav?x=1");
        let credentials = credentials.expect("credentials");
        assert_eq!(credentials.username, "alice");
        assert_eq!(credentials.password, "p@ss");

        // A raw @ in the password is allowed because the last @ ends userinfo.
        let (url, credentials) = split_webdav_url_credentials("http://bob:p@ss@host/dav");
        assert_eq!(url, "http://host/dav");
        let credentials = credentials.expect("credentials");
        assert_eq!(credentials.username, "bob");
        assert_eq!(credentials.password, "p@ss");

        let (url, credentials) = split_webdav_url_credentials("http://nas.example:8080/dav");
        assert_eq!(url, "http://nas.example:8080/dav");
        assert!(credentials.is_none());
    }

    #[test]
    fn webdav_credentials_payload_is_big_endian_length_prefixed() {
        let credentials = WebdavCredentials {
            username: "davuser".to_owned(),
            password: "p@ss".to_owned(),
        };
        let payload = encode_webdav_credentials(&credentials).unwrap();
        assert_eq!(&payload[..4], [0, 0, 0, 7]);
        assert_eq!(&payload[4..11], b"davuser");
        assert_eq!(&payload[11..15], [0, 0, 0, 4]);
        assert_eq!(&payload[15..19], b"p@ss");
        assert_eq!(&payload[19..], [0; 12]);
        assert_eq!(payload.len(), 31);

        let credentials = WebdavCredentials {
            username: "x".repeat(256),
            password: String::new(),
        };
        assert!(encode_webdav_credentials(&credentials).is_err());
    }

    #[test]
    fn editor_setting_empty_and_invalid_paths_are_rejected() {
        assert_eq!(resolve_editor_setting("").unwrap(), "");
        assert_eq!(resolve_editor_setting("   ").unwrap(), "");
        let root = tmpdir("editor-validate");
        assert!(resolve_editor_setting(root.to_str().unwrap()).is_err());
        assert!(resolve_editor_setting("definitely-no-such-editor-command-xyz").is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn external_editor_launches_with_the_file_argument() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmpdir("editor-launch");
        let target = root.join("note.txt");
        write(&target, "hello");
        let opened = root.join("opened.txt");
        let script = root.join("fake-editor.sh");
        write(
            &script,
            &format!("#!/bin/sh\nprintf '%s' \"$1\" > '{}'\n", opened.display()),
        );
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let resolved = resolve_editor_setting(&format!("\"{}\"", script.display())).unwrap();
        assert_eq!(PathBuf::from(&resolved), script);
        open_external_editor(&resolved, &target).unwrap();
        let expected = target.to_string_lossy().into_owned();
        let mut launched = false;
        for _ in 0..250 {
            if fs::read_to_string(&opened).is_ok_and(|text| text == expected) {
                launched = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(launched, "fake editor did not receive the file argument");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sort_column_click_toggles_direction() {
        let mut sort = SortSpec::default();
        sort = sort.click(SortKey::Size);
        assert_eq!(sort.key, SortKey::Size);
        assert!(sort.descending);
        sort = sort.click(SortKey::Size);
        assert!(!sort.descending);
        sort = sort.click(SortKey::Name);
        assert_eq!(sort.key, SortKey::Name);
        assert!(!sort.descending);
    }

    #[test]
    fn pdf_pages_render_with_expected_count_dimensions_and_colors() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdf/two_pages.pdf");
        let bytes = fs::read(&path).unwrap();
        let data = Arc::new(bytes.clone());
        let first = render_pdf_page(data.clone(), 0).unwrap();
        assert_eq!((first.page_index, first.page_count), (0, 2));
        assert_eq!((first.width, first.height), (400, 200));
        let center = (first.height / 2 * first.width + first.width / 2) * 4;
        assert!(
            first.pixels[center] > 240 && first.pixels[center + 1] < 10,
            "first fixture page should be red"
        );

        let second = render_pdf_page(data.clone(), 1).unwrap();
        assert_eq!((second.page_index, second.page_count), (1, 2));
        assert_eq!((second.width, second.height), (200, 400));
        let center = (second.height / 2 * second.width + second.width / 2) * 4;
        assert!(
            second.pixels[center + 2] > 240 && second.pixels[center] < 10,
            "second fixture page should be blue"
        );
        assert!(render_pdf_page(data, 2).is_err());

        match preview_file(&path).unwrap() {
            Preview::Pdf(preview) => {
                assert_eq!(preview.page.page_count, 2);
                assert_eq!(preview.page.page_index, 0);
                assert_eq!(preview.file_size, bytes.len() as u64);
                assert_eq!(preview.data.len(), bytes.len());
            }
            _ => panic!("preview_file should return Preview::Pdf"),
        }
        assert!(is_pdf_name("manual.PDF"));
        assert!(!is_pdf_name("manual.txt"));
        assert_eq!(pdf_page_render_scale(612.0, 792.0), 2.0);
        assert!(pdf_page_render_scale(5000.0, 5000.0) < 1.0);
    }

    #[test]
    fn pdf_text_extraction_preserves_page_text_and_glyph_bounds() {
        let fixture = |name: &str| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/pdf")
                .join(name);
            extract_pdf_text(Arc::new(fs::read(path).unwrap())).unwrap()
        };
        let compact = |text: &str| -> String {
            text.chars()
                .filter(|ch| !ch.is_whitespace())
                .flat_map(char::to_lowercase)
                .collect()
        };

        let pages = fixture("searchable.pdf");
        assert_eq!(pages.len(), 2);
        assert_eq!((pages[0].width, pages[0].height), (300.0, 200.0));
        let first = compact(&pages[0].text);
        assert!(first.contains("spearmintpdfsearch"), "{first}");
        assert!(first.contains("alphabetaalpha"), "{first}");
        assert!(first.contains("needlenear"), "{first}");
        let second = compact(&pages[1].text);
        assert!(second.contains("secondpage"), "{second}");
        assert!(second.contains("needleinpagetwo"), "{second}");
        assert!(second.contains("thetathetatheta"), "{second}");

        for page in &pages {
            assert_eq!(page.bounds.len(), page.text.chars().count());
            let mut visible = 0;
            for (ch, bounds) in page.text.chars().zip(&page.bounds) {
                if ch.is_whitespace() {
                    continue;
                }
                visible += 1;
                let bounds = bounds.expect("printed glyph should have bounds");
                assert!(bounds[0] >= 0.0 && bounds[1] >= 0.0);
                assert!(bounds[2] > bounds[0] && bounds[3] > bounds[1]);
                assert!(bounds[2] <= page.width && bounds[3] <= page.height);
            }
            assert!(visible > 20);
        }

        let empty = fixture("two_pages.pdf");
        assert_eq!(empty.len(), 2);
        assert!(empty
            .iter()
            .all(|page| page.text.is_empty() && page.bounds.is_empty()));
    }
}
