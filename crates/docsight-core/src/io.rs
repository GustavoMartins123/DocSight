use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const DEFAULT_IO_WINDOW_BYTES: usize = 64 * 1024;

pub trait ByteSource: Send + Sync {
    fn len(&self) -> u64;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut written = 0_usize;
        while written < buf.len() {
            let current_offset = offset
                .checked_add(u64::try_from(written).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "read offset overflows u64")
                })?)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "read offset overflows u64")
                })?;
            match self.read_at(current_offset, &mut buf[written..]) {
                Ok(0) => {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                Ok(read) => {
                    written = written.checked_add(read).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "read byte count overflowed")
                    })?;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn as_slice(&self) -> Option<&[u8]> {
        None
    }

    fn path(&self) -> Option<&Path> {
        None
    }

    fn stream_sha256_hex(&self) -> io::Result<String> {
        if let Some(slice) = self.as_slice() {
            let digest = Sha256::digest(slice);
            return Ok(encode_lower_hex(&digest));
        }
        let mut hasher = Sha256::new();
        let mut chunk = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
        let mut offset = 0_u64;
        let total_len = self.len();
        while offset < total_len {
            let remaining = total_len - offset;
            let wanted = usize::try_from(remaining.min(chunk.len() as u64)).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "chunk size exceeds usize")
            })?;
            match self.read_at(offset, &mut chunk[..wanted]) {
                Ok(0) => break,
                Ok(read) => {
                    hasher.update(&chunk[..read]);
                    offset = offset
                        .checked_add(u64::try_from(read).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidData, "stream offset overflowed")
                        })?)
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidData, "stream offset overflowed")
                        })?;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        let digest = hasher.finalize();
        Ok(encode_lower_hex(&digest))
    }
}

pub(crate) fn encode_lower_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

pub fn read_file_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        let _ = (file, offset, buf);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "positional file reads are unsupported on this platform",
        ))
    }
}

#[derive(Clone, Debug)]
pub struct FileByteSource {
    file: Arc<File>,
    len: u64,
    path: Option<PathBuf>,
}

impl FileByteSource {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path_ref = path.as_ref();
        let file = File::open(path_ref)?;
        Self::from_file(file, Some(path_ref.to_path_buf()))
    }

    pub fn from_file(file: File, path: Option<PathBuf>) -> io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(Self {
            file: Arc::new(file),
            len,
            path,
        })
    }

    pub fn from_shared_file(file: Arc<File>, len: u64, path: Option<PathBuf>) -> Self {
        Self { file, len, path }
    }

    pub fn file(&self) -> &Arc<File> {
        &self.file
    }
}

impl ByteSource for FileByteSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let remaining = self.len - offset;
        let max_len = usize::try_from(remaining.min(buf.len() as u64)).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "read length exceeds usize")
        })?;
        read_file_at(&self.file, offset, &mut buf[..max_len])
    }

    fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

#[derive(Clone, Debug)]
pub struct MemByteSource {
    bytes: Arc<[u8]>,
}

impl MemByteSource {
    pub fn new(bytes: impl Into<Arc<[u8]>>) -> Self {
        Self {
            bytes: bytes.into(),
        }
    }
}

impl From<Vec<u8>> for MemByteSource {
    fn from(value: Vec<u8>) -> Self {
        Self::new(Arc::<[u8]>::from(value))
    }
}

impl From<Arc<[u8]>> for MemByteSource {
    fn from(value: Arc<[u8]>) -> Self {
        Self::new(value)
    }
}

impl From<&[u8]> for MemByteSource {
    fn from(value: &[u8]) -> Self {
        Self::new(Arc::<[u8]>::from(value))
    }
}

impl ByteSource for MemByteSource {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        let Some(slice) = self.bytes.get(start..) else {
            return Ok(0);
        };
        let copy_len = slice.len().min(buf.len());
        buf[..copy_len].copy_from_slice(&slice[..copy_len]);
        Ok(copy_len)
    }

    fn as_slice(&self) -> Option<&[u8]> {
        Some(&self.bytes)
    }
}

#[derive(Clone)]
pub struct SliceSource {
    inner: Arc<dyn ByteSource>,
    offset: u64,
    len: u64,
}

impl SliceSource {
    pub fn new(inner: Arc<dyn ByteSource>, offset: u64, len: u64) -> io::Result<Self> {
        let end = offset.checked_add(len).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "slice range overflows u64")
        })?;
        if end > inner.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "slice range exceeds underlying byte source length",
            ));
        }
        Ok(Self { inner, offset, len })
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn inner(&self) -> &Arc<dyn ByteSource> {
        &self.inner
    }
}

