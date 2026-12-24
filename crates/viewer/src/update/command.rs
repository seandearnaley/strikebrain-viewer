use std::io::{self, Read};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

const OUTPUT_LIMIT: u64 = 64 * 1024;

#[derive(Debug)]
pub(super) enum CommandError {
    Io(io::Error),
    TimedOut(Duration),
}

pub(super) fn run_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> Result<Output, CommandError> {
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(CommandError::Io)?;

    let (eof_tx, eof_rx) = mpsc::channel();
    let mut open_pipes = 0_usize;
    let stdout_reader = child.stdout.take().map(|pipe| {
        open_pipes += 1;
        spawn_reader(pipe, eof_tx.clone())
    });
    let stderr_reader = child.stderr.take().map(|pipe| {
        open_pipes += 1;
        spawn_reader(pipe, eof_tx)
    });

    while open_pipes > 0 {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            terminate(&mut child);
            return Err(CommandError::TimedOut(timeout));
        };
        match eof_rx.recv_timeout(remaining) {
            Ok(()) => open_pipes -= 1,
            Err(RecvTimeoutError::Timeout) => {
                terminate(&mut child);
                return Err(CommandError::TimedOut(timeout));
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    let (_keep_open, wait_rx) = mpsc::channel::<()>();
    let mut step = Duration::from_millis(5);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(CommandError::Io)? {
            break status;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            terminate(&mut child);
            return Err(CommandError::TimedOut(timeout));
        };
        let _pause = wait_rx.recv_timeout(step.min(remaining));
        step = (step * 2).min(Duration::from_millis(50));
    };

    let stdout = stdout_reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = stderr_reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn spawn_reader<R: Read + Send + 'static>(
    mut pipe: R,
    eof_tx: mpsc::Sender<()>,
) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _read = pipe.by_ref().take(OUTPUT_LIMIT).read_to_end(&mut buf);
        let _drained = io::copy(&mut pipe, &mut io::sink());
        let _sent = eof_tx.send(());
        buf
    })
}

fn terminate(child: &mut Child) {
    let _killed = child.kill();
    let _reaped = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_command_returns_stdout_and_stderr() {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", "printf out; printf err >&2"]);
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/C", "echo out& echo err>&2"]);
            c
        };
        let output = run_with_timeout(&mut cmd, Duration::from_secs(5)).unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("out"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("err"));
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_writes_without_end_is_kept_to_the_limit_and_still_finishes() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "/usr/bin/head -c 1048576 /dev/zero; printf done >&2"]);
        let output = run_with_timeout(&mut cmd, Duration::from_secs(5)).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.len() as u64, OUTPUT_LIMIT);
        assert_eq!(output.stderr, b"done");
    }

    #[test]
    fn stalled_command_times_out_and_terminates() {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", "exec /bin/sleep 30"]);
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("powershell");
            c.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ]);
            c
        };
        let started = Instant::now();
        let result = run_with_timeout(&mut cmd, Duration::from_millis(120));
        assert!(
            matches!(result, Err(CommandError::TimedOut(d)) if d == Duration::from_millis(120)),
            "{result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn missing_executable_returns_spawn_error() {
        let mut cmd = Command::new("/nonexistent-strikebrain-updater-helper-binary");
        let result = run_with_timeout(&mut cmd, Duration::from_secs(1));
        assert!(
            matches!(result, Err(CommandError::Io(ref err)) if err.kind() == io::ErrorKind::NotFound),
            "{result:?}"
        );
    }
}
