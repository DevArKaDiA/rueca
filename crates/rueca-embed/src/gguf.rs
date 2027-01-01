//! The metadata header of a GGUF file (RFC 0007 §18.5): what a custom
//! model declares about itself, read without the runtime.
//!
//! A GGUF file starts with `GGUF`, a version, the tensor count and a list
//! of typed key-value pairs. Only that list is read, never the tensors.
//! The keys used:
//!
//! - `general.architecture` (`bert`, `qwen3`, …), the prefix of the others;
//! - `<arch>.embedding_length`: the output width;
//! - `<arch>.context_length`: the context in tokens;
//! - `<arch>.pooling_type`: 1 mean, 2 CLS, 3 last (0 and 4 are not
//!   embedding poolings Rueca can use);
//! - `general.name`, `general.license`, `general.file_type`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use crate::error::{Error, Result};
use crate::presets::Pooling;

/// Longest string or array the reader accepts: a header is a few MB.
const MAX_LEN: u64 = 1 << 28;

/// What a GGUF file declares.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GgufMeta {
    /// `general.architecture`.
    pub architecture: Option<String>,
    /// `general.name`.
    pub name: Option<String>,
    /// `general.license`.
    pub license: Option<String>,
    /// Quantization named by `general.file_type` (`Q8_0`, `F16`, …).
    pub quantization: Option<String>,
    /// `<arch>.embedding_length`.
    pub dims: Option<usize>,
    /// `<arch>.context_length`.
    pub context: Option<usize>,
    /// `<arch>.pooling_type`, when it is one Rueca can use.
    pub pooling: Option<Pooling>,
}

/// A scalar or string value; arrays are skipped.
enum Value {
    Int(u64),
    Text(String),
    Other,
}

struct Reader<R: Read> {
    inner: R,
}

impl<R: Read> Reader<R> {
    fn bytes<const N: usize>(&mut self) -> std::io::Result<[u8; N]> {
        let mut b = [0_u8; N];
        self.inner.read_exact(&mut b)?;
        Ok(b)
    }

    fn u32(&mut self) -> std::io::Result<u32> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }

    fn u64(&mut self) -> std::io::Result<u64> {
        Ok(u64::from_le_bytes(self.bytes()?))
    }

    fn len(&mut self) -> std::io::Result<u64> {
        let n = self.u64()?;
        if n > MAX_LEN {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "length out of range"));
        }
        Ok(n)
    }

    fn skip(&mut self, n: u64) -> std::io::Result<()> {
        let copied = std::io::copy(&mut (&mut self.inner).take(n), &mut std::io::sink())?;
        if copied == n { Ok(()) } else { Err(std::io::ErrorKind::UnexpectedEof.into()) }
    }

    fn string(&mut self) -> std::io::Result<String> {
        let n = self.len()? as usize;
        let mut b = vec![0_u8; n];
        self.inner.read_exact(&mut b)?;
        Ok(String::from_utf8_lossy(&b).into_owned())
    }

    /// Bytes of a fixed-size value type, `None` for strings and arrays.
    fn fixed(ty: u32) -> Option<u64> {
        match ty {
            0 | 1 | 7 => Some(1),
            2 | 3 => Some(2),
            4..=6 => Some(4),
            10..=12 => Some(8),
            _ => None,
        }
    }

    fn value(&mut self, ty: u32) -> std::io::Result<Value> {
        let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "unknown value type");
        Ok(match ty {
            0 | 7 => Value::Int(u64::from(self.bytes::<1>()?[0])),
            2 => Value::Int(u64::from(u16::from_le_bytes(self.bytes()?))),
            4 => Value::Int(u64::from(self.u32()?)),
            // Signed integers: metadata counts are never negative.
            5 => Value::Int(u64::try_from(i32::from_le_bytes(self.bytes()?)).unwrap_or(0)),
            10 => Value::Int(self.u64()?),
            11 => Value::Int(u64::try_from(i64::from_le_bytes(self.bytes()?)).unwrap_or(0)),
            8 => Value::Text(self.string()?),
            9 => {
                let elem = self.u32()?;
                let count = self.len()?;
                match (elem, Self::fixed(elem)) {
                    (_, Some(size)) => self.skip(size * count)?,
                    (8, None) => {
                        for _ in 0..count {
                            let n = self.len()?;
                            self.skip(n)?;
                        }
                    }
                    _ => return Err(bad()),
                }
                Value::Other
            }
            other => {
                self.skip(Self::fixed(other).ok_or_else(bad)?)?;
                Value::Other
            }
        })
    }
}

/// llama.cpp's `llama_ftype` names for the common file types.
fn file_type(n: u64) -> Option<&'static str> {
    Some(match n {
        0 => "F32",
        1 => "F16",
        2 => "Q4_0",
        3 => "Q4_1",
        7 => "Q8_0",
        8 => "Q5_0",
        9 => "Q5_1",
        10 => "Q2_K",
        11 => "Q3_K_S",
        12 => "Q3_K_M",
        13 => "Q3_K_L",
        14 => "Q4_K_S",
        15 => "Q4_K_M",
        16 => "Q5_K_S",
        17 => "Q5_K_M",
        18 => "Q6_K",
        32 => "BF16",
        _ => return None,
    })
}

