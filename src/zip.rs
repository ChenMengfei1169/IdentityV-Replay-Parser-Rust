//! A deliberately small ZIP reader and writer.
//!
//! The archives only ever hold stored or deflated entries with ASCII or UTF-8
//! names, so the implementation covers exactly that subset while keeping the
//! byte layout of a CPython zip file archive: the neutral 1980-01-01 timestamp,
//! the UTF-8 name flag, and an entry order that follows the directory walk.

use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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

fn write_error(path: &Path) -> ZipError {
    ZipError::new(format!("failed to write {}", path_to_utf8(path)))
}

fn create_partial_file(path: &Path) -> ZipResult<(PathBuf, File)> {
    #[cfg(windows)]
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
    for attempt in 0..64 {
        let mut name = path
            .file_name()
            .map(|name| name.to_os_string())
            .unwrap_or_else(|| "archive.zip".into());
        name.push(format!(
            ".{}.{}.{}.partial",
            std::process::id(),
            nonce,
            attempt
        ));
        let partial = path.with_file_name(name);
        match File::create_new(&partial) {
            Ok(file) => return Ok((partial, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                return Err(ZipError::new(format!(
                    "cannot write {}",
                    path_to_utf8(path)
                )));
            }
        }
    }
    Err(ZipError::new(format!(
        "cannot create temporary archive for {}",
        path_to_utf8(path)
    )))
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

/// Raw inflate into a buffer sized from the ZIP central directory.
///
/// The default build uses the already-linked C libdeflate backend, which can
/// write straight into the final allocation and avoids the growing buffer used
/// by a streaming decoder. The pure-Rust build keeps the portable fallback.
fn zlib_inflate_sized(input: &[u8], size: usize) -> ZipResult<Vec<u8>> {
    #[cfg(feature = "native-deflate")]
    {
        use std::cell::RefCell;

        use libdeflater::Decompressor;

        thread_local! {
            static DECOMPRESSOR: RefCell<Decompressor> = RefCell::new(Decompressor::new());
        }

        let mut out = vec![0u8; size];
        let written = DECOMPRESSOR.with(|cell| {
            cell.borrow_mut()
                .deflate_decompress(input, &mut out)
                .map_err(|_| ZipError::new("inflate failed"))
        })?;
        out.truncate(written);
        Ok(out)
    }
    #[cfg(not(feature = "native-deflate"))]
    {
        let mut decoder = flate2::read::DeflateDecoder::new(input);
        let mut out = Vec::with_capacity(size);
        decoder
            .read_to_end(&mut out)
            .map_err(|_| ZipError::new("inflate failed"))?;
        Ok(out)
    }
}

/// The compression level CPython and zlib call the default.
pub const DEFAULT_LEVEL: u32 = 6;
pub const MIN_LEVEL: u32 = 0;
pub const MAX_LEVEL: u32 = 9;

fn validate_level(level: u32) -> ZipResult<()> {
    if (MIN_LEVEL..=MAX_LEVEL).contains(&level) {
        Ok(())
    } else {
        Err(ZipError::new(format!(
            "compression level must be between {MIN_LEVEL} and {MAX_LEVEL}"
        )))
    }
}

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
            8 => zlib_inflate_sized(payload, entry.uncompressed_size as usize),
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
                let content = zlib_inflate_sized(payload, entry.uncompressed_size as usize)
                    .map_err(|_| ZipError::new(format!("failed to extract {}", entry.name)))?;
                out.write_all(&content)
                    .map_err(|_| ZipError::new(format!("failed to extract {}", entry.name)))?;
                content.len() as u64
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

impl PreparedEntry {
    fn from_prepared(name: String, prepared: PreparedFile) -> PreparedEntry {
        PreparedEntry {
            name,
            method: prepared.method,
            crc32: prepared.crc32,
            size: prepared.size,
            stored: prepared.stored,
        }
    }
}

fn prepared_file(content: Vec<u8>, level: u32) -> ZipResult<PreparedFile> {
    validate_level(level)?;
    // Read the file in one go, then checksum and deflate the buffer. Feeding the
    // compressor in 256 KiB chunks looked cheaper but measured 25-40% slower on
    // this data: zlib restarts its match search at every flush boundary, so the
    // long repeated blocks stop matching across chunks.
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
        stored: zlib_deflate(&content, level)?,
    })
}

