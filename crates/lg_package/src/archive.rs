//! `.zip` and `.tar.gz` archives of the package folder, written by hand.
//!
//! Why not call `zip`/`tar`? Packaging must work the same on every machine: Linux often
//! has no `zip`, Windows' `tar.exe` differs from GNU tar, and a dependency on a program
//! is a dependency you cannot see in `Cargo.toml`. Both formats are simple enough to
//! write in ~150 lines, which is also a good look at how archives work:
//!
//! - **tar** ("tape archive") is a plain concatenation: for each file a 512-byte header
//!   (name, size, permissions as octal text, a checksum) and then the bytes, padded to a
//!   multiple of 512. Two zero blocks end it. It does not compress; `.tar.gz` runs the whole
//!   stream through gzip (deflate + a small header), which compresses *across* files.
//! - **zip** compresses each file on its own (deflate), writing a *local header* before
//!   each, and at the end a *central directory* listing every file with its offset, so a
//!   reader can list or extract one file without reading the rest. Windows opens zips
//!   natively, so that is the format for Windows players; Linux players expect `.tar.gz`,
//!   which also keeps the executable bit (zip can too, in the "external attributes" of the
//!   central directory, which we fill the Unix way).

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::write::{DeflateEncoder, GzEncoder};

/// Which archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    TarGz,
}

impl ArchiveKind {
    /// From `zip`, `tar.gz` / `tgz`.
    #[must_use]
    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "zip" => Some(Self::Zip),
            "tar.gz" | "tgz" | "targz" => Some(Self::TarGz),
            _ => None,
        }
    }

    /// The file extension, without the dot.
    #[must_use]
    pub fn extension(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::TarGz => "tar.gz",
        }
    }
}

/// One file to archive: its path inside the archive and its bytes' source.
struct Entry {
    name: String,
    data: Vec<u8>,
    executable: bool,
}

/// Every file under `dir`, as entries named `top/<relative path>`, sorted (the archive is
/// the same for the same folder).
fn entries(dir: &Path, top: &str, executables: &BTreeSet<String>) -> Result<Vec<Entry>> {
    let mut rels = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).with_context(|| format!("cannot read {}", d.display()))? {
            let p = e?.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                rels.push(
                    p.strip_prefix(dir)
                        .expect("under dir")
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    rels.sort();
    rels.into_iter()
        .map(|rel| {
            let data = std::fs::read(dir.join(&rel))
                .with_context(|| format!("cannot read {}", dir.join(&rel).display()))?;
            Ok(Entry {
                executable: executables.contains(&rel),
                name: format!("{top}/{rel}"),
                data,
            })
        })
        .collect()
}

/// Write `dir` as an archive at `out`; inside, everything sits in a folder `top` (so
/// extracting never spills files into the player's Downloads folder). `executables` are
/// relative paths that get the executable permission.
///
/// # Errors
/// Unreadable files, an unwritable `out`, or (zip) a file over 4 GiB.
pub fn write(
    kind: ArchiveKind,
    dir: &Path,
    top: &str,
    out: &Path,
    executables: &BTreeSet<String>,
) -> Result<()> {
    let entries = entries(dir, top, executables)?;
    // Every entry gets the packaging time (a 1970 or 1980 date looks broken to players).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let bytes = match kind {
        ArchiveKind::Zip => zip_bytes(&entries, now)?,
        ArchiveKind::TarGz => tar_gz_bytes(&entries, now)?,
    };
    std::fs::write(out, bytes).with_context(|| format!("cannot write {}", out.display()))
}

fn tar_gz_bytes(entries: &[Entry], mtime: u64) -> Result<Vec<u8>> {
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    for e in entries {
        gz.write_all(&tar_header(
            &e.name,
            e.data.len() as u64,
            e.executable,
            mtime,
        )?)?;
        gz.write_all(&e.data)?;
        let pad = (512 - e.data.len() % 512) % 512;
        gz.write_all(&vec![0; pad])?;
    }
    gz.write_all(&[0; 1024])?;
    Ok(gz.finish()?)
}

