//! The service log (`Log.cs`): one file, `%ProgramData%\WPods\logs\service.log`, cut when it
//! passes 20 MB. Callers only enqueue and a background thread writes in batches, so logging never
//! slows the radio; it never fails, an unwritable file drops the entries.
//!
//! Lines read `2026-12-15 13:04:05.123 INFO  [area] text` in local time. The `log` crate logger that
//! feeds it lives in `setup.rs`.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileTimeToLocalFileTime};
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};

/// The size at which the file is cut (the C# comment says 500 MB; its code says 20 MB).
pub const MAX_BYTES: u64 = 20 * 1024 * 1024;
/// How long the writer waits after the first entry of a batch.
const WRITE_INTERVAL: Duration = Duration::from_millis(200);
const WRITE_BUFFER: usize = 64 * 1024;

/// `%ProgramData%` (`Environment.SpecialFolder.CommonApplicationData`).
pub fn program_data() -> PathBuf {
    std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
}

/// `%ProgramData%\WPods\logs\service.log`.
pub fn default_path() -> PathBuf { program_data().join("WPods").join("logs").join("service.log") }

struct Entry {
    time: SystemTime,
    level: &'static str,
    area: String,
    text: String,
}

struct Inner {
    path: PathBuf,
    max_bytes: u64,
    queue: Mutex<VecDeque<Entry>>,
    pending: Condvar,
    /// The open file; its lock is the C# `WriteLock`.
    writer: Mutex<Option<BufWriter<File>>>,
}

/// One log file with its background writer thread ("service log", below normal priority).
#[derive(Clone)]
pub struct LogFile {
    inner: Arc<Inner>,
}

impl LogFile {
    pub fn new(path: PathBuf) -> Self { Self::with_limit(path, MAX_BYTES) }

    /// A log cut at `max_bytes` instead of [`MAX_BYTES`].
    pub fn with_limit(path: PathBuf, max_bytes: u64) -> Self {
        let inner = Arc::new(Inner {
            path,
            max_bytes,
            queue: Mutex::new(VecDeque::new()),
            pending: Condvar::new(),
            writer: Mutex::new(None),
        });
        let looped = Arc::clone(&inner);
        // If the thread cannot start, entries are still written by `flush`.
        let _ = thread::Builder::new().name("service log".into()).spawn(move || {
            // SAFETY: the pseudo-handle of this thread.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
            write_loop(&looped);
        });
        Self { inner }
    }

    /// Queues one line; `level` is INFO, WARN or ERROR. Any thread, never blocks on the disk.
    pub fn add(&self, level: &'static str, area: &str, text: &str) {
        let entry = Entry { time: SystemTime::now(), level, area: area.to_owned(), text: text.to_owned() };
        lock(&self.inner.queue).push_back(entry);
        self.inner.pending.notify_one();
    }

