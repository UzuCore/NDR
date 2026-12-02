//! Optional GIO Trash support in the selected WSL distribution. A failure
//! is never converted to permanent deletion; confirmation belongs to the UI.
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

#[derive(serde::Deserialize)]
struct Reply {
    ok: bool,
    #[serde(default)]
    error: String,
}

/// Keep one hidden launcher per distribution for a selection. Send a
/// request only after the previous result and any user error decision.
pub(crate) struct Session {
    distro: String,
    child: Child,
    input: Option<ChildStdin>,
    replies: Receiver<String>,
    healthy: bool,
}
impl Session {
    fn start(distro: &str, isolated_data_home: Option<&str>) -> Result<Self, String> {
        let root = std::env::var_os("SystemRoot").ok_or("Windows system directory unavailable")?;
        let exe = PathBuf::from(root).join("System32/wsl.exe");
        let mut cmd = Command::new(exe);
        cmd.args(["--distribution", distro, "--exec"]);
        // Only the owned-fixture test supplies an isolated data directory.
        if let Some(home) = isolated_data_home {
            cmd.arg("/usr/bin/env").arg(format!("XDG_DATA_HOME={home}"));
        }
        let mut child = cmd
            .args([
                "/usr/bin/python3",
                "-I",
                "-S",
                "-u",
                "-c",
                include_str!("wsl_trash_helper.py"),
            ])
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Trash helper pipe unavailable".into());
        };
        let (tx, replies) = mpsc::sync_channel(1);
        let _reader = std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            distro: distro.to_owned(),
            child,
            input: Some(input),
            replies,
            healthy: true,
        })
    }
    fn request(&mut self, mode: &str, items: &[Vec<String>]) -> Result<Reply, String> {
        if !self.healthy {
            return Err("WSL Trash session is no longer usable".into());
        }
        let mut request = serde_json::to_vec(&serde_json::json!({"mode":mode,"items":items}))
            .map_err(|e| e.to_string())?;
        if request.len() > 1024 * 1024 {
            return Err("WSL Trash selection is too large".into());
        }
        request.push(b'\n');
        let sent = self
            .input
            .as_mut()
            .ok_or("Trash input unavailable")
            .and_then(|input| {
                input
                    .write_all(&request)
                    .and_then(|_| input.flush())
                    .map_err(|_| "Trash input failed")
            });
        if let Err(e) = sent {
            self.healthy = false;
            return Err(e.into());
        }
        let timeout = Duration::from_secs(if mode == "probe" { 12 } else { 35 });
        let result = self
            .replies
            .recv_timeout(timeout)
            .map_err(|_| "WSL Trash reply unavailable; original state is not assumed".to_owned())
            .and_then(|line| {
                serde_json::from_str(&line).map_err(|_| "Invalid WSL Trash reply".into())
            });
        if result.is_err() {
            self.healthy = false;
        }
        result
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        // End this helper via EOF. Never terminate the distribution.
        self.input.take();
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
pub(crate) fn can_trash(paths: &[PathBuf], cancel: &AtomicBool) -> bool {
    if paths.is_empty() || cancel.load(Ordering::Relaxed) {
        return false;
    }
    let mut groups = std::collections::HashMap::<String, Vec<Vec<String>>>::new();
    for path in paths {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let Some(p) = crate::wsl_path::parse(path) else {
            return false;
        };
        if p.components.is_empty() {
            return false;
        }
        groups.entry(p.distro).or_default().push(p.components);
    }
    // Bound each request, not the selection. An ordinary large selection
    // must not be presented as unsupported just because of its count.
    groups.into_iter().all(|(distro, items)| {
        !cancel.load(Ordering::Relaxed)
            && Session::start(&distro, None)
                .is_ok_and(|mut session| probe_all(&mut session, &items, cancel))
    }) && !cancel.load(Ordering::Relaxed)
}
fn probe_all(session: &mut Session, items: &[Vec<String>], cancel: &AtomicBool) -> bool {
    items.chunks(128).all(|batch| {
        !cancel.load(Ordering::Relaxed) && session.request("probe", batch).is_ok_and(|r| r.ok)
    }) && !cancel.load(Ordering::Relaxed)
}
pub(crate) fn trash(path: &Path, slot: &mut Option<Session>) -> Result<(), String> {
    let p = crate::wsl_path::parse(path).ok_or("Invalid WSL Trash path")?;
    if p.components.is_empty() {
        return Err("The WSL distribution root cannot be deleted".into());
    }
    if !slot
        .as_ref()
        .is_some_and(|s| s.healthy && s.distro.eq_ignore_ascii_case(&p.distro))
    {
        *slot = None;
        *slot = Some(Session::start(&p.distro, None)?);
    }
    let out = slot.as_mut().unwrap().request("trash", &[p.components])?;
    if out.ok {
        Ok(())
    } else {
        Err(if out.error.is_empty() {
            "WSL Trash is unavailable; no permanent deletion was requested".into()
        } else {
            out.error
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires explicitly prepared NDR-owned Ubuntu fixture and GIO"]
    fn batch5583_real_wsl_trash_session_preserves_duplicate_names_and_failures() {
        use std::fs;
        let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").expect("fixture"));
        assert_eq!(
            root.parent(),
            Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
        );
        let name = root.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("ndr-wsl-io-qa-")
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        );
        assert_eq!(
            fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
            "ndr-wsl-io-owned-qa"
        );
        let base = root.join("trash-session");
        fs::create_dir(&base).unwrap();
        let home = base.join("data");
        fs::create_dir(&home).unwrap();
        let linux_home = format!("/tmp/{name}/trash-session/data");
        let left = base.join("left");
        let right = base.join("right");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        let a = left.join("owned-\u{d55c}\u{ae00} space.txt");
        let b = right.join(a.file_name().unwrap());
        let folder = left.join("owned folder");
        fs::create_dir(&folder).unwrap();
        fs::write(&a, b"first-owned-file").unwrap();
        fs::write(&b, b"second-owned-file").unwrap();
        fs::write(folder.join("payload"), b"tree").unwrap();
        let parts = |path: &Path| crate::wsl_path::parse(path).unwrap().components;
        let mut session = Session::start("Ubuntu", Some(&linux_home)).unwrap();
        let pid = session.child.id();
        let mut probes = vec![parts(&a), parts(&b), parts(&folder)];
        // Use the existing owned size fixture for a selection larger than
        // the old single-message cap; these files are read-only probes.
        for i in 0..260 {
            probes.push(parts(
                &root
                    .join("size-large")
                    .join((i / 2).to_string())
                    .join(format!("f{}", i % 2)),
            ));
        }
        assert!(probe_all(&mut session, &probes, &AtomicBool::new(false)));
        assert!(!probe_all(&mut session, &probes, &AtomicBool::new(true)));
        assert_eq!(session.child.id(), pid);
        for path in [&a, &b, &folder] {
            assert!(session.request("trash", &[parts(path)]).unwrap().ok);
            assert!(!path.exists());
            assert_eq!(session.child.id(), pid);
        }
        let kept = base.join("kept");
        fs::write(&kept, b"keep").unwrap();
        assert!(
            !session
                .request("trash", &[parts(&kept), parts(&base.join("missing"))])
                .unwrap()
                .ok
        );
        assert_eq!(fs::read(&kept).unwrap(), b"keep");
        assert!(
            !session
                .request("trash", &[parts(&base.join("missing"))])
                .unwrap()
                .ok
        );
        drop(session);
        let mut payloads = fs::read_dir(home.join("Trash/files"))
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                p.is_file().then(|| fs::read(p).unwrap())
            })
            .collect::<Vec<_>>();
        payloads.sort();
        assert_eq!(
            payloads,
            [b"first-owned-file".to_vec(), b"second-owned-file".to_vec()]
        );
        assert_eq!(
            fs::read(home.join("Trash/files/owned folder/payload")).unwrap(),
            b"tree"
        );
        assert_eq!(fs::read_dir(home.join("Trash/info")).unwrap().count(), 3);
        println!(
            "WSL_TRASH_SESSION_PASS one launcher, three recoverable objects, no delete on invalid request"
        );
        fs::remove_dir_all(base).unwrap();
    }
}
