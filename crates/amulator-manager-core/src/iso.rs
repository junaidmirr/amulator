//! Minimal pure-Rust ISO-9660 root-directory inspector and file extractor.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result};

const SECTOR_SIZE: u64 = 2048;

#[derive(Debug, Clone)]
pub struct IsoEntry {
    pub name: String,
    pub lba: u32,
    pub size: u32,
}

fn parse_rock_ridge_nm(su: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    let mut out = String::new();
    while pos + 4 <= su.len() {
        let sig = &su[pos..pos + 2];
        let len = su[pos + 2] as usize;
        if len < 4 || pos + len > su.len() {
            break;
        }
        if sig == b"NM" && len >= 5 {
            let flags = su[pos + 4];
            if (flags & 0x06) == 0 {
                if let Ok(s) = std::str::from_utf8(&su[pos + 5..pos + len]) {
                    out.push_str(s);
                }
            }
        }
        pos += len;
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn normalize_iso_name(raw: &str) -> String {
    let no_ver = raw.split(';').next().unwrap_or(raw);
    no_ver.trim_end_matches('.').to_ascii_lowercase()
}

/// Lists top-level files in an ISO-9660 image's root directory.
pub fn list_root_entries(iso_path: &Path) -> Result<Vec<IsoEntry>> {
    let mut f = File::open(iso_path)
        .with_context(|| format!("failed to open ISO {}", iso_path.display()))?;
    let mut pvd = [0u8; SECTOR_SIZE as usize];
    f.seek(SeekFrom::Start(16 * SECTOR_SIZE))?;
    f.read_exact(&mut pvd)
        .context("failed to read ISO9660 Primary Volume Descriptor")?;
    if pvd[0] != 1 || &pvd[1..6] != b"CD001" {
        anyhow::bail!("unrecognized ISO archive (missing CD001 Primary Volume Descriptor)");
    }

    let root_lba = u32::from_le_bytes(pvd[156 + 2..156 + 6].try_into().unwrap());
    let root_len = u32::from_le_bytes(pvd[156 + 10..156 + 14].try_into().unwrap()) as usize;
    if root_len == 0 || root_len > 4 * 1024 * 1024 {
        anyhow::bail!("invalid ISO9660 root directory length");
    }

    let mut dir_buf = vec![0u8; root_len];
    f.seek(SeekFrom::Start(u64::from(root_lba) * SECTOR_SIZE))?;
    f.read_exact(&mut dir_buf)?;

    let mut entries = Vec::new();
    let mut pos = 0usize;
    while pos < dir_buf.len() {
        let rec_len = dir_buf[pos] as usize;
        if rec_len == 0 {
            // Padding to next 2048-byte sector boundary
            let next_sector = ((pos / SECTOR_SIZE as usize) + 1) * (SECTOR_SIZE as usize);
            pos = next_sector;
            continue;
        }
        if pos + rec_len > dir_buf.len() || rec_len < 34 {
            break;
        }
        let rec = &dir_buf[pos..pos + rec_len];
        let lba = u32::from_le_bytes(rec[2..6].try_into().unwrap());
        let size = u32::from_le_bytes(rec[10..14].try_into().unwrap());
        let flags = rec[25];
        let name_len = rec[32] as usize;
        if 33 + name_len <= rec_len && (flags & 0x02) == 0 {
            let su_off = 33 + name_len + usize::from(name_len.is_multiple_of(2));
            let name = if su_off < rec_len {
                parse_rock_ridge_nm(&rec[su_off..rec_len])
            } else {
                None
            }
            .unwrap_or_else(|| {
                normalize_iso_name(&String::from_utf8_lossy(&rec[33..33 + name_len]))
            });
            if !name.is_empty() && name != "\0" && name != "\x01" {
                entries.push(IsoEntry { name, lba, size });
            }
        }
        pos += rec_len;
    }
    Ok(entries)
}

/// Extracts named top-level files from an ISO-9660 image into `dest_dir`.
pub fn extract_root_files(iso_path: &Path, dest_dir: &Path, names: &[&str]) -> Result<()> {
    let entries = list_root_entries(iso_path)?;
    let mut f = File::open(iso_path)?;
    let mut buf = vec![0u8; 256 * 1024];
    for &wanted in names {
        let Some(entry) = entries.iter().find(|e| e.name.eq_ignore_ascii_case(wanted)) else {
            anyhow::bail!("ISO missing top-level file '{wanted}'");
        };
        let out_path = dest_dir.join(wanted);
        let mut out = File::create(&out_path)?;
        f.seek(SeekFrom::Start(u64::from(entry.lba) * SECTOR_SIZE))?;
        let mut remaining = entry.size as usize;
        while remaining > 0 {
            let chunk = remaining.min(buf.len());
            f.read_exact(&mut buf[..chunk])?;
            out.write_all(&buf[..chunk])?;
            remaining -= chunk;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_iso9660_root_and_extracts_file() {
        let dir = std::env::temp_dir().join("amulator-iso-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let iso_path = dir.join("test.iso");

        // Build a minimal 20-sector ISO9660 image: sector 16=PVD, 17=root dir, 18=kernel data.
        let mut img = vec![0u8; 20 * 2048];
        let pvd = &mut img[16 * 2048..17 * 2048];
        pvd[0] = 1;
        pvd[1..6].copy_from_slice(b"CD001");
        pvd[156] = 34;
        pvd[156 + 2..156 + 6].copy_from_slice(&17_u32.to_le_bytes());
        pvd[156 + 10..156 + 14].copy_from_slice(&2048_u32.to_le_bytes());

        let root = &mut img[17 * 2048..18 * 2048];
        let name = b"KERNEL.;1";
        let rec_len = 33 + name.len(); // 42
        root[0] = rec_len as u8;
        root[2..6].copy_from_slice(&18_u32.to_le_bytes());
        root[10..14].copy_from_slice(&5_u32.to_le_bytes());
        root[32] = name.len() as u8;
        root[33..33 + name.len()].copy_from_slice(name);

        img[18 * 2048..18 * 2048 + 5].copy_from_slice(b"hello");
        std::fs::write(&iso_path, &img).unwrap();

        let entries = list_root_entries(&iso_path).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "kernel");

        extract_root_files(&iso_path, &dir, &["kernel"]).unwrap();
        assert_eq!(std::fs::read(dir.join("kernel")).unwrap(), b"hello");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
