//! The shader cache's entries in one file. A cache folder held 130,161 small
//! files (5 GB): each lookup opened one, which costs far more than the bytes
//! it reads. At the start, once enough loose entries pile up, they are
//! written into `packed.vpk` (with the entries packed before) and removed;
//! lookups then read the pack at an offset from its index, kept in memory.
//! New translations still go to loose files and join the pack at a later
//! start. `VICTORY_SHADER_PACK=0` turns it off.
//!
//! Form: `VPK1`, entry count (u32), then per entry its name's length (u16),
//! its name (`ab/cdef..`, as the loose file's path under the folder), its
//! offset from the start of the file (u64) and length (u32); then the bytes.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

const NAME: &str = "packed.vpk";
const MAGIC: &[u8; 4] = b"VPK1";
/// Fewer loose entries than this are left loose: packing rewrites the pack.
const MIN_LOOSE: usize = 4000;

pub(crate) struct Pack {
    file: File,
    index: HashMap<String, (u64, u32)>,
}

impl Pack {
    pub(crate) fn len(&self) -> usize {
        self.index.len()
    }

    /// The entry named `name`, if packed and readable.
    pub(crate) fn get(&self, name: &str) -> Option<Vec<u8>> {
        let &(offset, len) = self.index.get(name)?;
        let mut bytes = vec![0; len as usize];
        read_at(&self.file, &mut bytes, offset).ok()?;
        Some(bytes)
    }
}

pub(crate) fn enabled() -> bool {
    std::env::var_os("VICTORY_SHADER_PACK").is_none_or(|v| v != "0")
}

/// The name an entry's path has in the pack.
pub(crate) fn entry_name(dir: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(dir).ok()?;
    let mut parts = rel.components().map(|c| c.as_os_str().to_str());
    let (Some(Some(a)), Some(Some(b)), None) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    Some(format!("{a}/{b}"))
}

pub(crate) fn open(dir: &Path) -> Option<Pack> {
    let file = File::open(dir.join(NAME)).ok()?;
    let index = read_index(&file).ok()?;
    Some(Pack { file, index })
}

fn read_index(file: &File) -> std::io::Result<HashMap<String, (u64, u32)>> {
    let mut r = BufReader::with_capacity(1 << 20, file);
    let mut magic = [0; 4];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(std::io::Error::other("not a shader pack"));
    }
    let count = read_u32(&mut r)? as usize;
    let mut index = HashMap::with_capacity(count);
    for _ in 0..count {
        let mut n = [0; 2];
        r.read_exact(&mut n)?;
        let mut name = vec![0; u16::from_le_bytes(n) as usize];
        r.read_exact(&mut name)?;
        let mut off = [0; 8];
        r.read_exact(&mut off)?;
        let len = read_u32(&mut r)?;
        let name = String::from_utf8(name).map_err(std::io::Error::other)?;
        index.insert(name, (u64::from_le_bytes(off), len));
    }
    Ok(index)
}

fn read_u32(r: &mut impl Read) -> std::io::Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buf.len() {
            let n = file.seek_read(&mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            done += n;
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }
}

/// The loose entries under `dir`: name, path and length.
fn loose(dir: &Path) -> Vec<(String, PathBuf, u32)> {
    let mut out = Vec::new();
    for sub in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let a = sub.file_name();
        let Some(a) = a.to_str().filter(|a| a.len() == 2) else { continue };
        if !sub.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        for e in std::fs::read_dir(sub.path()).into_iter().flatten().flatten() {
            let b = e.file_name();
            let Some(b) = b.to_str().filter(|b| !b.starts_with('.')) else { continue };
            let Ok(meta) = e.metadata() else { continue };
            if !meta.is_file() || meta.len() > u32::MAX as u64 {
                continue;
            }
            out.push((format!("{a}/{b}"), e.path(), meta.len() as u32));
        }
    }
    out
}

