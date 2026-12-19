use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use super::SourceError;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bundle {
    pub files: BTreeMap<String, Vec<u8>>,
    pub entrypoint: Option<String>,
}

fn clean(path: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for c in Path::new(path).components() {
        match c {
            Component::Normal(p) => parts.push(p.to_str()?.to_string()),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_sha256(field: &str, value: &str) -> Result<String, SourceError> {
    let hex = value
        .strip_prefix("sha256:")
        .unwrap_or(value)
        .to_ascii_lowercase();
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(hex)
    } else {
        Err(SourceError::DigestMalformed {
            field: field.to_string(),
            value: value.to_string(),
        })
    }
}

pub fn verify(what: &str, bytes: &[u8], expected_hex: &str) -> Result<(), SourceError> {
    let actual = sha256_hex(bytes);
    if actual == expected_hex {
        Ok(())
    } else {
        Err(SourceError::DigestMismatch {
            what: what.to_string(),
            expected: expected_hex.to_string(),
            actual,
        })
    }
}

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
const TAR_OVERHEAD: u64 = 1 << 20;

fn is_tar(bytes: &[u8]) -> bool {
    bytes.len() >= 262 && &bytes[257..262] == b"ustar"
}

impl Bundle {
    #[must_use]
    pub fn single(name: &str, bytes: Vec<u8>) -> Self {
        let name = clean(name).unwrap_or_else(|| "main".to_string());
        Self {
            files: BTreeMap::from([(name.clone(), bytes)]),
            entrypoint: Some(name),
        }
    }

    pub fn from_bytes(name_hint: &str, bytes: Vec<u8>, limit: u64) -> Result<Self, SourceError> {
        if bytes.starts_with(&GZIP_MAGIC) {
            let cap = limit.saturating_mul(2).saturating_add(TAR_OVERHEAD);
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(bytes.as_slice())
                .take(cap.saturating_add(1))
                .read_to_end(&mut out)
                .map_err(|e| SourceError::Malformed(format!("gzip {name_hint}: {e}")))?;
            if out.len() as u64 > cap {
                return Err(SourceError::Malformed(format!(
                    "{name_hint} unpacks past {limit} bytes"
                )));
            }
            if is_tar(&out) {
                return Self::from_tar(name_hint, &out, limit);
            }
            let inner = name_hint
                .strip_suffix(".gz")
                .unwrap_or(name_hint)
                .to_string();
            return Ok(Self::single(&inner, out));
        }
        if is_tar(&bytes) {
            return Self::from_tar(name_hint, &bytes, limit);
        }
        Ok(Self::single(name_hint, bytes))
    }

    fn from_tar(name_hint: &str, bytes: &[u8], limit: u64) -> Result<Self, SourceError> {
        let mut files = BTreeMap::new();
        let mut total = 0u64;
        let mut archive = tar::Archive::new(bytes);
        let entries = archive
            .entries()
            .map_err(|e| SourceError::Malformed(format!("tar {name_hint}: {e}")))?;
        for entry in entries {
            let mut entry =
                entry.map_err(|e| SourceError::Malformed(format!("tar {name_hint}: {e}")))?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let raw = entry
                .path()
                .map_err(|e| SourceError::Malformed(format!("tar {name_hint}: {e}")))?
                .to_string_lossy()
                .to_string();
            let Some(path) = clean(&raw) else {
                return Err(SourceError::Malformed(format!(
                    "tar {name_hint}: entry {raw:?} escapes the bundle root"
                )));
            };
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| SourceError::Malformed(format!("tar {name_hint}: {e}")))?;
            total += buf.len() as u64;
            if total > limit {
                return Err(SourceError::Malformed(format!(
                    "{name_hint} unpacks past {limit} bytes"
                )));
            }
            files.insert(path, buf);
        }
        if files.is_empty() {
            return Err(SourceError::Malformed(format!(
                "tar {name_hint} holds no files"
            )));
        }
        Ok(Self::strip_common_root(Self {
            files,
            entrypoint: None,
        }))
    }

    fn strip_common_root(self) -> Self {
        let first: Option<String> = self
            .files
            .keys()
            .next()
            .and_then(|k| k.split_once('/').map(|(a, _)| a.to_string()));
        let Some(root) = first else {
            return self;
        };
        let prefix = format!("{root}/");
        if !self.files.keys().all(|k| k.starts_with(&prefix)) {
            return self;
        }
        Self {
            files: self
                .files
                .into_iter()
                .map(|(k, v)| (k[prefix.len()..].to_string(), v))
                .collect(),
            entrypoint: self.entrypoint,
        }
    }

    pub fn from_dir(dir: &Path, limit: u64) -> Result<Self, SourceError> {
        let mut files = BTreeMap::new();
        let mut total = 0u64;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let rd = std::fs::read_dir(&d)
                .map_err(|e| SourceError::NotFound(format!("{}: {e}", d.display())))?;
            for entry in rd.flatten() {
                let p = entry.path();
                let name = entry.file_name();
                if name == ".git" {
                    continue;
                }
                let ft = entry
                    .file_type()
                    .map_err(|e| SourceError::Malformed(format!("{}: {e}", p.display())))?;
                if ft.is_dir() {
                    stack.push(p);
                } else if ft.is_file() {
                    let rel = p
                        .strip_prefix(dir)
                        .map_err(|e| SourceError::Malformed(e.to_string()))?
                        .to_string_lossy()
                        .replace('\\', "/");
                    let bytes = std::fs::read(&p)
                        .map_err(|e| SourceError::Malformed(format!("{}: {e}", p.display())))?;
                    total += bytes.len() as u64;
                    if total > limit {
                        return Err(SourceError::Malformed(format!(
                            "{} holds more than {limit} bytes",
                            dir.display()
                        )));
                    }
                    files.insert(rel, bytes);
                }
            }
        }
        Ok(Self {
            files,
            entrypoint: None,
        })
    }

    #[must_use]
    pub fn with_entrypoint(mut self, entrypoint: Option<&str>) -> Self {
        if let Some(e) = entrypoint.and_then(clean) {
            self.entrypoint = Some(e);
        }
        self
    }

    pub fn subdir(self, dir: &str) -> Result<Self, SourceError> {
        let Some(dir) = clean(dir) else {
            return Ok(self);
        };
        let prefix = format!("{dir}/");
        let files: BTreeMap<String, Vec<u8>> = self
            .files
            .into_iter()
            .filter_map(|(k, v)| k.strip_prefix(&prefix).map(|r| (r.to_string(), v)))
            .collect();
        if files.is_empty() {
            return Err(SourceError::NotFound(format!(
                "subdirectory {dir} is empty or absent in the bundle"
            )));
        }
        Ok(Self {
            files,
            entrypoint: None,
        })
    }

    #[must_use]
    pub fn digest(&self) -> String {
        let mut h = ring::digest::Context::new(&ring::digest::SHA256);
        for (path, bytes) in &self.files {
            h.update(path.as_bytes());
            h.update(&[0]);
            h.update(&(bytes.len() as u64).to_be_bytes());
            h.update(bytes);
        }
        hex_lower(h.finish().as_ref())
    }

    pub fn text(&self, path: &str) -> Result<String, SourceError> {
        let bytes = self
            .files
            .get(path)
            .ok_or_else(|| SourceError::NotFound(format!("bundle has no file {path}")))?;
        String::from_utf8(bytes.clone())
            .map_err(|_| SourceError::Malformed(format!("{path} is not UTF-8")))
    }

    #[must_use]
    pub fn top_level(&self) -> Vec<&str> {
        self.files
            .keys()
            .filter(|k| !k.contains('/'))
            .map(String::as_str)
            .collect()
    }

    pub fn materialize(&self, dir: &Path) -> Result<PathBuf, SourceError> {
        if dir.exists() {
            std::fs::remove_dir_all(dir)
                .map_err(|e| SourceError::Malformed(format!("{}: {e}", dir.display())))?;
        }
        for (path, bytes) in &self.files {
            let target = dir.join(path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| SourceError::Malformed(format!("{}: {e}", parent.display())))?;
            }
            std::fs::write(&target, bytes)
                .map_err(|e| SourceError::Malformed(format!("{}: {e}", target.display())))?;
        }
        Ok(dir.to_path_buf())
    }
}

