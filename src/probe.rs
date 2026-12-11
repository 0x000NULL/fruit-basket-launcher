//! Disc probe: which console a disc image is for, read from a few KB of
//! it. Used only when more than one installed fruit claims a file in an
//! extra folder (`.iso` is Pomegranate's, Fig's, Kumquat's, Mango's and Peach's);
//! a file in a fruit's own `games/` folder never gets here.
//!
//! - GameCube: the magic C2339F3D at 1Ch (`.iso`, `.gcm`), or in the first
//!   data block of a CISO.
//! - Saturn: sector 0 starts `SEGA SEGASATURN ` (cooked or raw sectors).
//! - PSP: the ISO9660 volume's system identifier, `PSP GAME`.
//! - PS2 / PS1: SYSTEM.CNF in the root directory says `BOOT2` or `BOOT`.
//!   Cooked (2048) and raw (2352, mode 1 or 2) sectors are both read.
//! - `.cue`: the first `FILE` it names. `.m3u`: the first disc it lists. `.zip`: its first disc-like entry,
//!   read in place when stored, inflated only as far as needed otherwise.
//! - `.chd`: nothing cheap tells one console from another without
//!   decompressing a hunk, so it stays unknown.
//!
//! Probes run on a thread and the scan waits at most `WAIT` for them, so a
//! slow network share can't hang the window: what hasn't answered falls
//! back to feed order, and the answer, when it comes, is cached by path,
//! size and mtime for the next scan.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::feed::Fruit;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    GameCube,
    Ps2,
    Ps1,
    Psp,
    Saturn,
}

impl Kind {
    /// The feed's `system` for this console.
    pub fn system(self) -> &'static str {
        match self {
            Kind::GameCube => "GameCube",
            Kind::Ps2 => "PS2",
            Kind::Ps1 => "PS1",
            Kind::Psp => "PSP",
            Kind::Saturn => "Saturn",
        }
    }
}

/// How long one scan waits for its probes.
const WAIT: Duration = Duration::from_secs(2);
/// The furthest into a deflated zip entry a probe inflates.
const INFLATE_LIMIT: u64 = 4 << 20;
/// Root directory sectors read when looking for SYSTEM.CNF.
const ROOT_SECTORS: u32 = 4;
const GC_MAGIC: [u8; 4] = [0xC2, 0x33, 0x9F, 0x3D];
/// Entries in a zip that may be a disc image.
const DISC_EXT: [&str; 5] = [".iso", ".gcm", ".ciso", ".bin", ".img"];

type Key = (PathBuf, u64, i64);
static CACHE: LazyLock<Mutex<HashMap<Key, Option<Kind>>>> = LazyLock::new(Mutex::default);
/// Paths a probe thread is still reading (maybe stuck on a share).
static BUSY: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

/// Of `claims` (the fruits that play `path`, in feed order, at least
/// one), the one whose `system` is `kind`'s; else the first.
pub fn pick<'a>(claims: &[&'a Fruit], kind: Option<Kind>) -> &'a Fruit {
    kind.and_then(|k| claims.iter().find(|f| f.system.trim().eq_ignore_ascii_case(k.system())))
        .unwrap_or(&claims[0])
}

/// The kind of each of `paths`, from the cache or a probe thread; a path
/// missing from the result is unknown (or still being read).
pub fn kinds(paths: Vec<PathBuf>) -> HashMap<PathBuf, Option<Kind>> {
    let n = paths.len();
    if n == 0 {
        return HashMap::new();
    }
    let (tx, rx) = channel();
    thread::spawn(move || {
        for path in paths {
            if !BUSY.lock().unwrap().insert(path.clone()) {
                continue;
            }
            let kind = cached(&path);
            BUSY.lock().unwrap().remove(&path);
            if tx.send((path, kind)).is_err() {
                // The scan stopped waiting; keep filling the cache.
                continue;
            }
        }
    });
    let deadline = Instant::now() + WAIT;
    let mut out = HashMap::new();
    while out.len() < n {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
        match rx.recv_timeout(left) {
            Ok((path, kind)) => {
                out.insert(path, kind);
            }
            Err(_) => break,
        }
    }
    out
}

