//! In-process audio preview. Keep the native WAV path for compatibility and
//! decode compressed/other audio through Rodio/Symphonia, streamed from disk.
//! Neither backend uses the completion chime's PlaySound channel.
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows_sys::Win32::Media::Multimedia::*;

struct WaveDevice(u32);

fn check(code: u32) -> Result<(), String> {
    if code == 0 {
        return Ok(());
    }
    let mut text = [0u16; 256];
    // SAFETY: writable UTF-16 buffer of the supplied size.
    if unsafe { mciGetErrorStringW(code, text.as_mut_ptr(), text.len() as u32) } != 0 {
        let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
        Err(String::from_utf16_lossy(&text[..end]))
    } else {
        Err(format!("MCI error {code}"))
    }
}

impl WaveDevice {
    pub fn start(path: &Path) -> Result<Self, String> {
        let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
        if name.is_empty() || name.contains(&0) {
            return Err("Invalid WAV path".into());
        }
        name.push(0);
        let mut open = MCI_OPEN_PARMSW {
            lpstrDeviceType: MCI_DEVTYPE_WAVEFORM_AUDIO as usize as *const u16,
            lpstrElementName: name.as_ptr(),
            ..Default::default()
        };
        // SAFETY: MCI_OPEN_TYPE_ID treats the device type as a numeric ID.
        // The path and packed parameter buffer live until the synchronous open returns.
        check(unsafe {
            mciSendCommandW(
                0,
                MCI_OPEN,
                (MCI_OPEN_TYPE | MCI_OPEN_TYPE_ID | MCI_OPEN_ELEMENT | MCI_WAIT) as usize,
                (&mut open as *mut MCI_OPEN_PARMSW) as usize,
            )
        })?;
        let device = Self(open.wDeviceID);
        let mut play = MCI_PLAY_PARMS::default();
        // No MCI_WAIT: the native device plays asynchronously.
        // If play fails the newly opened device is closed by Drop.
        check(unsafe {
            mciSendCommandW(
                device.0,
                MCI_PLAY,
                0,
                (&mut play as *mut MCI_PLAY_PARMS) as usize,
            )
        })?;
        Ok(device)
    }

    /// Query the actual device, not a duration estimated from WAV headers.
    pub fn is_playing(&self) -> Result<bool, String> {
        let mut status = MCI_STATUS_PARMS {
            dwItem: MCI_STATUS_MODE as u32,
            ..Default::default()
        };
        // SAFETY: the device is owned by this value; the status buffer lives through the call.
        check(unsafe {
            mciSendCommandW(
                self.0,
                MCI_STATUS,
                (MCI_STATUS_ITEM | MCI_WAIT) as usize,
                (&mut status as *mut MCI_STATUS_PARMS) as usize,
            )
        })?;
        Ok(matches!(
            status.dwReturn as u32,
            MCI_MODE_PLAY | MCI_MODE_SEEK
        ))
    }
}

impl Drop for WaveDevice {
    fn drop(&mut self) {
        // SAFETY: only this device is stopped/closed. No global audio stop,
        // and the completion chime or another application is not affected.
        unsafe {
            let mut params = MCI_GENERIC_PARMS::default();
            let ptr = (&mut params as *mut MCI_GENERIC_PARMS) as usize;
            mciSendCommandW(self.0, MCI_STOP, MCI_WAIT as usize, ptr);
            mciSendCommandW(self.0, MCI_CLOSE, MCI_WAIT as usize, ptr);
        }
    }
}

/// Extensions intentionally routed to the internal audio player. Containers
/// can still hold unsupported codecs (e.g. Ogg Opus); decoder errors are
/// reported rather than claiming that every file of an extension is valid.
pub const EXTENSIONS: &[&str] = &[
    "wav", "wave", "mp3", "ogg", "oga", "flac", "aac", "m4a", "m4b", "aif", "aiff", "aifc",
];

pub fn supports(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| EXTENSIONS.iter().any(|s| ext.eq_ignore_ascii_case(s)))
}

