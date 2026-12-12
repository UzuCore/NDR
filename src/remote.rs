//! Blocking remote services. Call these APIs from a worker, never the UI thread.
//! Passwords are runtime-only; this module deliberately does not implement serde.

use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use sha2::{Digest, Sha256};
use ssh2::{OpenFlags, OpenType, Session, Sftp};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use suppaftp::native_tls;
use suppaftp::{
    Status,
    types::{FtpError, FtpResult, Response},
};

const TIMEOUT: Duration = Duration::from_secs(15);
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Control connection lines received by the original pane FTP log box (TListBox, FUN_0048d7ac) (original Indy TIdLogEvent -> FUN_004404c0).
/// Received lines as is (trailing "<EOL>" removed), sent lines as "current remote folder > command" (0x8ed8a6 "%s > %s"), and
/// with "PASS " present, masked with '*' from the sixth character. Each added line selects the last line (ItemIndex = Count - 1).
#[derive(Debug, Default)]
pub struct ProtocolLog {
    pub lines: Vec<String>,
    /// Prefix of sent lines (original FTP engine +0x1c: current remote folder).
    pub prefix: String,
    pub selected: Option<usize>,
    /// Monotonic append counter, even when old lines are discarded.
    pub revision: u64,
    /// suppaftp logs the first line of a multi-line reply twice, so the next received line is skipped.
    skip_received: bool,
}

impl ProtocolLog {
    pub fn sent(&mut self, command: &str) {
        let command = command.trim_end_matches(['\r', '\n']);
        // Mask credential verbs, case-insensitively, without mistaking a
        // literal PASS substring in an ordinary path for authentication.
        let masked = if let Some(at) = command.find(char::is_whitespace) {
            let (verb, args) = command.split_at(at);
            if verb.eq_ignore_ascii_case("PASS") || verb.eq_ignore_ascii_case("ACCT") {
                let prefix = args.chars().next().map_or(0, char::len_utf8);
                format!(
                    "{verb}{}{}",
                    &args[..prefix],
                    "*".repeat(args[prefix..].chars().count())
                )
            } else {
                command.to_owned()
            }
        } else {
            command.to_owned()
        };
        let line = format!("{} > {masked}", self.prefix);
        self.push(line);
    }
    pub fn received(&mut self, line: &str) {
        self.push(line.trim_end_matches(['\r', '\n']).to_owned());
    }
    fn push(&mut self, mut line: String) {
        // Long-running directory transfers must not accumulate an
        // unbounded control log. Trim in batches to amortize Vec shifts.
        const LIMIT: usize = 4096;
        const TRIM: usize = 512;
        const MAX_LINE: usize = 4096;
        if line.len() > MAX_LINE {
            let mut end = MAX_LINE;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
            line.push_str("...");
            line.shrink_to_fit();
        }
        if self.lines.len() >= LIMIT {
            self.lines.drain(..TRIM);
        }
        self.lines.push(line);
        self.selected = Some(self.lines.len() - 1);
        self.revision = self.revision.wrapping_add(1);
    }
}

#[cfg(test)]
#[test]
fn batch411_protocol_log_retains_bounded_recent_lines() {
    let mut log = ProtocolLog::default();
    for i in 0..9000 {
        log.received(&format!("200 line {i}"));
    }
    assert_eq!(log.revision, 9000);
    assert!(log.lines.len() <= 4096);
    assert_eq!(log.lines.last().map(String::as_str), Some("200 line 8999"));
    log.sent("PASS private-password");
    assert!(!log.lines.last().unwrap().contains("private-password"));
    log.sent("pass another-secret");
    assert!(!log.lines.last().unwrap().contains("another-secret"));
    log.sent("ACCT private-account");
    assert!(!log.lines.last().unwrap().contains("private-account"));
    log.sent("CWD folder PASS label");
    assert!(log.lines.last().unwrap().ends_with("CWD folder PASS label"));
    log.received(&"\u{d55c}".repeat(3000));
    assert!(log.lines.last().unwrap().len() <= 4099);
    assert!(log.lines.last().unwrap().ends_with("..."));
    assert_eq!(log.selected, Some(log.lines.len() - 1));
}

thread_local! {
    static PROTOCOL_LOG: std::cell::RefCell<Option<std::sync::Arc<std::sync::Mutex<ProtocolLog>>>> = const { std::cell::RefCell::new(None) };
}

/// Records the FTP control lines `f` sends and receives on this thread into `log` (nothing with None).
pub fn with_protocol_log<R>(
    log: Option<&std::sync::Arc<std::sync::Mutex<ProtocolLog>>>,
    f: impl FnOnce() -> R,
) -> R {
    install_protocol_logger();
    let previous = PROTOCOL_LOG.with(|slot| slot.replace(log.cloned()));
    let result = f();
    PROTOCOL_LOG.with(|slot| *slot.borrow_mut() = previous);
    result
}

fn protocol_log(f: impl FnOnce(&mut ProtocolLog)) {
    PROTOCOL_LOG.with(|slot| {
        if let Some(log) = slot.borrow().as_ref()
            && let Ok(mut log) = log.lock()
        {
            f(&mut log);
        }
    });
}

/// suppaftp logs control lines through the log crate ("CC OUT: command", "CC IN: [bytes]"). They are routed to the log box.
struct SuppaftpLog;
impl log::Log for SuppaftpLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.target().starts_with("suppaftp")
    }
    fn log(&self, record: &log::Record) {
        if !record.target().starts_with("suppaftp")
            || PROTOCOL_LOG.with(|slot| slot.borrow().is_none())
        {
            return;
        }
        let message = record.args().to_string();
        if let Some(command) = message.strip_prefix("CC OUT: ") {
            protocol_log(|log| log.sent(command));
        } else if let Some(bytes) = message.strip_prefix("CC IN: ") {
            let bytes: Vec<u8> = bytes
                .trim_matches(['[', ']'])
                .split(',')
                .filter_map(|b| b.trim().parse().ok())
                .collect();
            let text = String::from_utf8_lossy(&bytes);
            protocol_log(|log| {
                if !std::mem::take(&mut log.skip_received) {
                    log.received(&text);
                }
            });
        } else if message.starts_with("Code parsed from response") {
            protocol_log(|log| log.skip_received = true);
        }
    }
    fn flush(&self) {}
}

fn install_protocol_logger() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if log::set_logger(&SuppaftpLog).is_ok() {
            log::set_max_level(log::LevelFilter::Trace);
        }
    });
}

#[derive(Clone, Default)]
pub struct Config {
    pub name: String,
    pub protocol: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub private_key: PathBuf,
    pub key_passphrase: String,
    pub fingerprint: String,
    pub passive: bool,
    pub encoding_name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub is_symlink: bool,
    /// Last modification time (Unix seconds, UTC). None when the server does not report it.
    pub modified: Option<i64>,
    /// Permission bits (within 0o7777). None when the server does not report them (C# RemoteEntry.PermissionMode).
    pub mode: Option<u32>,
    /// The listing's own permission text: the MLSD "perm" fact ("eldfmcp", "radfw") or the LIST mode column ("drwxr-xr-x").
    /// The original FTP list shows it in the attribute cell (Synapse TFTPListRec.Permission, item +0x74). None for SFTP and DOS listings.
    pub permission: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TransferProgress {
    pub path: String,
    pub bytes: u64,
    pub files: u64,
}

/// Information passed when a tree transfer asks about a name conflict. Original FUN_00467764 (filling TfFileExists): shows the remote size and time,
/// and btnResume is on for FTP when the server accepts REST (Synapse CanResume) and always for SFTP.
pub struct ConflictInfo<'a> {
    /// The remote item (download = source, upload = destination).
    pub remote: &'a RemoteEntry,
    /// Whether the local side is a folder.
    pub local_dir: bool,
    /// True for downloads (remote = source), false for uploads (remote = destination).
    pub remote_is_source: bool,
    pub can_resume: bool,
    /// New name the asking side fills in for "rename" (original FUN_00467658 input window). When empty, a free name like " (1)" is chosen.
    pub new_name: std::cell::RefCell<Option<String>>,
}

/// Original FUN_00467dfc and FUN_00469210: "overwrite if newer" overwrites when the new item's time is later than the existing one, otherwise skips.
/// Unknown times count as 0 (original FILETIME 0).
fn newer_wins(new: Option<i64>, existing: Option<i64>) -> crate::fsops::ConflictChoice {
    if new.unwrap_or(0) > existing.unwrap_or(0) {
        crate::fsops::ConflictChoice::Overwrite
    } else {
        crate::fsops::ConflictChoice::Skip
    }
}

fn local_seconds(meta: &fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .map(|time| filetime::FileTime::from_system_time(time).unix_seconds())
}

trait TransferStream: Read + Write {
    fn data_socket(&self) -> &TcpStream;
    /// A failed transfer must close the actual data socket, not merely
    /// drop a TLS wrapper which may begin a graceful close handshake.
    fn abort(&mut self);
    fn finish_write(&mut self, cancel: &AtomicBool) -> std::io::Result<()> {
        check_cancel_io(cancel)?;
        self.flush()
    }
}

// After TLS close_notify, don't drop a Windows TCP socket with unread
// peer shutdown records/session tickets: Winsock can send RST and discard
// queued upload data. Half-close the write side and drain only transport
// shutdown bytes under a fixed deadline/size cap. No received bytes are
// accepted as file data; the authenticated FTP control reply and SIZE
// check are still required before publication.
fn check_cancel_io(cancel: &AtomicBool) -> std::io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(std::io::Error::other("Transfer cancelled"))
    } else {
        Ok(())
    }
}
fn finish_tls_transport(socket: &TcpStream, cancel: &AtomicBool) -> std::io::Result<()> {
    check_cancel_io(cancel)?;
    socket.shutdown(Shutdown::Write)?;
    let deadline = Instant::now() + TIMEOUT;
    let mut buf = [0u8; 4096];
    let mut total = 0usize;
    let mut reader = socket;
    loop {
        check_cancel_io(cancel)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "FTP TLS data close timed out",
            ));
        }
        socket.set_read_timeout(Some(remaining.min(DATA_CANCEL_POLL)))?;
        match reader.read(&mut buf) {
            Ok(0) => return check_cancel_io(cancel),
            Ok(n) => {
                total += n;
                if total > 64 * 1024 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "FTP TLS shutdown exceeded limit",
                    ));
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

struct Ftp {
    stream: EncodedFtp,
    passive: bool,
    tls: Option<native_tls::TlsConnector>,
    host: String,
    encoding: &'static encoding_rs::Encoding,
    mlsd_supported: bool,
}

enum Wire {
    Plain(TcpStream),
    Secure(Box<native_tls::TlsStream<TcpStream>>),
}
impl Wire {
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            Self::Secure(s) => s.get_ref(),
        }
    }
}
impl Read for Wire {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(bytes),
            Self::Secure(s) => s.read(bytes),
        }
    }
}
impl Write for Wire {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(bytes),
            Self::Secure(s) => s.write(bytes),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Secure(s) => s.flush(),
        }
    }
}
impl TransferStream for Wire {
    fn data_socket(&self) -> &TcpStream {
        self.tcp()
    }
    fn abort(&mut self) {
        let _ = self.tcp().shutdown(Shutdown::Both);
    }
    fn finish_write(&mut self, cancel: &AtomicBool) -> std::io::Result<()> {
        check_cancel_io(cancel)?;
        self.flush()?;
        if let Self::Secure(stream) = self {
            stream.shutdown()?;
            finish_tls_transport(stream.get_ref(), cancel)?;
        }
        check_cancel_io(cancel)
    }
}

// This control transport supplies exact codepage bytes and allows
// cancellation without abandoning a partially parsed TLS/control reply.
struct EncodedFtp {
    control: BufReader<Wire>,
    encoding: &'static encoding_rs::Encoding,
    tls: Option<native_tls::TlsConnector>,
    host: String,
}

const FTP_REPLY_LIMIT: usize = 1024 * 1024;

// Bound the read itself, not only the post-read length. A peer which
// omits the newline must not grow the control buffer without limit.
fn read_reply_line(reader: &mut impl BufRead, bytes: &mut Vec<u8>) -> FtpResult<usize> {
    let remaining = FTP_REPLY_LIMIT
        .checked_sub(bytes.len())
        .ok_or(FtpError::BadResponse)?;
    let count = reader
        .take((remaining + 1) as u64)
        .read_until(b'\n', bytes)
        .map_err(FtpError::ConnectionError)?;
    // read_until also succeeds on EOF after an unterminated fragment.
    // Such a fragment must never acknowledge a command or publish a
    // completed transfer, even if it starts with an expected 226/250.
    if bytes.len() > FTP_REPLY_LIMIT || (count != 0 && bytes.last() != Some(&b'\n')) {
        return Err(FtpError::BadResponse);
    }
    Ok(count)
}

// Append multiline reply rows directly to the response buffer. Retain
// exact byte decoding, line boundaries, reply termination and size limit.
fn read_reply_tail(
    reader: &mut impl BufRead,
    bytes: &mut Vec<u8>,
    terminator: &[u8],
    mut log: impl FnMut(&[u8]),
) -> FtpResult<()> {
    loop {
        let start = bytes.len();
        if read_reply_line(reader, bytes)? == 0 {
            return Err(FtpError::BadResponse);
        }
        let line = &bytes[start..];
        let finished = line.starts_with(terminator);
        log(line);
        if finished {
            return Ok(());
        }
    }
}

#[cfg(test)]
#[test]
fn batch671_reply_tail_preserves_raw_bytes_boundaries_and_limits() {
    let mut reader =
        std::io::Cursor::new(b"first\r\n220-other\r\n\xc7\xd1\xb1\xdb\r\n220 done\r\n200 next\r\n");
    let mut bytes = b"220-start\r\n".to_vec();
    let mut logged = Vec::new();
    read_reply_tail(&mut reader, &mut bytes, b"220 ", |line| {
        logged.push(line.to_vec())
    })
    .unwrap();
    assert_eq!(
        bytes,
        b"220-start\r\nfirst\r\n220-other\r\n\xc7\xd1\xb1\xdb\r\n220 done\r\n"
    );
    assert_eq!(logged.len(), 4);
    assert_eq!(logged[2], b"\xc7\xd1\xb1\xdb\r\n");
    let mut next = String::new();
    reader.read_line(&mut next).unwrap();
    assert_eq!(next, "200 next\r\n");
    let mut truncated = std::io::Cursor::new(b"missing\n");
    assert!(read_reply_tail(&mut truncated, &mut Vec::new(), b"220 ", |_| {}).is_err());
    let mut truncated = std::io::Cursor::new(b"220 done");
    assert!(read_reply_tail(&mut truncated, &mut Vec::new(), b"220 ", |_| {}).is_err());
    let mut oversized = vec![b'x'; FTP_REPLY_LIMIT];
    oversized.extend_from_slice(b"\n220 done\n");
    assert!(
        read_reply_tail(
            &mut std::io::Cursor::new(oversized),
            &mut Vec::new(),
            b"220 ",
            |_| {}
        )
        .is_err()
    );
    let mut reader = BufReader::new(std::io::repeat(b'x'));
    let mut bounded = Vec::new();
    assert!(read_reply_line(&mut reader, &mut bounded).is_err());
    assert_eq!(bounded.len(), FTP_REPLY_LIMIT + 1);
    let mut bytes = b"220-start\r\n".to_vec();
    let mut reader = BufReader::new(std::io::repeat(b'x'));
    assert!(read_reply_tail(&mut reader, &mut bytes, b"220 ", |_| {}).is_err());
    assert_eq!(bytes.len(), FTP_REPLY_LIMIT + 1);
}

#[cfg(test)]
#[test]
#[ignore = "explicit multiline reply allocation measurement"]
fn batch671_reply_tail_benchmark() {
    use std::{hint::black_box, time::Instant};
    let mut payload = b"directory feature entry\r\n".repeat(4096);
    payload.extend_from_slice(b"220 done\r\n");
    for _ in 0..3 {
        let t = Instant::now();
        let mut old_len = 0;
        for _ in 0..50 {
            let mut reader = std::io::Cursor::new(&payload);
            let mut bytes = Vec::new();
            loop {
                let mut line = Vec::new();
                assert_ne!(reader.read_until(b'\n', &mut line).unwrap(), 0);
                let done = line.starts_with(b"220 ");
                bytes.extend_from_slice(&line);
                if done {
                    break;
                }
            }
            assert_eq!(bytes, payload);
            old_len += black_box(bytes.len());
        }
        let before = t.elapsed();
        let t = Instant::now();
        let mut new_len = 0;
        for _ in 0..50 {
            let mut bytes = Vec::new();
            read_reply_tail(
                &mut std::io::Cursor::new(&payload),
                &mut bytes,
                b"220 ",
                |_| {},
            )
            .unwrap();
            assert_eq!(bytes, payload);
            new_len += black_box(bytes.len());
        }
        let after = t.elapsed();
        assert_eq!(new_len, old_len);
        println!(
            "B671 lines=4097 iterations=50 old_us={} new_us={} bytes={new_len}",
            before.as_micros(),
            after.as_micros()
        );
    }
}

impl EncodedFtp {
    fn connect(
        stream: TcpStream,
        config: &Config,
        encoding: &'static encoding_rs::Encoding,
        tls: Option<native_tls::TlsConnector>,
    ) -> Result<Self, String> {
        let mut ftp = Self {
            control: BufReader::new(Wire::Plain(stream)),
            encoding,
            tls: tls.clone(),
            host: config.host.clone(),
        };
        ftp.response(&[Status::Ready]).map_err(err)?;
        if let Some(connector) = tls {
            ftp.custom_command("AUTH TLS", &[Status::AuthOk])
                .map_err(err)?;
            let Wire::Plain(stream) = ftp.control.into_inner() else {
                unreachable!()
            };
            let secure = connector.connect(&config.host, stream).map_err(err)?;
            ftp.control = BufReader::new(Wire::Secure(Box::new(secure)));
            ftp.custom_command("PBSZ 0", &[Status::CommandOk])
                .map_err(err)?;
            ftp.custom_command("PROT P", &[Status::CommandOk])
                .map_err(err)?;
        }
        let user = ftp
            .custom_command(
                &format!("USER {}", config.user),
                &[Status::NeedPassword, Status::LoggedIn],
            )
            .map_err(err)?;
        if user.status == Status::NeedPassword {
            ftp.custom_command(&format!("PASS {}", config.password), &[Status::LoggedIn])
                .map_err(err)?;
        }
        ftp.custom_command("TYPE I", &[Status::CommandOk])
            .map_err(err)?;
        let _ = ftp.custom_command(
            if encoding == encoding_rs::UTF_8 {
                "OPTS UTF8 ON"
            } else {
                "OPTS UTF8 OFF"
            },
            &[Status::CommandOk],
        );
        Ok(ftp)
    }

    fn response(&mut self, expected: &[Status]) -> FtpResult<Response> {
        Self::read_response(&mut self.control, self.encoding, expected)
    }

    fn response_cancel(&mut self, expected: &[Status], cancel: &AtomicBool) -> FtpResult<Response> {
        let mut control =
            PollControl::new(&mut self.control, cancel).map_err(FtpError::ConnectionError)?;
        let result = Self::read_response(&mut control, self.encoding, expected);
        control.complete(result)
    }

    fn read_response(
        control: &mut impl BufRead,
        encoding: &'static encoding_rs::Encoding,
        expected: &[Status],
    ) -> FtpResult<Response> {
        let mut bytes = Vec::new();
        read_reply_line(control, &mut bytes)?;
        if bytes.len() < 4 || !bytes[..3].iter().all(u8::is_ascii_digit) {
            return Err(FtpError::BadResponse);
        }
        protocol_log(|log| log.received(&encoding.decode_without_bom_handling(&bytes).0));
        let code = std::str::from_utf8(&bytes[..3])
            .map_err(|_| FtpError::BadResponse)?
            .parse::<u32>()
            .map_err(|_| FtpError::BadResponse)?;
        if bytes[3] == b'-' {
            let terminator = format!("{code:03} ");
            read_reply_tail(control, &mut bytes, terminator.as_bytes(), |line| {
                protocol_log(|log| log.received(&encoding.decode_without_bom_handling(line).0))
            })?;
        } else if bytes[3] != b' ' {
            return Err(FtpError::BadResponse);
        }
        let text = encoding
            .decode_without_bom_handling_and_without_replacement(&bytes)
            .ok_or(FtpError::BadResponse)?;
        let response = Response::new(Status::from(code), text.into_owned().into_bytes());
        if expected.contains(&response.status) {
            Ok(response)
        } else {
            Err(FtpError::UnexpectedResponse(response))
        }
    }

    fn encode_command<'a>(&self, command: &'a str) -> FtpResult<std::borrow::Cow<'a, [u8]>> {
        if validate_text(command).is_err() {
            return Err(FtpError::BadResponse);
        }
        let (bytes, _, replacement) = self.encoding.encode(command);
        if replacement
            || self
                .encoding
                .decode_without_bom_handling_and_without_replacement(&bytes)
                .as_deref()
                != Some(command)
        {
            return Err(FtpError::ConnectionError(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "FTP text cannot be represented exactly in the selected encoding",
            )));
        }
        Ok(bytes)
    }

    fn custom_command(&mut self, command: &str, expected: &[Status]) -> FtpResult<Response> {
        let bytes = self.encode_command(command)?;
        protocol_log(|log| log.sent(command));
        self.control
            .get_mut()
            .write_all(&bytes)
            .map_err(FtpError::ConnectionError)?;
        self.control
            .get_mut()
            .write_all(b"\r\n")
            .map_err(FtpError::ConnectionError)?;
        self.control
            .get_mut()
            .flush()
            .map_err(FtpError::ConnectionError)?;
        self.response(expected)
    }

    fn command_cancel(
        &mut self,
        command: &str,
        expected: &[Status],
        cancel: &AtomicBool,
    ) -> FtpResult<Response> {
        let bytes = self.encode_command(command)?;
        let mut control =
            PollControl::new(&mut self.control, cancel).map_err(FtpError::ConnectionError)?;
        protocol_log(|log| log.sent(command));
        let result = (|| {
            control
                .write_all(&bytes)
                .map_err(FtpError::ConnectionError)?;
            control
                .write_all(b"\r\n")
                .map_err(FtpError::ConnectionError)?;
            control.flush().map_err(FtpError::ConnectionError)?;
            Self::read_response(&mut control, self.encoding, expected)
        })();
        control.complete(result)
    }
    fn pwd(&mut self) -> FtpResult<String> {
        let response = self
            .custom_command("PWD", &[Status::PathCreated])?
            .as_string()
            .map_err(|_| FtpError::BadResponse)?;
        let mut chars = response
            .split_once('"')
            .ok_or(FtpError::BadResponse)?
            .1
            .chars()
            .peekable();
        let mut path = String::new();
        while let Some(c) = chars.next() {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    path.push('"');
                } else {
                    return Ok(path);
                }
            } else {
                path.push(c);
            }
        }
        Err(FtpError::BadResponse)
    }
    fn cwd(&mut self, path: &str) -> FtpResult<()> {
        self.custom_command(&format!("CWD {path}"), &[Status::RequestedFileActionOk])
            .map(|_| ())
    }
    fn mkdir(&mut self, path: &str) -> FtpResult<()> {
        self.custom_command(
            &format!("MKD {path}"),
            &[Status::PathCreated, Status::RequestedFileActionOk],
        )
        .map(|_| ())
    }
    fn rmdir(&mut self, path: &str) -> FtpResult<()> {
        self.custom_command(&format!("RMD {path}"), &[Status::RequestedFileActionOk])
            .map(|_| ())
    }
    fn rm(&mut self, path: &str) -> FtpResult<()> {
        self.custom_command(&format!("DELE {path}"), &[Status::RequestedFileActionOk])
            .map(|_| ())
    }
    fn quit(&mut self) -> FtpResult<()> {
        self.custom_command("QUIT", &[Status::Closing]).map(|_| ())
    }
    fn rename(&mut self, source: &str, destination: &str) -> FtpResult<()> {
        self.custom_command(&format!("RNFR {source}"), &[Status::RequestFilePending])?;
        self.custom_command(
            &format!("RNTO {destination}"),
            &[Status::RequestedFileActionOk],
        )
        .map(|_| ())
    }
    fn mlst(&mut self, path: Option<&str>) -> FtpResult<String> {
        self.custom_command(
            &format!("MLST {}", path.unwrap_or("")),
            &[Status::RequestedFileActionOk],
        )?
        .as_string()
        .map_err(|_| FtpError::BadResponse)
    }
    fn site(&mut self, command: String) -> FtpResult<Response> {
        self.custom_command(&format!("SITE {command}"), &[Status::CommandOk])
    }
    fn eprt(&mut self, address: SocketAddr) -> FtpResult<()> {
        self.custom_command(
            &format!(
                "EPRT |{}|{}|{}|",
                if address.is_ipv4() { 1 } else { 2 },
                address.ip(),
                address.port()
            ),
            &[Status::CommandOk],
        )
        .map(|_| ())
    }
    fn passive_data(&mut self, command: &str) -> FtpResult<Wire> {
        self.passive_data_impl(command, None)
    }
    fn passive_data_impl(&mut self, command: &str, cancel: Option<&AtomicBool>) -> FtpResult<Wire> {
        let command_request = |ftp: &mut Self, command: &str, expected: &[Status]| {
            if let Some(cancel) = cancel {
                ftp.command_cancel(command, expected, cancel)
            } else {
                ftp.custom_command(command, expected)
            }
        };
        let mut address = self
            .control
            .get_ref()
            .tcp()
            .peer_addr()
            .map_err(FtpError::ConnectionError)?;
        let port = if address.is_ipv6() {
            let response = command_request(self, "EPSV", &[Status::ExtendedPassiveMode])?
                .as_string()
                .map_err(|_| FtpError::BadResponse)?;
            let inner = response
                .split_once('(')
                .and_then(|p| p.1.split_once(')'))
                .ok_or(FtpError::BadResponse)?
                .0;
            parse_epsv_port(inner)?
        } else {
            let response = command_request(self, "PASV", &[Status::PassiveMode])?
                .as_string()
                .map_err(|_| FtpError::BadResponse)?;
            let inner = response
                .split_once('(')
                .and_then(|p| p.1.split_once(')'))
                .ok_or(FtpError::BadResponse)?
                .0;
            parse_pasv_port(inner)?
        };
        address.set_port(port);
        let data =
            TcpStream::connect_timeout(&address, TIMEOUT).map_err(FtpError::ConnectionError)?;
        set_timeout(&data).map_err(|e| FtpError::ConnectionError(std::io::Error::other(e)))?;
        command_request(self, command, &[Status::AboutToSend, Status::AlreadyOpen])?;
        match &self.tls {
            Some(connector) => connect_active_tls(connector, &self.host, data, cancel)
                .map(|stream| Wire::Secure(Box::new(stream)))
                .map_err(|e| FtpError::SecureError(e.message)),
            None => Ok(Wire::Plain(data)),
        }
    }
    fn listing(&mut self, command: &str) -> FtpResult<Vec<String>> {
        let mut data = self.passive_data(command)?;
        let mut bytes = Vec::new();
        data.read_to_end(&mut bytes)
            .map_err(FtpError::ConnectionError)?;
        drop(data);
        self.response(&[Status::ClosingDataConnection, Status::RequestedFileActionOk])?;
        let text = self
            .encoding
            .decode_without_bom_handling_and_without_replacement(&bytes)
            .ok_or(FtpError::BadResponse)?;
        Ok(text
            .split_terminator('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
            .filter(|line| !line.is_empty())
            .collect())
    }
    fn list(&mut self, path: Option<&str>) -> FtpResult<Vec<String>> {
        self.listing(&format!(
            "LIST{}",
            path.map(|p| format!(" {p}")).unwrap_or_default()
        ))
    }
    fn mlsd(&mut self, path: Option<&str>) -> FtpResult<Vec<String>> {
        self.listing(&format!(
            "MLSD{}",
            path.map(|p| format!(" {p}")).unwrap_or_default()
        ))
    }
}

// The data endpoint is always the authenticated control peer's address,
// not an arbitrary address supplied by a PASV reply (NAT/bounce guard).
fn parse_pasv_port(value: &str) -> FtpResult<u16> {
    let mut parts = value.split(',');
    let mut octets = [0u8; 6];
    for octet in &mut octets {
        let part = parts.next().ok_or(FtpError::BadResponse)?.trim();
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(FtpError::BadResponse);
        }
        *octet = part.parse().map_err(|_| FtpError::BadResponse)?;
    }
    let port = u16::from_be_bytes([octets[4], octets[5]]);
    if parts.next().is_some() || port == 0 {
        return Err(FtpError::BadResponse);
    }
    Ok(port)
}

// RFC 2428: the EPSV delimiter may be any printable ASCII character.
// Validate the whole tuple rather than extracting an unrelated field.
fn parse_epsv_port(value: &str) -> FtpResult<u16> {
    let bytes = value.as_bytes();
    if bytes.len() < 5
        || !(33..=126).contains(&bytes[0])
        || bytes[..3] != [bytes[0]; 3]
        || bytes[bytes.len() - 1] != bytes[0]
    {
        return Err(FtpError::BadResponse);
    }
    let digits = &value[3..value.len() - 1];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit() && b != bytes[0]) {
        return Err(FtpError::BadResponse);
    }
    let port = digits.parse::<u16>().map_err(|_| FtpError::BadResponse)?;
    if port == 0 {
        return Err(FtpError::BadResponse);
    }
    Ok(port)
}

#[test]
fn ftp_passive_endpoint_and_complete_reply_validation() {
    assert_eq!(parse_pasv_port("127,0,0,1, 21, 42").unwrap(), 5418);
    for bad in [
        "127,0,0,1,0,0",
        "127,0,0,256,1,1",
        "127,0,0,1,1,1,2",
        "127,0,0,1,+1,1",
    ] {
        assert!(parse_pasv_port(bad).is_err(), "{bad}");
    }
    for good in ["|||5418|", "!!!5418!", "###5418#"] {
        assert_eq!(parse_epsv_port(good).unwrap(), 5418);
    }
    for bad in [
        "|||0|",
        "|||65536|",
        "|!|5418|",
        "|||5418!",
        "|||54|18|",
        "|||+5418|",
        "|||5418",
        "111111",
    ] {
        assert!(parse_epsv_port(bad).is_err(), "{bad}");
    }
    for reply in [
        b"226 transfer complete".as_slice(),
        b"226-first\r\n226 complete",
        b"250 ok",
    ] {
        assert!(
            EncodedFtp::read_response(
                &mut std::io::Cursor::new(reply),
                encoding_rs::UTF_8,
                &[Status::ClosingDataConnection, Status::RequestedFileActionOk]
            )
            .is_err()
        );
    }
    assert!(
        EncodedFtp::read_response(
            &mut std::io::Cursor::new(b"226 complete\r\n"),
            encoding_rs::UTF_8,
            &[Status::ClosingDataConnection]
        )
        .is_ok()
    );
}

impl EncodedFtp {
    fn get_ref(&self) -> &TcpStream {
        self.control.get_ref().tcp()
    }
    fn size_cancel(&mut self, path: &str, cancel: &AtomicBool) -> FtpResult<usize> {
        let response = self
            .command_cancel(&format!("SIZE {path}"), &[Status::File], cancel)?
            .as_string()
            .map_err(|_| FtpError::BadResponse)?;
        response
            .get(3..)
            .ok_or(FtpError::BadResponse)?
            .trim()
            .parse()
            .map_err(|_| FtpError::BadResponse)
    }
    fn rest_cancel(&mut self, offset: u64, cancel: &AtomicBool) -> FtpResult<()> {
        self.command_cancel(
            &format!("REST {offset}"),
            &[Status::RequestFilePending],
            cancel,
        )
        .map(|_| ())
    }
    fn mtime_cancel(&mut self, path: &str, cancel: &AtomicBool) -> FtpResult<i64> {
        let response = self
            .command_cancel(&format!("MDTM {path}"), &[Status::File], cancel)?
            .as_string()
            .map_err(|_| FtpError::BadResponse)?;
        let timestamp = response.get(3..).ok_or(FtpError::BadResponse)?.trim();
        chrono::NaiveDateTime::parse_from_str(timestamp, "%Y%m%d%H%M%S")
            .map(|time| time.and_utc().timestamp())
            .map_err(|_| FtpError::BadResponse)
    }
    fn set_mtime_cancel(&mut self, path: &str, seconds: i64, cancel: &AtomicBool) -> FtpResult<()> {
        let time = chrono::DateTime::from_timestamp(seconds, 0).ok_or(FtpError::BadResponse)?;
        self.command_cancel(
            &format!("MFMT {} {path}", time.format("%Y%m%d%H%M%S")),
            &[
                Status::File,
                Status::CommandOk,
                Status::RequestedFileActionOk,
            ],
            cancel,
        )
        .map(|_| ())
    }
    /// REST n (350): the next RETR/STOR starts at byte n. Same as Synapse TFTPSend.InternalRetr/InternalStor (RestoreAt > 0).
    fn rest(&mut self, offset: u64) -> FtpResult<()> {
        self.custom_command(&format!("REST {offset}"), &[Status::RequestFilePending])
            .map(|_| ())
    }
    fn data(
        &mut self,
        verb: &str,
        path: &str,
        cancel: &AtomicBool,
    ) -> Result<Box<dyn TransferStream>, String> {
        Ok(Box::new(
            self.passive_data_impl(&format!("{verb} {path}"), Some(cancel))
                .map_err(err)?,
        ))
    }
    fn finalize_retr_stream(&mut self, data: impl Read) -> FtpResult<()> {
        drop(data);
        self.response(&[Status::ClosingDataConnection, Status::RequestedFileActionOk])
            .map(|_| ())
    }
    fn finalize_retr_cancel(
        &mut self,
        data: Box<dyn TransferStream>,
        cancel: &AtomicBool,
    ) -> FtpResult<()> {
        drop(data);
        check_cancel_io(cancel).map_err(FtpError::ConnectionError)?;
        self.response_cancel(
            &[Status::ClosingDataConnection, Status::RequestedFileActionOk],
            cancel,
        )
        .map(|_| ())
    }
    fn finalize_put_stream(
        &mut self,
        mut data: Box<dyn TransferStream>,
        cancel: &AtomicBool,
    ) -> FtpResult<()> {
        if let Err(error) = data.finish_write(cancel) {
            data.abort();
            return Err(FtpError::ConnectionError(error));
        }
        drop(data);
        check_cancel_io(cancel).map_err(FtpError::ConnectionError)?;
        self.response_cancel(
            &[Status::ClosingDataConnection, Status::RequestedFileActionOk],
            cancel,
        )
        .map(|_| ())
    }
}

enum Backend {
    Ftp(Box<Ftp>),
    Sftp {
        sftp: Sftp,
        session: Session,
        // Same TCP connection, not another SSH session. A stalled
        // libssh2 operation must be interruptible before dropping its
        // file handle (whose destructor otherwise closes in blocking mode).
        transport: TcpStream,
    },
}

/// A session belongs to one worker. Failed FTP transfers invalidate the session
/// because an unread completion reply could otherwise be used for the next command.
pub struct Client {
    backend: Option<Backend>,
    warnings: Vec<String>,
    browse_config: Option<BrowseConfig>,
    browse_epoch: u64,
    browse_cwd: Option<String>,
}

/// Runtime-only credentials for a single pane session. Never serialize or
/// reuse across sites; erase the retained authentication secrets on drop.
struct BrowseConfig(Config);
impl Drop for BrowseConfig {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.0.password.zeroize();
        self.0.key_passphrase.zeroize();
    }
}

