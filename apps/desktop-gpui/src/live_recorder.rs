//! Live-stream recording primitives. Each resolver result is written to its own
//! timestamped MPEG-TS file; a reconnect must start a new segment with a fresh URL.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// A frame-counter based watchdog. It deliberately does not use window redraws or network
/// activity: those can continue while the decoded video itself is frozen.
#[derive(Debug)]
pub(crate) struct VideoStallWatchdog {
    last_frame: Option<i64>,
    unchanged_since: Option<Instant>,
    reported: bool,
    threshold: Duration,
}

impl Default for VideoStallWatchdog {
    fn default() -> Self {
        Self {
            last_frame: None,
            unchanged_since: None,
            reported: false,
            threshold: Duration::from_secs(7),
        }
    }
}

impl VideoStallWatchdog {
    /// Returns true once per freeze. Paused/ended playback and unavailable frame counters
    /// are not treated as stalls. A moving frame counter rearms the watchdog.
    pub(crate) fn observe(
        &mut self,
        frame: Option<i64>,
        active: bool,
        now: Instant,
    ) -> bool {
        if !active {
            self.last_frame = frame;
            self.unchanged_since = None;
            self.reported = false;
            return false;
        }
        let Some(frame) = frame else {
            self.last_frame = None;
            self.unchanged_since = None;
            self.reported = false;
            return false;
        };
        if self.last_frame != Some(frame) {
            self.last_frame = Some(frame);
            self.unchanged_since = Some(now);
            self.reported = false;
            return false;
        }
        let since = self.unchanged_since.get_or_insert(now);
        if !self.reported && now.saturating_duration_since(*since) >= self.threshold {
            self.reported = true;
            return true;
        }
        false
    }

    pub(crate) fn reset(&mut self) {
        self.last_frame = None;
        self.unchanged_since = None;
        self.reported = false;
    }
}

/// Runs one FFmpeg process per segment. A new segment always gets a new filename and
/// the URL is passed only to the child process (never included in errors or logs).
pub(crate) struct FfmpegSegmentRecorder {
    directory: PathBuf,
    channel: String,
    sequence: u64,
    child: Option<Child>,
}

impl FfmpegSegmentRecorder {
    pub(crate) fn new(directory: impl Into<PathBuf>, channel: &str) -> std::io::Result<Self> {
        let directory = directory.into();
        fs::create_dir_all(&directory)?;
        Ok(Self {
            directory,
            channel: safe_name(channel),
            sequence: 0,
            child: None,
        })
    }

    /// Starts a separate transport-stream file. The caller must provide a freshly resolved URL.
    pub(crate) fn start_segment(&mut self, fresh_url: &str) -> std::io::Result<PathBuf> {
        if fresh_url.trim().is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "Missing stream URL."));
        }
        if self.child.is_some() {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "A recording segment is already running."));
        }

        let output = self.next_path();
        let child = Command::new("ffmpeg")
            .args(["-nostdin", "-hide_banner", "-loglevel", "warning", "-n", "-i"])
            .arg(fresh_url)
            .args(["-map", "0", "-c", "copy", "-f", "mpegts"])
            .arg(&output)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        self.child = Some(child);
        Ok(output)
    }

    /// Stops the current segment without deleting or merging it.
    pub(crate) fn stop_segment(&mut self) -> std::io::Result<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        match child.try_wait()? {
            Some(_) => Ok(()),
            None => {
                child.kill()?;
                let _ = child.wait()?;
                Ok(())
            }
        }
    }

    pub(crate) fn is_running(&mut self) -> std::io::Result<bool> {
        let Some(child) = self.child.as_mut() else {
            return Ok(false);
        };
        if child.try_wait()?.is_some() {
            self.child = None;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    fn next_path(&mut self) -> PathBuf {
        loop {
            self.sequence = self.sequence.saturating_add(1);
            let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
            let name = format!("{}_{}_part{:04}.ts", self.channel, stamp, self.sequence);
            let path = self.directory.join(name);
            if !path.exists() {
                return path;
            }
        }
    }
}

impl Drop for FfmpegSegmentRecorder {
    fn drop(&mut self) {
        let _ = self.stop_segment();
    }
}

fn safe_name(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    let cleaned = cleaned.trim_matches('-');
    if cleaned.is_empty() {
        "Live-TV".into()
    } else {
        cleaned.chars().take(48).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_waits_seven_seconds_and_reports_only_once() {
        let mut watchdog = VideoStallWatchdog::default();
        let start = Instant::now();
        assert!(!watchdog.observe(Some(10), true, start));
        assert!(!watchdog.observe(Some(10), true, start + Duration::from_secs(6)));
        assert!(watchdog.observe(Some(10), true, start + Duration::from_secs(7)));
        assert!(!watchdog.observe(Some(10), true, start + Duration::from_secs(9)));
        assert!(!watchdog.observe(Some(11), true, start + Duration::from_secs(10)));
        assert!(!watchdog.observe(Some(11), true, start + Duration::from_secs(16)));
        assert!(watchdog.observe(Some(11), true, start + Duration::from_secs(17)));
    }

    #[test]
    fn watchdog_ignores_pause_and_unavailable_counter() {
        let mut watchdog = VideoStallWatchdog::default();
        let start = Instant::now();
        assert!(!watchdog.observe(Some(1), true, start));
        assert!(!watchdog.observe(Some(1), false, start + Duration::from_secs(20)));
        assert!(!watchdog.observe(None, true, start + Duration::from_secs(30)));
        assert!(!watchdog.observe(Some(1), true, start + Duration::from_secs(40)));
        assert!(watchdog.observe(Some(1), true, start + Duration::from_secs(47)));
    }

    #[test]
    fn safe_names_do_not_include_path_separators() {
        assert_eq!(safe_name("Aaj Tak HD"), "Aaj-Tak-HD");
        assert_eq!(safe_name("../../"), "Live-TV");
    }
}
