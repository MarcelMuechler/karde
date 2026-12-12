//! Input: files, pipes and stdin behind one interface.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};

use flate2::bufread::MultiGzDecoder;
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use same_file::Handle;

use crate::lines::Encoding;
use crate::model::{Capabilities, Compression, Source};

/// An opened source. Reads original bytes; decoding sits on top.
pub struct Input {
    pub source: Source,
    /// Duplicate of the original uncompressed regular file handle for seek sampling.
    pub(crate) sample_file: Option<File>,
    pub(crate) encoding: Encoding,
    reader: Box<dyn BufRead>,
}

impl Input {
    /// Opens a file; `-` means stdin.
    pub fn open(path: &Path) -> io::Result<Self> {
        if path == Path::new("-") {
            let caps = Capabilities {
                seekable: false,
                rereadable: false,
                size: None,
            };
            return Self::new("<stdin>".into(), caps, Box::new(io::stdin().lock()));
        }
        Self::from_file(path, File::open(path)?)
    }

    /// Uses an already opened file at its start. `path` names the source in the output.
    /// Seek sampling uses the opened file even if the pathname changes.
    pub fn from_file(path: &Path, file: File) -> io::Result<Self> {
        let meta = file.metadata()?;
        // Pipes, FIFOs and device files are not regular files.
        let caps = Capabilities {
            seekable: meta.is_file(),
            rereadable: meta.is_file(),
            size: meta.is_file().then_some(meta.len()),
        };
        let sample_file = meta.is_file().then(|| file.try_clone()).transpose()?;
        let reader = Box::new(BufReader::with_capacity(64 * 1024, file));
        let mut input = Self::new(path.display().to_string(), caps, reader)?;
        input.source.modified = meta.is_file().then(|| meta.modified().ok()).flatten();
        // Sampling the middle and end seeks in the file, which needs uncompressed data.
        if input.source.compression == Compression::None {
            input.sample_file = sample_file;
        }
        Ok(input)
    }

    /// For tests and embedding: a source from any reader.
    pub fn from_reader(name: &str, reader: impl Read + 'static) -> io::Result<Self> {
        let caps = Capabilities {
            seekable: false,
            rereadable: false,
            size: None,
        };
        Self::new(name.into(), caps, Box::new(BufReader::new(reader)))
    }

    fn new(
        name: String,
        mut capabilities: Capabilities,
        mut reader: Box<dyn BufRead>,
    ) -> io::Result<Self> {
        reader = buffered(reader, compression_ready)?;
        let compression = sniff_compression(reader.fill_buf()?);
        if compression != Compression::None {
            // Offsets refer to the decompressed stream; regions cannot be sampled by seeking.
            capabilities.seekable = false;
            capabilities.size = None;
            reader = match compression {
                Compression::Gzip => Box::new(BufReader::new(MultiGzDecoder::new(reader))),
                _ => Box::new(BufReader::new(Zstd::new(reader))),
            };
        }
        reader = buffered(reader, |head| encoding_ready(head, capabilities.rereadable))?;
        let encoding = sniff_encoding(reader.fill_buf()?);
        let source = Source {
            name,
            encoding: encoding.name().into(),
            compression,
            capabilities,
            modified: None,
            time_zone: None,
        };
        Ok(Self {
            source,
            sample_file: None,
            encoding,
            reader,
        })
    }

    pub fn into_reader(self) -> Box<dyn BufRead> {
        self.reader
    }
}

pub(crate) fn unsupported_follow_input() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "only uncompressed regular files can be followed",
    )
}

pub(crate) fn open_follow_file(path: &Path) -> io::Result<File> {
    if path == Path::new("-") || !path.metadata()?.is_file() {
        return Err(unsupported_follow_input());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    // A name can be replaced by a FIFO after the metadata check.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(unsupported_follow_input());
    }
    Ok(file)
}