pub struct AudioDevice(Backend);
enum Backend {
    Wave(WaveDevice),
    Stream(StreamDevice),
}

struct StreamDevice {
    player: rodio::Player,
    // The stream must outlive the player. Dropping it releases the source
    // and output device; playback is not detached from the preview session.
    _sink: rodio::MixerDeviceSink,
    error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

fn decode(path: &Path) -> Result<rodio::Decoder<std::io::BufReader<std::fs::File>>, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err("Not a nonempty audio file".into());
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let hint = match ext.as_str() {
        "oga" => "ogg",
        "m4a" | "m4b" => "mp4",
        "aif" | "aifc" => "aiff",
        "wave" => "wav",
        _ => ext.as_str(),
    };
    rodio::Decoder::builder()
        .with_data(std::io::BufReader::new(file))
        .with_byte_len(metadata.len())
        .with_seekable(true)
        .with_hint(hint)
        .build()
        .map_err(|e| e.to_string())
}

impl StreamDevice {
    fn start(path: &Path) -> Result<Self, String> {
        let decoder = decode(path)?;
        let error = std::sync::Arc::new(std::sync::Mutex::new(None));
        let callback_error = error.clone();
        let mut sink = rodio::DeviceSinkBuilder::from_default_device()
            .map_err(|e| e.to_string())?
            .with_error_callback(move |e| {
                if let Ok(mut slot) = callback_error.lock() {
                    *slot = Some(e.to_string());
                }
            })
            .open_sink_or_fallback()
            .map_err(|e| e.to_string())?;
        sink.log_on_drop(false);
        let player = rodio::Player::connect_new(sink.mixer());
        player.append(decoder);
        Ok(Self {
            player,
            _sink: sink,
            error,
        })
    }
    fn is_playing(&self) -> Result<bool, String> {
        if let Some(error) = self
            .error
            .lock()
            .map_err(|_| "Audio status unavailable".to_owned())?
            .as_ref()
        {
            return Err(error.clone());
        }
        Ok(!self.player.empty())
    }
}
impl Drop for StreamDevice {
    fn drop(&mut self) {
        self.player.stop();
    }
}

