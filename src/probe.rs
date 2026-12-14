//! Disc probe: which console a disc image is for, read from a few KB of
//! it. Used only when more than one installed fruit claims a file in an
//! extra folder (`.iso` is Pomegranate's, Fig's, Kumquat's, Mango's and Peach's);
//! a file in a fruit's own `games/` folder never gets here.
//!
//! - GameCube: the magic C2339F3D at 1Ch (`.iso`, `.gcm`), or in the first
//!   data block of a CISO.
//! - Saturn: sector 0 starts `SEGA SEGASATURN ` (cooked or raw sectors).
//! - PSP: the ISO9660 volume's system identifier, `PSP GAME`.
//! - PS2 / PS1: a `PLAYSTATION` volume whose SYSTEM.CNF says `BOOT2` or
//!   `BOOT`; or, for an early PS1 disc, no SYSTEM.CNF and `PSX.EXE` in the
//!   root directory.
//!   Cooked (2048) and raw (2352, mode 1 or 2) sectors are both read.
//! - Dreamcast: `SEGA SEGAKATANA ` at the start of IP.BIN, the first
//!   sector of track 3 (the high-density data track). Cooked or raw sectors.
//! - `.cue`: the first `FILE` holding a data track (AUDIO is skipped),
//!   then (for a Dreamcast) track 3's.
//!   `.gdi`: track 3's file. `.m3u`: the first disc it lists. `.zip`: its
//!   first disc-like entry, read in place when stored, inflated only as
//!   far as needed otherwise.
//! - `.chd`: a GD-ROM's track metadata says Dreamcast outright. A CD or
//!   DVD is read through the hunks the markers above need (the chd crate
//!   decompresses them; the last one is kept). Opening a CHD reads its
//!   whole hunk map, so one whose map is over `MAP_LIMIT` stays unknown.
//!
//! Probes run on a thread and the scan waits at most `WAIT` for them, so a
//! slow network share can't hang the window: what hasn't answered falls
//! back to feed order, and the answer, when it comes, is cached by path,
//! size and mtime. The scan then hands back a `Late`, and the Library scans
//! once more when it drains.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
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
    Dreamcast,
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
            Kind::Dreamcast => "Dreamcast",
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
/// The largest CHD hunk map read. A dual-layer DVD (8.5 GB) in 2048-byte
/// hunks has 4.15 M of them, and compressed maps run 1.7 to 2.2 bytes a
/// hunk (measured on PSP CHDs), so about 9 MB: 16 MB holds every real disc
/// with room to spare, and a 2 s wait still covers reading it from a share.
const MAP_LIMIT: u64 = 16 << 20;
/// The most hunks a CHD may have. `Chd::open` allocates the expanded map,
/// 12 bytes a hunk, from the header's count before it reads a byte of the
/// map, so a corrupt count (say 2^40 hunks) would fail that allocation,
/// and a failed allocation aborts the process: `catch_unwind` can't catch
/// it. So the count is checked here first. 4.5 M covers the dual-layer DVD
/// above (54 MB, briefly).
const HUNK_COUNT_LIMIT: u64 = 4_500_000;
/// The largest hunk (CD hunks are 19584 bytes, DVD ones 2048 or 4096).
const HUNK_LIMIT: u32 = 1 << 20;
/// Hunks one probe may decompress.
const HUNK_READS: u32 = 32;

#[cfg(test)]
thread_local! {
    /// A test's own `WAIT`, for this thread's scans.
    pub static TEST_WAIT: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

fn wait() -> Duration {
    #[cfg(test)]
    if let Some(w) = TEST_WAIT.with(std::cell::Cell::get) {
        return w;
    }
    WAIT
}

/// The probes a scan stopped waiting for, still running on their thread.
pub struct Late(Receiver<(PathBuf, Vec<Kind>)>);

impl Late {
    /// True once the thread is done (its answers are in the cache).
    pub fn drained(&self) -> bool {
        loop {
            match self.0.try_recv() {
                Ok(_) => {}
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => return true,
            }
        }
    }
}

type Key = (PathBuf, u64, i64);
static CACHE: LazyLock<Mutex<HashMap<Key, Vec<Kind>>>> = LazyLock::new(Mutex::default);
/// Paths a probe thread is still reading (maybe stuck on a share).
static BUSY: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
/// Paths already logged as matching more than one fruit.
static DOUBLE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

/// Of `claims` (the fruits that play `path`, in feed order, at least
/// one), the one whose `system` is one of the `kinds` the probe found.
/// No match: the first, the lowest-numbered (DISC-PROBE.md refuses it
/// instead, once the launcher can show that). More than one: also the
/// first of them, and a log line, since two signatures matching one disc
/// is a bug in a probe.
pub fn pick<'a>(path: &Path, claims: &[&'a Fruit], kinds: &[Kind]) -> &'a Fruit {
    let matched: Vec<&Fruit> =
        claims.iter().copied().filter(|f| kinds.iter().any(|k| f.system.trim().eq_ignore_ascii_case(k.system()))).collect();
    if matched.len() > 1 && DOUBLE.lock().unwrap().insert(path.to_path_buf()) {
        let names: Vec<&str> = matched.iter().map(|f| f.name.as_str()).collect();
        eprintln!("fruitbasket: {} matches {} (a disc probe bug); it goes to {}", path.display(), names.join(" and "), names[0]);
    }
    matched.first().copied().unwrap_or(claims[0])
}