/// Polls at EOF. A replacement ends the current generation before the reader switches files.
pub(crate) struct Follow {
    file: File,
    stop: Receiver<()>,
    named: Option<NamedFollow>,
}

struct NamedFollow {
    path: PathBuf,
    handle: Handle,
    position: u64,
    replacement: Option<(File, Handle)>,
}

pub(crate) fn follow_reader(
    file: File,
    stop: Receiver<()>,
    path: Option<&Path>,
) -> io::Result<BufReader<Follow>> {
    let named = path
        .map(|path| -> io::Result<NamedFollow> {
            Ok(NamedFollow {
                path: path.to_owned(),
                handle: Handle::from_file(file.try_clone()?)?,
                position: 0,
                replacement: None,
            })
        })
        .transpose()?;
    Ok(BufReader::with_capacity(
        64 * 1024,
        Follow { file, stop, named },
    ))
}

impl Follow {
    /// Called only after the buffered line reader has drained the previous generation.
    pub(crate) fn advance(&mut self) -> bool {
        let Some(named) = &mut self.named else {
            return false;
        };
        let Some((file, handle)) = named.replacement.take() else {
            return false;
        };
        self.file = file;
        named.handle = handle;
        named.position = 0;
        true
    }
}

impl NamedFollow {
    fn check(&mut self) -> io::Result<()> {
        let candidate = match open_follow_file(&self.path) {
            Ok(candidate) => candidate,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::Unsupported
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let handle = Handle::from_file(candidate.try_clone()?)?;
        if self.handle != handle || candidate.metadata()?.len() < self.position {
            self.replacement = Some((candidate, handle));
        }
        Ok(())
    }
}

const POLL: std::time::Duration = std::time::Duration::from_millis(200);

impl Read for Follow {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty()
            || self
                .named
                .as_ref()
                .is_some_and(|named| named.replacement.is_some())
        {
            return Ok(0);
        }
        loop {
            if !matches!(self.stop.try_recv(), Err(TryRecvError::Empty)) {
                return Ok(0);
            }
            let n = self.file.read(buf)?;
            if n > 0 {
                if let Some(named) = &mut self.named {
                    named.position += n as u64;
                }
                return Ok(n);
            }
            if let Some(named) = &mut self.named {
                named.check()?;
                if named.replacement.is_some() {
                    return Ok(0);
                }
            }
            if !matches!(self.stop.recv_timeout(POLL), Err(RecvTimeoutError::Timeout)) {
                return Ok(0);
            }
        }
    }
}

/// All frames of a zstd stream; ruzstd's `StreamingDecoder` reads only one.
struct Zstd {
    source: Box<dyn BufRead>,
    decoder: FrameDecoder,
    /// A frame is being decoded.
    in_frame: bool,
}

impl Zstd {
    fn new(source: Box<dyn BufRead>) -> Self {
        Self {
            source,
            decoder: FrameDecoder::new(),
            in_frame: false,
        }
    }
}

impl Read for Zstd {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if !self.in_frame {
                if self.source.fill_buf()?.is_empty() {
                    return Ok(0);
                }
                match self.decoder.init(&mut self.source) {
                    Ok(()) => self.in_frame = true,
                    Err(FrameDecoderError::ReadFrameHeaderError(
                        ReadFrameHeaderError::SkipFrame { length, .. },
                    )) => {
                        let length = u64::from(length);
                        let skipped =
                            io::copy(&mut (&mut self.source).take(length), &mut io::sink())?;
                        if skipped != length {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "truncated Zstandard skippable frame",
                            ));
                        }
                    }
                    Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidData, e)),
                }
                continue;
            }
            let d = &mut self.decoder;
            while d.can_collect() == 0 && !d.is_finished() {
                d.decode_blocks(&mut self.source, BlockDecodingStrategy::UptoBlocks(1))
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            }
            match d.read(buf)? {
                0 => {
                    if let Some(expected) = d.get_checksum_from_data()
                        && Some(expected) != d.get_calculated_checksum()
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Zstandard frame checksum mismatch",
                        ));
                    }
                    self.in_frame = false;
                }
                n => return Ok(n),
            }
        }
    }
}

