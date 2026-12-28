//! Extracting downloaded archives (zip, 7z, rar including split .partN.rar
//! sets) into a folder next to them, trying the passwords found in the post.
//!
//! Each attempt extracts into a hidden temporary folder that is renamed into
//! place only when the whole archive came out, so a wrong password or a
//! broken archive never leaves half an extraction behind.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
#[cfg(test)]
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

/// Relative path -> (bytes written, SHA-256, MD5). Kept only after a successful attempt.
pub type MemberHashes = HashMap<String, (u64, String, String)>;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveSummary {
    pub files: usize,
    pub folders: usize,
    pub unpacked_bytes: u64,
}

/// ZIP central-directory metadata only: do not open or decode member payloads.
pub fn archive_summary(path: &Path) -> Option<ArchiveSummary> {
    if !matches!(kind_of(path), Some(Kind::Zip)) { return None; }
    let zip = zip::ZipArchive::new(BufReader::new(std::fs::File::open(path).ok()?)).ok()?;
    let mut summary = ArchiveSummary { files: 0, folders: 0, unpacked_bytes: 0 };
    let mut folders = HashSet::new();
    for i in 0..zip.len() {
        let entry = zip.by_index_data(i).ok()?;
        let Some(path) = entry.enclosed_name() else { continue };
        if path.as_os_str().len() > 4096 { return None; }
        let folder = if entry.is_dir() {
            path.as_path()
        } else {
            summary.files += 1;
            summary.unpacked_bytes = summary.unpacked_bytes.checked_add(entry.size())?;
            path.parent().unwrap_or(Path::new(""))
        };
        for parent in folder.ancestors().take_while(|p| !p.as_os_str().is_empty()) {
            if !folders.insert(parent.to_path_buf()) { break; }
        }
    }
    summary.folders = folders.len();
    Some(summary)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum Outcome {
    /// Extracted into `dest`.
    Done {
        dest: String,
        files: usize,
        password: Option<String>,
        /// The archive was deleted afterwards (Settings).
        archive_deleted: bool,
        #[serde(skip)]
        member_hashes: Option<MemberHashes>,
    },
    /// Encrypted, and none of the passwords tried worked.
    NeedsPassword { tried: usize },
}

enum Attempt {
    Ok(usize, Option<MemberHashes>),
    BadPassword,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Zip,
    SevenZ,
    Rar,
}

fn kind_of(path: &Path) -> Option<Kind> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    if name.ends_with(".zip") || spanned_zip_part(&name).is_some() || split_part(&name).is_some_and(|(_, ext, _)| ext == "zip") {
        Some(Kind::Zip)
    } else if name.ends_with(".7z") || split_part(&name).is_some_and(|(_, ext, _)| ext == "7z") {
        Some(Kind::SevenZ)
    } else if name.ends_with(".rar") || is_old_rar_volume(&name) {
        Some(Kind::Rar)
    } else {
        None
    }
}

fn is_old_rar_volume(name: &str) -> bool {
    // name.r00, name.r01, ...
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        ext.len() == 3 && ext.starts_with('r') && ext[1..].chars().all(|c| c.is_ascii_digit())
    })
}

/// Original multipart RAR name, independent of the saved filename.
pub(crate) fn rar_part(name: &str) -> Option<(&str, u32)> {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".rar")?;
    let (base, digits) = stem.rsplit_once(".part")?;
    let number = digits.parse::<u32>().ok()?;
    if base.is_empty() || digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || number == 0 {
        return None;
    }
    Some((&name[..base.len()], number))
}

/// PKZIP's older disk-spanning layout, unlike byte-split .zip.001.
pub(crate) fn spanned_zip_part(name: &str) -> Option<(&str, u32)> {
    let lower = name.to_ascii_lowercase();
    let (stem, ext) = lower.rsplit_once('.')?;
    if stem.is_empty() || ext.len() != 3 || !ext.starts_with('z') || !ext[1..].bytes().all(|b| b.is_ascii_digit()) { return None; }
    Some((&name[..stem.len()], ext[1..].parse::<u32>().ok().filter(|n| *n > 0)?))
}

pub(crate) fn spanned_zip_stem(name: &str) -> Option<&str> {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".zip")?.len();
    Some(&name[..stem])
}

/// Numbered byte-split ZIP/7z volumes and new-style RAR volumes.
pub(crate) fn split_part(name: &str) -> Option<(&str, &'static str, u32)> {
    if let Some((stem, n)) = rar_part(name) { return Some((stem, "rar", n)); }
    let lower = name.to_ascii_lowercase();
    let (base, number) = lower.rsplit_once('.')?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let n = number.parse::<u32>().ok().filter(|n| *n > 0)?;
    for ext in ["zip", "7z"] {
        if let Some(stem) = base.strip_suffix(&format!(".{ext}")).filter(|s| !s.is_empty()) {
            return Some((&name[..stem.len()], ext, n));
        }
    }
    None
}

pub(crate) fn volume_name(stem: &str, ext: &str, n: u32) -> String {
    if ext == "rar" { format!("{stem}.part{n}.rar") }
    else { format!("{stem}.{ext}.{n:03}") }
}

