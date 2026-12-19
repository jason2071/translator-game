//! Minimal Godot 4.7 exported-PCK (format version 4) reader / patcher.
//!
//! Exported Godot games pack their resources into a `.pck` file beside the
//! executable (or inside `pack/` for DLC packs). The tested Godot 4.7.2 layout
//! is unencrypted and stores the directory at the header's `dir_offset`, with
//! each file offset relative to `file_base`:
//!
//! ```text
//! header:  "GDPC" | pack_version=4 | ver_major | ver_minor | ver_patch |
//!          flags (2 = relative file base) | file_base u64 | dir_offset u64
//! dir:     entry_count u32, then per entry:
//!          path_len u32 | path bytes padded to 4 |
//!          offset u64 | size u64 | md5 [u8; 16] | flags u32
//! data:    file_base + offset
//! ```
//!
//! Reading validates magic, format version, flags, bounds, and each entry's
//! MD5. Writing is intentionally conservative: it preserves the original pack
//! bytes and directory layout, appends only the replaced entry's bytes (4-byte
//! aligned), and patches that entry's offset / size / MD5 in place. When a
//! replacement is byte-identical to the original entry the pack is reported
//! unchanged, which keeps `extract → inject` round-trips byte-identical.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const PACK_HEADER_MAGIC: &[u8; 4] = b"GDPC";
const PACK_FORMAT_VERSION: u32 = 4;
const FLAG_DIR_ENCRYPTED: u32 = 1;
const FLAG_REL_FILEBASE: u32 = 2;
const HEADER_FIELDS_LEN: usize = 40;
const ENTRY_FIXED_LEN: usize = 36; // offset 8 + size 8 + md5 16 + flags 4

/// One file entry in a PCK directory.
#[derive(Debug, Clone)]
pub struct PckEntry {
    pub path: String,
    pub off: u64,
    pub size: u64,
    pub md5: [u8; 16],
    pub flags: u32,
    /// Absolute byte position of this entry's `offset` field in the pack file,
    /// so [`Pck::repack`] can patch offset/size/MD5 in place.
    record_pos: usize,
}

impl PckEntry {
    pub fn is_encrypted(&self) -> bool {
        self.flags & FLAG_DIR_ENCRYPTED != 0
    }
}

/// Parsed PCK file (header + directory; entries are read on demand).
#[derive(Debug, Clone)]
pub struct Pck {
    path: PathBuf,
    file_len: u64,
    file_base: u64,
    #[allow(dead_code)]
    dir_offset: u64,
    entries: Vec<PckEntry>,
}

impl Pck {
    /// Parse and validate a PCK's header and directory. Does not read file data.
    pub fn open(path: &Path) -> Result<Self> {
        let mut f = File::open(path).with_context(|| format!("opening PCK {}", path.display()))?;
        let file_len = f.metadata()?.len();
        if file_len < HEADER_FIELDS_LEN as u64 {
            bail!("not a Godot PCK (too short): {}", path.display());
        }

        let mut head = [0u8; HEADER_FIELDS_LEN];
        f.read_exact(&mut head)?;
        if &head[0..4] != PACK_HEADER_MAGIC {
            bail!("not a Godot PCK (bad magic): {}", path.display());
        }
        let pack_version = u32::from_le_bytes(head[4..8].try_into().unwrap());
        let major = u32::from_le_bytes(head[8..12].try_into().unwrap());
        let minor = u32::from_le_bytes(head[12..16].try_into().unwrap());
        let patch = u32::from_le_bytes(head[16..20].try_into().unwrap());
        let flags = u32::from_le_bytes(head[20..24].try_into().unwrap());
        let file_base = u64::from_le_bytes(head[24..32].try_into().unwrap());
        let dir_offset = u64::from_le_bytes(head[32..40].try_into().unwrap());

        check_header(
            pack_version,
            major,
            minor,
            patch,
            flags,
            file_base,
            dir_offset,
            file_len,
        )?;

        if dir_offset < HEADER_FIELDS_LEN as u64 || dir_offset > file_base || file_base > file_len {
            bail!(
                "corrupt Godot PCK header (dir={dir_offset:#x}, base={file_base:#x}, len={file_len:#x}): {}",
                path.display()
            );
        }
        // The directory lives between dir_offset and file_base (in the tested
        // Godot 4.7 layout file_base is 1 MiB, so the directory window is ~1 MiB).
        let dir_len = usize::try_from(file_base - dir_offset)
            .map_err(|_| anyhow!("PCK directory window is too large"))?;
        if dir_len > 64 * 1024 * 1024 {
            bail!(
                "unsupported Godot PCK directory window ({dir_len} bytes): {}",
                path.display()
            );
        }
        let mut dir_buf = vec![0u8; dir_len];
        f.seek(SeekFrom::Start(dir_offset))?;
        f.read_exact(&mut dir_buf)?;

        let entries = parse_directory(&dir_buf, dir_offset as usize, file_base, file_len)
            .with_context(|| format!("parsing PCK directory {}", path.display()))?;

        Ok(Self {
            path: path.to_path_buf(),
            file_len,
            file_base,
            dir_offset,
            entries,
        })
    }

