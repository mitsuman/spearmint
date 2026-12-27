//! Archive browsing exposed as virtual directories, plus ZIP / 7z creation.
//!
//! A virtual location is encoded into a `PathBuf` (so the rest of the filer can
//! keep using `PathBuf` for cursor and mark identity) and decoded whenever a
//! folder listing or a file preview needs the bytes behind it. Existing
//! archives are never modified; creation writes a new ZIP or 7z file.

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{Datelike, Local, TimeZone, Timelike};
use encoding_rs::SHIFT_JIS;
use serde::{Deserialize, Serialize};

use crate::fs::{
    natural_sort_key, validate_name, Entry, EntryKind, Listing, TransferPhase, TransferProgress,
};

const VFS_PREFIX: &str = "spearmint-vfs://";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    SevenZ,
    Rar,
    Lzh,
    Tar,
    TarGz,
}

impl ArchiveFormat {
    /// Lower-case extension used to choose a matching cached download name.
    pub fn extension(self) -> &'static str {
        match self {
            ArchiveFormat::Zip => "zip",
            ArchiveFormat::SevenZ => "7z",
            ArchiveFormat::Rar => "rar",
            ArchiveFormat::Lzh => "lzh",
            ArchiveFormat::Tar => "tar",
            ArchiveFormat::TarGz => "tar.gz",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VirtualLocation {
    pub archive: PathBuf,
    pub inner: Vec<String>,
    /// Original remote archive path when `archive` is a local scp cache.
    pub origin: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct ArchiveChunk {
    pub data: Vec<u8>,
    /// Uncompressed size declared by the archive.
    pub size: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
struct RawEntry {
    parts: Vec<String>,
    is_dir: bool,
    size: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone, Debug, Default)]
struct ChildInfo {
    is_dir: bool,
    size: Option<u64>,
    modified: Option<SystemTime>,
}

#[derive(Serialize, Deserialize)]
struct WireLocation {
    archive: String,
    inner: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
}

pub fn format_for(path: &Path) -> Option<ArchiveFormat> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    if name.ends_with(".zip") || name.ends_with(".jar") || name.ends_with(".cbz") {
        Some(ArchiveFormat::Zip)
    } else if name.ends_with(".7z") {
        Some(ArchiveFormat::SevenZ)
    } else if name.ends_with(".rar") {
        Some(ArchiveFormat::Rar)
    } else if name.ends_with(".lzh") || name.ends_with(".lha") {
        Some(ArchiveFormat::Lzh)
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Some(ArchiveFormat::TarGz)
    } else if name.ends_with(".tar") {
        Some(ArchiveFormat::Tar)
    } else {
        None
    }
}

pub fn is_archive(path: &Path) -> bool {
    format_for(path).is_some()
}

fn encode_virtual_with_origin(archive: &Path, inner: &[String], origin: Option<&Path>) -> PathBuf {
    let wire = WireLocation {
        archive: archive.to_string_lossy().into_owned(),
        inner: inner.to_vec(),
        origin: origin.map(|path| path.to_string_lossy().into_owned()),
    };
    let json = serde_json::to_vec(&wire).unwrap_or_default();
    PathBuf::from(format!("{VFS_PREFIX}{}", URL_SAFE_NO_PAD.encode(json)))
}

pub fn encode_virtual(archive: &Path, inner: &[String]) -> PathBuf {
    encode_virtual_with_origin(archive, inner, None)
}

pub fn decode_virtual(path: &Path) -> Option<VirtualLocation> {
    let encoded = path.to_str()?.strip_prefix(VFS_PREFIX)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let wire: WireLocation = serde_json::from_slice(&bytes).ok()?;
    if wire.archive.is_empty() {
        return None;
    }
    let mut inner = Vec::with_capacity(wire.inner.len());
    for part in wire.inner {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.contains('/')
            || part.contains('\\')
        {
            return None;
        }
        inner.push(part);
    }
    let origin = match wire.origin {
        Some(origin) => {
            let origin = PathBuf::from(origin);
            if !crate::remote::is_remote(&origin) {
                return None;
            }
            Some(origin)
        }
        None => None,
    };
    Some(VirtualLocation {
        archive: PathBuf::from(wire.archive),
        inner,
        origin,
    })
}

pub fn is_virtual(path: &Path) -> bool {
    decode_virtual(path).is_some()
}

/// Whether this is a virtual folder backed by a temporary download of a
/// remote archive. Session state for these paths must not be written to config.
pub fn is_remote_backed(path: &Path) -> bool {
    decode_virtual(path)
        .and_then(|location| location.origin)
        .is_some_and(|origin| crate::remote::is_remote(&origin))
}

fn virtual_archive_display(location: &VirtualLocation) -> String {
    location
        .origin
        .as_deref()
        .and_then(crate::remote::display_location)
        .unwrap_or_else(|| location.archive.to_string_lossy().into_owned())
}

/// A human-readable version of a real or virtual location.
pub fn display_location(path: &Path) -> String {
    if let Some(display) = crate::remote::display_location(path) {
        display
    } else if let Some(location) = decode_virtual(path) {
        if location.inner.is_empty() {
            format!("{} [書庫]", virtual_archive_display(&location))
        } else {
            format!(
                "{} [書庫] > {}",
                virtual_archive_display(&location),
                location.inner.join(" > ")
            )
        }
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// A short label (last path component, or the archive name at the archive root).
pub fn location_name(path: &Path) -> String {
    if let Some(name) = crate::remote::location_name(path) {
        name
    } else if let Some(location) = decode_virtual(path) {
        location
            .inner
            .last()
            .cloned()
            .or_else(|| {
                location
                    .origin
                    .as_deref()
                    .and_then(crate::remote::location_name)
                    .or_else(|| {
                        location
                            .archive
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                    })
            })
            .unwrap_or_else(|| path.to_string_lossy().into_owned())
    } else {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned())
    }
}

/// The real directory that best represents a location for config/shortcuts.
pub fn real_anchor(path: &Path) -> Option<PathBuf> {
    if crate::remote::is_remote(path) {
        None
    } else if let Some(location) = decode_virtual(path) {
        if location.origin.is_some() {
            return None;
        }
        location.archive.parent().map(Path::to_path_buf)
    } else {
        Some(path.to_path_buf())
    }
}

/// Entering a real archive file: produce the virtual root locations.
pub fn archive_root(path: &Path) -> Option<PathBuf> {
    is_archive(path).then(|| encode_virtual(path, &[]))
}

/// Root of an archive fetched from a remote pane into a local cache. The
/// cache path is used for decoding, while `remote_source` is kept for display
/// and for the parent-directory link back to the SSH / SCP pane.
pub fn remote_archive_root(cache_archive: &Path, remote_source: &Path) -> Option<PathBuf> {
    (format_for(cache_archive).is_some() && crate::remote::is_remote(remote_source))
        .then(|| encode_virtual_with_origin(cache_archive, &[], Some(remote_source)))
}

fn archive_open_error(path: &Path, err: impl std::fmt::Display) -> String {
    format!("書庫を開けません: {} ({err})", path.display())
}

fn archive_read_error(path: &Path, err: impl std::fmt::Display) -> String {
    format!(
        "書庫内のファイルを読み込めません: {} ({err})",
        path.display()
    )
}

fn has_cjk(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch as u32,
            0x3040..=0x30FF | 0x3400..=0x9FFF | 0xF900..=0xFAFF | 0xFF66..=0xFF9F
        )
    })
}

/// Decode an archive member name. UTF-8 wins; otherwise Shift_JIS is chosen
/// when it decodes to Japanese text; the caller-supplied fallback (CP437 for
/// ZIP, lossy UTF-8 for tar) is the last resort.
fn decode_member_name(raw: &[u8], fallback: Option<&str>) -> String {
    if let Ok(text) = std::str::from_utf8(raw) {
        return text.to_owned();
    }
    if let Some(decoded) = SHIFT_JIS.decode_without_bom_handling_and_without_replacement(raw) {
        if has_cjk(&decoded) {
            return decoded.into_owned();
        }
    }
    fallback
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| String::from_utf8_lossy(raw).into_owned())
}

/// Split and sanitize an archive member name. Returns `(parts, directory)`
/// or `None` when the name cannot be represented safely.
fn normalize_member(name: &str, is_dir_hint: bool) -> Option<(Vec<String>, bool)> {
    let replaced = name.replace('\\', "/");
    let trailing_slash = replaced.ends_with('/');
    let mut parts = Vec::new();
    for part in replaced.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        let cleaned: String = part.chars().filter(|&ch| ch != '\0').collect();
        if cleaned.is_empty() {
            continue;
        }
        parts.push(cleaned);
    }
    if parts.is_empty() {
        return None;
    }
    Some((parts, is_dir_hint || trailing_slash))
}

fn zip_datetime_to_system(date: zip::DateTime) -> Option<SystemTime> {
    let (year, month, day) = (date.year() as i32, date.month() as u32, date.day() as u32);
    let (hour, minute, second) = (
        date.hour() as u32,
        date.minute() as u32,
        date.second() as u32,
    );
    let local = Local
        .with_ymd_and_hms(year, month, day, hour, minute, second)
        .single()?;
    Some(local.into())
}