/// The volume to open for a multi-part RAR set (`x.part01.rar`, or `x.rar`
/// for old-style `x.r00` volumes), when it exists next to `path`.
fn first_volume(path: &Path) -> PathBuf {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return path.to_path_buf();
    };
    let lower = name.to_ascii_lowercase();
    let dir = path.parent().unwrap_or(Path::new("."));
    if let Some(i) = lower.rfind(".part") {
        let digits: String = lower[i + 5..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if !digits.is_empty() && lower[i + 5 + digits.len()..] == *".rar" {
            let first = format!(
                "{}{:0width$}{}",
                &name[..i + 5],
                1,
                &name[i + 5 + digits.len()..],
                width = digits.len()
            );
            let p = dir.join(first);
            if p.exists() {
                return p;
            }
        }
    }
    if is_old_rar_volume(&lower) {
        let p = dir.join(format!("{}.rar", &name[..name.len() - 4]));
        if p.exists() {
            return p;
        }
    }
    path.to_path_buf()
}

/// Folder the archive goes into: next to it, named after it.
fn dest_for(archive: &Path, unique: bool) -> PathBuf {
    let name = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut stem = name.as_str();
    for suffix in [".zip", ".7z", ".rar"] {
        if stem.to_ascii_lowercase().ends_with(suffix) {
            stem = &stem[..stem.len() - suffix.len()];
        }
    }
    let lower = stem.to_ascii_lowercase();
    if let Some(i) = lower.rfind(".part") {
        if lower[i + 5..].chars().all(|c| c.is_ascii_digit()) && lower.len() > i + 5 {
            stem = &stem[..i];
        }
    }
    let dir = archive.parent().unwrap_or(Path::new("."));
    let mut dest = dir.join(stem);
    if !unique {
        return dest;
    }
    let mut n = 2;
    while dest.exists() {
        dest = dir.join(format!("{stem} ({n})"));
        n += 1;
    }
    dest
}

/// A later volume of a split archive (`x.part02.rar`, `x.r00`, `x.7z.002`):
/// opening the first one extracts it.
pub fn is_later_volume(path: &Path) -> bool {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_lowercase()) else {
        return false;
    };
    split_part(&name).is_some_and(|(_, _, n)| n > 1) || is_old_rar_volume(&name)
}

/// Whether `path` is an archive this module can extract.
pub fn is_archive(path: &Path) -> bool {
    kind_of(path).is_some()
}

/// Every file of the archive `path` belongs to: the other volumes of a
/// split RAR (`x.part01.rar`…, `x.rar` + `x.r00`…) or 7z (`x.7z.001`…), or
/// just `path`.
pub fn volumes(path: &Path) -> Vec<PathBuf> {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_lowercase()) else {
        return vec![path.to_path_buf()];
    };
    let dir = path.parent().unwrap_or(Path::new("."));
    // The set's common start, and what may follow it.
    let (stem, is_member): (String, fn(&str) -> bool) = if let Some(i) = name.rfind(".part") {
        if name.ends_with(".rar") {
            (name[..i].to_string(), |rest: &str| {
                rest.strip_prefix(".part")
                    .and_then(|r| r.strip_suffix(".rar"))
                    .is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
            })
        } else {
            return vec![path.to_path_buf()];
        }
    } else if let Some(i) = name.find(".7z.") {
        (name[..i].to_string(), |rest: &str| {
            rest.strip_prefix(".7z.")
                .is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
        })
    } else if name.ends_with(".rar") || is_old_rar_volume(&name) {
        (name[..name.len() - 4].to_string(), |rest: &str| {
            rest == ".rar"
                || (rest.len() == 4
                    && rest.starts_with(".r")
                    && rest[2..].chars().all(|c| c.is_ascii_digit()))
        })
    } else {
        return vec![path.to_path_buf()];
    };
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_lowercase();
            n.strip_prefix(stem.as_str()).is_some_and(is_member)
        })
        .map(|e| e.path())
        .collect();
    if out.is_empty() {
        out.push(path.to_path_buf());
    }
    out.sort();
    out
}

/// The folder an earlier extraction of `archive` went into, if it is there.
pub fn extracted_folder(archive: &Path) -> Option<PathBuf> {
    let archive = match kind_of(archive)? {
        Kind::Rar => first_volume(archive),
        _ => archive.to_path_buf(),
    };
    Some(dest_for(&archive, false)).filter(|d| d.is_dir())
}

pub fn automatic_archive(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if name.ends_with(".zip") || name.ends_with(".7z") { return true; }
    name.strip_suffix(".rar").is_some_and(|stem| {
        !stem.rsplit_once(".part").is_some_and(|(_, number)|
            !number.is_empty() && number.bytes().all(|n| n.is_ascii_digit()))
    })
}

/// Extract `archive`, trying no password and then each of `passwords`.
#[cfg(test)]
pub fn extract(archive: &Path, passwords: &[String]) -> Result<Outcome> {
    extract_with_progress(archive, passwords, false, |_, _| {})
}