impl ByteSource for SliceSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let remaining = self.len - offset;
        let max_len = usize::try_from(remaining.min(buf.len() as u64)).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "slice read length exceeds usize",
            )
        })?;
        let inner_offset = self.offset.checked_add(offset).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "slice offset overflows u64")
        })?;
        self.inner.read_at(inner_offset, &mut buf[..max_len])
    }

    fn as_slice(&self) -> Option<&[u8]> {
        let slice = self.inner.as_slice()?;
        let start = usize::try_from(self.offset).ok()?;
        let end = start.checked_add(usize::try_from(self.len).ok()?)?;
        slice.get(start..end)
    }

    fn path(&self) -> Option<&Path> {
        self.inner.path()
    }
}

pub struct BufWindowReader {
    source: Arc<dyn ByteSource>,
    window: Vec<u8>,
    window_start: u64,
    filled: usize,
    cursor: usize,
    position: u64,
}

impl BufWindowReader {
    pub fn new(source: Arc<dyn ByteSource>) -> Self {
        Self {
            source,
            window: vec![0_u8; DEFAULT_IO_WINDOW_BYTES],
            window_start: 0,
            filled: 0,
            cursor: 0,
            position: 0,
        }
    }

    pub fn with_capacity(source: Arc<dyn ByteSource>, capacity: usize) -> io::Result<Self> {
        if capacity == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "window capacity must be at least 1 byte",
            ));
        }
        let mut window = Vec::new();
        window
            .try_reserve_exact(capacity)
            .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "window allocation failed"))?;
        window.resize(capacity, 0);
        Ok(Self {
            source,
            window,
            window_start: 0,
            filled: 0,
            cursor: 0,
            position: 0,
        })
    }

    pub fn source(&self) -> &Arc<dyn ByteSource> {
        &self.source
    }

    pub fn into_source(self) -> Arc<dyn ByteSource> {
        self.source
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    pub fn window_capacity(&self) -> usize {
        self.window.len()
    }

    fn refill(&mut self) -> io::Result<()> {
        self.window_start = self.position;
        self.cursor = 0;
        self.filled = 0;
        if self.position >= self.source.len() {
            return Ok(());
        }
        loop {
            match self.source.read_at(self.position, &mut self.window) {
                Ok(read) => {
                    self.filled = read;
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

impl Read for BufWindowReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.cursor < self.filled {
            let available = &self.window[self.cursor..self.filled];
            let copy_len = available.len().min(buf.len());
            buf[..copy_len].copy_from_slice(&available[..copy_len]);
            self.cursor += copy_len;
            self.position = self
                .position
                .checked_add(u64::try_from(copy_len).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "reader position overflowed")
                })?)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "reader position overflowed")
                })?;
            return Ok(copy_len);
        }
        if buf.len() >= self.window.len() {
            if self.position >= self.source.len() {
                return Ok(0);
            }
            let read = loop {
                match self.source.read_at(self.position, buf) {
                    Ok(read) => break read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            };
            self.position = self
                .position
                .checked_add(u64::try_from(read).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "reader position overflowed")
                })?)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "reader position overflowed")
                })?;
            self.window_start = self.position;
            self.cursor = 0;
            self.filled = 0;
            return Ok(read);
        }
        self.refill()?;
        if self.filled == 0 {
            return Ok(0);
        }
        let copy_len = self.filled.min(buf.len());
        buf[..copy_len].copy_from_slice(&self.window[..copy_len]);
        self.cursor = copy_len;
        self.position = self
            .position
            .checked_add(u64::try_from(copy_len).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "reader position overflowed")
            })?)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "reader position overflowed")
            })?;
        Ok(copy_len)
    }
}

impl BufRead for BufWindowReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.cursor >= self.filled {
            self.refill()?;
        }
        Ok(&self.window[self.cursor..self.filled])
    }

    fn consume(&mut self, amt: usize) {
        let step = amt.min(self.filled.saturating_sub(self.cursor));
        self.cursor += step;
        self.position = self.position.saturating_add(step as u64);
    }
}

impl Seek for BufWindowReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let target = match style {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(delta) => checked_seek_offset(self.position, delta)?,
            SeekFrom::End(delta) => checked_seek_offset(self.source.len(), delta)?,
        };
        let window_end = self.window_start.checked_add(self.filled as u64);
        if self.filled > 0
            && target >= self.window_start
            && window_end.is_some_and(|end| target < end)
        {
            self.cursor = usize::try_from(target - self.window_start).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "seek cursor exceeds usize")
            })?;
        } else {
            self.window_start = target;
            self.cursor = 0;
            self.filled = 0;
        }
        self.position = target;
        Ok(target)
    }
}

fn checked_seek_offset(base: u64, delta: i64) -> io::Result<u64> {
    let computed = i128::from(base) + i128::from(delta);
    u64::try_from(computed).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "seek target is negative or overflows u64",
        )
    })
}