fn cached(path: &Path) -> Option<Kind> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
    let key = (path.to_path_buf(), meta.len(), mtime);
    if let Some(k) = CACHE.lock().unwrap().get(&key) {
        return *k;
    }
    let kind = probe(path);
    CACHE.lock().unwrap().insert(key, kind);
    kind
}

/// Which console the file at `path` is for, if a few KB of it say so.
pub fn probe(path: &Path) -> Option<Kind> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if name.ends_with(".zip") {
        zip(path)
    } else if name.ends_with(".cue") {
        cue(path)
    } else if name.ends_with(".m3u") {
        m3u(path)
    } else if name.ends_with(".chd") {
        None
    } else {
        image(&mut Seekable { f: File::open(path).ok()?, base: 0 })
    }
}

/// Random-ish access to an image: fill `buf` from `off`, or false.
trait At {
    fn at(&mut self, off: u64, buf: &mut [u8]) -> bool;
}

/// A file, or a stored zip entry starting at `base`.
struct Seekable {
    f: File,
    base: u64,
}

impl At for Seekable {
    fn at(&mut self, off: u64, buf: &mut [u8]) -> bool {
        self.f.seek(SeekFrom::Start(self.base + off)).is_ok() && self.f.read_exact(buf).is_ok()
    }
}

/// A deflated zip entry, inflated as far as asked and kept, never past
/// `INFLATE_LIMIT`.
struct Stream<R> {
    r: R,
    got: Vec<u8>,
}

impl<R: Read> At for Stream<R> {
    fn at(&mut self, off: u64, buf: &mut [u8]) -> bool {
        let end = off + buf.len() as u64;
        if end > INFLATE_LIMIT {
            return false;
        }
        let more = end.saturating_sub(self.got.len() as u64);
        if (&mut self.r).take(more).read_to_end(&mut self.got).is_err() || (self.got.len() as u64) < end {
            return false;
        }
        buf.copy_from_slice(&self.got[off as usize..end as usize]);
        true
    }
}

fn image(src: &mut impl At) -> Option<Kind> {
    gamecube(src).or_else(|| saturn(src)).or_else(|| iso(src))
}

/// A Saturn disc: its system area starts `SEGA SEGASATURN ` in sector 0,
/// cooked, or raw after a mode 1 or mode 2 header.
fn saturn(src: &mut impl At) -> Option<Kind> {
    [0u64, 16, 24].into_iter().any(|head| {
        let mut id = [0u8; 16];
        src.at(head, &mut id) && &id == b"SEGA SEGASATURN "
    }).then_some(Kind::Saturn)
}

fn gamecube(src: &mut impl At) -> Option<Kind> {
    let mut head = [0u8; 0x20];
    if !src.at(0, &mut head) {
        return None;
    }
    if head[0x1C..0x20] == GC_MAGIC {
        return Some(Kind::GameCube);
    }
    // CISO: a 32 KB header (magic, block size, block map), then block 0.
    let mut magic = [0u8; 4];
    (&head[..4] == b"CISO" && head[8] == 1 && src.at(0x8000 + 0x1C, &mut magic) && magic == GC_MAGIC).then_some(Kind::GameCube)
}

