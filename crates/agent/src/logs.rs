//! Reading container logs for the Manager.

use std::collections::{HashSet, VecDeque};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, anyhow};
use atellar_api::{Timestamp, v1};
use serde::Deserialize;
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio::time::sleep;

/// Lines per message.
const BATCH: usize = 500;
const POLL_EVERY: Duration = Duration::from_millis(500);

/// Where the runtime writes a container's stdout and stderr; older files after
/// rotations end in `.1`, `.2` and so on.
pub fn log_path(dir: &Path, namespace: &str, name: &str) -> PathBuf {
    dir.join(namespace).join(format!("{name}.log"))
}

/// One JSON line of a log.
#[derive(Deserialize)]
struct Entry {
    time: Timestamp,
    stream: String,
    log: String,
}

/// Answers a log request: the last `tail` lines (all kept lines when 0), then,
/// when following, new lines until dropped or nobody reads any more.
pub async fn serve(path: &Path, request: &v1::LogRequest, out: &mpsc::Sender<v1::LogData>) {
    let mut lines = Lines { id: &request.id, tail: request.tail.max(0) as usize, lines: VecDeque::new(), out };
    let error = match lines.serve(path, request.follow).await {
        Ok(()) => String::new(),
        Err(e) => e.to_string(),
    };
    let last = v1::LogData { id: request.id.clone(), error, done: true, ..Default::default() };
    // An error means that the stream to the Manager is gone.
    let _ = out.send(last).await;
}

struct Lines<'a> {
    id: &'a str,
    /// Keeps only this many lines until they are sent; 0 is all.
    tail: usize,
    lines: VecDeque<v1::LogLine>,
    out: &'a mpsc::Sender<v1::LogData>,
}

impl Lines<'_> {
    async fn serve(&mut self, path: &Path, follow: bool) -> Result<()> {
        let mut current = None;
        for mut file in newer(path, None).await? {
            self.read(&mut file).await?;
            current = Some(file);
        }
        let mut current = current.ok_or_else(|| anyhow!("no logs yet"))?;
        self.flush().await?;
        if !follow {
            return Ok(());
        }
        self.tail = 0;
        loop {
            sleep(POLL_EVERY).await;
            let newer = newer(path, Some(current.inode)).await?;
            // After a rotation the old file is complete.
            self.read(&mut current).await?;
            for mut file in newer {
                self.read(&mut file).await?;
                current = file;
            }
            self.flush().await?;
        }
    }

    /// Reads the complete lines up to the end of a file.
    async fn read(&mut self, file: &mut LogFile) -> Result<()> {
        loop {
            file.reader.read_until(b'\n', &mut file.line).await?;
            if !file.line.ends_with(b"\n") {
                return Ok(()); // The rest of a last line comes later.
            }
            if let Ok(entry) = serde_json::from_slice::<Entry>(&file.line) {
                let text = entry.log.strip_suffix('\n').unwrap_or(&entry.log).to_owned();
                let line = v1::LogLine { time: entry.time.into(), stream: entry.stream, text, ..Default::default() };
                self.lines.push_back(line);
            }
            file.line.clear();
            if self.tail == 0 && self.lines.len() == BATCH {
                self.flush().await?;
            } else if self.tail > 0 && self.lines.len() > self.tail {
                self.lines.pop_front();
            }
        }
    }

    async fn flush(&mut self) -> Result<()> {
        while !self.lines.is_empty() {
            let lines = self.lines.drain(..self.lines.len().min(BATCH)).collect();
            self.out.send(v1::LogData { id: self.id.to_owned(), lines, ..Default::default() }).await?;
        }
        Ok(())
    }
}

struct LogFile {
    reader: BufReader<File>,
    inode: u64,
    /// The start of a line that is not complete yet.
    line: Vec<u8>,
}

