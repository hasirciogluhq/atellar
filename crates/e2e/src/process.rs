//! Programs run on this machine, and waiting for what they start.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::Instant;

/// How a program ended, with its trimmed output.
#[derive(Debug)]
pub struct Output {
    pub code: i32,
    pub out: String,
    pub err: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

/// Runs a program to its end, whatever its exit status, with `stdin` as input.
pub async fn run(command: &mut Command, stdin: &str) -> Result<Output> {
    let line = format!("{:?}", command.as_std());
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| line.clone())?;
    let mut input = child.stdin.take().expect("piped");
    // A program may end without reading its input.
    let _ = input.write_all(stdin.as_bytes()).await;
    drop(input);
    let output = child.wait_with_output().await.context(line)?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
    Ok(Output { code: output.status.code().unwrap_or(-1), out: text(&output.stdout), err: text(&output.stderr) })
}

/// Runs a program that must succeed.
pub async fn check(command: &mut Command) -> Result<Output> {
    let output = run(command, "").await?;
    ensure!(output.ok(), "{:?}: exit {}\n{}{}", command.as_std(), output.code, output.out, output.err);
    Ok(output)
}

/// Quotes a word for a POSIX shell.
pub fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// Quotes words into a shell command.
pub fn quote_all(words: &[&str]) -> String {
    words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ")
}

/// Every timeout is given for a normal machine and stretched by one factor for
/// slow ones, such as VMs with software emulation.
#[derive(Clone, Copy)]
pub struct Timeouts {
    pub factor: f64,
}

impl Timeouts {
    pub fn stretch(self, seconds: u64) -> Duration {
        Duration::from_secs(seconds).mul_f64(self.factor)
    }

    /// Calls `get` until it returns a value. Its errors mean "not yet"; the last
    /// one is reported on timeout.
    pub async fn until<T>(
        self,
        what: &str,
        seconds: u64,
        mut get: impl AsyncFnMut() -> Result<Option<T>>,
    ) -> Result<T> {
        let end = Instant::now() + self.stretch(seconds);
        loop {
            let last = match get().await {
                Ok(Some(value)) => return Ok(value),
                Ok(None) => None,
                Err(e) => Some(e),
            };
            if Instant::now() >= end {
                return Err(match last {
                    Some(e) => e.context(format!("timed out waiting for {what}")),
                    None => anyhow!("timed out waiting for {what}"),
                });
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::bail;

    use super::*;

    #[tokio::test]
    async fn quoted_words_survive_a_shell() {
        let words = ["plain", "two words", "it's", "$HOME `id` \"x\" \\", "", "--args=-c\nnext"];
        let script = format!("printf '%s|' {}", quote_all(&words));
        let output = check(Command::new("sh").args(["-c", &script])).await.unwrap();
        assert_eq!(output.out, words.map(|w| format!("{w}|")).concat());
    }

    #[tokio::test]
    async fn exit_status_and_input() {
        let output = run(Command::new("sh").args(["-c", "cat; echo no >&2; exit 3"]), "input").await.unwrap();
        assert_eq!((output.code, output.out.as_str(), output.err.as_str()), (3, "input", "no"));
        let error = check(Command::new("sh").args(["-c", "echo no >&2; exit 3"])).await.unwrap_err();
        assert!(error.to_string().contains("exit 3\nno"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn until_retries_and_reports_the_last_error() {
        let timeouts = Timeouts { factor: 2.0 };
        let mut calls = 0;
        let third = timeouts.until("three", 5, async || {
            calls += 1;
            if calls == 1 {
                bail!("not yet");
            }
            Ok((calls == 3).then_some(calls))
        });
        assert_eq!(third.await.unwrap(), 3);

        let start = Instant::now();
        let error = timeouts.until::<()>("never", 5, async || bail!("refused")).await.unwrap_err();
        assert_eq!(format!("{error:#}"), "timed out waiting for never: refused");
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }
}
