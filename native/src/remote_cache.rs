//! Files from other machines, downloaded whole while they play and kept for the next time.
//!
//! Playing used to fetch a file 512KB at a time, each piece asked for at the moment the decoder
//! reached it, with three seconds of audio between a slow answer and a gap in the sound - and a
//! failed request ended the track. This is how players that stream for a living do it instead: a
//! download runs ahead on a thread of its own, as fast as the network allows, into a file on this
//! machine, and the player only ever reads that file. A dropped connection is retried from the
//! last byte that arrived; the player hears nothing of it unless it catches the download up.
//!
//! The download asks for 4MB segments back to back (as HLS and DASH players fetch theirs) rather
//! than one endless request. The HTTP client has no idle timeout, so a connection that silently
//! died would hold an endless request for ever; a segment that stalls times out and is asked
//! again from where it stopped.
//!
//! A finished file is kept under a name derived from its device, library, path, size and
//! modified time, so a file changed over there is never played from an old copy. The cache keeps
//! `CAP` bytes and lets the least recently played go first.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use crate::remote::RemoteRoot;

/// What the cache keeps before the least recently played files go.
pub const CAP: u64 = 2 * 1024 * 1024 * 1024;
/// Each request of a download.
const SEGMENT: u64 = 4 * 1024 * 1024;
/// How long a segment may take: long enough for 4MB on a slow link, short enough that a dead
/// connection is noticed. Whatever arrived before it ran out is kept.
const SEGMENT_TIMEOUT: Duration = Duration::from_secs(45);
/// How long a download keeps trying after the last byte arrived.
const PATIENCE: Duration = Duration::from_secs(30);
/// A read this far past where the download is starts a new segment there; nearer, the running
/// download gets there first.
const JUMP: u64 = 2 * 1024 * 1024;

static DIR: RwLock<Option<PathBuf>> = RwLock::new(None);
/// Each listed file's size and modified time, by its name in the device scheme: what a cached
/// copy is checked against before it is played.
static KNOWN: LazyLock<RwLock<HashMap<String, (u64, f64)>>> = LazyLock::new(|| RwLock::new(HashMap::new()));
/// Downloads running now, by cache key, so the player, the waveform and the next-track download
/// of one file share one.
static ACTIVE: LazyLock<Mutex<HashMap<String, Weak<Shared>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Where the cache lives; what a crash left half-written is cleared away.
pub fn set_dir(dir: PathBuf) {
    if std::fs::create_dir_all(&dir).is_ok() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.path().extension().is_some_and(|e| e == "part") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    if let Ok(mut held) = DIR.write() {
        *held = Some(dir);
    }
}

fn dir() -> Option<PathBuf> {
    DIR.read().ok()?.clone()
}

/// A file's size and modified time as its machine listed it.
pub fn note(path: &str, size: i64, mtime: f64) {
    if let Ok(mut known) = KNOWN.write() {
        known.insert(path.to_string(), (size.max(0) as u64, mtime));
    }
}

fn known(path: &str) -> Option<(u64, f64)> {
    KNOWN.read().ok()?.get(path).copied()
}

