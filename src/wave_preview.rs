//! Native, independently owned WAV playback. The completion chime still
//! uses PlaySound; a preview has its own device and observable playback state.
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows_sys::Win32::Media::Multimedia::*;

pub struct WaveDevice(u32);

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