pub fn extract_with_progress(
    archive: &Path, passwords: &[String], automatic: bool, progress: impl FnMut(u64, u64),
) -> Result<Outcome> {
    extract_with_progress_at(archive, &first_volume(archive), passwords, automatic, progress)
}

/// The input may live in a temporary volume set; output belongs next to the
/// original download, using its logical name.
pub(crate) fn extract_with_progress_at(
    archive: &Path, output_archive: &Path, passwords: &[String], automatic: bool, mut progress: impl FnMut(u64, u64),
) -> Result<Outcome> {
    let kind = kind_of(archive).ok_or_else(|| Error::other("not a zip, 7z or rar archive"))?;
    if archive.file_name().and_then(|n| n.to_str()).and_then(split_part).is_some_and(|(_, ext, _)| ext != "rar") {
        return Err(Error::other("Open the complete split archive from its library listing"));
    }
    let original = archive;
    let archive = if kind == Kind::Rar {
        first_volume(archive)
    } else {
        archive.to_path_buf()
    };
    if kind == Kind::Rar && is_later_volume(&archive) {
        return Err(Error::other("Missing the first RAR volume; download the whole set before extracting"));
    }
    let dest = dest_for(if output_archive == archive.as_path() || output_archive == original { &archive } else { output_archive }, true);
    let parent = dest.parent().unwrap_or(Path::new("."));
    let pretty: String = dest.file_name().and_then(|n| n.to_str()).unwrap_or("Archive").chars().take(32).collect();
    let prefix = if automatic { format!("{pretty} (extracted)-") } else { ".extracting-".into() };
    let candidates: Vec<Option<&str>> = std::iter::once(None)
        .chain(passwords.iter().map(|p| Some(p.as_str())))
        .collect();
    let mut last_err: Option<Error> = None;
    let mut locked = false;
    for pw in &candidates {
        // Own a fresh staging directory; don't remove a predictable path.
        let tmp = tempfile::Builder::new().prefix(&prefix).tempdir_in(parent)?;
        progress(0, 0);
        let attempt = match kind {
            Kind::Zip => zip_extract(&archive, tmp.path(), *pw, &mut progress),
            Kind::SevenZ => sevenz_extract(&archive, tmp.path(), *pw),
            Kind::Rar => rar_extract(&archive, tmp.path(), *pw),
        };
        match attempt {
            Ok(Attempt::Ok(files, member_hashes)) => {
                let output = if automatic {
                    // A newly allocated directory stays at its unique initial path.
                    tmp.keep()
                } else {
                    std::fs::rename(tmp.path(), &dest)?;
                    dest
                };
                return Ok(Outcome::Done {
                    dest: output.to_string_lossy().into_owned(),
                    files,
                    password: pw.map(str::to_string),
                    archive_deleted: false,
                    member_hashes,
                });
            }
            Ok(Attempt::BadPassword) => locked = true,
            Err(e) => last_err = Some(e),
        }
    }
    match last_err {
        // Every attempt failed for a reason other than the password (a
        // broken or truncated archive).
        Some(e) if !locked => Err(e),
        _ => Ok(Outcome::NeedsPassword {
            tried: passwords.len(),
        }),
    }
}

fn zip_extract(
    archive: &Path, dest: &Path, pw: Option<&str>, progress: &mut impl FnMut(u64, u64),
) -> Result<Attempt> {
    use zip::result::ZipError;
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?)
        .map_err(|e| Error::other(format!("zip: {e}")))?;
    // Central directory only: total safe uncompressed member sizes.
    let total = (0..zip.len()).try_fold(0u64, |sum, i| {
        let e = zip.by_index_data(i).ok()?;
        if e.is_dir() || e.enclosed_name().is_none() { Some(sum) } else { sum.checked_add(e.size()) }
    }).unwrap_or(0);
    let mut written = 0u64;
    progress(written, total);
    let mut files = 0;
    let mut hashes = MemberHashes::new();
    for i in 0..zip.len() {
        let entry = match pw {
            Some(p) => zip.by_index_decrypt(i, p.as_bytes()),
            None => zip.by_index(i),
        };
        let mut entry = match entry {
            Ok(e) => e,
            Err(ZipError::InvalidPassword) => return Ok(Attempt::BadPassword),
            Err(ZipError::UnsupportedArchive(m)) if m == ZipError::PASSWORD_REQUIRED => {
                return Ok(Attempt::BadPassword)
            }
            Err(e) => return Err(Error::other(format!("zip: {e}"))),
        };
        // Entries that would land outside the folder are skipped.
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let out = dest.join(&rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut f = std::fs::File::create(&out)?;
        match copy_with_hashes(&mut entry, &mut f, |n| {
            written = written.saturating_add(n as u64);
            progress(written, total);
        }) {
            Ok(member) => {
                // Keep the last write for duplicate paths, including empty files.
                hashes.insert(rel.to_string_lossy().replace('\\', "/"), member);
            }
            // A wrong ZipCrypto password can pass the header check and only fail on the data.
            Err(_) if pw.is_some() || entry.encrypted() => return Ok(Attempt::BadPassword),
            Err(e) => return Err(e.into()),
        }
        files += 1;
    }
    Ok(Attempt::Ok(files, Some(hashes)))
}