struct BrowseFailure {
    message: String,
    retry: bool,
    ftp_status: Option<u32>,
}
impl From<String> for BrowseFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            retry: false,
            ftp_status: None,
        }
    }
}
impl From<&str> for BrowseFailure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}
impl BrowseFailure {
    fn io(e: std::io::Error) -> Self {
        use std::io::ErrorKind::*;
        let retry = matches!(
            e.kind(),
            ConnectionReset
                | ConnectionAborted
                | BrokenPipe
                | NotConnected
                | TimedOut
                | WouldBlock
                | UnexpectedEof
                | NetworkUnreachable
                | HostUnreachable
        );
        Self {
            message: e.to_string(),
            retry,
            ftp_status: None,
        }
    }
    fn ftp(e: FtpError) -> Self {
        let message = e.to_string();
        match e {
            FtpError::ConnectionError(io) => Self {
                message,
                ..Self::io(io)
            },
            FtpError::UnexpectedResponse(response) => {
                let status = response.status as u32;
                Self {
                    message,
                    retry: status == 421,
                    ftp_status: Some(status),
                }
            }
            _ => message.into(),
        }
    }
    fn ssh(e: ssh2::Error) -> Self {
        // libssh2 transport/timeout errors; exclude authentication, host
        // verification, permission, missing path and malformed listing.
        let retry = matches!(
            e.code(),
            ssh2::ErrorCode::Session(-7 | -9 | -13 | -26 | -30 | -43)
                | ssh2::ErrorCode::SFTP(6 | 7)
        );
        Self {
            message: e.to_string(),
            retry,
            ftp_status: None,
        }
    }
    fn disconnected(message: &str) -> Self {
        Self {
            message: message.into(),
            retry: true,
            ftp_status: None,
        }
    }
}

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn validate_text(value: &str) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        Err("Remote paths and commands cannot contain control characters".into())
    } else {
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<(), String> {
    validate_text(name)?;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\u{fffd}')
    {
        Err(format!("Unsafe or undecodable remote entry name: {name:?}"))
    } else {
        Ok(())
    }
}

fn validate_local_name(name: &str) -> Result<(), String> {
    validate_name(name)?;
    if crate::names::is_reserved_device_name(name)
        || name.ends_with([' ', '.'])
        || name.chars().any(|c| "\\:<>\"|?*".contains(c))
    {
        return Err(format!(
            "Remote name cannot be represented exactly as a Windows filename: {name:?}"
        ));
    }
    Ok(())
}

fn local_regular_metadata(path: &Path) -> Result<fs::Metadata, String> {
    let meta = fs::symlink_metadata(path).map_err(err)?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "Symbolic links are not followed: {}",
            path.display()
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(format!(
                "Reparse points are not followed: {}",
                path.display()
            ));
        }
    }
    Ok(meta)
}

/// Proofs belong only to successfully committed uploads. A cut never
/// authorizes recursive deletion of a live local tree, nor deletion after
/// a skipped or unverified resumed transfer.
#[derive(Default)]
pub struct UploadedSources {
    entries: Vec<UploadedSource>,
    incomplete: bool,
    // A later overwrite must not authorize deleting two sources that
    // were uploaded to the same destination in one cut queue.
    destinations: std::collections::BTreeMap<String, (usize, bool)>,
    upload_id: usize,
}

struct UploadedSource {
    path: PathBuf,
    identity: (u32, u64, u64),
    file: Option<UploadedFile>,
}

struct UploadedFile {
    len: u64,
    modified: Option<SystemTime>,
    digest: [u8; 32],
}

/// For a destructive upload, hash the actual bytes read by the transfer
/// while holding a single no-follow, read-only sharing handle.
pub struct MoveUploadReader {
    input: File,
    path: PathBuf,
    identity: (u32, u64, u64),
    len: u64,
    modified: Option<SystemTime>,
    count: u64,
    digest: Sha256,
}

impl MoveUploadReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        let input = open_resume_local(path, false)?;
        let meta = input.metadata().map_err(err)?;
        let identity = crate::fsops::file_object_identity(&input)
            .ok_or("Move upload source identity is unavailable; use Copy instead")?;
        Ok(Self {
            input,
            path: path.to_owned(),
            identity,
            len: meta.len(),
            modified: meta.modified().ok(),
            count: 0,
            digest: Sha256::new(),
        })
    }

    /// Call only after the remote payload has been successfully committed.
    pub fn committed(self, proofs: &mut UploadedSources) -> Result<(), String> {
        let meta = self.input.metadata().map_err(err)?;
        if self.count != self.len
            || meta.len() != self.len
            || meta.modified().ok() != self.modified
            || crate::fsops::file_object_identity(&self.input) != Some(self.identity)
        {
            return Err(format!(
                "Uploaded source changed; original retained: {}",
                self.path.display()
            ));
        }
        proofs.entries.push(UploadedSource {
            path: self.path,
            identity: self.identity,
            file: Some(UploadedFile {
                len: self.len,
                modified: self.modified,
                digest: self.digest.finalize().into(),
            }),
        });
        Ok(())
    }
}

impl Read for MoveUploadReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = self.input.read(buf)?;
        self.count = self
            .count
            .checked_add(count as u64)
            .ok_or_else(|| std::io::Error::other("Move upload size overflow"))?;
        self.digest.update(&buf[..count]);
        Ok(count)
    }
}

enum UploadInput {
    Copy(File),
    Move(MoveUploadReader),
}
impl Read for UploadInput {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Copy(file) => file.read(buf),
            Self::Move(file) => file.read(buf),
        }
    }
}

/// Keep the ordinary local file pinned throughout the resumed transfer.
fn open_resume_local(path: &Path, writing: bool) -> Result<File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_READ,
    };
    crate::fsops::ensure_plain_path(path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(writing)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN)
        .open(path)
        .map_err(err)?;
    let meta = file.metadata().map_err(err)?;
    if !meta.is_file() || crate::fsops::is_reparse(&meta) {
        return Err("Resume requires an ordinary local file".into());
    }
    Ok(file)
}

/// Compare the actual existing prefix, leaving both streams at the
/// first missing byte. No writes happen until every byte matches.
fn verify_resume_prefix(
    local: &mut impl Read,
    remote: &mut impl Read,
    length: u64,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(u64),
) -> Result<(), String> {
    check_cancel(cancel)?;
    let capacity = length.clamp(1, 128 * 1024) as usize;
    let mut local_bytes = vec![0; capacity];
    let mut remote_bytes = vec![0; capacity];
    let mut remaining = length;
    let mut last_report = None::<Instant>;
    while remaining != 0 {
        check_cancel(cancel)?;
        let count = remaining.min(capacity as u64) as usize;
        local.read_exact(&mut local_bytes[..count]).map_err(err)?;
        remote.read_exact(&mut remote_bytes[..count]).map_err(err)?;
        if local_bytes[..count] != remote_bytes[..count] {
            return Err("Resume prefix differs; existing partial file was not changed. Choose Overwrite to restart.".into());
        }
        remaining -= count as u64;
        let now = Instant::now();
        if last_report.is_none_or(|last| now.duration_since(last) >= Duration::from_millis(100))
            || remaining == 0
        {
            report(length - remaining);
            check_cancel(cancel)?;
            last_report = Some(now);
        }
    }
    check_cancel(cancel)
}

/// An upload partial must end exactly at the verified offset.
fn verify_upload_prefix(
    local: &mut impl Read,
    remote: &mut impl Read,
    length: u64,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(u64),
) -> Result<(), String> {
    verify_resume_prefix(local, remote, length, cancel, report)?;
    if resume_stream_eof(remote, cancel)? {
        Ok(())
    } else {
        Err("Remote partial file grew during prefix verification; no bytes appended".into())
    }
}

fn resume_stream_eof(remote: &mut impl Read, cancel: &AtomicBool) -> Result<bool, String> {
    let mut extra = [0];
    loop {
        check_cancel(cancel)?;
        match remote.read(&mut extra) {
            Ok(count) => {
                check_cancel(cancel)?;
                return Ok(count == 0);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(err(e)),
        }
    }
}

/// Bound writes by the advertised size; restore the previous length
/// when a clean data stream contradicts its size. Interrupted transfers
/// retain received partial bytes, which the next resume must verify.
fn resume_download_stream(
    remote: &mut impl Read,
    output: &mut File,
    offset: u64,
    size: Option<u64>,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(u64),
) -> Result<u64, String> {
    verify_resume_prefix(output, remote, offset, cancel, report)?;
    if let Some(size) = size {
        let remaining = size
            .checked_sub(offset)
            .ok_or("Local partial file is larger than the remote file")?;
        let copied = copy_cancel_reporting(
            &mut (&mut *remote).take(remaining),
            output,
            cancel,
            offset,
            Some(remaining),
            report,
        )?;
        if copied != remaining || !resume_stream_eof(remote, cancel)? {
            let message = "Resumed download size did not match remote file";
            return Err(
                match output.set_len(offset).and_then(|_| output.sync_all()) {
                    Ok(()) => format!("{message}; original partial length restored"),
                    Err(error) => {
                        format!("{message}; restoring original partial length failed: {error}")
                    }
                },
            );
        }
        Ok(copied)
    } else {
        copy_cancel_reporting(remote, output, cancel, offset, None, report)
    }
}

fn move_directory_handle(path: &Path, deleting: bool) -> Result<File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    crate::fsops::ensure_plain_path(path)?;
    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | if deleting { DELETE } else { 0 })
        .share_mode(
            FILE_SHARE_READ | FILE_SHARE_WRITE | if deleting { 0 } else { FILE_SHARE_DELETE },
        )
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(err)?;
    let meta = handle.metadata().map_err(err)?;
    if !meta.is_dir() || crate::fsops::is_reparse(&meta) {
        return Err(format!("Move upload directory changed: {}", path.display()));
    }
    Ok(handle)
}

impl UploadedSources {
    fn begin_upload(&mut self) -> Result<(), String> {
        self.upload_id = self
            .upload_id
            .checked_add(1)
            .ok_or("Upload queue overflow")?;
        Ok(())
    }

    fn claim_destination(&mut self, path: &str, merged_directory: bool) -> Result<(), String> {
        let mut key = String::new();
        for component in path.split('/').filter(|part| !part.is_empty()) {
            if matches!(component, "." | "..") || component.ends_with([' ', '.']) {
                return Err("Ambiguous move upload destination".into());
            }
            key.push('/');
            key.push_str(&component.to_lowercase());
        }
        if key.is_empty() {
            return Err("Move upload destination has no name".into());
        }
        let conflict =
            || format!("Move upload destinations overlap; original cut items retained: {path}");
        if self.destinations.contains_key(&key) {
            return Err(conflict());
        }
        let descendant = format!("{key}/");
        if self
            .destinations
            .range(descendant.clone()..)
            .next()
            .is_some_and(|(candidate, _)| candidate.starts_with(&descendant))
        {
            return Err(conflict());
        }
        let mut parent = key.as_str();
        while let Some((ancestor, _)) = parent.rsplit_once('/') {
            if ancestor.is_empty() {
                break;
            }
            if let Some((owner, merged)) = self.destinations.get(ancestor) {
                if *owner != self.upload_id || !merged {
                    return Err(conflict());
                }
            }
            parent = ancestor;
        }
        self.destinations
            .insert(key, (self.upload_id, merged_directory));
        Ok(())
    }

    pub fn retain_sources(&mut self) {
        self.incomplete = true;
    }

    pub fn record_directory(&mut self, path: &Path) -> Result<(), String> {
        let dir = move_directory_handle(path, false)?;
        let identity = crate::fsops::file_object_identity(&dir)
            .ok_or("Move upload directory identity is unavailable; use Copy instead")?;
        self.entries.push(UploadedSource {
            path: path.to_owned(),
            identity,
            file: None,
        });
        Ok(())
    }

    /// All uploads must succeed before removal starts. Check directory
    /// identity first; delete leaves by their verified locked handles and
    /// remove directories only when empty. Newly created children survive.
    pub fn remove_after_upload(self, cancel: &AtomicBool) -> Result<(), String> {
        if self.incomplete {
            return Err("Upload was skipped or incomplete; original cut items preserved".into());
        }
        let changed = |path: &Path| {
            format!(
                "Uploaded source changed; original retained: {}",
                path.display()
            )
        };
        for entry in self.entries.iter().filter(|entry| entry.file.is_none()) {
            check_cancel(cancel)?;
            let dir = move_directory_handle(&entry.path, false)?;
            if crate::fsops::file_object_identity(&dir) != Some(entry.identity) {
                return Err(changed(&entry.path));
            }
        }
        let mut buffer = Vec::new();
        for entry in self.entries.into_iter().rev() {
            check_cancel(cancel)?;
            crate::fsops::ensure_plain_path(&entry.path)?;
            if let Some(proof) = entry.file {
                let (mut input, delete_right) =
                    crate::fsops::open_transfer_source(&entry.path, proof.len, true)?;
                delete_right.as_ref().map_err(Clone::clone)?;
                let meta = input.metadata().map_err(err)?;
                if crate::fsops::file_object_identity(&input) != Some(entry.identity)
                    || meta.len() != proof.len
                    || meta.modified().ok() != proof.modified
                {
                    return Err(changed(&entry.path));
                }
                let capacity = proof.len.clamp(1, 1024 * 1024) as usize;
                if buffer.len() < capacity {
                    buffer.resize(capacity, 0);
                }
                let mut digest = Sha256::new();
                let mut remaining = proof.len;
                while remaining != 0 {
                    check_cancel(cancel)?;
                    let count = remaining.min(capacity as u64) as usize;
                    input.read_exact(&mut buffer[..count]).map_err(err)?;
                    digest.update(&buffer[..count]);
                    remaining -= count as u64;
                }
                let actual: [u8; 32] = digest.finalize().into();
                if actual != proof.digest {
                    return Err(changed(&entry.path));
                }
                check_cancel(cancel)?;
                crate::fsops::finish_transfer_source(input, &entry.path, delete_right)?;
            } else {
                let dir = move_directory_handle(&entry.path, true)?;
                if crate::fsops::file_object_identity(&dir) != Some(entry.identity) {
                    return Err(changed(&entry.path));
                }
                check_cancel(cancel)?;
                // Windows rejects disposition of a nonempty directory.
                crate::fsops::finish_transfer_source(dir, &entry.path, Ok(()))?;
            }
        }
        Ok(())
    }
}

struct LocalTree(PathBuf);
impl Drop for LocalTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn remote_child(parent: &str, name: &str) -> String {
    let mut path = String::with_capacity(parent.len() + name.len() + 1);
    path.push_str(parent);
    if !parent.ends_with('/') {
        path.push('/');
    }
    path.push_str(name);
    path
}

fn unique_local_path(destination: &Path) -> Result<PathBuf, String> {
    let parent = destination.parent().unwrap_or(Path::new("."));
    let name = destination
        .file_name()
        .ok_or("Missing destination name")?
        .to_string_lossy();
    for number in 1..100_000 {
        let candidate = parent.join(format!("{name} ({number})"));
        if fs::symlink_metadata(&candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err("Could not choose an unused local name".into())
}

fn sftp_path(path: &str) -> Result<&Path, String> {
    validate_text(path)?;
    // ssh2 on Windows rewrites backslash to slash. Reject instead of silently
    // accessing a different server object. Do not use Windows path normalization.
    if cfg!(windows) && path.contains('\\') {
        return Err("Literal backslash in SFTP paths is unsupported on Windows by ssh2".into());
    }
    Ok(Path::new(path))
}

fn normalize_fingerprint(value: &str) -> Result<String, String> {
    let value = value.trim();
    let digest = value
        .strip_prefix("SHA256:")
        .ok_or("Expected SHA256 host fingerprint")?;
    let decoded = STANDARD_NO_PAD
        .decode(digest)
        .or_else(|_| STANDARD.decode(digest))
        .map_err(|_| "Invalid SHA256 host fingerprint")?;
    if decoded.len() != 32 {
        return Err("SHA256 host fingerprint must contain 32 bytes".into());
    }
    Ok(format!("SHA256:{}", STANDARD_NO_PAD.encode(decoded)))
}

fn trusted_fingerprint(expected: &str, candidate: &str) -> bool {
    let Ok(expected) = normalize_fingerprint(expected) else {
        return false;
    };
    // Both canonical SHA256 values have fixed length. No data-dependent early exit.
    expected
        .as_bytes()
        .iter()
        .zip(candidate.as_bytes())
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
        && expected.len() == candidate.len()
}

fn socket(host: &str, port: u16) -> Result<TcpStream, String> {
    let mut last = "Host did not resolve to an address".to_owned();
    let deadline = Instant::now() + TIMEOUT;
    for address in (host, port).to_socket_addrs().map_err(err)? {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&address, remaining) {
            Ok(stream) => {
                set_timeout(&stream)?;
                stream.set_nodelay(true).map_err(err)?;
                return Ok(stream);
            }
            Err(error) => last = error.to_string(),
        }
    }
    Err(last)
}

fn set_timeout(stream: &TcpStream) -> Result<(), String> {
    // Windows accepted sockets inherit the listener's nonblocking mode.
    stream.set_nonblocking(false).map_err(err)?;
    stream.set_read_timeout(Some(TIMEOUT)).map_err(err)?;
    stream.set_write_timeout(Some(TIMEOUT)).map_err(err)
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Transfer cancelled".into())
    } else {
        Ok(())
    }
}

/// Active FTP may wait for a server callback before any payload I/O
/// exists. Keep that wait cancellable, including the TLS handshake.
/// Control-channel commands and passive SDK setup retain their own
/// existing deadlines.
fn accept_active_peer(
    listener: &TcpListener,
    peer: std::net::IpAddr,
    cancel: Option<&AtomicBool>,
) -> Result<TcpStream, BrowseFailure> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(cancel) = cancel {
            check_cancel(cancel)?;
        }
        match listener.accept() {
            Ok((stream, address)) if address.ip() == peer => return Ok(stream),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(BrowseFailure::io(e)),
        }
        if Instant::now() >= deadline {
            return Err(BrowseFailure::disconnected(
                "Active FTP data accept timed out",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn connect_active_tls(
    connector: &native_tls::TlsConnector,
    host: &str,
    socket: TcpStream,
    cancel: Option<&AtomicBool>,
) -> Result<native_tls::TlsStream<TcpStream>, BrowseFailure> {
    let Some(cancel) = cancel else {
        return connector
            .connect(host, socket)
            .map_err(err)
            .map_err(Into::into);
    };
    check_cancel(cancel)?;
    socket.set_nonblocking(true).map_err(BrowseFailure::io)?;
    let deadline = Instant::now() + TIMEOUT;
    let mut result = connector.connect(host, socket);
    loop {
        check_cancel(cancel)?;
        match result {
            Ok(stream) => {
                set_timeout(stream.get_ref())?;
                return Ok(stream);
            }
            Err(native_tls::HandshakeError::WouldBlock(handshake)) => {
                if Instant::now() >= deadline {
                    return Err(BrowseFailure::disconnected(
                        "Active FTPS data handshake timed out",
                    ));
                }
                // Either direction may be pending inside TLS. Retry the
                // same state machine after a bounded wait, never restart
                // certificate verification or create a second connection.
                std::thread::sleep(Duration::from_millis(10));
                check_cancel(cancel)?;
                result = handshake.handshake();
            }
            Err(error) => return Err(err(error).into()),
        }
    }
}

/// Poll the established data transport, not the FTP control channel.
/// SChannel retains pending encrypted output across WouldBlock; retry
/// the identical buffer until accepted. Never retry a terminal timeout
/// or a partially completed write_all. Restore blocking mode before
/// normal protocol/TLS completion. No duplicate sockets or helper threads.
const DATA_CANCEL_POLL: Duration = Duration::from_millis(20);

/// Keep the existing buffered control parser alive while polling the
/// underlying transport. Never restart a partially consumed response
/// or re-send a command after WouldBlock.
struct PollControl<'a> {
    inner: &'a mut BufReader<Wire>,
    cancel: &'a AtomicBool,
    deadline: Instant,
    polling: bool,
}
impl<'a> PollControl<'a> {
    fn new(inner: &'a mut BufReader<Wire>, cancel: &'a AtomicBool) -> std::io::Result<Self> {
        check_cancel_io(cancel)?;
        inner.get_ref().tcp().set_nonblocking(true)?;
        Ok(Self {
            inner,
            cancel,
            deadline: Instant::now() + TIMEOUT,
            polling: true,
        })
    }
    fn retry<T>(
        &mut self,
        reading: bool,
        mut op: impl FnMut(&mut BufReader<Wire>) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        loop {
            check_cancel_io(self.cancel)?;
            if Instant::now() >= self.deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "FTP control response timed out",
                ));
            }
            match op(self.inner) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let before = Instant::now();
                    wait_data_ready(
                        self.inner.get_ref().tcp(),
                        reading,
                        self.deadline.saturating_duration_since(before),
                    );
                    if before.elapsed() < Duration::from_millis(1) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
    fn restore(&mut self) -> std::io::Result<()> {
        if self.polling {
            self.inner.get_ref().tcp().set_nonblocking(false)?;
            self.polling = false;
        }
        Ok(())
    }
    fn complete<T>(&mut self, result: FtpResult<T>) -> FtpResult<T> {
        let restored = self.restore().map_err(FtpError::ConnectionError);
        check_cancel_io(self.cancel).map_err(FtpError::ConnectionError)?;
        result.and_then(|value| restored.map(|_| value))
    }
}
impl Drop for PollControl<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}
impl BufRead for PollControl<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        // The first fill establishes the buffer without consuming it.
        // On EOF avoid a second read; otherwise the second call is
        // guaranteed to return already buffered bytes.
        let len = self.retry(true, |reader| reader.fill_buf().map(|bytes| bytes.len()))?;
        if len == 0 {
            Ok(&[])
        } else {
            self.inner.fill_buf()
        }
    }
    fn consume(&mut self, count: usize) {
        self.inner.consume(count);
    }
}
impl Read for PollControl<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let available = self.fill_buf()?;
        let n = available.len().min(bytes.len());
        bytes[..n].copy_from_slice(&available[..n]);
        self.consume(n);
        Ok(n)
    }
}
impl Write for PollControl<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.retry(false, |reader| reader.get_mut().write(bytes))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.retry(false, |reader| reader.get_mut().flush())
    }
}

#[cfg(test)]
#[test]
fn ftp_control_poll_preserves_fragmented_replies_and_interrupts_partial_line() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    for cancelled in [false, true] {
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        set_timeout(&socket).unwrap();
        set_timeout(&peer).unwrap();
        let mut reader = BufReader::new(Wire::Plain(socket));
        let cancel = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                peer.write_all(b"220-first\r\nfragment").unwrap();
                std::thread::sleep(Duration::from_millis(65));
                if cancelled {
                    cancel.store(true, Ordering::Relaxed);
                } else {
                    peer.write_all(b"ed\r\n220 done\r\n200 next\r\n").unwrap();
                }
            });
            let start = Instant::now();
            let mut polling = PollControl::new(&mut reader, &cancel).unwrap();
            let reply =
                EncodedFtp::read_response(&mut polling, encoding_rs::UTF_8, &[Status::Ready]);
            let reply = polling.complete(reply);
            drop(polling);
            if cancelled {
                assert!(reply.unwrap_err().to_string().contains("cancelled"));
                assert!(start.elapsed() < Duration::from_secs(1));
            } else {
                assert_eq!(
                    reply.unwrap().body,
                    b"220-first\r\nfragmented\r\n220 done\r\n"
                );
                let next = EncodedFtp::read_response(
                    &mut reader,
                    encoding_rs::UTF_8,
                    &[Status::CommandOk],
                )
                .unwrap();
                assert_eq!(next.body, b"200 next\r\n");
            }
            server.join().unwrap();
        });
    }
}

/// Wait for the actual transport to become ready instead of sleeping
/// through every short burst of backpressure. TLS may internally need
/// the other direction: a bounded wait always returns to its state machine.
fn wait_data_ready(socket: &TcpStream, reading: bool, remaining: Duration) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{POLLRDNORM, POLLWRNORM, WSAPOLLFD, WSAPoll};
        let mut fd = WSAPOLLFD {
            fd: socket.as_raw_socket() as usize,
            events: if reading { POLLRDNORM } else { POLLWRNORM },
            revents: 0,
        };
        let ms = remaining.min(DATA_CANCEL_POLL).as_millis().max(1) as i32;
        let n = unsafe { WSAPoll(&mut fd, 1, ms) };
        if n >= 0 {
            return;
        }
    }
    #[cfg(not(windows))]
    let _ = (socket, reading, remaining);
    std::thread::sleep(Duration::from_millis(2));
}
struct PollData<'a> {
    inner: &'a mut Box<dyn TransferStream>,
    cancel: &'a AtomicBool,
    polling: bool,
}
impl PollData<'_> {
    fn retry<T>(
        &mut self,
        reading: bool,
        mut op: impl FnMut(&mut Box<dyn TransferStream>) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        if !self.polling {
            return op(self.inner);
        }
        let deadline = Instant::now() + TIMEOUT;
        let mut instant_wakes = 0;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(std::io::Error::other("Transfer cancelled"));
            }
            match op(self.inner) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "FTP data transfer timed out",
                        ));
                    }
                    let before = Instant::now();
                    wait_data_ready(
                        self.inner.data_socket(),
                        reading,
                        deadline.saturating_duration_since(before),
                    );
                    if before.elapsed() < Duration::from_millis(1) {
                        instant_wakes += 1;
                        if instant_wakes >= 3 {
                            // A TLS state machine can want the other
                            // direction even when our socket is ready.
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    } else {
                        instant_wakes = 0;
                    }
                }
                other => return other,
            }
        }
    }
    fn restore(&mut self) -> std::io::Result<()> {
        if self.polling {
            self.inner.data_socket().set_nonblocking(false)?;
            self.polling = false;
        }
        Ok(())
    }
}
impl Drop for PollData<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}
impl Read for PollData<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.retry(true, |data| data.read(buf))
    }
}
impl Write for PollData<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.retry(false, |data| data.write(buf))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.retry(false, |data| data.flush())
    }
}
fn with_data_cancel<T>(
    data: &mut Box<dyn TransferStream>,
    cancel: &AtomicBool,
    run: impl FnOnce(&mut PollData<'_>) -> Result<T, String>,
) -> Result<T, String> {
    check_cancel(cancel)?;
    // SIZE is only an advisory length: a tiny or zero-length file can
    // stall before its first byte or EOF just as a large file can.
    #[cfg(not(test))]
    let polling = true;
    #[cfg(test)]
    let polling = std::env::var_os("NDR_REMOTE_BLOCKING_BASELINE").is_none();
    if polling {
        data.data_socket().set_nonblocking(true).map_err(err)?;
    }
    let mut adapter = PollData {
        inner: data,
        cancel,
        polling,
    };
    let result = run(&mut adapter);
    let restored = adapter.restore().map_err(err);
    check_cancel(cancel)?;
    result.and_then(|value| restored.map(|_| value))
}

fn copy_ftp_download(
    data: &mut Box<dyn TransferStream>,
    output: &mut impl Write,
    cancel: &AtomicBool,
    offset: u64,
    size_hint: Option<u64>,
    report: &mut dyn FnMut(u64),
) -> Result<u64, String> {
    with_data_cancel(data, cancel, |data| {
        copy_cancel_reporting(data, output, cancel, offset, size_hint, report)
    })
    .map_err(|error| {
        data.abort();
        error
    })
}

fn copy_ftp_upload(
    input: &mut impl Read,
    data: &mut Box<dyn TransferStream>,
    cancel: &AtomicBool,
    offset: u64,
    size_hint: Option<u64>,
    report: &mut dyn FnMut(u64),
) -> Result<u64, String> {
    with_data_cancel(data, cancel, |data| {
        copy_cancel_reporting(input, data, cancel, offset, size_hint, report)
    })
    .map_err(|error| {
        data.abort();
        error
    })
}

/// Wait for the SSH direction requested by libssh2. Both/None can
/// occur during rekeying, so also bound immediate readiness retries.
fn wait_sftp_ready(session: &Session, transport: &TcpStream, deadline: Instant) {
    let before = Instant::now();
    match session.block_directions() {
        ssh2::BlockDirections::Inbound | ssh2::BlockDirections::Both => {
            wait_data_ready(transport, true, deadline.saturating_duration_since(before));
        }
        ssh2::BlockDirections::Outbound => {
            wait_data_ready(transport, false, deadline.saturating_duration_since(before));
        }
        ssh2::BlockDirections::None => std::thread::sleep(Duration::from_millis(1)),
    }
    if before.elapsed() < Duration::from_millis(1) {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Transfer admission and pre-publication verification requests can
/// stall without a payload handle. Retry the same request only on
/// EAGAIN; an abandoned request requires invalidating this transport.
/// Never apply this helper to commit/rename transactions.
fn sftp_request_cancel<T>(
    session: &Session,
    transport: &TcpStream,
    cancel: &AtomicBool,
    broken: &mut bool,
    request: impl FnMut() -> Result<T, ssh2::Error>,
) -> Result<T, String> {
    sftp_request_cancel_typed(session, transport, cancel, broken, request)?.map_err(err)
}

// Keep server status errors separate from cancellation and timeout.
// In particular, an optional timestamp warning must never swallow a
// cancelled request or reuse an invalidated SSH session.
fn sftp_request_cancel_typed<T>(
    session: &Session,
    transport: &TcpStream,
    cancel: &AtomicBool,
    broken: &mut bool,
    mut request: impl FnMut() -> Result<T, ssh2::Error>,
) -> Result<Result<T, ssh2::Error>, String> {
    check_cancel(cancel)?;
    struct Restore<'a>(&'a Session);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            self.0.set_blocking(true);
        }
    }
    session.set_blocking(false);
    let _restore = Restore(session);
    let deadline = Instant::now() + TIMEOUT;
    let mut pending = false;
    loop {
        if let Err(error) = check_cancel(cancel) {
            if pending {
                *broken = true;
                let _ = transport.shutdown(Shutdown::Both);
            }
            return Err(error);
        }
        match request() {
            Err(e) if e.code() == ssh2::ErrorCode::Session(-37) => {
                pending = true;
                if Instant::now() >= deadline {
                    *broken = true;
                    let _ = transport.shutdown(Shutdown::Both);
                    return Err("SFTP transfer request timed out".into());
                }
                wait_sftp_ready(session, transport, deadline);
            }
            other => return Ok(other),
        }
    }
}

/// Retry only libssh2's EAGAIN, with the exact same buffer. A session
/// belongs to one worker, so changing its blocking mode cannot affect a
/// second transfer.
struct SftpPoll<'a> {
    file: ssh2::File,
    session: &'a Session,
    transport: &'a TcpStream,
    cancel: &'a AtomicBool,
    broken: &'a mut bool,
}
impl SftpPoll<'_> {
    fn abort_transport(&mut self) {
        *self.broken = true;
        let _ = self.transport.shutdown(Shutdown::Both);
    }

    fn wait(&self, deadline: Instant) {
        wait_sftp_ready(self.session, self.transport, deadline);
    }

    fn retry<T>(
        &mut self,
        mut op: impl FnMut(&mut ssh2::File) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let deadline = Instant::now() + TIMEOUT;
        let mut pending = false;
        loop {
            if let Err(error) = check_cancel_io(self.cancel) {
                // Abandoning an in-flight request cannot be followed by
                // an unrelated SSH command on this same session.
                if pending {
                    self.abort_transport();
                }
                return Err(error);
            }
            match op(&mut self.file) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    pending = true;
                    if Instant::now() >= deadline {
                        self.abort_transport();
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "SFTP data transfer timed out",
                        ));
                    }
                    self.wait(deadline);
                }
                other => return other,
            }
        }
    }

    /// Close healthy handles even after a local cancellation or I/O
    /// error, so normal SFTP partial-upload cleanup can still run.
    /// Limit the cancellation grace; if the server will not acknowledge
    /// CLOSE, tear down the transport before the blocking destructor.
    fn finish(&mut self) -> Result<(), String> {
        if *self.broken {
            return Err("SFTP transport interrupted".into());
        }
        let mut deadline = Instant::now() + TIMEOUT;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                deadline = deadline.min(Instant::now() + Duration::from_millis(200));
            }
            match self.file.close() {
                Ok(()) => return check_cancel(self.cancel),
                Err(e) if e.code() == ssh2::ErrorCode::Session(-37) => {
                    if Instant::now() >= deadline {
                        self.abort_transport();
                        check_cancel(self.cancel)?;
                        return Err("SFTP file close timed out".into());
                    }
                    self.wait(deadline);
                }
                Err(e) => return Err(err(e)),
            }
        }
    }
}
impl Read for SftpPoll<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.retry(|file| file.read(buf))
    }
}
impl Write for SftpPoll<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.retry(|file| file.write(buf))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        check_cancel_io(self.cancel)
    }
}
impl Drop for SftpPoll<'_> {
    fn drop(&mut self) {
        self.session.set_blocking(true);
    }
}
fn with_sftp_data_cancel<T>(
    file: ssh2::File,
    session: &Session,
    transport: &TcpStream,
    cancel: &AtomicBool,
    broken: &mut bool,
    run: impl FnOnce(&mut SftpPoll<'_>) -> Result<T, String>,
) -> Result<T, String> {
    session.set_blocking(false);
    let mut data = SftpPoll {
        file,
        session,
        transport,
        cancel,
        broken,
    };
    let result = run(&mut data);
    let close = data.finish();
    result.and_then(|value| close.map(|_| value))
}

/// Report bounded in-flight progress without reporting a file as
/// committed before the final protocol reply, integrity check and rename.
fn copy_cancel_reporting(
    reader: &mut impl Read,
    writer: &mut impl Write,
    cancel: &AtomicBool,
    offset: u64,
    size_hint: Option<u64>,
    report: &mut dyn FnMut(u64),
) -> Result<u64, String> {
    // Small files do not need to zero 128 KiB on every transfer. The
    // size hint controls the buffer only; we still read to EOF.
    check_cancel(cancel)?;
    let capacity = size_hint.unwrap_or(128 * 1024).clamp(4096, 128 * 1024) as usize;
    // Ordinary small files fit inline, while large/unknown transfers keep
    // the existing 128 KiB bound. No allocation or retained plaintext
    // buffer is added to idle sessions.
    let mut inline = [0u8; 4096];
    let mut heap;
    let buffer = if capacity <= inline.len() {
        &mut inline[..capacity]
    } else {
        heap = vec![0u8; capacity];
        heap.as_mut_slice()
    };
    let mut total = 0u64;
    let mut last_report = None::<Instant>;
    loop {
        check_cancel(cancel)?;
        let count = match reader.read(buffer) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => other.map_err(err)?,
        };
        if count == 0 {
            break;
        }
        check_cancel(cancel)?;
        writer.write_all(&buffer[..count]).map_err(err)?;
        total = total
            .checked_add(count as u64)
            .ok_or("Transfer size overflow")?;
        let now = Instant::now();
        if last_report.is_none_or(|last| now.duration_since(last) >= Duration::from_millis(100)) {
            report(offset.checked_add(total).ok_or("Transfer size overflow")?);
            // A pause/cancel requested by the observer takes effect before
            // another read or final protocol/transaction commit.
            check_cancel(cancel)?;
            last_report = Some(Instant::now());
        }
    }
    // A transient interrupted flush is not a failed data transfer.
    // Retry only Interrupted; preserve all other I/O errors, and check
    // cancellation between attempts and before protocol completion.
    loop {
        check_cancel(cancel)?;
        match writer.flush() {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            other => {
                other.map_err(err)?;
                break;
            }
        }
    }
    check_cancel(cancel)?;
    Ok(total)
}

#[cfg(test)]
#[test]
fn batch418_transfer_reports_before_commit_and_honors_cancel() {
    let source = vec![7u8; 300_000];
    let cancel = AtomicBool::new(false);
    let mut output = Vec::new();
    let mut seen = Vec::new();
    let n = copy_cancel_reporting(
        &mut &source[..],
        &mut output,
        &cancel,
        40,
        Some(source.len() as u64),
        &mut |bytes| seen.push(bytes),
    )
    .unwrap();
    assert_eq!(n, source.len() as u64);
    assert_eq!(output, source);
    assert!(!seen.is_empty() && seen[0] > 40 && seen[0] < 40 + n);
    let mut partial = Vec::new();
    let error = copy_cancel_reporting(
        &mut &source[..],
        &mut partial,
        &cancel,
        0,
        None,
        &mut |_| cancel.store(true, Ordering::Relaxed),
    )
    .unwrap_err();
    assert!(error.contains("cancelled"));
    assert!(!partial.is_empty() && partial.len() < source.len());
}