fn key(path: &str, size: u64) -> String {
    use sha1::{Digest, Sha1};
    let mtime = known(path).map_or(0.0, |k| k.1);
    Sha1::digest(format!("{path}\n{size}\n{mtime}").as_bytes()).iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// The finished copy of a file from another machine, if this machine has one that matches it.
pub fn cached(path: &str) -> Option<PathBuf> {
    let (size, _) = known(path)?;
    let done = dir()?.join(key(path, size));
    done.metadata().ok().filter(|m| m.len() == size).map(|_| done)
}

/// Marks a cached file as just played, which is what the least-recently-played order reads.
fn touch(path: &Path) {
    if let Ok(file) = OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// What the cache holds now, in bytes.
pub fn usage() -> u64 {
    let Some(dir) = dir() else { return 0 };
    std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum()
}

/// Everything the cache holds that is not being played, gone. Answers the bytes freed.
pub fn clear() -> u64 {
    let Some(dir) = dir() else { return 0 };
    let mut freed = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
        // A file being played or written is open, and Windows will not delete it: it stays.
        if std::fs::remove_file(entry.path()).is_ok() {
            freed += len;
        }
    }
    freed
}

/// The least recently played files out until the cache is under `CAP`; `keep` stays.
fn evict(dir: &Path, keep: &Path) {
    let mut files: Vec<(SystemTime, u64, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            m.is_file().then(|| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort_by_key(|f| f.0);
    for (_, len, path) in files {
        if total <= CAP {
            break;
        }
        if path != keep && path.extension().is_none_or(|e| e != "part") && std::fs::remove_file(&path).is_ok() {
            total -= len;
        }
    }
}

/* ------------------------------------------------------------------ a download */

struct Shared {
    state: Mutex<State>,
    ready: Condvar,
    total: u64,
    part: PathBuf,
    done: PathBuf,
    key: String,
}

#[derive(Default)]
struct State {
    /// What has arrived, as sorted, merged, half-open ranges.
    have: Vec<(u64, u64)>,
    /// Where a reader is waiting for bytes.
    want: Option<u64>,
    failed: Option<String>,
    complete: bool,
}

impl State {
    /// The end of the arrived range holding `at`.
    fn covered(&self, at: u64) -> Option<u64> {
        self.have.iter().find(|(a, b)| *a <= at && at < *b).map(|r| r.1)
    }

    fn add(&mut self, from: u64, to: u64) {
        if to <= from {
            return;
        }
        self.have.push((from, to));
        self.have.sort_by_key(|r| r.0);
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.have.len());
        for (a, b) in self.have.drain(..) {
            match merged.last_mut() {
                Some(last) if a <= last.1 => last.1 = last.1.max(b),
                _ => merged.push((a, b)),
            }
        }
        self.have = merged;
    }

    /// The first byte still missing at or after `from`, else from the start.
    fn next_missing(&self, from: u64, total: u64) -> Option<u64> {
        for start in [from, 0] {
            let mut at = start;
            while let Some(end) = self.covered(at) {
                at = end;
            }
            if at < total {
                return Some(at);
            }
        }
        None
    }

    /// Where the next arrived range after `at` begins: a segment stops short of it.
    fn next_have(&self, at: u64) -> Option<u64> {
        self.have.iter().map(|r| r.0).find(|&a| a > at)
    }
}

fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.state.lock().unwrap_or_else(|e| e.into_inner())
}

fn agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_recv_response(Some(Duration::from_secs(10)))
            .timeout_recv_body(Some(SEGMENT_TIMEOUT))
            .http_status_as_error(false)
            .build(),
    )
}

/// One segment's request: its status, the file's whole length if it said, and the body.
fn request(agent: &ureq::Agent, url: &str, from: u64, to: u64) -> Result<(u16, Option<u64>, ureq::BodyReader<'static>), String> {
    let response = agent.get(url).header("Range", &format!("bytes={from}-{to}")).call().map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let total = response.headers().get("content-range").and_then(|v| v.to_str().ok()).and_then(|v| v.rsplit('/').next()).and_then(|n| n.parse::<u64>().ok());
    let length = response.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|n| n.parse::<u64>().ok());
    Ok((status, total.or(if status == 200 { length } else { None }), response.into_body().into_reader()))
}

/// The download of `path`, running or started now. Starting asks for the first segment here,
/// so a machine that is not answering is said at once rather than heard as silence.
fn download(root: &RemoteRoot, within: &str, path: &str) -> std::io::Result<Arc<Shared>> {
    let dir = dir().ok_or_else(|| std::io::Error::other("no cache folder"))?;
    if let Some(shared) = known(path).and_then(|(size, _)| running(&key(path, size))) {
        return Ok(shared);
    }
    let url = root.url("/file", within, None);
    let agent = agent();
    // A blip at the moment of pressing play is not worth an error: asked a few times quickly.
    let mut attempt = 0;
    let (status, total, body) = loop {
        match request(&agent, &url, 0, SEGMENT - 1) {
            Ok(answer) if answer.0 == 206 || answer.0 == 200 => break answer,
            Ok((404, ..)) => return Err(std::io::Error::new(std::io::ErrorKind::NotFound, format!("not on {} any more", root.device_name))),
            Ok((status, ..)) if attempt >= 2 => return Err(std::io::Error::other(format!("{} answered {status}", root.device_name))),
            Err(e) if attempt >= 2 => return Err(std::io::Error::other(format!("{} is not answering ({e})", root.device_name))),
            _ => {}
        }
        attempt += 1;
        std::thread::sleep(Duration::from_millis(300 * attempt));
    };
    let total = total.ok_or_else(|| std::io::Error::other("no length in the answer"))?;
    let key = key(path, total);
    if let Some(shared) = running(&key) {
        return Ok(shared);
    }
    let part = dir.join(format!("{key}.part"));
    let done = dir.join(&key);
    let file = OpenOptions::new().create(true).truncate(true).write(true).open(&part)?;
    file.set_len(total)?;
    let shared = Arc::new(Shared { state: Mutex::new(State::default()), ready: Condvar::new(), total, part, done, key: key.clone() });
    if let Ok(mut active) = ACTIVE.lock() {
        active.retain(|_, w| w.strong_count() > 0);
        active.insert(key, Arc::downgrade(&shared));
    }
    let worker = shared.clone();
    let first: Box<dyn Read + Send> = Box::new(body);
    // A server that ignored the range sent the whole file from its start.
    let _ = status;
    std::thread::Builder::new().name("remote-download".into()).spawn(move || fetch(worker, url, file, first)).map_err(std::io::Error::other)?;
    Ok(shared)
}