fn copy_with_hashes(reader: &mut impl Read, writer: &mut impl Write, progress: impl FnMut(usize)) -> io::Result<(u64, String, String)> {
    struct HashWriter<'a, W, F> {
        writer: &'a mut W,
        hashes: crate::download::Hashes,
        progress: F,
    }
    impl<W: Write, F: FnMut(usize)> Write for HashWriter<'_, W, F> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let n = self.writer.write(bytes)?;
            self.hashes.update(&bytes[..n]);
            (self.progress)(n);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.writer.flush()
        }
    }
    let mut writer = HashWriter { writer, hashes: crate::download::Hashes::default(), progress };
    let n = io::copy(reader, &mut writer)?;
    let (sha, md5) = writer.hashes.finish();
    Ok((n, sha, md5))
}

fn sevenz_extract(archive: &Path, dest: &Path, pw: Option<&str>) -> Result<Attempt> {
    use sevenz_rust2::Error as E;
    let r = match pw {
        Some(p) => sevenz_rust2::decompress_file_with_password(
            archive,
            dest,
            sevenz_rust2::Password::from(p),
        ),
        None => sevenz_rust2::decompress_file(archive, dest),
    };
    match r {
        Ok(()) => Ok(Attempt::Ok(count_files(dest), None)),
        Err(E::PasswordRequired) | Err(E::MaybeBadPassword(_)) => Ok(Attempt::BadPassword),
        Err(e) => Err(Error::other(format!("7z: {e}"))),
    }
}

// RAR is handled by a separately installed 7-Zip CLI, never a linked RAR decoder.
// Listing RAR formats is insufficient: free-only builds can list RAR and unpack
// stored members while omitting all compressed RAR decoders.
fn rar_has_decoders(info: &str) -> bool {
    ["Rar1", "Rar2", "Rar3", "Rar5"].iter().all(|codec| {
        info.lines().any(|line| {
            line.split_whitespace().last() == Some(*codec)
                && line.split_whitespace().any(|s| s == "D" || s == "ED")
        })
    })
}

fn rar_tool() -> Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(p) = std::env::var_os("ARGONAUT_7ZIP") {
        candidates.push(PathBuf::from(p));
    } else {
        let names = if cfg!(windows) { ["7zz.exe", "7z.exe"] } else { ["7zz", "7z"] };
        let mut dirs = Vec::new();
        if cfg!(windows) {
            for k in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
                if let Some(p) = std::env::var_os(k) { dirs.push(PathBuf::from(p).join("7-Zip")); }
            }
        } else {
            dirs.extend(["/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"].map(PathBuf::from));
        }
        if let Some(path) = std::env::var_os("PATH") {
            dirs.extend(std::env::split_paths(&path));
        }
        for dir in dirs {
            if dir.is_absolute() {
                candidates.extend(names.iter().map(|n| dir.join(n)));
            }
        }
    }
    for tool in candidates {
        if !tool.is_absolute() || !tool.is_file() { continue; }
        if let Ok((true, out, _)) = rar_command(&tool, &["i".into()], None) {
            if rar_has_decoders(&out) { return Ok(tool); }
        }
    }
    Err(Error::other("RAR extraction needs the full 7-Zip CLI with compressed RAR decoders (7z or 7zz, not 7za or free-only builds such as Homebrew sevenzip). Install official 7-Zip from https://7-zip.org/download.html or set ARGONAUT_7ZIP to its absolute executable path. ZIP and 7z extraction do not need this tool."))
}

fn rar_command(tool: &Path, args: &[std::ffi::OsString], pw: Option<&str>) -> Result<(bool, String, String)> {
    use std::process::{Command, Stdio};
    let pw = pw.unwrap_or_default();
    if pw.len() > 4096 || pw.contains(['\r', '\n', '\0']) {
        return Err(Error::other("RAR passwords must be single-line and at most 4096 bytes"));
    }
    let mut command = Command::new(tool);
    command.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().map_err(|e| Error::other(format!("Cannot start 7-Zip: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        // Do not use -pPASSWORD: it exposes the password in the process list.
        // Omitting -p prompts on stdin; an empty line selects no password.
        if let Err(e) = writeln!(stdin, "{pw}") {
            if e.kind() != io::ErrorKind::BrokenPipe {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::other("Cannot provide password to 7-Zip"));
            }
        }
    }
    fn bounded(mut reader: impl Read, limit: u64) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        reader.by_ref().take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(io::Error::other("7-Zip output exceeded limit"));
        }
        Ok(bytes)
    }
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (status, out, err) = std::thread::scope(|scope| {
        let out = scope.spawn(move || bounded(stdout, 32 * 1024 * 1024));
        let err = scope.spawn(move || bounded(stderr, 2 * 1024 * 1024));
        (child.wait(), out.join(), err.join())
    });
    let status = status.map_err(|e| Error::other(format!("7-Zip failed: {e}")))?;
    let decode = |r: std::thread::Result<io::Result<Vec<u8>>>| -> Result<String> {
        let bytes = r.map_err(|_| Error::other("Cannot read 7-Zip output"))?
            .map_err(|e| Error::other(format!("Cannot read 7-Zip output: {e}")))?;
        String::from_utf8(bytes).map_err(|_| Error::other("7-Zip did not return UTF-8 output"))
    };
    Ok((status.success(), decode(out)?, decode(err)?))
}