/// Streams members to a temporary archive and atomically publishes it on close.
pub struct ZipWriter {
    path: PathBuf,
    partial: PathBuf,
    output: Option<BufWriter<File>>,
    bytes_written: u64,
    directory: Vec<u8>,
    entries: Vec<ZipEntry>,
    closed: bool,
    published: bool,
}

impl ZipWriter {
    pub fn create(path: impl Into<PathBuf>) -> ZipResult<ZipWriter> {
        let path = path.into();
        make_parent_dirs(&path);
        let (partial, file) = create_partial_file(&path)?;
        let output = BufWriter::with_capacity(256 * 1024, file);
        Ok(ZipWriter {
            path,
            partial,
            output: Some(output),
            bytes_written: 0,
            directory: Vec::new(),
            entries: Vec::new(),
            closed: false,
            published: false,
        })
    }

    /// Append the whole tree below source_root under the given archive prefix.
    ///
    /// The tree is walked first so the entry order stays reproducible, then the
    /// files are read and compressed in parallel: deflate is a pure function, so
    /// the produced bytes do not depend on how the work is spread across threads.
    pub fn add_directory_tree(
        &mut self,
        source_root: &Path,
        prefix: &str,
        level: u32,
    ) -> ZipResult<usize> {
        validate_level(level)?;
        let pending = list_tree_files(source_root, prefix);
        self.entries.reserve(pending.len());
        self.directory.reserve(pending.len() * 64);
        let prepared: Vec<ZipResult<PreparedEntry>> = pending
            .par_iter()
            .map(|(name, path)| prepare_entry(name.clone(), path, level))
            .collect();
        for entry in prepared {
            self.add_prepared_entry(entry?)?;
        }
        Ok(self.entries.len())
    }

    pub fn add_file(&mut self, archive_name: impl Into<String>, content: &[u8]) -> ZipResult<()> {
        self.add_file_at_level(archive_name, content, DEFAULT_LEVEL)
    }

    pub fn add_file_at_level(
        &mut self,
        archive_name: impl Into<String>,
        content: &[u8],
        level: u32,
    ) -> ZipResult<()> {
        validate_level(level)?;
        let (method, stored) = if content.is_empty() {
            (0u16, Vec::new())
        } else {
            (8u16, zlib_deflate(content, level)?)
        };
        self.write_prepared(
            archive_name.into(),
            method,
            zip_crc32(content),
            content.len(),
            stored,
        )?;
        Ok(())
    }

    /// Append one finished member, moving its bytes into the output stream.
    pub fn add_prepared_entry(&mut self, entry: PreparedEntry) -> ZipResult<()> {
        self.write_prepared(
            entry.name,
            entry.method,
            entry.crc32,
            entry.size,
            entry.stored,
        )
    }

    /// Append a prepared member by moving its compressed bytes into the file.
    fn write_prepared(
        &mut self,
        archive_name: String,
        method: u16,
        crc32: u32,
        size: usize,
        stored: Vec<u8>,
    ) -> ZipResult<()> {
        if self.closed {
            return Err(ZipError::new("archive is already closed"));
        }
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
            local_header_offset: self.bytes_written as u32,
        };

        let mut header = [0u8; 30];
        header[..4].copy_from_slice(&LOCAL_HEADER_SIG.to_le_bytes());
        header[4..6].copy_from_slice(&20u16.to_le_bytes());
        header[6..8].copy_from_slice(&0x0800u16.to_le_bytes());
        header[8..10].copy_from_slice(&entry.method.to_le_bytes());
        header[10..12].copy_from_slice(&entry.dos_time.to_le_bytes());
        header[12..14].copy_from_slice(&entry.dos_date.to_le_bytes());
        header[14..18].copy_from_slice(&entry.crc32.to_le_bytes());
        header[18..22].copy_from_slice(&entry.compressed_size.to_le_bytes());
        header[22..26].copy_from_slice(&entry.uncompressed_size.to_le_bytes());
        header[26..28].copy_from_slice(&(entry.name.len() as u16).to_le_bytes());

