//! Input: files, pipes and stdin behind one interface.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use crate::lines::Encoding;
use crate::model::{Capabilities, Compression, Source};

/// An opened source. Reads original bytes; decoding sits on top.
pub struct Input {
    pub source: Source,
    /// Set for regular files, which can be opened again for sampling.
    pub(crate) path: Option<PathBuf>,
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
        let file = File::open(path)?;
        let meta = file.metadata()?;
        // Pipes, FIFOs and device files are not regular files.
        let caps = Capabilities {
            seekable: meta.is_file(),
            rereadable: meta.is_file(),
            size: meta.is_file().then_some(meta.len()),
        };
        let reader = Box::new(BufReader::with_capacity(64 * 1024, file));
        let mut input = Self::new(path.display().to_string(), caps, reader)?;
        input.path = caps.rereadable.then(|| path.to_path_buf());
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
        capabilities: Capabilities,
        mut reader: Box<dyn BufRead>,
    ) -> io::Result<Self> {
        let head = reader.fill_buf()?;
        let compression = sniff_compression(head);
        let encoding = sniff_encoding(head);
        if compression != Compression::None {
            // ponytail: decompression comes with #16; until then reject clearly instead of parsing binary garbage.
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{name}: compressed input ({compression:?}) is not supported yet"),
            ));
        }
        let source = Source {
            name,
            encoding: encoding.name().into(),
            compression,
            capabilities,
        };
        Ok(Self {
            source,
            path: None,
            encoding,
            reader,
        })
    }

    pub fn into_reader(self) -> Box<dyn BufRead> {
        self.reader
    }
}

/// Detection by magic bytes, not by file extension.
fn sniff_compression(head: &[u8]) -> Compression {
    match head {
        [0x1f, 0x8b, ..] => Compression::Gzip,
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Compression::Zstd,
        _ => Compression::None,
    }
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
    fn regular_file_is_seekable_with_size() {
        let path = std::env::temp_dir().join(format!("loglens-input-{}.log", std::process::id()));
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

    #[test]
    fn compressed_input_is_rejected_by_content() {
        for head in [&[0x1f, 0x8b, 8, 0][..], &[0x28, 0xb5, 0x2f, 0xfd, 0][..]] {
            let err = Input::from_reader("x.log", head).err().unwrap();
            assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        }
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
}
