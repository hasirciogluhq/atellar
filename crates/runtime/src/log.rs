//! The output of a container: JSON lines in a file that is rotated by size.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use anyhow::{Context, Result};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, fcntl},
    sys::stat::Mode,
    unistd::mkfifo,
};
use prost_types::Timestamp;
use serde::Serialize;
use tokio::{io::AsyncReadExt, net::unix::pipe, task::JoinSet};
use tokio_util::sync::CancellationToken;

const MAX_SIZE: u64 = 10 << 20;
/// The active file plus `.1` to `.4`.
const MAX_FILES: usize = 5;
/// Longer lines are split into several entries, like Docker's json-file driver.
const MAX_LINE: usize = 16 << 10;
/// How much output a task can buffer while no agent reads its fifo (agent
/// restart) before its writes block. The kernel's default pipe-max-size.
const PIPE_SIZE: i32 = 1 << 20;

#[derive(Serialize)]
struct Entry<'a> {
    time: &'a str,
    stream: &'a str,
    /// Keeps the trailing newline; an entry without one is a partial line
    /// (Docker's format).
    log: &'a str,
}

pub(crate) struct LogFile {
    path: PathBuf,
    /// `None` until the file can be opened, for example when the disk is full.
    file: Option<File>,
    size: u64,
}

impl LogFile {
    /// A container runs without its log rather than not at all.
    pub fn open(path: &Path) -> LogFile {
        let mut log = LogFile { path: path.to_owned(), file: None, size: 0 };
        if let Err(e) = log.reopen() {
            tracing::warn!("open log {}: {e}", path.display());
        }
        log
    }

    fn reopen(&mut self) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().append(true).create(true).mode(0o640).open(&self.path)?;
        self.size = file.metadata()?.len();
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        let name = |i: usize| match i {
            0 => self.path.clone(),
            i => PathBuf::from(format!("{}.{i}", self.path.display())),
        };
        for i in (1..MAX_FILES).rev() {
            match fs::rename(name(i - 1), name(i)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        self.file = None;
        self.reopen()
    }

    /// Writes the complete lines at the start of `data` and removes them; at the
    /// end of the stream also the rest. A failed write drops its lines instead of
    /// blocking the container on a full pipe.
    fn append(&mut self, stream: &str, data: &mut Vec<u8>, end: bool, time: SystemTime) -> io::Result<()> {
        let time = Timestamp::from(time).to_string();
        let mut batch = Vec::with_capacity(data.len() * 3 / 2);
        let mut rest = data.as_slice();
        let mut result = Ok(());
        while let Some(line) = next_line(rest, end) {
            rest = &rest[line.len()..];
            let start = batch.len();
            let entry = Entry { time: &time, stream, log: &String::from_utf8_lossy(line) };
            serde_json::to_writer(&mut batch, &entry)?;
            batch.push(b'\n');
            if self.size + start as u64 > 0 && self.size + batch.len() as u64 > MAX_SIZE {
                let entry = batch.split_off(start);
                result = result.and(self.write(&batch)).and(self.rotate());
                batch = entry;
            }
        }
        let read = data.len() - rest.len();
        data.drain(..read);
        result.and(self.write(&batch))
    }

    fn write(&mut self, batch: &[u8]) -> io::Result<()> {
        if self.file.is_none() {
            self.reopen()?;
        }
        let Some(file) = &mut self.file else { return Ok(()) };
        file.write_all(batch)?;
        self.size += batch.len() as u64;
        Ok(())
    }
}

fn next_line(data: &[u8], end: bool) -> Option<&[u8]> {
    let window = &data[..data.len().min(MAX_LINE)];
    match window.iter().position(|b| *b == b'\n') {
        Some(newline) => Some(&window[..=newline]),
        None if window.len() == MAX_LINE || (end && !window.is_empty()) => Some(window),
        None => None,
    }
}

/// Copies a task's stdout and stderr from their fifos to its log file. The shim
/// keeps both ends of each fifo open, so a task outlives the reader and its output
/// waits in the pipe until the next reader attaches.
pub(crate) struct Output {
    fifos: [PathBuf; 2],
    stop: CancellationToken,
    copies: JoinSet<()>,
}

impl Output {
    pub fn attach(stdout: &Path, stderr: &Path, log: &Arc<Mutex<LogFile>>) -> Result<Output> {
        let mut output = Output {
            fifos: [stdout.to_owned(), stderr.to_owned()],
            stop: CancellationToken::new(),
            copies: JoinSet::new(),
        };
        for (stream, path) in [("stdout", stdout), ("stderr", stderr)] {
            let fifo = open_fifo(path).with_context(|| format!("open {}", path.display()))?;
            output.copies.spawn(copy(stream, fifo, log.clone(), output.stop.clone()));
        }
        Ok(output)
    }

