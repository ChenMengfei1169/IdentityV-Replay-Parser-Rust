//! A deliberately small ZIP reader and writer.
//!
//! The archives only ever hold stored or deflated entries with ASCII or UTF-8
//! names, so the implementation covers exactly that subset while keeping the
//! byte layout of a CPython zip file archive: the neutral 1980-01-01 timestamp,
//! the UTF-8 name flag, and an entry order that follows the directory walk.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[cfg(not(feature = "native-deflate"))]
use flate2::Compression;
#[cfg(not(feature = "native-deflate"))]
use flate2::write::DeflateEncoder;
use rayon::prelude::*;

use crate::text::{path_from_utf8, path_to_utf8};

const LOCAL_HEADER_SIG: u32 = 0x0403_4b50;
const CENTRAL_HEADER_SIG: u32 = 0x0201_4b50;
const END_OF_CENTRAL_SIG: u32 = 0x0605_4b50;

/// The neutral DOS date CPython writes when the timestamp is not meaningful.
const NEUTRAL_DOS_DATE: u16 = 0x0021;

/// A ZIP failure rendered as the message the CLI prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipError {
    pub message: String,
}

impl ZipError {
    pub fn new(message: impl Into<String>) -> ZipError {
        ZipError {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ZipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ZipError {}

pub type ZipResult<T> = Result<T, ZipError>;

// --- little endian helpers --------------------------------------------------

fn read_u16(data: &[u8], offset: usize) -> ZipResult<u16> {
    if offset + 2 > data.len() {
        return Err(ZipError::new("unexpected end of ZIP data"));
    }
    Ok(u16::from_le_bytes([data[offset], data[offset + 1]]))
}

fn read_u32(data: &[u8], offset: usize) -> ZipResult<u32> {
    if offset + 4 > data.len() {
        return Err(ZipError::new("unexpected end of ZIP data"));
    }
    Ok(u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ]))
}

fn append_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn append_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn write_file(path: &Path, bytes: &[u8]) -> ZipResult<()> {
    let mut stream = File::create(path)
        .map_err(|_| ZipError::new(format!("cannot write {}", path_to_utf8(path))))?;
    stream
        .write_all(bytes)
        .map_err(|_| ZipError::new(format!("failed to write {}", path_to_utf8(path))))?;
    Ok(())
}

fn read_whole_file(path: &Path) -> ZipResult<Vec<u8>> {
    let mut stream = open_file(path)?;
    let size = stream
        .metadata()
        .map_err(|_| ZipError::new(format!("cannot size {}", path_to_utf8(path))))?
        .len();
    let mut content = Vec::with_capacity(size as usize);
    stream
        .read_to_end(&mut content)
        .map_err(|_| ZipError::new(format!("cannot read {}", path_to_utf8(path))))?;
    Ok(content)
}

fn open_file(path: &Path) -> ZipResult<File> {
    File::open(path).map_err(|_| ZipError::new(format!("cannot open {}", path_to_utf8(path))))
}

fn make_parent_dirs(path: &Path) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
}

// --- codec ------------------------------------------------------------------

/// CRC-32 as used by ZIP, including an empty-input run.
pub fn zip_crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

/// Raw deflate, the window the ZIP format expects.
#[cfg(feature = "native-deflate")]
pub fn zlib_deflate(input: &[u8], level: u32) -> ZipResult<Vec<u8>> {
    use std::cell::RefCell;

    use libdeflater::{CompressionLvl, Compressor};

    thread_local! {
        // Creating a compressor allocates its match-finding workspace, so each
        // worker keeps one alive and only rebuilds it when the level changes.
        static COMPRESSOR: RefCell<Option<(u32, Compressor, Vec<u8>)>> = const { RefCell::new(None) };
    }

    COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        let needs_new = !matches!(slot.as_ref(), Some((stored, _, _)) if *stored == level);
        if needs_new {
            let compression_level = CompressionLvl::new(level as i32)
                .map_err(|_| ZipError::new("invalid deflate level"))?;
            *slot = Some((level, Compressor::new(compression_level), Vec::new()));
        }
        let (_, compressor, buffer) = slot.as_mut().expect("compressor just installed");
        let bound = compressor.deflate_compress_bound(input.len());
        if buffer.len() < bound {
            buffer.resize(bound, 0);
        }
        let written = compressor
            .deflate_compress(input, &mut buffer[..bound])
            .map_err(|_| ZipError::new("deflate failed"))?;
        Ok(buffer[..written].to_vec())
    })
}