/// An ISO9660 disc: PSP by its system identifier, PS2 or PS1 by SYSTEM.CNF.
fn iso(src: &mut impl At) -> Option<Kind> {
    // Cooked sectors, then raw mode 1, then raw mode 2 (form 1).
    let (size, head) = [(2048u64, 0u64), (2352, 16), (2352, 24)].into_iter().find(|&(size, head)| {
        let mut id = [0u8; 6];
        src.at(16 * size + head, &mut id) && &id == b"\x01CD001"
    })?;
    let mut sector = |lba: u32, buf: &mut [u8; 2048]| src.at(lba as u64 * size + head, buf);
    let mut pvd = [0u8; 2048];
    if !sector(16, &mut pvd) {
        return None;
    }
    if pvd[8..40].starts_with(b"PSP GAME") {
        return Some(Kind::Psp);
    }
    let root = u32le(&pvd[158..]);
    let root_len = u32le(&pvd[166..]);
    let mut cnf = None;
    'dir: for i in 0..root_len.div_ceil(2048).min(ROOT_SECTORS) {
        let mut dir = [0u8; 2048];
        if !sector(root + i, &mut dir) {
            return None;
        }
        let mut at = 0;
        while at + 33 < dir.len() && dir[at] != 0 {
            let len = dir[at] as usize;
            let name_len = dir[at + 32] as usize;
            let name = dir.get(at + 33..at + 33 + name_len)?;
            let name = name.split(|&b| b == b';').next().unwrap_or(name);
            if name.eq_ignore_ascii_case(b"SYSTEM.CNF") {
                cnf = Some((u32le(&dir[at + 2..]), u32le(&dir[at + 10..])));
                break 'dir;
            }
            at += len;
        }
    }
    let (lba, len) = cnf?;
    let mut text = [0u8; 2048];
    if !sector(lba, &mut text) {
        return None;
    }
    let text = String::from_utf8_lossy(&text[..(len as usize).min(2048)]).to_ascii_uppercase();
    let keys: Vec<&str> = text.lines().map(|l| l.trim_start()).collect();
    if keys.iter().any(|l| l.starts_with("BOOT2")) {
        Some(Kind::Ps2)
    } else if keys.iter().any(|l| l.starts_with("BOOT")) {
        Some(Kind::Ps1)
    } else {
        None
    }
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}

/// A cue sheet: probe the first file it names, beside it.
fn cue(path: &Path) -> Option<Kind> {
    let mut text = String::new();
    File::open(path).ok()?.take(64 << 10).read_to_string(&mut text).ok()?;
    let line = text.lines().map(str::trim).find(|l| l.len() > 5 && l[..5].eq_ignore_ascii_case("FILE "))?;
    let rest = line[5..].trim();
    let name = match rest.strip_prefix('"') {
        Some(q) => q.split('"').next()?,
        None => rest.split_whitespace().next()?,
    };
    let bin = path.parent()?.join(name);
    image(&mut Seekable { f: File::open(bin).ok()?, base: 0 })
}

/// A playlist: probe the first disc it lists (never another playlist).
fn m3u(path: &Path) -> Option<Kind> {
    let mut text = String::new();
    File::open(path).ok()?.take(64 << 10).read_to_string(&mut text).ok()?;
    let name = text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let disc = path.parent()?.join(name);
    if name.to_ascii_lowercase().ends_with(".m3u") { None } else { probe(&disc) }
}