fn tar_mtime(mtime: u64) -> Option<SystemTime> {
    UNIX_EPOCH.checked_add(Duration::from_secs(mtime))
}

fn nt_time_to_system(ticks: u64) -> Option<SystemTime> {
    // Windows FILETIME counts 100 ns ticks from 1601-01-01.
    const EPOCH_DIFFERENCE_100NS: u64 = 116_444_736_000_000_000;
    let unix_ticks = ticks.checked_sub(EPOCH_DIFFERENCE_100NS)?;
    let seconds = unix_ticks / 10_000_000;
    let nanos = ((unix_ticks % 10_000_000) * 100) as u32;
    UNIX_EPOCH.checked_add(Duration::new(seconds, nanos))
}

fn collect_zip_entries(path: &Path) -> Result<Vec<RawEntry>, String> {
    let file = File::open(path).map_err(|e| archive_open_error(path, e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| archive_open_error(path, e))?;
    let mut result = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let file = archive
            .by_index_raw(index)
            .map_err(|e| archive_open_error(path, e))?;
        let fallback = file.name().ok().map(|name| name.into_owned());
        let name = decode_member_name(file.name_raw(), fallback.as_deref());
        let (parts, is_dir) = match normalize_member(&name, file.is_dir()) {
            Some(value) => value,
            None => continue,
        };
        result.push(RawEntry {
            parts,
            is_dir,
            size: if is_dir { 0 } else { file.size() },
            modified: file.last_modified().and_then(zip_datetime_to_system),
        });
    }
    Ok(result)
}

fn collect_7z_entries(path: &Path) -> Result<Vec<RawEntry>, String> {
    let archive = sevenz_rust2::Archive::open(path).map_err(|e| archive_open_error(path, e))?;
    let mut result = Vec::with_capacity(archive.files.len());
    for entry in &archive.files {
        if entry.is_anti_item {
            continue;
        }
        let (parts, is_dir) = match normalize_member(entry.name(), entry.is_directory()) {
            Some(value) => value,
            None => continue,
        };
        let modified = if entry.has_last_modified_date {
            let ticks: u64 = entry.last_modified_date.into();
            nt_time_to_system(ticks)
        } else {
            None
        };
        result.push(RawEntry {
            parts,
            is_dir,
            size: if is_dir { 0 } else { entry.size() },
            modified,
        });
    }
    Ok(result)
}

fn collect_tar_entries<R: Read>(reader: R, path: &Path) -> Result<Vec<RawEntry>, String> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive.entries().map_err(|e| archive_open_error(path, e))?;
    let mut result = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| archive_open_error(path, e))?;
        let raw_name = entry.path_bytes();
        let fallback = String::from_utf8_lossy(&raw_name).into_owned();
        let name = decode_member_name(&raw_name, Some(&fallback));
        let is_dir_hint = entry.header().entry_type().is_dir();
        let (parts, is_dir) = match normalize_member(&name, is_dir_hint) {
            Some(value) => value,
            None => continue,
        };
        let modified = entry.header().mtime().ok().and_then(tar_mtime);
        result.push(RawEntry {
            parts,
            is_dir,
            size: if is_dir { 0 } else { entry.size() },
            modified,
        });
    }
    Ok(result)
}

fn collect_rar_entries(path: &Path) -> Result<Vec<RawEntry>, String> {
    let archive = rar_rs::ArchiveReader::open(path).map_err(|e| archive_open_error(path, e))?;
    let mut result = Vec::new();
    for entry in archive.entries() {
        let Some((parts, is_dir)) = normalize_member(entry.name(), entry.is_dir()) else {
            continue;
        };
        result.push(RawEntry {
            parts,
            is_dir,
            size: if is_dir { 0 } else { entry.unpacked_size() },
            modified: entry.modified_time(),
        });
    }
    Ok(result)
}

/// Reconstruct the raw member path from an LHA header. Historical LHA tools
/// store Shift_JIS names in either the level-0/1 filename field or the
/// extended filename/path records. `delharc`'s convenience path helpers
/// percent-escape non-ASCII bytes, so decode the original bytes here with the
/// same UTF-8 / Shift_JIS policy as the other archive formats.
fn lha_header_member(header: &delharc::LhaHeader) -> Option<(Vec<String>, bool)> {
    let mut raw_path = Vec::new();
    let mut extra_filename: Option<&[u8]> = None;
    for extra in header.iter_extra() {
        match extra {
            [id, data @ ..]
                if *id == delharc::header::ext::EXT_HEADER_FILENAME && !data.is_empty() =>
            {
                extra_filename = Some(data);
            }
            [id, data @ ..] if *id == delharc::header::ext::EXT_HEADER_PATH && !data.is_empty() => {
                if !raw_path.is_empty() && raw_path.last() != Some(&b'/') {
                    raw_path.push(b'/');
                }
                raw_path.extend_from_slice(data);
            }
            _ => {}
        }
    }
    let base = extra_filename.unwrap_or(header.filename.as_ref());
    if !base.is_empty() {
        if !raw_path.is_empty() && raw_path.last() != Some(&b'/') {
            raw_path.push(b'/');
        }
        raw_path.extend_from_slice(base);
    }
    if let Some(nul) = raw_path.iter().position(|byte| *byte == 0) {
        raw_path.truncate(nul);
    }
    for byte in &mut raw_path {
        if *byte == 0xff {
            *byte = b'/';
        }
    }
    let trailing_slash = raw_path.last() == Some(&b'/');
    let name = decode_member_name(&raw_path, None);
    let (parts, is_dir) = normalize_member(&name, header.is_directory() || trailing_slash)?;
    Some((parts, is_dir))
}

fn collect_lha_entries(path: &Path) -> Result<Vec<RawEntry>, String> {
    let mut archive = delharc::parse_file(path).map_err(|e| archive_open_error(path, e))?;
    let mut result = Vec::new();
    loop {
        if let Some((parts, is_dir)) = lha_header_member(archive.header()) {
            result.push(RawEntry {
                parts,
                is_dir,
                size: if is_dir {
                    0
                } else {
                    archive.header().original_size
                },
                modified: archive
                    .header()
                    .parse_last_modified()
                    .to_local()
                    .map(Into::into),
            });
        }
        match archive.seek_next_file() {
            Ok(true) => {}
            Ok(false) => break,
            Err(err) => return Err(archive_open_error(path, err)),
        }
    }
    Ok(result)
}

fn collect_entries(path: &Path, format: ArchiveFormat) -> Result<Vec<RawEntry>, String> {
    match format {
        ArchiveFormat::Zip => collect_zip_entries(path),
        ArchiveFormat::SevenZ => collect_7z_entries(path),
        ArchiveFormat::Rar => collect_rar_entries(path),
        ArchiveFormat::Lzh => collect_lha_entries(path),
        ArchiveFormat::Tar => {
            let file = File::open(path).map_err(|e| archive_open_error(path, e))?;
            collect_tar_entries(file, path)
        }
        ArchiveFormat::TarGz => {
            let file = File::open(path).map_err(|e| archive_open_error(path, e))?;
            let decoder = flate2::read::GzDecoder::new(file);
            collect_tar_entries(decoder, path)
        }
    }
}

fn encode_virtual_child(location: &VirtualLocation, inner: &[String]) -> PathBuf {
    encode_virtual_with_origin(&location.archive, inner, location.origin.as_deref())
}

/// List the immediate children of a virtual directory as a normal `Listing`.
pub fn list_virtual(path: &Path) -> Result<Listing, String> {
    let location = decode_virtual(path).ok_or_else(|| "仮想フォルダではありません".to_owned())?;
    let format = format_for(&location.archive)
        .ok_or_else(|| format!("対応していない書庫形式です: {}", location.archive.display()))?;
    let raw_entries = collect_entries(&location.archive, format)?;
    let prefix = &location.inner;
    let mut children: BTreeMap<String, ChildInfo> = BTreeMap::new();
    let mut prefix_exists = prefix.is_empty();
    let mut prefix_is_dir = prefix.is_empty();

    for raw in raw_entries {
        if raw.parts.len() < prefix.len() || raw.parts[..prefix.len()] != *prefix {
            continue;
        }
        prefix_exists = true;
        if raw.parts.len() == prefix.len() {
            if raw.is_dir {
                prefix_is_dir = true;
            }
            continue;
        }
        let name = &raw.parts[prefix.len()];
        let child_is_dir = raw.is_dir || raw.parts.len() > prefix.len() + 1;
        let child = children.entry(name.clone()).or_default();
        if child_is_dir {
            child.is_dir = true;
            child.size = None;
        } else if !child.is_dir {
            child.size = Some(raw.size);
            child.modified = raw.modified;
        }
    }

    if !prefix_exists {
        return Err(format!(
            "書庫内にフォルダが見つかりません: {}",
            display_location(path)
        ));
    }
    if !prefix_is_dir && children.is_empty() {
        return Err("フォルダではありません".to_owned());
    }

    let entries = children
        .into_iter()
        .map(|(name, info)| {
            let mut inner = prefix.clone();
            inner.push(name.clone());
            let hidden = name.starts_with('.');
            Entry {
                sort_key: natural_sort_key(&name),
                name,
                path: encode_virtual_child(&location, &inner),
                kind: if info.is_dir {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                },
                link_is_dir: false,
                size: if info.is_dir { None } else { info.size },
                modified: info.modified,
                hidden,
                parent_link: false,
            }
        })
        .collect();

    let parent = if prefix.is_empty() {
        if let Some(origin) = &location.origin {
            crate::remote::parent(origin)
        } else {
            location.archive.parent().map(Path::to_path_buf)
        }
    } else {
        Some(encode_virtual_child(
            &location,
            &prefix[..prefix.len().saturating_sub(1)],
        ))
    };

    Ok(Listing {
        path: encode_virtual_child(&location, prefix),
        parent,
        entries,
        disk: None,
    })
}