fn rar_path(name: &str) -> Result<PathBuf> {
    let mut path = PathBuf::new();
    for part in name.split(['/', '\\']) {
        let base = part.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&base.as_str())
            || (base.len() == 4 && (base.starts_with("COM") || base.starts_with("LPT"))
                && base.as_bytes()[3].is_ascii_digit())
            || ["COM¹", "COM²", "COM³", "LPT¹", "LPT²", "LPT³"].contains(&base.as_str());
        if part.is_empty() || part == "." || part == ".." || reserved
            || part.ends_with(['.', ' '])
            || part.chars().any(|c| c.is_control() || ":*?\"<>|".contains(c)) {
            return Err(Error::other("RAR contains an unsafe filename"));
        }
        path.push(part);
    }
    if path.as_os_str().len() > 4096 { return Err(Error::other("RAR filename is too long")); }
    Ok(path)
}

fn rar_manifest(listing: &str) -> Result<(HashMap<PathBuf, Option<u64>>, bool)> {
    let mut entries = HashMap::new();
    let mut encrypted = false;
    let mut fields = HashMap::new();
    let mut seen = HashSet::new();
    let bad = || Error::other("Cannot safely read RAR member listing");
    let mut add = |fields: &HashMap<&str, &str>| -> Result<()> {
        if fields.is_empty() { return Ok(()); }
        let p = rar_path(fields.get("Path").ok_or_else(bad)?)?;
        let folder = match fields.get("Folder") { Some(&"+") => true, Some(&"-") => false, _ => return Err(bad()) };
        let size = fields.get("Size").ok_or_else(bad)?.parse::<u64>().map_err(|_| bad())?;
        let attr = fields.get("Attributes").ok_or_else(bad)?;
        if fields.get("Split Before") == Some(&"+") || fields.get("Split After") == Some(&"+") {
            return Err(Error::other("RAR is incomplete; download all volumes and retry"));
        }
        if ["Symbolic Link", "Hard Link", "Copy Link"].iter().any(|k| fields.get(k).is_some_and(|v| !v.is_empty()))
            || fields.get("Alternate Stream") == Some(&"+")
            || attr.split_whitespace().any(|a| a.len() == 10 && !matches!(a.as_bytes()[0], b'-' | b'd'))
            || attr.split_whitespace().any(|a| a.contains('L')) {
            return Err(Error::other("RAR contains unsupported links or special filesystem entries"));
        }
        match fields.get("Encrypted") {
            Some(&"+") => encrypted = true,
            Some(&"-") => (),
            _ => return Err(bad()),
        }
        if !seen.insert(p.to_string_lossy().to_lowercase()) {
            return Err(Error::other("RAR contains colliding filenames"));
        }
        entries.insert(p, if folder { None } else { Some(size) });
        Ok(())
    };
    for line in listing.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            add(&fields)?;
            fields.clear();
        } else if matches!(line, "Enter password:" | "Enter password (will not be echoed):") && fields.is_empty() {
            continue;
        } else {
            let (k, v) = line.split_once(" = ").ok_or_else(bad)?;
            if fields.insert(k, v).is_some() { return Err(bad()); }
        }
    }
    drop(add);
    // Every parent must be a directory; record implicit directories for postflight.
    let paths: Vec<_> = entries.keys().cloned().collect();
    for path in paths {
        for parent in path.ancestors().skip(1).take_while(|p| !p.as_os_str().is_empty()) {
            if entries.get(parent).is_some_and(Option::is_some) {
                return Err(Error::other("RAR contains conflicting file and directory names"));
            }
            if !entries.contains_key(parent) && !seen.insert(parent.to_string_lossy().to_lowercase()) {
                return Err(Error::other("RAR contains colliding directory names"));
            }
            entries.entry(parent.to_path_buf()).or_insert(None);
        }
    }
    Ok((entries, encrypted))
}

fn rar_check_stage(root: &Path, dir: &Path, expected: &mut HashMap<PathBuf, Option<u64>>) -> Result<usize> {
    let mut files = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        let rel = path.strip_prefix(root).map_err(|_| Error::other("RAR output escaped staging"))?;
        let size = expected.remove(rel).ok_or_else(|| Error::other("RAR produced unexpected files"))?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(Error::other("RAR produced a reparse point"));
            }
        }
        if metadata.is_dir() && size.is_none() {
            files += rar_check_stage(root, &path, expected)?;
        } else if metadata.is_file() && size == Some(metadata.len()) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.nlink() != 1 { return Err(Error::other("RAR produced a hard link")); }
            }
            files += 1;
        } else {
            return Err(Error::other("RAR output contains unexpected entry types or sizes"));
        }
    }
    Ok(files)
}