    pub fn entries(&self) -> &[PckEntry] {
        &self.entries
    }

    pub fn entry(&self, path: &str) -> Option<&PckEntry> {
        self.entries.iter().find(|e| e.path == path)
    }

    /// Read one entry's bytes and verify its stored MD5.
    pub fn read_entry(&self, path: &str) -> Result<Vec<u8>> {
        let e = self
            .entry(path)
            .ok_or_else(|| anyhow!("PCK entry not found: {path}"))?;
        if e.is_encrypted() {
            bail!("PCK entry is encrypted (unsupported): {path}");
        }
        let actual = self
            .file_base
            .checked_add(e.off)
            .ok_or_else(|| anyhow!("PCK entry offset overflow: {path}"))?;
        let end = actual
            .checked_add(e.size)
            .ok_or_else(|| anyhow!("PCK entry size overflow: {path}"))?;
        if end > self.file_len {
            bail!("PCK entry points past end of file: {path}");
        }
        let mut f = File::open(&self.path)
            .with_context(|| format!("opening PCK {}", self.path.display()))?;
        f.seek(SeekFrom::Start(actual))?;
        let mut buf =
            vec![0u8; usize::try_from(e.size).map_err(|_| anyhow!("PCK entry too large: {path}"))?];
        f.read_exact(&mut buf)?;
        let digest = md5::compute(&buf).0;
        if digest != e.md5 {
            bail!("PCK entry MD5 mismatch (corrupt pack?): {path}");
        }
        Ok(buf)
    }

    /// Build a new pack with `replacements` (entry path → full new bytes).
    ///
    /// Returns `Ok(None)` when every replacement is byte-identical to the entry
    /// already stored — the caller can keep the original pack untouched. When
    /// something changed, the original pack bytes are preserved, each changed
    /// entry is appended (4-byte aligned) at the end, and that entry's
    /// offset/size/MD5 fields in the directory are patched in place.
    pub fn repack(&self, replacements: &BTreeMap<String, Vec<u8>>) -> Result<Option<Vec<u8>>> {
        for path in replacements.keys() {
            if self.entry(path).is_none() {
                bail!("PCK repack targets unknown entry: {path}");
            }
        }
        let original = std::fs::read(&self.path)
            .with_context(|| format!("reading PCK {}", self.path.display()))?;
        if original.len() as u64 != self.file_len {
            bail!(
                "PCK changed on disk while preparing repack: {}",
                self.path.display()
            );
        }
        let mut out = original;
        let mut changed = 0usize;

        for e in &self.entries {
            let Some(data) = replacements.get(&e.path) else {
                continue;
            };
            let digest = md5::compute(data).0;
            if data.len() as u64 == e.size && digest == e.md5 {
                continue;
            }
            if e.record_pos + 32 > out.len() {
                bail!("corrupt PCK directory record position: {}", e.path);
            }
            // Keep the data area 4-byte aligned; only this entry moves.
            while out.len() % 4 != 0 {
                out.push(0);
            }
            let actual = u64::try_from(out.len()).map_err(|_| anyhow!("PCK grew too large"))?;
            let stored = actual
                .checked_sub(self.file_base)
                .ok_or_else(|| anyhow!("PCK data would start before file_base"))?;
            out[e.record_pos..e.record_pos + 8].copy_from_slice(&stored.to_le_bytes());
            out[e.record_pos + 8..e.record_pos + 16]
                .copy_from_slice(&(data.len() as u64).to_le_bytes());
            out[e.record_pos + 16..e.record_pos + 32].copy_from_slice(&digest);
            out.extend_from_slice(data);
            changed += 1;
        }

        Ok((changed > 0).then_some(out))
    }
}