#[cfg(test)]
#[test]
fn stalled_ftp_data_read_is_interrupted_and_normal_eof_releases_transport() {
    // First prove the blocked read is interrupted rather than waiting
    // for the old 15s socket timeout. Use only owned loopback sockets.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    set_timeout(&client).unwrap();
    let mut data: Box<dyn TransferStream> = Box::new(Wire::Plain(client));
    let cancel = AtomicBool::new(false);
    let start = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(80));
            cancel.store(true, Ordering::Relaxed);
        });
        let error = copy_ftp_download(
            &mut data,
            &mut Vec::new(),
            &cancel,
            0,
            Some(1024 * 1024),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
    });
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    drop(server);
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    set_timeout(&client).unwrap();
    let mut data: Box<dyn TransferStream> = Box::new(Wire::Plain(client));
    let mut sent = std::io::repeat(7).take(32 * 1024 * 1024);
    cancel.store(false, Ordering::Relaxed);
    let start = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(80));
            cancel.store(true, Ordering::Relaxed);
        });
        let error = copy_ftp_upload(
            &mut sent,
            &mut data,
            &cancel,
            0,
            Some(32 * 1024 * 1024),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
    });
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    drop(server);
    // Successful upload: return to blocking mode and release the data
    // stream before the server acknowledges EOF.
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut server, _) = listener.accept().unwrap();
    set_timeout(&client).unwrap();
    set_timeout(&server).unwrap();
    let mut data: Box<dyn TransferStream> = Box::new(Wire::Plain(client));
    let payload = vec![0xa5; 512 * 1024];
    cancel.store(false, Ordering::Relaxed);
    std::thread::scope(|scope| {
        let received = scope.spawn(move || {
            let mut bytes = Vec::new();
            server.read_to_end(&mut bytes).unwrap();
            bytes
        });
        let n = copy_ftp_upload(
            &mut payload.as_slice(),
            &mut data,
            &cancel,
            0,
            Some(payload.len() as u64),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(n, payload.len() as u64);
        drop(data);
        assert_eq!(received.join().unwrap(), payload);
    });
}

#[test]
fn active_ftp_callback_and_tls_handshake_are_cancellable() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let peer_ip = listener.local_addr().unwrap().ip();
    let cancel = AtomicBool::new(false);
    let start = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(80));
            cancel.store(true, Ordering::Relaxed);
        });
        let failure = accept_active_peer(&listener, peer_ip, Some(&cancel)).unwrap_err();
        assert!(failure.message.contains("cancelled"));
    });
    assert!(start.elapsed() < Duration::from_secs(2));
    println!(
        "ACTIVE_ACCEPT_CANCEL elapsed_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.
    );
    // A new attempt can still accept the expected peer. The previous
    // attempt did not consume a connection or publish any file.
    cancel.store(false, Ordering::Relaxed);
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let accepted = accept_active_peer(&listener, peer_ip, Some(&cancel))
        .map_err(|e| e.message)
        .unwrap();
    assert_eq!(accepted.peer_addr().unwrap().ip(), peer_ip);
    drop(accepted);
    drop(client);

    // Real TLS ClientHello against an owned peer that never answers.
    // Leave the peer alive past cancellation; do not manufacture an EOF.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut server, _) = listener.accept().unwrap();
    set_timeout(&client).unwrap();
    set_timeout(&server).unwrap();
    let connector = native_tls::TlsConnector::new().unwrap();
    let start = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut hello = [0u8; 4096];
            assert!(server.read(&mut hello).unwrap() > 0);
            std::thread::sleep(Duration::from_millis(80));
            cancel.store(true, Ordering::Relaxed);
        });
        let failure = connect_active_tls(&connector, "localhost", client, Some(&cancel))
            .err()
            .expect("idle TLS peer must not complete");
        assert!(failure.message.contains("cancelled"), "{}", failure.message);
    });
    assert!(start.elapsed() < Duration::from_secs(2));
    println!(
        "ACTIVE_TLS_HANDSHAKE_CANCEL elapsed_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.
    );
    drop(server);
}

#[test]
fn small_ftp_data_and_tls_close_wait_are_cancellable() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    // A small advisory SIZE does not make a blocking read safe. Keep
    // the peer idle and cancel; its eventual timeout is not the cause.
    for hint in [Some(0), Some(1), Some(4096), Some(255 * 1024)] {
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        set_timeout(&client).unwrap();
        let mut data: Box<dyn TransferStream> = Box::new(Wire::Plain(client));
        let cancel = AtomicBool::new(false);
        let mut output = Vec::new();
        let start = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(80));
                cancel.store(true, Ordering::Relaxed);
            });
            let error = copy_ftp_download(&mut data, &mut output, &cancel, 0, hint, &mut |_| {
                panic!("no bytes should be reported")
            })
            .unwrap_err();
            assert!(error.contains("cancelled"), "{error}");
        });
        assert!(output.is_empty());
        assert!(start.elapsed() < Duration::from_secs(2));
        drop(peer);
        println!(
            "SMALL_FTP_CANCEL hint={hint:?} elapsed_ms={:.3}",
            start.elapsed().as_secs_f64() * 1000.
        );
    }
    // TLS close_notify has already been sent before this helper. Test
    // just the remaining raw socket drain; no TLS bytes are published.
    let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    set_timeout(&socket).unwrap();
    set_timeout(&peer).unwrap();
    let cancel = AtomicBool::new(false);
    let start = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut byte = [0];
            assert_eq!(peer.read(&mut byte).unwrap(), 0);
            std::thread::sleep(Duration::from_millis(80));
            cancel.store(true, Ordering::Relaxed);
        });
        let error = finish_tls_transport(&socket, &cancel).unwrap_err();
        assert!(error.to_string().contains("cancelled"));
    });
    assert!(start.elapsed() < Duration::from_secs(2));
    println!(
        "TLS_CLOSE_DRAIN_CANCEL elapsed_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.
    );
    // A delayed but successful peer close must continue across poll
    // timeout boundaries, and oversized shutdown input must be rejected.
    for n in [4096usize, 65537] {
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        set_timeout(&socket).unwrap();
        set_timeout(&peer).unwrap();
        let cancel = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let writer = scope.spawn(move || {
                let mut byte = [0];
                assert_eq!(peer.read(&mut byte).unwrap(), 0);
                std::thread::sleep(Duration::from_millis(65));
                peer.write_all(&vec![7; n]).unwrap();
                peer.shutdown(Shutdown::Write).unwrap();
            });
            let result = finish_tls_transport(&socket, &cancel);
            writer.join().unwrap();
            if n > 65536 {
                assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
            } else {
                result.unwrap();
            }
        });
    }
}

#[test]
fn transfer_retries_interrupted_flush_and_small_hint_does_not_truncate() {
    struct InterruptingWriter {
        output: Vec<u8>,
        flushes: usize,
        cancel_on_flush: Option<std::sync::Arc<AtomicBool>>,
    }
    impl Write for InterruptingWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            // Exercise legal short writes as well.
            let count = data.len().min(137);
            self.output.extend_from_slice(&data[..count]);
            Ok(count)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            if let Some(cancel) = &self.cancel_on_flush {
                cancel.store(true, Ordering::Relaxed);
            }
            if self.flushes == 1 {
                Err(std::io::ErrorKind::Interrupted.into())
            } else {
                Ok(())
            }
        }
    }
    let input: Vec<u8> = (0..25_000).map(|i| (i % 251) as u8).collect();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    for hint in [Some(1), Some(100_000), None] {
        let mut writer = InterruptingWriter {
            output: vec![],
            flushes: 0,
            cancel_on_flush: None,
        };
        let n = copy_cancel_reporting(
            &mut input.as_slice(),
            &mut writer,
            &stop,
            0,
            hint,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(n, input.len() as u64);
        assert_eq!(writer.output, input);
        assert_eq!(writer.flushes, 2);
    }
    let mut writer = InterruptingWriter {
        output: vec![],
        flushes: 0,
        cancel_on_flush: Some(stop.clone()),
    };
    assert!(
        copy_cancel_reporting(
            &mut input.as_slice(),
            &mut writer,
            &stop,
            0,
            Some(1),
            &mut |_| {}
        )
        .is_err()
    );
    assert_eq!(writer.flushes, 1);
}

#[cfg(test)]
fn copy_cancel(
    reader: &mut impl Read,
    writer: &mut impl Write,
    cancel: &AtomicBool,
) -> Result<u64, String> {
    copy_cancel_reporting(reader, writer, cancel, 0, None, &mut |_| {})
}

fn temp_name() -> String {
    format!(
        ".ndr-transfer-{}-{:x}-{:x}.tmp",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    )
}

fn remote_temp(path: &str) -> String {
    let prefix = path.rfind('/').map(|at| &path[..=at]).unwrap_or("");
    format!("{prefix}{}", temp_name())
}

struct LocalTemp(PathBuf);
impl Drop for LocalTemp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl LocalTemp {
    fn create(destination: &Path) -> Result<(Self, File), String> {
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let path = parent.join(temp_name());
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(err)?;
        Ok((Self(path), file))
    }
    fn commit(self, destination: &Path) -> Result<(), String> {
        if let Ok(meta) = fs::symlink_metadata(destination) {
            if meta.is_dir() || meta.file_type().is_symlink() {
                return Err("Refusing to replace a directory or symbolic link".into());
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    return Err("Refusing to replace a reparse point".into());
                }
            }
        }
        // Same-directory rename replaces the existing regular file atomically.
        fs::rename(&self.0, destination).map_err(err)
    }
}