/// Detection by magic bytes, not by file extension.
/// Bytes the sniffers should see at once.
const SNIFF_BYTES: usize = 4096;

const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b];
const ZSTD_MAGIC: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];
// RFC 8878 skippable frame signatures share these last three bytes.
const ZSTD_SKIPPABLE_TAIL: &[u8] = &[0x2a, 0x4d, 0x18];

fn skippable_tail(head: &[u8]) -> Option<&[u8]> {
    let (&first, tail) = head.split_first()?;
    (0x50..=0x5f).contains(&first).then_some(tail)
}

fn compression_ready(head: &[u8]) -> bool {
    let partial_skippable = skippable_tail(head).is_some_and(|tail| {
        tail.len() < ZSTD_SKIPPABLE_TAIL.len() && ZSTD_SKIPPABLE_TAIL.starts_with(tail)
    });
    !partial_skippable
        && [GZIP_MAGIC, ZSTD_MAGIC]
            .into_iter()
            .all(|magic| head.len() >= magic.len() || !magic.starts_with(head))
}

fn encoding_ready(head: &[u8], rereadable: bool) -> bool {
    head.len() >= SNIFF_BYTES
        || head.starts_with(b"\xef\xbb\xbf")
        || head.starts_with(b"\xff\xfe")
        || head.starts_with(b"\xfe\xff")
        // A live stream may pause after a line. Eight bytes are enough for the
        // BOM-less UTF-16 heuristic. A complete UTF-8 line can be shorter.
        || (!rereadable
            && memchr::memrchr(b'\n', head).is_some_and(|newline| {
                head.len() >= 8
                    // Blank lines alone are lines too; a writer may pause after them (#378).
                    || head.iter().all(u8::is_ascii_whitespace)
                    || (!head.contains(&0)
                        && str::from_utf8(head)
                            .or_else(|_| str::from_utf8(&head[..newline]))
                            .is_ok_and(|text| {
                                text.chars().any(|c| !c.is_control() && !c.is_whitespace())
                            }))
            }))
}

/// Accumulate split compression signatures and BOMs (#94), or stop sooner if the
/// available data is sufficient. Any bytes consumed here are replayed unchanged.
fn buffered(
    mut reader: Box<dyn BufRead>,
    ready: impl Fn(&[u8]) -> bool,
) -> io::Result<Box<dyn BufRead>> {
    let mut head = Vec::new();
    loop {
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if head.is_empty() && (buf.is_empty() || ready(buf)) {
            return Ok(reader);
        }
        if buf.is_empty() {
            break;
        }
        let n = buf.len().min(SNIFF_BYTES - head.len());
        head.extend_from_slice(&buf[..n]);
        reader.consume(n);
        if ready(&head) {
            break;
        }
    }
    Ok(Box::new(io::Cursor::new(head).chain(reader)))
}

fn sniff_compression(head: &[u8]) -> Compression {
    match head {
        _ if head.starts_with(GZIP_MAGIC) => Compression::Gzip,
        _ if head.starts_with(ZSTD_MAGIC)
            || skippable_tail(head).is_some_and(|tail| tail.starts_with(ZSTD_SKIPPABLE_TAIL)) =>
        {
            Compression::Zstd
        }
        _ => Compression::None,
    }
}

/// Encoding of a followed file that was still empty at startup (#360): waits for enough bytes
/// and returns them for replay. `None` if the stream ended before its first byte.
pub(crate) fn sniff_live(reader: &mut impl BufRead) -> io::Result<(Vec<u8>, Option<Encoding>)> {
    let mut head = Vec::new();
    while !encoding_ready(&head, false) {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        let n = buf.len().min(SNIFF_BYTES - head.len());
        head.extend_from_slice(&buf[..n]);
        reader.consume(n);
    }
    let encoding = (!head.is_empty()).then(|| sniff_encoding(&head));
    Ok((head, encoding))
}

