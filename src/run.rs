//! Running a small program and waiting for it, but never for long.

use std::{
    io::{self, Read, Seek, Write},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// For git, which can be slow on a network drive. Not for the UI thread.
pub const GIT: Duration = Duration::from_secs(5);

/// Give a program `input` and return what it prints, or an error if it fails or takes longer than `limit`.
/// Files take the place of pipes: a program started at the same moment can inherit a pipe
/// on macOS, and then the pipe doesn't end until that program does.
pub fn output(mut command: Command, input: &str, limit: Duration) -> io::Result<String> {
    let (mut stdin, mut stdout) = (tempfile::tempfile()?, tempfile::tempfile()?);
    stdin.write_all(input.as_bytes())?;
    stdin.rewind()?;
    let mut child = command.stdin(stdin).stdout(stdout.try_clone()?).stderr(Stdio::null()).spawn()?;
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() >= limit {
            _ = child.kill();
            _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "it took too long"));
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    if !status.success() {
        return Err(io::Error::other("it reported a problem"));
    }
    stdout.rewind()?;
    let mut out = Vec::new();
    stdout.read_to_end(&mut out)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, input: &str, limit: Duration) -> io::Result<String> {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        output(command, input, limit)
    }

    #[test]
    fn nothing_that_holds_on_to_the_output_can_make_it_wait() {
        let start = Instant::now();
        // The sleep has the same output open, as an agent started at the wrong moment would.
        assert_eq!(sh("sleep 4 & cat; echo ' main'", "on", GIT).unwrap(), "on main\n");
        let slow = sh("sleep 4", "", Duration::from_millis(100)).unwrap_err();
        assert_eq!(slow.kind(), io::ErrorKind::TimedOut);
        assert!(sh("echo no; exit 1", "", GIT).is_err());
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    }
}