impl Client {
    /// Returns and clears nonfatal metadata warnings from completed transfers.
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }
    fn directory_times(&mut self, remote: &str) -> Result<Option<(i64, i64)>, String> {
        match self.backend()? {
            Backend::Ftp(_) => Ok(None), // FTP MDTM is not portable for directories.
            Backend::Sftp { sftp, .. } => {
                let stat = sftp.lstat(sftp_path(remote)?).map_err(err)?;
                if !stat.is_dir() || stat.file_type().is_symlink() {
                    return Err("Directory changed type during metadata read".into());
                }
                Ok(stat.mtime.and_then(|t| i64::try_from(t).ok()).map(|mtime| {
                    (
                        stat.atime
                            .and_then(|t| i64::try_from(t).ok())
                            .unwrap_or(mtime),
                        mtime,
                    )
                }))
            }
        }
    }
    /// Validate the remote directory immediately before enumerating it.
    /// The SFTP timestamp query already performs the authoritative lstat;
    /// asking remote_entry first would repeat the same network round trip.
    fn checked_directory_times(&mut self, remote: &str) -> Result<Option<(i64, i64)>, String> {
        if matches!(self.backend()?, Backend::Ftp(_)) {
            let current = self
                .remote_entry(remote)?
                .ok_or("Remote directory disappeared during transfer")?;
            if current.is_symlink || !current.is_dir {
                return Err("Remote directory changed type during transfer".into());
            }
            Ok(None)
        } else {
            self.directory_times(remote)
        }
    }
    fn preserve_local_directory_times(
        &mut self,
        path: &Path,
        times: (i64, i64),
    ) -> Result<(), String> {
        if !local_regular_metadata(path)?.is_dir() {
            return Err("Local directory changed type during metadata update".into());
        }
        if let Err(error) = filetime::set_file_times(
            path,
            filetime::FileTime::from_unix_time(times.0, 0),
            filetime::FileTime::from_unix_time(times.1, 0),
        ) {
            self.warnings.push(format!(
                "Directory timestamp could not be preserved for {}: {error}",
                path.display()
            ));
        }
        Ok(())
    }
    fn preserve_remote_directory_times(
        &mut self,
        remote: &str,
        meta: &fs::Metadata,
    ) -> Result<(), String> {
        let atime = filetime::FileTime::from_last_access_time(meta).unix_seconds();
        let mtime = filetime::FileTime::from_last_modification_time(meta).unix_seconds();
        let result = match self.backend()? {
            Backend::Ftp(_) => return Ok(()),
            Backend::Sftp { sftp, .. } => {
                let path = sftp_path(remote)?;
                let stat = sftp.lstat(path).map_err(err)?;
                if !stat.is_dir() || stat.file_type().is_symlink() {
                    return Err("Remote directory changed type during metadata update".into());
                }
                match (u64::try_from(atime), u64::try_from(mtime)) {
                    (Ok(atime), Ok(mtime)) => sftp.setstat(
                        path,
                        ssh2::FileStat {
                            size: None,
                            uid: None,
                            gid: None,
                            perm: None,
                            atime: Some(atime),
                            mtime: Some(mtime),
                        },
                    ),
                    _ => {
                        self.warnings.push(format!(
                            "SFTP cannot preserve pre-epoch directory timestamps for {remote}"
                        ));
                        return Ok(());
                    }
                }
            }
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) if matches!(error.code(), ssh2::ErrorCode::SFTP(_)) => {
                self.warnings.push(format!(
                    "Directory timestamp could not be preserved for {remote}: {error}"
                ));
                Ok(())
            }
            Err(error) => Err(err(error)),
        }
    }
    /// Overwrite merges directories, asking again for each colliding child.
    /// ReplaceFolder stages the entire replacement before moving the old tree
    /// to a backup. Cancellation during a merge preserves each uncommitted file.
    pub fn download_tree_with_conflicts(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ConflictInfo) -> crate::fsops::ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String> {
        use crate::fsops::ConflictChoice;
        let mut pending = vec![(remote.to_owned(), local.to_owned())];
        let mut merged_directory_times = Vec::new();
        let (mut bytes, mut files) = (0u64, 0u64);
        while let Some((source, mut destination)) = pending.pop() {
            check_cancel(cancel)?;
            let entry = self
                .remote_entry(&source)?
                .ok_or("Remote source disappeared")?;
            if entry.is_symlink {
                return Err(format!("Symbolic links are not followed: {source}"));
            }
            if fs::symlink_metadata(&destination).is_ok() {
                let meta = local_regular_metadata(&destination)?;
                let can_resume = !entry.is_dir && meta.is_file() && self.can_resume();
                let info = ConflictInfo {
                    remote: &entry,
                    local_dir: meta.is_dir(),
                    remote_is_source: true,
                    can_resume,
                    new_name: Default::default(),
                };
                let mut choice = resolve(&source, &destination.to_string_lossy(), &info);
                if choice == ConflictChoice::Rename
                    && let Some(name) = info.new_name.take()
                {
                    // Original FUN_00469210 (0x10): after renaming to the typed name, the same item runs again (asking again when that name exists too).
                    validate_local_name(&name)?;
                    pending.push((source, destination.with_file_name(name)));
                    continue;
                }
                if choice == ConflictChoice::OverwriteNewer {
                    choice = newer_wins(entry.modified, local_seconds(&meta));
                }
                if choice == ConflictChoice::Resume {
                    // Explicit Resume is never permission to overwrite an
                    // unrelated, equal-size or oversized partial file.
                    if can_resume {
                        let count = self.download_resume_reporting(
                            &source,
                            &destination,
                            cancel,
                            &mut |count| {
                                progress(TransferProgress {
                                    path: source.clone(),
                                    bytes: bytes.saturating_add(count),
                                    files,
                                });
                            },
                        )?;
                        bytes = bytes.saturating_add(count);
                        files += 1;
                        progress(TransferProgress {
                            path: source,
                            bytes,
                            files,
                        });
                        continue;
                    }
                    return Err(
                        "Resume is unavailable for these items. Choose Overwrite to restart."
                            .into(),
                    );
                }
                match choice {
                    ConflictChoice::Cancel => return Err("Transfer cancelled".into()),
                    ConflictChoice::Skip => continue,
                    ConflictChoice::OverwriteNewer | ConflictChoice::Resume => {
                        unreachable!("handled above")
                    }
                    ConflictChoice::Rename => destination = unique_local_path(&destination)?,
                    ConflictChoice::Overwrite if entry.is_dir && meta.is_dir() => {
                        if let Some(times) = self.directory_times(&source)? {
                            merged_directory_times.push((destination.clone(), times));
                        }
                        for child in self.list_nofollow(&source)? {
                            validate_local_name(&child.name)?;
                            if child.is_symlink {
                                return Err(format!(
                                    "Symbolic links are not followed: {}",
                                    child.name
                                ));
                            }
                            pending.push((
                                remote_child(&source, &child.name),
                                destination.join(&child.name),
                            ));
                        }
                        continue;
                    }
                    ConflictChoice::Overwrite if !entry.is_dir && meta.is_file() => {
                        let count =
                            self.download_reporting(&source, &destination, cancel, &mut |count| {
                                progress(TransferProgress {
                                    path: source.clone(),
                                    bytes: bytes.saturating_add(count),
                                    files,
                                });
                            })?;
                        bytes = bytes.saturating_add(count);
                        files += 1;
                        progress(TransferProgress {
                            path: source,
                            bytes,
                            files,
                        });
                        continue;
                    }
                    ConflictChoice::Overwrite => {
                        return Err("File/directory type conflict requires ReplaceFolder".into());
                    }
                    ConflictChoice::ReplaceFolder => {
                        let parent = destination.parent().unwrap_or(Path::new("."));
                        let stage = LocalTree(parent.join(temp_name()));
                        let start = (bytes, files);
                        let mut delta = (0, 0);
                        self.download_tree_with_progress(&source, &stage.0, cancel, &mut |p| {
                            delta = (p.bytes, p.files);
                            progress(TransferProgress {
                                path: p.path,
                                bytes: start.0 + p.bytes,
                                files: start.1 + p.files,
                            });
                        })?;
                        check_cancel(cancel)?;
                        let backup = parent.join(temp_name());
                        fs::rename(&destination, &backup).map_err(err)?;
                        if let Err(commit) = fs::rename(&stage.0, &destination) {
                            return match fs::rename(&backup, &destination) {
                                Ok(()) => Err(err(commit)),
                                Err(restore) => Err(format!(
                                    "Replacement failed: {commit}; restore failed: {restore}; original retained at {}",
                                    backup.display()
                                )),
                            };
                        }
                        let cleanup = if meta.is_dir() {
                            fs::remove_dir_all(&backup)
                        } else {
                            fs::remove_file(&backup)
                        };
                        cleanup.map_err(|e| {
                            format!(
                                "Replacement committed; old backup retained at {}: {e}",
                                backup.display()
                            )
                        })?;
                        bytes += delta.0;
                        files += delta.1;
                        continue;
                    }
                }
            }
            let start = (bytes, files);
            let mut delta = (0, 0);
            self.download_tree_with_progress(&source, &destination, cancel, &mut |p| {
                delta = (p.bytes, p.files);
                progress(TransferProgress {
                    path: p.path,
                    bytes: start.0 + p.bytes,
                    files: start.1 + p.files,
                });
            })?;
            bytes += delta.0;
            files += delta.1;
        }
        for (path, times) in merged_directory_times.into_iter().rev() {
            self.preserve_local_directory_times(&path, times)?;
        }
        Ok(())
    }

    pub fn upload_tree_with_conflicts(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ConflictInfo) -> crate::fsops::ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String> {
        self.upload_tree_with_conflicts_impl(local, remote, cancel, resolve, progress, None)
    }

    pub fn upload_tree_for_move(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ConflictInfo) -> crate::fsops::ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
        proofs: &mut UploadedSources,
    ) -> Result<(), String> {
        proofs.begin_upload()?;
        let result = self.upload_tree_with_conflicts_impl(
            local,
            remote,
            cancel,
            resolve,
            progress,
            Some(proofs),
        );
        if result.is_err() {
            proofs.retain_sources();
        }
        result
    }

    fn upload_tree_with_conflicts_impl(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ConflictInfo) -> crate::fsops::ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
        mut proofs: Option<&mut UploadedSources>,
    ) -> Result<(), String> {
        use crate::fsops::ConflictChoice;
        let mut pending = vec![(local.to_owned(), remote.to_owned())];
        let mut merged_directory_times = Vec::new();
        let (mut bytes, mut files) = (0u64, 0u64);
        while let Some((source, mut destination)) = pending.pop() {
            check_cancel(cancel)?;
            let meta = local_regular_metadata(&source)?;
            if let Some(entry) = self.remote_entry(&destination)? {
                let can_resume =
                    meta.is_file() && !entry.is_dir && !entry.is_symlink && self.can_resume();
                let info = ConflictInfo {
                    remote: &entry,
                    local_dir: meta.is_dir(),
                    remote_is_source: false,
                    can_resume,
                    new_name: Default::default(),
                };
                let mut choice = resolve(&source.to_string_lossy(), &destination, &info);
                if choice == ConflictChoice::Rename
                    && let Some(name) = info.new_name.take()
                {
                    validate_name(&name)?;
                    let parent = destination
                        .rsplit_once('/')
                        .map_or("", |(parent, _)| parent)
                        .to_owned();
                    pending.push((
                        source,
                        remote_child(if parent.is_empty() { "/" } else { &parent }, &name),
                    ));
                    continue;
                }
                if choice == ConflictChoice::OverwriteNewer {
                    choice = newer_wins(local_seconds(&meta), entry.modified);
                }
                if choice == ConflictChoice::Resume {
                    // Original FUN_0087c2f0 (Synapse StoreFile Restore) and SFTP PutFile (resume): appends the rest after the remote partial file.
                    if can_resume {
                        if let Some(proofs) = proofs.as_deref_mut() {
                            proofs.claim_destination(&destination, false)?;
                        }
                        let count = self.upload_resume_reporting_impl(
                            &source,
                            &destination,
                            cancel,
                            &mut |count| {
                                progress(TransferProgress {
                                    path: destination.clone(),
                                    bytes: bytes.saturating_add(count),
                                    files,
                                });
                            },
                            proofs.as_deref_mut(),
                        )?;
                        bytes = bytes.saturating_add(count);
                        files += 1;
                        progress(TransferProgress {
                            path: destination,
                            bytes,
                            files,
                        });
                        continue;
                    }
                    return Err(
                        "Resume is unavailable for these items. Choose Overwrite to restart."
                            .into(),
                    );
                }
                match choice {
                    ConflictChoice::Cancel => return Err("Transfer cancelled".into()),
                    ConflictChoice::Skip => {
                        if let Some(proofs) = proofs.as_deref_mut() {
                            proofs.retain_sources();
                        }
                        continue;
                    }
                    ConflictChoice::OverwriteNewer | ConflictChoice::Resume => {
                        unreachable!("handled above")
                    }
                    ConflictChoice::Rename => {
                        destination = self.unique_remote_path(&destination)?
                    }
                    ConflictChoice::Overwrite
                        if meta.is_dir() && entry.is_dir && !entry.is_symlink =>
                    {
                        if let Some(proofs) = proofs.as_deref_mut() {
                            proofs.claim_destination(&destination, true)?;
                            proofs.record_directory(&source)?;
                        }
                        merged_directory_times.push((destination.clone(), meta));
                        for child in fs::read_dir(&source).map_err(err)? {
                            let child = child.map_err(err)?;
                            let name = child
                                .file_name()
                                .into_string()
                                .map_err(|_| "Non-Unicode local filename")?;
                            validate_name(&name)?;
                            local_regular_metadata(&child.path())?;
                            pending.push((child.path(), remote_child(&destination, &name)));
                        }
                        continue;
                    }
                    ConflictChoice::Overwrite if meta.is_file() && !entry.is_dir => {
                        if let Some(proofs) = proofs.as_deref_mut() {
                            proofs.claim_destination(&destination, false)?;
                        }
                        let count = self.upload_reporting_impl(
                            &source,
                            &destination,
                            cancel,
                            &mut |count| {
                                progress(TransferProgress {
                                    path: destination.clone(),
                                    bytes: bytes.saturating_add(count),
                                    files,
                                });
                            },
                            proofs.as_deref_mut(),
                        )?;
                        bytes = bytes.saturating_add(count);
                        files += 1;
                        progress(TransferProgress {
                            path: destination,
                            bytes,
                            files,
                        });
                        continue;
                    }
                    ConflictChoice::Overwrite => {
                        return Err("File/directory type conflict requires ReplaceFolder".into());
                    }
                    ConflictChoice::ReplaceFolder => {
                        if let Some(proofs) = proofs.as_deref_mut() {
                            proofs.claim_destination(&destination, false)?;
                        }
                        let stage = remote_temp(&destination);
                        let start = (bytes, files);
                        let mut delta = (0, 0);
                        self.upload_tree_with_progress_impl(
                            &source,
                            &stage,
                            cancel,
                            &mut |p| {
                                delta = (p.bytes, p.files);
                                progress(TransferProgress {
                                    path: p.path,
                                    bytes: start.0 + p.bytes,
                                    files: start.1 + p.files,
                                });
                            },
                            proofs.as_deref_mut(),
                        )?;
                        let backup = remote_temp(&destination);
                        let commit = (|| {
                            check_cancel(cancel)?;
                            self.rename(&destination, &backup)?;
                            if let Err(commit) = self.rename(&stage, &destination) {
                                return match self.rename(&backup, &destination) {
                                    Ok(()) => Err(commit),
                                    Err(restore) => Err(format!(
                                        "Replacement failed: {commit}; restore failed: {restore}; original retained at {backup}"
                                    )),
                                };
                            }
                            self.delete_tree(&backup,&AtomicBool::new(false)).map_err(|e|format!("Replacement committed; old backup retained at {backup}: {e}"))
                        })();
                        if commit.is_err() {
                            let _ = self.delete_tree(&stage, &AtomicBool::new(false));
                        }
                        commit?;
                        bytes += delta.0;
                        files += delta.1;
                        continue;
                    }
                }
            }
            let start = (bytes, files);
            let mut delta = (0, 0);
            if let Some(proofs) = proofs.as_deref_mut() {
                proofs.claim_destination(&destination, false)?;
            }
            self.upload_tree_with_progress_impl(
                &source,
                &destination,
                cancel,
                &mut |p| {
                    delta = (p.bytes, p.files);
                    progress(TransferProgress {
                        path: p.path,
                        bytes: start.0 + p.bytes,
                        files: start.1 + p.files,
                    });
                },
                proofs.as_deref_mut(),
            )?;
            bytes += delta.0;
            files += delta.1;
        }
        for (path, meta) in merged_directory_times.into_iter().rev() {
            self.preserve_remote_directory_times(&path, &meta)?;
        }
        Ok(())
    }

    fn unique_remote_path(&mut self, destination: &str) -> Result<String, String> {
        for number in 1..100_000 {
            let candidate = format!("{destination} ({number})");
            if self.remote_entry(&candidate)?.is_none() {
                return Ok(candidate);
            }
        }
        Err("Could not choose an unused remote name".into())
    }
    /// `mode` is a Unix bit mask (e.g. 0o644), not the decimal number 644.
    pub fn chmod(&mut self, path: &str, mode: u32) -> Result<(), String> {
        validate_text(path)?;
        if mode > 0o7777 {
            return Err("Permission mode must be within 0000..7777 octal".into());
        }
        let entry = self
            .remote_entry(path)?
            .ok_or("Permission target does not exist")?;
        if entry.is_symlink {
            return Err("Changing permissions through a symbolic link is refused".into());
        }
        match self.backend()? {
            Backend::Ftp(ftp) => ftp
                .stream
                .site(format!("CHMOD {mode:03o} {path}"))
                .map(|_| ())
                .map_err(err),
            Backend::Sftp { sftp, .. } => sftp
                .setstat(
                    sftp_path(path)?,
                    ssh2::FileStat {
                        size: None,
                        uid: None,
                        gid: None,
                        perm: Some(mode),
                        atime: None,
                        mtime: None,
                    },
                )
                .map_err(err),
        }
    }
    pub fn permissions(&mut self, path: &str) -> Result<Option<u32>, String> {
        validate_text(path)?;
        match self.backend()? {
            Backend::Sftp { sftp, .. } => Ok(sftp
                .lstat(sftp_path(path)?)
                .map_err(err)?
                .perm
                .map(|p| p & 0o7777)),
            Backend::Ftp(ftp) => {
                let response = match ftp.stream.mlst(Some(path)) {
                    Ok(response) => response,
                    Err(FtpError::UnexpectedResponse(response))
                        if matches!(response.status as u32, 500 | 502 | 504) =>
                    {
                        return Ok(None);
                    }
                    Err(e) => return Err(err(e)),
                };
                let lower = response.to_ascii_lowercase();
                let Some(start) = lower.find("unix.mode=") else {
                    return Ok(None);
                };
                let value = lower[start + 10..]
                    .split([';', ' ', '\r', '\n'])
                    .next()
                    .unwrap_or("");
                Ok(Some(u32::from_str_radix(value, 8).map_err(err)? & 0o7777))
            }
        }
    }
    /// Stages a new tree beside `local`. Existing destinations are never merged
    /// or replaced. Links and names Windows cannot represent abort the transfer.
    pub fn download_tree(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.download_tree_with_progress(remote, local, cancel, &mut |_| {})
    }
    pub fn download_tree_with_progress(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String> {
        check_cancel(cancel)?;
        if fs::symlink_metadata(local).is_ok() {
            return Err("Tree download destination already exists".into());
        }
        let entry = self
            .remote_entry(remote)?
            .ok_or("Remote source does not exist")?;
        if entry.is_symlink {
            return Err("Symbolic links are not followed during tree downloads".into());
        }
        if !entry.is_dir {
            let count = self.download_reporting(remote, local, cancel, &mut |count| {
                progress(TransferProgress {
                    path: remote.into(),
                    bytes: count,
                    files: 0,
                });
            })?;
            progress(TransferProgress {
                path: remote.into(),
                bytes: count,
                files: 1,
            });
            return Ok(());
        }
        let parent = local
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let temporary = LocalTree(parent.join(temp_name()));
        fs::create_dir(&temporary.0).map_err(err)?;
        let mut stack = vec![(remote.to_owned(), temporary.0.clone())];
        let mut directory_times = Vec::new();
        let (mut bytes, mut files) = (0u64, 0u64);
        while let Some((remote, destination)) = stack.pop() {
            check_cancel(cancel)?;
            if let Some(times) = self.checked_directory_times(&remote)? {
                directory_times.push((destination.clone(), times));
            }
            for entry in self.list_nofollow(&remote)? {
                check_cancel(cancel)?;
                validate_local_name(&entry.name)?;
                if entry.is_symlink {
                    return Err(format!("Symbolic link is not followed: {}", entry.name));
                }
                let child = remote_child(&remote, &entry.name);
                let target = destination.join(&entry.name);
                if fs::symlink_metadata(&target).is_ok() {
                    return Err(format!(
                        "Remote names collide on local filesystem: {}",
                        entry.name
                    ));
                }
                if entry.is_dir {
                    fs::create_dir(&target).map_err(err)?;
                    stack.push((child, target));
                } else {
                    let count = self.download_reporting(&child, &target, cancel, &mut |count| {
                        progress(TransferProgress {
                            path: child.clone(),
                            bytes: bytes.saturating_add(count),
                            files,
                        });
                    })?;
                    bytes = bytes.saturating_add(count);
                    files += 1;
                    progress(TransferProgress {
                        path: child,
                        bytes,
                        files,
                    });
                }
            }
        }
        for (path, times) in directory_times.into_iter().rev() {
            self.preserve_local_directory_times(&path, times)?;
        }
        check_cancel(cancel)?;
        if fs::symlink_metadata(local).is_ok() {
            return Err("Tree download destination appeared during transfer".into());
        }
        fs::rename(&temporary.0, local).map_err(err)
    }

    pub fn upload_tree(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.upload_tree_with_progress(local, remote, cancel, &mut |_| {})
    }
    pub fn upload_tree_with_progress(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String> {
        self.upload_tree_with_progress_impl(local, remote, cancel, progress, None)
    }

    fn upload_tree_with_progress_impl(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(TransferProgress),
        mut proofs: Option<&mut UploadedSources>,
    ) -> Result<(), String> {
        check_cancel(cancel)?;
        let meta = local_regular_metadata(local)?;
        if self.remote_entry(remote)?.is_some() {
            return Err("Tree upload destination already exists".into());
        }
        if meta.is_file() {
            let count = self.upload_reporting_impl(
                local,
                remote,
                cancel,
                &mut |count| {
                    progress(TransferProgress {
                        path: remote.into(),
                        bytes: count,
                        files: 0,
                    });
                },
                proofs.as_deref_mut(),
            )?;
            progress(TransferProgress {
                path: remote.into(),
                bytes: count,
                files: 1,
            });
            return Ok(());
        }
        if !meta.is_dir() {
            return Err("Upload source is not a regular file or directory".into());
        }
        let temporary = remote_temp(remote);
        self.mkdir(&temporary)?;
        let result = (|| {
            let mut stack = vec![(local.to_owned(), temporary.clone())];
            let mut directory_times = Vec::new();
            let (mut bytes, mut files) = (0u64, 0u64);
            while let Some((source, destination)) = stack.pop() {
                check_cancel(cancel)?;
                let meta = local_regular_metadata(&source)?;
                if !meta.is_dir() {
                    return Err("Local directory changed type during transfer".into());
                }
                if let Some(proofs) = proofs.as_deref_mut() {
                    proofs.record_directory(&source)?;
                }
                directory_times.push((destination.clone(), meta));
                let mut move_names = std::collections::HashSet::new();
                for entry in fs::read_dir(&source).map_err(err)? {
                    check_cancel(cancel)?;
                    let entry = entry.map_err(err)?;
                    let name = entry
                        .file_name()
                        .into_string()
                        .map_err(|_| "Non-Unicode local filename")?;
                    validate_name(&name)?;
                    if proofs.is_some()
                        && (name.ends_with([' ', '.']) || !move_names.insert(name.to_lowercase()))
                    {
                        return Err(
                            "Ambiguous move upload names; original cut items retained".into()
                        );
                    }
                    let target = remote_child(&destination, &name);
                    let meta = local_regular_metadata(&entry.path())?;
                    if meta.is_dir() {
                        self.mkdir(&target)?;
                        stack.push((entry.path(), target));
                    } else if meta.is_file() {
                        let count = self.upload_reporting_impl(
                            &entry.path(),
                            &target,
                            cancel,
                            &mut |count| {
                                progress(TransferProgress {
                                    path: target.clone(),
                                    bytes: bytes.saturating_add(count),
                                    files,
                                });
                            },
                            proofs.as_deref_mut(),
                        )?;
                        bytes = bytes.saturating_add(count);
                        files += 1;
                        progress(TransferProgress {
                            path: target,
                            bytes,
                            files,
                        });
                    } else {
                        return Err(format!(
                            "Unsupported local entry: {}",
                            entry.path().display()
                        ));
                    }
                }
            }
            for (path, meta) in directory_times.into_iter().rev() {
                self.preserve_remote_directory_times(&path, &meta)?;
            }
            check_cancel(cancel)?;
            if self.remote_entry(remote)?.is_some() {
                return Err("Tree upload destination appeared during transfer".into());
            }
            self.rename(&temporary, remote)
        })();
        if let Err(error) = result {
            let cleanup = self.delete_tree(&temporary, &AtomicBool::new(false));
            return Err(match cleanup {
                Ok(()) => error,
                Err(e) => format!("{error}; temporary tree retained at {temporary}: {e}"),
            });
        }
        Ok(())
    }

    pub fn delete_tree(&mut self, remote: &str, cancel: &AtomicBool) -> Result<(), String> {
        self.delete_tree_with_progress(remote, cancel, &mut |_| {})
    }
    /// Original TNXFileListAdapter FUN_0045d370 (panel FTP/SFTP folder delete): enters the folder, deletes its files, recurses into each
    /// subfolder except "." and "..", removes it (FTP RemoveDir / SFTP DeleteDir) and returns to the previous folder. Same result here with
    /// absolute paths; links are deleted without being followed, and a root or dot path is refused.
    pub fn delete_tree_with_progress(
        &mut self,
        remote: &str,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String> {
        validate_text(remote)?;
        if remote.trim_matches('/').is_empty()
            || remote.split('/').any(|part| part == "." || part == "..")
        {
            return Err("Refusing recursive delete of a root or dot path".into());
        }
        let mut stack = vec![(remote.trim_end_matches('/').to_owned(), false)];
        let (mut bytes, mut files) = (0u64, 0u64);
        while let Some((path, after_children)) = stack.pop() {
            check_cancel(cancel)?;
            let entry = self
                .remote_entry(&path)?
                .ok_or("Remote entry disappeared during delete")?;
            if entry.is_dir && !entry.is_symlink {
                if after_children {
                    self.delete(&path, true)?;
                } else {
                    let children = self.list_nofollow(&path)?;
                    stack.push((path.clone(), true));
                    for entry in children {
                        stack.push((remote_child(&path, &entry.name), false));
                    }
                }
            } else {
                self.delete(&path, false)?;
                bytes += entry.size;
                files += 1;
                progress(TransferProgress { path, bytes, files });
            }
        }
        Ok(())
    }

    fn list_nofollow(&mut self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        match self.backend()? {
            Backend::Ftp(ftp) => ftp.list_nofollow(path),
            Backend::Sftp { .. } => self.list(path),
        }
    }

    fn remote_entry(&mut self, path: &str) -> Result<Option<RemoteEntry>, String> {
        validate_text(path)?;
        match self.backend()? {
            Backend::Sftp { sftp, .. } => match sftp.lstat(sftp_path(path)?) {
                Ok(stat) => Ok(Some(RemoteEntry {
                    name: path.rsplit('/').next().unwrap_or("").into(),
                    is_dir: stat.is_dir(),
                    size: stat.size.unwrap_or(0),
                    is_symlink: stat.file_type().is_symlink(),
                    modified: stat.mtime.and_then(|t| i64::try_from(t).ok()),
                    mode: stat.perm.map(|p| p & 0o7777),
                    permission: None,
                })),
                Err(e) if matches!(e.code(), ssh2::ErrorCode::SFTP(2 | 10)) => Ok(None),
                Err(e) => Err(err(e)),
            },
            Backend::Ftp(ftp) => {
                let path = path.trim_end_matches('/');
                if path.is_empty() {
                    return Ok(Some(RemoteEntry {
                        name: "/".into(),
                        is_dir: true,
                        ..Default::default()
                    }));
                }
                let (parent, name) = path.rsplit_once('/').unwrap_or((".", path));
                validate_name(name)?;
                Ok(ftp
                    .list_nofollow(if parent.is_empty() { "/" } else { parent })?
                    .into_iter()
                    .find(|entry| entry.name == name))
            }
        }
    }
    pub fn connect(config: &Config) -> Result<Self, String> {
        Self::connect_inner(config).map_err(|mut error| {
            // The host-key challenge contains no credentials. Preserve its
            // machine-readable candidate even if a short password happens to
            // occur in the public fingerprint's base64 representation.
            if serde_json::from_str::<serde_json::Value>(&error)
                .ok()
                .and_then(|v| v.get("kind").and_then(|k| k.as_str()).map(str::to_owned))
                .is_some_and(|kind| kind == "unknown_host_key" || kind == "host_key_mismatch")
            {
                return error;
            }
            for secret in [&config.password, &config.key_passphrase] {
                if !secret.is_empty() {
                    error = error.replace(secret, "[redacted]");
                }
            }
            error
        })
    }

    fn connect_inner(config: &Config) -> Result<Self, String> {
        for value in [
            &config.host,
            &config.user,
            &config.password,
            &config.key_passphrase,
        ] {
            validate_text(value)?;
        }
        if config.host.is_empty() {
            return Err("Host is required".into());
        }
        let protocol = config.protocol.to_ascii_lowercase();
        if !["ftp", "ftps", "sftp"].contains(&protocol.as_str()) {
            return Err(format!("Unsupported remote protocol: {}", config.protocol));
        }
        if config.port == 0 {
            return Err("Remote port must be between 1 and 65535".into());
        }
        let port = config.port;
        let stream = socket(&config.host, port)?;
        let backend = match protocol.as_str() {
            "ftp" | "ftps" => {
                let label = config.encoding_name.trim().to_ascii_lowercase();
                let label = match label.as_str() {
                    "" => "utf-8",
                    "949" | "cp949" | "windows-949" => "euc-kr",
                    "932" | "cp932" => "shift_jis",
                    "936" | "cp936" => "gbk",
                    "950" | "cp950" => "big5",
                    _ => &label,
                };
                let encoding = encoding_rs::Encoding::for_label(label.as_bytes())
                    .ok_or("Unsupported FTP encoding label")?;
                if !encoding.is_ascii_compatible() {
                    return Err("FTP encoding must preserve ASCII command framing".into());
                }
                let tls = if protocol == "ftps" {
                    // Native trust store and hostname checks are both enabled by default.
                    Some(native_tls::TlsConnector::new().map_err(err)?)
                } else {
                    None
                };
                Backend::Ftp(Box::new(Ftp::connect(config, stream, encoding, tls)?))
            }
            "sftp" => {
                let mut session = Session::new().map_err(err)?;
                session.set_timeout(TIMEOUT.as_millis() as u32);
                let transport = stream.try_clone().map_err(err)?;
                session.set_tcp_stream(stream);
                session.handshake().map_err(err)?;
                let (key, _) = session
                    .host_key()
                    .ok_or("SSH server provided no host key")?;
                let candidate = format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(key)));
                if !trusted_fingerprint(&config.fingerprint, &candidate) {
                    return Err(serde_json::json!({
                        "kind": if config.fingerprint.trim().is_empty() { "unknown_host_key" } else { "host_key_mismatch" },
                        "host": config.host, "port": port, "candidate": candidate,
                        "message": "Verify this SHA256 fingerprint through a trusted channel before accepting it"
                    }).to_string());
                }
                if config.private_key.as_os_str().is_empty() {
                    session
                        .userauth_password(&config.user, &config.password)
                        .map_err(err)?;
                } else {
                    let passphrase = if config.key_passphrase.is_empty() {
                        None
                    } else {
                        Some(config.key_passphrase.as_str())
                    };
                    session
                        .userauth_pubkey_file(&config.user, None, &config.private_key, passphrase)
                        .map_err(err)?;
                }
                if !session.authenticated() {
                    return Err("SSH authentication failed".into());
                }
                let sftp = session.sftp().map_err(err)?;
                Backend::Sftp {
                    sftp,
                    session,
                    transport,
                }
            }
            _ => return Err(format!("Unsupported remote protocol: {}", config.protocol)),
        };
        Ok(Self {
            backend: Some(backend),
            warnings: Vec::new(),
            browse_config: None,
            browse_epoch: 0,
            browse_cwd: None,
        })
    }

    /// Only the pane browsing adapter opts in. Transfers, raw commands,
    /// conflict checks and recursive operations retain their original path.
    pub fn connect_for_browse(config: &Config) -> Result<Self, String> {
        let mut client = Self::connect(config)?;
        client.browse_config = Some(BrowseConfig(config.clone()));
        Ok(client)
    }

    pub fn browse_epoch(&self) -> u64 {
        self.browse_epoch
    }

    pub fn disable_browse_reconnect(&mut self) {
        self.browse_config = None;
    }

    fn backend(&mut self) -> Result<&mut Backend, String> {
        self.backend
            .as_mut()
            .ok_or("Connection is closed; reconnect before continuing".into())
    }

    pub fn pwd(&mut self) -> Result<String, String> {
        let result = match self.backend()? {
            Backend::Ftp(ftp) => ftp.stream.pwd().map_err(err),
            Backend::Sftp { sftp, .. } => sftp
                .realpath(Path::new("."))
                .map_err(err)?
                .into_os_string()
                .into_string()
                .map_err(|_| "SFTP returned a non-Unicode path".into()),
        };
        if let Ok(path) = &result {
            self.browse_cwd = Some(path.clone());
        }
        result
    }

    /// C# RemoteWindow.NavigateAsync. FTP sends the path as is as "CWD path" (CDUP for ".."), and even when refused reads the server-chosen path with PWD
    /// (second value = the refusal reply text). SFTP resolves it relative to the current path like SSH.NET ChangeDirectory (realpath)
    /// and checks that it opens as a folder.
    pub fn change_directory(
        &mut self,
        current: &str,
        path: &str,
    ) -> Result<(String, Option<String>), String> {
        validate_text(path)?;
        if matches!(self.backend()?, Backend::Ftp(_)) {
            let command = if path == ".." {
                "CDUP".to_owned()
            } else {
                format!("CWD {path}")
            };
            let rejected = self.command(&command).err();
            return Ok((self.pwd()?, rejected));
        }
        let Backend::Sftp { sftp, .. } = self.backend()? else {
            return Err("Connection is closed; reconnect before continuing".into());
        };
        let target = if path.is_empty() { "." } else { path };
        let joined = if target.starts_with('/') {
            target.to_owned()
        } else {
            format!("{}/{}", current.trim_end_matches('/'), target)
        };
        let real = sftp.realpath(sftp_path(&joined)?).map_err(err)?;
        let mut directory = sftp.opendir(&real).map_err(err)?;
        let _ = directory.close();
        let real = real
            .into_os_string()
            .into_string()
            .map_err(|_| "SFTP returned a non-Unicode path")?;
        Ok((real, None))
    }

    /// C# ExecuteSshCommand (SshClient.RunCommand(command).Result): runs one command on the SSH session of the SFTP connection and returns standard output.
    pub fn exec(&mut self, command: &str) -> Result<String, String> {
        validate_text(command)?;
        match self.backend()? {
            Backend::Sftp { session, .. } => {
                let mut channel = session.channel_session().map_err(err)?;
                channel.exec(command).map_err(err)?;
                let mut output = Vec::new();
                channel.read_to_end(&mut output).map_err(err)?;
                let _ = channel.wait_close();
                Ok(String::from_utf8_lossy(&output).into_owned())
            }
            Backend::Ftp(_) => Err("SSH commands need an SFTP connection".into()),
        }
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        let result = self.list_checked(path, None);
        if result.as_ref().is_err_and(|e| e.retry) {
            self.invalidate();
            self.browse_epoch = self.browse_epoch.wrapping_add(1);
        }
        result.map_err(|e| e.message)
    }

    pub fn list_for_browse(
        &mut self,
        path: &str,
        cancel: &AtomicBool,
    ) -> Result<Vec<RemoteEntry>, String> {
        self.list_for_browse_with_connect(path, cancel, Self::connect)
    }

    // Private connection seam permits owned test fixtures to trust a local
    // CA without changing the system trust store or production TLS policy.
    fn list_for_browse_with_connect(
        &mut self,
        path: &str,
        cancel: &AtomicBool,
        connect: impl FnOnce(&Config) -> Result<Self, String>,
    ) -> Result<Vec<RemoteEntry>, String> {
        check_cancel(cancel)?;
        let first = match self.list_checked(path, Some(cancel)) {
            Ok(rows) => {
                check_cancel(cancel)?;
                return Ok(rows);
            }
            Err(e) => e,
        };
        // Do not replay a relative path or a failed server-side operation.
        // One fresh authenticated connection, at most one listing retry.
        if !first.retry {
            return Err(first.message);
        }
        self.invalidate();
        self.browse_epoch = self.browse_epoch.wrapping_add(1);
        if !path.starts_with('/') || self.browse_config.is_none() {
            return Err(first.message);
        }
        check_cancel(cancel)?;
        let config = &self.browse_config.as_ref().unwrap().0;
        let mut fresh =
            connect(config).map_err(|e| format!("{}; reconnect failed: {e}", first.message))?;
        check_cancel(cancel)?;
        // Restore the confirmed control CWD before exposing the new session
        // to later explicit operations. SFTP pane paths are absolute.
        if config.protocol.eq_ignore_ascii_case("ftp")
            || config.protocol.eq_ignore_ascii_case("ftps")
        {
            let cwd = self
                .browse_cwd
                .as_deref()
                .ok_or("Cannot safely restore FTP working directory")?;
            let home = fresh.pwd()?;
            if home != cwd {
                let (restored, rejected) = fresh.change_directory(&home, cwd)?;
                if rejected.is_some() || restored != cwd {
                    return Err("Could not restore FTP working directory after reconnect".into());
                }
            }
        }
        check_cancel(cancel)?;
        let rows = fresh
            .list_checked(path, Some(cancel))
            .map_err(|e| e.message)?;
        check_cancel(cancel)?;
        self.backend = fresh.backend.take();
        Ok(rows)
    }

    fn list_checked(
        &mut self,
        path: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<RemoteEntry>, BrowseFailure> {
        let check = || {
            if let Some(cancel) = cancel {
                check_cancel(cancel)?;
            }
            Ok::<(), String>(())
        };
        check()?;
        validate_text(path)?;
        match self.backend.as_mut().ok_or_else(|| {
            BrowseFailure::disconnected("Connection is closed; reconnect before continuing")
        })? {
            Backend::Ftp(ftp) => {
                // Drain the existing LIST/MLSD exchange rather than leave
                // an unread final control reply on a healthy connection.
                let rows = ftp.list(path)?;
                check()?;
                Ok(rows)
            }
            Backend::Sftp { sftp, .. } => {
                let mut directory = sftp.opendir(sftp_path(path)?).map_err(BrowseFailure::ssh)?;
                let mut entries = Vec::new();
                loop {
                    if let Err(message) = check() {
                        directory.close().map_err(BrowseFailure::ssh)?;
                        return Err(message.into());
                    }
                    match directory.readdir() {
                        Ok((name, stat)) => {
                            let name = name
                                .into_os_string()
                                .into_string()
                                .map_err(|_| "SFTP returned a non-Unicode name")?;
                            if name == "." || name == ".." {
                                continue;
                            }
                            validate_name(&name)?;
                            entries.push(RemoteEntry {
                                name,
                                is_dir: stat.is_dir(),
                                size: stat.size.unwrap_or(0),
                                is_symlink: stat.file_type().is_symlink(),
                                modified: stat.mtime.and_then(|t| i64::try_from(t).ok()),
                                mode: stat.perm.map(|p| p & 0o7777),
                                permission: None,
                            });
                        }
                        Err(e) if e.code() == ssh2::ErrorCode::Session(-16) => break, // libssh2's readdir EOF.
                        Err(e) => return Err(BrowseFailure::ssh(e)),
                    }
                }
                directory.close().map_err(BrowseFailure::ssh)?;
                check()?;
                Ok(entries)
            }
        }
    }

    /// Original btnResume enabled: FTP asks whether REST is accepted like Synapse CanResume (true when "REST 1" gives 350 at login; here "REST 0",
    /// which does not affect the next transfer), SFTP always can.
    pub fn can_resume(&mut self) -> bool {
        match self.backend.as_mut() {
            Some(Backend::Ftp(ftp)) => ftp.stream.rest(0).is_ok(),
            Some(Backend::Sftp { .. }) => true,
            None => false,
        }
    }

    /// Original FUN_00467f0c (+0x40 resume download, start = local size): appends the rest of the remote file after the local partial file (FTP REST, SFTP seek).
    pub fn download_resume(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.download_resume_reporting(remote, local, cancel, &mut |_| {})
            .map(|_| ())
    }

    fn download_resume_reporting(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        report: &mut dyn FnMut(u64),
    ) -> Result<u64, String> {
        validate_text(remote)?;
        check_cancel(cancel)?;
        if matches!(self.backend, Some(Backend::Ftp(_))) {
            let entry = self
                .remote_entry(remote)?
                .ok_or("Remote resume source does not exist")?;
            if entry.is_dir || entry.is_symlink {
                return Err(
                    "Download source must be a regular file; symbolic links are not followed"
                        .into(),
                );
            }
        }
        let mut output = open_resume_local(local, true)?;
        let offset = output.metadata().map_err(err)?.len();
        let mut remote_times = None;
        let mut transferred = 0u64;
        let mut sftp_broken = false;
        let result: Result<(), String> = match self.backend()? {
            Backend::Ftp(ftp) => (|| {
                let size = match ftp.stream.size_cancel(remote, cancel) {
                    Ok(n) => Some(n as u64),
                    Err(FtpError::UnexpectedResponse(_)) => None,
                    Err(error) => return Err(err(error)),
                };
                if size.is_some_and(|size| size < offset) {
                    return Err("Local partial file is larger than the remote file".into());
                }
                match ftp.stream.mtime_cancel(remote, cancel) {
                    Ok(mtime) => remote_times = Some((mtime, mtime)),
                    Err(FtpError::UnexpectedResponse(_)) => {}
                    Err(error) => return Err(err(error)),
                }
                // Compare and continue on one RETR stream, rather than
                // reopening a potentially changed source after checking it.
                ftp.stream.rest_cancel(0, cancel).map_err(err)?;
                let mut data = ftp.data("RETR", remote, cancel)?;
                let copied = with_data_cancel(&mut data, cancel, |stream| {
                    resume_download_stream(stream, &mut output, offset, size, cancel, report)
                })
                .map_err(|error| {
                    data.abort();
                    error
                })?;
                transferred = offset.checked_add(copied).ok_or("Transfer size overflow")?;
                ftp.stream.finalize_retr_cancel(data, cancel).map_err(err)?;
                if size.is_some_and(|size| size != offset + copied) {
                    return Err("Resumed download size did not match remote file".into());
                }
                Ok(())
            })(),
            Backend::Sftp {
                sftp,
                session,
                transport,
            } => (|| {
                let path = sftp_path(remote)?;
                let stat =
                    sftp_request_cancel(session, transport, cancel, &mut sftp_broken, || {
                        sftp.lstat(path)
                    })?;
                if !stat.is_file() {
                    return Err(
                        "Download source must be a regular file; symbolic links are not followed"
                            .into(),
                    );
                }
                if let Some(mtime) = stat.mtime.and_then(|time| i64::try_from(time).ok()) {
                    remote_times = Some((
                        stat.atime
                            .and_then(|time| i64::try_from(time).ok())
                            .unwrap_or(mtime),
                        mtime,
                    ));
                }
                if stat.size.is_some_and(|size| size < offset) {
                    return Err("Local partial file is larger than the remote file".into());
                }
                let input =
                    sftp_request_cancel(session, transport, cancel, &mut sftp_broken, || {
                        sftp.open(path)
                    })?;
                let copied = with_sftp_data_cancel(
                    input,
                    session,
                    transport,
                    cancel,
                    &mut sftp_broken,
                    |data| {
                        resume_download_stream(data, &mut output, offset, stat.size, cancel, report)
                    },
                )?;
                transferred = offset.checked_add(copied).ok_or("Transfer size overflow")?;
                if stat.size.is_some_and(|size| size != offset + copied) {
                    return Err("Resumed download size did not match remote file".into());
                }
                Ok(())
            })(),
        };
        if sftp_broken || (result.is_err() && matches!(self.backend, Some(Backend::Ftp(_)))) {
            self.invalidate();
        }
        result?;
        output.sync_all().map_err(err)?;
        if let Some((atime, mtime)) = remote_times
            && let Err(error) = filetime::set_file_handle_times(
                &output,
                Some(filetime::FileTime::from_unix_time(atime, 0)),
                Some(filetime::FileTime::from_unix_time(mtime, 0)),
            )
        {
            self.warnings.push(format!(
                "Resumed bytes received; timestamps could not be preserved for {}: {error}",
                local.display()
            ));
        }
        Ok(transferred)
    }

    /// Original FUN_0087c2f0 (FTP resume upload = Synapse StoreFile Restore: REST remote size + STOR) and SFTP PutFile (resume):
    /// appends the rest of the local file after the remote partial file. It writes in place, so no temporary name is used.
    pub fn upload_resume(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.upload_resume_reporting(local, remote, cancel, &mut |_| {})
            .map(|_| ())
    }

    fn upload_resume_reporting(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        report: &mut dyn FnMut(u64),
    ) -> Result<u64, String> {
        self.upload_resume_reporting_impl(local, remote, cancel, report, None)
    }

    fn upload_resume_reporting_impl(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        report: &mut dyn FnMut(u64),
        proofs: Option<&mut UploadedSources>,
    ) -> Result<u64, String> {
        validate_text(remote)?;
        check_cancel(cancel)?;
        let mut input = if proofs.is_some() {
            UploadInput::Move(MoveUploadReader::open(local)?)
        } else {
            UploadInput::Copy(open_resume_local(local, false)?)
        };
        let meta = match &input {
            UploadInput::Copy(file) => file.metadata(),
            UploadInput::Move(reader) => reader.input.metadata(),
        }
        .map_err(err)?;
        let mut preparation_broken = false;
        let existing = match self.backend()? {
            Backend::Sftp {
                sftp,
                session,
                transport,
            } => {
                let path = sftp_path(remote)?;
                sftp_request_cancel(session, transport, cancel, &mut preparation_broken, || {
                    match sftp.lstat(path) {
                        Ok(stat) => Ok(Some(RemoteEntry {
                            is_dir: stat.is_dir(),
                            is_symlink: stat.file_type().is_symlink(),
                            size: stat.size.unwrap_or(u64::MAX),
                            ..Default::default()
                        })),
                        Err(e) if matches!(e.code(), ssh2::ErrorCode::SFTP(2 | 10)) => Ok(None),
                        Err(e) => Err(e),
                    }
                })
            }
            Backend::Ftp(_) => self.remote_entry(remote),
        };
        if preparation_broken {
            self.invalidate();
        }
        let existing = existing?.ok_or("Remote resume target does not exist")?;
        if existing.is_dir || existing.is_symlink {
            return Err("Remote resume target must be a regular file".into());
        }
        let offset = existing.size;
        if offset > meta.len() {
            return Err("Remote file is larger than the local file".into());
        }
        let source_mtime = filetime::FileTime::from_last_modification_time(&meta).unix_seconds();
        let source_atime = filetime::FileTime::from_last_access_time(&meta).unix_seconds();
        let mut metadata_warning = None;
        let mut transferred = 0u64;
        let mut sftp_broken = false;
        let result: Result<(), String> = match self.backend()? {
            Backend::Ftp(ftp) => (|| {
                // Read and validate the entire existing remote partial
                // before issuing a mutating STOR. Finish the RETR reply
                // before sending any other FTP control command.
                if ftp.stream.size_cancel(remote, cancel).map_err(err)? as u64 != offset {
                    return Err("Remote partial file changed before resume".into());
                }
                let before_mtime = match ftp.stream.mtime_cancel(remote, cancel) {
                    Ok(time) => Some(time),
                    Err(FtpError::UnexpectedResponse(_)) => None,
                    Err(error) => return Err(err(error)),
                };
                ftp.stream.rest_cancel(0, cancel).map_err(err)?;
                let mut prefix = ftp.data("RETR", remote, cancel)?;
                with_data_cancel(&mut prefix, cancel, |data| {
                    verify_upload_prefix(&mut input, data, offset, cancel, report)
                })
                .map_err(|error| {
                    prefix.abort();
                    error
                })?;
                ftp.stream
                    .finalize_retr_cancel(prefix, cancel)
                    .map_err(err)?;
                check_cancel(cancel)?;
                if ftp.stream.size_cancel(remote, cancel).map_err(err)? as u64 != offset
                    || (before_mtime.is_some()
                        && Some(ftp.stream.mtime_cancel(remote, cancel).map_err(err)?)
                            != before_mtime)
                {
                    return Err("Remote partial file changed during prefix verification".into());
                }
                check_cancel(cancel)?;
                if offset == meta.len() {
                    transferred = offset;
                    return Ok(());
                }
                ftp.stream.rest_cancel(offset, cancel).map_err(err)?;
                let mut data = ftp.data("STOR", remote, cancel)?;
                let copied = copy_ftp_upload(
                    &mut input,
                    &mut data,
                    cancel,
                    offset,
                    Some(meta.len().saturating_sub(offset)),
                    report,
                )?;
                transferred = offset.checked_add(copied).ok_or("Transfer size overflow")?;
                ftp.stream
                    .finalize_put_stream(data, cancel)
                    .map_err(|e| format!("FTP data completion: {e}"))?;
                if offset + copied != meta.len() {
                    return Err("Upload source size changed during transfer".into());
                }
                if ftp.stream.size_cancel(remote, cancel).map_err(err)? as u64 != meta.len() {
                    return Err("Resumed upload size verification failed".into());
                }
                if let Err(error) = ftp.stream.set_mtime_cancel(remote, source_mtime, cancel) {
                    if !matches!(error, FtpError::UnexpectedResponse(_)) {
                        return Err(err(error));
                    }
                    metadata_warning = Some(format!(
                        "Resumed bytes sent; modification time could not be preserved for {remote}: {error}"
                    ));
                }
                Ok(())
            })(),
            Backend::Sftp {
                sftp,
                session,
                transport,
            } => (|| {
                let path = sftp_path(remote)?;
                let output =
                    sftp_request_cancel(session, transport, cancel, &mut sftp_broken, || {
                        sftp.open_mode(
                            path,
                            OpenFlags::READ | OpenFlags::WRITE,
                            0o600,
                            OpenType::File,
                        )
                    })?;
                let copied = with_sftp_data_cancel(
                    output,
                    session,
                    transport,
                    cancel,
                    &mut sftp_broken,
                    |data| {
                        // Use one read/write handle from validation to
                        // append, never reopen the checked path for writing.
                        verify_upload_prefix(&mut input, data, offset, cancel, report)?;
                        data.file.seek(SeekFrom::Start(offset)).map_err(err)?;
                        copy_cancel_reporting(
                            &mut input,
                            data,
                            cancel,
                            offset,
                            Some(meta.len().saturating_sub(offset)),
                            report,
                        )
                    },
                )?;
                transferred = offset.checked_add(copied).ok_or("Transfer size overflow")?;
                if offset + copied != meta.len()
                    || sftp_request_cancel(session, transport, cancel, &mut sftp_broken, || {
                        sftp.stat(path)
                    })?
                    .size
                        != Some(meta.len())
                {
                    return Err("Resumed upload size verification failed".into());
                }
                if let (Ok(atime), Ok(mtime)) =
                    (u64::try_from(source_atime), u64::try_from(source_mtime))
                    && let Err(error) = sftp_request_cancel_typed(
                        session,
                        transport,
                        cancel,
                        &mut sftp_broken,
                        || {
                            sftp.setstat(
                                path,
                                ssh2::FileStat {
                                    size: None,
                                    uid: None,
                                    gid: None,
                                    perm: None,
                                    atime: Some(atime),
                                    mtime: Some(mtime),
                                },
                            )
                        },
                    )?
                {
                    metadata_warning = Some(format!(
                        "Resumed bytes sent; timestamps could not be preserved for {remote}: {error}"
                    ));
                }
                Ok(())
            })(),
        };
        if let Some(warning) = metadata_warning {
            self.warnings.push(warning);
        }
        if sftp_broken || (result.is_err() && matches!(self.backend, Some(Backend::Ftp(_)))) {
            self.invalidate();
        }
        result?;
        if let (UploadInput::Move(reader), Some(proofs)) = (input, proofs) {
            reader.committed(proofs)?;
        }
        Ok(transferred)
    }

    pub fn download(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.download_reporting(remote, local, cancel, &mut |_| {})
            .map(|_| ())
    }

    fn download_reporting(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        report: &mut dyn FnMut(u64),
    ) -> Result<u64, String> {
        validate_text(remote)?;
        check_cancel(cancel)?;
        validate_local_name(remote.rsplit('/').next().unwrap_or(""))?;
        if matches!(self.backend, Some(Backend::Ftp(_))) {
            let entry = self
                .remote_entry(remote)?
                .ok_or("Remote download source does not exist")?;
            if entry.is_symlink || entry.is_dir {
                return Err(
                    "Download source must be a regular file; symbolic links are not followed"
                        .into(),
                );
            }
        }
        let (temp, mut output) = LocalTemp::create(local)?;
        let mut remote_times = None;
        let mut metadata_warning = None;
        let mut transferred = 0u64;
        let mut sftp_broken = false;
        let result: Result<(), String> = match self.backend()? {
            Backend::Ftp(ftp) => (|| {
                let size = match ftp.stream.size_cancel(remote, cancel) {
                    Ok(n) => Some(n as u64),
                    Err(FtpError::UnexpectedResponse(_)) => None,
                    Err(error) => return Err(err(error)),
                };
                match ftp.stream.mtime_cancel(remote, cancel) {
                    Ok(mtime) => remote_times = Some((mtime, mtime)),
                    Err(error @ FtpError::UnexpectedResponse(_)) => {
                        metadata_warning = Some(format!(
                            "Remote modification time was unavailable for {remote}: {error}"
                        ))
                    }
                    Err(error) => return Err(err(error)),
                }
                let mut data = ftp.data("RETR", remote, cancel)?;
                let copied = copy_ftp_download(&mut data, &mut output, cancel, 0, size, report)?;
                transferred = 0u64.checked_add(copied).ok_or("Transfer size overflow")?;
                ftp.stream.finalize_retr_cancel(data, cancel).map_err(err)?;
                if size.is_some_and(|size| size != copied) {
                    return Err("Download size did not match remote file".into());
                }
                Ok(())
            })(),
            Backend::Sftp {
                sftp,
                session,
                transport,
            } => (|| {
                let path = sftp_path(remote)?;
                let stat =
                    sftp_request_cancel(session, transport, cancel, &mut sftp_broken, || {
                        sftp.lstat(path)
                    })?;
                if let Some(mtime) = stat.mtime.and_then(|time| i64::try_from(time).ok()) {
                    remote_times = Some((
                        stat.atime
                            .and_then(|time| i64::try_from(time).ok())
                            .unwrap_or(mtime),
                        mtime,
                    ));
                } else {
                    metadata_warning = Some(format!(
                        "Remote modification time was unavailable for {remote}"
                    ));
                }
                if !stat.is_file() {
                    return Err(
                        "Download source must be a regular file; symbolic links are not followed"
                            .into(),
                    );
                }
                let input =
                    sftp_request_cancel(session, transport, cancel, &mut sftp_broken, || {
                        sftp.open(path)
                    })?;
                let copied = with_sftp_data_cancel(
                    input,
                    session,
                    transport,
                    cancel,
                    &mut sftp_broken,
                    |data| copy_cancel_reporting(data, &mut output, cancel, 0, stat.size, report),
                )?;
                transferred = 0u64.checked_add(copied).ok_or("Transfer size overflow")?;
                if stat.size.is_some_and(|size| size != copied) {
                    return Err("Download size did not match remote file".into());
                }
                Ok(())
            })(),
        };
        if sftp_broken || (result.is_err() && matches!(self.backend, Some(Backend::Ftp(_)))) {
            self.invalidate();
        }
        result?;
        if let Some(warning) = metadata_warning {
            self.warnings.push(warning);
        }
        output.sync_all().map_err(err)?;
        drop(output);
        if let Some((atime, mtime)) = remote_times
            && let Err(error) = filetime::set_file_times(
                &temp.0,
                filetime::FileTime::from_unix_time(atime, 0),
                filetime::FileTime::from_unix_time(mtime, 0),
            )
        {
            self.warnings.push(format!(
                "Downloaded bytes verified; timestamps could not be preserved for {}: {error}",
                local.display()
            ));
        }
        check_cancel(cancel)?;
        temp.commit(local)?;
        Ok(transferred)
    }

    pub fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.upload_reporting(local, remote, cancel, &mut |_| {})
            .map(|_| ())
    }

    fn upload_reporting(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        report: &mut dyn FnMut(u64),
    ) -> Result<u64, String> {
        self.upload_reporting_impl(local, remote, cancel, report, None)
    }

    fn upload_reporting_impl(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        report: &mut dyn FnMut(u64),
        proofs: Option<&mut UploadedSources>,
    ) -> Result<u64, String> {
        validate_text(remote)?;
        check_cancel(cancel)?;
        let meta = fs::symlink_metadata(local).map_err(err)?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err("Upload source must be a regular file".into());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return Err("Upload source cannot be a reparse point".into());
            }
        }
        let mut input = if proofs.is_some() {
            let reader = MoveUploadReader::open(local)?;
            if reader.len != meta.len() || reader.modified != meta.modified().ok() {
                return Err("Move upload source changed before opening".into());
            }
            UploadInput::Move(reader)
        } else {
            UploadInput::Copy(File::open(local).map_err(err)?)
        };
        let temporary = remote_temp(remote);
        let source_mtime = filetime::FileTime::from_last_modification_time(&meta).unix_seconds();
        let source_atime = filetime::FileTime::from_last_access_time(&meta).unix_seconds();
        let mut metadata_warning = None;
        let mut transferred = 0u64;
        let mut sftp_broken = false;
        // A failed exclusive open is not ownership of the remote name.
        // Never unlink a pre-existing object after an open collision.
        let mut owns_sftp_temporary = false;
        let result = match self.backend()? {
            Backend::Ftp(ftp) => (|| {
                let mut data = ftp.data("STOR", &temporary, cancel)?;
                let copied =
                    copy_ftp_upload(&mut input, &mut data, cancel, 0, Some(meta.len()), report)?;
                transferred = 0u64.checked_add(copied).ok_or("Transfer size overflow")?;
                ftp.stream
                    .finalize_put_stream(data, cancel)
                    .map_err(|e| format!("FTP data completion: {e}"))?;
                if copied != meta.len() {
                    return Err("Upload source size changed during transfer".into());
                }
                if ftp.stream.size_cancel(&temporary, cancel).map_err(err)? as u64 != copied {
                    return Err("Upload size verification failed".into());
                }
                if let Err(error) = ftp
                    .stream
                    .set_mtime_cancel(&temporary, source_mtime, cancel)
                {
                    if !matches!(error, FtpError::UnexpectedResponse(_)) {
                        return Err(err(error));
                    }
                    metadata_warning = Some(format!(
                        "Uploaded bytes verified; modification time could not be preserved for {remote}: {error}"
                    ));
                }
                Ok(())
            })(),
            Backend::Sftp {
                sftp,
                session,
                transport,
            } => (|| {
                sftp_path(remote)?;
                let temporary_path = sftp_path(&temporary)?;
                let output =
                    sftp_request_cancel(session, transport, cancel, &mut sftp_broken, || {
                        sftp.open_mode(
                            temporary_path,
                            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
                            0o600,
                            OpenType::File,
                        )
                    })?;
                owns_sftp_temporary = true;
                let copied = with_sftp_data_cancel(
                    output,
                    session,
                    transport,
                    cancel,
                    &mut sftp_broken,
                    |data| {
                        copy_cancel_reporting(&mut input, data, cancel, 0, Some(meta.len()), report)
                    },
                )?;
                transferred = 0u64.checked_add(copied).ok_or("Transfer size overflow")?;
                if copied != meta.len()
                    || sftp_request_cancel(session, transport, cancel, &mut sftp_broken, || {
                        sftp.stat(temporary_path)
                    })?
                    .size
                        != Some(copied)
                {
                    return Err("Upload size verification failed".into());
                }
                match (u64::try_from(source_atime), u64::try_from(source_mtime)) {
                    (Ok(atime), Ok(mtime)) => {
                        if let Err(error) = sftp_request_cancel_typed(
                            session,
                            transport,
                            cancel,
                            &mut sftp_broken,
                            || {
                                sftp.setstat(
                                    temporary_path,
                                    ssh2::FileStat {
                                        size: None,
                                        uid: None,
                                        gid: None,
                                        perm: None,
                                        atime: Some(atime),
                                        mtime: Some(mtime),
                                    },
                                )
                            },
                        )? {
                            if !matches!(error.code(), ssh2::ErrorCode::SFTP(_)) {
                                return Err(err(error));
                            }
                            metadata_warning = Some(format!(
                                "Uploaded bytes verified; timestamps could not be preserved for {remote}: {error}"
                            ));
                        }
                    }
                    _ => {
                        metadata_warning = Some(format!(
                            "SFTP cannot preserve pre-epoch timestamps for {remote}"
                        ))
                    }
                }
                Ok(())
            })(),
        };
        if let Some(warning) = metadata_warning {
            self.warnings.push(warning);
        }
        if let Err(error) = result {
            if sftp_broken || matches!(self.backend, Some(Backend::Ftp(_))) {
                // Terminate a session with unread transfer replies. The random
                // partial upload is retained and its exact path is reported.
                self.invalidate();
                return Err(format!(
                    "{error}; temporary remote file may remain: {temporary}"
                ));
            }
            if !owns_sftp_temporary {
                // No successful exclusive open. Even if the server
                // created something before reporting failure, its
                // ownership is unknown; leave that name untouched.
                return Err(format!(
                    "{error}; temporary remote file was not exclusively opened: {temporary}"
                ));
            }
            let cleanup = self.delete(&temporary, false);
            return Err(match cleanup {
                Ok(()) => error,
                Err(e) => format!("{error}; cleanup failed for {temporary}: {e}"),
            });
        }
        // Destination admission is read-only. It must remain cancellable
        // even after all temporary payload bytes have been verified.
        // The first rename below is the transaction boundary.
        let admission = check_cancel(cancel)
            .and_then(|_| self.upload_destination_exists(remote, cancel, &mut sftp_broken))
            .and_then(|exists| {
                check_cancel(cancel)?;
                Ok(exists)
            });
        let exists = match admission {
            Ok(exists) => exists,
            Err(error) => {
                if sftp_broken {
                    self.invalidate();
                    return Err(format!(
                        "{error}; temporary remote file may remain: {temporary}"
                    ));
                }
                let cleanup = self.delete(&temporary, false);
                return Err(match cleanup {
                    Ok(()) => error,
                    Err(e) => format!("{error}; cleanup failed for {temporary}: {e}"),
                });
            }
        };
        let result = self.commit_upload(&temporary, remote, exists);
        if result.is_err() {
            let _ = self.delete(&temporary, false);
        }
        result?;
        if let (UploadInput::Move(reader), Some(proofs)) = (input, proofs) {
            reader.committed(proofs)?;
        }
        Ok(transferred)
    }

    fn upload_destination_exists(
        &mut self,
        remote: &str,
        cancel: &AtomicBool,
        broken: &mut bool,
    ) -> Result<bool, String> {
        let exists = match self.backend()? {
            Backend::Ftp(ftp) => {
                let admission = match ftp.stream.size_cancel(remote, cancel) {
                    Ok(_) => Ok(true),
                    Err(FtpError::UnexpectedResponse(response))
                        if response.status == Status::FileUnavailable =>
                    {
                        Ok(false)
                    }
                    Err(e) => Err(err(e)),
                };
                // A failed or interrupted control read can leave a
                // response outstanding. Never issue cleanup commands on
                // that uncertain session. Report the exact staged path.
                if admission.is_err() {
                    *broken = true;
                }
                admission?
            }
            Backend::Sftp {
                sftp,
                session,
                transport,
            } => {
                let path = sftp_path(remote)?;
                match sftp_request_cancel_typed(session, transport, cancel, broken, || {
                    sftp.lstat(path)
                })? {
                    Ok(stat) => {
                        if stat.is_dir() {
                            return Err("Upload destination is a directory".into());
                        }
                        true
                    }
                    Err(e) if matches!(e.code(), ssh2::ErrorCode::SFTP(2 | 10)) => false,
                    Err(e) => return Err(err(e)),
                }
            }
        };
        Ok(exists)
    }

    fn commit_upload(&mut self, temporary: &str, remote: &str, exists: bool) -> Result<(), String> {
        if !exists {
            return self.rename(temporary, remote);
        }
        // SFTP v3 does not guarantee replace-existing rename. Preserve the old
        // object under a sibling backup until the new object has been committed.
        // Once commit begins, finish or roll back even if cancellation arrives.
        let backup = remote_temp(remote);
        self.rename(remote, &backup)?;
        if let Err(commit) = self.rename(temporary, remote) {
            return match self.rename(&backup, remote) {
                Ok(()) => Err(commit),
                Err(restore) => Err(format!(
                    "Upload commit failed: {commit}; restore failed: {restore}; original file retained at {backup}"
                )),
            };
        }
        self.delete(&backup, false).map_err(|e| {
            format!("Upload committed; old backup could not be removed: {backup}: {e}")
        })
    }

    pub fn mkdir(&mut self, path: &str) -> Result<(), String> {
        validate_text(path)?;
        match self.backend()? {
            Backend::Ftp(ftp) => ftp.stream.mkdir(path).map_err(err),
            Backend::Sftp { sftp, .. } => sftp.mkdir(sftp_path(path)?, 0o755).map_err(err),
        }
    }

    pub fn rename(&mut self, source: &str, destination: &str) -> Result<(), String> {
        validate_text(source)?;
        validate_text(destination)?;
        match self.backend()? {
            Backend::Ftp(ftp) => ftp.stream.rename(source, destination).map_err(err),
            Backend::Sftp { sftp, .. } => sftp
                .rename(
                    sftp_path(source)?,
                    sftp_path(destination)?,
                    Some(ssh2::RenameFlags::empty()),
                )
                .map_err(err),
        }
    }

    /// Removes one object. Recursive directory removal is deliberately a caller
    /// operation so cancellation and confirmation can be applied per entry.
    /// Server-side rmdir fails for nonempty directories and never follows a link.
    pub fn delete(&mut self, path: &str, is_dir: bool) -> Result<(), String> {
        validate_text(path)?;
        match self.backend()? {
            Backend::Ftp(ftp) => {
                if is_dir {
                    ftp.stream.rmdir(path).map_err(err)
                } else {
                    ftp.stream.rm(path).map_err(err)
                }
            }
            Backend::Sftp { sftp, .. } => {
                let path = sftp_path(path)?;
                let stat = sftp.lstat(path).map_err(err)?;
                if is_dir && stat.is_dir() {
                    sftp.rmdir(path).map_err(err)
                } else {
                    sftp.unlink(path).map_err(err)
                }
            }
        }
    }

    /// Executes a single FTP control command. Data transfers, TLS negotiation,
    /// authentication, and arbitrary SSH shell execution are not command APIs.
    pub fn command(&mut self, command: &str) -> Result<String, String> {
        validate_text(command)?;
        let verb = command
            .split_once(' ')
            .map(|p| p.0)
            .unwrap_or(command)
            .to_ascii_uppercase();
        if ![
            "PWD", "CWD", "CDUP", "NOOP", "SYST", "FEAT", "HELP", "STAT", "SITE", "SIZE", "MDTM",
            "MLST", "MKD", "RMD", "DELE", "RNFR", "RNTO",
        ]
        .contains(&verb.as_str())
        {
            return Err(
                "Unsupported control command; use the transfer operations for data commands".into(),
            );
        }
        match self.backend()? {
            Backend::Ftp(ftp) => {
                let expected: Vec<Status> = (200..400)
                    .map(Status::from)
                    .filter(|code| *code != Status::Unknown)
                    .collect();
                ftp.stream
                    .custom_command(command, &expected)
                    .map_err(err)?
                    .as_string()
                    .map_err(err)
            }
            Backend::Sftp { .. } if verb == "PWD" && command.eq_ignore_ascii_case("PWD") => {
                self.pwd()
            }
            Backend::Sftp { .. } if verb == "NOOP" && command.eq_ignore_ascii_case("NOOP") => {
                Ok("OK".into())
            }
            Backend::Sftp { .. } => {
                Err("SFTP has no FTP control channel; use file operations".into())
            }
        }
    }

    fn invalidate(&mut self) {
        match self.backend.take() {
            Some(Backend::Ftp(ftp)) => {
                let _ = ftp.stream.get_ref().shutdown(Shutdown::Both);
            }
            Some(Backend::Sftp { transport, .. }) => {
                let _ = transport.shutdown(Shutdown::Both);
            }
            None => {}
        }
    }

    pub fn close(&mut self) -> Result<(), String> {
        self.browse_config = None;
        self.browse_cwd = None;
        self.browse_epoch = self.browse_epoch.wrapping_add(1);
        match self.backend.take() {
            Some(Backend::Ftp(mut ftp)) => ftp.stream.quit().map_err(err),
            Some(Backend::Sftp {
                mut sftp, session, ..
            }) => {
                sftp.shutdown().map_err(err)?;
                session.disconnect(None, "NDR closed", None).map_err(err)
            }
            None => Ok(()),
        }
    }
}