/// The kind of each of `paths`, from the cache or a probe thread; a path
/// missing from the result is unknown, or still being read: then the
/// `Late` says when the thread is done.
pub fn kinds(paths: Vec<PathBuf>) -> (HashMap<PathBuf, Vec<Kind>>, Option<Late>) {
    let n = paths.len();
    if n == 0 {
        return (HashMap::new(), None);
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
    let deadline = Instant::now() + wait();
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
    let late = (out.len() < n).then(|| Late(rx));
    (out, late)
}

fn cached(path: &Path) -> Vec<Kind> {
    let Ok(meta) = std::fs::metadata(path) else { return Vec::new() };
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
    let key = (path.to_path_buf(), meta.len(), mtime);
    if let Some(k) = CACHE.lock().unwrap().get(&key) {
        return k.clone();
    }
    let kind = probe_all(path);
    CACHE.lock().unwrap().insert(key, kind.clone());
    kind
}

/// Every console whose signature a few KB of the file at `path` carry.
/// All the checks run, so a disc two of them match shows up as two (a
/// probe bug) rather than as whichever ran first.
pub fn probe_all(path: &Path) -> Vec<Kind> {
    probe_any(path).unwrap_or_default()
}

fn probe_any(path: &Path) -> Option<Vec<Kind>> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if name.ends_with(".zip") {
        zip(path)
    } else if name.ends_with(".cue") {
        cue(path)
    } else if name.ends_with(".m3u") {
        m3u(path)
    } else if name.ends_with(".gdi") {
        gdi(path)
    } else if name.ends_with(".chd") {
        chd(path)
    } else {
        Some(image(&mut open(path)?))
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

fn image(src: &mut impl At) -> Vec<Kind> {
    [gamecube(src), sega(src), iso(src)].into_iter().flatten().collect()
}

/// A Saturn or Dreamcast boot sector at the start of `src`: cooked, or raw
/// after a mode 1 (16-byte) or mode 2 (24-byte) header.
fn sega(src: &mut impl At) -> Option<Kind> {
    [0, 16, 24].into_iter().find_map(|head| {
        let mut id = [0u8; 16];
        if !src.at(head, &mut id) {
            return None;
        }
        match &id {
            b"SEGA SEGASATURN " => Some(Kind::Saturn),
            b"SEGA SEGAKATANA " => Some(Kind::Dreamcast),
            _ => None,
        }
    })
}

fn open(path: &Path) -> Option<Seekable> {
    Some(Seekable { f: File::open(path).ok()?, base: 0 })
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

/// An ISO9660 disc: PSP by its system identifier; a `PLAYSTATION` one is
/// PS2 or PS1 by SYSTEM.CNF, or PS1 with no SYSTEM.CNF and PSX.EXE.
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
    if !pvd[8..40].starts_with(b"PLAYSTATION") {
        return None;
    }
    let root = u32le(&pvd[158..]);
    let root_len = u32le(&pvd[166..]);
    let (mut cnf, mut psx_exe) = (None, false);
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
            psx_exe |= name.eq_ignore_ascii_case(b"PSX.EXE");
            at += len;
        }
    }
    // Early PS1 discs have no SYSTEM.CNF: the BIOS boots PSX.EXE.
    let Some((lba, len)) = cnf else { return psx_exe.then_some(Kind::Ps1) };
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

/// One `FILE` of a cue sheet: its name, and its first track's number,
/// type and `INDEX 01` (in frames from the start of the file).
struct CueFile<'a> {
    name: &'a str,
    track: u32,
    kind: &'a str,
    index1: u64,
    tracks: u32,
}

/// A cue sheet: probe the first file beside it that holds a data track,
/// from that track's `INDEX 01` (a data track after audio carries its
/// pregap at the start of its file, as Redump stores it); failing that,
/// look for a Dreamcast's IP.BIN in track 3's file.
fn cue(path: &Path) -> Option<Vec<Kind>> {
    let text = small_text(path)?;
    let mut files: Vec<CueFile> = Vec::new();
    for line in text.lines().map(str::trim) {
        let (key, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim();
        if key.eq_ignore_ascii_case("FILE") {
            let name = match rest.strip_prefix('"') {
                Some(q) => q.split('"').next(),
                None => rest.split_whitespace().next(),
            };
            files.extend(name.map(|name| CueFile { name, track: 0, kind: "", index1: 0, tracks: 0 }));
        } else if key.eq_ignore_ascii_case("TRACK")
            && let Some(last) = files.last_mut()
        {
            last.tracks += 1;
            if last.tracks == 1 {
                let mut words = rest.split_whitespace();
                last.track = words.next().and_then(|n| n.parse().ok()).unwrap_or(0);
                last.kind = words.next().unwrap_or("");
            }
        } else if key.eq_ignore_ascii_case("INDEX")
            && let Some(last) = files.last_mut().filter(|f| f.tracks == 1)
            && let Some(("01", at)) = rest.split_once(char::is_whitespace)
        {
            last.index1 = msf_frames(at.trim()).unwrap_or(0);
        }
    }
    let dir = path.parent()?;
    let at = |f: &CueFile| -> Option<Seekable> {
        let sector = if f.kind.ends_with("/2048") { 2048 } else { 2352 };
        Some(Seekable { f: File::open(dir.join(f.name)).ok()?, base: f.index1 * sector })
    };
    let Some(data) = files.iter().find(|f| !f.kind.eq_ignore_ascii_case("AUDIO")) else { return Some(Vec::new()) };
    let found = image(&mut at(data)?);
    if !found.is_empty() {
        return Some(found);
    }
    let Some(three) = files.iter().find(|f| f.track == 3) else { return Some(Vec::new()) };
    Some(sega(&mut at(three)?).filter(|k| *k == Kind::Dreamcast).into_iter().collect())
}

/// `mm:ss:ff` (75 frames a second) as frames.
fn msf_frames(msf: &str) -> Option<u64> {
    let mut n = msf.split(':').map(|p| p.parse::<u64>().ok());
    let (m, s, f) = (n.next()??, n.next()??, n.next()??);
    Some((m * 60 + s) * 75 + f)
}

/// A GD-ROM sheet (`count`, then `track lba type sector_size file offset`
/// a line): IP.BIN starts track 3's file.
fn gdi(path: &Path) -> Option<Vec<Kind>> {
    let text = small_text(path)?;
    let line = text.lines().skip(1).map(str::trim).find(|l| l.split_whitespace().next() == Some("3"))?;
    let name = match line.split_once('"') {
        Some((_, q)) => q.split('"').next()?,
        None => line.split_whitespace().nth(4)?,
    };
    Some(sega(&mut open(&path.parent()?.join(name))?).filter(|k| *k == Kind::Dreamcast).into_iter().collect())
}

/// A cue or gdi sheet's text, never more than 64 KB of it.
fn small_text(path: &Path) -> Option<String> {
    let mut text = String::new();
    File::open(path).ok()?.take(64 << 10).read_to_string(&mut text).ok()?;
    Some(text)
}

/// A CHD: GD-ROM metadata is a Dreamcast; a CD or DVD is read through its
/// hunks like any other image. Unknown when the map is too big, and on any
/// error or panic inside the chd crate.
fn chd(path: &Path) -> Option<Vec<Kind>> {
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 124];
    let n = f.read(&mut head).ok()?;
    let (map, hunks, hunk) = chd_sizes(&head[..n], &mut f)?;
    if map > MAP_LIMIT || hunks > HUNK_COUNT_LIMIT || hunk == 0 || hunk > HUNK_LIMIT {
        return None;
    }
    f.seek(SeekFrom::Start(0)).ok()?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| chd_kind(f))).ok().flatten()
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
}