/// Encoding by byte order mark, else by content of the first buffer.
///
/// UTF-16 without BOM is recognized for mostly-ASCII text: nearly every code unit has a zero
/// byte. Latin-1 only when the buffer is not UTF-8, contains no valid multi-byte UTF-8 sequence
/// (that would be UTF-8 with a few broken bytes), and no byte in `0x80..0xA0`, where Latin-1 and
/// Windows-1252 differ: there it would be a guess, so the lines stay UTF-8 (invalid ones raw).
// ponytail: decides on the first buffer only; a short first read (#94) can miss the evidence.
fn sniff_encoding(head: &[u8]) -> Encoding {
    match head {
        [0xef, 0xbb, 0xbf, ..] => return Encoding::Utf8,
        [0xff, 0xfe, ..] => return Encoding::Utf16Le,
        [0xfe, 0xff, ..] => return Encoding::Utf16Be,
        _ => {}
    }
    let units = head.len() / 2;
    if units >= 4 {
        let zeros = |k: usize| head.as_chunks::<2>().0.iter().filter(|p| p[k] == 0).count();
        let (even, odd) = (zeros(0), zeros(1));
        if odd * 10 >= units * 9 && even * 10 <= units {
            return Encoding::Utf16Le;
        }
        if even * 10 >= units * 9 && odd * 10 <= units {
            return Encoding::Utf16Be;
        }
    }
    // A multi-byte character cut off at the end of the buffer is no evidence.
    let end = head.iter().rposition(u8::is_ascii).map_or(0, |i| i + 1);
    let mut invalid = false;
    for chunk in head[..end].utf8_chunks() {
        if !chunk.valid().is_ascii() {
            return Encoding::Utf8;
        }
        invalid |= !chunk.invalid().is_empty();
    }
    let c1_or_nul = head.iter().any(|&b| b == 0 || (0x80..0xa0).contains(&b));
    match invalid && !c1_or_nul && latin1_words(&head[..end]) {
        true => Encoding::Latin1,
        false => Encoding::Utf8,
    }
}

