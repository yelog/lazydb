//! A bounded, strict CSV decoder. Keep the quote bit through NULL decoding.
use super::{Options, Stop};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata},
    io::{BufRead, BufReader, Read},
    path::Path,
    time::SystemTime,
};

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RECORD: usize = 1024 * 1024;
const MAX_FIELD: usize = 256 * 1024;
const MAX_COLUMNS: usize = 512;
pub(super) const MAX_ROWS: usize = 100_000;
const FILE_ERROR: &str = "Choose a readable local regular file (up to 64 MiB)";
pub(super) const CHANGED: &str = "CSV changed since preview. Open a new preview";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Stamp {
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(not(unix))]
    identity: SystemTime,
    modified: SystemTime,
    pub size: u64,
}
impl Stamp {
    fn from(meta: Metadata) -> Result<Self, String> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Err(FILE_ERROR.into());
        }
        Ok(Self {
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino()),
            #[cfg(not(unix))]
            identity: meta.created().map_err(|_| FILE_ERROR)?,
            modified: meta.modified().map_err(|_| FILE_ERROR)?,
            size: meta.len(),
        })
    }
    pub fn at(path: &Path) -> Result<Self, String> {
        Self::from(fs::symlink_metadata(path).map_err(|_| FILE_ERROR)?)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Source {
    pub stamp: Stamp,
    pub digest: [u8; 32],
    pub bom: bool,
}

pub(super) struct Record {
    pub start: usize,
    pub end: usize,
    pub values: Vec<Option<String>>,
}
pub(super) struct Reader {
    input: BufReader<File>,
    stamp: Stamp,
    digest: Sha256,
    bom: bool,
    line: usize,
    bytes: u64,
    record: usize,
}

impl Reader {
    pub fn open(path: &Path, expected: Option<&Source>) -> Result<Self, String> {
        let name = path.to_string_lossy();
        if name.contains("://")
            || name.starts_with(['|', '-'])
            || name.starts_with("\\\\")
            || name.starts_with("//")
            || name.chars().any(char::is_control)
        {
            return Err(FILE_ERROR.into());
        }
        let stamp = Stamp::at(path)?;
        if expected.is_some_and(|s| stamp != s.stamp) {
            return Err(CHANGED.into());
        }
        let file = File::open(path).map_err(|_| FILE_ERROR)?;
        if Stamp::from(file.metadata().map_err(|_| FILE_ERROR)?)? != stamp {
            return Err(CHANGED.into());
        }
        let mut input = BufReader::new(file);
        let mut digest = Sha256::new();
        let bom = input
            .fill_buf()
            .map_err(|_| FILE_ERROR)?
            .starts_with(b"\xef\xbb\xbf");
        if bom {
            digest.update(b"\xef\xbb\xbf");
            input.consume(3);
        }
        Ok(Self {
            input,
            stamp,
            digest,
            bom,
            line: 1,
            bytes: if bom { 3 } else { 0 },
            record: 0,
        })
    }

    pub fn finish(self, path: &Path) -> Result<Source, String> {
        if self.bytes != self.stamp.size
            || Stamp::at(path)? != self.stamp
            || Stamp::from(self.input.get_ref().metadata().map_err(|_| FILE_ERROR)?)? != self.stamp
        {
            return Err(CHANGED.into());
        }
        Ok(Source {
            stamp: self.stamp,
            digest: self.digest.finalize().into(),
            bom: self.bom,
        })
    }

    pub fn next(&mut self, options: Options, stop: &Stop) -> Result<Option<Record>, String> {
        stop.check()?;
        let start = self.line;
        let mut values = Vec::new();
        let mut field = Vec::new();
        let mut quoted = false;
        let mut inside = false;
        let mut raw = Vec::new();
        let header = self.record == 0 && options.header;
        let record = self.record + usize::from(!options.header);
        loop {
            let mut b = [0];
            let eof = self.input.read(&mut b).map_err(|_| FILE_ERROR)? == 0;
            let byte = b[0];
            let error = |why: &str| {
                format!(
                    "Record {record}, lines {start}–{}, column {}: {why}",
                    self.line,
                    values.len() + 1
                )
            };
            if eof && raw.is_empty() {
                return Ok(None);
            }
            if !eof {
                raw.push(byte);
            }
            // CRLF consumes one more byte below, including when CR is
            // exactly at the record limit. Count the whole terminator.
            let length = raw.len() + usize::from(!inside && byte == b'\r');
            if length > MAX_RECORD || self.bytes + length as u64 > MAX_BYTES {
                return Err(error("over 1 MiB per record or 64 MiB per file"));
            }
            if !eof && byte == 0 {
                return Err(error("NUL byte. Use UTF-8 CSV"));
            }
            if inside {
                if eof {
                    return Err(error("unterminated quoted field"));
                }
                if byte == b'"' {
                    inside = false;
                    continue;
                }
                if byte == b'\n' {
                    self.line += 1;
                }
                field.push(byte);
            } else if eof || matches!(byte, b',' | b'\r' | b'\n') {
                if values.len() == MAX_COLUMNS {
                    return Err(error("over 512 columns"));
                }
                if byte == b'\r' {
                    if self.input.read(&mut b).map_err(|_| FILE_ERROR)? != 1 || b[0] != b'\n' {
                        return Err(error("expected CRLF or LF"));
                    }
                    raw.push(b'\n');
                }
                let text = String::from_utf8(std::mem::take(&mut field))
                    .map_err(|_| error("invalid UTF-8"))?;
                values.push(if !header && !quoted && options.nulls.is_null(&text) {
                    None
                } else {
                    Some(text)
                });
                if byte != b',' {
                    let end = self.line;
                    self.line += 1;
                    self.record += 1;
                    self.bytes += raw.len() as u64;
                    self.digest.update(raw);
                    return Ok(Some(Record { start, end, values }));
                }
                quoted = false;
            } else if byte == b'"' {
                if quoted {
                    field.push(b'"');
                } else if !field.is_empty() {
                    return Err(error("quote inside unquoted field"));
                }
                inside = true;
                quoted = true;
            } else if quoted {
                return Err(error("unexpected character after closing quote"));
            } else {
                field.push(byte);
            }
            if field.len() > MAX_FIELD {
                return Err(format!(
                    "Record {record}, lines {start}–{}, column {}: field exceeds 256 KiB",
                    self.line,
                    values.len() + 1
                ));
            }
        }
    }
}
