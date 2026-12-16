// SPDX-License-Identifier: LGPL-2.1-or-later
//! Ctrl-C with the real program and real signals (docs/decisions.md D28), and
//! a full disk, which ends a run in the same way (D29).
//!
//! On Unix the signal goes to the child process, as from a terminal. On
//! Windows it is Ctrl-Break: a process can send that to a group of its own,
//! while Ctrl-C would reach the test, too. Both take the same way in the program.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Longest wait for anything; only a hanging program gets near it.
const PATIENCE: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Signal {
    CtrlC,
    #[cfg(unix)]
    Term,
}

fn send(child: &Child, signal: Signal) {
    #[cfg(unix)]
    {
        let s = match signal {
            Signal::CtrlC => libc::SIGINT,
            Signal::Term => libc::SIGTERM,
        };
        // SAFETY: plain system call; the child has not been waited for.
        assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, s) }, 0);
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
        let Signal::CtrlC = signal;
        // SAFETY: plain system call; the child leads a process group.
        let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    }
}

fn fastloud() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_fastloud"));
    c.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
    }
    c
}

/// The running program; its stderr arrives line by line.
struct Running {
    child: Child,
    lines: Receiver<String>,
    stdout: JoinHandle<String>,
}

impl Running {
    fn start(command: &mut Command) -> Self {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, lines) = channel();
        let stderr = BufReader::new(child.stderr.take().unwrap());
        std::thread::spawn(move || {
            for line in stderr.lines() {
                let _ = tx.send(line.unwrap());
            }
        });
        let mut out = child.stdout.take().unwrap();
        let stdout = std::thread::spawn(move || {
            let mut s = String::new();
            out.read_to_string(&mut s).unwrap();
            s
        });
        Running {
            child,
            lines,
            stdout,
        }
    }

    /// Reads progress until a line fits.
    fn until(&mut self, what: &str, fits: impl Fn(&serde_json::Value) -> bool) {
        loop {
            let line = match self.lines.recv_timeout(PATIENCE) {
                Ok(l) => l,
                Err(e) => {
                    let _ = self.child.kill();
                    panic!("no progress line for {what}: {e}");
                }
            };
            if serde_json::from_str(&line).is_ok_and(|v| fits(&v)) {
                return;
            }
        }
    }

    fn wait(&mut self) -> ExitStatus {
        let end = Instant::now() + PATIENCE;
        while Instant::now() < end {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = self.child.kill();
        panic!("the program does not end");
    }

    /// Waits for the end: exit code 130 and the message as the last line.
    /// Returns stdout.
    fn cancelled(mut self) -> String {
        let status = self.wait();
        let rest: Vec<String> = self.lines.iter().collect();
        assert_eq!(status.code(), Some(130), "{status}, stderr: {rest:#?}");
        assert_eq!(rest.last().map(String::as_str), Some("fastloud: cancelled"));
        self.stdout.join().unwrap()
    }
}

fn ok(command: &mut Command) -> Output {
    let o = command.output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{}: {err}", o.status);
    o
}