impl Ftp {
    fn connect(
        config: &Config,
        stream: TcpStream,
        encoding: &'static encoding_rs::Encoding,
        tls: Option<native_tls::TlsConnector>,
    ) -> Result<Self, String> {
        let ftp = EncodedFtp::connect(stream, config, encoding, tls.clone())?;
        Ok(Self {
            stream: ftp,
            passive: config.passive,
            tls,
            host: config.host.clone(),
            encoding,
            mlsd_supported: true,
        })
    }
    // MLSD is allowed to report a symlink-to-directory as type=dir. Recursive
    // operations require POSIX LIST's lstat-style link type. DOS LIST cannot
    // represent that distinction, so it is rejected for recursive operations.
    fn list_nofollow(&mut self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        let previous = self.stream.pwd().map_err(err)?;
        validate_text(path)?;
        validate_text(&previous)?;
        validate_text(path)?;
        let changed = path != previous && path != ".";
        if changed {
            self.stream.cwd(path).map_err(err)?;
        }
        let result = (|| {
            let lines = if self.passive {
                self.stream.list(None).map_err(err)?
            } else {
                self.active_listing("LIST")?
            };
            lines
                .into_iter()
                .filter(|line| !line.starts_with("total "))
                .map(|line| {
                    parse_posix(&line).map_err(|error| {
                        format!(
                            "Recursive FTP operation requires POSIX LIST link metadata: {error}"
                        )
                    })
                })
                .collect()
        })();
        let restore = if changed {
            self.stream.cwd(&previous).map_err(err)
        } else {
            Ok(())
        };
        match (result, restore) {
            (Ok(entries), Ok(())) => Ok(entries),
            (Err(e), _) => Err(e),
            (_, Err(e)) => Err(format!("Could not restore FTP working directory: {e}")),
        }
    }

    fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, BrowseFailure> {
        let previous = self.stream.pwd().map_err(BrowseFailure::ftp)?;
        validate_text(&previous)?;
        validate_text(path)?;
        let changed = path != previous && path != ".";
        if changed {
            self.stream.cwd(path).map_err(BrowseFailure::ftp)?;
        }
        let result: Result<Vec<RemoteEntry>, BrowseFailure> = (|| {
            // Unsupported commands are session capabilities, not per-folder
            // failures. Avoid retrying a rejected MLSD on every refresh.
            let machine = if !self.mlsd_supported {
                None
            } else if self.passive {
                Some(self.stream.mlsd(None).map_err(BrowseFailure::ftp))
            } else {
                Some(self.active_listing_checked("MLSD"))
            };
            if machine.as_ref().is_some_and(|r| {
                r.as_ref()
                    .err()
                    .is_some_and(|e| matches!(e.ftp_status, Some(500 | 502 | 504)))
            }) {
                self.mlsd_supported = false;
            }
            match machine {
                Some(Ok(lines)) => lines
                    .iter()
                    .filter_map(|line| match parse_mlsd(line) {
                        Ok(Some(e)) => Some(Ok(e)),
                        Ok(None) => None,
                        Err(e) => Some(Err(e.into())),
                    })
                    .collect(),
                None | Some(Err(_)) if !self.mlsd_supported => {
                    let lines = if self.passive {
                        self.stream.list(None).map_err(BrowseFailure::ftp)?
                    } else {
                        self.active_listing_checked("LIST")?
                    };
                    lines
                        .into_iter()
                        .filter(|line| !line.starts_with("total "))
                        .map(|line| {
                            if let Ok(entry) = parse_posix(&line) {
                                return Ok(entry);
                            }
                            let file = suppaftp::list::File::from_dos_line(&line).map_err(err)?;
                            validate_name(file.name())?;
                            Ok(RemoteEntry {
                                name: file.name().to_owned(),
                                is_dir: file.is_directory() && !file.is_symlink(),
                                size: file.size() as u64,
                                is_symlink: file.is_symlink(),
                                modified: file
                                    .modified()
                                    .duration_since(UNIX_EPOCH)
                                    .ok()
                                    .and_then(|d| i64::try_from(d.as_secs()).ok()),
                                mode: None,
                                permission: None,
                            })
                        })
                        .collect()
                }
                Some(Err(e)) => Err(e),
                None => Err("FTP listing capability unavailable".into()),
            }
        })();
        // Do not issue a second control command on a known failed transport.
        if result.as_ref().is_err_and(|e| e.retry) {
            return result;
        }
        let restore = if changed {
            self.stream.cwd(&previous).map_err(BrowseFailure::ftp)
        } else {
            Ok(())
        };
        match (result, restore) {
            (Ok(entries), Ok(())) => Ok(entries),
            (Err(e), _) => Err(e),
            (_, Err(mut e)) => {
                e.message = format!("Could not restore FTP working directory: {}", e.message);
                Err(e)
            }
        }
    }

    // suppaftp does not set timeouts on accepted active-listing sockets. Accept
    // and read these explicitly so active FTP/FTPS listings are bounded as well.
    fn data(
        &mut self,
        verb: &str,
        path: &str,
        cancel: &AtomicBool,
    ) -> Result<Box<dyn TransferStream>, String> {
        check_cancel(cancel)?;
        if self.passive {
            let mut data = self.stream.data(verb, path, cancel)?;
            if let Err(error) = check_cancel(cancel) {
                data.abort();
                return Err(error);
            }
            Ok(data)
        } else {
            self.active_data_checked(&format!("{verb} {path}"), Some(cancel))
                .map_err(|e| e.message)
        }
    }

    fn active_data_checked(
        &mut self,
        command: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Box<dyn TransferStream>, BrowseFailure> {
        if let Some(cancel) = cancel {
            check_cancel(cancel)?;
        }
        let control = self.stream.get_ref();
        let listener =
            TcpListener::bind((control.local_addr().map_err(BrowseFailure::io)?.ip(), 0))
                .map_err(BrowseFailure::io)?;
        listener.set_nonblocking(true).map_err(BrowseFailure::io)?;
        let peer = control.peer_addr().map_err(BrowseFailure::io)?.ip();
        let address = listener.local_addr().map_err(BrowseFailure::io)?;
        let eprt = if let Some(cancel) = cancel {
            self.stream
                .command_cancel(
                    &format!(
                        "EPRT |{}|{}|{}|",
                        if address.is_ipv4() { 1 } else { 2 },
                        address.ip(),
                        address.port()
                    ),
                    &[Status::CommandOk],
                    cancel,
                )
                .map(|_| ())
        } else {
            self.stream.eprt(address)
        };
        if let Err(error) = eprt {
            if let (std::net::IpAddr::V4(ip), FtpError::UnexpectedResponse(response)) =
                (address.ip(), &error)
            {
                if matches!(response.status as u32, 500 | 502 | 504 | 522) {
                    let [a, b, c, d] = ip.octets();
                    let port = address.port();
                    let command = format!("PORT {a},{b},{c},{d},{},{}", port / 256, port % 256);
                    if let Some(cancel) = cancel {
                        self.stream
                            .command_cancel(&command, &[Status::CommandOk], cancel)
                    } else {
                        self.stream.custom_command(&command, &[Status::CommandOk])
                    }
                    .map_err(BrowseFailure::ftp)?;
                } else {
                    return Err(BrowseFailure::ftp(error));
                }
            } else {
                return Err(BrowseFailure::ftp(error));
            }
        }
        if let Some(cancel) = cancel {
            check_cancel(cancel)?;
        }
        if let Some(cancel) = cancel {
            self.stream
                .command_cancel(command, &[Status::AboutToSend, Status::AlreadyOpen], cancel)
        } else {
            self.stream
                .custom_command(command, &[Status::AboutToSend, Status::AlreadyOpen])
        }
        .map_err(BrowseFailure::ftp)?;
        let data = accept_active_peer(&listener, peer, cancel)?;
        set_timeout(&data)?;
        if let Some(cancel) = cancel {
            check_cancel(cancel)?;
        }
        if let Some(connector) = &self.tls {
            let secure = connect_active_tls(connector, &self.host, data, cancel)?;
            Ok(Box::new(Wire::Secure(Box::new(secure))))
        } else {
            Ok(Box::new(Wire::Plain(data)))
        }
    }

    fn active_listing(&mut self, command: &str) -> Result<Vec<String>, String> {
        self.active_listing_checked(command).map_err(|e| e.message)
    }

    fn active_listing_checked(&mut self, command: &str) -> Result<Vec<String>, BrowseFailure> {
        let mut data = self.active_data_checked(command, None)?;
        let mut bytes = Vec::new();
        data.read_to_end(&mut bytes).map_err(BrowseFailure::io)?;
        drop(data);
        self.stream
            .finalize_retr_stream(std::io::empty())
            .map_err(BrowseFailure::ftp)?;
        let text = self
            .encoding
            .decode_without_bom_handling_and_without_replacement(&bytes)
            .ok_or("FTP listing cannot be decoded exactly; refusing ambiguous filenames")?;
        Ok(text
            .split_terminator('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
            .filter(|line| !line.is_empty())
            .collect())
    }
}

fn parse_mlsd(line: &str) -> Result<Option<RemoteEntry>, String> {
    let (facts, name) = line.split_once(' ').ok_or("Invalid MLSD line")?;
    let mut kind = None;
    let mut size = 0;
    let mut modified = None;
    let mut mode = None;
    let mut permission = None;
    for fact in facts.split(';') {
        if let Some((key, value)) = fact.split_once('=') {
            if key.eq_ignore_ascii_case("type") {
                kind = Some(value);
            } else if key.eq_ignore_ascii_case("size") {
                size = value.parse::<u64>().map_err(err)?;
            } else if key.eq_ignore_ascii_case("modify") {
                modified = parse_mlsd_time(value);
            } else if key.eq_ignore_ascii_case("unix.mode") {
                mode = u32::from_str_radix(value, 8).ok().map(|m| m & 0o7777);
            } else if key.eq_ignore_ascii_case("perm") {
                permission = Some(value);
            }
        }
    }
    match kind {
        Some(kind) if kind.eq_ignore_ascii_case("cdir") || kind.eq_ignore_ascii_case("pdir") => {
            Ok(None)
        }
        Some(kind) => {
            validate_name(name)?;
            Ok(Some(RemoteEntry {
                name: name.to_owned(),
                is_dir: kind.eq_ignore_ascii_case("dir"),
                size,
                is_symlink: kind.eq_ignore_ascii_case("link")
                    || kind
                        .as_bytes()
                        .windows(5)
                        .any(|part| part.eq_ignore_ascii_case(b"slink")),
                modified,
                mode,
                permission: permission.map(str::to_owned),
            }))
        }
        None => Err("MLSD entry has no type".into()),
    }
}

fn parse_posix(line: &str) -> Result<RemoteEntry, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    parse_posix_at(line, now)
}

/// One `ls -l` line. A time of "Mon DD HH:MM" is this year (relative to now); if that is more than a day in the future, last year.
fn parse_posix_at(line: &str, now: i64) -> Result<RemoteEntry, String> {
    if let Some(fields) = ascii_posix_fields(line) {
        return posix_entry(fields, now);
    }
    parse_posix_regex(line, now)
}

/// Common LIST rows have ASCII metadata and an arbitrary Unicode name.
/// Recognize only this exact subset of the reference regex. Anything
/// ambiguous or using Unicode separators/digits falls back to the regex.
struct PosixFields<'a> {
    permissions: &'a str,
    size: &'a str,
    month: &'a str,
    day: &'a str,
    clock: &'a str,
    name: &'a str,
}

fn ascii_posix_fields(line: &str) -> Option<PosixFields<'_>> {
    let bytes = line.as_bytes();
    let mode = bytes.get(..10)?;
    if !matches!(mode[0], b'd' | b'l' | b'-') || !mode[1..].iter().all(|b| b"rwxstST-".contains(b))
    {
        return None;
    }
    let mut at = 10;
    if matches!(bytes.get(at), Some(b'+' | b'@' | b'.')) {
        at += 1;
    }
    fn field<'a>(line: &'a str, at: &mut usize) -> Option<&'a str> {
        let bytes = line.as_bytes();
        let start = *at;
        while matches!(bytes.get(*at), Some(b' ' | b'\t')) {
            *at += 1;
        }
        if start == *at {
            return None;
        }
        let begin = *at;
        while bytes.get(*at).is_some_and(|b| b.is_ascii_graphic()) {
            *at += 1;
        }
        if begin == *at {
            return None;
        }
        Some(&line[begin..*at])
    }
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let count = field(line, &mut at)?;
    if !digits(count) {
        return None;
    }
    let _user = field(line, &mut at)?;
    let _group = field(line, &mut at)?;
    let size = field(line, &mut at)?;
    let month = field(line, &mut at)?;
    let day = field(line, &mut at)?;
    let clock = field(line, &mut at)?;
    if !digits(size)
        || !digits(day)
        || !(clock.len() == 4 && digits(clock)
            || clock.len() == 5
                && clock.as_bytes()[2] == b':'
                && digits(&clock[..2])
                && digits(&clock[3..]))
        || bytes.get(at) != Some(&b' ')
    {
        return None;
    }
    let name = &line[at + 1..];
    if name.contains('\n') {
        return None;
    }
    Some(PosixFields {
        permissions: &line[..10],
        size,
        month,
        day,
        clock,
        name,
    })
}

fn parse_posix_regex(line: &str, now: i64) -> Result<RemoteEntry, String> {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| regex::Regex::new(r"^([dl-])([rwxstST-]{9})[+@.]?\s+\d+\s+\S+\s+\S+\s+(\d+)\s+(\S+)\s+(\d+)\s+(\d{2}:\d{2}|\d{4}) (.*)$").unwrap());
    let caps = pattern
        .captures(line)
        .ok_or("Unsupported or ambiguous POSIX FTP listing")?;
    posix_entry(
        PosixFields {
            permissions: &line[..10],
            size: &caps[3],
            month: &caps[4],
            day: &caps[5],
            clock: &caps[6],
            name: &caps[7],
        },
        now,
    )
}

fn posix_entry(fields: PosixFields<'_>, now: i64) -> Result<RemoteEntry, String> {
    let link = fields.permissions.as_bytes()[0] == b'l';
    let name = if link {
        if fields.name.matches(" -> ").count() != 1 {
            return Err("Ambiguous FTP symbolic-link name".into());
        }
        fields.name.split_once(" -> ").unwrap().0
    } else {
        fields.name
    };
    validate_name(name)?;
    Ok(RemoteEntry {
        name: name.to_owned(),
        is_dir: fields.permissions.as_bytes()[0] == b'd',
        size: fields.size.parse().map_err(err)?,
        is_symlink: link,
        modified: posix_listing_time(fields.month, fields.day, fields.clock, now),
        mode: Some(posix_mode(&fields.permissions[1..])),
        permission: Some(fields.permissions.to_owned()),
    })
}

/// "rwxr-sr-T" -> permission bits (s/S = setuid/setgid, t/T = sticky, lower case includes execute).
fn posix_mode(text: &str) -> u32 {
    let b = text.as_bytes();
    let mut mode = 0;
    for (group, special) in [(0usize, 0o4000), (1, 0o2000), (2, 0o1000)] {
        let shift = 6 - group as u32 * 3;
        if b[group * 3] == b'r' {
            mode |= 4 << shift;
        }
        if b[group * 3 + 1] == b'w' {
            mode |= 2 << shift;
        }
        match b[group * 3 + 2] {
            b'x' => mode |= 1 << shift,
            b's' | b't' => mode |= (1 << shift) | special,
            b'S' | b'T' => mode |= special,
            _ => {}
        }
    }
    mode
}

/// Date (Gregorian, UTC) -> Unix seconds.
fn unix_seconds(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
) -> Option<i64> {
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Year of Unix seconds (UTC).
fn year_of(seconds: i64) -> i64 {
    let z = seconds.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    yoe + era * 400 + i64::from(month <= 2)
}

/// MLSD modify=YYYYMMDDHHMMSS[.sss](UTC).
fn parse_mlsd_time(value: &str) -> Option<i64> {
    // The first fourteen bytes must be ASCII digits. The optional suffix
    // starts with a dot; retain the existing fractional-part semantics.
    // Avoid six general-purpose integer parses and repeated UTF-8 scans.
    let raw = value.as_bytes();
    if raw.len() < 14 || (raw.len() > 14 && raw[14] != b'.') {
        return None;
    }
    let digits = &raw[..14];
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let two = |i: usize| i64::from((digits[i] - b'0') * 10 + digits[i + 1] - b'0');
    unix_seconds(
        two(0) * 100 + two(2),
        two(4),
        two(6),
        two(8),
        two(10),
        two(12),
    )
}

fn posix_listing_time(month: &str, day: &str, clock_or_year: &str, now: i64) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let month = MONTHS.iter().position(|m| m.eq_ignore_ascii_case(month))? as i64 + 1;
    let day = day.parse::<i64>().ok()?;
    if let Some((hour, minute)) = clock_or_year.split_once(':') {
        let (hour, minute) = (hour.parse().ok()?, minute.parse().ok()?);
        let year = year_of(now);
        let this_year = unix_seconds(year, month, day, hour, minute, 0)?;
        return if this_year > now + 86_400 {
            unix_seconds(year - 1, month, day, hour, minute, 0)
        } else {
            Some(this_year)
        };
    }
    unix_seconds(clock_or_year.parse().ok()?, month, day, 0, 0, 0)
}

#[cfg(test)]
mod listing_tests {
    use super::*;

    // Reference parser from before the allocation and timestamp changes.
    fn legacy_mlsd(line: &str) -> Result<Option<RemoteEntry>, String> {
        let (facts, name) = line.split_once(' ').ok_or("Invalid MLSD line")?;
        let mut kind = None;
        let mut size = 0;
        let mut modified = None;
        let mut mode = None;
        let mut permission = None;
        for fact in facts.split(';') {
            if let Some((key, value)) = fact.split_once('=') {
                if key.eq_ignore_ascii_case("type") {
                    kind = Some(value.to_ascii_lowercase());
                }
                if key.eq_ignore_ascii_case("size") {
                    size = value.parse::<u64>().map_err(err)?;
                }
                if key.eq_ignore_ascii_case("modify") {
                    modified = legacy_mlsd_time(value);
                }
                if key.eq_ignore_ascii_case("unix.mode") {
                    mode = u32::from_str_radix(value, 8).ok().map(|m| m & 0o7777);
                }
                if key.eq_ignore_ascii_case("perm") {
                    permission = Some(value.to_owned());
                }
            }
        }
        match kind.as_deref() {
            Some("cdir" | "pdir") => Ok(None),
            Some(kind) => {
                validate_name(name)?;
                Ok(Some(RemoteEntry {
                    name: name.to_owned(),
                    is_dir: kind == "dir",
                    size,
                    is_symlink: kind == "link" || kind.contains("slink"),
                    modified,
                    mode,
                    permission,
                }))
            }
            None => Err("MLSD entry has no type".into()),
        }
    }
    fn legacy_mlsd_time(value: &str) -> Option<i64> {
        let digits = value.split('.').next()?;
        if digits.len() != 14 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n = |range: std::ops::Range<usize>| digits[range].parse::<i64>().ok();
        unix_seconds(
            n(0..4)?,
            n(4..6)?,
            n(6..8)?,
            n(8..10)?,
            n(10..12)?,
            n(12..14)?,
        )
    }

    #[test]
    fn mlsd_borrowed_facts_match_legacy_including_malformed_and_duplicate_values() {
        let dates = [
            "20240229123456",
            "20240229123456.789",
            "20240229123456.",
            "20240229123456.\u{2603}",
            "00000101000000",
            "20241301121212",
            "20240101240000",
            "20240101000060",
            "20240101000061",
            "2024022912345",
            "20240229123456x",
            "20240229123456\u{e9}",
            "202402291234.56",
            "\u{ff12}0240229123456",
            "",
        ];
        for date in dates {
            assert_eq!(parse_mlsd_time(date), legacy_mlsd_time(date), "{date:?}");
        }
        for kind in [
            "file",
            "DIR",
            "cDiR",
            "PDIR",
            "LiNk",
            "OS.unix=sLiNk:/a",
            "\u{e9}SLINK",
            "",
            "custom",
            "slink",
        ] {
            for name in [
                "normal.txt",
                " name.txt ",
                "\u{d55c}\u{ae00}.txt",
                ".",
                "..",
                "",
                "bad/name",
                "line\nfeed",
            ] {
                for date in dates {
                    let line = format!(
                        "TYPE={kind};size=42;Modify={date};UNIX.mode=0754;perm=radfw; {name}"
                    );
                    assert_eq!(parse_mlsd(&line), legacy_mlsd(&line), "{line:?}");
                }
            }
        }
        for line in [
            "no separator",
            "size=12; orphan",
            "type=file;type=dir;perm=old;perm=new; item",
            "type=dir;size=no;type=cdir; .",
            "type=dir;size=18446744073709551616; item",
            "type=dir;UNIX.mode=invalid; item",
            "type=dir;modify=20240101000000;modify=invalid; item",
            "type=cdir;size=0;perm=a; .",
        ] {
            assert_eq!(parse_mlsd(line), legacy_mlsd(line), "{line:?}");
        }
    }

    #[test]
    #[ignore = "explicit 100k MLSD listing parsing A/B"]
    fn mlsd_listing_parser_ab_benchmark() {
        let lines: Vec<_> = (0..100_000).map(|i| {
            let kind = match i % 13 {0=>"dir",1=>"OS.unix=SLINK:/folder",2=>"cdir",_=>"file"};
            format!("type={kind};size={};modify=20261211123456.120;UNIX.mode=0755;perm=radfw; folder-{:06}-\u{d55c}\u{ae00}", i * 271, i)
        }).collect();
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..7 {
            let mut result = [Vec::new(), Vec::new()];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let parse = if mode == 0 { legacy_mlsd } else { parse_mlsd };
                let start = Instant::now();
                result[mode] = lines
                    .iter()
                    .map(|line| parse(line).unwrap())
                    .collect::<Vec<_>>();
                let ms = start.elapsed().as_secs_f64() * 1000.;
                times[mode].push(ms);
                println!(
                    "MLSD_PARSE_AB round={round} mode={mode} rows={} ms={ms:.3}",
                    lines.len()
                );
            }
            assert_eq!(result[0], result[1]);
        }
        for t in &mut times {
            t.sort_by(f64::total_cmp);
        }
        println!(
            "MLSD_PARSE_MEDIAN rows={} old_ms={:.3} new_ms={:.3}",
            lines.len(),
            times[0][3],
            times[1][3]
        );
    }

    #[test]
    fn posix_ascii_metadata_matches_regex_and_preserves_link_validation() {
        let now = unix_seconds(2026, 12, 11, 0, 0, 0).unwrap();
        for mode in [
            "-rw-r--r--",
            "drwxr-x---",
            "lrwxrwxrwx",
            "-rwsr-xr-T",
            "-wwwwwwwww",
            "xrw-r--r--",
            "-rwxrwxrw?",
            "drwxr-x---+",
            "-rw-r--r--@",
            "-rw-r--r--.",
        ] {
            for sep in [" ", "  ", "\t", "\u{a0}", "\r\n", ""] {
                for clock in ["13:07", "2024", "9:09", "99:99", "\u{ff12}024", "20244"] {
                    for name in [
                        "file.txt",
                        " leading  trailing ",
                        "\u{d55c}\u{ae00}",
                        "bad/name",
                        ".",
                        "",
                        "link -> target",
                        "x -> y -> z",
                        "line\nfeed",
                        "tab\tname",
                    ] {
                        let line = format!(
                            "{mode}{sep}1{sep}user{sep}group{sep}42{sep}Dec{sep}11{sep}{clock} {name}"
                        );
                        assert_eq!(
                            parse_posix_at(&line, now),
                            parse_posix_regex(&line, now),
                            "{line:?}"
                        );
                    }
                }
            }
        }
        let base = b"-rw-r--r-- 12 user group 123456 Dec 11 13:07 file.txt";
        // Mutating every ASCII metadata position also covers malformed
        // boundaries, special characters and numeric overflows.
        for i in 0..base.len() {
            for b in [b' ', b'\t', b'\r', b'\n', b'9', b'a', b':', b'/', 0, 127] {
                let mut mutated = base.to_vec();
                mutated[i] = b;
                let line = std::str::from_utf8(&mutated).unwrap();
                assert_eq!(
                    parse_posix_at(line, now),
                    parse_posix_regex(line, now),
                    "{line:?}"
                );
            }
        }
        let line = "-rw-r--r-- 1 user group 18446744073709551616 Dec 11 2024 overflow";
        assert_eq!(parse_posix_at(line, now), parse_posix_regex(line, now));
        assert!(
            ascii_posix_fields("-rw-r--r-- 1 u g 12 Dec 11 13:07 \u{d55c}\u{ae00}.txt").is_some()
        );
    }

    #[test]
    #[ignore = "explicit 100k POSIX LIST parsing A/B"]
    fn posix_listing_parser_ab_benchmark() {
        let now = unix_seconds(2026, 12, 11, 0, 0, 0).unwrap();
        let lines: Vec<_> = (0..100_000)
            .map(|i| {
                let (mode, name) = match i % 13 {
                    0 => ("drwxr-xr-x+", format!("folder-{i:06}")),
                    1 => ("lrwxrwxrwx", format!("link-{i:06} -> /folder")),
                    _ => ("-rw-r--r--", format!("file-{i:06}-\u{d55c}\u{ae00}.txt")),
                };
                format!("{mode} 1 user group {} Dec 11 13:07 {name}", i * 271)
            })
            .collect();
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..7 {
            let mut results = [Vec::new(), Vec::new()];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let parse = if mode == 0 {
                    parse_posix_regex
                } else {
                    parse_posix_at
                };
                let t = Instant::now();
                results[mode] = lines
                    .iter()
                    .map(|line| parse(line, now).unwrap())
                    .collect::<Vec<_>>();
                let ms = t.elapsed().as_secs_f64() * 1000.;
                times[mode].push(ms);
                println!(
                    "POSIX_PARSE_AB round={round} mode={mode} rows={} ms={ms:.3}",
                    lines.len()
                );
            }
            assert_eq!(results[0], results[1]);
        }
        for t in &mut times {
            t.sort_by(f64::total_cmp);
        }
        println!(
            "POSIX_PARSE_MEDIAN rows={} old_ms={:.3} new_ms={:.3}",
            lines.len(),
            times[0][3],
            times[1][3]
        );
    }

    #[test]
    fn listings_carry_times_and_permission_modes() {
        let entry =
            parse_mlsd("type=file;size=12;modify=20240229123456.789;UNIX.mode=0754; data.bin")
                .unwrap()
                .unwrap();
        assert_eq!(
            (entry.name.as_str(), entry.size, entry.modified, entry.mode),
            ("data.bin", 12, Some(1_709_210_096), Some(0o754))
        );
        assert_eq!(
            parse_mlsd("type=dir; folder").unwrap().unwrap().modified,
            None
        );
        // The listing's own permission text (original attribute cell on FTP panes): MLSD "perm" fact, LIST mode column.
        assert_eq!(
            parse_mlsd("type=dir;perm=eldfmcp; pub")
                .unwrap()
                .unwrap()
                .permission
                .as_deref(),
            Some("eldfmcp")
        );
        assert_eq!(
            parse_mlsd("type=file;size=1; plain")
                .unwrap()
                .unwrap()
                .permission,
            None
        );
        // 2024-06-01 00:00:00 UTC
        let now = unix_seconds(2024, 6, 1, 0, 0, 0).unwrap();
        let file =
            parse_posix_at("-rwsr-xr-T 1 user group 42 Mar 05 13:07 report.txt", now).unwrap();
        assert_eq!(
            (file.mode, file.modified),
            (Some(0o5754), unix_seconds(2024, 3, 5, 13, 7, 0))
        );
        assert_eq!(file.permission.as_deref(), Some("-rwsr-xr-T"));
        let older =
            parse_posix_at("drwxr-x--- 2 user group 4096 Dec 24 08:00 archive", now).unwrap();
        assert_eq!(
            (older.is_dir, older.mode, older.modified),
            (true, Some(0o750), unix_seconds(2023, 12, 24, 8, 0, 0)),
            "a future clock date is last year"
        );
        let dated = parse_posix_at("-rw-r--r-- 1 u g 0 Jan 02 2001 old.txt", now).unwrap();
        assert_eq!(dated.modified, unix_seconds(2001, 1, 2, 0, 0, 0));
        assert_eq!(posix_mode("rwxrwsrwt"), 0o3777);
        assert_eq!(year_of(now), 2024);
        assert_eq!(
            year_of(unix_seconds(2023, 12, 31, 23, 59, 59).unwrap()),
            2023
        );
        assert_eq!(parse_mlsd_time("2024022912345"), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    /// Original FUN_004404c0: received lines as is, sent lines "current remote folder > command", "PASS " masked with '*' from the sixth character, last line selected.
    #[test]
    fn protocol_log_follows_the_original_ftp_log() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(ProtocolLog::default()));
        with_protocol_log(Some(&log), || {
            log::trace!(target: "suppaftp::sync_ftp", "CC IN: {:?}", b"220 Ready\r\n".to_vec());
            log::trace!(target: "suppaftp::sync_ftp", "Code parsed from response: Ready (220)");
            log::trace!(target: "suppaftp::sync_ftp", "CC IN: {:?}", b"220 Ready\r\n".to_vec());
            log::trace!(target: "suppaftp::sync_ftp", "CC OUT: USER bob");
            log.lock().unwrap().prefix = "/pub".into();
            log::trace!(target: "suppaftp::sync_ftp", "CC OUT: PASS secret");
            log::trace!(target: "other", "CC OUT: NOT FTP");
        });
        log::trace!(target: "suppaftp::sync_ftp", "CC OUT: OUTSIDE");
        let log = log.lock().unwrap();
        assert_eq!(
            log.lines,
            ["220 Ready", " > USER bob", "/pub > PASS ******"]
        );
        assert_eq!(log.selected, Some(2));
    }

    struct Fixture {
        child: Child,
        root: PathBuf,
        port: u16,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    impl Fixture {
        fn start(protocol: &str) -> Self {
            let root = std::env::temp_dir().join(temp_name());
            fs::create_dir(&root).unwrap();
            let mut child = Command::new("python")
                .args(["-u", "-c", PYTHON_FIXTURE, protocol])
                .arg(&root)
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("Python fixture is required for this ignored integration test");
            let mut ready = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut ready)
                .unwrap();
            let port = ready
                .trim()
                .parse()
                .expect("Python fixture failed to start");
            Self { child, root, port }
        }
        fn config(&self, protocol: &str) -> Config {
            let ipv6 = protocol.ends_with("-ipv6");
            let protocol = protocol.trim_end_matches("-ipv6");
            Config {
                protocol: if protocol.starts_with("sftp") {
                    "sftp".into()
                } else {
                    protocol.trim_end_matches("-euc-kr").into()
                },
                encoding_name: if protocol.ends_with("-euc-kr") {
                    "EUC-KR".into()
                } else {
                    "UTF-8".into()
                },
                host: if ipv6 { "::1" } else { "127.0.0.1" }.into(),
                port: self.port,
                user: "fixture".into(),
                password: "owned-test-only".into(),
                passive: true,
                ..Config::default()
            }
        }
    }

    // Entirely owned localhost servers and throwaway keys. No user configuration,
    // credentials, trust store, external address, or production server is used.
    const PYTHON_FIXTURE: &str = r#"