/// From a CHD header: the bytes its map takes, its hunk count and hunk size.
fn chd_sizes(head: &[u8], f: &mut File) -> Option<(u64, u64, u32)> {
    if head.len() < 64 || &head[..8] != b"MComprHD" {
        return None;
    }
    match be32(head, 12) {
        5 if head.len() >= 124 => {
            let hunk = be32(head, 56);
            let hunks = be64(head, 32).div_ceil(hunk.max(1) as u64);
            // No compressors: 4 bytes a hunk. Otherwise the compressed
            // map's own header says how long it is.
            let map = if be32(head, 16) == 0 {
                hunks * 4
            } else {
                let mut len = [0u8; 4];
                f.seek(SeekFrom::Start(be64(head, 40))).ok()?;
                f.read_exact(&mut len).ok()?;
                16 + u32::from_be_bytes(len) as u64
            };
            Some((map, hunks, hunk))
        }
        3 | 4 => {
            let hunks = be32(head, 24) as u64;
            let hunk = be32(head, if be32(head, 12) == 3 { 76 } else { 44 });
            Some((hunks * 16, hunks, hunk))
        }
        _ => None,
    }
}

const fn tag(t: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*t)
}

fn chd_kind(f: File) -> Option<Vec<Kind>> {
    let mut chd = chd::Chd::open(io::BufReader::new(f), None).ok()?;
    let refs: Vec<_> = chd.metadata_refs().collect();
    // (virtual sector, bytes per stored frame).
    let mut layout = None;
    for r in &refs {
        use chd::metadata::MetadataTag;
        match r.metatag() {
            t if t == tag(b"CHGD") || t == tag(b"CHGT") => return Some(vec![Kind::Dreamcast]),
            t if t == tag(b"DVD ") => layout = layout.or(Some((2048, 2048))),
            t if t == tag(b"CHT2") || t == tag(b"CHTR") => {
                if layout.is_none() {
                    // The first track: a cooked one keeps 2048 bytes a frame.
                    let text = r.read(chd.inner()).ok()?.value;
                    let text = String::from_utf8_lossy(&text);
                    let kind = text.split_whitespace().find_map(|w| w.strip_prefix("TYPE:")).unwrap_or("");
                    let cooked = kind == "MODE1" || kind == "MODE2_FORM1";
                    layout = Some((if cooked { 2048 } else { 2352 }, 2448));
                }
            }
            t if t == tag(b"CHCD") => layout = layout.or(Some((2352, 2448))),
            _ => {}
        }
    }
    let (sector, frame) = layout?;
    let buf = chd.get_hunksized_buffer();
    Some(image(&mut ChdAt { chd, sector, frame, hunk: None, buf, cmp: Vec::new(), reads: 0 }))
}

/// A CHD's data as a plain image: `sector`-byte sectors, each stored at the
/// start of a `frame`-byte frame (a CD frame carries 96 subcode bytes).
struct ChdAt<F: Read + Seek> {
    chd: chd::Chd<F>,
    sector: u64,
    frame: u64,
    hunk: Option<u32>,
    buf: Vec<u8>,
    cmp: Vec<u8>,
    reads: u32,
}

impl<F: Read + Seek> ChdAt<F> {
    /// Fill `out` from byte `off` of the CHD's logical data.
    fn raw(&mut self, mut off: u64, out: &mut [u8]) -> bool {
        let size = self.buf.len() as u64;
        let mut done = 0;
        while done < out.len() {
            let h = u32::try_from(off / size).unwrap_or(u32::MAX);
            if self.hunk != Some(h) {
                self.hunk = None;
                if self.reads >= HUNK_READS {
                    return false;
                }
                self.reads += 1;
                let Ok(mut hunk) = self.chd.hunk(h) else { return false };
                if hunk.read_hunk_in(&mut self.cmp, &mut self.buf).is_err() {
                    return false;
                }
                self.hunk = Some(h);
            }
            let at = (off % size) as usize;
            let n = (out.len() - done).min(self.buf.len() - at);
            out[done..done + n].copy_from_slice(&self.buf[at..at + n]);
            done += n;
            off += n as u64;
        }
        true
    }
}

impl<F: Read + Seek> At for ChdAt<F> {
    fn at(&mut self, off: u64, buf: &mut [u8]) -> bool {
        let mut done = 0;
        while done < buf.len() {
            let pos = off + done as u64;
            let (s, within) = (pos / self.sector, pos % self.sector);
            let n = (buf.len() - done).min((self.sector - within) as usize);
            if !self.raw(s * self.frame + within, &mut buf[done..done + n]) {
                return false;
            }
            done += n;
        }
        true
    }
}

/// A playlist: probe the first disc it lists (never another playlist).
fn m3u(path: &Path) -> Option<Vec<Kind>> {
    let mut text = String::new();
    File::open(path).ok()?.take(64 << 10).read_to_string(&mut text).ok()?;
    let name = text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let disc = path.parent()?.join(name);
    if name.to_ascii_lowercase().ends_with(".m3u") { None } else { probe_any(&disc) }
}