pub(crate) fn read_all_source_bytes(source: &dyn ByteSource) -> io::Result<Vec<u8>> {
    let len = usize::try_from(source.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "byte source exceeds addressable memory",
        )
    })?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            "source buffer allocation failed",
        )
    })?;
    bytes.resize(len, 0);
    source.read_exact_at(0, &mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::{BufWindowReader, ByteSource, FileByteSource, MemByteSource, SliceSource};
    use std::io::{BufRead, Read, Seek, SeekFrom, Write};
    use std::sync::Arc;

    #[test]
    fn mem_and_slice_sources_enforce_bounds_and_hash() -> Result<(), Box<dyn std::error::Error>> {
        let payload = b"0123456789abcdef".to_vec();
        let mem: Arc<dyn ByteSource> = Arc::new(MemByteSource::from(payload.clone()));
        assert_eq!(mem.len(), 16);
        assert_eq!(mem.as_slice(), Some(payload.as_slice()));

        let slice = SliceSource::new(Arc::clone(&mem), 4, 8)?;
        assert_eq!(slice.len(), 8);
        assert_eq!(slice.as_slice(), Some(&b"456789ab"[..]));
        let mut buf = [0_u8; 4];
        slice.read_exact_at(2, &mut buf)?;
        assert_eq!(&buf, b"6789");
        assert!(slice.read_exact_at(6, &mut buf).is_err());
        assert!(SliceSource::new(Arc::clone(&mem), 12, 5).is_err());
        assert!(SliceSource::new(Arc::clone(&mem), u64::MAX, 1).is_err());

        let expected = MemByteSource::from(b"456789ab".as_slice()).stream_sha256_hex()?;
        assert_eq!(slice.stream_sha256_hex()?, expected);
        Ok(())
    }

    #[test]
    fn file_byte_source_supports_concurrent_positional_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("concurrent.bin");
        let mut data = Vec::with_capacity(256 * 1024);
        for index in 0..(256 * 1024_u32) {
            data.push((index.wrapping_mul(31) ^ (index >> 8)) as u8);
        }
        std::fs::write(&path, &data)?;

        let source = Arc::new(FileByteSource::open(&path)?);
        let expected_sha = MemByteSource::from(data.clone()).stream_sha256_hex()?;
        assert_eq!(source.stream_sha256_hex()?, expected_sha);

        let mut handles = Vec::new();
        for thread_idx in 0..8_u64 {
            let src = Arc::clone(&source);
            let expected = data.clone();
            handles.push(std::thread::spawn(move || -> Result<(), String> {
                let mut buf = vec![0_u8; 4097];
                for step in 0..32_u64 {
                    let offset =
                        ((thread_idx * 17 + step * 7919) % (expected.len() as u64 - 4097)) as usize;
                    src.read_exact_at(offset as u64, &mut buf)
                        .map_err(|error| error.to_string())?;
                    if buf.as_slice() != &expected[offset..offset + buf.len()] {
                        return Err(format!("mismatch at offset {offset}"));
                    }
                }
                Ok(())
            }));
        }
        for handle in handles {
            handle
                .join()
                .map_err(|_| "reader thread panicked")?
                .map_err(std::io::Error::other)?;
        }
        Ok(())
    }

    #[test]
    fn buf_window_reader_supports_bufread_seek_and_large_bypass()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut data = Vec::new();
        for i in 0..5_000_u32 {
            writeln!(data, "line-{i:04}")?;
        }
        let source: Arc<dyn ByteSource> = Arc::new(MemByteSource::from(data.clone()));
        let mut reader = BufWindowReader::with_capacity(source, 128)?;

        let mut first_line = String::new();
        reader.read_line(&mut first_line)?;
        assert_eq!(first_line, "line-0000\n");
        assert_eq!(reader.position(), 10);

        reader.seek(SeekFrom::Start(0))?;
        let mut head = [0_u8; 10];
        reader.read_exact(&mut head)?;
        assert_eq!(&head, b"line-0000\n");

        reader.seek(SeekFrom::End(-10))?;
        let mut tail = String::new();
        reader.read_line(&mut tail)?;
        assert_eq!(tail, "line-4999\n");

        reader.seek(SeekFrom::Start(50))?;
        let mut bulk = vec![0_u8; 1024];
        reader.read_exact(&mut bulk)?;
        assert_eq!(&bulk[..], &data[50..50 + 1024]);

        assert!(reader.seek(SeekFrom::Current(-2000)).is_err());
        assert!(BufWindowReader::with_capacity(Arc::new(MemByteSource::from(vec![1])), 0).is_err());
        Ok(())
    }
}