/// An empty folder for one test.
fn folder(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("interrupt-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Stereo noise in a 16-bit WAV file.
fn write_wav(path: &Path, seconds: u32) {
    let (rate, size) = (48_000u32, seconds * 48_000 * 4);
    let mut w = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    w.write_all(b"RIFF").unwrap();
    w.write_all(&(36 + size).to_le_bytes()).unwrap();
    w.write_all(b"WAVEfmt \x10\0\0\0\x01\0\x02\0").unwrap();
    w.write_all(&rate.to_le_bytes()).unwrap();
    w.write_all(&(rate * 4).to_le_bytes()).unwrap();
    w.write_all(b"\x04\0\x10\0data").unwrap();
    w.write_all(&size.to_le_bytes()).unwrap();
    let mut x = 1u32;
    for _ in 0..seconds * rate * 2 {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        w.write_all(&(((x >> 16) as i16) / 8).to_le_bytes())
            .unwrap();
    }
    w.flush().unwrap();
}

/// A file with two FLAC tracks, so that pass 2 keeps the first one in a spool
/// file.
fn two_tracks(dir: &Path) -> PathBuf {
    let (wav, input) = (dir.join("in.wav"), dir.join("in.mkv"));
    write_wav(&wav, 40);
    ok(fastloud()
        .args(["-q", "normalize"])
        .args([&wav, &input])
        .args(["--add-track", "--passes", "1", "--codec", "flac"]));
    std::fs::remove_file(&wav).unwrap();
    input
}

/// The names of all files in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

/// FastLoud's temporary files in `dir`.
fn temporary(dir: &Path) -> Vec<String> {
    let mut v = names(dir);
    v.retain(|n| n.contains(".fastloud-"));
    v
}

/// Slow enough (FFmpeg's loudnorm) that the signal finds it at work.
const SLOW: [&str; 4] = ["--backend", "reference", "--progress", "json"];

/// In pass 1, and in pass 2 in the run of each track.
#[test]
fn single_file() {
    let dir = folder("single");
    let input = two_tracks(&dir);
    let output = dir.join("out.mkv");

    // when (pass and track), what, and whether there already is an output
    let cases = [
        (1, 1, Signal::CtrlC, false),
        (1, 1, Signal::CtrlC, true),
        (2, 1, Signal::CtrlC, true),
        (2, 2, Signal::CtrlC, false),
        #[cfg(unix)]
        (2, 2, Signal::Term, true),
    ];
    for (pass, track, signal, exists) in cases {
        let what = format!("pass {pass}, track {track}, {signal:?}, output exists: {exists}");
        let _ = std::fs::remove_file(&output);
        if exists {
            std::fs::write(&output, "the old file").unwrap();
        }
        let before = names(&dir);
        let mut p = Running::start(
            fastloud()
                .args(["normalize", "-y", "--json"])
                .args(SLOW)
                .args([&input, &output]),
        );
        p.until(&what, |v| v["pass"] == pass && v["track"] == track);
        // shows that there was something to remove
        let mut files = temporary(&dir);
        files.retain(|n| n.ends_with(".spool"));
        assert_eq!(files.len(), usize::from(pass == 2), "{what}");
        send(&p.child, signal);

        assert_eq!(p.cancelled(), "", "{what}: no report");
        assert_eq!(names(&dir), before, "{what}");
        if exists {
            assert_eq!(std::fs::read(&output).unwrap(), b"the old file", "{what}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The whole batch stops, with one and with two files at a time. What was
/// finished stays, and a rerun does the rest.
#[test]
fn batch() {
    let dir = folder("batch");
    let input = dir.join("in");
    std::fs::create_dir(&input).unwrap();
    write_wav(&input.join("1.wav"), 2);
    write_wav(&input.join("2.wav"), 30);
    for n in 3..=5 {
        std::fs::copy(input.join("2.wav"), input.join(format!("{n}.wav"))).unwrap();
    }
    for jobs in ["1", "2"] {
        let out = dir.join(format!("out-{jobs}"));
        let batch = || {
            let mut c = fastloud();
            c.args(["batch", "--json", "-j", jobs, "-o"])
                .args([&out, &input]);
            c
        };
        let mut p = Running::start(batch().args(SLOW));
        p.until("the end of 1.wav", |v| {
            v["type"] == "file" && v["status"] == "ok"
        });
        p.until("2.wav in pass 2", |v| v["file"] == 2 && v["pass"] == 2);
        assert_ne!(temporary(&out), [""; 0]);
        send(&p.child, Signal::CtrlC);
        let report: serde_json::Value = serde_json::from_str(&p.cancelled()).unwrap();

        assert_eq!(names(&out), ["1.wav"], "{jobs} at a time");
        let count = |k: &str| report[k].as_u64().unwrap();
        assert_eq!((count("ok"), count("cancelled")), (1, 4));
        assert_eq!((count("skipped"), count("failed")), (0, 0));
        let files = report["files"].as_array().unwrap();
        let states: Vec<&str> = files
            .iter()
            .map(|f| f["status"].as_str().unwrap())
            .collect();
        assert_eq!(
            states,
            ["ok", "cancelled", "cancelled", "cancelled", "cancelled"]
        );

        let o = ok(batch().arg("-q"));
        let report: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!((&report["ok"], &report["skipped"]), (&4.into(), &1.into()));
        assert_eq!(names(&out).len(), 5);
        assert_eq!(temporary(&out), [""; 0]);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `analyze` writes nothing, but ends in the same way.
#[test]
fn analyze() {
    let dir = folder("analyze");
    let input = dir.join("in.wav");
    write_wav(&input, 40);
    let mut p = Running::start(fastloud().arg("analyze").args(SLOW).arg(&input));
    p.until("progress", |v| v["type"] == "progress");
    send(&p.child, Signal::CtrlC);
    assert_eq!(p.cancelled(), "");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Opens a named pipe for writing and returns when somebody is reading from
/// it, with nothing more to come.
#[cfg(unix)]
fn feed(pipe: &Path) -> std::fs::File {
    use std::os::unix::fs::OpenOptionsExt;
    let end = Instant::now() + PATIENCE;
    let pause = |e: std::io::Error| {
        assert!(Instant::now() < end, "nobody reads: {e}");
        std::thread::sleep(Duration::from_millis(5));
    };
    // without waiting, `open` fails as long as there is no reader
    let mut options = std::fs::OpenOptions::new();
    options.write(true).custom_flags(libc::O_NONBLOCK);
    let mut file = loop {
        match options.open(pipe) {
            Ok(f) => break f,
            Err(e) => pause(e),
        }
    };
    // More than a pipe holds (64 KiB), so the reader has read some of it; too
    // little and too dull for FFmpeg to recognize a format and stop reading.
    let mut left = 200_000;
    while left > 0 {
        match file.write(&[0; 4096][..left.min(4096)]) {
            Ok(n) => left -= n,
            Err(e) => pause(e),
        }
    }
    file
}

/// An input that stops answering cannot be cancelled: the first signal has no
/// visible effect, the second one ends the program at once. The signal must
/// find the program reading: while it still opens the pipe, the first one
/// is enough.
#[cfg(unix)]
#[test]
fn second_signal() {
    use std::os::unix::ffi::OsStrExt;
    for (first, second) in [
        (Signal::CtrlC, Signal::CtrlC),
        (Signal::CtrlC, Signal::Term),
        (Signal::Term, Signal::CtrlC),
    ] {
        let dir = folder("second");
        let input = dir.join("in");
        let path = std::ffi::CString::new(input.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid C string.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let mut p = Running::start(
            fastloud()
                .arg("normalize")
                .args([&input, &dir.join("out.wav")]),
        );
        let silent = feed(&input);
        send(&p.child, first);
        std::thread::sleep(Duration::from_millis(500));
        assert!(p.child.try_wait().unwrap().is_none(), "ended by {first:?}");
        let t0 = Instant::now();
        send(&p.child, second);
        assert_eq!(p.wait().code(), Some(130), "{first:?}, {second:?}");
        assert!(t0.elapsed() < Duration::from_secs(5));
        drop(silent);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// A signal that the caller had ignored stays ignored, as for background
/// jobs of a shell script.
#[cfg(unix)]
#[test]
fn ignored_signal() {
    use std::os::unix::process::CommandExt;
    let dir = folder("ignored");
    let (input, output) = (dir.join("in.wav"), dir.join("out.wav"));
    write_wav(&input, 20);
    let mut c = fastloud();
    c.arg("normalize").args(SLOW).args([&input, &output]);
    // SAFETY: `signal` is async-signal-safe.
    unsafe {
        c.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut p = Running::start(&mut c);
    p.until("progress", |v| v["type"] == "progress");
    send(&p.child, Signal::CtrlC);
    assert_eq!(p.wait().code(), Some(0));
    assert_eq!(names(&dir), ["in.wav", "out.wav"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The output or a spool file cannot grow any more in the middle of pass 2: an
/// error at once, no temporary file stays, the old output does.
#[cfg(unix)]
#[test]
fn full_disk() {
    use std::os::unix::process::CommandExt;
    let dir = folder("full");
    let (input, output) = (two_tracks(&dir), dir.join("out.mkv"));
    std::fs::write(&output, "the old file").unwrap();
    let before = names(&dir);
    for tracks in ["sequential", "parallel"] {
        let mut c = fastloud();
        c.args(["-q", "normalize", "-y", "--tracks", tracks])
            .args([&input, &output]);
        // SAFETY: both calls are async-signal-safe.
        unsafe {
            c.pre_exec(|| {
                // no file over 2 MB; the write fails instead of a signal
                let limit = libc::rlimit {
                    rlim_cur: 2_000_000,
                    rlim_max: 2_000_000,
                };
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                match libc::setrlimit(libc::RLIMIT_FSIZE, &limit) {
                    0 => Ok(()),
                    _ => Err(std::io::Error::last_os_error()),
                }
            });
        }
        let mut p = Running::start(&mut c);
        let status = p.wait();
        let err: Vec<String> = p.lines.iter().collect();
        assert_eq!(status.code(), Some(1), "{tracks}: {status}, {err:#?}");
        assert!(err.concat().contains("File too large"), "{err:#?}");
        assert_eq!(names(&dir), before, "{tracks}");
        assert_eq!(std::fs::read(&output).unwrap(), b"the old file");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
