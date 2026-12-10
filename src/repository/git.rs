use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};

// Bound unattended credential helpers and network operations, including in watch mode.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
// Keep short commands responsive without busy-waiting.
const POLL_INTERVAL: Duration = Duration::from_millis(20);
// Git prints its reason near the end. Keep the error short.
const ERROR_LINES: usize = 20;
const ERROR_BYTES: u64 = 4096;
const FAILED: &str = "Git failed; check repository access, the commit ID, and your Git credential helper or SSH configuration";
const TIMED_OUT: &str =
    "Git timed out; configure noninteractive credentials or SSH authentication and retry";

pub(super) fn read(directory: &Path, args: &[&OsStr]) -> Result<Vec<u8>> {
    let output = tempfile::tempfile().context("cannot stage Git output")?;
    run(directory, args, output.try_clone()?)?;
    let mut bytes = Vec::new();
    let mut output = output;
    output.rewind()?;
    output.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn run(directory: &Path, args: &[&OsStr], output: File) -> Result<()> {
    let mut errors = tempfile::tempfile().context("cannot stage Git error output")?;
    let mut command = Command::new("git");
    command
        .current_dir(directory)
        .args([
            "-c",
            "core.hooksPath=disabled-hooks",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "protocol.ext.allow=never",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(errors.try_clone()?);
    // Keep credential helpers and SSH configuration. Remove repository-local state. Remove traces,
    // which can expose credentials and fill the error.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_CURL_VERBOSE",
    ] {
        command.env_remove(name);
    }
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_TRACE") {
            command.env_remove(name);
        }
    }
    let mut child = command
        .spawn()
        .context("cannot start Git; install Git and make it available on PATH")?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => return Err(failure(FAILED, &mut errors)),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Ok(None) if start.elapsed() < COMMAND_TIMEOUT => std::thread::sleep(POLL_INTERVAL),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                result.context("cannot wait for Git")?;
                return Err(failure(TIMED_OUT, &mut errors));
            }
        }
    }
}

fn failure(message: &str, errors: &mut File) -> anyhow::Error {
    let tail = error_tail(errors);
    if tail.is_empty() {
        anyhow!("{message}")
    } else {
        anyhow!("{message}\n{tail}")
    }
}

fn error_tail(errors: &mut File) -> String {
    let mut bytes = Vec::new();
    let read = errors
        .seek(SeekFrom::End(0))
        .and_then(|length| errors.seek(SeekFrom::Start(length.saturating_sub(ERROR_BYTES))))
        .and_then(|_| errors.read_to_end(&mut bytes));
    if read.is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines = text.trim_end().lines().collect::<Vec<_>>();
    lines[lines.len().saturating_sub(ERROR_LINES)..].join("\n")
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn staged(text: &str) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file
    }

    #[test]
    fn error_tail_keeps_the_last_lines_within_the_size_limit() {
        let lines = (0..ERROR_LINES + 10)
            .map(|number| format!("line {number}"))
            .collect::<Vec<_>>();
        let tail = error_tail(&mut staged(&format!("{}\n\n  \n", lines.join("\n"))));
        assert_eq!(tail, lines[10..].join("\n"));
        let size = usize::try_from(ERROR_BYTES).unwrap();
        let tail = error_tail(&mut staged(&format!(
            "{}{}",
            "a".repeat(size),
            "b".repeat(size)
        )));
        assert_eq!(tail, "b".repeat(size));
        assert_eq!(error_tail(&mut staged("")), "");
    }
}