/// A POSIX "ustar" header block.
fn tar_header(name: &str, size: u64, executable: bool, mtime: u64) -> Result<[u8; 512]> {
    let mut h = [0u8; 512];
    // Names up to 100 bytes fit `name`; longer ones are split at a `/` into `prefix`
    // (155 bytes) + `name`.
    let (prefix, base) = if name.len() <= 100 {
        ("", name)
    } else {
        let split = name
            .char_indices()
            .filter(|&(i, c)| c == '/' && i <= 155 && name.len() - i - 1 <= 100)
            .map(|(i, _)| i)
            .next()
            .with_context(|| format!("path too long for tar: {name}"))?;
        (&name[..split], &name[split + 1..])
    };
    let put = |h: &mut [u8; 512], at: usize, bytes: &[u8]| {
        h[at..at + bytes.len()].copy_from_slice(bytes);
    };
    put(&mut h, 0, base.as_bytes());
    let mode = if executable { 0o755 } else { 0o644 };
    put(&mut h, 100, format!("{mode:07o}\0").as_bytes());
    put(&mut h, 108, b"0000000\0"); // uid
    put(&mut h, 116, b"0000000\0"); // gid
    put(&mut h, 124, format!("{size:011o}\0").as_bytes());
    put(&mut h, 136, format!("{mtime:011o}\0").as_bytes());
    put(&mut h, 148, b"        "); // checksum: spaces while summing
    h[156] = b'0'; // regular file
    put(&mut h, 257, b"ustar\0");
    put(&mut h, 263, b"00");
    put(&mut h, 345, prefix.as_bytes());
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    put(&mut h, 148, format!("{sum:06o}\0 ").as_bytes());
    Ok(h)
}

/// Seconds since 1970 as the MS-DOS (date, time) pair zip stores: 2-second steps, local
/// time in theory (we write UTC), years from 1980.
fn dos_date_time(unix: u64) -> (u16, u16) {
    let days = i64::try_from(unix / 86_400).unwrap_or(0);
    let rem = unix % 86_400;
    // Days -> civil date (same algorithm as lg_core::ship::format_utc).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (yoe + era * 400 + i64::from(month <= 2)).clamp(1980, 2107);
    let date = ((year - 1980) << 9) | (month << 5) | day;
    let time = ((rem / 3600) << 11) | ((rem / 60 % 60) << 5) | (rem % 60 / 2);
    (
        u16::try_from(date).unwrap_or(0),
        u16::try_from(time).unwrap_or(0),
    )
}