/// Raw deflate, the window the ZIP format expects.
#[cfg(not(feature = "native-deflate"))]
pub fn zlib_deflate(input: &[u8], level: u32) -> ZipResult<Vec<u8>> {
    // Replay payloads land around 1/30 of their input size, so a 1/16 estimate
    // almost always fits in a single allocation instead of growing four times.
    let mut encoder = DeflateEncoder::new(
        Vec::with_capacity(input.len() / 16 + 64),
        Compression::new(level),
    );
    encoder
        .write_all(input)
        .map_err(|_| ZipError::new("deflate failed"))?;
    encoder
        .finish()
        .map_err(|_| ZipError::new("deflate failed"))
}

/// Raw inflate.
pub fn zlib_inflate(input: &[u8]) -> ZipResult<Vec<u8>> {
    let mut decoder = flate2::read::DeflateDecoder::new(input);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|_| ZipError::new("inflate failed"))?;
    Ok(out)
}

/// The compression level CPython and zlib call the default.
pub const DEFAULT_LEVEL: u32 = 6;

// --- reader -----------------------------------------------------------------

/// One central directory record.
#[derive(Debug, Clone, Default)]
pub struct ZipEntry {
    pub name: String,
    pub method: u16,
    pub dos_time: u16,
    pub dos_date: u16,
    pub crc32: u32,
    pub compressed_size: u32,
    pub uncompressed_size: u32,
    pub external_attr: u32,
    pub local_header_offset: u32,
}

impl ZipEntry {
    pub fn is_directory(&self) -> bool {
        self.name.ends_with('/')
    }
}

/// Reads an archive that is already fully in memory.
pub struct ZipReader {
    data: Vec<u8>,
    entries: Vec<ZipEntry>,
}

impl ZipReader {
    pub fn open(path: &Path) -> ZipResult<ZipReader> {
        ZipReader::from_bytes(read_whole_file(path)?)
    }

    pub fn from_bytes(data: Vec<u8>) -> ZipResult<ZipReader> {
        let mut reader = ZipReader {
            data,
            entries: Vec::new(),
        };
        reader.parse_central_directory()?;
        Ok(reader)
    }

    pub fn entries(&self) -> &[ZipEntry] {
        &self.entries
    }

    fn parse_central_directory(&mut self) -> ZipResult<()> {
        if self.data.len() < 22 {
            return Err(ZipError::new("not a ZIP archive (too small)"));
        }
        // The end record sits in the last 22 bytes plus at most a 64 KiB comment.
        let max_back = self.data.len().min(22 + 65535);
        let mut eocd: Option<usize> = None;
        for i in 0..max_back.saturating_sub(3) {
            if i + 4 > max_back {
                break;
            }
            let offset = self.data.len() - 4 - i;
            if read_u32(&self.data, offset)? == END_OF_CENTRAL_SIG {
                eocd = Some(offset);
                break;
            }
        }
        let base = eocd.ok_or_else(|| {
            ZipError::new("not a ZIP archive (no end-of-central-directory record)")
        })?;
        let entry_count = read_u16(&self.data, base + 10)?;
        let directory_offset = read_u32(&self.data, base + 16)? as usize;

        let mut cursor = directory_offset;
        self.entries.reserve(entry_count as usize);
        for _ in 0..entry_count {
            if read_u32(&self.data, cursor)? != CENTRAL_HEADER_SIG {
                return Err(ZipError::new("corrupt ZIP central directory"));
            }
            let name_len = read_u16(&self.data, cursor + 28)? as usize;
            let extra_len = read_u16(&self.data, cursor + 30)? as usize;
            let comment_len = read_u16(&self.data, cursor + 32)? as usize;
            if cursor + 46 + name_len > self.data.len() {
                return Err(ZipError::new(
                    "corrupt ZIP central directory (name out of range)",
                ));
            }
            let entry = ZipEntry {
                method: read_u16(&self.data, cursor + 10)?,
                dos_time: read_u16(&self.data, cursor + 12)?,
                dos_date: read_u16(&self.data, cursor + 14)?,
                crc32: read_u32(&self.data, cursor + 16)?,
                compressed_size: read_u32(&self.data, cursor + 20)?,
                uncompressed_size: read_u32(&self.data, cursor + 24)?,
                external_attr: read_u32(&self.data, cursor + 38)?,
                local_header_offset: read_u32(&self.data, cursor + 42)?,
                name: String::from_utf8_lossy(&self.data[cursor + 46..cursor + 46 + name_len])
                    .into_owned(),
            };
            self.entries.push(entry);
            cursor += 46 + name_len + extra_len + comment_len;
        }
        Ok(())
    }