fn check_header(
    pack_version: u32,
    major: u32,
    minor: u32,
    patch: u32,
    flags: u32,
    file_base: u64,
    dir_offset: u64,
    file_len: u64,
) -> Result<()> {
    if pack_version != PACK_FORMAT_VERSION {
        bail!(
            "unsupported Godot PCK format v{pack_version} (Godot {major}.{minor}.{patch}); only v{PACK_FORMAT_VERSION} (Godot 4.7) is supported"
        );
    }
    if flags & FLAG_DIR_ENCRYPTED != 0 {
        bail!("encrypted Godot PCK is not supported");
    }
    if flags & FLAG_REL_FILEBASE == 0 {
        bail!("unsupported Godot PCK flags {flags:#x} (expected relative file base)");
    }
    if file_base > file_len || dir_offset < HEADER_FIELDS_LEN as u64 || dir_offset > file_base {
        bail!("corrupt Godot PCK header (dir={dir_offset:#x}, base={file_base:#x}, len={file_len:#x})");
    }
    Ok(())
}

fn parse_directory(
    dir: &[u8],
    dir_offset: usize,
    file_base: u64,
    file_len: u64,
) -> Result<Vec<PckEntry>> {
    let mut pos = 0usize;
    let u32_at = |pos: usize| -> Result<u32> {
        dir.get(pos..pos + 4)
            .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
            .ok_or_else(|| anyhow!("truncated PCK directory"))
    };
    let count = u32_at(pos)? as usize;
    pos += 4;
    if count > 1_000_000 {
        bail!("implausible PCK file count: {count}");
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let plen = u32_at(pos)? as usize;
        pos += 4;
        let padded = (plen + 3) & !3;
        let path_end = pos
            .checked_add(plen)
            .ok_or_else(|| anyhow!("PCK path length overflow"))?;
        let rec_end = pos
            .checked_add(padded)
            .and_then(|p| p.checked_add(ENTRY_FIXED_LEN))
            .ok_or_else(|| anyhow!("PCK directory entry overflow"))?;
        if path_end > dir.len() || rec_end > dir.len() {
            bail!("truncated PCK directory entry");
        }
        let raw_path = &dir[pos..path_end];
        // Godot stores the path length padded to 4 bytes, with trailing NUL padding
        // included in `plen` (e.g. 76 for a 74-byte path).
        let raw_path = raw_path.split(|b| *b == 0).next().unwrap_or(&[]);
        let path = String::from_utf8(raw_path.to_vec())
            .map_err(|_| anyhow!("PCK entry path is not valid UTF-8"))?;
        if path.is_empty() {
            bail!("PCK entry with empty path");
        }
        pos += padded;
        let record_pos = dir_offset + pos;
        let off = u64::from_le_bytes(dir[pos..pos + 8].try_into().unwrap());
        let size = u64::from_le_bytes(dir[pos + 8..pos + 16].try_into().unwrap());
        let md5: [u8; 16] = dir[pos + 16..pos + 32].try_into().unwrap();
        let flags = u32::from_le_bytes(dir[pos + 32..pos + 36].try_into().unwrap());
        pos += ENTRY_FIXED_LEN;
        if flags & FLAG_DIR_ENCRYPTED != 0 {
            bail!("encrypted PCK entry is not supported: {path}");
        }
        let actual = file_base
            .checked_add(off)
            .ok_or_else(|| anyhow!("PCK entry offset overflow: {path}"))?;
        let end = actual
            .checked_add(size)
            .ok_or_else(|| anyhow!("PCK entry size overflow: {path}"))?;
        if end > file_len {
            bail!("PCK entry points past end of file: {path}");
        }
        entries.push(PckEntry {
            path,
            off,
            size,
            md5,
            flags,
            record_pos,
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal valid Godot 4.7 PCK v4 for tests.
    pub(crate) fn build_test_pck(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let dir_offset = 0x40usize;
        let file_base = 0x1000usize;
        let mut dir = Vec::new();
        dir.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for (path, data) in entries {
            let pb = path.as_bytes();
            dir.extend_from_slice(&(pb.len() as u32).to_le_bytes());
            dir.extend_from_slice(pb);
            while dir.len() % 4 != 0 {
                dir.push(0);
            }
            dir.extend_from_slice(&0u64.to_le_bytes()); // patched below
            dir.extend_from_slice(&(data.len() as u64).to_le_bytes());
            dir.extend_from_slice(&md5::compute(data).0);
            dir.extend_from_slice(&0u32.to_le_bytes());
        }
        let mut buf = vec![0u8; file_base];
        buf[0..4].copy_from_slice(PACK_HEADER_MAGIC);
        buf[4..8].copy_from_slice(&PACK_FORMAT_VERSION.to_le_bytes());
        buf[8..12].copy_from_slice(&4u32.to_le_bytes());
        buf[12..16].copy_from_slice(&7u32.to_le_bytes());
        buf[16..20].copy_from_slice(&2u32.to_le_bytes());
        buf[20..24].copy_from_slice(&FLAG_REL_FILEBASE.to_le_bytes());
        buf[24..32].copy_from_slice(&(file_base as u64).to_le_bytes());
        buf[32..40].copy_from_slice(&(dir_offset as u64).to_le_bytes());
        buf[dir_offset..dir_offset + dir.len()].copy_from_slice(&dir);
        // Patch offsets and append data in entry order.
        let mut dpos = dir_offset + 4;
        for (path, data) in entries {
            let plen = path.len();
            dpos += 4 + ((plen + 3) & !3);
            while buf.len() % 4 != 0 {
                buf.push(0);
            }
            let stored = (buf.len() - file_base) as u64;
            buf[dpos..dpos + 8].copy_from_slice(&stored.to_le_bytes());
            dpos += 8 + 8 + 16 + 4;
            buf.extend_from_slice(data);
        }
        buf
    }

    #[test]
    fn reads_entries_and_verifies_md5() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("game.pck");
        let bytes = build_test_pck(&[
            ("project.binary", b"ECFG"),
            ("i18n/translations.csv", b"keys,en\nA,Hello\n"),
        ]);
        std::fs::write(&p, &bytes).unwrap();
        let pck = Pck::open(&p).unwrap();
        assert_eq!(pck.entries().len(), 2);
        assert_eq!(
            pck.read_entry("i18n/translations.csv").unwrap(),
            b"keys,en\nA,Hello\n"
        );
        assert!(pck.read_entry("missing").is_err());
    }

    #[test]
    fn rejects_encrypted_or_unsupported_header() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("enc.pck");
        let mut bytes = build_test_pck(&[("project.binary", b"ECFG")]);
        bytes[20..24].copy_from_slice(&3u32.to_le_bytes());
        std::fs::write(&p, &bytes).unwrap();
        assert!(Pck::open(&p).unwrap_err().to_string().contains("encrypted"));

        let mut bytes = build_test_pck(&[("project.binary", b"ECFG")]);
        bytes[4..8].copy_from_slice(&2u32.to_le_bytes());
        std::fs::write(&p, &bytes).unwrap();
        assert!(Pck::open(&p)
            .unwrap_err()
            .to_string()
            .contains("unsupported"));
    }

    #[test]
    fn repack_patches_only_changed_entry_and_preserves_identity() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("game.pck");
        let orig = build_test_pck(&[
            ("project.binary", b"ECFG"),
            ("i18n/translations.csv", b"keys,en\nA,Hello\n"),
        ]);
        std::fs::write(&p, &orig).unwrap();
        let pck = Pck::open(&p).unwrap();

        // Identity: same bytes -> no rewrite.
        let mut same = BTreeMap::new();
        same.insert(
            "i18n/translations.csv".to_string(),
            b"keys,en\nA,Hello\n".to_vec(),
        );
        assert!(pck.repack(&same).unwrap().is_none());

        // Change: directory updated, other entry stays untouched.
        let mut repl = BTreeMap::new();
        repl.insert(
            "i18n/translations.csv".to_string(),
            "keys,en\nA,สวัสดี\n".as_bytes().to_vec(),
        );
        let rebuilt = pck.repack(&repl).unwrap().unwrap();
        std::fs::write(&p, &rebuilt).unwrap();
        let pck2 = Pck::open(&p).unwrap();
        assert_eq!(pck2.read_entry("project.binary").unwrap(), b"ECFG");
        assert_eq!(
            String::from_utf8(pck2.read_entry("i18n/translations.csv").unwrap()).unwrap(),
            "keys,en\nA,สวัสดี\n"
        );
        // The original pack bytes stay intact outside the patched directory record;
        // the replacement is appended at the end (4-byte aligned).
        assert!(rebuilt.len() > orig.len());
        assert_eq!(orig.len() % 4, 0);
        let changed = pck.entry("i18n/translations.csv").unwrap();
        let rp = changed.record_pos;
        assert_eq!(&rebuilt[..rp], &orig[..rp]);
        assert_eq!(&rebuilt[rp + 32..orig.len()], &orig[rp + 32..orig.len()]);
        assert_eq!(&rebuilt[orig.len()..], "keys,en\nA,สวัสดี\n".as_bytes());
    }
}