/// Packs the loose entries under `dir` when there are enough of them.
/// Returns how many were packed.
pub(crate) fn build(dir: &Path) -> std::io::Result<usize> {
    let loose = loose(dir);
    if loose.len() < MIN_LOOSE {
        return Ok(0);
    }
    let old = open(dir);
    // A loose entry is newer than a packed one of the same name.
    let fresh: std::collections::HashSet<&str> = loose.iter().map(|(n, _, _)| n.as_str()).collect();
    let mut kept: Vec<(&String, u64, u32)> = old
        .as_ref()
        .map(|p| {
            p.index
                .iter()
                .filter(|(n, _)| !fresh.contains(n.as_str()))
                .map(|(n, &(o, l))| (n, o, l))
                .collect()
        })
        .unwrap_or_default();
    kept.sort_by_key(|&(_, o, _)| o);

    let names = kept.iter().map(|(n, _, l)| (n.as_str(), *l)).chain(loose.iter().map(|(n, _, l)| (n.as_str(), *l)));
    let count = kept.len() + loose.len();
    let header: u64 = 8 + names.clone().map(|(n, _)| 2 + n.len() as u64 + 12).sum::<u64>();

    let tmp = dir.join(format!("{NAME}.tmp"));
    let result = (|| -> std::io::Result<()> {
        let mut w = BufWriter::with_capacity(4 << 20, File::create(&tmp)?);
        w.write_all(MAGIC)?;
        w.write_all(&(count as u32).to_le_bytes())?;
        let mut offset = header;
        for (name, len) in names {
            w.write_all(&(name.len() as u16).to_le_bytes())?;
            w.write_all(name.as_bytes())?;
            w.write_all(&offset.to_le_bytes())?;
            w.write_all(&len.to_le_bytes())?;
            offset += len as u64;
        }
        let mut buf = Vec::new();
        if let Some(old) = &old {
            for &(_, o, l) in &kept {
                buf.resize(l as usize, 0);
                read_at(&old.file, &mut buf, o)?;
                w.write_all(&buf)?;
            }
        }
        for (_, path, len) in &loose {
            buf.clear();
            File::open(path)?.read_to_end(&mut buf)?;
            if buf.len() != *len as usize {
                return Err(std::io::Error::other("a cache entry changed while packing"));
            }
            w.write_all(&buf)?;
        }
        w.into_inner().map_err(|e| e.into_error())?.sync_all()
    })();
    drop(old);
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, dir.join(NAME))?;
    for (_, path, _) in &loose {
        let _ = std::fs::remove_file(path);
    }
    Ok(loose.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(dir: &Path, name: &str, bytes: &[u8]) {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    #[test]
    fn packs_loose_entries_and_keeps_older_packed_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for i in 0..MIN_LOOSE {
            put(dir, &format!("{:02x}/e{i}", i % 256), format!("v1 {i}").as_bytes());
        }
        assert_eq!(build(dir).unwrap(), MIN_LOOSE);
        assert!(loose(dir).is_empty());
        let pack = open(dir).unwrap();
        assert_eq!(pack.get("07/e7").unwrap(), b"v1 7");
        drop(pack);

        // A second round: one entry replaced, the rest new.
        put(dir, "07/e7", b"v2");
        for i in 0..MIN_LOOSE - 1 {
            put(dir, &format!("{:02x}/n{i}", i % 256), b"new");
        }
        assert_eq!(build(dir).unwrap(), MIN_LOOSE);
        let pack = open(dir).unwrap();
        assert_eq!(pack.len(), 2 * MIN_LOOSE - 1);
        assert_eq!(pack.get("07/e7").unwrap(), b"v2");
        assert_eq!(pack.get("08/e8").unwrap(), b"v1 8");
        assert_eq!(pack.get("00/n0").unwrap(), b"new");
        assert!(pack.get("zz/none").is_none());
    }

    #[test]
    fn few_loose_entries_stay_loose() {
        let tmp = tempfile::tempdir().unwrap();
        put(tmp.path(), "ab/cd", b"x");
        assert_eq!(build(tmp.path()).unwrap(), 0);
        assert!(open(tmp.path()).is_none());
        assert_eq!(entry_name(tmp.path(), &tmp.path().join("ab").join("cd")).as_deref(), Some("ab/cd"));
    }
}
