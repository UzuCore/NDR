//! Optional WSL-local, directory-relative permanent deletion. The Windows
//! UNC fallback is allowed only before the helper is authorized to mutate.
use serde::{Deserialize, Serialize};
use std::os::windows::process::CommandExt;
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum State {
    Deleted,
    Skipped,
    Failed,
}
pub(crate) enum Notice {
    Totals {
        files: Option<u64>,
        bytes: Option<u64>,
    },
    Progress {
        path: PathBuf,
        files: u64,
        bytes: u64,
    },
    Error {
        path: PathBuf,
        message: String,
        more: bool,
    },
}
#[derive(Serialize)]
struct Request {
    parts: Vec<String>,
    skipped: Vec<Vec<String>>,
}
#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Message {
    Ready {
        #[serde(default)]
        files: Option<u64>,
        #[serde(default)]
        bytes: Option<u64>,
    },
    Preparing {
        entries: u64,
    },
    Declined {
        message: String,
    },
    Refused {
        message: String,
    },
    Progress {
        relative: Vec<String>,
        files: u64,
        bytes: u64,
    },
    Error {
        relative: Vec<String>,
        message: String,
        more: bool,
    },
    Done {
        state: String,
        files: u64,
        bytes: u64,
        #[serde(default)]
        folders: u64,
        #[serde(default)]
        warning: Option<String>,
    },
}