fn rar_failed(out: &str, err: &str) -> Result<Attempt> {
    let diag = format!("{out}\n{err}").to_ascii_lowercase();
    if ["missing volume", "unexpected end", "cannot find volume", "headers error", "missing volumes", "split after = +", "split before = +"]
        .iter().any(|s| diag.contains(s)) {
        return Err(Error::other("RAR is incomplete or damaged; download all volumes and retry"));
    }
    if diag.contains("wrong password") || diag.contains("enter password") {
        return Ok(Attempt::BadPassword);
    }
    Err(Error::other("7-Zip could not read or extract this RAR archive"))
}

fn rar_extract(archive: &Path, dest: &Path, pw: Option<&str>) -> Result<Attempt> {
    let tool = rar_tool()?;
    let archive = archive.canonicalize()?;
    let dest = dest.canonicalize()?;
    let mut magic = [0; 8];
    std::fs::File::open(&archive)?.read_exact(&mut magic)?;
    let archive_type = if magic.starts_with(b"Rar!\x1a\x07\x00") { "-tRar" }
        else if magic == *b"Rar!\x1a\x07\x01\x00" { "-tRar5" }
        else { return Err(Error::other("This file is not a supported RAR archive")); };
    let (ok, out, err) = rar_command(&tool, &["l".into(), "-ba".into(), "-slt".into(), "-sccUTF-8".into(), archive_type.into(), "--".into(), archive.as_os_str().into()], pw)?;
    if !ok { return rar_failed(&out, &err); }
    let (mut manifest, encrypted) = rar_manifest(&out)?;
    if encrypted && pw.is_none() { return Ok(Attempt::BadPassword); }
    let mut output = std::ffi::OsString::from("-o");
    output.push(&dest);
    let (ok, out, err) = rar_command(&tool, &["x".into(), "-y".into(), "-bd".into(), "-bb0".into(), "-sccUTF-8".into(), archive_type.into(), output, "--".into(), archive.as_os_str().into()], pw)?;
    if !ok { return rar_failed(&out, &err); }
    let files = rar_check_stage(&dest, &dest, &mut manifest)?;
    if !manifest.is_empty() { return Err(Error::other("RAR extraction did not produce all listed entries")); }
    Ok(Attempt::Ok(files, None))
}