        let output = self
            .output
            .as_mut()
            .ok_or_else(|| write_error(&self.path))?;
        output
            .write_all(&header)
            .and_then(|_| output.write_all(entry.name.as_bytes()))
            .and_then(|_| output.write_all(&stored))
            .map_err(|_| write_error(&self.path))?;
        self.bytes_written = self
            .bytes_written
            .saturating_add((30 + entry.name.len() + stored.len()) as u64);
        self.entries.push(entry);
        Ok(())
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Assemble the central directory, flush the stream and finish the archive.
    pub fn close(&mut self) -> ZipResult<()> {
        if self.published {
            return Ok(());
        }
        if self.closed {
            return Err(ZipError::new("archive is already closed"));
        }
        self.closed = true;
        let directory_offset = self.bytes_written as u32;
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
        let mut end = Vec::with_capacity(22);
        append_u32(&mut end, END_OF_CENTRAL_SIG);
        append_u16(&mut end, 0); // this disk
        append_u16(&mut end, 0); // disk with the central directory
        append_u16(&mut end, count);
        append_u16(&mut end, count);
        append_u32(&mut end, directory_size);
        append_u32(&mut end, directory_offset);
        append_u16(&mut end, 0); // comment length

        let output = self
            .output
            .as_mut()
            .ok_or_else(|| write_error(&self.path))?;
        output
            .write_all(&self.directory)
            .and_then(|_| output.write_all(&end))
            .and_then(|_| output.flush())
            .map_err(|_| write_error(&self.path))?;
        self.bytes_written = self
            .bytes_written
            .saturating_add(self.directory.len() as u64 + end.len() as u64);
        // On Windows, renaming over an open or existing target is not reliable.
        // Finish and close the partial file first, then publish the complete ZIP.
        let output = self.output.take().ok_or_else(|| write_error(&self.path))?;
        output.into_inner().map_err(|_| write_error(&self.path))?;
        // On Windows, --force must remove a complete old target before rename.
        // This happens after the new archive is fully written and flushed.
        if self.path.exists() {
            #[cfg(windows)]
            std::fs::remove_file(&self.path).map_err(|_| write_error(&self.path))?;
        }
        match std::fs::rename(&self.partial, &self.path) {
            Ok(()) => {}
            Err(_error) if self.path.exists() => {
                return Err(write_error(&self.path));
            }
            Err(_) => {
                std::fs::copy(&self.partial, &self.path).map_err(|_| write_error(&self.path))?;
                std::fs::remove_file(&self.partial).map_err(|_| write_error(&self.path))?;
            }
        }
        self.published = true;
        Ok(())
    }
}