fn skip_reader<R: Read + ?Sized>(reader: &mut R, mut bytes: u64) -> io::Result<()> {
    let mut buffer = [0u8; 16 * 1024];
    while bytes > 0 {
        let want = (bytes.min(buffer.len() as u64)) as usize;
        let read = reader.read(&mut buffer[..want])?;
        if read == 0 {
            break;
        }
        bytes -= read as u64;
    }
    Ok(())
}

fn read_reader_range<R: Read + ?Sized>(
    reader: &mut R,
    offset: u64,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    if offset > 0 {
        skip_reader(reader, offset)?;
    }
    let mut data = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    (&mut *reader).take(limit).read_to_end(&mut data)?;
    if data.len() > max_bytes {
        data.truncate(max_bytes);
    }
    Ok(data)
}

fn range_is_truncated(offset: u64, data_len: usize, size: u64) -> bool {
    offset.saturating_add(data_len as u64) < size
}

fn zip_read_entry(
    location: &VirtualLocation,
    offset: u64,
    max_bytes: usize,
) -> Result<ArchiveChunk, String> {
    let path = &location.archive;
    let file = File::open(path).map_err(|e| archive_read_error(path, e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| archive_read_error(path, e))?;

    let mut target = None;
    for index in 0..archive.len() {
        let entry = archive
            .by_index_raw(index)
            .map_err(|e| archive_read_error(path, e))?;
        let fallback = entry.name().ok().map(|name| name.into_owned());
        let name = decode_member_name(entry.name_raw(), fallback.as_deref());
        let Some((parts, is_dir)) = normalize_member(&name, entry.is_dir()) else {
            continue;
        };
        if parts == location.inner {
            target = Some((index, entry.size(), is_dir, entry.encrypted()));
            break;
        }
    }
    let Some((index, size, is_dir, encrypted)) = target else {
        return Err("書庫内にファイルが見つかりません".to_owned());
    };
    if is_dir {
        return Err("フォルダは閲覧できません".to_owned());
    }
    if encrypted {
        return Err("暗号化された書庫には対応していません".to_owned());
    }
    if offset >= size {
        return Ok(ArchiveChunk {
            data: Vec::new(),
            size,
            truncated: false,
        });
    }
    let mut entry = archive
        .by_index(index)
        .map_err(|e| archive_read_error(path, e))?;
    let data = read_reader_range(&mut entry, offset, max_bytes)
        .map_err(|e| archive_read_error(path, e))?;
    let truncated = range_is_truncated(offset, data.len(), size);
    Ok(ArchiveChunk {
        data,
        size,
        truncated,
    })
}

fn sevenz_read_entry(
    location: &VirtualLocation,
    offset: u64,
    max_bytes: usize,
) -> Result<ArchiveChunk, String> {
    let path = &location.archive;
    let mut reader = sevenz_rust2::ArchiveReader::open(path, sevenz_rust2::Password::empty())
        .map_err(|e| archive_read_error(path, e))?;
    let target = location.inner.clone();
    let mut chunk: Option<ArchiveChunk> = None;
    let mut saw_directory = false;
    let result = reader.for_each_entries(|entry, input| {
        if entry.is_anti_item {
            return Ok(true);
        }
        let Some((parts, is_dir)) = normalize_member(entry.name(), entry.is_directory()) else {
            return Ok(true);
        };
        if parts != target {
            return Ok(true);
        }
        if is_dir {
            saw_directory = true;
            return Ok(false);
        }
        let size = entry.size();
        if offset >= size {
            chunk = Some(ArchiveChunk {
                data: Vec::new(),
                size,
                truncated: false,
            });
            return Ok(false);
        }
        let data = read_reader_range(input, offset, max_bytes)?;
        let truncated = range_is_truncated(offset, data.len(), size);
        chunk = Some(ArchiveChunk {
            data,
            size,
            truncated,
        });
        Ok(false)
    });
    if let Err(err) = result {
        return Err(archive_read_error(path, err));
    }
    if let Some(chunk) = chunk {
        Ok(chunk)
    } else if saw_directory {
        Err("フォルダは閲覧できません".to_owned())
    } else {
        Err("書庫内にファイルが見つかりません".to_owned())
    }
}

fn tar_read_entry<R: Read>(
    reader: R,
    path: &Path,
    target: &[String],
    offset: u64,
    max_bytes: usize,
) -> Result<ArchiveChunk, String> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive.entries().map_err(|e| archive_read_error(path, e))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| archive_read_error(path, e))?;
        let raw_name = entry.path_bytes();
        let fallback = String::from_utf8_lossy(&raw_name).into_owned();
        let name = decode_member_name(&raw_name, Some(&fallback));
        let Some((parts, is_dir)) = normalize_member(&name, entry.header().entry_type().is_dir())
        else {
            continue;
        };
        if parts != target {
            continue;
        }
        if is_dir {
            return Err("フォルダは閲覧できません".to_owned());
        }
        let size = entry.size();
        if offset >= size {
            return Ok(ArchiveChunk {
                data: Vec::new(),
                size,
                truncated: false,
            });
        }
        let data = read_reader_range(&mut entry, offset, max_bytes)
            .map_err(|e| archive_read_error(path, e))?;
        let truncated = range_is_truncated(offset, data.len(), size);
        return Ok(ArchiveChunk {
            data,
            size,
            truncated,
        });
    }
    Err("書庫内にファイルが見つかりません".to_owned())
}

const RAR_RANGE_COMPLETE: &str = "spearmint: requested RAR byte range is complete";

/// `rar-rs` streams a whole member, so keep only the requested slice. Once
/// the slice is full, return a sentinel writer error to stop decoding instead
/// of unpacking the rest of a potentially very large member.
struct RarRangeWriter {
    skip: u64,
    limit: usize,
    data: Vec<u8>,
    must_stop: bool,
    stopped: bool,
}

impl Write for RarRangeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let original_len = buf.len();
        let mut rest = buf;
        if self.skip > 0 {
            let skipped = (self.skip.min(rest.len() as u64)) as usize;
            self.skip -= skipped as u64;
            rest = &rest[skipped..];
        }
        if !rest.is_empty() && self.data.len() < self.limit {
            let take = (self.limit - self.data.len()).min(rest.len());
            self.data.extend_from_slice(&rest[..take]);
        }
        if self.must_stop && self.data.len() >= self.limit {
            self.stopped = true;
            return Err(io::Error::other(RAR_RANGE_COMPLETE));
        }
        Ok(original_len)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn rar_read_entry(
    location: &VirtualLocation,
    offset: u64,
    max_bytes: usize,
) -> Result<ArchiveChunk, String> {
    let path = &location.archive;
    let mut archive = rar_rs::ArchiveReader::open(path).map_err(|e| archive_read_error(path, e))?;
    let mut target = None;
    let mut target_is_dir = false;
    for entry in archive.entries() {
        let Some((parts, is_dir)) = normalize_member(entry.name(), entry.is_dir()) else {
            continue;
        };
        if parts == location.inner {
            if entry.is_encrypted() {
                return Err("暗号化された書庫には対応していません".to_owned());
            }
            target = Some((entry.id(), entry.unpacked_size()));
            target_is_dir = is_dir;
            break;
        }
    }
    if target_is_dir {
        return Err("フォルダは閲覧できません".to_owned());
    }
    let Some((id, size)) = target else {
        return Err("書庫内にファイルが見つかりません".to_owned());
    };
    if offset >= size || max_bytes == 0 {
        return Ok(ArchiveChunk {
            data: Vec::new(),
            size,
            truncated: offset < size,
        });
    }
    let limit = max_bytes.min((size - offset).min(usize::MAX as u64) as usize);
    let must_stop = offset.saturating_add(limit as u64) < size;
    let mut writer = RarRangeWriter {
        skip: offset,
        limit,
        data: Vec::with_capacity(limit),
        must_stop,
        stopped: false,
    };
    let result = archive.copy_entry_to_with(
        id,
        &mut writer,
        rar_rs::ReadOptions::new().unlimited_unpacked_bytes(),
    );
    if result.is_err() && !writer.stopped {
        return Err(archive_read_error(
            path,
            result
                .err()
                .unwrap_or_else(|| rar_rs::RarError::format("RAR decode failed")),
        ));
    }
    let data = writer.data;
    let truncated = range_is_truncated(offset, data.len(), size);
    Ok(ArchiveChunk {
        data,
        size,
        truncated,
    })
}