/// A zip: probe its first disc-like entry.
fn zip(path: &Path) -> Option<Vec<Kind>> {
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
            Some(image(&mut Seekable { f: File::open(path).ok()?, base }))
        }
        _ => Some(image(&mut Stream { r: entry, got: Vec::new() })),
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
        let cooked = data.concat();
        match (size, head) {
            (2048, _) => cooked,
            (_, 24) => raw_track(0, true, &cooked),
            _ => raw_track(0, false, &cooked),
        }
    }

    /// Cooked 2048-byte sectors as a raw 2352-byte track from `lba`, as a
    /// Redump dump stores them: the 12-byte sync, the BCD address (`lba` +
    /// 150) and mode, the data (mode 2: form 1, after a data subheader),
    /// then its EDC and ECC.
    pub(crate) fn raw_track(lba: u32, mode2: bool, cooked: &[u8]) -> Vec<u8> {
        cooked.chunks(2048).enumerate().flat_map(|(i, d)| raw_sector(lba + i as u32, mode2, d)).collect()
    }

    fn raw_sector(lba: u32, mode2: bool, data: &[u8]) -> [u8; 2352] {
        let mut s = [0u8; 2352];
        s[1..11].fill(0xFF);
        let bcd = |n: u32| ((n / 10) << 4 | n % 10) as u8;
        let a = lba + 150;
        s[12..15].copy_from_slice(&[bcd(a / 4500), bcd(a / 75 % 60), bcd(a % 75)]);
        if mode2 {
            s[15] = 2;
            s[16..24].copy_from_slice(&[0, 0, 8, 0, 0, 0, 8, 0]);
            s[24..24 + data.len()].copy_from_slice(data);
            let e = edc(&s[16..2072]);
            s[2072..2076].copy_from_slice(&e.to_le_bytes());
            // Mode 2's ECC counts the address as zeros.
            let address: [u8; 4] = s[12..16].try_into().unwrap();
            s[12..16].fill(0);
            ecc(&mut s);
            s[12..16].copy_from_slice(&address);
        } else {
            s[15] = 1;
            s[16..16 + data.len()].copy_from_slice(data);
            let e = edc(&s[..2064]);
            s[2064..2068].copy_from_slice(&e.to_le_bytes());
            ecc(&mut s);
        }
        s
    }

    /// The CD-ROM EDC: a reflected CRC-32, polynomial D8018001h.
    fn edc(b: &[u8]) -> u32 {
        b.iter().fold(0u32, |e, &x| {
            let mut c = (e ^ x as u32) & 0xFF;
            for _ in 0..8 {
                c = (c >> 1) ^ if c & 1 != 0 { 0xD801_8001 } else { 0 };
            }
            (e >> 8) ^ c
        })
    }

    /// The CD-ROM ECC: P and Q Reed-Solomon parity over bytes 12 on.
    fn ecc(s: &mut [u8; 2352]) {
        let f = |i: u8| (i << 1) ^ if i & 0x80 != 0 { 0x1D } else { 0 };
        let mut b = [0u8; 256];
        for i in 0..=255u8 {
            b[(i ^ f(i)) as usize] = i;
        }
        let mut parity = |majors: usize, minors: usize, major_mult: usize, minor_inc: usize, dest: usize| {
            let size = majors * minors;
            for major in 0..majors {
                let mut index = (major >> 1) * major_mult + (major & 1);
                let (mut a, mut x) = (0u8, 0u8);
                for _ in 0..minors {
                    let t = s[12 + index];
                    index += minor_inc;
                    if index >= size {
                        index -= size;
                    }
                    a ^= t;
                    x ^= t;
                    a = f(a);
                }
                a = b[(f(a) ^ x) as usize];
                s[dest + major] = a;
                s[dest + major + majors] = a ^ x;
            }
        };
        parity(86, 24, 2, 86, 0x81C);
        parity(52, 43, 86, 88, 0x8C8);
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

    /// The one console the file is for; none, or a test failure if the
    /// checks found more than one.
    fn probe(path: &Path) -> Option<Kind> {
        let found = probe_all(path);
        assert!(found.len() <= 1, "{} matched {found:?}", path.display());
        found.first().copied()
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
        assert_eq!(probe(&t.path().join("missing.iso")), None);
    }

    /// An ISO9660 image whose root holds PSX.EXE (and no SYSTEM.CNF).
    pub(crate) fn psx_exe_image() -> Vec<u8> {
        let mut img = iso_image("PLAYSTATION", None);
        // Rename the root's README.TXT;1 record to PSX.EXE;1 (same length).
        let at = img.windows(12).position(|w| w == b"README.TXT;1").unwrap();
        img[at..at + 12].copy_from_slice(b"PSX.EXE;1\0\0\0");
        img[at - 1] = 9;
        img
    }

    #[test]
    fn early_ps1_discs_boot_psx_exe() {
        let t = tempfile::tempdir().unwrap();
        let p = |n: &str| t.path().join(n);
        fs::write(p("early.iso"), psx_exe_image()).unwrap();
        assert_eq!(probe(&p("early.iso")), Some(Kind::Ps1));
        // A PSX.EXE on a volume that isn't PLAYSTATION's is nothing.
        let mut other = psx_exe_image();
        other[16 * 2048 + 8..16 * 2048 + 19].copy_from_slice(b"WIN32\0\0\0\0\0\0");
        fs::write(p("other.iso"), other).unwrap();
        assert_eq!(probe(&p("other.iso")), None);
        // SYSTEM.CNF wins over PSX.EXE when a disc has both.
        fs::write(p("ffx.iso"), iso_image("PLAYSTATION", Some(PS2_CNF))).unwrap();
        assert_eq!(probe(&p("ffx.iso")), Some(Kind::Ps2));
    }

    #[test]
    fn every_check_runs_so_a_double_match_shows() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("both.iso");
        // A PS2 volume that also carries the GameCube magic.
        let mut both = iso_image("PLAYSTATION", Some(PS2_CNF));
        both[0x1C..0x20].copy_from_slice(&GC_MAGIC);
        fs::write(&p, both).unwrap();
        assert_eq!(probe_all(&p), [Kind::GameCube, Kind::Ps2]);

        let fruit = |id: &str, system: &str| {
            let mut f = crate::library::tests::fruit(id, &[".iso"]);
            f.system = system.into();
            f
        };
        let (pom, mango) = (fruit("pomegranate", "PS2"), fruit("mango", "GameCube"));
        // Both match: the lowest-numbered, logged once.
        assert_eq!(pick(&p, &[&pom, &mango], &probe_all(&p)).id, "pomegranate");
        assert!(DOUBLE.lock().unwrap().contains(&p));
        // One match: that one, whatever the order; none: the first.
        assert_eq!(pick(&p, &[&pom, &mango], &[Kind::GameCube]).id, "mango");
        assert_eq!(pick(&p, &[&mango, &pom], &[Kind::Ps2]).id, "pomegranate");
        assert_eq!(pick(&p, &[&mango, &pom], &[]).id, "mango");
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
        // An audio track first (a mixed-mode sheet): the data track is probed.
        fs::write(t.path().join("intro.bin"), [0u8; 4704]).unwrap();
        fs::write(t.path().join("mixed.cue"), "FILE \"intro.bin\" BINARY\n  TRACK 01 AUDIO\nFILE \"FF7 (Track 1).bin\" BINARY\n  TRACK 02 MODE2/2352\n").unwrap();
        assert_eq!(probe(&t.path().join("mixed.cue")), Some(Kind::Ps1));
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

    /// 16 sectors starting with a Saturn or Dreamcast boot string: cooked
    /// (`head` 0), or a raw mode 1 track from LBA 0 (the string 16 bytes in).
    pub(crate) fn sega_sector(id: &[u8; 16], head: usize) -> Vec<u8> {
        let cooked = sega_cooked(id);
        if head == 0 { cooked } else { raw_track(0, false, &cooked) }
    }

    fn sega_cooked(id: &[u8; 16]) -> Vec<u8> {
        let mut img = vec![0u8; 2048 * 16];
        img[..16].copy_from_slice(id);
        img
    }

    #[test]
    fn probes_saturn_and_dreamcast() {
        let t = tempfile::tempdir().unwrap();
        let p = |n: &str| t.path().join(n);
        let put = |n: &str, d: &[u8]| fs::write(p(n), d).unwrap();
        put("Nights.iso", &sega_sector(b"SEGA SEGASATURN ", 0));
        assert_eq!(probe(&p("Nights.iso")), Some(Kind::Saturn));
        put("Nights (Track 1).bin", &sega_sector(b"SEGA SEGASATURN ", 16));
        put("Nights (Track 2).bin", &[0u8; 4704]);
        put("Nights.cue", b"FILE \"Nights (Track 1).bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\nFILE \"Nights (Track 2).bin\" BINARY\n  TRACK 02 AUDIO\n");
        assert_eq!(probe(&p("Nights.cue")), Some(Kind::Saturn));

        // Redump's Dreamcast cue: a low-density data track, audio, then
        // the high-density track whose first sector is IP.BIN.
        put("SA (Track 1).bin", &iso_image("", None));
        put("SA (Track 2).bin", &[0u8; 4704]);
        put("SA (Track 3).bin", &sega_sector(b"SEGA SEGAKATANA ", 16));
        put(
            "SA.cue",
            b"FILE \"SA (Track 1).bin\" BINARY\n  TRACK 01 MODE1/2352\nFILE \"SA (Track 2).bin\" BINARY\n  TRACK 02 AUDIO\nFILE \"SA (Track 3).bin\" BINARY\n  TRACK 03 MODE1/2352\n",
        );
        assert_eq!(probe(&p("SA.cue")), Some(Kind::Dreamcast));
        put("SA.gdi", b"3\r\n1 0 4 2352 \"SA (Track 1).bin\" 0\r\n2 756 0 2352 \"SA (Track 2).bin\" 0\r\n3 45000 4 2352 \"SA (Track 3).bin\" 0\r\n");
        assert_eq!(probe(&p("SA.gdi")), Some(Kind::Dreamcast));
        put("track03.iso", &sega_sector(b"SEGA SEGAKATANA ", 0));
        put("cooked.gdi", b"3\n1 0 4 2048 track01.iso 0\n2 600 0 2352 track02.raw 0\n3 45000 4 2048 track03.iso 0\n");
        assert_eq!(probe(&p("cooked.gdi")), Some(Kind::Dreamcast));

        // A Saturn header in track 3, behind a data track 1 that says
        // nothing, is not a Dreamcast; nor is a gdi with no track 3.
        put("Other (Track 3).bin", &sega_sector(b"SEGA SEGASATURN ", 16));
        put("Other.cue", b"FILE \"SA (Track 1).bin\" BINARY\n  TRACK 01 MODE1/2352\nFILE \"Other (Track 3).bin\" BINARY\n  TRACK 03 MODE1/2352\n");
        assert_eq!(probe(&p("Other.cue")), None);
        put("short.gdi", b"1\n1 0 4 2352 \"SA (Track 3).bin\" 0\n");
        assert_eq!(probe(&p("short.gdi")), None);
    }

    /// A CHD v5 with no compressors (an uncompressed map) holding `data`
    /// in `hunk`-byte hunks, and one metadata entry `meta` tagged `tag`.
    pub(crate) fn chd_image(data: &[u8], hunk: u32, unit: u32, meta_tag: &[u8; 4], meta: &[u8]) -> Vec<u8> {
        chd_with(data, hunk, unit, &[(meta_tag, meta)])
    }

    /// `chd_image` with several metadata entries, chained in order (one a
    /// track, as chdman writes them). Hunks that are all zeros share one
    /// stored copy, so a GD-ROM's 45000-frame gap costs one hunk.
    pub(crate) fn chd_with(data: &[u8], hunk: u32, unit: u32, metas: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let hs = hunk as usize;
        let chunks: Vec<Vec<u8>> = data.chunks(hs).map(|c| {
            let mut c = c.to_vec();
            c.resize(hs, 0);
            c
        }).collect();
        let map_at = 124u64;
        let meta_at = map_at + 4 * chunks.len() as u64;
        let metas_len: u64 = metas.iter().map(|(_, m)| 16 + m.len() as u64).sum();
        let data_at = (meta_at + metas_len).div_ceil(hunk as u64) * hunk as u64;
        let mut f = vec![0u8; 124];
        f[..8].copy_from_slice(b"MComprHD");
        f[8..12].copy_from_slice(&124u32.to_be_bytes());
        f[12..16].copy_from_slice(&5u32.to_be_bytes());
        f[32..40].copy_from_slice(&(data.len() as u64).to_be_bytes());
        f[40..48].copy_from_slice(&map_at.to_be_bytes());
        f[48..56].copy_from_slice(&meta_at.to_be_bytes());
        f[56..60].copy_from_slice(&hunk.to_be_bytes());
        f[60..64].copy_from_slice(&unit.to_be_bytes());
        // Stored hunks: a shared zero hunk first if any hunk is all zeros,
        // then every other hunk in order.
        let zero = chunks.iter().any(|c| c.iter().all(|&b| b == 0));
        let first = data_at / hunk as u64;
        let mut next = first + zero as u64;
        let mut stored = Vec::new();
        for c in &chunks {
            let at = if c.iter().all(|&b| b == 0) {
                first
            } else {
                stored.extend_from_slice(c);
                next += 1;
                next - 1
            };
            f.extend_from_slice(&(at as u32).to_be_bytes());
        }
        let mut at = meta_at;
        for (i, (tag, meta)) in metas.iter().enumerate() {
            at += 16 + meta.len() as u64;
            f.extend_from_slice(*tag);
            f.extend_from_slice(&(meta.len() as u32).to_be_bytes());
            f.extend_from_slice(&if i + 1 < metas.len() { at } else { 0 }.to_be_bytes());
            f.extend_from_slice(meta);
        }
        f.resize(data_at as usize, 0);
        if zero {
            f.resize(f.len() + hs, 0);
        }
        f.extend_from_slice(&stored);
        f
    }

    /// Raw 2352-byte sectors as CD frames: 96 subcode bytes after each.
    fn frames(raw: &[u8]) -> Vec<u8> {
        raw.chunks(2352).flat_map(|s| s.iter().copied().chain([0u8; 96])).collect()
    }

    const CHT2: &[u8] = b"TRACK:1 TYPE:MODE2_RAW SUBTYPE:NONE FRAMES:20 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE POSTGAP:0\0";

    #[test]
    fn probes_chds() {
        let t = tempfile::tempdir().unwrap();
        let p = |n: &str| t.path().join(n);
        let put = |n: &str, d: &[u8]| {
            fs::write(p(n), d).unwrap();
            probe(&p(n))
        };
        let cd = |raw: &[u8], meta: &[u8]| chd_image(&frames(raw), 2448 * 8, 2448, b"CHT2", meta);
        assert_eq!(put("ff7.chd", &cd(&raw_image(24, "PLAYSTATION", Some(PS1_CNF)), CHT2)), Some(Kind::Ps1));
        assert_eq!(put("ico-cd.chd", &cd(&raw_image(24, "PLAYSTATION", Some(PS2_CNF)), CHT2)), Some(Kind::Ps2));
        let mode1 = String::from_utf8(CHT2.to_vec()).unwrap().replace("MODE2_RAW", "MODE1_RAW");
        assert_eq!(put("nights.chd", &cd(&sega_sector(b"SEGA SEGASATURN ", 16), mode1.as_bytes())), Some(Kind::Saturn));
        // A cooked track keeps 2048 bytes at the start of each frame.
        let cooked: Vec<u8> = iso_image("PLAYSTATION", Some(PS1_CNF)).chunks(2048).flat_map(|s| s.iter().copied().chain([0u8; 400])).collect();
        let cooked_meta = String::from_utf8(CHT2.to_vec()).unwrap().replace("MODE2_RAW", "MODE1");
        assert_eq!(put("cooked.chd", &chd_image(&cooked, 2448 * 8, 2448, b"CHT2", cooked_meta.as_bytes())), Some(Kind::Ps1));
        let dvd = |img: &[u8]| chd_image(img, 4096, 2048, b"DVD ", b"\0");
        assert_eq!(put("ffx.chd", &dvd(&iso_image("PLAYSTATION", Some(PS2_CNF)))), Some(Kind::Ps2));
        assert_eq!(put("lumines.chd", &dvd(&iso_image("PSP GAME", None))), Some(Kind::Psp));
        // GD-ROM metadata alone: no hunk is read (these hunks hold nothing).
        let gd = b"TRACK:1 TYPE:MODE1 SUBTYPE:NONE FRAMES:300 PAD:0 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE POSTGAP:0\0";
        assert_eq!(put("sa.chd", &chd_image(&[0u8; 2448 * 8], 2448 * 8, 2448, b"CHGD", gd)), Some(Kind::Dreamcast));
        // A hard disk image, a disc that says nothing.
        assert_eq!(put("hdd.chd", &chd_image(&[0u8; 4096], 4096, 512, b"GDDD", b"CYLS:1,HEADS:1,SECS:8,BPS:512\0")), None);
        assert_eq!(put("blank.chd", &dvd(&[0u8; 40960])), None);
    }

    #[test]
    fn corrupt_chds_are_unknown() {
        let t = tempfile::tempdir().unwrap();
        let p = |n: &str| t.path().join(n);
        let put = |n: &str, d: &[u8]| {
            fs::write(p(n), d).unwrap();
            probe(&p(n))
        };
        let good = chd_image(&iso_image("PSP GAME", None), 4096, 2048, b"DVD ", b"\0");
        assert_eq!(put("good.chd", &good), Some(Kind::Psp));
        assert_eq!(put("magic.chd", b"MComprHD"), None);
        assert_eq!(put("empty.chd", b""), None);
        assert_eq!(put("header.chd", &good[..100]), None);
        // Cut off in the map, in the metadata, and in the data.
        assert_eq!(put("map.chd", &good[..130]), None);
        assert_eq!(put("meta.chd", &good[..124 + 4 * 10 + 8]), None);
        // Cut off in the first stored hunk: the volume descriptor's is gone.
        let data_at = (124 + 4 * 10 + 16 + 1usize).div_ceil(4096) * 4096;
        assert_eq!(put("data.chd", &good[..data_at + 100]), None);
        // Garbage everywhere after a valid header.
        let mut junk = good.clone();
        for (i, b) in junk.iter_mut().enumerate().skip(124) {
            *b = (i * 7919 % 251) as u8;
        }
        assert_eq!(put("junk.chd", &junk), None);
        // A compressed map with a garbage header and table.
        let mut comp = good.clone();
        comp[16..20].copy_from_slice(b"zlib");
        assert_eq!(put("comp.chd", &comp), None);
        // Sizes past the limits are refused before the crate sees them.
        let mut big = good.clone();
        big[32..40].copy_from_slice(&(1u64 << 40).to_be_bytes());
        assert_eq!(put("hunks.chd", &big), None);
        let mut huge = good.clone();
        huge[56..60].copy_from_slice(&(64u32 << 20).to_be_bytes());
        assert_eq!(put("hunk.chd", &huge), None);
        let mut map = good.clone();
        map[16..20].copy_from_slice(b"zlib");
        let at = be64(&map, 40) as usize;
        map[at..at + 4].copy_from_slice(&(MAP_LIMIT as u32).to_be_bytes());
        assert_eq!(put("bigmap.chd", &map), None);
        let mut v9 = good;
        v9[12..16].copy_from_slice(&9u32.to_be_bytes());
        assert_eq!(put("v9.chd", &v9), None);
    }

    /// The shared disc-probe test files, kept in fruit-basket's
    /// `testdata/disc-probe/` for the launcher, the apps and each fruit's
    /// probe: (file, the `system`s a probe must find, comma-separated, or
    /// `none`). All synthetic: headers built here, no bytes from any disc.
    pub(crate) fn shared_fixtures() -> Vec<(&'static str, Vec<u8>, &'static str)> {
        const SATURN: &[u8; 16] = b"SEGA SEGASATURN ";
        const KATANA: &[u8; 16] = b"SEGA SEGAKATANA ";
        let zip = |name: &str, data: &[u8], method| {
            let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
            // A fixed "made by" host and permissions (the writer would use
            // the building OS's), so the bytes are the same everywhere.
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(method)
                .system(zip::System::Unix)
                .unix_permissions(0o644);
            w.start_file(name, opts).unwrap();
            w.write_all(data).unwrap();
            w.finish().unwrap().into_inner()
        };
        let dvd = |img: &[u8]| chd_image(img, 4096, 2048, b"DVD ", b"\0");
        let silence = |sectors: usize| vec![0u8; 2352 * sectors];
        // A CD CHD as chdman makes one from a cue: every track's frames (2352
        // bytes and 96 of subcode), in 8-frame hunks, one CHT2 entry a track.
        let cd = |tracks: &[(&[u8], &str)]| {
            let data: Vec<u8> = tracks.iter().flat_map(|(raw, _)| frames(raw)).collect();
            let metas: Vec<Vec<u8>> = tracks.iter().map(|(_, m)| format!("{m}\0").into_bytes()).collect();
            let metas: Vec<(&[u8; 4], &[u8])> = metas.iter().map(|m| (b"CHT2", m.as_slice())).collect();
            chd_with(&data, 2448 * 8, 2448, &metas)
        };
        // PS1: a data track, then an audio track with its 2 s pregap
        // (INDEX 00 00:00:00, INDEX 01 00:02:00) at the start of its file.
        let ps1 = raw_image(24, "PLAYSTATION", Some(PS1_CNF));
        let ps1_audio = silence(152);
        // Audio first, then a data track whose file starts with its pregap.
        let mut late_data = raw_track(2, true, &vec![0u8; 2048 * 150]);
        late_data.extend(raw_track(152, true, &iso_image("PLAYSTATION", Some(PS1_CNF))));
        // Dreamcast (Redump): a single-density data track and an audio
        // track, then the high-density area from LBA 45000, whose first
        // sector is IP.BIN.
        let dc1 = raw_track(0, false, &iso_image("", None));
        let dc2 = silence(152);
        let dc3 = raw_track(45000, false, &sega_cooked(KATANA));
        // The GD CHD (chdman): track 2 runs to frame 45000 with padding.
        let mut gd = frames(&dc1);
        gd.extend(vec![0u8; 2448 * 44980]);
        gd.extend(frames(&dc3));
        let gd_tracks = [
            "TRACK:1 TYPE:MODE1_RAW SUBTYPE:NONE FRAMES:20 PAD:0 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE POSTGAP:0\0",
            "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:44980 PAD:44978 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE POSTGAP:0\0",
            "TRACK:3 TYPE:MODE1_RAW SUBTYPE:NONE FRAMES:16 PAD:0 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE POSTGAP:0\0",
        ];
        let gd_metas: Vec<(&[u8; 4], &[u8])> = gd_tracks.iter().map(|m| (b"CHGD", m.as_bytes())).collect();
        let gd = chd_with(&gd, 2448 * 8, 2448, &gd_metas);
        let mut both = iso_image("PLAYSTATION", Some(PS2_CNF));
        both[0x1C..0x20].copy_from_slice(&GC_MAGIC);
        let mut hunk_cap = dvd(&iso_image("PSP GAME", None));
        hunk_cap[32..40].copy_from_slice(&(1u64 << 40).to_be_bytes());
        use zip::CompressionMethod::{Deflated, Stored};
        vec![
            ("gamecube.iso", gc_image(), "GameCube"),
            ("gamecube.ciso", ciso(true), "GameCube"),
            ("gamecube-stored.zip", zip("Game (USA).iso", &gc_image(), Stored), "GameCube"),
            ("ps2.iso", iso_image("PLAYSTATION", Some(PS2_CNF)), "PS2"),
            ("ps2-cd.bin", raw_image(24, "PLAYSTATION", Some(PS2_CNF)), "PS2"),
            ("ps2-dvd.chd", dvd(&iso_image("PLAYSTATION", Some(PS2_CNF))), "PS2"),
            ("ps1.iso", iso_image("PLAYSTATION", Some(PS1_CNF)), "PS1"),
            ("ps1-psx-exe.iso", psx_exe_image(), "PS1"),
            ("ps1-track1.bin", ps1.clone(), "PS1"),
            ("ps1-track2.bin", ps1_audio.clone(), "none"),
            ("ps1.cue", b"FILE \"ps1-track1.bin\" BINARY\r\n  TRACK 01 MODE2/2352\r\n    INDEX 01 00:00:00\r\nFILE \"ps1-track2.bin\" BINARY\r\n  TRACK 02 AUDIO\r\n    INDEX 00 00:00:00\r\n    INDEX 01 00:02:00\r\n".to_vec(), "PS1"),
            ("ps1-audio-first-track1.bin", silence(2), "none"),
            // Its pregap comes first, so the file alone is nothing: only the
            // sheet's INDEX 01 finds the volume.
            ("ps1-audio-first-track2.bin", late_data, "none"),
            ("ps1-audio-first.cue", b"FILE \"ps1-audio-first-track1.bin\" BINARY\r\n  TRACK 01 AUDIO\r\n    INDEX 01 00:00:00\r\nFILE \"ps1-audio-first-track2.bin\" BINARY\r\n  TRACK 02 MODE2/2352\r\n    INDEX 00 00:00:00\r\n    INDEX 01 00:02:00\r\n".to_vec(), "PS1"),
            ("ps1-cd.chd", cd(&[
                (&ps1, "TRACK:1 TYPE:MODE2_RAW SUBTYPE:NONE FRAMES:20 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE POSTGAP:0"),
                (&ps1_audio, "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:152 PREGAP:150 PGTYPE:VAUDIO PGSUB:NONE POSTGAP:0"),
            ]), "PS1"),
            ("ps1-deflated.zip", zip("Game (USA).bin", &ps1, Deflated), "PS1"),
            ("psp.iso", iso_image("PSP GAME", None), "PSP"),
            ("psp-dvd.chd", dvd(&iso_image("PSP GAME", None)), "PSP"),
            ("saturn.iso", sega_sector(SATURN, 0), "Saturn"),
            ("saturn-track1.bin", sega_sector(SATURN, 16), "Saturn"),
            ("saturn.cue", b"FILE \"saturn-track1.bin\" BINARY\r\n  TRACK 01 MODE1/2352\r\n    INDEX 01 00:00:00\r\n".to_vec(), "Saturn"),
            ("saturn-cd.chd", cd(&[(&sega_sector(SATURN, 16), "TRACK:1 TYPE:MODE1_RAW SUBTYPE:NONE FRAMES:16 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE POSTGAP:0")]), "Saturn"),
            ("dreamcast (Track 1).bin", dc1, "none"),
            ("dreamcast (Track 2).bin", dc2, "none"),
            ("dreamcast (Track 3).bin", dc3, "Dreamcast"),
            ("dreamcast.cue", b"REM SINGLE-DENSITY AREA\r\nFILE \"dreamcast (Track 1).bin\" BINARY\r\n  TRACK 01 MODE1/2352\r\n    INDEX 01 00:00:00\r\nFILE \"dreamcast (Track 2).bin\" BINARY\r\n  TRACK 02 AUDIO\r\n    INDEX 00 00:00:00\r\n    INDEX 01 00:02:00\r\nREM HIGH-DENSITY AREA\r\nFILE \"dreamcast (Track 3).bin\" BINARY\r\n  TRACK 03 MODE1/2352\r\n    INDEX 01 00:00:00\r\n".to_vec(), "Dreamcast"),
            // A GDI's audio track starts at INDEX 01 (LBA 20 + 150), without
            // the pregap, so it has its own file.
            ("dreamcast-track02.raw", silence(2), "none"),
            ("dreamcast.gdi", b"3\r\n1 0 4 2352 \"dreamcast (Track 1).bin\" 0\r\n2 170 0 2352 dreamcast-track02.raw 0\r\n3 45000 4 2352 \"dreamcast (Track 3).bin\" 0\r\n".to_vec(), "Dreamcast"),
            ("dreamcast-gd.chd", gd, "Dreamcast"),
            ("none-data.iso", iso_image("WIN32", None), "none"),
            ("none-blank.iso", vec![0u8; 40960], "none"),
            // Read errors: a CHD cut off inside its map, and one whose header
            // claims more hunks than HUNK_COUNT_LIMIT (2^40 bytes of data).
            ("error-truncated.chd", dvd(&iso_image("PSP GAME", None))[..130].to_vec(), "read-error"),
            ("error-hunk-cap.chd", hunk_cap, "read-error"),
            ("double-gamecube-ps2.iso", both, "GameCube,PS2"),
        ]
    }

    fn shared_manifest(fx: &[(&str, Vec<u8>, &str)]) -> String {
        let mut m = String::from(
            "# file\tthe systems a probe must find (the feed's `system`), comma-separated; none; or read-error\n",
        );
        for (name, _, want) in fx {
            m += &format!("{name}\t{want}\n");
        }
        m
    }

    fn found_systems(path: &Path) -> String {
        let mut found: Vec<&str> = probe_all(path).iter().map(|k| k.system()).collect();
        found.sort();
        if found.is_empty() { "none".into() } else { found.join(",") }
    }

    const SHARED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/disc-probe");

    /// Every shared file probes as its MANIFEST line says.
    #[test]
    fn shared_fixtures_probe_as_listed() {
        let dir = Path::new(SHARED);
        let manifest = fs::read_to_string(dir.join("MANIFEST.tsv")).unwrap();
        let mut n = 0;
        for line in manifest.lines().filter(|l| !l.starts_with('#')) {
            let (name, want) = line.split_once('\t').unwrap();
            // The launcher can't report a read error yet: until the UI
            // milestone (refused / pending / error states) it counts as none.
            let want = if want == "read-error" { "none" } else { want };
            let mut want: Vec<&str> = want.split(',').collect();
            want.sort();
            assert_eq!(found_systems(&dir.join(name)), want.join(","), "{name}");
            n += 1;
        }
        assert_eq!(n, shared_fixtures().len());
    }

    /// The copy here is byte for byte what the builders above make, so the
    /// shared set and the launcher's own tests can't drift apart.
    #[test]
    fn shared_fixtures_are_what_the_builders_make() {
        let fx = shared_fixtures();
        let dir = Path::new(SHARED);
        for (name, bytes, _) in &fx {
            assert!(fs::read(dir.join(name)).unwrap() == *bytes, "{name} differs from its builder");
        }
        assert_eq!(fs::read_to_string(dir.join("MANIFEST.tsv")).unwrap(), shared_manifest(&fx));
    }

    /// Write the shared set (and MANIFEST.tsv) to `DISC_PROBE_OUT`:
    /// `DISC_PROBE_OUT=dir cargo test write_shared_fixtures -- --ignored`.
    #[test]
    #[ignore]
    fn write_shared_fixtures() {
        let out = PathBuf::from(std::env::var_os("DISC_PROBE_OUT").expect("DISC_PROBE_OUT"));
        fs::create_dir_all(&out).unwrap();
        let fx = shared_fixtures();
        for (name, bytes, _) in &fx {
            fs::write(out.join(name), bytes).unwrap();
        }
        fs::write(out.join("MANIFEST.tsv"), shared_manifest(&fx)).unwrap();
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
        let (got, late) = kinds(vec![p.clone(), t.path().join("none.iso")]);
        assert!(late.is_none(), "all answered in time");
        assert_eq!(got[&p], [Kind::GameCube]);
        assert!(got[&t.path().join("none.iso")].is_empty());
        // Same size and mtime: the cached answer, even though the bytes changed.
        let mtime = fs::metadata(&p).unwrap().modified().unwrap();
        let mut ps1 = gc_image();
        ps1[0x1C] = 0;
        fs::write(&p, &ps1).unwrap();
        fs::File::options().write(true).open(&p).unwrap().set_modified(mtime).unwrap();
        assert_eq!(kinds(vec![p.clone()]).0[&p], [Kind::GameCube]);
        // A different size: probed again.
        fs::write(&p, iso_image("PLAYSTATION", Some(PS1_CNF))).unwrap();
        assert_eq!(kinds(vec![p.clone()]).0[&p], [Kind::Ps1]);
    }

    #[test]
    fn a_scan_that_stops_waiting_gets_a_late() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("late.iso");
        fs::write(&p, gc_image()).unwrap();
        TEST_WAIT.with(|w| w.set(Some(Duration::ZERO)));
        let (got, late) = kinds(vec![p.clone()]);
        TEST_WAIT.with(|w| w.set(None));
        assert!(got.is_empty());
        let late = late.expect("a late for the unanswered path");
        let start = Instant::now();
        while !late.drained() {
            assert!(start.elapsed() < Duration::from_secs(10), "never drained");
            thread::sleep(Duration::from_millis(5));
        }
        // The thread filled the cache: the next scan has the answer at once.
        let (got, late) = kinds(vec![p.clone()]);
        assert_eq!(got[&p], [Kind::GameCube]);
        assert!(late.is_none());
    }
}
