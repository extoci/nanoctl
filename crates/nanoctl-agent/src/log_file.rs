//! Compressed logs. Shared by the host and the native desktop viewer.
//!
//! Events repeat themselves so much that they shrink to about a tenth. Compressing them while they
//! are written costs less than the disk they would fill, and lets a recording run all day.
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
};

use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};

/// Room for the end of the file.
const ENDING: u64 = 64;

struct Counted {
    file: File,
    bytes: u64,
}

impl Write for Counted {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.file.write(buf)?;
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// Everything up to the last `flush` can be read back, even if `finish` never runs.
pub struct Writer {
    encoder: GzEncoder<Counted>,
    /// Bytes that may not have reached the file yet, before compression.
    pending: u64,
}

impl Writer {
    pub fn new(file: File) -> Self {
        Self {
            encoder: GzEncoder::new(Counted { file, bytes: 0 }, Compression::fast()),
            pending: 0,
        }
    }

    /// The most this file can take up once it is closed. Exact after a flush.
    pub fn size(&self) -> u64 {
        self.encoder.get_ref().bytes + self.pending + self.pending / 1024 + ENDING
    }

    pub fn finish(&mut self) -> std::io::Result<()> {
        self.encoder.try_finish()
    }
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.encoder.write(buf)?;
        self.pending += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.pending > 0 {
            self.encoder.flush()?;
            self.pending = 0;
        }
        Ok(())
    }
}

/// One compressed block. Blocks that follow each other in a file read as one log.
#[allow(dead_code)]
pub fn block(text: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(text.len() / 8), Compression::fast());
    encoder.write_all(text)?;
    encoder.finish()
}

/// Reads a block back. `None` when it holds more than `limit` bytes.
#[allow(dead_code)]
pub fn unblock(block: &[u8], limit: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut text = Vec::new();
    MultiGzDecoder::new(block)
        .take(limit as u64 + 1)
        .read_to_end(&mut text)?;
    Ok((text.len() <= limit).then_some(text))
}

/// Opens a log for reading. Earlier versions wrote plain text.
pub fn open(path: &Path) -> std::io::Result<Box<dyn BufRead + Send>> {
    let mut file = File::open(path)?;
    let mut magic = Vec::new();
    (&file).take(2).read_to_end(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(if magic == [0x1f, 0x8b] {
        Box::new(BufReader::with_capacity(
            256 * 1024,
            MultiGzDecoder::new(BufReader::with_capacity(256 * 1024, file)),
        ))
    } else {
        Box::new(BufReader::with_capacity(256 * 1024, file))
    })
}

/// What can still be read, for tests and for files a crash cut short.
#[cfg(test)]
pub fn read_to_string(path: &Path) -> String {
    let mut reader = open(path).unwrap();
    let mut text = Vec::new();
    let mut buf = [0; 4096];
    while let Ok(n @ 1..) = reader.read(&mut buf) {
        text.extend_from_slice(&buf[..n]);
    }
    String::from_utf8(text).unwrap()
}