impl Drop for ZipWriter {
    fn drop(&mut self) {
        if !self.published {
            let _ = std::fs::remove_file(&self.partial);
        }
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
pub fn prepare_entry(name: String, path: &Path, level: u32) -> ZipResult<PreparedEntry> {
    let content = read_whole_file(path)?;
    Ok(PreparedEntry::from_prepared(
        name,
        prepared_file(content, level)?,
    ))
}

/// Compress one prepared byte buffer. Used by tests and by callers that
/// already own the file contents.
pub fn prepare_bytes(name: String, content: Vec<u8>, level: u32) -> ZipResult<PreparedEntry> {
    Ok(PreparedEntry::from_prepared(
        name,
        prepared_file(content, level)?,
    ))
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
        let path = std::env::temp_dir().join("idv_zip_test.zip");
        let mut writer = ZipWriter::create(&path).unwrap();
        writer.add_file("empty.txt", b"").unwrap();
        writer
            .add_file("text.txt", b"hello hello hello hello")
            .unwrap();
        writer.close().unwrap();

        let reader = ZipReader::open(&path).unwrap();
        assert_eq!(reader.entries().len(), 2);
        assert_eq!(reader.read(reader.find("empty.txt").unwrap()).unwrap(), b"");
        assert_eq!(
            reader.read(reader.find("text.txt").unwrap()).unwrap(),
            b"hello hello hello hello"
        );
        assert_eq!(reader.find("text.txt").unwrap().method, 8);
        assert_eq!(reader.find("empty.txt").unwrap().method, 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn archive_names_use_forward_slashes() {
        let path = std::env::temp_dir().join("idv_zip_slash.zip");
        let mut writer = ZipWriter::create(&path).unwrap();
        writer.add_file("a\\b.txt", b"x").unwrap();
        writer.close().unwrap();
        let reader = ZipReader::open(&path).unwrap();
        assert!(reader.find("a/b.txt").is_some());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn members_stream_to_disk_before_close() {
        let path = std::env::temp_dir().join("idv_zip_stream_test.zip");
        let _ = std::fs::remove_file(&path);

        // Incompressible data makes the compressed member exceed the writer's
        // buffer, proving that appending a member performs real file I/O.
        let mut state = 0x1234_5678u32;
        let content: Vec<u8> = (0..2 * 1024 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let mut writer = ZipWriter::create(&path).unwrap();
        writer.add_file("large.txt", &content).unwrap();
        let partial = writer.partial.clone();

        assert!(!path.exists(), "target is not published before close");
        assert!(std::fs::metadata(&partial).unwrap().len() > 256 * 1024);

        writer.close().unwrap();
        assert!(path.exists());
        assert!(!partial.exists());
        let reader = ZipReader::open(&path).unwrap();
        assert_eq!(
            reader.read(reader.find("large.txt").unwrap()).unwrap(),
            content
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn dropping_an_unclosed_writer_leaves_no_archive() {
        let path = std::env::temp_dir().join("idv_zip_incomplete_test.zip");
        let _ = std::fs::remove_file(&path);

        let partial;
        {
            let mut writer = ZipWriter::create(&path).unwrap();
            partial = writer.partial.clone();
            writer.add_file("partial.txt", b"incomplete").unwrap();
        }

        assert!(!path.exists());
        assert!(!partial.exists());
    }

    #[test]
    fn compression_levels_change_the_stored_payload() {
        let data = b"identity v replay data ".repeat(512);
        let fast = prepare_bytes("data.bin".to_string(), data.clone(), 0).unwrap();
        let default = prepare_bytes("data.bin".to_string(), data.clone(), DEFAULT_LEVEL).unwrap();
        let best = prepare_bytes("data.bin".to_string(), data, MAX_LEVEL).unwrap();

        assert_eq!(fast.crc32, default.crc32);
        assert_eq!(default.crc32, best.crc32);
        assert!(fast.stored.len() >= default.stored.len());
        assert!(default.stored.len() >= best.stored.len());
    }

    #[test]
    fn invalid_compression_level_is_rejected() {
        let error =
            prepare_bytes("data.bin".to_string(), b"x".to_vec(), MAX_LEVEL + 1).unwrap_err();
        assert!(error.message.contains("compression level"));
    }

    #[test]
    fn replaces_an_existing_archive_on_close_without_leaving_partial() {
        let path = std::env::temp_dir().join(format!("idv_zip_replace_{}.zip", std::process::id()));
        std::fs::write(&path, b"old archive").unwrap();

        let mut writer = ZipWriter::create(&path).unwrap();
        writer.add_file("new.txt", b"new archive").unwrap();
        writer.close().unwrap();

        let reader = ZipReader::open(&path).unwrap();
        assert_eq!(
            reader.read(reader.find("new.txt").unwrap()).unwrap(),
            b"new archive"
        );
        let partial_prefix = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .flatten()
                .all(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    !(name.starts_with(&partial_prefix) && name.ends_with(".partial"))
                })
        );
        let _ = std::fs::remove_file(path);
    }
}