    /// Writes everything queued so far. Any thread.
    pub fn flush(&self) {
        let mut writer = lock(&self.inner.writer);
        drain(&self.inner, &mut writer);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> { m.lock().unwrap_or_else(PoisonError::into_inner) }

fn write_loop(inner: &Arc<Inner>) {
    loop {
        {
            let queue = lock(&inner.queue);
            let _queue = inner.pending.wait_while(queue, |q| q.is_empty()).unwrap_or_else(PoisonError::into_inner);
        }
        thread::sleep(WRITE_INTERVAL);
        let mut writer = lock(&inner.writer);
        drain(inner, &mut writer);
    }
}

// Under the writer lock.
fn drain(inner: &Inner, writer: &mut Option<BufWriter<File>>) {
    let entries: Vec<Entry> = lock(&inner.queue).drain(..).collect();
    if entries.is_empty() {
        return;
    }
    let Some(w) = open(inner, writer) else {
        // Locked or not writable: this batch is dropped (retried on the next one).
        return;
    };
    let written = (|| -> io::Result<u64> {
        for e in &entries {
            w.write_all(format_line(&LocalTime::of(e.time), e.level, &e.area, &e.text).as_bytes())?;
        }
        w.flush()?;
        Ok(w.get_ref().metadata()?.len())
    })();
    match written {
        Ok(len) if len > inner.max_bytes => {
            *writer = None;
            // A failed cut leaves the file as it is; it is tried again after the next batch.
            let _ = cut_oldest(&inner.path, inner.max_bytes);
        }
        Ok(_) => {}
        // Disk full or file gone: this batch is dropped, the file reopened next time.
        Err(_) => *writer = None,
    }
}

// Under the writer lock. `None` when the file cannot be opened now.
fn open<'a>(inner: &Inner, writer: &'a mut Option<BufWriter<File>>) -> Option<&'a mut BufWriter<File>> {
    if writer.is_none() {
        let opened = (|| -> io::Result<File> {
            if let Some(dir) = inner.path.parent() {
                fs::create_dir_all(dir)?;
            }
            OpenOptions::new()
                .append(true)
                .create(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .open(&inner.path)
        })();
        // UTF-8 without a byte order mark.
        *writer = opened.ok().map(|f| BufWriter::with_capacity(WRITE_BUFFER, f));
    }
    writer.as_mut()
}

/// Keeps the newest half of `max_bytes`, from a line start, so the cut runs rarely; the file must
/// not be open for writing (`LogFile.CutOldest`).
pub fn cut_oldest(path: &Path, max_bytes: u64) -> io::Result<()> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    {
        let source = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(path)?;
        let len = source.metadata()?.len();
        let mut source = io::BufReader::new(source);
        source.seek(SeekFrom::Start(len.saturating_sub(max_bytes / 2)))?;
        // Start at a line.
        let mut b = [0u8; 1];
        while source.read(&mut b)? == 1 && b[0] != b'\n' {}
        let mut target = OpenOptions::new().write(true).create(true).truncate(true).share_mode(0).open(&temp)?;
        io::copy(&mut source, &mut target)?;
    }
    fs::rename(&temp, path)
}

/// A local wall-clock time, to the millisecond.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub millis: u32,
}

/// 100 ns intervals between 1601-01-01 (FILETIME) and 1970-01-01.
const UNIX_EPOCH_FILETIME: i64 = 116_444_736_000_000_000;

impl LocalTime {
    /// `t` in the machine's time zone.
    pub fn of(t: SystemTime) -> Self {
        let utc = match t.duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_nanos() / 100).unwrap_or(i64::MAX - UNIX_EPOCH_FILETIME),
            Err(e) => -i64::try_from(e.duration().as_nanos() / 100).unwrap_or(0),
        } + UNIX_EPOCH_FILETIME;
        let ft = FILETIME { dwLowDateTime: utc as u32, dwHighDateTime: (utc >> 32) as u32 };
        let mut local = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        // SAFETY: both structures are valid for the call.
        let ticks = if unsafe { FileTimeToLocalFileTime(&ft, &mut local) } != 0 {
            (i64::from(local.dwHighDateTime) << 32) | i64::from(local.dwLowDateTime)
        } else {
            utc
        };
        Self::from_unix_ticks(ticks - UNIX_EPOCH_FILETIME)
    }

    /// From 100 ns ticks since 1970-01-01 (no time zone applied).
    pub fn from_unix_ticks(ticks: i64) -> Self {
        let ms = ticks.div_euclid(10_000);
        let days = ms.div_euclid(86_400_000);
        let in_day = ms.rem_euclid(86_400_000);
        // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = yoe + era * 400 + i64::from(month <= 2);
        Self {
            year,
            month,
            day,
            hour: (in_day / 3_600_000) as u32,
            minute: (in_day / 60_000 % 60) as u32,
            second: (in_day / 1000 % 60) as u32,
            millis: (in_day % 1000) as u32,
        }
    }
}

