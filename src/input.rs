//! Input: files, pipes and stdin behind one interface.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use crate::model::{Capabilities, Compression, Source};

/// An opened source. Reads original bytes; decoding sits on top.
pub struct Input {
    pub source: Source,
    /// Set for regular files, which can be opened again for sampling.
    pub(crate) path: Option<PathBuf>,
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
        let compression = sniff_compression(reader.fill_buf()?);
        if compression != Compression::None {
            // ponytail: decompression comes with #16; until then reject clearly instead of parsing binary garbage.
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{name}: compressed input ({compression:?}) is not supported yet"),
            ));
        }
        let source = Source {
            name,
            encoding: "UTF-8".into(),
            compression,
            capabilities,
        };
        Ok(Self {
            source,
            path: None,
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
    fn empty_input_is_fine() {
        assert!(Input::from_reader("empty", &b""[..]).is_ok());
    }
}