fn running(key: &str) -> Option<Arc<Shared>> {
    ACTIVE.lock().ok()?.get(key)?.upgrade()
}

/// The download thread: the first segment's body, then segment after segment from wherever the
/// reader needs bytes, until the file is whole, nobody wants it, or the machine has not answered
/// for `PATIENCE`.
fn fetch(shared: Arc<Shared>, url: String, mut file: File, first: Box<dyn Read + Send>) {
    let total = shared.total;
    let agent = agent();
    let mut pending: Option<(u64, Box<dyn Read + Send>)> = Some((0, first));
    let mut position = 0u64;
    let mut last_progress = Instant::now();
    let mut delay = Duration::from_millis(250);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        // Nobody holds it but this thread: the track was left before it arrived.
        if Arc::strong_count(&shared) == 1 && !lock(&shared).complete {
            let _ = std::fs::remove_file(&shared.part);
            return;
        }
        let (from, body) = match pending.take() {
            Some(started) => started,
            None => {
                let next = {
                    let state = lock(&shared);
                    let wanted = state.want.filter(|&w| state.covered(w).is_none() && (w < position || w > position + JUMP));
                    state.next_missing(wanted.unwrap_or(position), total).map(|at| (at, state.next_have(at)))
                };
                let Some((at, stop)) = next else {
                    finish(&shared, file);
                    return;
                };
                let to = (at + SEGMENT).min(stop.unwrap_or(total)).min(total) - 1;
                match request(&agent, &url, at, to) {
                    Ok((206, Some(t), body)) if t == total => (at, Box::new(body) as Box<dyn Read + Send>),
                    Ok((200, _, body)) => (0, Box::new(body) as Box<dyn Read + Send>),
                    Ok((206, Some(_), _)) => return fail(&shared, "The file changed on the other machine while it was playing."),
                    Ok((404, ..)) => return fail(&shared, "The file is no longer on the other machine."),
                    other => {
                        if last_progress.elapsed() > PATIENCE {
                            let reason = match other {
                                Ok((status, ..)) => format!("answered {status}"),
                                Err(e) => e,
                            };
                            return fail(&shared, &format!("The other machine stopped answering ({reason})."));
                        }
                        std::thread::sleep(delay);
                        delay = (delay * 2).min(Duration::from_secs(4));
                        continue;
                    }
                }
            }
        };
        // The segment's bytes, written where they belong as they arrive.
        let mut body = body;
        position = from;
        if file.seek(SeekFrom::Start(from)).is_err() {
            return fail(&shared, "The cache could not be written.");
        }
        loop {
            match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let n = n.min((total - position) as usize);
                    if n == 0 || file.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    let mut state = lock(&shared);
                    state.add(position, position + n as u64);
                    position += n as u64;
                    last_progress = Instant::now();
                    delay = Duration::from_millis(250);
                    shared.ready.notify_all();
                    // A reader waiting somewhere this segment will not reach soon: go there.
                    let jump = state.want.is_some_and(|w| state.covered(w).is_none() && (w < position || w > position + JUMP));
                    // Or what follows has arrived already (an earlier jump filled it).
                    let met = state.covered(position).is_some();
                    drop(state);
                    if jump || met || Arc::strong_count(&shared) == 1 {
                        break;
                    }
                }
                // Dropped mid-segment: what arrived is kept, and the next pass asks from there.
                Err(_) => break,
            }
        }
    }
}

fn fail(shared: &Shared, reason: &str) {
    let mut state = lock(shared);
    state.failed = Some(reason.to_string());
    shared.ready.notify_all();
    drop(state);
    let _ = std::fs::remove_file(&shared.part);
}