/// One line as `Log.cs` writes it: `yyyy-MM-dd HH:mm:ss.fff LEVEL [area] text\n`, the level padded
/// to 5 characters.
pub fn format_line(t: &LocalTime, level: &str, area: &str, text: &str) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} {level:<5} [{area}] {text}\n",
        t.year, t.month, t.day, t.hour, t.minute, t.second, t.millis
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wair-service-log-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn line_format_matches_log_cs() {
        let t = LocalTime { year: 2026, month: 3, day: 7, hour: 9, minute: 5, second: 4, millis: 12 };
        assert_eq!(format_line(&t, "INFO", "service", "start, version 0.5.0.0"), "2026-03-07 09:05:04.012 INFO  [service] start, version 0.5.0.0\n");
        assert_eq!(format_line(&t, "WARN", "pipe", "x"), "2026-03-07 09:05:04.012 WARN  [pipe] x\n");
        assert_eq!(format_line(&t, "ERROR", "update", "x: y"), "2026-03-07 09:05:04.012 ERROR [update] x: y\n");
    }

    #[test]
    fn civil_dates() {
        assert_eq!(LocalTime::from_unix_ticks(0), LocalTime { year: 1970, month: 1, day: 1, hour: 0, minute: 0, second: 0, millis: 0 });
        // 2024-02-29 23:59:59.999 UTC
        let t = (1_709_251_199_999i64) * 10_000;
        assert_eq!(LocalTime::from_unix_ticks(t), LocalTime { year: 2024, month: 2, day: 29, hour: 23, minute: 59, second: 59, millis: 999 });
        // 2000-03-01 12:34:56.789
        let t = (951_914_096_789i64) * 10_000;
        assert_eq!(LocalTime::from_unix_ticks(t), LocalTime { year: 2000, month: 3, day: 1, hour: 12, minute: 34, second: 56, millis: 789 });
    }

    #[test]
    fn writes_queued_lines_on_flush() {
        let dir = temp_dir("flush");
        let path = dir.join("logs").join("service.log");
        let log = LogFile::new(path.clone());
        log.add("INFO", "service", "one");
        log.add("WARN", "pipe", "two");
        log.add("ERROR", "update", "three: boom");
        log.flush();
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].ends_with(" INFO  [service] one"), "{}", lines[0]);
        assert!(lines[1].ends_with(" WARN  [pipe] two"));
        assert!(lines[2].ends_with(" ERROR [update] three: boom"));
        // "yyyy-MM-dd HH:mm:ss.fff "
        let stamp = &lines[0][..24];
        assert_eq!(stamp.as_bytes()[4], b'-');
        assert_eq!(stamp.as_bytes()[10], b' ');
        assert_eq!(stamp.as_bytes()[19], b'.');
        assert!(text.ends_with('\n') && !text.contains('\r'));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_writer_writes_without_flush() {
        let dir = temp_dir("background");
        let path = dir.join("service.log");
        let log = LogFile::new(path.clone());
        log.add("INFO", "a", "later");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !fs::read_to_string(&path).is_ok_and(|t| t.contains("[a] later")) {
            assert!(std::time::Instant::now() < deadline, "not written");
            thread::sleep(Duration::from_millis(50));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cut_keeps_the_newest_half_from_a_line_start() {
        let dir = temp_dir("cut");
        let path = dir.join("service.log");
        let lines: Vec<String> = (0..100).map(|i| format!("line {i:03} xxxxxxxxxx\n")).collect(); // 20 bytes each
        fs::write(&path, lines.concat()).unwrap();
        cut_oldest(&path, 1000).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        // The last 500 bytes start exactly at line 75; the scan to the next newline skips it too, as in the C#.
        assert_eq!(text, lines[76..].concat());
        assert!(!dir.join("service.log.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_past_the_limit() {
        let dir = temp_dir("rotate");
        let path = dir.join("service.log");
        let log = LogFile::with_limit(path.clone(), 4096);
        for i in 0..200 {
            log.add("INFO", "test", &format!("entry {i:04}"));
        }
        log.flush();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.len() as u64 <= 2048, "{} bytes", text.len());
        assert!(text.lines().next().unwrap().len() > 24 && text.lines().all(|l| l.contains(" INFO  [test] entry ")));
        assert!(text.ends_with("entry 0199\n"));
        // Appends continue in the cut file.
        log.add("INFO", "test", "after");
        log.flush();
        assert!(fs::read_to_string(&path).unwrap().ends_with("[test] after\n"));
        let _ = fs::remove_dir_all(&dir);
    }
}