    /// Copies what an exited task has left.
    pub async fn drain(self) {
        // A fifo only reports its end after it had a writer, and the shim may never
        // have been one.
        for fifo in &self.fifos {
            drop(OpenOptions::new().write(true).custom_flags(OFlag::O_NONBLOCK.bits()).open(fifo));
        }
        self.copies.join_all().await;
    }

    /// Stops reading; further output waits for the next reader.
    pub async fn detach(self) {
        self.stop.cancel();
        self.copies.join_all().await;
    }
}

fn open_fifo(path: &Path) -> io::Result<pipe::Receiver> {
    match mkfifo(path, Mode::S_IRWXU) {
        Ok(()) | Err(Errno::EEXIST) => {}
        Err(e) => return Err(e.into()),
    }
    let fifo = pipe::OpenOptions::new().open_receiver(path)?;
    // Only a bigger buffer: without the right to it, the default does.
    let _ = fcntl(&fifo, FcntlArg::F_SETPIPE_SZ(PIPE_SIZE));
    Ok(fifo)
}

async fn copy(stream: &'static str, mut fifo: pipe::Receiver, log: Arc<Mutex<LogFile>>, stop: CancellationToken) {
    let mut data = Vec::new();
    loop {
        data.reserve(4 * MAX_LINE);
        let end = tokio::select! {
            biased;
            () = stop.cancelled() => true,
            read = fifo.read_buf(&mut data) => !matches!(read, Ok(n) if n > 0),
        };
        let time = SystemTime::now();
        let log = log.clone();
        let written = tokio::task::spawn_blocking(move || {
            if let Err(e) = log.lock().unwrap().append(stream, &mut data, end, time) {
                tracing::debug!(stream, "container output lost: {e}");
            }
            data
        });
        match written.await {
            Ok(rest) if !end => data = rest,
            _ => return,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use serde_json::Value;
    use tempfile::tempdir;

    use super::*;

    /// The (stream, text) entries of a log file.
    pub fn read_log(path: &Path) -> Vec<(String, String)> {
        let parse = |line: &str| {
            let entry: Value = serde_json::from_str(line).unwrap();
            assert!(entry["time"].as_str().unwrap().parse::<Timestamp>().unwrap().seconds > 0, "{line}");
            (entry["stream"].as_str().unwrap().to_owned(), entry["log"].as_str().unwrap().to_owned())
        };
        // The last line may still be on its way.
        let log = fs::read_to_string(path).unwrap();
        log.split_inclusive('\n').filter(|line| line.ends_with('\n')).map(parse).collect()
    }

    fn numbered(path: &Path, i: usize) -> PathBuf {
        PathBuf::from(format!("{}.{i}", path.display()))
    }

    #[test]
    fn format() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("logs/c.log");
        let at = UNIX_EPOCH + Duration::new(1_767_323_045, 6);
        let mut log = LogFile::open(&path);
        log.append("stderr", &mut b"hi \"there\"\n".to_vec(), false, at).unwrap();
        log.append("stdout", &mut b"\xff\n".to_vec(), false, UNIX_EPOCH).unwrap();
        let want = concat!(
            r#"{"time":"2026-01-02T03:04:05.000000006Z","stream":"stderr","log":"hi \"there\"\n"}"#,
            "\n",
            r#"{"time":"1970-01-01T00:00:00Z","stream":"stdout","log":"#,
            "\"\u{fffd}\\n\"}\n",
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), want);
    }

    #[test]
    fn splits_lines() {
        let long = "x".repeat(MAX_LINE + 10);
        let full = "x".repeat(MAX_LINE);
        for (name, input, want) in [
            ("lines", "a\nb\n".to_owned(), vec!["a\n", "b\n"]),
            ("partial last line", "a\nb".to_owned(), vec!["a\n", "b"]),
            ("empty lines", "\n\n".to_owned(), vec!["\n", "\n"]),
            ("long line split", format!("{long}\n"), vec![full.as_str(), "xxxxxxxxxx\n"]),
            ("empty", String::new(), vec![]),
        ] {
            // Whole, and as it may arrive from a pipe.
            for size in [input.len().max(1), 7] {
                let dir = tempdir().unwrap();
                let path = dir.path().join("c.log");
                let mut log = LogFile::open(&path);
                let mut data = Vec::new();
                for chunk in input.as_bytes().chunks(size) {
                    data.extend(chunk);
                    log.append("stdout", &mut data, false, SystemTime::now()).unwrap();
                }
                log.append("stdout", &mut data, true, SystemTime::now()).unwrap();
                let want: Vec<_> = want.iter().map(|l| ("stdout".to_owned(), l.to_string())).collect();
                assert_eq!(read_log(&path), want, "{name} by {size}");
            }
        }
    }

    #[test]
    fn rotates() {
        const LINE: usize = 10_000;
        let entry = LINE + r#"{"time":"2026-01-02T03:04:05.000000006Z","stream":"stdout","log":"\n"}"#.len();
        let per_file = MAX_SIZE as usize / entry;
        let dir = tempdir().unwrap();
        let path = dir.path().join("c.log");
        let at = UNIX_EPOCH + Duration::new(1_767_323_045, 6);
        let mut log = LogFile::open(&path);
        for i in 0..700 {
            if i == 350 {
                log = LogFile::open(&path); // as after an agent restart
            }
            let mut lines = format!("{}\n", "y".repeat(LINE - 1)).repeat(10).into_bytes();
            log.append("stdout", &mut lines, false, at).unwrap();
        }
        let files: Vec<PathBuf> =
            std::iter::once(path.clone()).chain((1..MAX_FILES).map(|i| numbered(&path, i))).collect();
        for (i, file) in files.iter().enumerate() {
            assert!(fs::metadata(file).unwrap().len() <= MAX_SIZE);
            let full = if i == 0 { 7000 % per_file } else { per_file };
            assert_eq!(read_log(file).len(), full, "{}", file.display());
        }
        assert!(!numbered(&path, MAX_FILES).exists());
    }

    #[test]
    fn keeps_writing_when_rotation_fails() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("c.log");
        let mut log = LogFile::open(&path);
        // A file cannot replace a directory.
        fs::create_dir(numbered(&path, 4)).unwrap();
        fs::write(numbered(&path, 3), "").unwrap();
        for (line, fails) in [("a\n", true), ("b\n", true), ("c\n", false)] {
            if !fails {
                fs::remove_dir(numbered(&path, 4)).unwrap();
            }
            log.size = MAX_SIZE;
            assert_eq!(log.append("stdout", &mut line.into(), false, SystemTime::now()).is_err(), fails);
        }
        let texts = |path: &Path| read_log(path).into_iter().map(|(_, text)| text).collect::<String>();
        assert_eq!((texts(&numbered(&path, 1)), texts(&path)), ("a\nb\n".to_owned(), "c\n".to_owned()));
    }

    #[tokio::test]
    async fn output_survives_the_reader() {
        let dir = tempdir().unwrap();
        let (stdout, stderr, path) = (dir.path().join("stdout"), dir.path().join("stderr"), dir.path().join("c.log"));
        let log = Arc::new(Mutex::new(LogFile::open(&path)));
        let output = Output::attach(&stdout, &stderr, &log).unwrap();
        // Like the shim, which holds both ends.
        let mut shim = OpenOptions::new().read(true).write(true).open(&stdout).unwrap();
        shim.write_all(b"one\ntw").unwrap();
        while read_log(&path).is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        output.detach().await;
        shim.write_all(b"o\nthree\n").unwrap();
        let output = Output::attach(&stdout, &stderr, &log).unwrap();
        shim.write_all(b"end").unwrap();
        drop(shim);
        // Also ends the stderr that nobody ever opened.
        tokio::time::timeout(Duration::from_secs(10), output.drain()).await.unwrap();
        let text: String = read_log(&path).into_iter().map(|(_, text)| text).collect();
        assert_eq!(text, "one\ntwo\nthree\nend");
    }
}