/// Opens the files of a log from the oldest to the current one, only those
/// after the file with inode `since` if it is given.
async fn newer(path: &Path, since: Option<u64>) -> Result<Vec<LogFile>> {
    let mut files = Vec::new();
    // A rotation while they are opened shows the same file twice.
    let mut seen = HashSet::new();
    for n in 0.. {
        let mut name = path.as_os_str().to_owned();
        if n > 0 {
            name.push(format!(".{n}"));
        }
        let file = match File::open(&name).await {
            Err(e) if e.kind() == ErrorKind::NotFound => break,
            file => file?,
        };
        let inode = file.metadata().await?.ino();
        if since == Some(inode) {
            break;
        }
        if seen.insert(inode) {
            files.push(LogFile { reader: BufReader::new(file), inode, line: Vec::new() });
        }
    }
    files.reverse();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    use tokio::time::timeout;
    use tokio_util::task::AbortOnDropHandle;

    use super::*;

    fn append(path: &Path, text: &str) {
        OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
    }

    fn write(path: &Path, lines: std::ops::Range<u32>) {
        for i in lines {
            append(
                path,
                &format!("{{\"log\":\"{i}\\n\",\"stream\":\"stdout\",\"time\":\"2026-01-01T00:00:00.5Z\"}}\n"),
            );
        }
    }

    fn request(tail: i32, follow: bool) -> v1::LogRequest {
        v1::LogRequest { id: "x".into(), tail, follow, ..Default::default() }
    }

    #[tokio::test]
    async fn tails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api.log");
        write(&dir.path().join("api.log.2"), 0..2);
        write(&dir.path().join("api.log.1"), 2..5);
        write(&path, 5..1200);
        append(&path, "not json\n");
        for (tail, first) in [(0, 0), (3, 1197), (1197, 3), (5000, 0)] {
            let (tx, mut rx) = mpsc::channel(100);
            serve(&path, &request(tail, false), &tx).await;
            let mut got = Vec::new();
            loop {
                let data = rx.recv().await.unwrap();
                assert!(data.lines.len() <= BATCH && data.id == "x" && data.error.is_empty(), "{data:?}");
                assert!(data.lines.iter().all(|l| l.stream == "stdout" && l.time.nanos == 500_000_000));
                got.extend(data.lines.into_iter().map(|l| l.text.parse::<u32>().unwrap()));
                if data.done {
                    break;
                }
            }
            assert_eq!(got, (first..1200).collect::<Vec<_>>(), "tail {tail}");
        }
    }

    #[tokio::test]
    async fn without_a_file() {
        let (tx, mut rx) = mpsc::channel(1);
        serve(Path::new("/no/such.log"), &request(0, true), &tx).await;
        let data = rx.recv().await.unwrap();
        assert!(data.done && data.error == "no logs yet", "{data:?}");
    }

    #[tokio::test]
    async fn follows_rotations() {
        let dir = tempfile::tempdir().unwrap();
        let (path, first, second) =
            (dir.path().join("api.log"), dir.path().join("api.log.1"), dir.path().join("api.log.2"));
        write(&path, 0..2);
        let (tx, mut rx) = mpsc::channel(100);
        let serving = path.clone();
        let _task = AbortOnDropHandle::new(tokio::spawn(async move {
            serve(&serving, &request(0, true), &tx).await;
        }));
        let mut next = async |wait: Duration| {
            let data = timeout(wait, rx.recv()).await.ok()??;
            Some(data.lines.into_iter().map(|l| l.text).collect::<Vec<_>>())
        };
        let long = Duration::from_secs(10);
        assert_eq!(next(long).await.unwrap(), ["0", "1"]);
        // A partial line is not sent until it is complete.
        append(&path, r#"{"time":"2026-01-01T00:00:00Z","stream":"stdout","#);
        assert_eq!(next(3 * POLL_EVERY).await, None);
        append(&path, "\"log\":\"2\"}\n");
        assert_eq!(next(long).await.unwrap(), ["2"]);
        // Two rotations between two polls lose nothing.
        write(&path, 3..4);
        fs::rename(&path, &second).unwrap();
        write(&first, 4..5);
        write(&path, 5..7);
        let mut got = Vec::new();
        while got.len() < 4 {
            got.extend(next(long).await.unwrap());
        }
        assert_eq!(got, ["3", "4", "5", "6"]);
    }
}