    /// The stored bytes of one entry, inflated when needed.
    pub fn read(&self, entry: &ZipEntry) -> ZipResult<Vec<u8>> {
        let payload = self.payload(entry)?;
        match entry.method {
            0 => Ok(payload.to_vec()),
            8 => zlib_inflate(payload),
            other => Err(ZipError::new(format!(
                "unsupported ZIP compression method {} for {}",
                other, entry.name
            ))),
        }
    }

    pub fn find(&self, name: &str) -> Option<&ZipEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    /// Unpack every entry below target, creating the directories it needs.
    pub fn extract_to(&self, target: &Path) -> ZipResult<ExtractStats> {
        // Directories first (they are few), then every file inflated on the
        // thread pool. Inflate is a pure function of the stored bytes and each
        // entry owns a distinct destination, so parallelism cannot change the
        // extracted tree.
        let mut stats = ExtractStats::default();
        for entry in &self.entries {
            if entry.is_directory() {
                let _ = std::fs::create_dir_all(target.join(path_from_utf8(&entry.name)));
                stats.directories += 1;
            }
        }
        for entry in &self.entries {
            if !entry.is_directory() {
                let destination = target.join(path_from_utf8(&entry.name));
                make_parent_dirs(&destination);
            }
        }

        let files: Vec<&ZipEntry> = self.entries.iter().filter(|e| !e.is_directory()).collect();
        let results: Vec<ZipResult<u64>> = files
            .par_iter()
            .map(|entry| self.extract_entry(entry, target))
            .collect();
        for result in results {
            stats.bytes += result?;
            stats.files += 1;
        }
        Ok(stats)
    }

    /// Inflate one member straight into its destination file.
    fn extract_entry(&self, entry: &ZipEntry, target: &Path) -> ZipResult<u64> {
        let payload = self.payload(entry)?;
        let destination = target.join(path_from_utf8(&entry.name));
        let mut out = File::create(&destination)
            .map_err(|_| ZipError::new(format!("cannot write {}", path_to_utf8(&destination))))?;
        let written = match entry.method {
            0 => {
                out.write_all(payload).map_err(|_| {
                    ZipError::new(format!("failed to write {}", path_to_utf8(&destination)))
                })?;
                payload.len() as u64
            }
            8 => {
                let mut decoder = flate2::read::DeflateDecoder::new(payload);
                std::io::copy(&mut decoder, &mut out)
                    .map_err(|_| ZipError::new(format!("failed to extract {}", entry.name)))?
            }
            other => {
                return Err(ZipError::new(format!(
                    "unsupported ZIP compression method {} for {}",
                    other, entry.name
                )));
            }
        };
        Ok(written)
    }

    /// The raw stored bytes of one entry (still deflated for method 8).
    fn payload(&self, entry: &ZipEntry) -> ZipResult<&[u8]> {
        let header = entry.local_header_offset as usize;
        if header + 30 > self.data.len() || read_u32(&self.data, header)? != LOCAL_HEADER_SIG {
            return Err(ZipError::new(format!(
                "corrupt ZIP local header for {}",
                entry.name
            )));
        }
        let name_len = read_u16(&self.data, header + 26)? as usize;
        let extra_len = read_u16(&self.data, header + 28)? as usize;
        let start = header + 30 + name_len + extra_len;
        let end = start + entry.compressed_size as usize;
        if end > self.data.len() {
            return Err(ZipError::new(format!(
                "truncated ZIP entry: {}",
                entry.name
            )));
        }
        Ok(&self.data[start..end])
    }
}

/// Counters reported after an extraction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtractStats {
    pub files: usize,
    pub directories: usize,
    pub bytes: u64,
}

// --- writer -----------------------------------------------------------------

/// Write one prepared file: read, checksum and compress it.
struct PreparedFile {
    method: u16,
    crc32: u32,
    size: usize,
    stored: Vec<u8>,
}

/// A finished member, ready to be appended to an archive. Exporting many
/// archives at once flattens every file of every replay into one job list, and
/// this is the value that comes back from a worker.
#[derive(Debug, Clone)]
pub struct PreparedEntry {
    pub name: String,
    pub method: u16,
    pub crc32: u32,
    pub size: usize,
    pub stored: Vec<u8>,
}