fn zip_bytes(entries: &[Entry], mtime: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let (dos_date, dos_time) = dos_date_time(mtime);
    // Bit 11: file names are UTF-8.
    const FLAGS: u16 = 0x0800;
    for e in entries {
        let crc = crc32fast::hash(&e.data);
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&e.data)?;
        let packed = enc.finish()?;
        let (size, csize, offset) = (
            u32::try_from(e.data.len()),
            u32::try_from(packed.len()),
            u32::try_from(out.len()),
        );
        let (Ok(size), Ok(csize), Ok(offset)) = (size, csize, offset) else {
            bail!("{} is too big for a zip without zip64", e.name);
        };
        let name = e.name.as_bytes();
        let name_len = u16::try_from(name.len()).context("file name too long")?;
        // Local file header.
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0 (deflate)
        out.extend_from_slice(&FLAGS.to_le_bytes());
        out.extend_from_slice(&8u16.to_le_bytes()); // method 8 = deflate
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&csize.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra field length
        out.extend_from_slice(name);
        out.extend_from_slice(&packed);
        // Central directory record.
        let mode: u32 = if e.executable { 0o100_755 } else { 0o100_644 };
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        // Made by: 3 = Unix (so readers apply the mode below), spec version 2.0.
        central.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&FLAGS.to_le_bytes());
        central.extend_from_slice(&8u16.to_le_bytes());
        central.extend_from_slice(&dos_time.to_le_bytes());
        central.extend_from_slice(&dos_date.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&csize.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&[0; 8]); // extra, comment, disk number, internal attrs
        central.extend_from_slice(&(mode << 16).to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let cd_offset = u32::try_from(out.len()).context("archive too big for zip")?;
    let cd_size = u32::try_from(central.len()).context("archive too big for zip")?;
    let count = u16::try_from(entries.len()).context("too many files for zip")?;
    out.extend_from_slice(&central);
    // End of central directory.
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]); // this disk, disk with the directory
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment length
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn sample(dir: &Path) {
        std::fs::create_dir_all(dir.join("assets/sounds")).unwrap();
        std::fs::write(dir.join("game"), b"\x7fELF fake").unwrap();
        std::fs::write(dir.join("assets/sounds/a.wav"), vec![7u8; 3000]).unwrap();
        let deep = format!("{}/x.json", "d".repeat(120));
        std::fs::create_dir_all(dir.join("d".repeat(120))).unwrap();
        std::fs::write(dir.join(deep), b"{}").unwrap();
    }

    fn temp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lg_package_arch_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn dos_dates() {
        // 2026-12-20 12:00:00 UTC.
        let (d, t) = dos_date_time(1_797_768_000);
        assert_eq!((d >> 9, (d >> 5) & 15, d & 31), (46, 12, 20));
        assert_eq!((t >> 11, (t >> 5) & 63, t & 31), (12, 0, 0));
    }

    #[test]
    fn tar_gz_round_trips() {
        let dir = temp("tar");
        sample(&dir.join("src"));
        let out = dir.join("g.tar.gz");
        let exe: BTreeSet<String> = ["game".to_owned()].into();
        write(ArchiveKind::TarGz, &dir.join("src"), "Game", &out, &exe).unwrap();
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(std::fs::File::open(&out).unwrap())
            .read_to_end(&mut raw)
            .unwrap();
        // Walk the headers back.
        let mut names = Vec::new();
        let mut at = 0;
        while raw[at] != 0 {
            let h = &raw[at..at + 512];
            let field = |a: usize, n: usize| {
                String::from_utf8_lossy(&h[a..a + n])
                    .trim_end_matches('\0')
                    .to_owned()
            };
            let size = u64::from_str_radix(field(124, 11).trim(), 8).unwrap() as usize;
            let prefix = field(345, 155);
            let name = field(0, 100);
            let full = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let mode = field(100, 7);
            let sum: u32 = h
                .iter()
                .enumerate()
                .map(|(i, &b)| {
                    if (148..156).contains(&i) {
                        32
                    } else {
                        u32::from(b)
                    }
                })
                .sum();
            assert_eq!(u32::from_str_radix(field(148, 6).trim(), 8).unwrap(), sum);
            if full == "Game/game" {
                assert_eq!(mode, "0000755");
                assert_eq!(&raw[at + 512..at + 512 + size], b"\x7fELF fake");
            }
            names.push(full);
            at += 512 + size.div_ceil(512) * 512;
        }
        assert_eq!(names.len(), 3);
        assert!(names.contains(&"Game/assets/sounds/a.wav".to_owned()));
        assert!(
            names
                .iter()
                .any(|n| n.ends_with("/x.json") && n.len() > 100)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn zip_has_a_central_directory_and_inflates() {
        let dir = temp("zip");
        sample(&dir.join("src"));
        let out = dir.join("g.zip");
        write(
            ArchiveKind::Zip,
            &dir.join("src"),
            "Game",
            &out,
            &BTreeSet::new(),
        )
        .unwrap();
        let z = std::fs::read(&out).unwrap();
        let eocd = z.len() - 22;
        assert_eq!(&z[eocd..eocd + 4], &0x0605_4b50u32.to_le_bytes());
        let count = u16::from_le_bytes([z[eocd + 10], z[eocd + 11]]);
        assert_eq!(count, 3);
        // First local entry: inflate it and check the CRC.
        assert_eq!(&z[0..4], &0x0403_4b50u32.to_le_bytes());
        let csize = u32::from_le_bytes(z[18..22].try_into().unwrap()) as usize;
        let name_len = u16::from_le_bytes([z[26], z[27]]) as usize;
        let crc = u32::from_le_bytes(z[14..18].try_into().unwrap());
        let start = 30 + name_len;
        let mut data = Vec::new();
        flate2::read::DeflateDecoder::new(&z[start..start + csize])
            .read_to_end(&mut data)
            .unwrap();
        assert_eq!(crc32fast::hash(&data), crc);
        // `unzip -t` agrees, when it is installed.
        if let Ok(o) = std::process::Command::new("unzip")
            .arg("-tq")
            .arg(&out)
            .output()
        {
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