fn lha_read_entry(
    location: &VirtualLocation,
    offset: u64,
    max_bytes: usize,
) -> Result<ArchiveChunk, String> {
    let path = &location.archive;
    let mut archive = delharc::parse_file(path).map_err(|e| archive_read_error(path, e))?;
    loop {
        let member = lha_header_member(archive.header());
        if member
            .as_ref()
            .is_some_and(|(parts, _)| parts == &location.inner)
        {
            if member.as_ref().is_some_and(|(_, is_dir)| *is_dir) {
                return Err("フォルダは閲覧できません".to_owned());
            }
            if !archive.is_decoder_supported() {
                let method = String::from_utf8_lossy(&archive.header().compression);
                return Err(format!("この LZH の圧縮方式には対応していません: {method}"));
            }
            let size = archive.header().original_size;
            if offset >= size {
                return Ok(ArchiveChunk {
                    data: Vec::new(),
                    size,
                    truncated: false,
                });
            }
            let data = read_reader_range(&mut archive, offset, max_bytes)
                .map_err(|e| archive_read_error(path, e))?;
            let truncated = range_is_truncated(offset, data.len(), size);
            return Ok(ArchiveChunk {
                data,
                size,
                truncated,
            });
        }
        match archive.seek_next_file() {
            Ok(true) => {}
            Ok(false) => break,
            Err(err) => return Err(archive_read_error(path, err)),
        }
    }
    Err("書庫内にファイルが見つかりません".to_owned())
}

/// Read the first `max_bytes` of a member. `size` is the full member size and
/// `truncated` is true when bytes remain after the returned prefix.
pub fn read_entry(location: &VirtualLocation, max_bytes: usize) -> Result<ArchiveChunk, String> {
    read_entry_range(location, 0, max_bytes)
}

/// Read up to `max_bytes` starting at `offset` of a member.
///
/// `size` is the full uncompressed member size and `truncated` is true when
/// bytes remain after the returned range. Entries in 7z are read sequentially
/// up to `offset` because their format does not provide random access to a
/// member's uncompressed data.
pub fn read_entry_range(
    location: &VirtualLocation,
    offset: u64,
    max_bytes: usize,
) -> Result<ArchiveChunk, String> {
    if location.inner.is_empty() {
        return Err("書庫のルートはファイルではありません".to_owned());
    }
    let format = format_for(&location.archive)
        .ok_or_else(|| format!("対応していない書庫形式です: {}", location.archive.display()))?;
    match format {
        ArchiveFormat::Zip => zip_read_entry(location, offset, max_bytes),
        ArchiveFormat::SevenZ => sevenz_read_entry(location, offset, max_bytes),
        ArchiveFormat::Rar => rar_read_entry(location, offset, max_bytes),
        ArchiveFormat::Lzh => lha_read_entry(location, offset, max_bytes),
        ArchiveFormat::Tar => {
            let file = File::open(&location.archive)
                .map_err(|e| archive_read_error(&location.archive, e))?;
            tar_read_entry(file, &location.archive, &location.inner, offset, max_bytes)
        }
        ArchiveFormat::TarGz => {
            let file = File::open(&location.archive)
                .map_err(|e| archive_read_error(&location.archive, e))?;
            tar_read_entry(
                flate2::read::GzDecoder::new(file),
                &location.archive,
                &location.inner,
                offset,
                max_bytes,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Archive creation
// ---------------------------------------------------------------------------

/// The archive formats the filer can create.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionFormat {
    Zip,
    SevenZ,
}

impl CompressionFormat {
    pub fn extension(self) -> &'static str {
        match self {
            CompressionFormat::Zip => "zip",
            CompressionFormat::SevenZ => "7z",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CompressionFormat::Zip => "ZIP",
            CompressionFormat::SevenZ => "7z",
        }
    }

    pub fn verb(self) -> &'static str {
        match self {
            CompressionFormat::Zip => "ZIP 圧縮",
            CompressionFormat::SevenZ => "7z 圧縮",
        }
    }
}

#[derive(Clone, Debug)]
pub enum ArchiveOutcome {
    Done {
        files: usize,
        dirs: usize,
        bytes: u64,
        skipped: usize,
    },
    Cancelled,
}

struct ArchiveInput {
    source: PathBuf,
    name: String,
    is_dir: bool,
    size: u64,
    modified: Option<SystemTime>,
    mode: Option<u32>,
}

struct ScanResult {
    inputs: Vec<ArchiveInput>,
    files: usize,
    dirs: usize,
    bytes: u64,
    skipped: usize,
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn strip_archive_extension(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".zip") {
        &name[..name.len() - 4]
    } else if lower.ends_with(".7z") {
        &name[..name.len() - 3]
    } else {
        name
    }
}

/// Rewrites the extension shown in the filename field when the format changes.
pub fn display_archive_name(name: &str, format: CompressionFormat) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let base = strip_archive_extension(trimmed);
    if base.is_empty() {
        return String::new();
    }
    format!("{base}.{}", format.extension())
}

/// Validates the filename field and appends the selected format's extension.
pub fn normalize_archive_name(input: &str, format: CompressionFormat) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("ファイル名を入力してください".to_owned());
    }
    let base = strip_archive_extension(trimmed);
    if base.is_empty() {
        return Err("ファイル名を入力してください".to_owned());
    }
    let name = format!("{base}.{}", format.extension());
    validate_name(&name)?;
    Ok(name)
}

/// Chooses a non-colliding default name in `destination`.
pub fn default_archive_name(
    targets: &[PathBuf],
    destination: &Path,
    format: CompressionFormat,
) -> String {
    let base = if targets.len() == 1 {
        let target = &targets[0];
        let file_name = target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if target.is_dir() {
            file_name
        } else {
            let stem = target
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            if stem.is_empty() {
                file_name
            } else {
                stem
            }
        }
    } else {
        destination
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let base = if base.is_empty() {
        "archive".to_owned()
    } else {
        base
    };
    let extension = format.extension();
    let mut candidate = format!("{base}.{extension}");
    let mut counter = 2u32;
    while std::fs::symlink_metadata(destination.join(&candidate)).is_ok() {
        candidate = format!("{base} ({counter}).{extension}");
        counter += 1;
    }
    candidate
}

fn archive_mode(metadata: &Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

fn scan_archive_inputs<F>(
    targets: &[PathBuf],
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<Option<ScanResult>, String>
where
    F: FnMut(TransferProgress),
{
    let mut inputs = Vec::new();
    let mut visited_dirs = HashSet::new();
    let mut files = 0usize;
    let mut dirs = 0usize;
    let mut bytes = 0u64;
    let mut skipped = 0usize;
    let mut last_emit = Instant::now();

    on_progress(TransferProgress {
        phase: TransferPhase::Scanning,
        current: String::new(),
        items_done: 0,
        items_total: 0,
        bytes_done: 0,
        bytes_total: 0,
    });

    for target in targets {
        let Some(top_name) = target.file_name() else {
            skipped += 1;
            continue;
        };
        let top_name = top_name.to_string_lossy().into_owned();
        let mut stack = vec![(target.clone(), top_name)];
        while let Some((source, name)) = stack.pop() {
            let progress_name = name.clone();
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let metadata = match std::fs::metadata(&source) {
                Ok(metadata) => metadata,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            if metadata.is_dir() {
                let canonical = match std::fs::canonicalize(&source) {
                    Ok(path) => path,
                    Err(_) => {
                        skipped += 1;
                        continue;
                    }
                };
                if !visited_dirs.insert(canonical) {
                    skipped += 1;
                    continue;
                }
                let mode = archive_mode(&metadata);
                inputs.push(ArchiveInput {
                    source: source.clone(),
                    name: name.clone(),
                    is_dir: true,
                    size: 0,
                    modified: metadata.modified().ok(),
                    mode,
                });
                dirs += 1;
                let read = match std::fs::read_dir(&source) {
                    Ok(read) => read,
                    Err(err) => {
                        return Err(format!(
                            "フォルダを読み取れません: {} ({err})",
                            source.display()
                        ));
                    }
                };
                let mut children: Vec<(PathBuf, String, String)> = Vec::new();
                for child in read {
                    let child = match child {
                        Ok(child) => child,
                        Err(err) => {
                            return Err(format!(
                                "フォルダを読み取れません: {} ({err})",
                                source.display()
                            ));
                        }
                    };
                    let child_name = child.file_name().to_string_lossy().into_owned();
                    let child_path = child.path();
                    let child_archive = format!("{name}/{child_name}");
                    children.push((child_path, child_archive, child_name));
                }
                children.sort_by_cached_key(|(_, _, child_name)| natural_sort_key(child_name));
                for (child_path, child_archive, _) in children.into_iter().rev() {
                    stack.push((child_path, child_archive));
                }
            } else if metadata.is_file() {
                let size = metadata.len();
                let mode = archive_mode(&metadata);
                inputs.push(ArchiveInput {
                    source,
                    name,
                    is_dir: false,
                    size,
                    modified: metadata.modified().ok(),
                    mode,
                });
                files += 1;
                bytes = bytes.saturating_add(size);
            } else {
                skipped += 1;
            }
            if last_emit.elapsed() >= Duration::from_millis(120) {
                on_progress(TransferProgress {
                    phase: TransferPhase::Scanning,
                    current: progress_name,
                    items_done: 0,
                    items_total: files + dirs,
                    bytes_done: 0,
                    bytes_total: bytes,
                });
                last_emit = Instant::now();
            }
        }
    }
    Ok(Some(ScanResult {
        inputs,
        files,
        dirs,
        bytes,
        skipped,
    }))
}

fn zip_datetime(modified: SystemTime) -> Option<zip::DateTime> {
    let local = chrono::DateTime::<Local>::from(modified);
    let year: u16 = local.year().try_into().ok()?;
    zip::DateTime::from_date_and_time(
        year,
        local.month() as u8,
        local.day() as u8,
        local.hour() as u8,
        local.minute() as u8,
        local.second() as u8,
    )
    .ok()
}

fn zip_options(input: &ArchiveInput) -> zip::write::SimpleFileOptions {
    let mut options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(6));
    if !input.is_dir {
        options = options.large_file(input.size >= u64::from(u32::MAX));
    }
    if let Some(modified) = input.modified.and_then(zip_datetime) {
        options = options.last_modified_time(modified);
    }
    if let Some(mode) = input.mode {
        options = options.unix_permissions(mode);
    }
    options
}

struct CopyProgressReader<'a, F: FnMut(TransferProgress)> {
    file: File,
    cancel: &'a AtomicBool,
    on_progress: &'a mut F,
    current: String,
    items_done: usize,
    items_total: usize,
    bytes_done: &'a mut u64,
    bytes_total: u64,
    last_emit: Instant,
}

impl<F: FnMut(TransferProgress)> CopyProgressReader<'_, F> {
    fn emit(&mut self) {
        let progress = TransferProgress {
            phase: TransferPhase::Working,
            current: self.current.clone(),
            items_done: self.items_done,
            items_total: self.items_total,
            bytes_done: *self.bytes_done,
            bytes_total: self.bytes_total,
        };
        (self.on_progress)(progress);
    }
}

impl<F: FnMut(TransferProgress)> Read for CopyProgressReader<'_, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("spearmint archive cancelled"));
        }
        let read = self.file.read(buf)?;
        if read > 0 {
            *self.bytes_done = (*self.bytes_done).saturating_add(read as u64);
            if self.last_emit.elapsed() >= Duration::from_millis(100) {
                self.emit();
                self.last_emit = Instant::now();
            }
        }
        Ok(read)
    }
}