import os, sys, socket, threading, time, logging, stat
logging.disable(logging.CRITICAL)
protocol, root = sys.argv[1:]
bind_host = '::1' if protocol.endswith('-ipv6') else '127.0.0.1'
protocol = protocol.removesuffix('-ipv6')
if protocol in ('ftp', 'ftps', 'ftp-euc-kr', 'ftps-euc-kr'):
    from pyftpdlib.authorizers import DummyAuthorizer
    from pyftpdlib.handlers import FTPHandler, TLS_FTPHandler
    from pyftpdlib.servers import FTPServer
    if os.environ.get('NDR_FIXTURE_TRACE'):
        from pyftpdlib.log import config_logging
        logging.disable(logging.NOTSET); config_logging(level=logging.DEBUG)
    handler = FTPHandler
    if protocol.startswith('ftps'):
        import datetime, ipaddress
        from cryptography import x509
        from cryptography.x509.oid import NameOID
        from cryptography.hazmat.primitives import hashes, serialization
        from cryptography.hazmat.primitives.asymmetric import rsa
        key = rsa.generate_private_key(public_exponent=65537,key_size=2048)
        subject = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME,'localhost')])
        cert = x509.CertificateBuilder().subject_name(subject).issuer_name(subject).public_key(key.public_key()).serial_number(x509.random_serial_number()).not_valid_before(datetime.datetime.now(datetime.timezone.utc)-datetime.timedelta(days=1)).not_valid_after(datetime.datetime.now(datetime.timezone.utc)+datetime.timedelta(days=1)).add_extension(x509.SubjectAlternativeName([x509.DNSName('localhost')]),False).sign(key,hashes.SHA256())
        pem = os.path.join(root,'fixture.pem')
        open(pem,'wb').write(key.private_bytes(serialization.Encoding.PEM,serialization.PrivateFormat.TraditionalOpenSSL,serialization.NoEncryption()) + cert.public_bytes(serialization.Encoding.PEM))
        open(os.path.join(root,'fixture-cert.pem'),'wb').write(cert.public_bytes(serialization.Encoding.PEM))
        handler = TLS_FTPHandler
        handler.certfile = pem
        handler.tls_control_required = True
        handler.tls_data_required = True
    if protocol.endswith('-euc-kr'): handler.encoding = 'cp949'
    auth = DummyAuthorizer()
    auth.add_user('fixture','owned-test-only',root,perm='elradfmwMT')
    handler.authorizer = auth
    from pyftpdlib.filesystems import AbstractedFS
    class LinkFS(AbstractedFS):
        def lstat(self,p):
            result = super().lstat(p)
            if os.path.basename(p) == 'virtual-link':
                values=list(result); values[0]=stat.S_IFLNK | 0o777; return os.stat_result(values)
            return result
        def readlink(self,p):
            if os.path.basename(p) == 'virtual-link': return '/link-target-sentinel'
            return super().readlink(p)
    handler.abstracted_fs = LinkFS
    base_handler = handler
    class Handler(base_handler):
        def pause_reply(self,phase):
            marker=os.path.join(root,'inject-ftp-reply-stall')
            if os.path.exists(marker):
                with open(marker) as f: requested=f.read()
                if requested == phase:
                    os.unlink(marker)
                    open(os.path.join(root,'ftp-reply-started'),'wb').close()
                    release=os.path.join(root,'ftp-reply-release')
                    end=time.monotonic()+3
                    while not os.path.exists(release) and time.monotonic()<end:
                        time.sleep(0.01)
        def respond(self,resp,*args,**kwargs):
            if resp.startswith('226'):
                channel=getattr(self,'data_channel',None)
                command=getattr(channel,'cmd',None)
                if command in ('RETR','STOR'):
                    marker=os.path.join(root,'truncate-next-transfer-reply')
                    if os.path.exists(marker):
                        os.unlink(marker)
                        self.push(resp)
                        self.close_when_done()
                        return
                    self.pause_reply(command)
            return super().respond(resp,*args,**kwargs)
        def ftp_SIZE(self,path):
            name=os.path.basename(path)
            if name.startswith('.ndr-transfer-'): self.pause_reply('temporary-size')
            if name == 'size-stall.bin': self.pause_reply('destination-size')
            return super().ftp_SIZE(path)
        def on_file_received(self,p):
            marker=os.path.join(root,'truncate-next-upload')
            if os.path.exists(marker):
                os.unlink(marker)
                with open(p,'r+b') as f: f.truncate(max(0,os.path.getsize(p)-1))
            return super().on_file_received(p)
        def ftp_PWD(self,line):
            marker=os.path.join(root,'drop-next-pwd')
            if os.path.exists(marker):
                os.unlink(marker)
                self.respond('421 Injected connection loss')
                self.close_when_done()
                return
            return super().ftp_PWD(line)
        def ftp_MLSD(self,p):
            gate=os.path.join(root,'pause-next-list')
            if os.path.exists(gate):
                open(os.path.join(root,'list-entered'),'wb').close()
                end=time.monotonic()+5
                while os.path.exists(gate) and time.monotonic()<end:
                    time.sleep(0.01)
            return super().ftp_MLSD(p)
        def ftp_MFMT(self,p,timeval):
            if os.path.exists(os.path.join(root,'reject-metadata')):
                self.respond('502 Timestamp updates are unsupported.'); return
            return super().ftp_MFMT(p,timeval)
        def ftp_RNTO(self,p):
            marker = os.path.join(root,'inject-rename-failure')
            if os.path.basename(p) == 'remote-tree' and os.path.exists(marker):
                os.unlink(marker); self._rnfr=None; self.respond('550 Injected commit failure.'); return
            return super().ftp_RNTO(p)
    handler = Handler
    server = FTPServer((bind_host,0),handler)
    print(server.socket.getsockname()[1],flush=True)
    server.serve_forever(timeout=0.05,blocking=True,handle_exit=False)
else:
    import paramiko
    import base64, hashlib
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import ed25519, ec
    from paramiko import SFTPAttributes, SFTPHandle, SFTP_OK
    if protocol == 'sftp-ed25519':
        raw_key=ed25519.Ed25519PrivateKey.generate()
        key_path=os.path.join(root,'host-ed25519-key')
        open(key_path,'wb').write(raw_key.private_bytes(serialization.Encoding.PEM,serialization.PrivateFormat.OpenSSH,serialization.NoEncryption()))
        key=paramiko.Ed25519Key.from_private_key_file(key_path)
    else: key = paramiko.RSAKey.generate(2048)
    open(os.path.join(root,'host-fingerprint.txt'),'w').write('SHA256:'+base64.b64encode(hashlib.sha256(key.asbytes()).digest()).decode().rstrip('='))
    allowed_keys=[]
    if protocol == 'sftp-ed25519':
        raw_user=ed25519.Ed25519PrivateKey.generate()
        user_path=os.path.join(root,'user-ed25519-key')
        open(user_path,'wb').write(raw_user.private_bytes(serialization.Encoding.PEM,serialization.PrivateFormat.OpenSSH,serialization.NoEncryption()))
        allowed_keys.append(paramiko.Ed25519Key.from_private_key_file(user_path).get_base64())
        raw_user=ec.generate_private_key(ec.SECP256R1())
        for name,fmt in [('user-ecdsa-encrypted-pem',serialization.PrivateFormat.TraditionalOpenSSL),('user-ecdsa-encrypted-openssh',serialization.PrivateFormat.OpenSSH)]:
            user_path=os.path.join(root,name)
            open(user_path,'wb').write(raw_user.private_bytes(serialization.Encoding.PEM,fmt,serialization.BestAvailableEncryption(b'owned-key-passphrase')))
            allowed_keys.append(paramiko.ECDSAKey.from_private_key_file(user_path,password='owned-key-passphrase').get_base64())
    class SSH(paramiko.ServerInterface):
        def check_auth_password(self,u,p):
            with open(os.path.join(root,'auth.log'),'ab') as f: f.write(b'password-auth\n')
            return paramiko.AUTH_SUCCESSFUL if (u,p)==('fixture','owned-test-only') else paramiko.AUTH_FAILED
        def check_auth_publickey(self,u,k):
            with open(os.path.join(root,'auth.log'),'ab') as f: f.write(b'public-key-auth\n')
            return paramiko.AUTH_SUCCESSFUL if u=='fixture' and k.get_base64() in allowed_keys else paramiko.AUTH_FAILED
        def get_allowed_auths(self,u): return 'password,publickey'
        def check_channel_request(self,k,i): return paramiko.OPEN_SUCCEEDED if k=='session' else paramiko.OPEN_FAILED_ADMINISTRATIVELY_PROHIBITED
    class SFTP(paramiko.SFTPServerInterface):
        def path(self,p):
            value = os.path.abspath(os.path.join(root,p.lstrip('/')))
            if os.path.commonpath((value,root)) != root: raise OSError('outside fixture')
            return value
        def canonicalize(self,p): return '/' + os.path.relpath(self.path(p),root).replace('\\','/').replace('.','',1) if p=='.' else p
        def list_folder(self,p):
            try:
                out=[]
                for name in os.listdir(self.path(p)):
                    attr = SFTPAttributes.from_stat(os.lstat(os.path.join(self.path(p),name)))
                    if name == 'virtual-link': attr.st_mode = stat.S_IFLNK | 0o777
                    attr.filename=name
                    out.append(attr)
                return out
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def stat(self,p):
            try:
                if os.path.exists(os.path.join(root,'inject-post-stat-stall')):
                    open(os.path.join(root,'post-stat-started'),'wb').close(); time.sleep(2.5)
                return SFTPAttributes.from_stat(os.stat(self.path(p)))
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def lstat(self,p):
            try:
                if os.path.basename(p) == 'commit-destination.bin' and os.path.exists(os.path.join(root,'inject-commit-stat-stall')):
                    open(os.path.join(root,'commit-stat-started'),'wb').close(); time.sleep(2.5)
                if os.path.basename(p) == 'stalled-stat.bin':
                    open(os.path.join(root,'stall-stat-started'),'wb').close(); time.sleep(2.5)
                attr = SFTPAttributes.from_stat(os.lstat(self.path(p)))
                if os.path.basename(p) == 'virtual-link': attr.st_mode = stat.S_IFLNK | 0o777
                return attr
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def chattr(self,p,attr):
            try:
                if attr.st_mtime is not None and os.path.exists(os.path.join(root,'inject-post-setstat-stall')):
                    open(os.path.join(root,'post-setstat-started'),'wb').close(); time.sleep(2.5)
                if attr.st_mtime is not None and os.path.exists(os.path.join(root,'reject-metadata')): return paramiko.SFTP_OP_UNSUPPORTED
                if attr.st_mode is not None:
                    with open(os.path.join(root,'chmod.log'),'w') as f: f.write(str(attr.st_mode))
                    os.chmod(self.path(p),attr.st_mode)
                if attr.st_mtime is not None:
                    os.utime(self.path(p),(attr.st_atime if attr.st_atime is not None else attr.st_mtime,attr.st_mtime))
                return SFTP_OK
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def open(self,p,flags,attr):
            try:
                marker=os.path.join(root,'inject-upload-name-collision')
                if flags & os.O_EXCL and os.path.basename(p).startswith('.ndr-transfer-') and os.path.exists(marker):
                    os.unlink(marker)
                    with open(self.path(p),'xb') as f: f.write(b'pre-existing remote object')
                    with open(os.path.join(root,'upload-name-collision-path'),'w') as f: f.write(p)
                if os.path.basename(p) == 'stalled-open.bin' or (flags & os.O_WRONLY and os.path.exists(os.path.join(root,'inject-open-stall'))):
                    open(os.path.join(root,'stall-open-started'),'wb').close(); time.sleep(2.5)
                if os.path.basename(p) == 'virtual-link': open(os.path.join(root,'link-followed'),'wb').close()
                fd=os.open(self.path(p),flags | getattr(os,'O_BINARY',0),0o600)
                f=os.fdopen(fd,'r+b' if flags & os.O_RDWR else 'wb' if flags & os.O_WRONLY else 'rb')
                class Handle(SFTPHandle):
                    def read(self,offset,length):
                        if os.path.basename(p) == 'fail-read.bin' and offset >= 65536: return paramiko.SFTP_FAILURE
                        if os.path.basename(p) == 'slow-read.bin':
                            open(os.path.join(root,'read-started'),'wb').close(); time.sleep(0.1)
                        if os.path.basename(p) == 'stalled-read.bin':
                            open(os.path.join(root,'stall-read-started'),'wb').close(); time.sleep(2.5)
                        return super().read(offset,length)
                    def write(self,offset,data):
                        if os.path.exists(os.path.join(root,'inject-write-failure')) and offset >= 65536: return paramiko.SFTP_FAILURE
                        if os.path.exists(os.path.join(root,'inject-write-stall')):
                            open(os.path.join(root,'stall-write-started'),'wb').close(); time.sleep(2.5)
                        return super().write(offset,data)
                h=Handle(flags); h.readfile=f; h.writefile=f
                return h
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def remove(self,p):
            try: os.unlink(self.path(p)); return SFTP_OK
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def rename(self,a,b):
            try:
                marker=os.path.join(root,'inject-rename-failure')
                if os.path.basename(b) == 'remote-tree' and os.path.exists(marker):
                    os.unlink(marker); return paramiko.SFTP_FAILURE
                if os.path.basename(a) == 'commit-destination.bin' and os.path.exists(os.path.join(root,'inject-commit-rename-stall')):
                    open(os.path.join(root,'commit-rename-started'),'wb').close(); time.sleep(0.4)
                if os.path.basename(b) == 'commit-destination.bin' and os.path.exists(os.path.join(root,'inject-commit-replace-failure')):
                    os.unlink(os.path.join(root,'inject-commit-replace-failure')); return paramiko.SFTP_FAILURE
                if os.path.exists(self.path(b)): return paramiko.SFTP_FAILURE
                os.rename(self.path(a),self.path(b)); return SFTP_OK
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def mkdir(self,p,attr):
            try: os.mkdir(self.path(p)); return SFTP_OK
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
        def rmdir(self,p):
            try: os.rmdir(self.path(p)); return SFTP_OK
            except OSError as e: return paramiko.SFTPServer.convert_errno(e.errno)
    def serve(sock):
        transport=paramiko.Transport(sock)
        transport.get_security_options().kex = ('diffie-hellman-group14-sha256',)
        transport.add_server_key(key)
        transport.set_subsystem_handler('sftp',paramiko.SFTPServer,SFTP)
        try:
            transport.start_server(server=SSH())
            while transport.is_active(): time.sleep(0.02)
        except Exception as e: print('SFTP fixture:',repr(e),file=sys.stderr,flush=True)
        finally: transport.close()
    listener=socket.socket()
    listener.bind(('127.0.0.1',0)); listener.listen(5)
    print(listener.getsockname()[1],flush=True)
    while True:
        sock,_=listener.accept()
        threading.Thread(target=serve,args=(sock,),daemon=True).start()