fn parts(path: &Path) -> Option<(String, Vec<String>)> {
    let p = crate::wsl_path::parse(path)?;
    (!p.components.is_empty()).then_some((p.distro, p.components))
}
fn shown(root: &Path, names: &[String]) -> PathBuf {
    // Helper paths are display only. Do not interpret invalid Windows names
    // as a different path, even though Linux can safely unlink them by fd.
    if names
        .iter()
        .any(|n| n.is_empty() || n == "." || n == ".." || n.contains(['\\', '/', '\0', ':']))
    {
        return root.to_owned();
    }
    let mut p = root.to_owned();
    for name in names {
        p.push(name);
    }
    p
}
fn finish(child: &mut Child) {
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Err(_) => break,
            _ => thread::sleep(Duration::from_millis(25)),
        }
    }
    // Only our own wsl.exe launcher, never the distribution or another process.
    // Closing stdin already asks the Linux worker to stop cooperatively.
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn try_delete(
    path: &Path,
    skipped: &[PathBuf],
    cancel: &AtomicBool,
    handle: impl FnMut(Notice) -> Result<(), String>,
) -> Option<Result<State, String>> {
    let (distro, root) = parts(path)?;
    let mut skip = Vec::new();
    for p in skipped {
        let (d, n) = parts(p)?;
        if d.eq_ignore_ascii_case(&distro) {
            skip.push(n);
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Some(Err("Cancelled".into()));
    }
    let request = serde_json::to_vec(&Request {
        parts: root,
        skipped: skip,
    })
    .ok()?;
    run_helper(
        &distro,
        path,
        &request,
        include_str!("wsl_delete_helper.py"),
        cancel,
        handle,
    )
    .map(|r| {
        r.and_then(|out| match out.state.as_str() {
            "deleted" => Ok(State::Deleted),
            "skipped" => Ok(State::Skipped),
            "failed" => Ok(State::Failed),
            _ => Err("Unknown WSL delete result".into()),
        })
    })
}

#[derive(Debug)]
pub(crate) struct IoOutcome {
    pub state: String,
    pub files: u64,
    pub bytes: u64,
    pub folders: u64,
    pub warning: Option<String>,
}
#[derive(Serialize)]
struct IoRequest {
    mode: &'static str,
    parts: Vec<String>,
    destination: Vec<String>,
    descriptions: bool,
}

pub(crate) fn try_transfer(
    source: &Path,
    target: &Path,
    moving: bool,
    descriptions: bool,
    cancel: &AtomicBool,
    handle: impl FnMut(Notice) -> Result<(), String>,
) -> Option<Result<IoOutcome, String>> {
    let (distro, source_parts) = parts(source)?;
    let (other, target_parts) = parts(target)?;
    if !distro.eq_ignore_ascii_case(&other) {
        return None;
    }
    let mode = if moving { "move" } else { "copy" };
    let request = serde_json::to_vec(&IoRequest {
        mode,
        parts: source_parts,
        destination: target_parts,
        descriptions,
    })
    .ok()?;
    run_helper(
        &distro,
        source,
        &request,
        include_str!("wsl_io_helper.py"),
        cancel,
        handle,
    )
    .map(|r| {
        r.and_then(|out| {
            if out.state == if moving { "moved" } else { "copied" } {
                Ok(out)
            } else {
                Err("Unexpected WSL transfer result".into())
            }
        })
    })
}
pub(crate) fn try_size(path: &Path, cancel: &AtomicBool) -> Option<Result<IoOutcome, String>> {
    let (distro, root) = parts(path)?;
    let request = serde_json::to_vec(&IoRequest {
        mode: "size",
        parts: root,
        destination: vec![],
        descriptions: false,
    })
    .ok()?;
    run_helper(
        &distro,
        path,
        &request,
        include_str!("wsl_io_helper.py"),
        cancel,
        |_| Ok(()),
    )
    .map(|r| {
        r.and_then(|out| {
            if out.state == "scanned" {
                Ok(out)
            } else {
                Err("Unexpected WSL size result".into())
            }
        })
    })
}

fn run_helper(
    distro: &str,
    path: &Path,
    request: &[u8],
    script: &str,
    cancel: &AtomicBool,
    mut handle: impl FnMut(Notice) -> Result<(), String>,
) -> Option<Result<IoOutcome, String>> {
    if cancel.load(Ordering::Relaxed) {
        return Some(Err("Cancelled".into()));
    }
    let exe = PathBuf::from(std::env::var_os("SystemRoot")?).join("System32/wsl.exe");
    let script = script.trim_start_matches('\u{feff}');
    let mut child = Command::new(exe)
        .args([
            "--distribution",
            distro,
            "--exec",
            "/usr/bin/python3",
            "-I",
            "-S",
            "-u",
            "-c",
            script,
        ])
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        finish(&mut child);
        return None;
    };
    let (tx, rx) = mpsc::sync_channel(32);
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let sent = stdin
        .write_all(request)
        .and_then(|_| stdin.write_all(b"\n"))
        .and_then(|_| stdin.flush())
        .is_ok();
    let started = Instant::now();
    let mut deadline = started + Duration::from_secs(8);
    let mut ready = false;
    let mut ready_totals = (None, None);
    let mut refusal = None;
    let mut prepared = 0u64;
    let mut declined = false;
    if sent {
        while Instant::now() < deadline
            && started.elapsed() < Duration::from_secs(180)
            && !cancel.load(Ordering::Relaxed)
        {
            match rx.recv_timeout(Duration::from_millis(40)) {
                Ok(line) => {
                    match serde_json::from_str::<Message>(&line) {
                        Ok(Message::Preparing { entries }) if entries > prepared => {
                            prepared = entries;
                            // A healthy large-tree preflight is not a hung
                            // WSL launcher. Extend only the inactivity limit.
                            deadline = Instant::now() + Duration::from_secs(8);
                            continue;
                        }
                        Ok(Message::Ready { files, bytes }) => {
                            ready = true;
                            ready_totals = (files, bytes);
                        }
                        Ok(Message::Refused { message }) => refusal = Some(message),
                        Ok(Message::Declined { message }) => {
                            let _ = message;
                            declined = true;
                        }
                        Ok(Message::Done { state, .. }) if state == "cancelled" => {
                            refusal = Some("Cancelled".into())
                        }
                        _ => {}
                    }
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }
        }
    }
    if !ready || cancel.load(Ordering::Relaxed) {
        if cancel.load(Ordering::Relaxed) {
            let _ = stdin.write_all(b"cancel\n").and_then(|_| stdin.flush());
        }
        drop(stdin);
        drop(rx);
        finish(&mut child);
        if reader.is_finished() {
            let _ = reader.join();
        }
        // Once preparation has begun, a protocol error or expired deadline
        // should be visible, not trigger a second potentially huge scan.
        return if cancel.load(Ordering::Relaxed) {
            Some(Err("Cancelled".into()))
        } else if let Some(error) = refusal {
            Some(Err(error))
        } else if prepared > 0 && !declined {
            Some(Err("WSL preparation did not complete".into()))
        } else {
            None
        };
    }
    // No fallback after this point, including a partial pipe write.
    let result = (|| {
        if ready_totals.0.is_some() || ready_totals.1.is_some() {
            handle(Notice::Totals {
                files: ready_totals.0,
                bytes: ready_totals.1,
            })?;
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        stdin
            .write_all(b"go\n")
            .and_then(|_| stdin.flush())
            .map_err(|e| e.to_string())?;
        let mut cancelled_at = None;
        let mut failure = None;
        loop {
            if (cancel.load(Ordering::Relaxed) || failure.is_some()) && cancelled_at.is_none() {
                let _ = stdin.write_all(b"cancel\n").and_then(|_| stdin.flush());
                cancelled_at = Some(Instant::now());
            }
            if cancelled_at.is_some_and(|t| t.elapsed() > Duration::from_secs(10)) {
                return Err(failure.unwrap_or_else(|| "Cancelled".into()));
            }
            let line = match rx.recv_timeout(Duration::from_millis(40)) {
                Ok(line) => line,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => {
                    return Err(failure.unwrap_or_else(|| {
                        if cancel.load(Ordering::Relaxed) {
                            "Cancelled".into()
                        } else {
                            "WSL delete helper stopped before completion".into()
                        }
                    }));
                }
            };
            match serde_json::from_str::<Message>(&line)
                .map_err(|_| "Invalid WSL delete response".to_owned())?
            {
                Message::Progress {
                    relative,
                    files,
                    bytes,
                } => {
                    if let Err(e) = handle(Notice::Progress {
                        path: shown(path, &relative),
                        files,
                        bytes,
                    }) {
                        failure = Some(e);
                    }
                }
                Message::Error {
                    relative,
                    message,
                    more,
                } => {
                    if cancelled_at.is_none() {
                        match handle(Notice::Error {
                            path: shown(path, &relative),
                            message,
                            more,
                        }) {
                            Ok(()) => stdin
                                .write_all(b"continue\n")
                                .and_then(|_| stdin.flush())
                                .map_err(|e| e.to_string())?,
                            Err(e) => failure = Some(e),
                        }
                    }
                }
                Message::Done {
                    state,
                    files,
                    bytes,
                    folders,
                    warning,
                } => {
                    handle(Notice::Progress {
                        path: path.to_owned(),
                        files,
                        bytes,
                    })?;
                    if let Some(error) = failure {
                        return Err(error);
                    }
                    if state == "cancelled" {
                        return Err("Cancelled".into());
                    }
                    // A copy/move may have committed immediately before a
                    // cancel arrives. Report committed counts, never retry it.
                    return Ok(IoOutcome {
                        state,
                        files,
                        bytes,
                        folders,
                        warning,
                    });
                }
                Message::Refused { message } | Message::Declined { message } => {
                    return Err(message);
                }
                Message::Ready { .. } | Message::Preparing { .. } => {
                    return Err("Unexpected WSL operation handshake".into());
                }
            }
        }
    })();
    // EOF is also a stop request, so a disconnected UI cannot leave a worker
    // continuing to delete after this operation has returned.
    drop(stdin);
    drop(rx);
    finish(&mut child);
    if reader.is_finished() {
        let _ = reader.join();
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires explicitly owned Ubuntu WSL I/O fixture"]
    fn owned_wsl_nested_directory_size_contract() {
        let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").expect("owned fixture"));
        assert_eq!(
            root.parent(),
            Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
        );
        let name = root.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("ndr-wsl-io-qa-")
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
            "ndr-wsl-io-owned-qa"
        );
        let id = format!(
            "size-tree-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let linux = format!("/tmp/{name}");
        let python = |script: &str| {
            let result = Command::new("wsl.exe")
                .args([
                    "--distribution",
                    "Ubuntu",
                    "--exec",
                    "/usr/bin/python3",
                    "-I",
                    "-S",
                    "-c",
                    script,
                    &linux,
                    &id,
                ])
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        python(
            r#"import pathlib,os,sys
r=pathlib.Path(sys.argv[1]);assert (r/'.ndr-fixture-owner').read_text()=='ndr-wsl-io-owned-qa'
p=r/sys.argv[2];p.mkdir();s=p/'tree';s.mkdir();(p/'outside').write_bytes(b'unchanged')
for i in range(100):
 d=s/('dir-%03d'%i);d.mkdir()
 for j in range(5):
  q=d/('nested-%02d'%j);q.mkdir();(q/'Case').write_bytes(b'A'*31);(q/'case').write_bytes(b'B'*17)
os.link(s/'dir-000'/'nested-00'/'Case',s/'linked')
os.symlink(p/'outside',s/'link');os.mkfifo(s/'fifo')"#,
        );
        let tree = root.join(&id).join("tree");
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let result = try_size(&tree, &cancel)
            .expect("native WSL helper must be available")
            .unwrap();
        assert_eq!(
            (result.files, result.folders, result.bytes),
            (1001, 601, 24031)
        );
        assert_eq!(result.state, "scanned");
        assert!(result.warning.is_none());
        assert!(
            try_size(&tree, &AtomicBool::new(true))
                .expect("cancelled native request")
                .is_err()
        );
        println!(
            "WSL_SIZE_CONTRACT files={} dirs={} bytes={} elapsed_ms={:.3}",
            result.files,
            result.folders,
            result.bytes,
            start.elapsed().as_secs_f64() * 1000.
        );
        python(
            r#"import pathlib,os,sys,stat
r=pathlib.Path(sys.argv[1]);assert (r/'.ndr-fixture-owner').read_text()=='ndr-wsl-io-owned-qa'
p=r/sys.argv[2];s=p/'tree'
assert (p/'outside').read_bytes()==b'unchanged' and (s/'link').is_symlink() and stat.S_ISFIFO((s/'fifo').lstat().st_mode)
assert (s/'linked').stat().st_ino==(s/'dir-000'/'nested-00'/'Case').stat().st_ino
for i in range(100):
 for j in range(5):
  q=s/('dir-%03d'%i)/('nested-%02d'%j);assert (q/'Case').read_bytes()==b'A'*31 and (q/'case').read_bytes()==b'B'*17"#,
        );
    }
    #[test]
    fn wsl_delete_request_guards_root_traversal_and_exact_names() {
        assert_eq!(
            parts(Path::new(r"\\wsl.localhost\Ubuntu\tmp\Case File")),
            Some(("Ubuntu".into(), vec!["tmp".into(), "Case File".into()]))
        );
        for p in [
            r"\\wsl.localhost\Ubuntu\",
            r"\\wsl.localhost\Ubuntu\tmp\..\etc",
            r"\\server\Ubuntu\tmp",
            r"C:\tmp",
        ] {
            assert!(parts(Path::new(p)).is_none(), "{p}");
        }
    }
}