/// Reads the metadata of a GGUF stream.
fn parse(inner: impl Read) -> std::io::Result<GgufMeta> {
    let mut r = Reader { inner };
    if &r.bytes::<4>()? != b"GGUF" {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "not a GGUF file (bad magic)"));
    }
    let version = r.u32()?;
    if !(2..=3).contains(&version) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("GGUF version {version} is not supported (2 and 3 are)"),
        ));
    }
    let _tensors = r.u64()?;
    let pairs = r.len()?;
    let mut ints: HashMap<String, u64> = HashMap::new();
    let mut texts: HashMap<String, String> = HashMap::new();
    for _ in 0..pairs {
        let key = r.string()?;
        let ty = r.u32()?;
        match r.value(ty)? {
            Value::Int(n) => drop(ints.insert(key, n)),
            Value::Text(s) => drop(texts.insert(key, s)),
            Value::Other => {}
        }
    }
    let architecture = texts.remove("general.architecture");
    let of = |suffix: &str| architecture.as_ref().and_then(|a| ints.get(&format!("{a}.{suffix}")).copied());
    let size = |suffix: &str| of(suffix).and_then(|n| usize::try_from(n).ok()).filter(|n| *n > 0);
    Ok(GgufMeta {
        dims: size("embedding_length"),
        context: size("context_length"),
        pooling: match of("pooling_type") {
            Some(1) => Some(Pooling::Mean),
            Some(2) => Some(Pooling::Cls),
            Some(3) => Some(Pooling::Last),
            _ => None,
        },
        quantization: ints.get("general.file_type").and_then(|n| file_type(*n)).map(str::to_string),
        name: texts.remove("general.name"),
        license: texts.remove("general.license"),
        architecture,
    })
}

/// Reads the metadata of the GGUF file at `path`.
///
/// # Errors
///
/// [`Error::Io`] when the file cannot be read, [`Error::Invalid`] when it
/// is not a GGUF file of a supported version.
pub fn read(path: &Path) -> Result<GgufMeta> {
    let file = File::open(path).map_err(|e| Error::io(format!("cannot read {}", path.display()), e))?;
    parse(BufReader::with_capacity(1 << 16, file)).map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))
}

/// Bytes of a minimal GGUF header with the given metadata, for tests: a
/// file the reader accepts and no runtime can load.
#[must_use]
pub fn synthetic(arch: &str, dims: u32, context: u32, pooling: Option<u32>) -> Vec<u8> {
    fn text(out: &mut Vec<u8>, s: &str) {
        out.extend((s.len() as u64).to_le_bytes());
        out.extend(s.as_bytes());
    }
    let mut pairs: Vec<(String, Option<u32>, Option<&str>)> = vec![
        ("general.architecture".into(), None, Some(arch)),
        ("general.name".into(), None, Some("synthetic")),
        ("general.file_type".into(), Some(7), None),
        (format!("{arch}.embedding_length"), Some(dims), None),
        (format!("{arch}.context_length"), Some(context), None),
    ];
    if let Some(p) = pooling {
        pairs.push((format!("{arch}.pooling_type"), Some(p), None));
    }
    let mut out = b"GGUF".to_vec();
    out.extend(3_u32.to_le_bytes());
    out.extend(0_u64.to_le_bytes());
    // One more pair: a string array, which the reader must skip.
    out.extend((pairs.len() as u64 + 1).to_le_bytes());
    text(&mut out, "tokenizer.ggml.tokens");
    out.extend(9_u32.to_le_bytes());
    out.extend(8_u32.to_le_bytes());
    out.extend(2_u64.to_le_bytes());
    text(&mut out, "[CLS]");
    text(&mut out, "[SEP]");
    for (key, int, s) in pairs {
        text(&mut out, &key);
        match (int, s) {
            (Some(n), _) => {
                out.extend(4_u32.to_le_bytes());
                out.extend(n.to_le_bytes());
            }
            (None, s) => {
                out.extend(8_u32.to_le_bytes());
                text(&mut out, s.unwrap_or_default());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_declared_metadata() {
        let m = parse(synthetic("bert", 384, 512, Some(1)).as_slice()).unwrap();
        assert_eq!((m.dims, m.context, m.pooling), (Some(384), Some(512), Some(Pooling::Mean)));
        assert_eq!((m.architecture.as_deref(), m.name.as_deref()), (Some("bert"), Some("synthetic")));
        assert_eq!(m.quantization.as_deref(), Some("Q8_0"));
        let last = parse(synthetic("qwen3", 1024, 32_768, Some(3)).as_slice()).unwrap();
        assert_eq!((last.dims, last.pooling), (Some(1024), Some(Pooling::Last)));
    }

    #[test]
    fn a_missing_or_unusable_pooling_is_none() {
        assert_eq!(parse(synthetic("bert", 8, 8, None).as_slice()).unwrap().pooling, None);
        assert_eq!(parse(synthetic("bert", 8, 8, Some(0)).as_slice()).unwrap().pooling, None);
        assert_eq!(parse(synthetic("bert", 8, 8, Some(4)).as_slice()).unwrap().pooling, None);
    }

    #[test]
    fn rejects_what_is_not_gguf() {
        assert!(parse(&b"GGML\x03\0\0\0"[..]).unwrap_err().to_string().contains("bad magic"));
        let mut v1 = synthetic("bert", 8, 8, None);
        v1[4] = 1;
        assert!(parse(v1.as_slice()).unwrap_err().to_string().contains("version 1"));
        let cut = synthetic("bert", 8, 8, None);
        assert!(parse(&cut[..cut.len() - 3]).is_err());
        let dir = tempfile::tempdir().unwrap();
        assert!(read(&dir.path().join("none.gguf")).unwrap_err().to_string().contains("cannot read"));
    }
}