fn create_temp_file(parent: &Path) -> Result<(PathBuf, File), String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for _ in 0..32 {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".spearmint-archive-{pid}-{nanos}-{seq}.tmp"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "一時ファイルを作成できません: {} ({err})",
                    parent.display()
                ));
            }
        }
    }
    Err("一時ファイルを作成できません".to_owned())
}

fn write_zip<F>(
    inputs: &[ArchiveInput],
    file: File,
    cancel: &AtomicBool,
    items_done: &mut usize,
    bytes_done: &mut u64,
    bytes_total: u64,
    on_progress: &mut F,
) -> Result<bool, String>
where
    F: FnMut(TransferProgress),
{
    let items_total = inputs.len();
    let mut writer = zip::ZipWriter::new(file);
    for input in inputs {
        if cancel.load(Ordering::Relaxed) {
            return Ok(true);
        }
        let options = zip_options(input);
        if input.is_dir {
            writer
                .add_directory(input.name.as_str(), options)
                .map_err(|err| format!("ZIP に追加できません: {} ({err})", input.name))?;
        } else {
            writer
                .start_file(input.name.as_str(), options)
                .map_err(|err| format!("ZIP に追加できません: {} ({err})", input.name))?;
            let file = File::open(&input.source)
                .map_err(|err| format!("読み取れません: {} ({err})", input.source.display()))?;
            let mut reader = CopyProgressReader {
                file,
                cancel,
                on_progress,
                current: input.name.clone(),
                items_done: *items_done,
                items_total,
                bytes_done,
                bytes_total,
                last_emit: Instant::now(),
            };
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let read = match reader.read(&mut buffer) {
                    Ok(read) => read,
                    Err(err) => {
                        let cancelled = cancel.load(Ordering::Relaxed);
                        drop(reader);
                        if cancelled {
                            return Ok(true);
                        }
                        return Err(format!(
                            "読み取れません: {} ({err})",
                            input.source.display()
                        ));
                    }
                };
                if read == 0 {
                    break;
                }
                writer
                    .write_all(&buffer[..read])
                    .map_err(|err| format!("ZIP に書き込めません: {} ({err})", input.name))?;
            }
            drop(reader);
        }
        *items_done += 1;
        if cancel.load(Ordering::Relaxed) {
            return Ok(true);
        }
        on_progress(TransferProgress {
            phase: TransferPhase::Working,
            current: input.name.clone(),
            items_done: *items_done,
            items_total,
            bytes_done: *bytes_done,
            bytes_total,
        });
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(true);
    }
    let file = writer
        .finish()
        .map_err(|err| format!("ZIP を完了できません ({err})"))?;
    drop(file);
    Ok(false)
}

fn write_sevenz<F>(
    inputs: &[ArchiveInput],
    file: File,
    cancel: &AtomicBool,
    items_done: &mut usize,
    bytes_done: &mut u64,
    bytes_total: u64,
    on_progress: &mut F,
) -> Result<bool, String>
where
    F: FnMut(TransferProgress),
{
    let items_total = inputs.len();
    let mut writer = sevenz_rust2::ArchiveWriter::new(file)
        .map_err(|err| format!("7z を作成できません ({err})"))?;
    for input in inputs {
        if cancel.load(Ordering::Relaxed) {
            return Ok(true);
        }
        let entry = sevenz_rust2::ArchiveEntry::from_path(&input.source, input.name.clone());
        if input.is_dir {
            writer
                .push_archive_entry(entry, None::<File>)
                .map_err(|err| format!("7z に追加できません: {} ({err})", input.name))?;
        } else {
            let file = File::open(&input.source)
                .map_err(|err| format!("読み取れません: {} ({err})", input.source.display()))?;
            let reader = CopyProgressReader {
                file,
                cancel,
                on_progress,
                current: input.name.clone(),
                items_done: *items_done,
                items_total,
                bytes_done,
                bytes_total,
                last_emit: Instant::now(),
            };
            let result = {
                let mut reader = reader;
                writer
                    .push_archive_entry(entry, Some(&mut reader))
                    .map(|_| ())
            };
            if let Err(err) = result {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(true);
                }
                return Err(format!("7z に追加できません: {} ({err})", input.name));
            }
        }
        *items_done += 1;
        if cancel.load(Ordering::Relaxed) {
            return Ok(true);
        }
        on_progress(TransferProgress {
            phase: TransferPhase::Working,
            current: input.name.clone(),
            items_done: *items_done,
            items_total,
            bytes_done: *bytes_done,
            bytes_total,
        });
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(true);
    }
    writer
        .finish()
        .map_err(|err| format!("7z を完了できません ({err})"))?;
    Ok(false)
}