/// A zip: probe its first disc-like entry.
fn zip(path: &Path) -> Option<Kind> {
    let mut z = zip::ZipArchive::new(io::BufReader::new(File::open(path).ok()?)).ok()?;
    let i = (0..z.len()).find(|&i| {
        z.name_for_index(i).and_then(Result::ok).is_some_and(|n| {
            let n = n.to_ascii_lowercase();
            DISC_EXT.iter().any(|e| n.ends_with(e))
        })
    })?;
    let entry = z.by_index(i).ok()?;
    match entry.compression() {
        zip::CompressionMethod::Stored => {
            let base = entry.data_start()?;
            image(&mut Seekable { f: File::open(path).ok()?, base })
        }
        _ => image(&mut Stream { r: entry, got: Vec::new() }),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    /// A cooked ISO9660 image: the PVD at sector 16 with system id `sys`,
    /// the root directory at 18 and, when `cnf` is given, SYSTEM.CNF at 19.
    pub(crate) fn iso_image(sys: &str, cnf: Option<&str>) -> Vec<u8> {
        sectors(2048, 0, sys, cnf)
    }

    /// The same image in raw 2352-byte sectors with a `head`-byte header.
    pub(crate) fn raw_image(head: usize, sys: &str, cnf: Option<&str>) -> Vec<u8> {
        sectors(2352, head, sys, cnf)
    }

    fn sectors(size: usize, head: usize, sys: &str, cnf: Option<&str>) -> Vec<u8> {
        let mut data = vec![[0u8; 2048]; 20];
        let pvd = &mut data[16];
        pvd[..6].copy_from_slice(b"\x01CD001");
        pvd[8..8 + sys.len()].copy_from_slice(sys.as_bytes());
        pvd[158..162].copy_from_slice(&18u32.to_le_bytes());
        pvd[166..170].copy_from_slice(&2048u32.to_le_bytes());
        let mut at = 0;
        let mut record = |dir: &mut [u8; 2048], name: &[u8], lba: u32, len: u32| {
            let rl = 33 + name.len() + (name.len() + 1) % 2;
            dir[at] = rl as u8;
            dir[at + 2..at + 6].copy_from_slice(&lba.to_le_bytes());
            dir[at + 10..at + 14].copy_from_slice(&len.to_le_bytes());
            dir[at + 32] = name.len() as u8;
            dir[at + 33..at + 33 + name.len()].copy_from_slice(name);
            at += rl;
        };
        let mut dir = [0u8; 2048];
        record(&mut dir, b"\0", 18, 2048);
        record(&mut dir, b"\x01", 18, 2048);
        record(&mut dir, b"README.TXT;1", 0, 0);
        if let Some(text) = cnf {
            record(&mut dir, b"SYSTEM.CNF;1", 19, text.len() as u32);
            data[19][..text.len()].copy_from_slice(text.as_bytes());
        }
        data[18] = dir;
        data.iter().flat_map(|s| {
            let mut out = vec![0u8; size];
            out[head..head + 2048].copy_from_slice(s);
            out
        }).collect()
    }

    /// A Saturn disc's first sectors: the system area's id in sector 0,
    /// after a `head`-byte raw header (0 for cooked).
    pub(crate) fn saturn_image(head: usize) -> Vec<u8> {
        let mut img = vec![0u8; 4 * 2352];
        img[head..head + 16].copy_from_slice(b"SEGA SEGASATURN ");
        img
    }

    pub(crate) fn gc_image() -> Vec<u8> {
        let mut img = vec![0u8; 0x440];
        img[..6].copy_from_slice(b"GALE01");
        img[0x1C..0x20].copy_from_slice(&GC_MAGIC);
        img
    }

    pub(crate) const PS2_CNF: &str = "BOOT2 = cdrom0:\\SLUS_203.12;1\r\nVER = 1.00\r\nVMODE = NTSC\r\n";
    pub(crate) const PS1_CNF: &str = "BOOT = cdrom:\\SLUS_007.08;1\r\nTCB = 4\r\nEVENT = 10\r\nSTACK = 801FFF00\r\n";

    fn ciso(gc: bool) -> Vec<u8> {
        let mut img = vec![0u8; 0x8000];
        img[..4].copy_from_slice(b"CISO");
        img[4..8].copy_from_slice(&0x200000u32.to_le_bytes());
        img[8] = 1;
        img.extend(if gc { gc_image() } else { vec![0u8; 0x440] });
        img
    }

    fn zip_one(path: &Path, name: &str, data: &[u8], method: zip::CompressionMethod) {
        let mut w = zip::ZipWriter::new(fs::File::create(path).unwrap());
        let opts = zip::write::SimpleFileOptions::default().compression_method(method);
        w.start_file("readme.txt", opts).unwrap();
        w.write_all(b"hi").unwrap();
        w.start_file(name, opts).unwrap();
        w.write_all(data).unwrap();
        w.finish().unwrap();
    }

    #[test]
    fn probes_disc_images() {
        let t = tempfile::tempdir().unwrap();
        let put = |n: &str, d: &[u8]| {
            let p = t.path().join(n);
            fs::write(&p, d).unwrap();
            probe(&p)
        };
        assert_eq!(put("melee.iso", &gc_image()), Some(Kind::GameCube));
        assert_eq!(put("melee.GCM", &gc_image()), Some(Kind::GameCube));
        assert_eq!(put("melee.ciso", &ciso(true)), Some(Kind::GameCube));
        assert_eq!(put("other.ciso", &ciso(false)), None);
        assert_eq!(put("ffx.iso", &iso_image("PLAYSTATION", Some(PS2_CNF))), Some(Kind::Ps2));
        assert_eq!(put("ff7.iso", &iso_image("PLAYSTATION", Some(PS1_CNF))), Some(Kind::Ps1));
        assert_eq!(put("ff7raw.iso", &raw_image(24, "PLAYSTATION", Some(PS1_CNF))), Some(Kind::Ps1));
        assert_eq!(put("mode1.iso", &raw_image(16, "PLAYSTATION", Some(PS2_CNF))), Some(Kind::Ps2));
        assert_eq!(put("lumines.iso", &iso_image("PSP GAME", None)), Some(Kind::Psp));
        assert_eq!(put("nights.iso", &saturn_image(0)), Some(Kind::Saturn));
        assert_eq!(put("nights.bin", &saturn_image(16)), Some(Kind::Saturn));
        assert_eq!(put("not-saturn.iso", b"SEGA SEGASATURX \0\0\0\0"), None);
        // An ISO9660 disc without SYSTEM.CNF, a short file, an empty one.
        assert_eq!(put("data.iso", &iso_image("WIN32", None)), None);
        assert_eq!(put("cnf-no-boot.iso", &iso_image("PLAYSTATION", Some("VMODE = PAL\r\n"))), None);
        assert_eq!(put("short.iso", b"CD001"), None);
        assert_eq!(put("empty.iso", b""), None);
        assert_eq!(put("game.chd", b"MComprHD"), None);
        assert_eq!(probe(&t.path().join("missing.iso")), None);
    }

    #[test]
    fn probes_cue_sheets() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("FF7 (Track 1).bin"), raw_image(24, "PLAYSTATION", Some(PS1_CNF))).unwrap();
        fs::write(t.path().join("ff7.cue"), "FILE \"FF7 (Track 1).bin\" BINARY\r\n  TRACK 01 MODE2/2352\r\n    INDEX 01 00:00:00\r\n").unwrap();
        assert_eq!(probe(&t.path().join("ff7.cue")), Some(Kind::Ps1));
        fs::write(t.path().join("dq8.bin"), raw_image(24, "PLAYSTATION", Some(PS2_CNF))).unwrap();
        fs::write(t.path().join("dq8.cue"), "REM x\nfile dq8.bin BINARY\n").unwrap();
        assert_eq!(probe(&t.path().join("dq8.cue")), Some(Kind::Ps2));
        fs::write(t.path().join("lost.cue"), "FILE \"gone.bin\" BINARY\n").unwrap();
        assert_eq!(probe(&t.path().join("lost.cue")), None);
        fs::write(t.path().join("pds (Track 1).bin"), saturn_image(16)).unwrap();
        fs::write(t.path().join("pds.cue"), "FILE \"pds (Track 1).bin\" BINARY\n  TRACK 01 MODE1/2352\n").unwrap();
        assert_eq!(probe(&t.path().join("pds.cue")), Some(Kind::Saturn));
    }

    #[test]
    fn probes_playlists_by_their_first_disc() {
        let t = tempfile::tempdir().unwrap();
        let p = |n: &str| t.path().join(n);
        fs::write(p("pds1.bin"), saturn_image(16)).unwrap();
        fs::write(p("pds1.cue"), "FILE pds1.bin BINARY\n").unwrap();
        fs::write(p("pds.m3u"), "# Panzer Dragoon Saga\r\n\r\npds1.cue\r\npds2.cue\r\n").unwrap();
        assert_eq!(probe(&p("pds.m3u")), Some(Kind::Saturn));
        fs::write(p("ff7.iso"), iso_image("PLAYSTATION", Some(PS1_CNF))).unwrap();
        fs::write(p("ff7.m3u"), "ff7.iso\n").unwrap();
        assert_eq!(probe(&p("ff7.m3u")), Some(Kind::Ps1));
        fs::write(p("loop.m3u"), "loop.m3u\n").unwrap();
        assert_eq!(probe(&p("loop.m3u")), None, "a playlist naming a playlist");
        fs::write(p("empty.m3u"), "# nothing\n").unwrap();
        assert_eq!(probe(&p("empty.m3u")), None);
    }

    #[test]
    fn probes_zips_stored_and_deflated() {
        let t = tempfile::tempdir().unwrap();
        let p = |n: &str| t.path().join(n);
        use zip::CompressionMethod::{Deflated, Stored};
        zip_one(&p("melee.zip"), "Melee (USA).iso", &gc_image(), Stored);
        zip_one(&p("melee-d.zip"), "Melee (USA).gcm", &gc_image(), Deflated);
        zip_one(&p("ffx.zip"), "FFX.iso", &iso_image("PLAYSTATION", Some(PS2_CNF)), Stored);
        zip_one(&p("ff7.zip"), "FF7.bin", &raw_image(24, "PLAYSTATION", Some(PS1_CNF)), Deflated);
        zip_one(&p("gba.zip"), "Golden Sun.gba", &gc_image(), Deflated);
        fs::write(p("broken.zip"), b"PK not really").unwrap();
        assert_eq!(probe(&p("melee.zip")), Some(Kind::GameCube));
        assert_eq!(probe(&p("melee-d.zip")), Some(Kind::GameCube));
        assert_eq!(probe(&p("ffx.zip")), Some(Kind::Ps2));
        assert_eq!(probe(&p("ff7.zip")), Some(Kind::Ps1));
        assert_eq!(probe(&p("gba.zip")), None, "no disc-like entry");
        assert_eq!(probe(&p("broken.zip")), None);
    }

    #[test]
    fn deflated_entries_are_inflated_only_so_far() {
        let mut s = Stream { r: io::repeat(7), got: Vec::new() };
        let mut buf = [0u8; 16];
        assert!(s.at(1000, &mut buf));
        assert_eq!(s.got.len(), 1016);
        assert!(s.at(10, &mut buf), "kept");
        assert!(!s.at(INFLATE_LIMIT - 8, &mut buf), "never past the limit");
        assert!(s.at(INFLATE_LIMIT - 16, &mut buf));
        let mut short = Stream { r: &b"tiny"[..], got: Vec::new() };
        assert!(!short.at(0, &mut buf));
    }

    #[test]
    fn kinds_are_cached_by_size_and_mtime() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("disc.iso");
        fs::write(&p, gc_image()).unwrap();
        let got = kinds(vec![p.clone(), t.path().join("none.iso")]);
        assert_eq!(got[&p], Some(Kind::GameCube));
        assert_eq!(got[&t.path().join("none.iso")], None);
        // Same size and mtime: the cached answer, even though the bytes changed.
        let mtime = fs::metadata(&p).unwrap().modified().unwrap();
        let mut ps1 = gc_image();
        ps1[0x1C] = 0;
        fs::write(&p, &ps1).unwrap();
        fs::File::options().write(true).open(&p).unwrap().set_modified(mtime).unwrap();
        assert_eq!(kinds(vec![p.clone()])[&p], Some(Kind::GameCube));
        // A different size: probed again.
        fs::write(&p, iso_image("PLAYSTATION", Some(PS1_CNF))).unwrap();
        assert_eq!(kinds(vec![p.clone()])[&p], Some(Kind::Ps1));
    }
}