"#;

    #[test]
    fn protocol_injection_is_rejected_without_rewriting_unicode_paths() {
        for value in ["/a\r\nDELE /b", "a\0b", "a\tb", "a\u{7f}b"] {
            assert!(validate_text(value).is_err(), "accepted {value:?}");
        }
        for value in ["/한글/공백 이름.txt", "/a\\b//../literal", " file "] {
            assert!(validate_text(value).is_ok());
        }
    }

    #[test]
    fn sha256_fingerprints_normalize_padding_and_reject_other_hashes() {
        let digest = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert_eq!(
            normalize_fingerprint(&format!(" SHA256:{digest}= ")).unwrap(),
            format!("SHA256:{digest}")
        );
        for value in [
            "",
            "MD5:11:22",
            "SHA256:a",
            "SHA256:!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!",
        ] {
            assert!(normalize_fingerprint(value).is_err(), "accepted {value:?}");
        }
    }

    #[test]
    fn mlsd_preserves_leading_trailing_spaces_and_link_boundaries() {
        let entry = parse_mlsd("type=file;size=7;  한글 이름 ")
            .unwrap()
            .unwrap();
        assert_eq!(entry.name, " 한글 이름 ");
        assert_eq!(entry.size, 7);
        assert!(
            !parse_mlsd("type=OS.unix=slink:/target;size=3; link")
                .unwrap()
                .unwrap()
                .is_dir
        );
        assert!(parse_mlsd("type=pdir; ..").unwrap().is_none());
        assert!(parse_mlsd("type=file; /escape").is_err());
    }

    #[test]
    fn atomic_local_cancel_and_failure_preserve_existing_file() {
        let directory = std::env::temp_dir().join(temp_name());
        fs::create_dir(&directory).unwrap();
        let destination = directory.join("한글.txt");
        fs::write(&destination, b"old content").unwrap();
        {
            let (temp, mut output) = LocalTemp::create(&destination).unwrap();
            let cancelled = AtomicBool::new(true);
            assert!(copy_cancel(&mut &b"new content"[..], &mut output, &cancelled).is_err());
            drop(output);
            drop(temp);
        }
        assert_eq!(fs::read(&destination).unwrap(), b"old content");
        let (temp, mut output) = LocalTemp::create(&destination).unwrap();
        output.write_all(b"new content").unwrap();
        output.sync_all().unwrap();
        drop(output);
        temp.commit(&destination).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"new content");
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn tree_local_names_cannot_escape_or_alias_windows_paths() {
        for name in [
            "..",
            ".",
            "/absolute",
            "a/b",
            "a\\b",
            "C:relative",
            "CON",
            "nul.txt",
            "LPT1.foo",
            "COM¹.txt",
            "LPT².tar.gz",
            "com³",
            "NUL .txt",
            "tail ",
            "tail.",
            "x?y",
        ] {
            assert!(validate_local_name(name).is_err(), "accepted {name:?}");
        }
        assert!(validate_local_name(" 한글 이름.txt").is_ok());
        for name in ["CON", "COM¹.txt", "LPT².tar.gz"] {
            assert!(
                validate_name(name).is_ok(),
                "remote names remain valid away from local download boundaries"
            );
        }
        for name in ["COM0.txt", "COM10.txt", "LPT⁴.txt"] {
            assert!(validate_local_name(name).is_ok());
        }
    }

    #[test]
    fn uploaded_source_proofs_preserve_replaced_and_edited_objects() {
        let root = LocalTree(std::env::temp_dir().join(temp_name()));
        fs::create_dir(&root.0).unwrap();
        let cancel = AtomicBool::new(false);
        for mode in ["edited", "replaced", "cancelled", "unchanged"] {
            let path = root.0.join(mode);
            fs::write(&path, b"before").unwrap();
            let time =
                filetime::FileTime::from_last_modification_time(&fs::metadata(&path).unwrap());
            let mut reader = MoveUploadReader::open(&path).unwrap();
            assert!(
                OpenOptions::new().write(true).open(&path).is_err(),
                "upload handle excludes writes"
            );
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"before");
            let mut proofs = UploadedSources::default();
            reader.committed(&mut proofs).unwrap();
            match mode {
                "edited" => {
                    fs::write(&path, b"edited").unwrap();
                    filetime::set_file_mtime(&path, time).unwrap();
                    assert!(proofs.remove_after_upload(&cancel).is_err());
                    assert_eq!(fs::read(&path).unwrap(), b"edited");
                }
                "replaced" => {
                    let held = root.0.join("held-original");
                    fs::rename(&path, &held).unwrap();
                    fs::write(&path, b"before").unwrap();
                    filetime::set_file_mtime(&path, time).unwrap();
                    assert!(proofs.remove_after_upload(&cancel).is_err());
                    assert_eq!(fs::read(&path).unwrap(), b"before");
                    assert_eq!(fs::read(&held).unwrap(), b"before");
                }
                "cancelled" => {
                    cancel.store(true, Ordering::Relaxed);
                    assert!(proofs.remove_after_upload(&cancel).is_err());
                    assert_eq!(fs::read(&path).unwrap(), b"before");
                    cancel.store(false, Ordering::Relaxed);
                }
                _ => {
                    proofs.remove_after_upload(&cancel).unwrap();
                    assert!(!path.exists());
                }
            }
        }
        let mut proofs = UploadedSources::default();
        proofs.begin_upload().unwrap();
        proofs.claim_destination("/root", true).unwrap();
        proofs.claim_destination("/root/nested", true).unwrap();
        proofs.claim_destination("/root/nested/a", false).unwrap();
        assert!(proofs.claim_destination("/root/nested/A", false).is_err());
        assert!(
            proofs
                .claim_destination("/root/nested/a/child", false)
                .is_err()
        );
        proofs.claim_destination("/other/item", false).unwrap();
        assert!(proofs.claim_destination("/other", false).is_err());
        proofs.begin_upload().unwrap();
        assert!(proofs.claim_destination("/root/b", false).is_err());
        assert!(proofs.claim_destination("/new/name.", false).is_err());
    }

    #[test]
    #[ignore = "owned localhost move upload; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
    fn owned_move_upload_proofs_fixture() {
        use crate::fsops::ConflictChoice;
        let cancel = AtomicBool::new(false);
        let data: Vec<u8> = (0..2 * 1024 * 1024u32)
            .map(|i| (i.wrapping_mul(17) % 251) as u8)
            .collect();
        for protocol in ["ftp", "ftps", "sftp"] {
            let fixture = Fixture::start(protocol);
            let mut config = fixture.config(protocol);
            let mut client = if protocol == "ftps" {
                config.host = "localhost".into();
                let cert = native_tls::Certificate::from_pem(
                    &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
                )
                .unwrap();
                let mut builder = native_tls::TlsConnector::builder();
                builder.add_root_certificate(cert);
                let ftp = Ftp::connect(
                    &config,
                    socket(&config.host, config.port).unwrap(),
                    encoding_rs::UTF_8,
                    Some(builder.build().unwrap()),
                )
                .unwrap();
                Client {
                    backend: Some(Backend::Ftp(Box::new(ftp))),
                    warnings: Vec::new(),
                    browse_config: None,
                    browse_epoch: 0,
                    browse_cwd: None,
                }
            } else {
                if protocol == "sftp" {
                    config.fingerprint =
                        fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
                }
                Client::connect(&config).unwrap()
            };
            let home = client.pwd().unwrap();
            let remote = |name: &str| format!("{}/{name}", home.trim_end_matches('/'));
            let local = fixture.root.join("local-sources");
            fs::create_dir(&local).unwrap();
            let start = Instant::now();
            let source = local.join("tree");
            fs::create_dir_all(source.join("nested/empty")).unwrap();
            fs::write(source.join("nested/payload.bin"), &data).unwrap();
            fs::write(source.join("zero"), b"").unwrap();
            let mut proofs = UploadedSources::default();
            client
                .upload_tree_for_move(
                    &source,
                    &remote("move-tree"),
                    &cancel,
                    &mut |_, _, _| ConflictChoice::Overwrite,
                    &mut |_| {},
                    &mut proofs,
                )
                .unwrap();
            assert_eq!(
                fs::read(fixture.root.join("move-tree/nested/payload.bin")).unwrap(),
                data
            );
            assert!(fixture.root.join("move-tree/nested/empty").is_dir());
            assert_eq!(fs::read(fixture.root.join("move-tree/zero")).unwrap(), b"");
            proofs.remove_after_upload(&cancel).unwrap();
            assert!(!source.exists());
            for replaced in [false, true] {
                let source = local.join(if replaced {
                    "replace-tree"
                } else {
                    "late-tree"
                });
                let name = source.file_name().unwrap().to_str().unwrap();
                fs::create_dir(&source).unwrap();
                fs::write(source.join("uploaded"), b"copied").unwrap();
                let target = format!("remote-{name}");
                let mut proofs = UploadedSources::default();
                client
                    .upload_tree_for_move(
                        &source,
                        &remote(&target),
                        &cancel,
                        &mut |_, _, _| ConflictChoice::Overwrite,
                        &mut |_| {},
                        &mut proofs,
                    )
                    .unwrap();
                if replaced {
                    fs::rename(&source, local.join("held-tree")).unwrap();
                    fs::create_dir(&source).unwrap();
                    fs::write(source.join("uploaded"), b"new object").unwrap();
                }
                fs::write(source.join("new-child"), b"not uploaded").unwrap();
                assert!(proofs.remove_after_upload(&cancel).is_err());
                assert_eq!(fs::read(source.join("new-child")).unwrap(), b"not uploaded");
                assert_eq!(
                    fs::read(fixture.root.join(&target).join("uploaded")).unwrap(),
                    b"copied"
                );
                assert!(!fixture.root.join(&target).join("new-child").exists());
                if replaced {
                    assert_eq!(fs::read(source.join("uploaded")).unwrap(), b"new object");
                    assert_eq!(
                        fs::read(local.join("held-tree/uploaded")).unwrap(),
                        b"copied"
                    );
                } else {
                    assert!(!source.join("uploaded").exists());
                }
            }
            let edited = local.join("edited");
            fs::write(&edited, b"before").unwrap();
            let time =
                filetime::FileTime::from_last_modification_time(&fs::metadata(&edited).unwrap());
            let mut proofs = UploadedSources::default();
            client
                .upload_tree_for_move(
                    &edited,
                    &remote("edit-target"),
                    &cancel,
                    &mut |_, _, _| ConflictChoice::Overwrite,
                    &mut |_| {},
                    &mut proofs,
                )
                .unwrap();
            fs::write(&edited, b"edited").unwrap();
            filetime::set_file_mtime(&edited, time).unwrap();
            assert!(proofs.remove_after_upload(&cancel).is_err());
            assert_eq!(fs::read(&edited).unwrap(), b"edited");
            assert_eq!(
                fs::read(fixture.root.join("edit-target")).unwrap(),
                b"before"
            );
            let a = local.join("one");
            let b = local.join("two");
            fs::write(&a, b"first").unwrap();
            fs::write(&b, b"second").unwrap();
            let mut proofs = UploadedSources::default();
            client
                .upload_tree_for_move(
                    &a,
                    &remote("same-target"),
                    &cancel,
                    &mut |_, _, _| ConflictChoice::Overwrite,
                    &mut |_| {},
                    &mut proofs,
                )
                .unwrap();
            let error = client
                .upload_tree_for_move(
                    &b,
                    &remote("same-target"),
                    &cancel,
                    &mut |_, _, _| ConflictChoice::Overwrite,
                    &mut |_| {},
                    &mut proofs,
                )
                .unwrap_err();
            assert!(
                error.contains("destinations overlap"),
                "{protocol}: {error}"
            );
            assert!(proofs.remove_after_upload(&cancel).is_err());
            assert_eq!(fs::read(&a).unwrap(), b"first");
            assert_eq!(fs::read(&b).unwrap(), b"second");
            assert_eq!(
                fs::read(fixture.root.join("same-target")).unwrap(),
                b"first"
            );
            let mut proofs = UploadedSources::default();
            client
                .upload_tree_for_move(
                    &b,
                    &remote("same-target"),
                    &cancel,
                    &mut |_, _, _| ConflictChoice::Skip,
                    &mut |_| {},
                    &mut proofs,
                )
                .unwrap();
            assert!(proofs.remove_after_upload(&cancel).is_err());
            assert_eq!(fs::read(&b).unwrap(), b"second");
            if protocol != "ftps" {
                fs::write(fixture.root.join("resume-target"), b"BAD").unwrap();
                let mut proofs = UploadedSources::default();
                let error = client
                    .upload_tree_for_move(
                        &b,
                        &remote("resume-target"),
                        &cancel,
                        &mut |_, _, info| {
                            assert!(info.can_resume);
                            ConflictChoice::Resume
                        },
                        &mut |_| {},
                        &mut proofs,
                    )
                    .unwrap_err();
                assert!(
                    error.contains("Resume prefix differs"),
                    "{protocol}: {error}"
                );
                assert_eq!(
                    fs::read(fixture.root.join("resume-target")).unwrap(),
                    b"BAD"
                );
                assert!(proofs.remove_after_upload(&cancel).is_err());
                assert_eq!(fs::read(&b).unwrap(), b"second");
                // FTP aborts the failed data stream and retires that
                // transport; a fresh session can safely retry.
                if client.backend.is_none() {
                    client = Client::connect(&config).unwrap();
                }
                fs::write(fixture.root.join("resume-target"), b"sec").unwrap();
                let mut proofs = UploadedSources::default();
                client
                    .upload_tree_for_move(
                        &b,
                        &remote("resume-target"),
                        &cancel,
                        &mut |_, _, _| ConflictChoice::Resume,
                        &mut |_| {},
                        &mut proofs,
                    )
                    .unwrap();
                assert_eq!(
                    fs::read(fixture.root.join("resume-target")).unwrap(),
                    b"second"
                );
                proofs.remove_after_upload(&cancel).unwrap();
                assert!(!b.exists());
            }
            // Existing destination folder: merged subtree proofs must
            // authorize distinct child paths within that same upload only.
            let merge = local.join("merge");
            fs::create_dir_all(merge.join("nested")).unwrap();
            fs::write(merge.join("nested/new"), b"merge bytes").unwrap();
            fs::create_dir_all(fixture.root.join("merge-target/nested")).unwrap();
            fs::write(
                fixture.root.join("merge-target/nested/sentinel"),
                b"unrelated",
            )
            .unwrap();
            let mut proofs = UploadedSources::default();
            client
                .upload_tree_for_move(
                    &merge,
                    &remote("merge-target"),
                    &cancel,
                    &mut |_, _, _| ConflictChoice::Overwrite,
                    &mut |_| {},
                    &mut proofs,
                )
                .unwrap();
            proofs.remove_after_upload(&cancel).unwrap();
            assert!(!merge.exists());
            assert_eq!(
                fs::read(fixture.root.join("merge-target/nested/new")).unwrap(),
                b"merge bytes"
            );
            assert_eq!(
                fs::read(fixture.root.join("merge-target/nested/sentinel")).unwrap(),
                b"unrelated"
            );
            println!(
                "MOVE_UPLOAD_PROOF {protocol} verified elapsed_ms={:.3}",
                start.elapsed().as_secs_f64() * 1000.0
            );
            client.close().unwrap();
        }
    }

    #[test]
    #[ignore = "owned localhost integration; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
    fn owned_protocol_fixture() {
        for protocol in ["ftp", "ftp-euc-kr", "sftp"] {
            let fixture = Fixture::start(protocol);
            let mut config = fixture.config(protocol);
            if protocol == "sftp" {
                let error = Client::connect(&config)
                    .err()
                    .expect("unknown SSH host must be rejected");
                let error: serde_json::Value = serde_json::from_str(&error)
                    .unwrap_or_else(|parse| panic!("Expected host-key JSON, got {error}; {parse}"));
                assert_eq!(error["kind"], "unknown_host_key");
                assert!(
                    !fixture.root.join("auth.log").exists(),
                    "authentication attempted before host verification"
                );
                config.fingerprint = error["candidate"].as_str().unwrap().into();
                let mut wrong = config.clone();
                wrong.fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode([0u8; 32]));
                let error = Client::connect(&wrong)
                    .err()
                    .expect("changed SSH host must be rejected");
                assert!(error.contains("host_key_mismatch"));
                assert!(!fixture.root.join("auth.log").exists());
            }
            for passive in if protocol != "sftp" {
                vec![true, false]
            } else {
                vec![true]
            } {
                eprintln!("Protocol fixture {protocol}, passive={passive}");
                config.passive = passive;
                let mut client = Client::connect(&config).unwrap();
                assert!(client.pwd().unwrap().starts_with('/'));
                assert!(client.command("PWD\r\nDELE /oops").is_err());
                assert!(client.mkdir("/bad\nname").is_err());
                // Fixture storage is Windows, which strips trailing spaces.
                // Exact trailing-space parsing is covered separately above.
                let name = " 한글 이름.txt";
                let remote = format!("/{name}");
                let source = fixture.root.join("local-source");
                let destination = fixture.root.join("local-destination");
                fs::write(&source, b"first version\0binary").unwrap();
                filetime::set_file_mtime(
                    &source,
                    filetime::FileTime::from_unix_time(1_600_000_000, 0),
                )
                .unwrap();
                let cancel = AtomicBool::new(false);
                client.upload(&source, &remote, &cancel).unwrap();
                assert_eq!(
                    filetime::FileTime::from_last_modification_time(
                        &fs::metadata(fixture.root.join(name)).unwrap()
                    )
                    .unix_seconds(),
                    1_600_000_000,
                    "upload must preserve modification time"
                );
                assert!(client.chmod(&remote, 0o10000).is_err());
                assert!(client.chmod("bad\r\npath", 0o644).is_err());
                client.chmod(&remote, 0o600).unwrap();
                if protocol == "sftp" {
                    assert_eq!(
                        fs::read_to_string(fixture.root.join("chmod.log")).unwrap(),
                        "384"
                    );
                    assert!(client.permissions(&remote).unwrap().is_some());
                }
                assert!(
                    client
                        .list("/")
                        .unwrap()
                        .iter()
                        .any(|e| e.name == name && !e.is_dir && e.size == 20)
                );
                fs::write(&source, b"second version").unwrap();
                filetime::set_file_mtime(
                    &source,
                    filetime::FileTime::from_unix_time(1_600_000_120, 0),
                )
                .unwrap();
                client.upload(&source, &remote, &cancel).unwrap();
                fs::write(&destination, b"old local").unwrap();
                cancel.store(true, Ordering::Relaxed);
                assert!(client.download(&remote, &destination, &cancel).is_err());
                assert_eq!(fs::read(&destination).unwrap(), b"old local");
                assert!(client.upload(&source, &remote, &cancel).is_err());
                assert_eq!(
                    fs::read(fixture.root.join(name)).unwrap(),
                    b"second version"
                );
                cancel.store(false, Ordering::Relaxed);
                assert!(
                    client
                        .download("/missing-source", &destination, &cancel)
                        .is_err()
                );
                assert_eq!(fs::read(&destination).unwrap(), b"old local");
                // A missing path is rejected before opening a data channel, so
                // this healthy session remains usable without reconnecting.
                assert!(client.command("NOOP").is_ok());
                client.download(&remote, &destination, &cancel).unwrap();
                assert_eq!(fs::read(&destination).unwrap(), b"second version");
                assert_eq!(
                    filetime::FileTime::from_last_modification_time(
                        &fs::metadata(&destination).unwrap()
                    )
                    .unix_seconds(),
                    1_600_000_120,
                    "download must preserve modification time"
                );
                client.rename(&remote, "/renamed").unwrap();
                client.delete("/renamed", false).unwrap();
                client.mkdir("/empty").unwrap();
                client.delete("/empty", true).unwrap();
                let tree = fixture.root.join("source-tree");
                fs::create_dir_all(tree.join("하위 폴더")).unwrap();
                fs::write(tree.join("하위 폴더").join("자료.txt"), b"nested content").unwrap();
                if protocol == "sftp" {
                    filetime::set_file_mtime(
                        &tree,
                        filetime::FileTime::from_unix_time(1_600_000_300, 0),
                    )
                    .unwrap();
                    filetime::set_file_mtime(
                        tree.join("하위 폴더"),
                        filetime::FileTime::from_unix_time(1_600_000_400, 0),
                    )
                    .unwrap();
                }
                let output_tree = fixture.root.join("downloaded-tree");
                eprintln!("Tree fixture {protocol}, passive={passive}");
                client.upload_tree(&tree, "/remote-tree", &cancel).unwrap();
                if protocol == "sftp" {
                    assert_eq!(
                        filetime::FileTime::from_last_modification_time(
                            &fs::metadata(fixture.root.join("remote-tree")).unwrap()
                        )
                        .unix_seconds(),
                        1_600_000_300,
                        "SFTP tree upload must preserve directory time"
                    );
                }
                client
                    .download_tree("/remote-tree", &output_tree, &cancel)
                    .unwrap();
                if protocol == "sftp" {
                    assert_eq!(
                        filetime::FileTime::from_last_modification_time(
                            &fs::metadata(&output_tree).unwrap()
                        )
                        .unix_seconds(),
                        1_600_000_300,
                        "SFTP tree download must preserve directory time"
                    );
                    assert_eq!(
                        filetime::FileTime::from_last_modification_time(
                            &fs::metadata(output_tree.join("하위 폴더")).unwrap()
                        )
                        .unix_seconds(),
                        1_600_000_400
                    );
                }
                assert_eq!(
                    fs::read(output_tree.join("하위 폴더").join("자료.txt")).unwrap(),
                    b"nested content"
                );
                assert!(
                    client
                        .download_tree("/remote-tree", &output_tree, &cancel)
                        .is_err(),
                    "existing tree must not be overwritten"
                );
                fs::write(output_tree.join("local-extra"), b"keep local extra").unwrap();
                fs::write(
                    output_tree.join("하위 폴더").join("자료.txt"),
                    b"stale local",
                )
                .unwrap();
                client
                    .download_tree_with_conflicts(
                        "/remote-tree",
                        &output_tree,
                        &cancel,
                        &mut |_, _, _| crate::fsops::ConflictChoice::Overwrite,
                        &mut |_| {},
                    )
                    .unwrap();
                assert!(output_tree.join("local-extra").exists());
                assert_eq!(
                    fs::read(output_tree.join("하위 폴더").join("자료.txt")).unwrap(),
                    b"nested content"
                );
                client
                    .download_tree_with_conflicts(
                        "/remote-tree",
                        &output_tree,
                        &cancel,
                        &mut |_, _, _| crate::fsops::ConflictChoice::ReplaceFolder,
                        &mut |_| {},
                    )
                    .unwrap();
                assert!(!output_tree.join("local-extra").exists());
                assert!(
                    client
                        .download_tree_with_conflicts(
                            "/remote-tree",
                            &output_tree,
                            &cancel,
                            &mut |_, _, _| crate::fsops::ConflictChoice::Cancel,
                            &mut |_| {}
                        )
                        .is_err()
                );
                fs::write(
                    fixture.root.join("remote-tree").join("remote-extra"),
                    b"keep remote extra",
                )
                .unwrap();
                fs::write(tree.join("하위 폴더").join("자료.txt"), b"updated nested").unwrap();
                client
                    .upload_tree_with_conflicts(
                        &tree,
                        "/remote-tree",
                        &cancel,
                        &mut |_, _, _| crate::fsops::ConflictChoice::Overwrite,
                        &mut |_| {},
                    )
                    .unwrap();
                assert!(
                    fixture
                        .root
                        .join("remote-tree")
                        .join("remote-extra")
                        .exists()
                );
                assert_eq!(
                    fs::read(
                        fixture
                            .root
                            .join("remote-tree")
                            .join("하위 폴더")
                            .join("자료.txt")
                    )
                    .unwrap(),
                    b"updated nested"
                );
                fs::write(
                    tree.join("하위 폴더").join("자료.txt"),
                    b"replacement must roll back",
                )
                .unwrap();
                fs::write(fixture.root.join("inject-rename-failure"), b"true").unwrap();
                assert!(
                    client
                        .upload_tree_with_conflicts(
                            &tree,
                            "/remote-tree",
                            &cancel,
                            &mut |_, _, _| crate::fsops::ConflictChoice::ReplaceFolder,
                            &mut |_| {}
                        )
                        .is_err()
                );
                assert_eq!(
                    fs::read(
                        fixture
                            .root
                            .join("remote-tree")
                            .join("하위 폴더")
                            .join("자료.txt")
                    )
                    .unwrap(),
                    b"updated nested"
                );
                client
                    .upload_tree_with_conflicts(
                        &tree,
                        "/remote-tree",
                        &cancel,
                        &mut |_, _, _| crate::fsops::ConflictChoice::Skip,
                        &mut |_| {},
                    )
                    .unwrap();
                assert_eq!(
                    fs::read(
                        fixture
                            .root
                            .join("remote-tree")
                            .join("하위 폴더")
                            .join("자료.txt")
                    )
                    .unwrap(),
                    b"updated nested"
                );
                client
                    .upload_tree_with_conflicts(
                        &tree,
                        "/remote-tree",
                        &cancel,
                        &mut |_, _, _| crate::fsops::ConflictChoice::Rename,
                        &mut |_| {},
                    )
                    .unwrap();
                assert!(fixture.root.join("remote-tree (1)").exists());
                client.delete_tree("/remote-tree (1)", &cancel).unwrap();
                client
                    .download_tree_with_conflicts(
                        "/remote-tree",
                        &output_tree,
                        &cancel,
                        &mut |_, _, _| crate::fsops::ConflictChoice::Rename,
                        &mut |_| {},
                    )
                    .unwrap();
                let renamed_tree = fixture.root.join("downloaded-tree (1)");
                assert!(renamed_tree.exists());
                fs::remove_dir_all(renamed_tree).unwrap();
                client
                    .upload_tree_with_conflicts(
                        &tree,
                        "/remote-tree",
                        &cancel,
                        &mut |_, _, _| crate::fsops::ConflictChoice::ReplaceFolder,
                        &mut |_| {},
                    )
                    .unwrap();
                assert!(
                    !fixture
                        .root
                        .join("remote-tree")
                        .join("remote-extra")
                        .exists()
                );
                client.delete_tree("/remote-tree", &cancel).unwrap();
                fs::write(tree.join("virtual-link"), b"link metadata fixture").unwrap();
                fs::write(fixture.root.join("link-target-sentinel"), b"do not touch").unwrap();
                client.upload_tree(&tree, "/link-tree", &cancel).unwrap();
                let refused = fixture.root.join("refused-tree");
                assert!(
                    client
                        .download_tree("/link-tree", &refused, &cancel)
                        .is_err()
                );
                assert!(!refused.exists());
                client.delete_tree("/link-tree", &cancel).unwrap();
                assert_eq!(
                    fs::read(fixture.root.join("link-target-sentinel")).unwrap(),
                    b"do not touch"
                );
                assert!(!fixture.root.join("link-followed").exists());
                fs::remove_dir_all(tree).unwrap();
                fs::remove_dir_all(output_tree).unwrap();
                assert!(client.take_warnings().is_empty());
                fs::write(fixture.root.join("reject-metadata"), b"true").unwrap();
                client
                    .upload(&source, "/metadata-warning", &cancel)
                    .unwrap();
                assert_eq!(
                    client.take_warnings().len(),
                    1,
                    "unsupported timestamp update must produce a nonfatal warning"
                );
                assert!(
                    client.take_warnings().is_empty(),
                    "warnings must be drained exactly once"
                );
                fs::remove_file(fixture.root.join("reject-metadata")).unwrap();
                client.delete("/metadata-warning", false).unwrap();
                assert!(
                    !client
                        .list("/")
                        .unwrap()
                        .iter()
                        .any(|e| e.name.starts_with(".ndr-transfer-"))
                );
                client.close().unwrap();
            }
            if protocol == "sftp" {
                let mut client = Client::connect(&config).unwrap();
                let destination = fixture.root.join("atomic-destination");
                fs::write(&destination, b"original local content").unwrap();
                let bytes = vec![0x5a; 1024 * 1024];
                fs::write(fixture.root.join("fail-read.bin"), &bytes).unwrap();
                fs::write(fixture.root.join("slow-read.bin"), &bytes).unwrap();
                let cancel = AtomicBool::new(false);
                assert!(
                    client
                        .download("/fail-read.bin", &destination, &cancel)
                        .is_err()
                );
                assert_eq!(fs::read(&destination).unwrap(), b"original local content");
                let signal = fixture.root.join("read-started");
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        let deadline = Instant::now() + Duration::from_secs(3);
                        while !signal.exists() && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        cancel.store(true, Ordering::Relaxed);
                    });
                    assert!(
                        client
                            .download("/slow-read.bin", &destination, &cancel)
                            .is_err()
                    );
                });
                assert!(
                    signal.exists(),
                    "cancellation must occur after the remote read begins"
                );
                assert_eq!(fs::read(&destination).unwrap(), b"original local content");
                cancel.store(false, Ordering::Relaxed);
                // Cancellation during an outstanding SSH request may
                // require a fresh transport. Never reuse an aborted one.
                if client.backend.is_none() {
                    client = Client::connect(&config).unwrap();
                }
                fs::write(
                    fixture.root.join("failure-target"),
                    b"original remote content",
                )
                .unwrap();
                fs::write(fixture.root.join("inject-write-failure"), b"true").unwrap();
                let source = fixture.root.join("big-source");
                fs::write(&source, bytes).unwrap();
                assert!(client.upload(&source, "/failure-target", &cancel).is_err());
                fs::remove_file(fixture.root.join("inject-write-failure")).unwrap();
                assert_eq!(
                    fs::read(fixture.root.join("failure-target")).unwrap(),
                    b"original remote content"
                );
                assert!(
                    !client
                        .list("/")
                        .unwrap()
                        .iter()
                        .any(|e| e.name.starts_with(".ndr-transfer-"))
                );
                client.close().unwrap();
            }
        }
        let fixture = Fixture::start("ftps");
        let config = fixture.config("ftps");
        assert!(
            Client::connect(&config).is_err(),
            "self-signed certificate must not be trusted"
        );
        let mut plain = fixture.config("ftp");
        plain.password = "owned-test-only".into();
        assert!(
            Client::connect(&plain).is_err(),
            "TLS-required fixture must reject plaintext login"
        );
        for protocol in ["ftps", "ftps-euc-kr"] {
            let fixture = Fixture::start(protocol);
            let mut config = fixture.config(protocol);
            let cert = native_tls::Certificate::from_pem(
                &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
            )
            .unwrap();
            let mut builder = native_tls::TlsConnector::builder();
            builder.add_root_certificate(cert);
            let connector = builder.build().unwrap();
            let encoding = if protocol.ends_with("-euc-kr") {
                encoding_rs::EUC_KR
            } else {
                encoding_rs::UTF_8
            };
            assert!(
                Ftp::connect(
                    &config,
                    socket(&config.host, config.port).unwrap(),
                    encoding,
                    Some(connector.clone())
                )
                .is_err(),
                "trusted certificate with wrong hostname must be rejected"
            );
            config.host = "localhost".into();
            for passive in [true, false] {
                eprintln!("TLS fixture {protocol}, passive={passive}");
                config.passive = passive;
                let ftp = Ftp::connect(
                    &config,
                    socket(&config.host, config.port).unwrap(),
                    encoding,
                    Some(connector.clone()),
                )
                .unwrap();
                let mut client = Client {
                    backend: Some(Backend::Ftp(Box::new(ftp))),
                    warnings: Vec::new(),
                    browse_config: None,
                    browse_epoch: 0,
                    browse_cwd: None,
                };
                let source = fixture.root.join("tls-source");
                let output = fixture.root.join("tls-output");
                fs::write(&source, b"verified encrypted transfer").unwrap();
                let cancel = AtomicBool::new(false);
                client.upload(&source, "/암호화.txt", &cancel).unwrap();
                assert!(
                    client
                        .list("/")
                        .unwrap()
                        .iter()
                        .any(|e| e.name == "암호화.txt")
                );
                client.download("/암호화.txt", &output, &cancel).unwrap();
                assert_eq!(fs::read(output).unwrap(), b"verified encrypted transfer");
                client.delete("/암호화.txt", false).unwrap();
                client.close().unwrap();
            }
        }
    }

    #[test]
    #[ignore = "owned localhost SFTP with an exclusive temporary-name collision"]
    fn owned_sftp_upload_collision_preserves_unowned_object() {
        let fixture = Fixture::start("sftp");
        let mut config = fixture.config("sftp");
        config.fingerprint = fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
        let source = fixture.root.join("source.bin");
        let destination = fixture.root.join("upload.bin");
        let payload = vec![0x5a; 65536];
        fs::write(&source, &payload).unwrap();
        fs::write(&destination, b"previous committed bytes").unwrap();
        fs::write(fixture.root.join("inject-upload-name-collision"), b"1").unwrap();
        let mut client = Client::connect(&config).unwrap();
        let cancel = AtomicBool::new(false);
        let error = client.upload(&source, "/upload.bin", &cancel).unwrap_err();
        let retained = fs::read_to_string(fixture.root.join("upload-name-collision-path")).unwrap();
        assert!(retained.starts_with("/.ndr-transfer-") && !retained[1..].contains('/'));
        assert!(
            error.contains("temporary remote file was not exclusively opened:")
                && error.ends_with(&retained),
            "{error}"
        );
        assert_eq!(
            fs::read(fixture.root.join(&retained[1..])).unwrap(),
            b"pre-existing remote object"
        );
        assert_eq!(fs::read(&destination).unwrap(), b"previous committed bytes");
        assert!(client.backend.is_some());
        client.upload(&source, "/upload.bin", &cancel).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), payload);
        assert_eq!(
            fs::read(fixture.root.join(&retained[1..])).unwrap(),
            b"pre-existing remote object"
        );
        client.close().unwrap();
        println!("SFTP_EXCLUSIVE_NAME_COLLISION preserved=true retry=verified");
    }

    #[test]
    #[ignore = "owned localhost SFTP; cancel before commit, preserve commit and rollback after rename"]
    fn owned_sftp_commit_boundary_cancellation() {
        let fixture = Fixture::start("sftp");
        let mut config = fixture.config("sftp");
        config.fingerprint = fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
        let payload: Vec<u8> = (0..262144u32).map(|i| (i % 251) as u8).collect();
        let source = fixture.root.join("source.bin");
        let destination = fixture.root.join("commit-destination.bin");
        let downloaded = fixture.root.join("downloaded.bin");
        fs::write(&source, &payload).unwrap();
        let previous = b"previous committed bytes";
        let remote = "/commit-destination.bin";
        let mut independent = Client::connect(&config).unwrap();
        for exists in [true, false] {
            if exists {
                fs::write(&destination, previous).unwrap();
            } else {
                fs::remove_file(&destination).unwrap();
            }
            let mut client = Client::connect(&config).unwrap();
            let inject = fixture.root.join("inject-commit-stat-stall");
            let signal = fixture.root.join("commit-stat-started");
            fs::write(&inject, b"1").unwrap();
            let cancel = AtomicBool::new(false);
            let at = std::sync::Mutex::new(None);
            let error = std::thread::scope(|scope| {
                scope.spawn(|| {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !signal.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    *at.lock().unwrap() = Some(Instant::now());
                    cancel.store(true, Ordering::Relaxed);
                });
                client.upload(&source, remote, &cancel)
            })
            .unwrap_err();
            let elapsed = at.lock().unwrap().unwrap().elapsed();
            assert!(signal.exists(), "destination lstat was not reached");
            assert!(error.contains("cancelled"), "{error}");
            assert!(elapsed < Duration::from_millis(1000), "{elapsed:?}");
            assert!(client.backend.is_none());
            if exists {
                assert_eq!(fs::read(&destination).unwrap(), previous);
            } else {
                assert!(!destination.exists());
            }
            let retained = error
                .split_once("temporary remote file may remain: ")
                .unwrap()
                .1;
            assert!(retained.starts_with('/') && !retained[1..].contains('/'));
            assert_eq!(
                fs::read(fixture.root.join(&retained[1..])).unwrap(),
                payload
            );
            fs::remove_file(&inject).unwrap();
            fs::remove_file(&signal).unwrap();
            independent
                .download("/source.bin", &downloaded, &AtomicBool::new(false))
                .unwrap();
            assert_eq!(fs::read(&downloaded).unwrap(), payload);
            independent.delete(retained, false).unwrap();
            let mut retry = Client::connect(&config).unwrap();
            retry
                .upload(&source, remote, &AtomicBool::new(false))
                .unwrap();
            assert_eq!(fs::read(&destination).unwrap(), payload);
            retry.close().unwrap();
            println!(
                "SFTP_COMMIT_ADMISSION_CANCEL exists={exists} ms={:.3}",
                elapsed.as_secs_f64() * 1000.
            );
        }
        for fail_replace in [false, true] {
            fs::write(&destination, previous).unwrap();
            let mut client = Client::connect(&config).unwrap();
            let inject = fixture.root.join("inject-commit-rename-stall");
            let signal = fixture.root.join("commit-rename-started");
            fs::write(&inject, b"1").unwrap();
            if fail_replace {
                fs::write(fixture.root.join("inject-commit-replace-failure"), b"1").unwrap();
            }
            let cancel = AtomicBool::new(false);
            let result = std::thread::scope(|scope| {
                scope.spawn(|| {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !signal.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    cancel.store(true, Ordering::Relaxed);
                });
                client.upload(&source, remote, &cancel)
            });
            assert!(signal.exists());
            assert!(cancel.load(Ordering::Relaxed));
            assert!(client.backend.is_some());
            if fail_replace {
                assert!(result.is_err());
                assert_eq!(fs::read(&destination).unwrap(), previous);
            } else {
                result.unwrap();
                assert_eq!(fs::read(&destination).unwrap(), payload);
            }
            fs::remove_file(&inject).unwrap();
            fs::remove_file(&signal).unwrap();
            assert_eq!(
                fs::read_dir(&fixture.root)
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|entry| entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".ndr-transfer-"))
                    .count(),
                0
            );
            client.close().unwrap();
            println!("SFTP_COMMIT_BOUNDARY fail_replace={fail_replace} verified=true");
        }
        independent.close().unwrap();
    }

    #[test]
    #[ignore = "owned localhost SFTP with intentionally stalled post-transfer verification"]
    fn owned_sftp_stalled_upload_verification_cancellation() {
        let payload: Vec<u8> = (0..65536u32).map(|i| (i % 251) as u8).collect();
        for (resume, phase) in [
            (false, "stat"),
            (false, "setstat"),
            (true, "stat"),
            (true, "setstat"),
        ] {
            let fixture = Fixture::start("sftp");
            let mut config = fixture.config("sftp");
            config.fingerprint =
                fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
            let source = fixture.root.join("source.bin");
            let destination = fixture.root.join("upload.bin");
            let local = fixture.root.join("downloaded.bin");
            fs::write(&source, &payload).unwrap();
            let previous: &[u8] = if resume {
                &payload[..4096]
            } else {
                b"previous destination"
            };
            fs::write(&destination, previous).unwrap();
            let mut client = Client::connect(&config).unwrap();
            let mut independent = Client::connect(&config).unwrap();
            let inject = fixture.root.join(format!("inject-post-{phase}-stall"));
            let signal = fixture.root.join(format!("post-{phase}-started"));
            fs::write(&inject, b"1").unwrap();
            let cancel = AtomicBool::new(false);
            let at = std::sync::Mutex::new(None);
            let error = std::thread::scope(|scope| {
                scope.spawn(|| {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !signal.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    *at.lock().unwrap() = Some(Instant::now());
                    cancel.store(true, Ordering::Relaxed);
                });
                if resume {
                    client.upload_resume(&source, "/upload.bin", &cancel)
                } else {
                    client.upload(&source, "/upload.bin", &cancel)
                }
            })
            .unwrap_err();
            let elapsed = at.lock().unwrap().unwrap().elapsed();
            assert!(signal.exists(), "server did not reach {phase}");
            assert!(error.contains("cancelled"), "{resume} {phase}: {error}");
            assert!(
                elapsed < Duration::from_millis(1000),
                "{resume} {phase}: {elapsed:?}"
            );
            assert!(
                client.backend.is_none(),
                "abandoned request must retire session"
            );
            fs::remove_file(&inject).unwrap();
            if resume {
                // Resume is explicitly in-place, not a transactional upload.
                // Cancellation must not truncate already transferred bytes.
                assert_eq!(fs::read(&destination).unwrap(), payload);
            } else {
                assert_eq!(fs::read(&destination).unwrap(), previous);
                let retained = error
                    .split_once("temporary remote file may remain: ")
                    .expect("recovery path")
                    .1;
                assert!(retained.starts_with('/') && !retained[1..].contains('/'));
                assert_eq!(
                    fs::read(fixture.root.join(&retained[1..])).unwrap(),
                    payload
                );
            }
            independent
                .download("/source.bin", &local, &AtomicBool::new(false))
                .unwrap();
            assert_eq!(fs::read(&local).unwrap(), payload);
            independent.close().unwrap();
            let mut retry = Client::connect(&config).unwrap();
            retry
                .upload(&source, "/upload.bin", &AtomicBool::new(false))
                .unwrap();
            assert_eq!(fs::read(&destination).unwrap(), payload);
            retry.close().unwrap();
            println!(
                "SFTP_VERIFY_CANCEL resume={resume} phase={phase} ms={:.3}",
                elapsed.as_secs_f64() * 1000.
            );
        }
    }

    #[test]
    #[ignore = "owned localhost SFTP with intentionally stalled admission responses"]
    fn owned_sftp_stalled_preparation_cancellation() {
        let fixture = Fixture::start("sftp");
        let mut config = fixture.config("sftp");
        config.fingerprint = fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
        let payload = vec![0x5a; 65536];
        let source = fixture.root.join("source.bin");
        let local = fixture.root.join("local.bin");
        fs::write(&source, &payload).unwrap();
        fs::write(fixture.root.join("stalled-stat.bin"), b"partial").unwrap();
        fs::write(fixture.root.join("stalled-open.bin"), b"partial").unwrap();
        fs::write(fixture.root.join("upload.bin"), b"old destination").unwrap();
        let mut other = Client::connect(&config).unwrap();
        for (mode, marker) in [
            ("download-stat", "stall-stat-started"),
            ("download-open", "stall-open-started"),
            ("resume-download-stat", "stall-stat-started"),
            ("resume-upload-stat", "stall-stat-started"),
            ("resume-upload-open", "stall-open-started"),
            ("upload-open", "stall-open-started"),
        ] {
            let mut client = Client::connect(&config).unwrap();
            fs::write(&local, b"original local").unwrap();
            let signal = fixture.root.join(marker);
            let _ = fs::remove_file(&signal);
            if mode == "upload-open" {
                fs::write(fixture.root.join("inject-open-stall"), b"1").unwrap();
            }
            let cancel = AtomicBool::new(false);
            let at = std::sync::Mutex::new(None);
            let error = std::thread::scope(|scope| {
                scope.spawn(|| {
                    let deadline = Instant::now() + Duration::from_secs(4);
                    while !signal.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    *at.lock().unwrap() = Some(Instant::now());
                    cancel.store(true, Ordering::Relaxed);
                });
                match mode {
                    "download-stat" => client.download("/stalled-stat.bin", &local, &cancel),
                    "download-open" => client.download("/stalled-open.bin", &local, &cancel),
                    "resume-download-stat" => {
                        client.download_resume("/stalled-stat.bin", &local, &cancel)
                    }
                    "resume-upload-stat" => {
                        client.upload_resume(&source, "/stalled-stat.bin", &cancel)
                    }
                    "resume-upload-open" => {
                        client.upload_resume(&source, "/stalled-open.bin", &cancel)
                    }
                    _ => client.upload(&source, "/upload.bin", &cancel),
                }
                .unwrap_err()
            });
            let elapsed = at.lock().unwrap().unwrap().elapsed();
            assert!(signal.exists(), "{mode}: no server admission request");
            assert!(error.contains("cancelled"), "{mode}: {error}");
            assert!(elapsed < Duration::from_millis(1000), "{mode}: {elapsed:?}");
            assert!(
                client.backend.is_none(),
                "{mode}: pending request must retire session"
            );
            assert_eq!(fs::read(&local).unwrap(), b"original local");
            assert_eq!(
                fs::read(fixture.root.join("stalled-stat.bin")).unwrap(),
                b"partial"
            );
            assert_eq!(
                fs::read(fixture.root.join("stalled-open.bin")).unwrap(),
                b"partial"
            );
            assert_eq!(
                fs::read(fixture.root.join("upload.bin")).unwrap(),
                b"old destination"
            );
            if mode == "upload-open" {
                fs::remove_file(fixture.root.join("inject-open-stall")).unwrap();
                assert!(
                    error.contains("temporary remote file may remain:"),
                    "{error}"
                );
            }
            println!(
                "SFTP_PREPARATION_CANCEL mode={mode} ms={:.3}",
                elapsed.as_secs_f64() * 1000.
            );
            assert_eq!(other.pwd().unwrap(), "/");
            other
                .download("/source.bin", &local, &AtomicBool::new(false))
                .unwrap();
            assert_eq!(fs::read(&local).unwrap(), payload);
        }
        let mut retry = Client::connect(&config).unwrap();
        retry
            .upload(&source, "/upload.bin", &AtomicBool::new(false))
            .unwrap();
        assert_eq!(fs::read(fixture.root.join("upload.bin")).unwrap(), payload);
        retry.close().unwrap();
        other.close().unwrap();
    }

    #[test]
    #[ignore = "owned localhost SFTP with intentionally stalled payload responses"]
    fn owned_sftp_stalled_payload_cancellation() {
        let fixture = Fixture::start("sftp");
        let mut config = fixture.config("sftp");
        config.fingerprint = fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
        let bytes = vec![0x5a; 1024 * 1024];
        let source = fixture.root.join("local-source.bin");
        let destination = fixture.root.join("local-destination.bin");
        fs::write(&source, &bytes).unwrap();
        fs::write(&destination, b"original local").unwrap();
        fs::write(fixture.root.join("stalled-read.bin"), &bytes).unwrap();
        fs::write(
            fixture.root.join("upload-destination.bin"),
            b"original remote",
        )
        .unwrap();
        let mut client = Client::connect(&config).unwrap();
        let mut independent = Client::connect(&config).unwrap();
        let cancel = AtomicBool::new(false);
        for upload in [false, true] {
            cancel.store(false, Ordering::Relaxed);
            let signal = fixture.root.join(if upload {
                "stall-write-started"
            } else {
                "stall-read-started"
            });
            if upload {
                fs::write(fixture.root.join("inject-write-stall"), b"1").unwrap();
            }
            let cancel_started = std::sync::Mutex::new(None);
            let error = std::thread::scope(|scope| {
                scope.spawn(|| {
                    let deadline = Instant::now() + Duration::from_secs(4);
                    while !signal.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    *cancel_started.lock().unwrap() = Some(Instant::now());
                    cancel.store(true, Ordering::Relaxed);
                });
                if upload {
                    client.upload(&source, "/upload-destination.bin", &cancel)
                } else {
                    client.download("/stalled-read.bin", &destination, &cancel)
                }
                .unwrap_err()
            });
            let elapsed = cancel_started.lock().unwrap().unwrap().elapsed();
            assert!(
                signal.exists(),
                "real payload request must precede cancellation"
            );
            assert!(error.contains("cancelled"), "{error}");
            assert!(
                elapsed < Duration::from_millis(1000),
                "cancel took {elapsed:?}"
            );
            assert!(
                client.backend.is_none(),
                "outstanding request must invalidate only this session"
            );
            assert_eq!(fs::read(&destination).unwrap(), b"original local");
            assert_eq!(
                fs::read(fixture.root.join("upload-destination.bin")).unwrap(),
                b"original remote"
            );
            if upload {
                fs::remove_file(fixture.root.join("inject-write-stall")).unwrap();
                assert!(
                    error.contains("temporary remote file may remain:"),
                    "{error}"
                );
            }
            println!(
                "SFTP_STALLED_CANCEL upload={upload} ms={:.3}",
                elapsed.as_secs_f64() * 1000.
            );
            cancel.store(false, Ordering::Relaxed);
            independent
                .download("/local-source.bin", &destination, &cancel)
                .unwrap();
            assert_eq!(fs::read(&destination).unwrap(), bytes);
            fs::write(&destination, b"original local").unwrap();
            client = Client::connect(&config).unwrap();
        }
        client
            .upload(&source, "/upload-destination.bin", &cancel)
            .unwrap();
        assert_eq!(
            fs::read(fixture.root.join("upload-destination.bin")).unwrap(),
            bytes
        );
        client.close().unwrap();
        independent.close().unwrap();
    }

    #[test]
    #[ignore = "owned localhost integration; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
    fn batch731_ftp_upload_rejects_truncated_acknowledged_data() {
        let fixture = Fixture::start("ftp");
        let mut client = Client::connect(&fixture.config("ftp")).unwrap();
        let source = fixture.root.join("source");
        fs::write(&source, b"new verified bytes").unwrap();
        fs::write(fixture.root.join("destination"), b"original").unwrap();
        fs::write(fixture.root.join("truncate-next-upload"), b"").unwrap();
        let error = client
            .upload(&source, "/destination", &AtomicBool::new(false))
            .unwrap_err();
        assert!(error.contains("size verification failed"), "{error}");
        assert_eq!(
            fs::read(fixture.root.join("destination")).unwrap(),
            b"original"
        );
        assert_eq!(fs::read(source).unwrap(), b"new verified bytes");
    }

    #[test]
    #[ignore = "owned localhost integration; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
    fn owned_navigation_fixture() {
        for protocol in ["ftp", "sftp"] {
            let fixture = Fixture::start(protocol);
            let mut config = fixture.config(protocol);
            if protocol == "sftp" {
                let error: serde_json::Value =
                    serde_json::from_str(&Client::connect(&config).err().unwrap()).unwrap();
                config.fingerprint = error["candidate"].as_str().unwrap().into();
            }
            let mut client = Client::connect(&config).unwrap();
            let home = client.pwd().unwrap();
            client
                .mkdir(&format!("{}/sub", home.trim_end_matches('/')))
                .unwrap();
            fs::write(fixture.root.join("note.txt"), b"x").unwrap();
            let entries = client.list(&home).unwrap();
            let note = entries
                .iter()
                .find(|e| e.name == "note.txt")
                .expect("listed");
            assert!(
                note.modified.is_some_and(|t| t > 1_600_000_000),
                "{protocol}: listing carries the modification time"
            );
            let (inside, rejected) = client.change_directory(&home, "sub").unwrap();
            assert!(
                inside.ends_with("/sub") && rejected.is_none(),
                "{protocol}: {inside}"
            );
            let (back, _) = client
                .change_directory(&inside, if protocol == "ftp" { ".." } else { &home })
                .unwrap();
            assert_eq!(back.trim_end_matches('/'), home.trim_end_matches('/'));
            if protocol == "ftp" {
                // C# NavigateAsync: even after a refused CWD, reads PWD and shows the reply text in the status line.
                let (still, rejected) = client.change_directory(&back, "missing").unwrap();
                assert_eq!(still, back);
                assert!(rejected.is_some());
            } else {
                assert!(client.change_directory(&back, "missing").is_err());
            }
            let _ = client.close();
        }
    }

    #[test]
    #[ignore = "requires an owned localhost FTP server"]
    fn batch6301_cancelled_ftp_listing_is_drained_but_not_published() {
        let fixture = Fixture::start("ftp");
        let mut client = Client::connect_for_browse(&fixture.config("ftp")).unwrap();
        let home = client.pwd().unwrap();
        fs::write(fixture.root.join("note.txt"), b"owned").unwrap();
        let gate = fixture.root.join("pause-next-list");
        let entered = fixture.root.join("list-entered");
        fs::write(&gate, b"owned pause").unwrap();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let signal = cancel.clone();
        let worker = std::thread::spawn(move || {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(8);
            while !entered.exists() && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let saw = entered.exists();
            signal.store(true, Ordering::Relaxed);
            fs::remove_file(gate).unwrap();
            saw
        });
        let epoch = client.browse_epoch();
        let result = client.list_for_browse(&home, &cancel);
        assert!(worker.join().unwrap(), "fixture did not enter MLSD");
        assert!(result.unwrap_err().contains("cancelled"));
        assert_eq!(client.browse_epoch(), epoch);
        assert!(client.backend.is_some());
        cancel.store(false, Ordering::Relaxed);
        let rows = client.list_for_browse(&home, &cancel).unwrap();
        assert!(rows.iter().any(|r| r.name == "note.txt"));
        println!("FTP_LIST_CANCEL_PASS same connection, next listing valid");
    }

    #[test]
    #[ignore = "owned localhost integration; requires Python pyftpdlib and paramiko"]
    fn owned_browse_reconnect_fixture() {
        let cancel = AtomicBool::new(false);
        for protocol in ["ftp", "sftp"] {
            let fixture = Fixture::start(protocol);
            let mut config = fixture.config(protocol);
            if protocol == "sftp" {
                config.fingerprint =
                    fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
            }
            let mut client = Client::connect_for_browse(&config).unwrap();
            let home = client.pwd().unwrap();
            fs::write(fixture.root.join("note.txt"), b"x").unwrap();
            let sub = format!("{}/sub", home.trim_end_matches('/'));
            client.mkdir(&sub).unwrap();
            let (inside, _) = client.change_directory(&home, &sub).unwrap();
            let epoch = client.browse_epoch();
            if protocol == "ftp" {
                fs::write(fixture.root.join("drop-next-pwd"), b"x").unwrap();
            } else {
                client.invalidate();
            }
            let rows = client.list_for_browse(&home, &cancel).unwrap();
            assert!(rows.iter().any(|r| r.name == "note.txt"), "{protocol}");
            assert_eq!(client.browse_epoch(), epoch + 1);
            if protocol == "ftp" {
                assert_eq!(client.pwd().unwrap(), inside);
            }
            let epoch = client.browse_epoch();
            assert!(
                client
                    .list_for_browse(&format!("{}/missing", home.trim_end_matches('/')), &cancel)
                    .is_err()
            );
            assert_eq!(client.browse_epoch(), epoch);
            client.invalidate();
            assert!(
                client
                    .mkdir(&format!("{}/never-replay", home.trim_end_matches('/')))
                    .is_err()
            );
            assert!(!fixture.root.join("never-replay").exists());
            if protocol == "sftp" {
                client.browse_config.as_mut().unwrap().0.fingerprint =
                    format!("SHA256:{}", STANDARD_NO_PAD.encode([0u8; 32]));
                assert!(
                    client
                        .list_for_browse(&home, &cancel)
                        .unwrap_err()
                        .contains("host_key_mismatch")
                );
                assert!(client.backend.is_none());
            } else {
                cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                let epoch = client.browse_epoch();
                assert!(client.list_for_browse(&home, &cancel).is_err());
                assert_eq!(client.browse_epoch(), epoch);
                cancel.store(false, std::sync::atomic::Ordering::SeqCst);
                client.disable_browse_reconnect();
                assert!(client.list_for_browse(&home, &cancel).is_err());
            }
        }
    }

    #[test]
    #[ignore = "owned localhost FTPS integration; requires Python pyftpdlib and pyOpenSSL"]
    fn owned_ftps_browse_reconnect_fixture() {
        let fixture = Fixture::start("ftps");
        let mut config = fixture.config("ftps");
        config.host = "localhost".into();
        let cert = native_tls::Certificate::from_pem(
            &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
        )
        .unwrap();
        let mut builder = native_tls::TlsConnector::builder();
        builder.add_root_certificate(cert);
        let tls = builder.build().unwrap();
        let connect = |config: &Config| -> Result<Client, String> {
            let ftp = Ftp::connect(
                config,
                socket(&config.host, config.port)?,
                encoding_rs::UTF_8,
                Some(tls.clone()),
            )?;
            Ok(Client {
                backend: Some(Backend::Ftp(Box::new(ftp))),
                warnings: Vec::new(),
                browse_config: None,
                browse_epoch: 0,
                browse_cwd: None,
            })
        };
        let cancel = AtomicBool::new(false);
        fs::write(fixture.root.join("note.txt"), b"TLS reconnect").unwrap();
        for passive in [true, false] {
            config.passive = passive;
            let mut client = connect(&config).unwrap();
            client.browse_config = Some(BrowseConfig(config.clone()));
            let home = client.pwd().unwrap();
            let sub = format!("{}/tls-{}", home.trim_end_matches('/'), passive);
            client.mkdir(&sub).unwrap();
            let (inside, rejected) = client.change_directory(&home, &sub).unwrap();
            assert!(rejected.is_none());
            let epoch = client.browse_epoch();
            fs::write(fixture.root.join("drop-next-pwd"), b"x").unwrap();
            let rows = client
                .list_for_browse_with_connect(&home, &cancel, connect)
                .unwrap();
            assert!(rows.iter().any(|r| r.name == "note.txt"));
            assert_eq!(client.browse_epoch(), epoch + 1);
            assert_eq!(client.pwd().unwrap(), inside);
            // The production connector cannot trust the test-only root.
            client.invalidate();
            assert!(client.list_for_browse(&home, &cancel).is_err());
            assert!(client.backend.is_none());
        }
    }

    #[test]
    #[ignore = "owned localhost Ed25519 and encrypted ECDSA integration; requires Python paramiko and cryptography"]
    fn owned_sftp_key_fixture() {
        let fixture = Fixture::start("sftp-ed25519");
        let mut config = fixture.config("sftp-ed25519");
        config.password = "unused-password-must-not-authenticate".into();
        config.private_key = fixture.root.join("user-ed25519-key");
        let challenge = Client::connect(&config)
            .err()
            .expect("unknown Ed25519 host must require approval");
        let challenge: serde_json::Value = serde_json::from_str(&challenge)
            .unwrap_or_else(|_| panic!("Expected Ed25519 host challenge, got {challenge}"));
        assert_eq!(challenge["kind"], "unknown_host_key");
        let candidate = challenge["candidate"].as_str().unwrap();
        assert_eq!(
            candidate,
            fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap()
        );
        assert!(
            !fixture.root.join("auth.log").exists(),
            "host verification must precede public-key authentication"
        );
        config.fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode([0u8; 32]));
        let mismatch = Client::connect(&config).err().unwrap();
        assert!(mismatch.contains("host_key_mismatch"));
        assert!(!fixture.root.join("auth.log").exists());
        config.fingerprint = candidate.into();
        for (name, passphrase) in [
            ("user-ed25519-key", ""),
            ("user-ecdsa-encrypted-pem", "owned-key-passphrase"),
            ("user-ecdsa-encrypted-openssh", "owned-key-passphrase"),
        ] {
            config.private_key = fixture.root.join(name);
            config.key_passphrase = passphrase.into();
            let mut client = Client::connect(&config)
                .unwrap_or_else(|error| panic!("Key fixture {name} failed: {error}"));
            let source = fixture.root.join("key-source");
            let output = fixture.root.join("key-output");
            fs::write(&source, "키 인증 전송".as_bytes()).unwrap();
            let cancel = AtomicBool::new(false);
            client.upload(&source, "/키 인증.txt", &cancel).unwrap();
            client.download("/키 인증.txt", &output, &cancel).unwrap();
            assert_eq!(fs::read(&output).unwrap(), "키 인증 전송".as_bytes());
            client.delete("/키 인증.txt", false).unwrap();
            client.close().unwrap();
        }
        let passwords_before = fs::read_to_string(fixture.root.join("auth.log"))
            .unwrap()
            .lines()
            .filter(|line| *line == "password-auth")
            .count();
        config.key_passphrase = "incorrect-private-key-secret".into();
        let error = Client::connect(&config)
            .err()
            .expect("wrong key passphrase must fail");
        assert!(!error.contains("incorrect-private-key-secret"));
        assert!(!error.contains("unused-password-must-not-authenticate"));
        assert_eq!(
            fs::read_to_string(fixture.root.join("auth.log"))
                .unwrap()
                .lines()
                .filter(|line| *line == "password-auth")
                .count(),
            passwords_before,
            "an unreadable private key must not fall back to password authentication"
        );
    }

    /// Original FTP queue FUN_00467f0c (+0x40 resume, REST + RETR/STOR, SFTP seek) and FUN_00467dfc (overwrite if newer = time comparison).
    #[test]
    #[ignore = "owned localhost FTP/FTPS/SFTP two-session large transfer soak"]
    fn owned_ftp_stalled_completion_cancellation() {
        let only = std::env::var("NDR_FTP_COMPLETION_PROTOCOL").ok();
        let payload: Vec<u8> = (0..300_000u32)
            .map(|i| (i.wrapping_mul(19) % 251) as u8)
            .collect();
        for (protocol, passive) in [
            ("ftp", true),
            ("ftp", false),
            ("ftp-euc-kr", true),
            ("ftp-euc-kr", false),
            ("ftps", true),
            ("ftps", false),
            ("ftps-euc-kr", true),
            ("ftps-euc-kr", false),
        ] {
            if only.as_deref().is_some_and(|p| p != protocol) {
                continue;
            }
            let fixture = Fixture::start(protocol);
            let mut config = fixture.config(protocol);
            config.passive = passive;
            let tls = if protocol.starts_with("ftps") {
                config.host = "localhost".into();
                let cert = native_tls::Certificate::from_pem(
                    &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
                )
                .unwrap();
                let mut builder = native_tls::TlsConnector::builder();
                builder.add_root_certificate(cert);
                Some(builder.build().unwrap())
            } else {
                None
            };
            let connect = || {
                if let Some(tls) = &tls {
                    let encoding = if protocol.ends_with("-euc-kr") {
                        encoding_rs::EUC_KR
                    } else {
                        encoding_rs::UTF_8
                    };
                    let ftp = Ftp::connect(
                        &config,
                        socket(&config.host, config.port).unwrap(),
                        encoding,
                        Some(tls.clone()),
                    )
                    .unwrap();
                    Client {
                        backend: Some(Backend::Ftp(Box::new(ftp))),
                        warnings: Vec::new(),
                        browse_config: None,
                        browse_epoch: 0,
                        browse_cwd: None,
                    }
                } else {
                    Client::connect(&config).unwrap()
                }
            };
            let src = fixture.root.join("source.bin");
            let dst = fixture.root.join("downloaded.bin");
            let remote = fixture.root.join("size-stall.bin");
            let marker = fixture.root.join("inject-ftp-reply-stall");
            let started = fixture.root.join("ftp-reply-started");
            let release = fixture.root.join("ftp-reply-release");
            fs::write(&src, &payload).unwrap();
            let mut independent = connect();
            for (mode, phase) in [
                ("download", "RETR"),
                ("upload", "STOR"),
                ("upload-size", "temporary-size"),
                ("admission", "destination-size"),
                ("resume-download", "RETR"),
                ("resume-upload", "STOR"),
            ] {
                let mut client = connect();
                let uploading = mode.contains("upload") || mode == "admission";
                let resume = mode.starts_with("resume-");
                let old_local = if resume && !uploading {
                    &payload[..4096]
                } else {
                    b"old local destination".as_slice()
                };
                let old_remote = if uploading {
                    if resume {
                        &payload[..4096]
                    } else {
                        b"old remote destination".as_slice()
                    }
                } else {
                    &payload[..]
                };
                fs::write(&dst, old_local).unwrap();
                fs::write(&remote, old_remote).unwrap();
                let _ = fs::remove_file(&started);
                let _ = fs::remove_file(&release);
                fs::write(&marker, phase).unwrap();
                let cancel = AtomicBool::new(false);
                let at = std::sync::Mutex::new(None);
                let result = std::thread::scope(|scope| {
                    scope.spawn(|| {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while !started.exists() && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        *at.lock().unwrap() = Some(Instant::now());
                        cancel.store(true, Ordering::Relaxed);
                    });
                    match mode {
                        "download" => client.download("/size-stall.bin", &dst, &cancel),
                        "resume-download" => {
                            client.download_resume("/size-stall.bin", &dst, &cancel)
                        }
                        "resume-upload" => client.upload_resume(&src, "/size-stall.bin", &cancel),
                        _ => client.upload(&src, "/size-stall.bin", &cancel),
                    }
                });
                let elapsed = at.lock().unwrap().unwrap().elapsed();
                // Always release the owned server before checking outcomes.
                fs::write(&release, b"1").unwrap();
                let error = result.unwrap_err();
                assert!(
                    started.exists(),
                    "{protocol} {mode}: stall not reached: {error}"
                );
                assert!(error.contains("cancelled"), "{protocol} {mode}: {error}");
                assert!(
                    elapsed < Duration::from_secs(1),
                    "{protocol} {mode}: {elapsed:?}"
                );
                assert!(
                    client.backend.is_none(),
                    "{protocol} {mode}: interrupted session retained"
                );
                if uploading {
                    assert_eq!(fs::read(&dst).unwrap(), old_local);
                    if resume {
                        assert!(
                            fs::read(&remote).unwrap() == payload,
                            "{protocol} {passive} {mode}: resumed remote payload"
                        );
                    } else {
                        assert_eq!(fs::read(&remote).unwrap(), old_remote);
                        let retained = error
                            .split_once("temporary remote file may remain: ")
                            .expect("retained stage path")
                            .1;
                        assert!(retained.starts_with('/') && !retained[1..].contains('/'));
                        let actual = fs::read(fixture.root.join(&retained[1..])).unwrap();
                        assert!(
                            actual == payload,
                            "{protocol} {passive} {mode}: staged payload differs length {} expected {}",
                            actual.len(),
                            payload.len()
                        );
                        independent.delete(retained, false).unwrap();
                    }
                } else {
                    assert!(
                        fs::read(&remote).unwrap() == payload,
                        "{protocol} {passive} {mode}: remote source changed"
                    );
                    assert!(
                        fs::read(&dst).unwrap() == if resume { &payload[..] } else { old_local },
                        "{protocol} {passive} {mode}: local output changed"
                    );
                }
                assert!(
                    fs::read(&src).unwrap() == payload,
                    "{protocol} {passive} {mode}: local source changed"
                );
                assert_eq!(independent.pwd().unwrap(), "/");
                let mut retry = connect();
                if uploading {
                    retry
                        .upload(&src, "/size-stall.bin", &AtomicBool::new(false))
                        .unwrap();
                } else {
                    retry
                        .download("/size-stall.bin", &dst, &AtomicBool::new(false))
                        .unwrap();
                }
                retry.close().unwrap();
                let actual = fs::read(if uploading { &remote } else { &dst }).unwrap();
                assert!(
                    actual == payload,
                    "{protocol} {passive} {mode}: retry payload differs length {}",
                    actual.len()
                );
                println!(
                    "FTP_COMPLETION_CANCEL {protocol} passive={passive} mode={mode} elapsed_ms={:.3}",
                    elapsed.as_secs_f64() * 1000.
                );
            }
            independent.close().unwrap();
        }
    }

    #[test]
    #[ignore = "owned localhost IPv4/IPv6 FTP and FTPS incomplete reply fixture"]
    fn owned_ftp_ipv6_truncated_reply_fixture() {
        let cancel = AtomicBool::new(false);
        let payload: Vec<u8> = (0..300_000u32)
            .map(|i| (i.wrapping_mul(13) % 251) as u8)
            .collect();
        for protocol in ["ftp", "ftp-ipv6", "ftps"] {
            let fixture = Fixture::start(protocol);
            let mut config = fixture.config(protocol);
            let tls = if protocol == "ftps" {
                config.host = "localhost".into();
                let cert = native_tls::Certificate::from_pem(
                    &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
                )
                .unwrap();
                let mut builder = native_tls::TlsConnector::builder();
                builder.add_root_certificate(cert);
                Some(builder.build().unwrap())
            } else {
                None
            };
            let source = fixture.root.join("local-source");
            let destination = fixture.root.join("local-destination");
            let marker = fixture.root.join("truncate-next-transfer-reply");
            let remote = fixture.root.join("remote-payload.bin");
            let sentinel = fixture.root.join("sentinel");
            fs::write(&source, &payload).unwrap();
            fs::write(&sentinel, b"untouched").unwrap();
            for passive in [true, false] {
                config.passive = passive;
                let connect = || {
                    if let Some(tls) = &tls {
                        let ftp = Ftp::connect(
                            &config,
                            socket(&config.host, config.port).unwrap(),
                            encoding_rs::UTF_8,
                            Some(tls.clone()),
                        )
                        .unwrap();
                        Client {
                            backend: Some(Backend::Ftp(Box::new(ftp))),
                            warnings: Vec::new(),
                            browse_config: None,
                            browse_epoch: 0,
                            browse_cwd: None,
                        }
                    } else {
                        Client::connect(&config).unwrap()
                    }
                };
                let mut independent = connect();
                independent
                    .upload(&source, "/remote-payload.bin", &cancel)
                    .unwrap();
                assert_eq!(fs::read(&remote).unwrap(), payload);
                independent
                    .download("/remote-payload.bin", &destination, &cancel)
                    .unwrap();
                assert_eq!(fs::read(&destination).unwrap(), payload);
                assert!(
                    independent
                        .list("/")
                        .unwrap()
                        .iter()
                        .any(|entry| entry.name == "remote-payload.bin")
                );
                fs::write(&destination, b"old local").unwrap();
                fs::write(&marker, b"1").unwrap();
                let mut client = connect();
                let error = client
                    .download("/remote-payload.bin", &destination, &cancel)
                    .unwrap_err();
                assert!(!marker.exists(), "{protocol} passive={passive}: {error}");
                assert!(client.backend.is_none());
                assert_eq!(fs::read(&destination).unwrap(), b"old local");
                assert_eq!(fs::read(&remote).unwrap(), payload);
                fs::write(&remote, b"old remote").unwrap();
                fs::write(&marker, b"1").unwrap();
                let mut client = connect();
                let error = client
                    .upload(&source, "/remote-payload.bin", &cancel)
                    .unwrap_err();
                assert!(!marker.exists(), "{protocol} passive={passive}: {error}");
                assert!(client.backend.is_none());
                assert_eq!(fs::read(&remote).unwrap(), b"old remote");
                assert_eq!(fs::read(&source).unwrap(), payload);
                let retained = error
                    .split_once("temporary remote file may remain: ")
                    .unwrap()
                    .1;
                assert!(retained.starts_with('/') && !retained[1..].contains('/'));
                assert_eq!(
                    fs::read(fixture.root.join(&retained[1..])).unwrap(),
                    payload
                );
                independent.delete(retained, false).unwrap();
                independent
                    .upload(&source, "/remote-payload.bin", &cancel)
                    .unwrap();
                independent
                    .download("/remote-payload.bin", &destination, &cancel)
                    .unwrap();
                assert_eq!(fs::read(&destination).unwrap(), payload);
                assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
                independent.close().unwrap();
                println!(
                    "FTP_TRUNCATED_REPLY {protocol} passive={passive} originals=preserved retry=verified"
                );
            }
        }
    }

    #[test]
    #[ignore = "owned localhost FTP/FTPS/SFTP two-session large transfer soak"]
    fn owned_two_session_large_transfer_soak() {
        let cancel = AtomicBool::new(false);
        let mib = std::env::var("NDR_REMOTE_SOAK_MIB")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(8)
            .clamp(1, 64);
        let rounds = std::env::var("NDR_REMOTE_SOAK_ROUNDS")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(3)
            .clamp(1, 16);
        let payload: Vec<u8> = (0..mib * 1024 * 1024u32)
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 12)) % 251) as u8)
            .collect();
        let only = std::env::var("NDR_REMOTE_SOAK_PROTOCOL").ok();
        if let Some(value) = &only {
            assert!(["ftp", "ftps", "sftp"].contains(&value.as_str()));
        }
        for protocol in ["ftp", "ftps", "sftp"] {
            if only.as_deref().is_some_and(|p| p != protocol) {
                continue;
            }
            let fixture = Fixture::start(protocol);
            let mut config = fixture.config(protocol);
            let tls = if protocol == "ftps" {
                config.host = "localhost".into();
                let cert = native_tls::Certificate::from_pem(
                    &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
                )
                .unwrap();
                let mut builder = native_tls::TlsConnector::builder();
                builder.add_root_certificate(cert);
                Some(builder.build().unwrap())
            } else {
                None
            };
            if protocol == "sftp" {
                config.fingerprint =
                    fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
            }
            let connect = || {
                if let Some(tls) = &tls {
                    let ftp = Ftp::connect(
                        &config,
                        socket(&config.host, config.port).unwrap(),
                        encoding_rs::UTF_8,
                        Some(tls.clone()),
                    )
                    .unwrap();
                    Client {
                        backend: Some(Backend::Ftp(Box::new(ftp))),
                        warnings: Vec::new(),
                        browse_config: None,
                        browse_epoch: 0,
                        browse_cwd: None,
                    }
                } else {
                    Client::connect(&config).unwrap()
                }
            };
            let mut first = connect();
            let mut second = connect();
            let home = first.pwd().unwrap();
            assert_eq!(home, second.pwd().unwrap());
            let source = fixture.root.join("soak-source");
            let output_a = fixture.root.join("soak-output-a");
            let output_b = fixture.root.join("soak-output-b");
            fs::write(&source, &payload).unwrap();
            let start = Instant::now();
            for round in 0..rounds {
                let a = format!("/session-a-{round}");
                let b = format!("/session-b-{round}");
                // Independent real protocol sessions execute at the same
                // time, rather than alternating on one test thread.
                std::thread::scope(|scope| {
                    let pending = scope.spawn(|| first.upload(&source, &a, &cancel));
                    second.upload(&source, &b, &cancel).unwrap();
                    pending.join().unwrap().unwrap();
                });
                assert!(
                    first
                        .list(&home)
                        .unwrap()
                        .iter()
                        .any(|r| r.name == b.trim_start_matches('/'))
                );
                std::thread::scope(|scope| {
                    let pending = scope.spawn(|| second.download(&a, &output_a, &cancel));
                    first.download(&b, &output_b, &cancel).unwrap();
                    pending.join().unwrap().unwrap();
                });
                assert_eq!(fs::read(&output_a).unwrap(), payload);
                assert_eq!(fs::read(&output_b).unwrap(), payload);
                fs::remove_file(&output_a).unwrap();
                fs::remove_file(&output_b).unwrap();
                first.delete(&a, false).unwrap();
                second.delete(&b, false).unwrap();
            }
            // Abort a real download after its first reported bytes.
            // A pre-existing destination must remain exactly unchanged.
            let interrupted = "/interrupted-download";
            first.upload(&source, interrupted, &cancel).unwrap();
            fs::write(&output_a, b"existing local destination").unwrap();
            let abort = AtomicBool::new(false);
            let failure = second.download_reporting(interrupted, &output_a, &abort, &mut |_| {
                abort.store(true, Ordering::Relaxed);
            });
            assert!(failure.is_err());
            assert_eq!(fs::read(&output_a).unwrap(), b"existing local destination");
            assert_eq!(
                first.pwd().unwrap(),
                home,
                "one failed session must not affect the other"
            );
            // FTP cancellation invalidates its command channel. Use a
            // new session for retry; also exercise a new SSH session.
            let _ = second.close();
            second = connect();
            second.download(interrupted, &output_a, &cancel).unwrap();
            assert_eq!(fs::read(&output_a).unwrap(), payload);
            fs::remove_file(&output_a).unwrap();
            // An abruptly closed TLS data connection can leave a Windows
            // server holding the read handle during its shutdown. This
            // does not invalidate the successful retry or permit us to
            // ignore a failed remote deletion. Report that separately,
            // and remove only this owned fixture after stopping its server.
            let deadline = Instant::now() + Duration::from_secs(2);
            let deferred = loop {
                match first.delete(interrupted, false) {
                    Ok(()) => break false,
                    Err(e)
                        if protocol == "ftps"
                            && e.contains("550")
                            && e.contains("Permission denied") =>
                    {
                        if Instant::now() >= deadline {
                            assert_eq!(
                                fs::read(fixture.root.join("interrupted-download")).unwrap(),
                                payload
                            );
                            eprintln!("FTPS_CANCEL_CLEANUP_DEFERRED server={e}");
                            break true;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(error) => panic!("Unexpected post-cancel delete failure: {error}"),
                }
            };
            first.close().unwrap();
            assert_eq!(second.pwd().unwrap(), home);
            second.close().unwrap();
            assert_eq!(fs::read(&source).unwrap(), payload);
            println!(
                "TWO_SESSION_SOAK {protocol}: rounds={rounds} file_mib={mib} completed_mib={} cancelled_download=preserved retry=verified deferred_cleanup={deferred} elapsed_ms={:.3}",
                (4 * rounds + 2) * mib,
                start.elapsed().as_secs_f64() * 1000.0
            );
            let owned_root = fixture.root.clone();
            drop(first);
            drop(second);
            drop(fixture);
            assert!(!owned_root.exists(), "Owned network fixture cleanup failed");
        }
    }

    #[test]
    fn resume_download_stream_preserves_prefix_on_length_mismatch_and_cancel() {
        let root = LocalTree(std::env::temp_dir().join(temp_name()));
        fs::create_dir(&root.0).unwrap();
        let path = root.0.join("partial");
        let cancel = AtomicBool::new(false);
        for payload in [
            b"prefix-short".as_slice(),
            b"prefix-longer-than-expected".as_slice(),
        ] {
            fs::write(&path, b"prefix").unwrap();
            let mut output = open_resume_local(&path, true).unwrap();
            assert!(OpenOptions::new().write(true).open(&path).is_err());
            assert!(fs::rename(&path, root.0.join("unexpected")).is_err());
            let error = resume_download_stream(
                &mut &payload[..],
                &mut output,
                6,
                Some(16),
                &cancel,
                &mut |_| {},
            )
            .unwrap_err();
            assert!(
                error.contains("original partial length restored"),
                "{error}"
            );
            drop(output);
            assert_eq!(fs::read(&path).unwrap(), b"prefix");
        }
        let mut output = open_resume_local(&path, true).unwrap();
        let error = resume_download_stream(
            &mut &b"prefix-and-more"[..],
            &mut output,
            6,
            Some(15),
            &cancel,
            &mut |_| cancel.store(true, Ordering::Relaxed),
        )
        .unwrap_err();
        assert!(error.to_lowercase().contains("cancel"));
        drop(output);
        assert_eq!(fs::read(&path).unwrap(), b"prefix");
    }

    #[test]
    #[ignore = "owned localhost verified resume; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
    fn owned_verified_resume_prefix_fixture() {
        use crate::fsops::ConflictChoice;
        let payload: Vec<u8> = (0..300_000u32)
            .map(|i| (i.wrapping_mul(19) % 251) as u8)
            .collect();
        let offset = 170_000;
        let mut wrong = payload[..offset].to_vec();
        wrong[offset - 1] ^= 1;
        for (protocol, passive) in [
            ("ftp", true),
            ("ftp", false),
            ("ftps", true),
            ("ftps", false),
            ("sftp", true),
        ] {
            let fixture = Fixture::start(protocol);
            let mut config = fixture.config(protocol);
            config.passive = passive;
            let tls = if protocol == "ftps" {
                config.host = "localhost".into();
                let cert = native_tls::Certificate::from_pem(
                    &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
                )
                .unwrap();
                let mut builder = native_tls::TlsConnector::builder();
                builder.add_root_certificate(cert);
                Some(builder.build().unwrap())
            } else {
                None
            };
            if protocol == "sftp" {
                config.fingerprint =
                    fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
            }
            let connect = || {
                if let Some(tls) = &tls {
                    let ftp = Ftp::connect(
                        &config,
                        socket(&config.host, config.port).unwrap(),
                        encoding_rs::UTF_8,
                        Some(tls.clone()),
                    )
                    .unwrap();
                    Client {
                        backend: Some(Backend::Ftp(Box::new(ftp))),
                        warnings: Vec::new(),
                        browse_config: None,
                        browse_epoch: 0,
                        browse_cwd: None,
                    }
                } else {
                    Client::connect(&config).unwrap()
                }
            };
            let mut client = connect();
            let cancel = AtomicBool::new(false);
            let src = fixture.root.join("local-source");
            let dst = fixture.root.join("local-partial");
            let remote_src = fixture.root.join("remote-source");
            let remote_dst = fixture.root.join("remote-partial");
            fs::write(&src, &payload).unwrap();
            fs::write(&remote_src, &payload).unwrap();
            let start = Instant::now();
            for partial in [wrong.as_slice(), &payload[..offset], &payload[..], &[]] {
                fs::write(&dst, partial).unwrap();
                fs::write(&remote_dst, partial).unwrap();
                let mut progress = Vec::new();
                let result =
                    client.download_resume_reporting("/remote-source", &dst, &cancel, &mut |n| {
                        progress.push(n)
                    });
                if partial == wrong.as_slice() {
                    assert!(result.unwrap_err().contains("Resume prefix differs"));
                    assert_eq!(fs::read(&dst).unwrap(), partial);
                } else {
                    assert_eq!(result.unwrap(), payload.len() as u64);
                    assert_eq!(fs::read(&dst).unwrap(), payload);
                }
                assert!(progress.windows(2).all(|v| v[0] <= v[1]));
                if client.backend.is_none() {
                    client = connect();
                }
                let result = client.upload_resume(&src, "/remote-partial", &cancel);
                if partial == wrong.as_slice() {
                    assert!(result.unwrap_err().contains("Resume prefix differs"));
                    assert_eq!(fs::read(&remote_dst).unwrap(), partial);
                } else {
                    result.unwrap();
                    assert_eq!(fs::read(&remote_dst).unwrap(), payload);
                }
                assert_eq!(fs::read(&src).unwrap(), payload);
                assert_eq!(fs::read(&remote_src).unwrap(), payload);
                if client.backend.is_none() {
                    client = connect();
                }
            }
            // Equal-sized but different data and oversized targets must
            // not silently fall back to overwrite through the tree UI.
            let mut equal_wrong = payload.clone();
            equal_wrong[offset] ^= 1;
            let mut oversized = payload.clone();
            oversized.push(7);
            for partial in [&equal_wrong[..], &oversized[..]] {
                fs::write(&dst, partial).unwrap();
                fs::write(&remote_dst, partial).unwrap();
                assert!(
                    client
                        .download_tree_with_conflicts(
                            "/remote-source",
                            &dst,
                            &cancel,
                            &mut |_, _, _| ConflictChoice::Resume,
                            &mut |_| {}
                        )
                        .is_err()
                );
                assert_eq!(fs::read(&dst).unwrap(), partial);
                if client.backend.is_none() {
                    client = connect();
                }
                assert!(
                    client
                        .upload_tree_with_conflicts(
                            &src,
                            "/remote-partial",
                            &cancel,
                            &mut |_, _, _| ConflictChoice::Resume,
                            &mut |_| {}
                        )
                        .is_err()
                );
                assert_eq!(fs::read(&remote_dst).unwrap(), partial);
                if client.backend.is_none() {
                    client = connect();
                }
            }
            for uploading in [false, true] {
                fs::write(&dst, &payload[..offset]).unwrap();
                fs::write(&remote_dst, &payload[..offset]).unwrap();
                let mut reports = 0;
                let mut stop = |_| {
                    reports += 1;
                    cancel.store(true, Ordering::Relaxed);
                };
                let result = if uploading {
                    client.upload_resume_reporting(&src, "/remote-partial", &cancel, &mut stop)
                } else {
                    client.download_resume_reporting("/remote-source", &dst, &cancel, &mut stop)
                };
                assert!(result.unwrap_err().to_lowercase().contains("cancel"));
                assert_eq!(reports, 1);
                assert_eq!(fs::read(&dst).unwrap(), payload[..offset]);
                assert_eq!(fs::read(&remote_dst).unwrap(), payload[..offset]);
                cancel.store(false, Ordering::Relaxed);
                if client.backend.is_none() {
                    client = connect();
                }
            }
            let mut proofs = UploadedSources::default();
            client
                .upload_tree_for_move(
                    &src,
                    "/remote-partial",
                    &cancel,
                    &mut |_, _, _| ConflictChoice::Resume,
                    &mut |_| {},
                    &mut proofs,
                )
                .unwrap();
            assert_eq!(fs::read(&remote_dst).unwrap(), payload);
            proofs.remove_after_upload(&cancel).unwrap();
            assert!(!src.exists());
            assert_eq!(fs::read(&remote_src).unwrap(), payload);
            client.close().unwrap();
            println!(
                "VERIFIED_RESUME {protocol} passive={passive} elapsed_ms={:.3}",
                start.elapsed().as_secs_f64() * 1000.
            );
        }
    }

    #[test]
    #[ignore = "owned localhost integration; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
    fn owned_resume_fixture() {
        use crate::fsops::ConflictChoice;
        let content: Vec<u8> = (0..100_000u32).map(|i| (i * 7 % 251) as u8).collect();
        for protocol in ["ftp", "ftp-euc-kr", "sftp"] {
            let fixture = Fixture::start(protocol);
            let mut config = fixture.config(protocol);
            if protocol == "sftp" {
                let error: serde_json::Value =
                    serde_json::from_str(&Client::connect(&config).err().unwrap()).unwrap();
                config.fingerprint = error["candidate"].as_str().unwrap().into();
            }
            let mut client = Client::connect(&config).unwrap();
            let home = client.pwd().unwrap();
            let remote = |name: &str| format!("{}/{name}", home.trim_end_matches('/'));
            let cancel = AtomicBool::new(false);
            let local = fixture.root.join("local");
            fs::create_dir_all(&local).unwrap();
            assert!(
                client.can_resume(),
                "{protocol}: REST/seek must be available"
            );
            // Resume download: only the first 30000 bytes exist locally.
            fs::write(fixture.root.join("big.bin"), &content).unwrap();
            fs::write(local.join("big.bin"), &content[..30_000]).unwrap();
            let mut asked = None;
            client
                .download_tree_with_conflicts(
                    &remote("big.bin"),
                    &local.join("big.bin"),
                    &cancel,
                    &mut |_, _, info| {
                        asked = Some((info.remote.size, info.can_resume, info.remote_is_source));
                        ConflictChoice::Resume
                    },
                    &mut |_| {},
                )
                .unwrap();
            assert_eq!(asked, Some((100_000, true, true)), "{protocol}");
            assert_eq!(
                fs::read(local.join("big.bin")).unwrap(),
                content,
                "{protocol}: resumed download"
            );
            // Resume upload: only the first 40000 bytes exist remotely.
            fs::write(fixture.root.join("up.bin"), &content[..40_000]).unwrap();
            fs::write(local.join("up.bin"), &content).unwrap();
            client
                .upload_tree_with_conflicts(
                    &local.join("up.bin"),
                    &remote("up.bin"),
                    &cancel,
                    &mut |_, _, info| {
                        assert!(
                            info.can_resume && !info.remote_is_source && info.remote.size == 40_000,
                            "{protocol}"
                        );
                        ConflictChoice::Resume
                    },
                    &mut |_| {},
                )
                .unwrap();
            assert_eq!(
                fs::read(fixture.root.join("up.bin")).unwrap(),
                content,
                "{protocol}: resumed upload"
            );
            // Overwrite if newer: with an older remote file, the download skips and the upload overwrites.
            fs::write(fixture.root.join("old.txt"), b"remote").unwrap();
            filetime::set_file_mtime(
                fixture.root.join("old.txt"),
                filetime::FileTime::from_unix_time(1_600_000_000, 0),
            )
            .unwrap();
            fs::write(local.join("old.txt"), b"local").unwrap();
            client
                .download_tree_with_conflicts(
                    &remote("old.txt"),
                    &local.join("old.txt"),
                    &cancel,
                    &mut |_, _, _| ConflictChoice::OverwriteNewer,
                    &mut |_| {},
                )
                .unwrap();
            assert_eq!(
                fs::read(local.join("old.txt")).unwrap(),
                b"local",
                "{protocol}: an older remote file is skipped"
            );
            client
                .upload_tree_with_conflicts(
                    &local.join("old.txt"),
                    &remote("old.txt"),
                    &cancel,
                    &mut |_, _, _| ConflictChoice::OverwriteNewer,
                    &mut |_| {},
                )
                .unwrap();
            assert_eq!(
                fs::read(fixture.root.join("old.txt")).unwrap(),
                b"local",
                "{protocol}: a newer local file overwrites"
            );
            // Rename: download and upload under the name the asking side gave.
            client
                .download_tree_with_conflicts(
                    &remote("old.txt"),
                    &local.join("old.txt"),
                    &cancel,
                    &mut |_, _, info| {
                        *info.new_name.borrow_mut() = Some("renamed.txt".into());
                        ConflictChoice::Rename
                    },
                    &mut |_| {},
                )
                .unwrap();
            assert_eq!(
                fs::read(local.join("renamed.txt")).unwrap(),
                b"local",
                "{protocol}: download to the typed name"
            );
            client
                .upload_tree_with_conflicts(
                    &local.join("big.bin"),
                    &remote("big.bin"),
                    &cancel,
                    &mut |_, _, info| {
                        *info.new_name.borrow_mut() = Some("copy.bin".into());
                        ConflictChoice::Rename
                    },
                    &mut |_| {},
                )
                .unwrap();
            assert_eq!(
                fs::read(fixture.root.join("copy.bin")).unwrap(),
                content,
                "{protocol}: upload to the typed name"
            );
            let _ = client.close();
        }
    }
}
