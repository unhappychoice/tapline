use super::SIZE;
use image::RgbaImage;
use std::{
    io::Read,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{sync_channel, Receiver, TryRecvError},
        Arc,
    },
};

pub(super) struct Decoder(Child);

// Published frames own their pixels and can be shared through EOF.
#[derive(Clone)]
pub(super) struct Frame(pub(super) Arc<RgbaImage>);

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Frame {}

pub(super) const SEEK_THRESHOLD: u64 = 30;
const MAX_INPUT_PIXELS: u32 = 10_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Start {
    #[default]
    Beginning,
    Frame(u64),
    End,
}

impl Start {
    pub fn at(index: u64) -> Self {
        if index > SEEK_THRESHOLD {
            Self::Frame(index)
        } else {
            Self::Beginning
        }
    }

    pub fn frame_index(self) -> u64 {
        match self {
            Self::Frame(index) => index,
            _ => 0,
        }
    }
}

pub(super) fn frame_index(elapsed_ms: f64) -> u64 {
    (elapsed_ms.max(0.0) * 30.0 / 1000.0).floor() as u64
}

type DecodedFrame = (u64, Frame, bool);

pub(super) struct Video {
    frames: Receiver<DecodedFrame>,
    current: Option<DecodedFrame>,
    target: Arc<AtomicU64>,
    empty: bool,
}

impl Video {
    pub fn open(path: &Path, start: Start) -> Option<(Decoder, Self)> {
        Self::with_decoder(path, Path::new("ffmpeg"), start)
    }

    fn with_decoder(path: &Path, decoder: &Path, start: Start) -> Option<(Decoder, Self)> {
        let mut child = Decoder(
            decoder_command(path, decoder, start, MAX_INPUT_PIXELS)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .ok()?,
        );
        let mut stdout = child.0.stdout.take()?;
        let (sender, frames) = sync_channel(2);
        let target = Arc::new(AtomicU64::new(start.frame_index()));
        let requested = Arc::clone(&target);
        std::thread::Builder::new()
            .spawn(move || {
                decode_frames(&mut stdout, start, &requested, |frame| {
                    sender.send(frame).is_ok()
                });
            })
            .ok()?;
        Some((child, Self::from_frames(frames, target)))
    }

    fn from_frames(frames: Receiver<DecodedFrame>, target: Arc<AtomicU64>) -> Self {
        Self {
            frames,
            current: None,
            target,
            empty: false,
        }
    }

    pub fn needs_seek(&self, target: u64, start: Start, skipped_ahead: bool) -> bool {
        self.current.as_ref().is_some_and(|(index, _, eof)| {
            !eof && target.saturating_sub(*index) > SEEK_THRESHOLD
                && (*index > start.frame_index() || skipped_ahead)
        })
    }

    pub fn is_empty(&self) -> bool {
        self.empty
    }

    #[cfg(test)]
    pub fn reached_eof(&self) -> bool {
        self.current.as_ref().is_some_and(|(_, _, eof)| *eof)
    }

    #[cfg(test)]
    pub fn test_frame(color: [u8; 4]) -> Self {
        let (sender, frames) = sync_channel(1);
        let image = RgbaImage::from_pixel(SIZE, SIZE, image::Rgba(color));
        sender.send((0, Frame(Arc::new(image)), true)).unwrap();
        Self::from_frames(frames, Arc::new(AtomicU64::new(0)))
    }

    pub fn frame(&mut self, elapsed_ms: f64) -> Option<Frame> {
        let target = frame_index(elapsed_ms);
        self.target.store(target, Ordering::Relaxed);
        while self
            .current
            .as_ref()
            .is_none_or(|(index, _, eof)| *index < target && !eof)
        {
            match self.frames.try_recv() {
                Ok(frame) => self.current = Some(frame),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.empty = self.current.is_none();
                    break;
                }
            }
        }
        self.current.as_ref().map(|(_, frame, _)| frame.clone())
    }
}

