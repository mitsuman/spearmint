//! Read-only archive browsing exposed as virtual directories.
//!
//! A virtual location is encoded into a `PathBuf` (so the rest of the filer can
//! keep using `PathBuf` for cursor and mark identity) and decoded whenever a
//! folder listing or a file preview needs the bytes behind it. Nothing in this
//! module writes to an archive.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{Local, TimeZone};
use encoding_rs::SHIFT_JIS;
use serde::{Deserialize, Serialize};

use crate::fs::{natural_sort_key, Entry, EntryKind, Listing};

const VFS_PREFIX: &str = "spearmint-vfs://";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    SevenZ,
    Tar,
    TarGz,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VirtualLocation {
    pub archive: PathBuf,
    pub inner: Vec<String>,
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
}

pub fn format_for(path: &Path) -> Option<ArchiveFormat> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    if name.ends_with(".zip") || name.ends_with(".jar") || name.ends_with(".cbz") {
        Some(ArchiveFormat::Zip)
    } else if name.ends_with(".7z") {
        Some(ArchiveFormat::SevenZ)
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

pub fn encode_virtual(archive: &Path, inner: &[String]) -> PathBuf {
    let wire = WireLocation {
        archive: archive.to_string_lossy().into_owned(),
        inner: inner.to_vec(),
    };
    let json = serde_json::to_vec(&wire).unwrap_or_default();
    PathBuf::from(format!("{VFS_PREFIX}{}", URL_SAFE_NO_PAD.encode(json)))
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
    Some(VirtualLocation {
        archive: PathBuf::from(wire.archive),
        inner,
    })
}

pub fn is_virtual(path: &Path) -> bool {
    decode_virtual(path).is_some()
}

/// A human-readable version of a real or virtual location.
pub fn display_location(path: &Path) -> String {
    if let Some(location) = decode_virtual(path) {
        if location.inner.is_empty() {
            format!("{} [書庫]", location.archive.display())
        } else {
            format!(
                "{} [書庫] > {}",
                location.archive.display(),
                location.inner.join(" > ")
            )
        }
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// A short label (last path component, or the archive name at the archive root).
pub fn location_name(path: &Path) -> String {
    if let Some(location) = decode_virtual(path) {
        location
            .inner
            .last()
            .cloned()
            .or_else(|| {
                location
                    .archive
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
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
    if let Some(location) = decode_virtual(path) {
        location.archive.parent().map(Path::to_path_buf)
    } else {
        Some(path.to_path_buf())
    }
}

/// Entering a real archive file: produce the virtual root locations.
pub fn archive_root(path: &Path) -> Option<PathBuf> {
    is_archive(path).then(|| encode_virtual(path, &[]))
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

fn collect_entries(path: &Path, format: ArchiveFormat) -> Result<Vec<RawEntry>, String> {
    match format {
        ArchiveFormat::Zip => collect_zip_entries(path),
        ArchiveFormat::SevenZ => collect_7z_entries(path),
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
                path: encode_virtual(&location.archive, &inner),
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
        location.archive.parent().map(Path::to_path_buf)
    } else {
        Some(encode_virtual(
            &location.archive,
            &prefix[..prefix.len().saturating_sub(1)],
        ))
    };

    Ok(Listing {
        path: encode_virtual(&location.archive, prefix),
        parent,
        entries,
        disk: None,
    })
}

fn zip_read_entry(location: &VirtualLocation, max_bytes: usize) -> Result<ArchiveChunk, String> {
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
    let entry = archive
        .by_index(index)
        .map_err(|e| archive_read_error(path, e))?;
    let mut data = Vec::with_capacity(size.min(max_bytes as u64) as usize);
    entry
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|e| archive_read_error(path, e))?;
    let truncated = size > max_bytes as u64;
    if data.len() > max_bytes {
        data.truncate(max_bytes);
    }
    Ok(ArchiveChunk {
        data,
        size,
        truncated,
    })
}

fn sevenz_read_entry(location: &VirtualLocation, max_bytes: usize) -> Result<ArchiveChunk, String> {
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
        let mut data = Vec::new();
        input.take(max_bytes as u64 + 1).read_to_end(&mut data)?;
        let truncated = size > max_bytes as u64;
        if data.len() > max_bytes {
            data.truncate(max_bytes);
        }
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
    max_bytes: usize,
) -> Result<ArchiveChunk, String> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive.entries().map_err(|e| archive_read_error(path, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| archive_read_error(path, e))?;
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
        let mut data = Vec::new();
        entry
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|e| archive_read_error(path, e))?;
        let truncated = size > max_bytes as u64;
        if data.len() > max_bytes {
            data.truncate(max_bytes);
        }
        return Ok(ArchiveChunk {
            data,
            size,
            truncated,
        });
    }
    Err("書庫内にファイルが見つかりません".to_owned())
}

/// Read the first `max_bytes` of a member. `size` and `truncated` describe the
/// full member, not the returned prefix.
pub fn read_entry(location: &VirtualLocation, max_bytes: usize) -> Result<ArchiveChunk, String> {
    if location.inner.is_empty() {
        return Err("書庫のルートはファイルではありません".to_owned());
    }
    let format = format_for(&location.archive)
        .ok_or_else(|| format!("対応していない書庫形式です: {}", location.archive.display()))?;
    match format {
        ArchiveFormat::Zip => zip_read_entry(location, max_bytes),
        ArchiveFormat::SevenZ => sevenz_read_entry(location, max_bytes),
        ArchiveFormat::Tar => {
            let file = File::open(&location.archive)
                .map_err(|e| archive_read_error(&location.archive, e))?;
            tar_read_entry(file, &location.archive, &location.inner, max_bytes)
        }
        ArchiveFormat::TarGz => {
            let file = File::open(&location.archive)
                .map_err(|e| archive_read_error(&location.archive, e))?;
            tar_read_entry(
                flate2::read::GzDecoder::new(file),
                &location.archive,
                &location.inner,
                max_bytes,
            )
        }
    }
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
        let chunk = read_entry(
            &VirtualLocation {
                archive,
                inner: vec!["root".into(), "folder".into(), "a.txt".into()],
            },
            1024,
        )
        .unwrap();
        assert_eq!(chunk.data, b"tar contents");
        fs::remove_dir_all(dir).unwrap();
    }
}