/// The whole file arrived: renamed into the cache under its key, and the cache trimmed.
fn finish(shared: &Shared, file: File) {
    let _ = file.sync_all();
    drop(file);
    let renamed = std::fs::rename(&shared.part, &shared.done).is_ok();
    let mut state = lock(shared);
    state.complete = true;
    shared.ready.notify_all();
    drop(state);
    if renamed {
        if let Some(dir) = shared.done.parent() {
            evict(dir, &shared.done);
        }
    }
    if let Ok(mut active) = ACTIVE.lock() {
        active.remove(&shared.key);
    }
}

/* ------------------------------------------------------------------ reading */

/// The player's side: reads only what has arrived, and waits for the rest.
struct Reader {
    shared: Arc<Shared>,
    file: File,
    pos: u64,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let total = self.shared.total;
        if self.pos >= total || buf.is_empty() {
            return Ok(0);
        }
        let end = {
            let mut state = lock(&self.shared);
            loop {
                if let Some(end) = state.covered(self.pos) {
                    break end;
                }
                if let Some(reason) = &state.failed {
                    return Err(std::io::Error::other(reason.clone()));
                }
                if state.want != Some(self.pos) {
                    state.want = Some(self.pos);
                }
                state = self.shared.ready.wait_timeout(state, Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner()).0;
            }
        };
        let n = buf.len().min((end - self.pos) as usize);
        self.file.seek(SeekFrom::Start(self.pos))?;
        let n = self.file.read(&mut buf[..n])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Reader {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let next = match to {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::End(n) => self.shared.total as i64 + n,
            SeekFrom::Current(n) => self.pos as i64 + n,
        };
        if next < 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

/// A file on another machine to decode, and its length: the cached copy when there is one,
/// else read as it downloads.
pub fn open(root: &RemoteRoot, within: &str, path: &str) -> std::io::Result<(Box<dyn crate::remote::ReadSeek>, u64)> {
    if let Some(done) = cached(path) {
        touch(&done);
        let file = File::open(&done)?;
        let len = file.metadata()?.len();
        return Ok((Box::new(file), len));
    }
    let shared = download(root, within, path)?;
    // Written under `.part` until whole, then renamed: whichever is there now. An open handle
    // follows the rename, so a reader that opened the part keeps reading the same file.
    let file = File::open(&shared.part).or_else(|_| File::open(&shared.done))?;
    let total = shared.total;
    Ok((Box::new(Reader { shared, file, pos: 0 }), total))
}

/* ------------------------------------------------------------------ the next track */

/// The next track's download, kept going for as long as this is held.
pub struct Prefetch {
    hold: Arc<Mutex<Option<Arc<Shared>>>>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Ok(mut hold) = self.hold.lock() {
            hold.take();
        }
    }
}

/// Starts downloading `path` off the window's thread, unless it is cached or not on another
/// machine.
pub fn prefetch(path: &str) -> Option<Prefetch> {
    let (root, within) = crate::remote::root_of(path)?;
    if cached(path).is_some() {
        return None;
    }
    let (hold, cancelled) = (Arc::new(Mutex::new(None)), Arc::new(AtomicBool::new(false)));
    let prefetch = Prefetch { hold: hold.clone(), cancelled: cancelled.clone() };
    let path = path.to_string();
    std::thread::Builder::new()
        .name("remote-prefetch".into())
        .spawn(move || {
            if let Ok(shared) = download(&root, &within, &path) {
                // Dropped while it started: the download is let go with this thread.
                if !cancelled.load(Ordering::Relaxed) {
                    if let Ok(mut slot) = hold.lock() {
                        *slot = Some(shared);
                    }
                }
            }
        })
        .ok()?;
    Some(prefetch)
}

#[cfg(test)]
mod tests {
    use super::State;

    #[test]
    fn ranges_merge_and_gaps_are_found() {
        let mut s = State::default();
        s.add(0, 100);
        s.add(200, 300);
        s.add(100, 150);
        assert_eq!(s.have, vec![(0, 150), (200, 300)]);
        assert_eq!(s.covered(149), Some(150));
        assert_eq!(s.covered(150), None);
        assert_eq!(s.next_missing(0, 400), Some(150));
        assert_eq!(s.next_missing(250, 400), Some(300));
        assert_eq!(s.next_have(150), Some(200));
        s.add(150, 200);
        s.add(300, 400);
        assert_eq!(s.have, vec![(0, 400)]);
        assert_eq!(s.next_missing(0, 400), None);
    }
}