fn count_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| {
            if e.path().is_dir() {
                count_files(&e.path())
            } else {
                1
            }
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn detects_rar_parts_after_case_expanding_unicode() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path().to_path_buf();
        let first = d.join("İlk.part1.rar");
        std::fs::write(&first, []).unwrap();
        let second = d.join("İlk.part2.rar");
        assert_eq!(first_volume(&second), first);
        assert_eq!(dest_for(&second, false), d.join("İlk"));
    }

    fn make_zip(path: &Path, password: Option<&str>) {
        use zip::write::SimpleFileOptions;
        let mut w = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let mut opts = SimpleFileOptions::default();
        if let Some(p) = password {
            opts = opts.with_aes_encryption(zip::AesMode::Aes256, p);
        }
        w.add_directory("set/", SimpleFileOptions::default())
            .unwrap();
        w.start_file("set/render 01.png", opts).unwrap();
        w.write_all(b"pixels").unwrap();
        w.start_file("readme.txt", opts).unwrap();
        w.write_all(b"hello").unwrap();
        // A hostile entry must not escape the folder.
        w.start_file("../escape.txt", opts).unwrap();
        w.write_all(b"nope").unwrap();
        w.finish().unwrap();
    }

    #[test]
    fn zip_summary_only_reads_metadata_and_counts_implied_folders() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("contents.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        writer.add_directory("empty/", opts).unwrap();
        writer.add_directory("nested/", opts).unwrap();
        let encrypted = opts.with_aes_encryption(zip::AesMode::Aes256, "not needed");
        writer.start_file("nested/implicit/a.bin", encrypted).unwrap();
        writer.write_all(b"abc").unwrap();
        writer.start_file("nested/implicit/b.bin", opts.large_file(true)).unwrap();
        writer.write_all(b"12345").unwrap();
        writer.start_file("root.txt", opts).unwrap();
        writer.finish().unwrap();
        let summary = archive_summary(&path).unwrap();
        assert_eq!((summary.files, summary.folders, summary.unpacked_bytes), (3, 3, 8));
        let broken = temp.path().join("broken.zip");
        std::fs::write(&broken, b"not an archive").unwrap();
        assert!(archive_summary(&broken).is_none());
        assert!(archive_summary(&temp.path().join("missing.zip")).is_none());
    }

    #[test]
    fn automatic_extract_preserves_existing_and_cleans_failed_output() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("sample.zip");
        let existing = fixture.path().join("sample");
        std::fs::create_dir(&existing).unwrap();
        std::fs::write(existing.join("existing.txt"), "unchanged").unwrap();
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&source).unwrap());
        zip.start_file("new.txt", zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(b"new contents").unwrap();
        zip.finish().unwrap();
        let output = extract_with_progress(&source, &[], true, |_, _| {}).unwrap();
        let Outcome::Done { dest, .. } = output else { panic!("must extract") };
        assert_ne!(Path::new(&dest), existing);
        assert_eq!(std::fs::read_to_string(existing.join("existing.txt")).unwrap(), "unchanged");
        assert_eq!(std::fs::read_to_string(Path::new(&dest).join("new.txt")).unwrap(), "new contents");
        assert!(source.is_file());
        let before = std::fs::read_dir(fixture.path()).unwrap().count();
        std::fs::write(&source, b"not an archive").unwrap();
        assert!(extract_with_progress(&source, &[], true, |_, _| {}).is_err());
        assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), before);
        assert!(!automatic_archive("data.part01.rar"));
        assert!(!automatic_archive("data.7z.001"));
    }

    #[test]
    fn reports_uncompressed_progress_before_a_large_single_member_finishes() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("data.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&source).unwrap());
        zip.start_file("large.bin", zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)).unwrap();
        let bytes = vec![1u8; 2 * 1024 * 1024];
        zip.write_all(&bytes).unwrap();
        zip.finish().unwrap();
        let mut middle = false;
        let mut last = 0;
        let output = extract_with_progress(&source, &[], false, |done, total| {
            if total != 0 { assert_eq!(total, bytes.len() as u64); }
            middle |= done > 0 && done < total;
            last = done;
        }).unwrap();
        assert!(matches!(output, Outcome::Done { files: 1, .. }));
        assert!(middle);
        assert_eq!(last, bytes.len() as u64);
    }

    #[test]
    fn extracts_zip_with_the_posts_password() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path().to_path_buf();
        let a = d.join("TPATB_All_Dolled_Up.zip");
        make_zip(&a, Some("feeltheglamourinpink"));
        // No password known yet.
        assert!(matches!(
            extract(&a, &[]).unwrap(),
            Outcome::NeedsPassword { .. }
        ));
        assert!(!d.join("TPATB_All_Dolled_Up").exists());
        // The right one among wrong ones.
        let out = extract(&a, &["wrong".into(), "feeltheglamourinpink".into()]).unwrap();
        match out {
            Outcome::Done {
                dest,
                files,
                password,
                member_hashes: Some(hashes),
                ..
            } => {
                assert_eq!(password.as_deref(), Some("feeltheglamourinpink"));
                assert_eq!(files, 2);
                assert_eq!(hashes.len(), 2);
                assert_eq!(hashes["set/render 01.png"], (6, hex::encode(Sha256::digest(b"pixels")), hex::encode(md5::Md5::digest(b"pixels"))));
                let dest = PathBuf::from(dest);
                assert_eq!(dest, d.join("TPATB_All_Dolled_Up"));
                assert_eq!(
                    std::fs::read(dest.join("set/render 01.png")).unwrap(),
                    b"pixels"
                );
            }
            o => panic!("{o:?}"),
        }
        assert!(!d.join("escape.txt").exists());
        // Extracting again goes to a new folder instead of mixing files.
        let again = extract(&a, &["feeltheglamourinpink".into()]).unwrap();
        assert!(
            matches!(again, Outcome::Done { ref dest, .. } if dest.ends_with("TPATB_All_Dolled_Up (2)"))
        );
        // No temporary folders left.
        assert!(std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().ends_with(".extracting")));
    }

    #[test]
    fn zip_hashes_large_member_and_records_empty_member() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("multi-chunk.zip");
        let chunk = vec![0x42; 128 * 1024];
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("large.bin", opts).unwrap();
        let mut expected = Sha256::new();
        for _ in 0..24 {
            zip.write_all(&chunk).unwrap();
            expected.update(&chunk);
        }
        zip.start_file("empty.txt", opts).unwrap();
        zip.finish().unwrap();
        let Outcome::Done { dest, files, member_hashes: Some(hashes), .. } = extract(&archive, &[]).unwrap() else {
            panic!("ZIP did not produce hashes");
        };
        assert_eq!(files, 2);
        assert_eq!(hashes["large.bin"], (24 * chunk.len() as u64, hex::encode(expected.finalize()), crate::download::hashes_of(&PathBuf::from(&dest).join("large.bin")).unwrap().1));
        assert_eq!(hashes["empty.txt"].0, 0);
    }

    #[test]
    fn extracts_plain_zip_and_7z() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path().to_path_buf();
        let a = d.join("plain.zip");
        make_zip(&a, None);
        assert!(matches!(
            extract(&a, &["unused".into()]).unwrap(),
            Outcome::Done {
                password: None,
                files: 2,
                ..
            }
        ));

        let src = d.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/a.txt"), b"seven").unwrap();
        let s7 = d.join("pack.7z");
        sevenz_rust2::compress_to_path_encrypted(&src, &s7, sevenz_rust2::Password::from("pw7"))
            .unwrap();
        assert!(matches!(
            extract(&s7, &[]).unwrap(),
            Outcome::NeedsPassword { .. }
        ));
        match extract(&s7, &["nope".into(), "pw7".into()]).unwrap() {
            Outcome::Done { dest, password, .. } => {
                assert_eq!(password.as_deref(), Some("pw7"));
                assert_eq!(
                    std::fs::read(PathBuf::from(dest).join("sub/a.txt")).unwrap(),
                    b"seven"
                );
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn rar_listing_rejects_unsafe_paths_and_links() {
        let formats_only = "...F Rar rar r00\n...F Rar5 rar r00\n";
        assert!(!rar_has_decoders(formats_only));
        assert!(rar_has_decoders(&format!("{formats_only}D 40301 Rar1\nD 40302 Rar2\nD 40303 Rar3\nD 40305 Rar5\n")));
        for p in ["../evil", "/absolute", "C:\\evil", "foo/../bad", "foo\\..\\bad", "//server/file", "CON.txt", "foo:stream", "foo."] {
            assert!(rar_path(p).is_err(), "{p}");
        }
        assert!(rar_path("folder/normal.txt").is_ok());
        let item = "Path = a\nFolder = -\nSize = 1\nAttributes = -rw-r--r--\nEncrypted = -\n";
        assert!(rar_manifest(item).is_ok());
        for prompt in ["Enter password:", "Enter password (will not be echoed):"] {
            assert!(rar_manifest(&format!("{prompt}\n{item}")).is_ok());
        }
        for extra in ["Symbolic Link = ../target\n", "Hard Link = target\n", "Copy Link = target\n", "Alternate Stream = +\n", "Split After = +\n"] {
            assert!(rar_manifest(&format!("{item}{extra}")).is_err());
        }
        assert!(rar_manifest(&format!("{item}\n{item}")).is_err());
    }

    /// Optional upstream libarchive fixtures, pinned and checksum-verified by CI.
    #[test]
    fn rar_multipart_and_special_entries() {
        let Some(dir) = std::env::var_os("ARGONAUT_RAR_FIXTURES").map(PathBuf::from) else { return; };
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path();
        let names = (1..=3).map(|n| format!("test_rar_multivolume_single_file.part{n}.rar")).collect::<Vec<_>>();
        for n in &names { std::fs::copy(dir.join(n), d.join(n)).unwrap(); }
        assert!(matches!(extract(&d.join(&names[0]), &[]).unwrap(), Outcome::Done { files: 1, .. }));
        std::fs::remove_file(d.join(&names[2])).unwrap();
        assert!(extract(&d.join(&names[0]), &[]).is_err());
        for n in ["test_read_format_rar5_hardlink.rar", "test_read_format_rar5_symlink.rar", "test_read_format_rar_symlink_huge.rar"] {
            std::fs::copy(dir.join(n), d.join(n)).unwrap();
            assert!(extract(&d.join(n), &[]).is_err(), "{n}");
        }
    }

    /// RAR samples from the unrar crate: data encrypted ("unrar"), and an
    /// archive whose file list itself is encrypted ("password").
    #[test]
    fn extracts_rar() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path().to_path_buf();
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
        for n in ["crypted.rar", "comment-hpw-password.rar", "version.rar"] {
            std::fs::copy(data.join(n), d.join(n)).unwrap();
        }
        assert!(matches!(
            extract(&d.join("version.rar"), &[]).unwrap(),
            Outcome::Done { password: None, .. }
        ));
        assert!(matches!(
            extract(&d.join("crypted.rar"), &[]).unwrap(),
            Outcome::NeedsPassword { .. }
        ));
        assert!(
            matches!(extract(&d.join("crypted.rar"), &["x".into(), "unrar".into()]).unwrap(), Outcome::Done { password: Some(ref p), .. } if p == "unrar")
        );
        match extract(&d.join("comment-hpw-password.rar"), &["password".into()]).unwrap() {
            Outcome::Done { dest, .. } => assert!(PathBuf::from(dest).join(".gitignore").exists()),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn names_and_volumes() {
        assert_eq!(split_part("03 MARCH.part02.RAR"), Some(("03 MARCH", "rar", 2)));
        assert_eq!(split_part("03 MARCH.zip.001"), Some(("03 MARCH", "zip", 1)));
        assert_eq!(split_part("03 MARCH.7z.012"), Some(("03 MARCH", "7z", 12)));
        assert_eq!(spanned_zip_part("03 MARCH.z02"), Some(("03 MARCH", 2)));
        assert_eq!(split_part("not-a-volume.rar"), None);
        assert_eq!(split_part("not-a-volume.part0.rar"), None);
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path().to_path_buf();
        for n in ["Set.part01.rar", "Set.part02.rar", "Old.rar", "Old.r00"] {
            std::fs::write(d.join(n), b"").unwrap();
        }
        assert_eq!(
            first_volume(&d.join("Set.part02.rar")),
            d.join("Set.part01.rar")
        );
        assert_eq!(first_volume(&d.join("Old.r00")), d.join("Old.rar"));
        assert_eq!(dest_for(&d.join("Set.part01.rar"), true), d.join("Set"));
        let is = |n: &str| kind_of(Path::new(n)).is_some();
        assert!(is("a.ZIP") && is("b.part3.rar") && is("c.7z") && !is("d.mp4"));
    }
}