fn prepare_file(path: &Path) -> ZipResult<PreparedFile> {
    // Read the file in one go, then checksum and deflate the buffer. Feeding the
    // compressor in 256 KiB chunks looked cheaper but measured 25-40% slower on
    // this data: zlib restarts its match search at every flush boundary, so the
    // long repeated blocks stop matching across chunks.
    let content = read_whole_file(path)?;
    if content.is_empty() {
        return Ok(PreparedFile {
            method: 0,
            crc32: 0,
            size: 0,
            stored: Vec::new(),
        });
    }
    Ok(PreparedFile {
        method: 8,
        crc32: zip_crc32(&content),
        size: content.len(),
        stored: zlib_deflate(&content, DEFAULT_LEVEL)?,
    })
}

/// Collects entries in memory and writes the archive on close.
pub struct ZipWriter {
    path: PathBuf,
    body: Vec<u8>,
    directory: Vec<u8>,
    entries: Vec<ZipEntry>,
    closed: bool,
}

impl ZipWriter {
    pub fn create(path: impl Into<PathBuf>) -> ZipWriter {
        let path = path.into();
        make_parent_dirs(&path);
        ZipWriter {
            path,
            body: Vec::new(),
            directory: Vec::new(),
            entries: Vec::new(),
            closed: false,
        }
    }

    /// Append the whole tree below source_root under the given archive prefix.
    ///
    /// The tree is walked first so the entry order stays reproducible, then the
    /// files are read and compressed in parallel: deflate is a pure function, so
    /// the produced bytes do not depend on how the work is spread across threads.
    pub fn add_directory_tree(&mut self, source_root: &Path, prefix: &str) -> ZipResult<usize> {
        let mut pending: Vec<(String, PathBuf)> = Vec::new();
        collect_tree(source_root, source_root, prefix, &mut pending);

        let prepared: Vec<ZipResult<PreparedFile>> = pending
            .par_iter()
            .map(|(_, path)| prepare_file(path))
            .collect();

        for ((name, _), prepared) in pending.into_iter().zip(prepared) {
            let prepared = prepared?;
            self.write_prepared(
                name,
                prepared.method,
                prepared.crc32,
                prepared.size,
                &prepared.stored,
            );
        }
        Ok(self.entries.len())
    }

    pub fn add_file(&mut self, archive_name: impl Into<String>, content: &[u8]) -> ZipResult<()> {
        let (method, stored) = if content.is_empty() {
            (0u16, Vec::new())
        } else {
            (8u16, zlib_deflate(content, DEFAULT_LEVEL)?)
        };
        self.write_prepared(
            archive_name.into(),
            method,
            zip_crc32(content),
            content.len(),
            &stored,
        );
        Ok(())
    }

    /// Append members that were prepared elsewhere (possibly on other threads).
    pub fn add_prepared(&mut self, entries: &[PreparedEntry]) {
        for entry in entries {
            self.write_prepared(
                entry.name.clone(),
                entry.method,
                entry.crc32,
                entry.size,
                &entry.stored,
            );
        }
    }

    fn write_prepared(
        &mut self,
        archive_name: String,
        method: u16,
        crc32: u32,
        size: usize,
        stored: &[u8],
    ) {
        let name = archive_name.replace('\\', "/");
        let entry = ZipEntry {
            name,
            method,
            dos_time: 0,
            dos_date: NEUTRAL_DOS_DATE,
            crc32,
            compressed_size: stored.len() as u32,
            uncompressed_size: size as u32,
            external_attr: 0,
            local_header_offset: self.body.len() as u32,
        };

        append_u32(&mut self.body, LOCAL_HEADER_SIG);
        append_u16(&mut self.body, 20); // version needed to extract
        append_u16(&mut self.body, 0x0800); // names are UTF-8
        append_u16(&mut self.body, entry.method);
        append_u16(&mut self.body, entry.dos_time);
        append_u16(&mut self.body, entry.dos_date);
        append_u32(&mut self.body, entry.crc32);
        append_u32(&mut self.body, entry.compressed_size);
        append_u32(&mut self.body, entry.uncompressed_size);
        append_u16(&mut self.body, entry.name.len() as u16);
        append_u16(&mut self.body, 0); // extra length
        self.body.extend_from_slice(entry.name.as_bytes());
        self.body.extend_from_slice(stored);
        self.entries.push(entry);
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Assemble the central directory and write the finished archive.
    pub fn close(&mut self) -> ZipResult<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let directory_offset = self.body.len() as u32;
        for entry in &self.entries {
            append_u32(&mut self.directory, CENTRAL_HEADER_SIG);
            append_u16(&mut self.directory, 20); // version made by
            append_u16(&mut self.directory, 20); // version needed
            append_u16(&mut self.directory, 0x0800); // UTF-8 flag
            append_u16(&mut self.directory, entry.method);
            append_u16(&mut self.directory, entry.dos_time);
            append_u16(&mut self.directory, entry.dos_date);
            append_u32(&mut self.directory, entry.crc32);
            append_u32(&mut self.directory, entry.compressed_size);
            append_u32(&mut self.directory, entry.uncompressed_size);
            append_u16(&mut self.directory, entry.name.len() as u16);
            append_u16(&mut self.directory, 0); // extra length
            append_u16(&mut self.directory, 0); // comment length
            append_u16(&mut self.directory, 0); // disk number
            append_u16(&mut self.directory, 0); // internal attributes
            append_u32(&mut self.directory, entry.external_attr);
            append_u32(&mut self.directory, entry.local_header_offset);
            self.directory.extend_from_slice(entry.name.as_bytes());
        }

        let directory_size = self.directory.len() as u32;
        let count = self.entries.len() as u16;
        let mut out = std::mem::take(&mut self.body);
        out.extend_from_slice(&self.directory);
        append_u32(&mut out, END_OF_CENTRAL_SIG);
        append_u16(&mut out, 0); // this disk
        append_u16(&mut out, 0); // disk with the central directory
        append_u16(&mut out, count);
        append_u16(&mut out, count);
        append_u32(&mut out, directory_size);
        append_u32(&mut out, directory_offset);
        append_u16(&mut out, 0); // comment length
        write_file(&self.path, &out)
    }
}