fn decode_frames(
    mut reader: impl Read,
    start: Start,
    requested: &AtomicU64,
    mut send: impl FnMut(DecodedFrame) -> bool,
) {
    let first = start.frame_index();
    let mut index = first;
    let mut scratch = Vec::new();
    let mut pending = Vec::new();
    let mut last_sent = None;
    loop {
        scratch.resize((SIZE * SIZE * 4) as usize, 0);
        if reader.read_exact(&mut scratch).is_err() {
            break;
        }
        if start != Start::End && (index == first || index >= requested.load(Ordering::Relaxed)) {
            let frame = frame_from_pixels(std::mem::take(&mut scratch));
            if !send((index, frame.clone(), false)) {
                return;
            }
            last_sent = Some(frame);
            scratch = std::mem::take(&mut pending);
        } else {
            // A short read may overwrite scratch before EOF. Keep the last complete pixels.
            std::mem::swap(&mut scratch, &mut pending);
            last_sent = None;
        }
        index += 1;
    }

    let last = if pending.is_empty() {
        last_sent
    } else {
        Some(frame_from_pixels(pending))
    };
    if let Some(frame) = last {
        send((index - 1, frame, true));
    }
}

fn frame_from_pixels(bytes: Vec<u8>) -> Frame {
    Frame(Arc::new(RgbaImage::from_raw(SIZE, SIZE, bytes).unwrap()))
}