impl AudioDevice {
    pub fn start(path: &Path) -> Result<Self, String> {
        if !supports(path) {
            return Err("Unsupported audio extension".into());
        }
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wav") || ext.eq_ignore_ascii_case("wave"))
        {
            if let Ok(wave) = WaveDevice::start(path) {
                return Ok(Self(Backend::Wave(wave)));
            }
        }
        StreamDevice::start(path).map(|stream| Self(Backend::Stream(stream)))
    }
    pub fn is_playing(&self) -> Result<bool, String> {
        match &self.0 {
            Backend::Wave(device) => device.is_playing(),
            Backend::Stream(device) => device.is_playing(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };

    fn silent_pcm(path: &Path, millis: u32) {
        let samples = 22050 * millis / 1000;
        let bytes = samples * 2;
        let mut wave = Vec::with_capacity(44 + bytes as usize);
        wave.extend(b"RIFF");
        wave.extend((36 + bytes).to_le_bytes());
        wave.extend(b"WAVEfmt ");
        wave.extend(16u32.to_le_bytes());
        wave.extend(1u16.to_le_bytes());
        wave.extend(1u16.to_le_bytes());
        wave.extend(22050u32.to_le_bytes());
        wave.extend(44100u32.to_le_bytes());
        wave.extend(2u16.to_le_bytes());
        wave.extend(16u16.to_le_bytes());
        wave.extend(b"data");
        wave.extend(bytes.to_le_bytes());
        wave.resize(44 + bytes as usize, 0);
        fs::write(path, wave).unwrap();
    }

    #[test]
    fn preview_extension_admission_is_case_insensitive_and_audio_only() {
        for ext in EXTENSIONS {
            assert!(supports(Path::new(&format!(
                "music.{}",
                ext.to_ascii_uppercase()
            ))));
        }
        for ext in ["mp4", "mkv", "exe", "zip", "opus", "wma", "txt", ""] {
            assert!(!supports(Path::new(&format!("file.{ext}"))));
        }
    }

    #[test]
    #[ignore = "requires an audio device and explicit owned silent codec fixtures"]
    fn native_multiformat_audio_decodes_plays_and_releases_files() {
        use rodio::Source;
        let root = std::path::PathBuf::from(
            std::env::var_os("NDR_AUDIO_QA_ROOT").expect("explicit fixture root"),
        );
        assert_eq!(
            fs::read_to_string(root.join(".ndr-audio-fixture")).unwrap(),
            "ndr-audio-owned"
        );
        let samples = [
            "sample.wav",
            "sample.mp3",
            "sample.ogg",
            "sample.oga",
            "sample.flac",
            "sample.aac",
            "sample.m4a",
            "lossless.m4a",
            "sample.m4b",
            "sample.aiff",
            "sample.aif",
            "sample.aifc",
        ];
        for name in samples {
            let path = root.join(name);
            let mut decoder = decode(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
            let channels = decoder.channels().get();
            let rate = decoder.sample_rate().get();
            let count = decoder.by_ref().take(512).count();
            assert!(count >= 128, "{name} decoded {count}");
            drop(decoder);
            let started = Instant::now();
            let device = AudioDevice::start(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(device.is_playing().unwrap(), "{name} did not start");
            let deadline = Instant::now() + Duration::from_secs(6);
            while device.is_playing().unwrap() {
                assert!(Instant::now() < deadline, "{name} did not complete");
                thread::sleep(Duration::from_millis(40));
            }
            drop(device);
            let end = started.elapsed();
            assert!(
                end >= Duration::from_millis(550),
                "{name} ended prematurely: {end:?}"
            );
            let moved = root.join(format!("reopen-{name}"));
            fs::rename(&path, &moved).unwrap();
            let device = AudioDevice::start(&moved).unwrap();
            assert!(device.is_playing().unwrap());
            drop(device);
            fs::rename(&moved, &path).unwrap();
            eprintln!(
                "AUDIO_FORMAT_PASS {name} channels={channels} rate={rate} natural_ms={}",
                end.as_millis()
            );
        }
        for name in ["broken.mp3", "unsupported.ogg", "missing.flac"] {
            assert!(
                AudioDevice::start(&root.join(name)).is_err(),
                "{name} should fail"
            );
        }
    }

    #[test]
    #[ignore = "requires an audio output device; plays only owned silent PCM fixtures"]
    fn native_silent_preview_natural_end_stop_and_reopen() {
        let root = std::env::temp_dir().join(format!(
            "ndr-wave-preview-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join("silent sample.wav");
        silent_pcm(&path, 1400);
        assert!(WaveDevice::start(&root.join("missing.wav")).is_err());
        let bad = root.join("invalid.wav");
        fs::write(&bad, b"invalid WAV").unwrap();
        assert!(WaveDevice::start(&bad).is_err());
        let device = WaveDevice::start(&path).unwrap();
        assert!(device.is_playing().unwrap());
        // The existing completion sound API must not replace the preview.
        let chime = root.join("short chime.wav");
        silent_pcm(&chime, 100);
        assert!(crate::native::play_wave(Some(&chime)));
        assert!(device.is_playing().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while device.is_playing().unwrap() {
            assert!(Instant::now() < deadline, "preview did not finish");
            thread::sleep(Duration::from_millis(50));
        }
        drop(device);
        silent_pcm(&path, 6000);
        let device = WaveDevice::start(&path).unwrap();
        assert!(device.is_playing().unwrap());
        drop(device);
        let renamed = root.join("renamed.wav");
        fs::rename(&path, &renamed).unwrap();
        let device = WaveDevice::start(&renamed).unwrap();
        assert!(device.is_playing().unwrap());
        drop(device);
        fs::remove_dir_all(root).unwrap();
    }
}