/// Depth-first walk that keeps the order the filesystem reports. Directories are
/// descended into as soon as they are met, matching directory_iterator on C++.
fn collect_tree(root: &Path, current: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) {
    let entries = match std::fs::read_dir(current) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            collect_tree(root, &path, prefix, out);
        } else if file_type.is_file() {
            let relative = match path.strip_prefix(root) {
                Ok(relative) => relative,
                Err(_) => continue,
            };
            let mut name = String::from(prefix);
            for part in relative.iter() {
                if !name.is_empty() && !name.ends_with('/') {
                    name.push('/');
                }
                name.push_str(&path_to_utf8(Path::new(part)));
            }
            out.push((name, path));
        }
    }
}

/// Walk a tree and return its files in archive order, without reading them.
pub fn list_tree_files(source_root: &Path, prefix: &str) -> Vec<(String, PathBuf)> {
    let mut pending = Vec::new();
    collect_tree(source_root, source_root, prefix, &mut pending);
    pending
}

/// Read, checksum and compress one file into an archive member.
pub fn prepare_entry(name: String, path: &Path) -> ZipResult<PreparedEntry> {
    let prepared = prepare_file(path)?;
    Ok(PreparedEntry {
        name,
        method: prepared.method,
        crc32: prepared.crc32,
        size: prepared.size,
        stored: prepared.stored,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_reference_polynomial() {
        assert_eq!(zip_crc32(b""), 0);
        assert_eq!(zip_crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn round_trip_a_stored_and_a_deflated_entry() {
        let mut writer = ZipWriter::create(std::env::temp_dir().join("idv_zip_test.zip"));
        writer.add_file("empty.txt", b"").unwrap();
        writer
            .add_file("text.txt", b"hello hello hello hello")
            .unwrap();
        writer.close().unwrap();

        let reader = ZipReader::open(&std::env::temp_dir().join("idv_zip_test.zip")).unwrap();
        assert_eq!(reader.entries().len(), 2);
        assert_eq!(reader.read(reader.find("empty.txt").unwrap()).unwrap(), b"");
        assert_eq!(
            reader.read(reader.find("text.txt").unwrap()).unwrap(),
            b"hello hello hello hello"
        );
        assert_eq!(reader.find("text.txt").unwrap().method, 8);
        assert_eq!(reader.find("empty.txt").unwrap().method, 0);
        let _ = std::fs::remove_file(std::env::temp_dir().join("idv_zip_test.zip"));
    }

    #[test]
    fn archive_names_use_forward_slashes() {
        let mut writer = ZipWriter::create(std::env::temp_dir().join("idv_zip_slash.zip"));
        writer.add_file("a\\b.txt", b"x").unwrap();
        writer.close().unwrap();
        let reader = ZipReader::open(&std::env::temp_dir().join("idv_zip_slash.zip")).unwrap();
        assert!(reader.find("a/b.txt").is_some());
        let _ = std::fs::remove_file(std::env::temp_dir().join("idv_zip_slash.zip"));
    }
}