fn decoder_command(path: &Path, decoder: &Path, start: Start, max_input_pixels: u32) -> Command {
    let mut command = Command::new(decoder);
    let timing = match start {
        Start::Beginning | Start::Frame(_) => {
            command.args(["-copyts", "-start_at_zero"]);
            let index = start.frame_index();
            if index > 0 {
                // Keep keyframe preroll so fps can hold the frame active at the target.
                command.args([
                    "-noaccurate_seek",
                    "-ss",
                    &format!("{:.6}", index as f64 / 30.0),
                ]);
            }
            format!("fps=30:start_time=0,trim=start_pts={index},setpts=PTS-STARTPTS,")
        }
        // Recovery scans the video stream because the container may end after the video.
        Start::End => {
            command.args(["-vsync", "0"]);
            String::new()
        }
    };
    command
        .args([
            "-v", "error", "-nostdin",
            "-format_whitelist", "mov,matroska,avi,mpeg,mpegvideo,mpegts,m4v",
            "-protocol_whitelist", "file",
            "-max_pixels", &max_input_pixels.to_string(),
            "-i",
        ])
        .arg(path)
        .args([
            "-map", "0:v:0", "-an", "-vf",
        ])
        .arg(format!("{timing}scale=64:64:force_original_aspect_ratio=decrease,format=rgba,pad=64:64:(ow-iw)/2:(oh-ih)/2:color=black@0"))
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"]);
    command
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_recovery_reuses_pixel_buffers_and_returns_the_last_complete_frame() {
        for count in [2, 9000] {
            let frame_size = u64::from(SIZE * SIZE * 4);
            let input = std::io::repeat(0)
                .take((count - 1) * frame_size)
                .chain(std::io::repeat(42).take(frame_size))
                .chain(&[99; 13][..]);
            let mut output = None;

            let allocations = crate::audio::allocation_tests::count_allocations(|| {
                decode_frames(input, Start::End, &AtomicU64::new(0), |frame| {
                    assert!(output.replace(frame).is_none());
                    true
                });
            });

            // Two pixel buffers and one Arc for the published frame.
            assert!(
                allocations <= 3,
                "{allocations} allocations for {count} frames"
            );
            let (index, frame, eof) = output.unwrap();
            assert_eq!(index, count - 1);
            assert!(eof);
            assert!(frame.0.as_raw().iter().all(|&byte| byte == 42));
        }
    }

    #[test]
    fn playback_preserves_published_pixels_when_catching_up() {
        let frame_size = (SIZE * SIZE * 4) as usize;
        let mut input = vec![0; 3 * frame_size];
        for (pixels, value) in input.chunks_exact_mut(frame_size).zip([10, 20, 30]) {
            pixels.fill(value);
        }
        input.extend_from_slice(&[99; 13]);

        for target in [2, 3] {
            let mut output = Vec::new();
            decode_frames(
                input.as_slice(),
                Start::Beginning,
                &AtomicU64::new(target),
                |frame| {
                    output.push(frame);
                    true
                },
            );

            let ((last_index, last_frame, eof), published) = output.split_last().unwrap();
            let (_, first_frame, _) = &published[0];
            let expected_indices: &[u64] = if target == 2 { &[0, 2] } else { &[0] };
            assert_eq!(
                published.iter().map(|frame| frame.0).collect::<Vec<_>>(),
                expected_indices
            );
            assert!(published.iter().all(|(_, _, eof)| !eof));
            assert!(first_frame.0.as_raw().iter().all(|&byte| byte == 10));
            assert_eq!(*last_index, 2);
            assert!(last_frame.0.as_raw().iter().all(|&byte| byte == 30));
            assert!(*eof);
            if target == 2 {
                assert!(*last_frame == published[1].1);
            }
        }
    }

    #[test]
    fn sparse_video_seek_matches_continuous_frames_and_transition_times() {
        let decoder = Path::new("ffmpeg");
        if Command::new(decoder).arg("-version").output().is_err() {
            eprintln!("Skipping video integration test: ffmpeg is not installed");
            return;
        }
        let path = std::env::temp_dir().join(format!("tapline-sparse-{}.mp4", std::process::id()));
        assert!(Command::new(decoder)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=red:s=64x64:r=1/2:d=8,drawbox=color=blue:t=fill:enable='between(t,2,4)'",
                "-c:v",
                "mpeg4",
                "-g",
                "2",
                "-output_ts_offset",
                "7",
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success());

        let decode = |start| {
            decoder_command(&path, decoder, start, MAX_INPUT_PIXELS)
                .output()
                .unwrap()
        };
        let continuous = decode(Start::Beginning);
        let seeks = [45, 90, 120, 135].map(|index| (index, decode(Start::Frame(index))));
        std::fs::remove_file(path).unwrap();

        let frame_size = (SIZE * SIZE * 4) as usize;
        assert!(continuous.status.success());
        assert_eq!(continuous.stdout.len(), 240 * frame_size);
        for (index, seek) in seeks {
            assert!(seek.status.success());
            let expected = &continuous.stdout[index as usize * frame_size..];
            assert_eq!(seek.stdout.len(), expected.len(), "Seek at frame {index}");
            assert!(
                seek.stdout == expected,
                "Frames differ after seeking to {index}"
            );
        }
    }

    #[test]
    fn input_pixel_limit_rejects_frames_before_output_at_every_start() {
        let decoder = Path::new("ffmpeg");
        if Command::new(decoder).arg("-version").output().is_err() {
            eprintln!("Skipping video integration test: ffmpeg is not installed");
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("pixel-limit.mp4");
        assert!(Command::new(decoder)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=red:s=128x128:r=2:d=2",
                "-c:v",
                "mpeg4",
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success());

        for start in [Start::Beginning, Start::Frame(45), Start::End] {
            let allowed = decoder_command(&path, decoder, start, MAX_INPUT_PIXELS)
                .output()
                .unwrap();
            assert!(allowed.status.success(), "{start:?}: {:?}", allowed.stderr);
            assert!(!allowed.stdout.is_empty(), "{start:?}: no frames");

            let output = decoder_command(&path, decoder, start, 8192)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{start:?}: {stderr}");
            assert!(output.stdout.is_empty(), "{start:?}: emitted a frame");
            assert!(
                stderr.contains("max pixel count 8192"),
                "{start:?}: {stderr}"
            );
        }
    }

    #[test]
    fn disguised_playlist_is_rejected_before_demuxing() {
        let decoder = Path::new("ffmpeg");
        if Command::new(decoder).arg("-version").output().is_err() {
            eprintln!("Skipping video integration test: ffmpeg is not installed");
            return;
        }
        let path =
            std::env::temp_dir().join(format!("tapline-playlist-{}.mp4", std::process::id()));
        std::fs::write(&path, "ffconcat version 1.0\n").unwrap();
        let output = decoder_command(&path, decoder, Start::Beginning, MAX_INPUT_PIXELS).output();
        std::fs::remove_file(path).unwrap();
        let output = output.unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        // FFmpeg checks the whitelist before calling the demuxer's header reader.
        assert!(stderr.contains("Format not on whitelist"), "{stderr}");
    }

    #[test]
    fn missing_decoder_is_silently_disabled() {
        assert!(Video::with_decoder(
            Path::new("video.mp4"),
            Path::new("/missing/tapline-ffmpeg"),
            Start::Beginning
        )
        .is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_reaps_replaced_decoder_and_active_decoder_on_drop() {
        use super::super::video_worker::Worker;
        use std::{path::PathBuf, sync::mpsc::channel, time::Duration};

        let (started, processes) = channel();
        let worker = Worker::start(move |_, _| {
            let child = Decoder(Command::new("sleep").arg("60").spawn().unwrap());
            started.send(child.0.id()).unwrap();
            Some((child, Video::test_frame([0, 0, 0, 255])))
        })
        .unwrap();
        let request = || {
            worker.request(Some(PathBuf::from("video.mp4")), Start::Beginning);
            let pid = processes.recv_timeout(Duration::from_secs(5)).unwrap();
            PathBuf::from(format!("/proc/{pid}"))
        };

        let first = request();
        assert!(first.exists());
        let second = request();
        assert!(!first.exists());
        assert!(second.exists());
        drop(worker);
        assert!(!second.exists());
    }

    #[test]
    fn worker_stays_usable_after_a_request_fails_to_open() {
        use super::super::video_worker::Worker;
        use std::{
            path::PathBuf,
            sync::mpsc::channel,
            time::{Duration, Instant},
        };

        let (attempted, attempts) = channel();
        let mut attempt = 0u32;
        let worker = Worker::start(move |_, _| {
            attempted.send(()).unwrap();
            attempt += 1;
            (attempt > 1).then(|| ((), Video::test_frame([9, 9, 9, 255])))
        })
        .unwrap();

        worker.request(Some(PathBuf::from("broken.mp4")), Start::Beginning);
        attempts.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            worker.take_video().is_none(),
            "a failed open must not produce a video"
        );

        // The next request succeeds, proving the worker recovered rather than
        // getting stuck after the earlier failed open.
        worker.request(Some(PathBuf::from("video.mp4")), Start::Beginning);
        attempts.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if worker.take_video().is_some() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "worker stuck after a failed open"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn delayed_frames_hold_until_a_new_frame_arrives() {
        let (sender, frames) = sync_channel(2);
        let mut video = video_with_frames(frames);
        assert!(video.frame(0.0).is_none());
        assert!(video.frame(34.0).is_none());
        assert!(!video.needs_seek(1800, Start::Beginning, true));

        let first = Frame(Arc::new(RgbaImage::new(SIZE, SIZE)));
        sender.send((0, first.clone(), false)).unwrap();
        assert!(video.frame(0.0) == Some(first.clone()));
        assert!(video.frame(32.0) == Some(first.clone()));
        assert!(video.frame(34.0) == Some(first));

        let second = Frame(Arc::new(RgbaImage::new(SIZE, SIZE)));
        sender.send((1, second.clone(), false)).unwrap();
        assert!(video.frame(34.0) == Some(second.clone()));
        assert!(!video.reached_eof());
        sender.send((1, second.clone(), true)).unwrap();
        drop(sender);
        assert!(video.frame(100.0) == Some(second.clone()));
        assert!(video.reached_eof());
        assert!(video.frame(10000.0) == Some(second));
    }

    #[test]
    fn playback_keeps_a_slow_seek_while_the_decoder_catches_up() {
        let (sender, frames) = sync_channel(1);
        let mut playback = super::super::Playback {
            start: Start::Frame(1800),
            video: Some(video_with_frames(frames)),
            ..Default::default()
        };
        let path = Path::new("video.mp4");
        for elapsed in (60_000..61_500).step_by(16) {
            assert!(playback.frame(path, f64::from(elapsed)).is_none());
        }
        assert_eq!(playback.start, Start::Frame(1800));

        let first = Frame(Arc::new(RgbaImage::new(SIZE, SIZE)));
        sender.send((1800, first.clone(), false)).unwrap();
        assert!(playback.frame(path, 61_500.0) == Some(first.clone()));
        assert!(playback.frame(path, 61_520.0) == Some(first));
        assert_eq!(playback.start, Start::Frame(1800));

        let caught_up = Frame(Arc::new(RgbaImage::new(SIZE, SIZE)));
        sender.send((1846, caught_up.clone(), false)).unwrap();
        assert!(playback.frame(path, 61_540.0) == Some(caught_up));
        let next = Frame(Arc::new(RgbaImage::new(SIZE, SIZE)));
        sender.send((1847, next.clone(), false)).unwrap();
        assert!(playback.frame(path, 61_570.0) == Some(next));
        assert_eq!(playback.start, Start::Frame(1800));
    }

    #[test]
    fn playback_seeks_when_the_first_frame_arrives_after_a_polling_gap() {
        let (sender, frames) = sync_channel(1);
        let mut playback = super::super::Playback {
            video: Some(video_with_frames(frames)),
            ..Default::default()
        };
        let path = Path::new("video.mp4");
        assert!(playback.frame(path, 0.0).is_none());
        assert!(playback.frame(path, 1500.0).is_none());

        let first = Frame(Arc::new(RgbaImage::new(SIZE, SIZE)));
        sender.send((0, first.clone(), false)).unwrap();
        assert!(playback.frame(path, 1516.0) == Some(first));
        assert_eq!(playback.start, Start::Frame(45));
    }

    fn video_with_frames(frames: Receiver<DecodedFrame>) -> Video {
        Video::from_frames(frames, Arc::new(AtomicU64::new(0)))
    }

    #[test]
    fn is_empty_once_the_decoder_thread_exits_without_producing_a_frame() {
        let (sender, frames) = sync_channel::<DecodedFrame>(1);
        drop(sender);
        let mut video = video_with_frames(frames);
        assert!(video.frame(0.0).is_none());
        assert!(video.is_empty());
    }

    #[test]
    fn open_decodes_real_frames_through_the_worker_thread_until_eof() {
        use std::time::{Duration, Instant};

        let decoder = Path::new("ffmpeg");
        if Command::new(decoder).arg("-version").output().is_err() {
            eprintln!("Skipping video integration test: ffmpeg is not installed");
            return;
        }
        let path = std::env::temp_dir().join(format!("tapline-open-{}.mp4", std::process::id()));
        assert!(Command::new(decoder)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=red:s=64x64:r=30:d=1",
                "-c:v",
                "mpeg4",
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success());

        let (_child, mut video) = Video::open(&path, Start::Beginning).unwrap();

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if video.frame(0.0).is_some() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Timed out waiting for the first frame"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!video.is_empty());

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            video.frame(100_000.0);
            if video.reached_eof() {
                break;
            }
            assert!(Instant::now() < deadline, "Timed out waiting for EOF");
            std::thread::sleep(Duration::from_millis(10));
        }

        std::fs::remove_file(&path).unwrap();
    }
}