#[cfg(test)]
pub(crate) fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, bytes) in files {
        let mut header = tar::Header::new_ustar();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, path, *bytes).unwrap();
    }
    let tar = builder.into_inner().unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut gz, &tar).unwrap();
    gz.finish().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_body_is_a_one_file_bundle_with_itself_as_entrypoint() {
        let b = Bundle::from_bytes("main.tf", b"resource \"x\" \"y\" {}".to_vec(), 1024).unwrap();
        assert_eq!(b.entrypoint.as_deref(), Some("main.tf"));
        assert_eq!(b.files.len(), 1);
    }

    #[test]
    fn a_tar_gz_unpacks_and_strips_one_common_root() {
        let bytes = tar_gz(&[("mod-1.0/main.tf", b"a"), ("mod-1.0/vars.tf", b"b")]);
        let b = Bundle::from_bytes("m.tgz", bytes, 1024).unwrap();
        assert_eq!(b.top_level(), vec!["main.tf", "vars.tf"]);
    }

    #[test]
    fn a_tar_entry_that_escapes_the_root_is_refused() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        let name = b"../evil.tf";
        header.as_ustar_mut().unwrap().name[..name.len()].copy_from_slice(name);
        header.set_size(1);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder.append(&header, &b"x"[..]).unwrap();
        let raw = builder.into_inner().unwrap();
        assert!(matches!(
            Bundle::from_bytes("x.tar", raw, 1024),
            Err(SourceError::Malformed(_))
        ));
    }

    #[test]
    fn a_bomb_past_the_limit_is_refused() {
        let big = vec![b'a'; 4096];
        let bytes = tar_gz(&[("a.tf", &big)]);
        assert!(matches!(
            Bundle::from_bytes("x.tgz", bytes, 1000),
            Err(SourceError::Malformed(_))
        ));
    }

    #[test]
    fn the_tree_digest_is_stable_and_moves_with_any_byte_or_path() {
        let a =
            Bundle::from_bytes("x", tar_gz(&[("r/a.tf", b"1"), ("r/b.tf", b"2")]), 1024).unwrap();
        let b =
            Bundle::from_bytes("x", tar_gz(&[("q/b.tf", b"2"), ("q/a.tf", b"1")]), 1024).unwrap();
        assert_eq!(a.digest(), b.digest());
        let c =
            Bundle::from_bytes("x", tar_gz(&[("r/a.tf", b"1"), ("r/b.tf", b"3")]), 1024).unwrap();
        assert_ne!(a.digest(), c.digest());
    }

    #[test]
    fn verify_says_no_on_one_flipped_byte() {
        let hex = sha256_hex(b"body");
        assert_eq!(verify("x", b"body", &hex), Ok(()));
        assert!(matches!(
            verify("x", b"bodY", &hex),
            Err(SourceError::DigestMismatch { .. })
        ));
        assert_eq!(parse_sha256("f", &format!("sha256:{hex}")).unwrap(), hex);
        assert!(parse_sha256("f", "sha256:zz").is_err());
    }
}