/// Every run of high bytes is short and touches an ASCII letter, as accented letters in words
/// do (`café`, `Größe`, `Über`); binary garbage does not (#121).
fn latin1_words(head: &[u8]) -> bool {
    let letter = |i: Option<usize>| {
        i.and_then(|i| head.get(i))
            .is_some_and(u8::is_ascii_alphabetic)
    };
    let mut i = 0;
    while i < head.len() {
        if head[i].is_ascii() {
            i += 1;
            continue;
        }
        let start = i;
        while i < head.len() && !head[i].is_ascii() {
            i += 1;
        }
        if i - start > 3 || !(letter(start.checked_sub(1)) || letter(Some(i))) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn idle_follow_reader_stops_without_an_append() {
        use std::sync::mpsc::channel;
        use std::time::Duration;

        let path =
            std::env::temp_dir().join(format!("karde-follow-cancel-{}.log", std::process::id()));
        std::fs::write(&path, b"incomplete line").unwrap();
        let (stop, cancelled) = channel();
        let mut reader = follow_reader(File::open(&path).unwrap(), cancelled, None).unwrap();
        let (pending, waiting) = channel();
        let (finished, result) = channel();
        let worker = std::thread::spawn(move || {
            let mut prefix = [0; 10];
            reader.read_exact(&mut prefix).unwrap();
            pending.send(()).unwrap();
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).unwrap();
            finished.send(()).unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(stop);
        result.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn regular_file_is_seekable_with_size() {
        let path = std::env::temp_dir().join(format!("karde-input-{}.log", std::process::id()));
        File::create(&path).unwrap().write_all(b"hello\n").unwrap();
        let input = Input::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let c = input.source.capabilities;
        assert!(c.seekable && c.rereadable);
        assert_eq!(c.size, Some(6));
        assert_eq!(input.source.compression, Compression::None);
    }

    #[test]
    fn stream_is_not_seekable() {
        let input = Input::from_reader("pipe", &b"a\n"[..]).unwrap();
        let c = input.source.capabilities;
        assert!(!c.seekable && !c.rereadable && c.size.is_none());
    }

    fn read_all(input: Input) -> String {
        let mut out = String::new();
        input.into_reader().read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn gzip_by_content_with_several_members() {
        use flate2::{Compression as Level, write::GzEncoder};
        let mut data = Vec::new();
        for part in ["first line\n", "second line\n"] {
            let mut e = GzEncoder::new(Vec::new(), Level::default());
            e.write_all(part.as_bytes()).unwrap();
            data.extend(e.finish().unwrap());
        }
        let input = Input::from_reader("x.log", io::Cursor::new(data)).unwrap();
        assert_eq!(input.source.compression, Compression::Gzip);
        assert_eq!(read_all(input), "first line\nsecond line\n");
    }

    #[test]
    fn zstd_with_several_frames_and_a_skippable_frame() {
        use ruzstd::encoding::{CompressionLevel, compress_to_vec};
        let mut data = compress_to_vec(&b"one\n"[..], CompressionLevel::Fastest);
        // Skippable frame: magic 0x184D2A50, length 3, payload.
        data.extend([0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3]);
        data.extend(compress_to_vec(&b"two\n"[..], CompressionLevel::Fastest));
        let input = Input::from_reader("x.zst", io::Cursor::new(data)).unwrap();
        assert_eq!(input.source.compression, Compression::Zstd);
        assert_eq!(read_all(input), "one\ntwo\n");
    }

    #[test]
    fn zstd_rejects_a_bad_checksum_in_a_later_frame() {
        use ruzstd::encoding::{CompressionLevel, compress_to_vec};
        let frame = compress_to_vec(&b"one\n"[..], CompressionLevel::Fastest);
        let mut data = frame.repeat(2);
        *data.last_mut().unwrap() ^= 1;
        let result = Input::from_reader("pipe", io::Cursor::new(data))
            .and_then(|input| io::read_to_string(input.into_reader()));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn zstd_stream_can_start_with_a_skippable_frame() {
        use ruzstd::encoding::{CompressionLevel, compress_to_vec};

        let mut data = vec![0x5f, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, b'x', b'y', b'z'];
        data.extend(compress_to_vec(
            &b"first log line\n"[..],
            CompressionLevel::Fastest,
        ));
        let input = Input::from_reader("pipe", Trickle(data, 0)).unwrap();
        assert_eq!(input.source.compression, Compression::Zstd);
        assert_eq!(read_all(input), "first log line\n");
    }

    #[test]
    fn truncated_zstd_skippable_payload_is_an_io_error() {
        let data = [0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, b'x', b'y'];
        let result = Input::from_reader("pipe", Trickle(data.to_vec(), 0))
            .and_then(|input| io::read_to_string(input.into_reader()));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn broken_compressed_data_is_an_io_error() {
        let input = Input::from_reader("x.gz", &[0x1f, 0x8b, 8, 0, 1, 2][..]);
        let err = input.and_then(|i| io::read_to_string(i.into_reader()));
        assert!(err.is_err());
    }

    #[test]
    fn compressed_file_is_not_sampled_by_seeking() {
        use flate2::{Compression as Level, write::GzEncoder};
        let path = std::env::temp_dir().join(format!("karde-input-{}.gz", std::process::id()));
        let mut e = GzEncoder::new(File::create(&path).unwrap(), Level::default());
        e.write_all(b"hello\n").unwrap();
        e.finish().unwrap();
        let input = Input::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(input.sample_file.is_none());
        let c = input.source.capabilities;
        assert!(!c.seekable && c.rereadable && c.size.is_none());
        assert_eq!(read_all(input), "hello\n");
    }

    #[test]
    fn encoding_by_bom_and_content() {
        let utf16le: Vec<u8> = "abcd\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let utf16be: Vec<u8> = "abcd\n".encode_utf16().flat_map(u16::to_be_bytes).collect();
        for (head, expected) in [
            (&b"plain ascii\n"[..], Encoding::Utf8),
            ("caf\u{e9} ok\n".as_bytes(), Encoding::Utf8),
            (b"\xef\xbb\xbfx", Encoding::Utf8),
            (b"\xff\xfex\x00", Encoding::Utf16Le),
            (b"\xfe\xff\x00x", Encoding::Utf16Be),
            (&utf16le, Encoding::Utf16Le),
            (&utf16be, Encoding::Utf16Be),
            (b"caf\xe9 ok\n", Encoding::Latin1),
            // Valid UTF-8 next to a broken byte: UTF-8 with damage, not Latin-1.
            (b"caf\xc3\xa9 \xe9\n", Encoding::Utf8),
            // 0x80..0xA0 differs between Latin-1 and Windows-1252: no guess.
            (b"\x93quoted\x94 caf\xe9\n", Encoding::Utf8),
            (b"Gr\xf6\xdfe \xdcber caf\xe9\n", Encoding::Latin1),
            // Binary garbage in ASCII text is no Latin-1 (#121).
            (b"ok\n\xff\xfe garbage\n", Encoding::Utf8),
            (b"ab\xe9\xe9\xe9\xe9cd\n", Encoding::Utf8),
            // Multi-byte character cut off by the buffer end.
            (b"abc \xc3", Encoding::Utf8),
        ] {
            assert_eq!(sniff_encoding(head), expected, "{head:?}");
        }
    }

    #[test]
    fn empty_input_is_fine() {
        assert!(Input::from_reader("empty", &b""[..]).is_ok());
    }

    /// A reader that returns one byte per read, like a slow pipe.
    struct Trickle(Vec<u8>, usize);

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(&b) = self.0.get(self.1).filter(|_| !buf.is_empty()) else {
                return Ok(0);
            };
            buf[0] = b;
            self.1 += 1;
            Ok(1)
        }
    }

    #[test]
    fn live_input_sniffs_a_short_line_without_waiting_for_more() {
        struct StillOpen;

        impl Read for StillOpen {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::WouldBlock.into())
            }
        }

        for (contents, expected) in [
            (&b"a=1 b=x\n"[..], Encoding::Utf8),
            (b" \t\r\n", Encoding::Utf8),
            (b"a=caf\xe9\t1\n", Encoding::Latin1),
            (b"\xff\xfea\0\n\0", Encoding::Utf16Le),
        ] {
            let input =
                Input::from_reader("live", Trickle(contents.to_vec(), 0).chain(StillOpen)).unwrap();
            assert_eq!(input.encoding, expected);
            let mut replayed = vec![0; contents.len()];
            input.into_reader().read_exact(&mut replayed).unwrap();
            assert_eq!(replayed, contents);
        }
    }

    #[test]
    fn short_reads_still_show_magic_bytes_and_boms() {
        let gzip = vec![
            0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        let input = Input::from_reader("pipe", Trickle(gzip, 0)).unwrap();
        assert_eq!(input.source.compression, Compression::Gzip);
        let input = Input::from_reader("pipe", Trickle(b"\xff\xfea\0\n\0".to_vec(), 0)).unwrap();
        assert_eq!(input.source.encoding, "UTF-16LE");
        // Every byte is replayed.
        let mut out = Vec::new();
        let input = Input::from_reader("pipe", Trickle(b"ab\ncd".to_vec(), 0)).unwrap();
        input.into_reader().read_to_end(&mut out).unwrap();
        assert_eq!(out, b"ab\ncd");
        let input = Input::from_reader("pipe", Trickle(Vec::new(), 0)).unwrap();
        assert_eq!(input.source.compression, Compression::None);
    }
}