/// Creates a ZIP or 7z archive in the background-callable core.
///
/// `cancel` is polled while scanning and while each file is read. The output
/// is written to a temporary file in the destination directory and moved into
/// place only after a complete, non-cancelled write.
pub fn create_archive<F>(
    format: CompressionFormat,
    targets: &[PathBuf],
    output: &Path,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<ArchiveOutcome, String>
where
    F: FnMut(TransferProgress),
{
    if targets.is_empty() {
        return Err("圧縮する項目がありません".to_owned());
    }
    if std::fs::symlink_metadata(output).is_ok() {
        return Err(format!(
            "同じ名前のファイルが既にあります: {}",
            output.display()
        ));
    }
    let parent = match output.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if !parent.is_dir() {
        return Err(format!(
            "保存先のフォルダがありません: {}",
            parent.display()
        ));
    }
    if output.file_name().is_none() {
        return Err("出力ファイル名が不正です".to_owned());
    }
    let Some(scan) = scan_archive_inputs(targets, cancel, &mut on_progress)? else {
        return Ok(ArchiveOutcome::Cancelled);
    };
    if scan.inputs.is_empty() {
        return Err("圧縮できる項目がありません".to_owned());
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(ArchiveOutcome::Cancelled);
    }
    let (temp_path, file) = create_temp_file(parent)?;
    let mut guard = TempFileGuard {
        path: temp_path,
        armed: true,
    };
    let mut items_done = 0usize;
    let mut bytes_done = 0u64;
    on_progress(TransferProgress {
        phase: TransferPhase::Working,
        current: String::new(),
        items_done: 0,
        items_total: scan.inputs.len(),
        bytes_done: 0,
        bytes_total: scan.bytes,
    });
    let cancelled = match format {
        CompressionFormat::Zip => write_zip(
            &scan.inputs,
            file,
            cancel,
            &mut items_done,
            &mut bytes_done,
            scan.bytes,
            &mut on_progress,
        )?,
        CompressionFormat::SevenZ => write_sevenz(
            &scan.inputs,
            file,
            cancel,
            &mut items_done,
            &mut bytes_done,
            scan.bytes,
            &mut on_progress,
        )?,
    };
    if cancelled || cancel.load(Ordering::Relaxed) {
        return Ok(ArchiveOutcome::Cancelled);
    }
    if std::fs::symlink_metadata(output).is_ok() {
        return Err(format!(
            "同じ名前のファイルが既にあります: {}",
            output.display()
        ));
    }
    std::fs::rename(&guard.path, output)
        .map_err(|err| format!("アーカイブを保存できません: {} ({err})", output.display()))?;
    guard.armed = false;
    Ok(ArchiveOutcome::Done {
        files: scan.files,
        dirs: scan.dirs,
        bytes: scan.bytes,
        skipped: scan.skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmpdir(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "spearmint-archive-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn png_bytes() -> Vec<u8> {
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            2,
            2,
            image::Rgba([10, 20, 30, 255]),
        ));
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        bytes
    }

    fn make_zip(path: &Path) {
        let file = File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("dir/hello.txt", options).unwrap();
        writer.write_all(b"hello archive").unwrap();
        writer.start_file("dir/pixel.png", options).unwrap();
        writer.write_all(&png_bytes()).unwrap();
        writer.add_directory("empty/", options).unwrap();
        writer.start_file("top.bin", options).unwrap();
        writer.write_all(&[0u8, 1, 2, 3]).unwrap();
        writer.finish().unwrap();
    }

    #[test]
    fn virtual_locations_round_trip_and_display() {
        let archive = PathBuf::from("/tmp/sample archive.zip");
        let empty = encode_virtual(&archive, &[]);
        assert!(is_virtual(&empty));
        let root = decode_virtual(&empty).unwrap();
        assert_eq!(root.archive, archive);
        assert!(root.inner.is_empty());
        assert!(display_location(&empty).contains("[書庫]"));
        assert_eq!(location_name(&empty), "sample archive.zip");

        let inner = encode_virtual(&archive, &["folder".into(), "a.txt".into()]);
        let decoded = decode_virtual(&inner).unwrap();
        assert_eq!(decoded.inner, vec!["folder", "a.txt"]);
        assert_eq!(
            display_location(&inner),
            "/tmp/sample archive.zip [書庫] > folder > a.txt"
        );
        assert_eq!(location_name(&inner), "a.txt");
        assert_eq!(real_anchor(&inner), Some(PathBuf::from("/tmp")));
        assert!(decode_virtual(Path::new("/tmp/not-virtual")).is_none());
    }

    #[test]
    fn remote_archive_locations_keep_their_remote_display_and_parent() {
        let dir = tmpdir("remote-lzh");
        let cache = dir.join("item.lzh");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lzh/subdir.lzh"),
            &cache,
        )
        .unwrap();
        let origin = crate::remote::encode(
            &crate::remote::parse_target("alice@host:/srv/sample.lzh").unwrap(),
        );
        let root = remote_archive_root(&cache, &origin).unwrap();
        assert!(is_virtual(&root));
        assert!(is_remote_backed(&root));
        assert_eq!(real_anchor(&root), None);
        assert_eq!(display_location(&root), "alice@host:/srv/sample.lzh [書庫]");
        assert_eq!(location_name(&root), "sample.lzh");
        let decoded = decode_virtual(&root).unwrap();
        assert_eq!(decoded.archive, cache);
        assert_eq!(decoded.origin.as_deref(), Some(origin.as_path()));

        let listing = list_virtual(&root).unwrap();
        assert_eq!(listing.entries[0].name, "subdir");
        assert_eq!(
            decode_virtual(&listing.path).unwrap().origin.as_deref(),
            Some(origin.as_path())
        );
        assert_eq!(
            decode_virtual(&listing.entries[0].path)
                .unwrap()
                .origin
                .as_deref(),
            Some(origin.as_path())
        );
        assert_eq!(
            listing.parent,
            crate::remote::parent(&origin),
            "leaving the archive returns to its remote folder"
        );
        let remote_parent = crate::remote::decode(listing.parent.as_deref().unwrap()).unwrap();
        assert_eq!(remote_parent.path, "/srv");

        let nested = listing.entries[0].path.clone();
        let inner = list_virtual(&nested).unwrap();
        assert_eq!(inner.parent.as_deref(), Some(root.as_path()));
        let double_nested = inner.entries[0].path.clone();
        let leaf = list_virtual(&double_nested).unwrap();
        let file_path = leaf.entries[0].path.clone();
        assert_eq!(
            display_location(&file_path),
            "alice@host:/srv/sample.lzh [書庫] > subdir > subdir2 > HELLO.TXT"
        );
        let location = decode_virtual(&file_path).unwrap();
        assert_eq!(read_entry(&location, 64).unwrap().data, b"hello world\n");

        assert!(remote_archive_root(&dir.join("not-an-archive.txt"), &origin).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn member_names_are_sanitized() {
        assert_eq!(
            normalize_member(r"dir\sub\file.txt", false),
            Some((vec!["dir".into(), "sub".into(), "file.txt".into()], false))
        );
        assert_eq!(
            normalize_member("./dir/", false),
            Some((vec!["dir".into()], true))
        );
        assert!(normalize_member("../outside", false).is_none());
        assert!(normalize_member("./", true).is_none());
        // Shift_JIS bytes for "日本.txt"
        let decoded = decode_member_name(b"\x93\xfa\x96\x7b.txt", None);
        assert_eq!(decoded, "日本.txt");
    }

    #[test]
    fn zip_lists_as_virtual_folders_and_reads_entries() {
        let dir = tmpdir("zip");
        let archive = dir.join("sample.zip");
        make_zip(&archive);
        let root = encode_virtual(&archive, &[]);
        let listing = list_virtual(&root).unwrap();
        let names: Vec<_> = listing
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["dir", "empty", "top.bin"]);
        assert_eq!(listing.parent, Some(dir.clone()));
        assert_eq!(
            listing
                .entries
                .iter()
                .find(|e| e.name == "dir")
                .unwrap()
                .kind,
            EntryKind::Directory
        );
        assert_eq!(
            listing
                .entries
                .iter()
                .find(|e| e.name == "top.bin")
                .unwrap()
                .size,
            Some(4)
        );

        let dir_path = encode_virtual(&archive, &["dir".into()]);
        let inner = list_virtual(&dir_path).unwrap();
        let names: Vec<_> = inner
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["hello.txt", "pixel.png"]);
        assert_eq!(inner.parent, Some(root.clone()));

        let location = decode_virtual(&dir_path).unwrap();
        let multi = read_entry(
            &VirtualLocation {
                archive: location.archive.clone(),
                inner: vec!["dir".into(), "hello.txt".into()],
                origin: None,
            },
            1024,
        )
        .unwrap();
        assert_eq!(multi.data, b"hello archive");
        assert_eq!(multi.size, 13);
        assert!(!multi.truncated);

        let prefix = read_entry(
            &VirtualLocation {
                archive: location.archive.clone(),
                inner: vec!["dir".into(), "hello.txt".into()],
                origin: None,
            },
            5,
        )
        .unwrap();
        assert_eq!(prefix.data, b"hello");
        assert!(prefix.truncated);

        let text_path = encode_virtual(&archive, &["dir".into(), "hello.txt".into()]);
        match crate::fs::preview_file(&text_path).unwrap() {
            crate::fs::Preview::Text(text) => {
                assert_eq!(text.text, "hello archive");
                assert_eq!(text.encoding, "UTF-8");
            }
            other => panic!("expected text, got {other:?}"),
        }
        let image_path = encode_virtual(&archive, &["dir".into(), "pixel.png".into()]);
        match crate::fs::preview_file(&image_path).unwrap() {
            crate::fs::Preview::Image(image) => {
                assert_eq!((image.width, image.height), (2, 2));
                assert_eq!(image.pixels.len(), 16);
                assert_eq!(&image.pixels[..4], &[10, 20, 30, 255]);
                assert_eq!(image.format, "PNG");
            }
            other => panic!("expected image, got {other:?}"),
        }
        assert!(list_virtual(&encode_virtual(
            &archive,
            &["dir".into(), "hello.txt".into()]
        ))
        .is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sevenz_lists_and_reads() {
        let dir = tmpdir("7z");
        let src = dir.join("source");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub").join("note.txt"), "七十五").unwrap();
        fs::write(src.join("root.txt"), "root").unwrap();
        let archive = dir.join("sample.7z");
        sevenz_rust2::compress_to_path(&src, &archive).unwrap();

        let root = encode_virtual(&archive, &[]);
        let listing = list_virtual(&root).unwrap();
        let names: Vec<_> = listing
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["root.txt", "sub"]);
        let sub = list_virtual(&encode_virtual(&archive, &["sub".into()])).unwrap();
        assert_eq!(sub.entries[0].name, "note.txt");

        let location = VirtualLocation {
            archive: archive.clone(),
            inner: vec!["sub".into(), "note.txt".into()],
            origin: None,
        };
        let chunk = read_entry(&location, 1024).unwrap();
        assert_eq!(String::from_utf8(chunk.data).unwrap(), "七十五");
        assert_eq!(chunk.size, "七十五".len() as u64);
        let pref = read_entry(&location, 3).unwrap();
        assert!(pref.truncated);
        assert_eq!(pref.data.len(), 3);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn zip_creation_round_trips_and_reports_progress() {
        let dir = tmpdir("create-zip");
        let notes = dir.join("notes.txt");
        fs::write(&notes, "メモ").unwrap();
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("a.txt"), "alpha").unwrap();
        fs::write(sub.join("zero.txt"), "").unwrap();
        let empty = dir.join("empty");
        fs::create_dir(&empty).unwrap();
        let output = dir.join("bundle.zip");
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let outcome = create_archive(
            CompressionFormat::Zip,
            &[notes.clone(), sub.clone(), empty.clone()],
            &output,
            &cancel,
            |progress| events.push(progress),
        )
        .unwrap();
        let expected_bytes = "メモ".len() as u64 + "alpha".len() as u64;
        match outcome {
            ArchiveOutcome::Done {
                files,
                dirs,
                bytes,
                skipped,
            } => {
                assert_eq!(files, 3);
                assert_eq!(dirs, 2);
                assert_eq!(bytes, expected_bytes);
                assert_eq!(skipped, 0);
            }
            ArchiveOutcome::Cancelled => panic!("unexpected cancellation"),
        }
        assert!(events.iter().any(|p| p.phase == TransferPhase::Scanning));
        assert_eq!(
            events
                .iter()
                .rfind(|p| p.phase == TransferPhase::Working)
                .map(|p| (p.items_done, p.items_total, p.bytes_total)),
            Some((5, 5, expected_bytes))
        );
        assert!(output.is_file());
        assert!(!fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".spearmint-archive-")));

        let root = list_virtual(&encode_virtual(&output, &[])).unwrap();
        let mut names: Vec<_> = root.entries.iter().map(|e| e.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["empty", "notes.txt", "sub"]);
        let notes_chunk = read_entry(
            &VirtualLocation {
                archive: output.clone(),
                inner: vec!["notes.txt".into()],
                origin: None,
            },
            1024,
        )
        .unwrap();
        assert_eq!(notes_chunk.data, "メモ".as_bytes());
        let notes_location = VirtualLocation {
            archive: output.clone(),
            inner: vec!["notes.txt".into()],
            origin: None,
        };
        let partial = read_entry_range(&notes_location, 3, 2).unwrap();
        assert_eq!(partial.data, &"メモ".as_bytes()[3..5]);
        assert!(partial.truncated);
        assert!(read_entry_range(&notes_location, notes_chunk.size, 8)
            .unwrap()
            .data
            .is_empty());
        let sub_chunk = read_entry(
            &VirtualLocation {
                archive: output.clone(),
                inner: vec!["sub".into(), "a.txt".into()],
                origin: None,
            },
            1024,
        )
        .unwrap();
        assert_eq!(sub_chunk.data, b"alpha");
        let zero = read_entry(
            &VirtualLocation {
                archive: output.clone(),
                inner: vec!["sub".into(), "zero.txt".into()],
                origin: None,
            },
            1024,
        )
        .unwrap();
        assert!(zero.data.is_empty());
        assert!(list_virtual(&encode_virtual(&output, &["empty".into()]))
            .unwrap()
            .entries
            .is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sevenz_creation_round_trips() {
        let dir = tmpdir("create-7z");
        let src = dir.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("日本語.txt"), "七十五").unwrap();
        fs::write(src.join("zero.txt"), "").unwrap();
        let output = dir.join("bundle.7z");
        let cancel = AtomicBool::new(false);
        let outcome = create_archive(
            CompressionFormat::SevenZ,
            std::slice::from_ref(&src),
            &output,
            &cancel,
            |_| {},
        )
        .unwrap();
        match outcome {
            ArchiveOutcome::Done {
                files,
                dirs,
                bytes,
                skipped,
            } => {
                assert_eq!(files, 2);
                assert_eq!(dirs, 2);
                assert_eq!(bytes, "七十五".len() as u64);
                assert_eq!(skipped, 0);
            }
            ArchiveOutcome::Cancelled => panic!("unexpected cancellation"),
        }
        let root = list_virtual(&encode_virtual(&output, &[])).unwrap();
        assert_eq!(root.entries.len(), 1);
        assert_eq!(root.entries[0].name, "src");
        let inner = list_virtual(&encode_virtual(&output, &["src".into()])).unwrap();
        let mut names: Vec<_> = inner.entries.iter().map(|e| e.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["sub", "zero.txt", "日本語.txt"]);
        let location = VirtualLocation {
            archive: output,
            inner: vec!["src".into(), "日本語.txt".into()],
            origin: None,
        };
        let chunk = read_entry(&location, 1024).unwrap();
        assert_eq!(chunk.data, "七十五".as_bytes());
        let partial = read_entry_range(&location, 3, 4).unwrap();
        assert_eq!(partial.data, &"七十五".as_bytes()[3..7]);
        assert!(partial.truncated);
        assert!(read_entry_range(&location, chunk.size, 8)
            .unwrap()
            .data
            .is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn archive_names_follow_format_and_avoid_collisions() {
        let dir = tmpdir("create-names");
        let notes = dir.join("notes.txt");
        fs::write(&notes, "x").unwrap();
        assert_eq!(
            default_archive_name(std::slice::from_ref(&notes), &dir, CompressionFormat::Zip),
            "notes.zip"
        );
        assert_eq!(
            default_archive_name(
                std::slice::from_ref(&notes),
                &dir,
                CompressionFormat::SevenZ
            ),
            "notes.7z"
        );
        fs::write(dir.join("notes.zip"), "old").unwrap();
        assert_eq!(
            default_archive_name(std::slice::from_ref(&notes), &dir, CompressionFormat::Zip),
            "notes (2).zip"
        );
        let bundle = dir.join("bundle.zip");
        fs::write(&bundle, "old").unwrap();
        assert_eq!(
            default_archive_name(std::slice::from_ref(&bundle), &dir, CompressionFormat::Zip),
            "bundle (2).zip"
        );
        let folder = dir.join("photos");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("a.jpg"), "x").unwrap();
        fs::write(folder.join("b.jpg"), "y").unwrap();
        assert_eq!(
            default_archive_name(
                &[folder.join("a.jpg"), folder.join("b.jpg")],
                &folder,
                CompressionFormat::Zip
            ),
            "photos.zip"
        );
        assert_eq!(
            normalize_archive_name("backup", CompressionFormat::SevenZ).unwrap(),
            "backup.7z"
        );
        assert_eq!(
            normalize_archive_name("backup.zip", CompressionFormat::SevenZ).unwrap(),
            "backup.7z"
        );
        assert_eq!(
            normalize_archive_name("backup.7z", CompressionFormat::Zip).unwrap(),
            "backup.zip"
        );
        assert!(normalize_archive_name("bad/name", CompressionFormat::Zip).is_err());
        assert!(normalize_archive_name("  ", CompressionFormat::Zip).is_err());
        assert_eq!(
            display_archive_name("backup.zip", CompressionFormat::SevenZ),
            "backup.7z"
        );
        assert_eq!(
            display_archive_name("backup", CompressionFormat::Zip),
            "backup.zip"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn archive_creation_refuses_existing_output_and_honours_cancel() {
        let dir = tmpdir("create-guards");
        let source = dir.join("a.txt");
        fs::write(&source, "a").unwrap();
        let existing = dir.join("bundle.zip");
        fs::write(&existing, "keep").unwrap();
        let cancel = AtomicBool::new(false);
        assert!(create_archive(
            CompressionFormat::Zip,
            std::slice::from_ref(&source),
            &existing,
            &cancel,
            |_| {},
        )
        .is_err());
        assert_eq!(fs::read_to_string(&existing).unwrap(), "keep");

        let output = dir.join("cancelled.zip");
        cancel.store(true, Ordering::Relaxed);
        let outcome = create_archive(
            CompressionFormat::Zip,
            std::slice::from_ref(&source),
            &output,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(matches!(outcome, ArchiveOutcome::Cancelled));
        assert!(!output.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    fn make_rar(path: &Path, legacy: bool) {
        let mut writer = if legacy {
            rar_rs::ArchiveWriter::create_with(
                path,
                rar_rs::WriterOptions::new().compression(rar_rs::ArchiveVersion::V29),
            )
            .unwrap()
        } else {
            rar_rs::ArchiveWriter::create(path).unwrap()
        };
        writer
            .add_bytes("dir/hello.txt", b"hello from rar\n")
            .unwrap();
        writer
            .add_bytes("日本語.txt", "日本語の内容".as_bytes())
            .unwrap();
        writer.add_bytes("dir/pixel.png", &png_bytes()).unwrap();
        writer.add_bytes("top.bin", b"0123456789abcdef").unwrap();
        writer.finish().unwrap();
    }

    #[test]
    fn rar5_lists_nested_members_and_reads_bounded_ranges() {
        let dir = tmpdir("rar5");
        let archive = dir.join("sample.rar");
        make_rar(&archive, false);
        assert_eq!(format_for(&archive), Some(ArchiveFormat::Rar));
        assert!(is_archive(&archive));

        let root = encode_virtual(&archive, &[]);
        let listing = list_virtual(&root).unwrap();
        let mut names: Vec<&str> = listing
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        names.sort();
        assert_eq!(names, ["dir", "top.bin", "日本語.txt"]);
        let dir_entry = listing
            .entries
            .iter()
            .find(|entry| entry.name == "dir")
            .unwrap();
        assert_eq!(dir_entry.kind, EntryKind::Directory);
        let top_entry = listing
            .entries
            .iter()
            .find(|entry| entry.name == "top.bin")
            .unwrap();
        assert_eq!(top_entry.size, Some(16));
        assert!(top_entry.modified.is_some());

        let inner_path = encode_virtual(&archive, &["dir".into()]);
        let inner = list_virtual(&inner_path).unwrap();
        let mut names: Vec<&str> = inner
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        names.sort();
        assert_eq!(names, ["hello.txt", "pixel.png"]);

        let location = VirtualLocation {
            archive: archive.clone(),
            inner: vec!["dir".into(), "hello.txt".into()],
            origin: None,
        };
        let full = read_entry(&location, 1024).unwrap();
        assert_eq!(full.data, b"hello from rar\n");
        assert_eq!(full.size, 15);
        assert!(!full.truncated);
        let partial = read_entry_range(&location, 6, 4).unwrap();
        assert_eq!(partial.data, b"from");
        assert!(partial.truncated);
        let tail = read_entry_range(&location, 11, 100).unwrap();
        assert_eq!(tail.data, b"rar\n");
        assert!(!tail.truncated);
        assert!(read_entry_range(&location, full.size, 8)
            .unwrap()
            .data
            .is_empty());

        let unicode = VirtualLocation {
            archive,
            inner: vec!["日本語.txt".into()],
            origin: None,
        };
        assert_eq!(
            read_entry(&unicode, 1024).unwrap().data,
            "日本語の内容".as_bytes()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_rar_lists_and_reads() {
        let dir = tmpdir("rar4");
        let archive = dir.join("legacy.rar");
        make_rar(&archive, true);
        let listing = list_virtual(&encode_virtual(&archive, &[])).unwrap();
        let mut names: Vec<&str> = listing
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        names.sort();
        assert_eq!(names, ["dir", "top.bin", "日本語.txt"]);
        let location = VirtualLocation {
            archive,
            inner: vec!["dir".into(), "hello.txt".into()],
            origin: None,
        };
        let chunk = read_entry_range(&location, 5, 4).unwrap();
        assert_eq!(chunk.data, b" fro");
        assert!(chunk.truncated);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn real_rar5_compressed_fixture_lists_and_reads_ranges() {
        let archive =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rar/rar5_m3_default.rar");
        assert_eq!(format_for(&archive), Some(ArchiveFormat::Rar));
        let root = encode_virtual(&archive, &[]);
        let listing = list_virtual(&root).unwrap();
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].name, "bigtext_64k.bin");
        assert_eq!(listing.entries[0].size, Some(65_536));
        assert_eq!(listing.entries[0].kind, EntryKind::File);

        let location = VirtualLocation {
            archive,
            inner: vec!["bigtext_64k.bin".into()],
            origin: None,
        };
        let full = read_entry(&location, 70_000).unwrap();
        assert_eq!(full.size, 65_536);
        assert_eq!(full.data.len(), 65_536);
        assert!(!full.truncated);
        assert!(full
            .data
            .starts_with(b"amet dolor sed sit et labore et incididunt adipiscing"));
        assert!(full
            .data
            .ends_with(b"adipiscing sit sit ipsum eiusmod adipiscing do ut et "));
        assert_eq!(read_entry(&location, 64).unwrap().data, &full.data[..64]);
        let middle = read_entry_range(&location, 5_000, 123).unwrap();
        assert_eq!(middle.data, &full.data[5_000..5_123]);
        assert!(middle.truncated);
        let tail = read_entry_range(&location, 65_000, 1_000).unwrap();
        assert_eq!(tail.data, &full.data[65_000..]);
        assert!(!tail.truncated);
    }

    #[test]
    fn lzh_level0_lh5_lists_reads_and_previews() {
        let archive = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lzh/lh5.lzh");
        assert_eq!(format_for(&archive), Some(ArchiveFormat::Lzh));
        assert!(is_archive(&archive));
        let root = encode_virtual(&archive, &[]);
        let listing = list_virtual(&root).unwrap();
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].name, "GPL-2");
        assert_eq!(listing.entries[0].size, Some(18_092));
        assert_eq!(listing.entries[0].kind, EntryKind::File);
        assert!(listing.entries[0].modified.is_some());

        let location = VirtualLocation {
            archive: archive.clone(),
            inner: vec!["GPL-2".into()],
            origin: None,
        };
        let full = read_entry(&location, 20_000).unwrap();
        assert_eq!(full.size, full.data.len() as u64);
        assert!(!full.truncated);
        assert!(full
            .data
            .starts_with(b"                    GNU GENERAL PUBLIC LICENSE"));
        let partial = read_entry_range(&location, 100, 32).unwrap();
        assert_eq!(partial.data, &full.data[100..132]);
        assert!(partial.truncated);
        let tail = read_entry_range(&location, 18_060, 100).unwrap();
        assert_eq!(tail.data, &full.data[18_060..]);
        assert!(!tail.truncated);
        assert!(read_entry_range(&location, full.size, 8)
            .unwrap()
            .data
            .is_empty());
        let virtual_path = encode_virtual(&archive, &["GPL-2".into()]);
        match crate::fs::preview_file(&virtual_path).unwrap() {
            crate::fs::Preview::Text(text) => {
                assert!(text
                    .text
                    .starts_with("                    GNU GENERAL PUBLIC LICENSE"));
            }
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn lzh_level2_extended_paths_and_shift_jis_names() {
        let archive = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lzh/subdir.lzh");
        let root = list_virtual(&encode_virtual(&archive, &[])).unwrap();
        assert_eq!(
            root.entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["subdir"]
        );
        assert_eq!(root.entries[0].kind, EntryKind::Directory);
        let level1 = list_virtual(&encode_virtual(&archive, &["subdir".into()])).unwrap();
        assert_eq!(level1.entries[0].name, "subdir2");
        assert_eq!(level1.entries[0].kind, EntryKind::Directory);
        let level2 = list_virtual(&encode_virtual(
            &archive,
            &["subdir".into(), "subdir2".into()],
        ))
        .unwrap();
        assert_eq!(level2.entries[0].name, "HELLO.TXT");
        assert_eq!(level2.entries[0].size, Some(12));
        let location = VirtualLocation {
            archive,
            inner: vec!["subdir".into(), "subdir2".into(), "HELLO.TXT".into()],
            origin: None,
        };
        assert_eq!(read_entry(&location, 64).unwrap().data, b"hello world\n");

        let header = delharc::LhaHeader {
            filename: b"\x93\xfa\x96\x7b.txt".to_vec().into_boxed_slice(),
            ..delharc::LhaHeader::default()
        };
        let (parts, is_dir) = lha_header_member(&header).unwrap();
        assert_eq!(parts, ["日本.txt"]);
        assert!(!is_dir);
        assert!(!lha_header_member(&delharc::LhaHeader {
            filename: b"../outside.txt".to_vec().into_boxed_slice(),
            ..delharc::LhaHeader::default()
        })
        .is_some());
    }

    #[test]
    fn archive_extensions_are_recognized_case_insensitively() {
        for (name, format) in [
            ("BOOK.RAR", ArchiveFormat::Rar),
            ("game.LZH", ArchiveFormat::Lzh),
            ("disk.LHA", ArchiveFormat::Lzh),
        ] {
            assert_eq!(format_for(Path::new(name)), Some(format));
        }
        assert_eq!(format_for(Path::new("not.rar.txt")), None);
    }

    #[test]
    fn tar_gz_lists_and_reads() {
        let dir = tmpdir("targz");
        let src = dir.join("source");
        fs::create_dir_all(src.join("folder")).unwrap();
        fs::write(src.join("folder").join("a.txt"), "tar contents").unwrap();
        let archive = dir.join("sample.tar.gz");
        {
            let file = File::create(&archive).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            builder.append_dir_all("root", &src).unwrap();
            builder.finish().unwrap();
        }
        let root = encode_virtual(&archive, &[]);
        let listing = list_virtual(&root).unwrap();
        assert_eq!(listing.entries[0].name, "root");
        let folder = encode_virtual(&archive, &["root".into(), "folder".into()]);
        let inner = list_virtual(&folder).unwrap();
        assert_eq!(inner.entries[0].name, "a.txt");
        let location = VirtualLocation {
            archive,
            inner: vec!["root".into(), "folder".into(), "a.txt".into()],
            origin: None,
        };
        let chunk = read_entry(&location, 1024).unwrap();
        assert_eq!(chunk.data, b"tar contents");
        let partial = read_entry_range(&location, 4, 3).unwrap();
        assert_eq!(partial.data, b"con");
        assert!(partial.truncated);
        fs::remove_dir_all(dir).unwrap();
    }
}
