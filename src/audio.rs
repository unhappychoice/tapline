use crate::chart::Chart;
#[cfg(test)]
use crate::chart::VolumeTarget;
use master::MasterBus;
use rayon::prelude::*;
use rodio::buffer::SamplesBuffer;
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Source};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
pub(crate) use volume::PlaybackVolume;

mod file;
#[cfg(test)]
mod loading_tests;
mod master;
mod synth;
mod voice;
mod volume;

pub(crate) fn preview_output(enabled: bool) -> Option<MixerDeviceSink> {
    enabled.then(|| silence_stderr(open_output)).flatten()
}

#[derive(Clone)]
struct DecodedSample {
    channels: u16,
    sample_rate: u32,
    data: Arc<Vec<f32>>,
    gains: Option<[f32; 2]>,
    // Number of playable interleaved samples in the original channel layout.
    sample_limit: usize,
}

impl DecodedSample {
    fn new(channels: u16, sample_rate: u32, data: Arc<Vec<f32>>) -> Self {
        Self {
            channels,
            sample_rate,
            sample_limit: data.len(),
            data,
            gains: None,
        }
    }
}

/// Plays a shared PCM buffer with per-ID gain and channel mapping.
struct SharedSamples {
    data: Arc<Vec<f32>>,
    pos: usize,
    end: usize,
    gains: Option<[f32; 2]>,
    channel_repeat: usize,
    channels: u16,
    sample_rate: u32,
}

impl SharedSamples {
    fn remaining_seconds(&self) -> f64 {
        self.end.saturating_sub(self.pos) as f64
            / f64::from(self.channels)
            / f64::from(self.sample_rate)
    }
}

impl Iterator for SharedSamples {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.pos >= self.end {
            return None;
        }
        let pos = self.pos;
        self.pos += 1;
        Some(match self.gains {
            Some(gains) => {
                let channel = pos % usize::from(self.channels);
                self.data[pos / self.channel_repeat] * gains[channel % 2]
            }
            None => self.data[pos],
        })
    }
}

impl Source for SharedSamples {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> rodio::ChannelCount {
        rodio::ChannelCount::new(self.channels).unwrap()
    }
    fn sample_rate(&self) -> rodio::SampleRate {
        rodio::SampleRate::new(self.sample_rate).unwrap()
    }
    fn total_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs_f64(self.remaining_seconds()))
    }
}

#[derive(Clone, Default)]
struct SampleData {
    samples: HashMap<u32, DecodedSample>,
    layers: HashMap<u32, Vec<u32>>,
    slices: HashMap<u32, crate::chart::SampleSlice>,
    decode_failures: usize,
}

/// Lazily decoded samples and settings shared by all attempts of a loaded chart.
///
/// An attempt made with the explicit synth setting enabled only needs BGM
/// assets decoded, so the cache records whether it still lacks the
/// keysound-only assets a later, non-synth attempt would need.
pub struct ChartAudio<'a> {
    chart: &'a Chart,
    data: Mutex<Option<(bool, Arc<SampleData>)>>,
    muted: bool,
}

impl<'a> ChartAudio<'a> {
    pub fn load(chart: &'a Chart, no_audio: bool) -> Self {
        Self {
            chart,
            data: Mutex::new(None),
            muted: no_audio,
        }
    }

    pub(crate) fn chart(&self) -> &'a Chart {
        self.chart
    }

    /// The mute setting the audio bank was actually loaded with, as the
    /// single source of truth for both playback and the countdown badge.
    pub(crate) fn muted(&self) -> bool {
        self.muted
    }

    pub(crate) fn start_attempt(&self, synth_mode: bool) -> SampleBank {
        self.start_attempt_with(
            synth_mode,
            || silence_stderr(open_master_bus).map(|(stream, bus)| (Some(stream), bus)),
            decode,
        )
    }

    fn start_attempt_with(
        &self,
        synth_mode: bool,
        open: impl FnOnce() -> Option<(Option<MixerDeviceSink>, MasterBus)>,
        decode_sample: impl Fn(&Path) -> anyhow::Result<DecodedSample> + Sync,
    ) -> SampleBank {
        if self.muted {
            return SampleBank::silent();
        }
        let Some((stream, bus)) = open() else {
            return SampleBank::silent();
        };
        let data = self.data_for(synth_mode, decode_sample);
        SampleBank::with_output(data, stream, Some(bus))
    }

    /// Returns cached samples, decoding (or re-decoding to add the
    /// keysound-only assets a non-synth attempt needs) only when necessary.
    fn data_for(
        &self,
        synth_mode: bool,
        decode_sample: impl Fn(&Path) -> anyhow::Result<DecodedSample> + Sync,
    ) -> Arc<SampleData> {
        let mut cached = self.data.lock().unwrap();
        if let Some((cached_synth_only, data)) = cached.as_ref() {
            if !*cached_synth_only || synth_mode {
                return Arc::clone(data);
            }
        }
        let data = self.decode_samples(synth_mode, decode_sample);
        *cached = Some((synth_mode, Arc::clone(&data)));
        data
    }

    fn decode_samples(
        &self,
        synth_mode: bool,
        decode_sample: impl Fn(&Path) -> anyhow::Result<DecodedSample> + Sync,
    ) -> Arc<SampleData> {
        let chart = self.chart;
        let (mut samples, decode_failures) =
            decode_candidates(gameplay_paths(chart, synth_mode), decode_sample);
        apply_sample_settings(&mut samples, &chart.sample_settings);
        Arc::new(SampleData {
            samples,
            layers: chart.sound_layers.clone(),
            slices: chart.sample_slices.clone(),
            decode_failures,
        })
    }
}

pub struct SampleBank {
    _stream: Option<MixerDeviceSink>,
    bus: Option<MasterBus>,
    data: Arc<SampleData>,
    playing: RefCell<HashMap<u32, voice::VoiceHandle>>,
    /// IDs due for a liveness check, in the order they were last started.
    /// Draining a bounded number per start amortizes reclamation instead of
    /// rescanning every live handle on each `start_sound` call.
    cleanup_queue: RefCell<VecDeque<u32>>,
    /// IDs currently present in `cleanup_queue`, so retriggering the same ID
    /// before its stale entry is drained updates that entry in place instead
    /// of appending another one (see issue #491).
    queued_ids: RefCell<HashSet<u32>>,
    pub enabled: bool,
    /// Number of `wav_paths` entries that failed to decode.
    pub decode_failures: usize,
}

impl SampleBank {
    pub(crate) fn set_paused(&self, paused: bool) {
        if let Some(bus) = &self.bus {
            bus.set_paused(paused);
        }
    }

    pub fn new(wav_paths: &HashMap<u32, impl AsRef<Path>>) -> Self {
        let (stream, bus) = silence_stderr(open_master_bus).unzip();
        let (samples, decode_failures) = decode_all(wav_paths);
        let data = SampleData {
            samples,
            decode_failures,
            ..SampleData::default()
        };
        Self::with_output(Arc::new(data), stream, bus)
    }

    pub fn with_settings(
        wav_paths: &HashMap<u32, impl AsRef<Path>>,
        settings: &HashMap<u32, crate::sample_settings::SampleSettings>,
    ) -> Self {
        let mut bank = Self::new(wav_paths);
        apply_sample_settings(&mut Arc::make_mut(&mut bank.data).samples, settings);
        bank
    }

    pub fn with_slices(mut self, slices: &HashMap<u32, crate::chart::SampleSlice>) -> Self {
        Arc::make_mut(&mut self.data).slices = slices.clone();
        self
    }

    pub fn with_layers(mut self, layers: &HashMap<u32, Vec<u32>>) -> Self {
        Arc::make_mut(&mut self.data).layers = layers.clone();
        self
    }

    pub fn silent() -> Self {
        Self::with_output(Arc::default(), None, None)
    }

    fn with_output(
        data: Arc<SampleData>,
        stream: Option<MixerDeviceSink>,
        bus: Option<MasterBus>,
    ) -> Self {
        Self {
            enabled: bus.is_some(),
            decode_failures: data.decode_failures,
            _stream: stream,
            bus,
            data,
            playing: RefCell::new(HashMap::new()),
            cleanup_queue: RefCell::new(VecDeque::new()),
            queued_ids: RefCell::new(HashSet::new()),
        }
    }

    pub fn chart_duration_ms(
        &self,
        chart: &crate::chart::Chart,
        auto_ks: bool,
        synth_mode: bool,
        audio_lead_ms: f64,
    ) -> f64 {
        if !self.enabled {
            return chart.duration_ms;
        }
        let notes = chart.notes.iter().filter(|_| auto_ks).map(|note| {
            (
                (note.time_ms - audio_lead_ms).max(0.0),
                self.hit_sound(note.keysound, synth_mode),
            )
        });
        let bgm = chart.bgm.iter().map(|event| {
            (
                (event.time_ms - audio_lead_ms).max(0.0),
                HitSound::Sample(event.keysound),
            )
        });
        let audio_end = notes
            .chain(bgm)
            .map(|(time, sound)| {
                if sound == HitSound::Synth {
                    return time + f64::from(HIT_SYNTH_DURATION_MS) + 32.0;
                }
                let id = match sound {
                    HitSound::Sample(id) => Some(id),
                    _ => None,
                };
                // A sound that cannot actually start (missing BGM sample, silent
                // automatic keysound) must not extend playback by its shifted
                // schedule time; fall back to the chart's own duration estimate.
                let fallback_end = chart.duration_ms;
                id.and_then(|id| {
                    self.sound_ids(&id)
                        .iter()
                        .map(|id| {
                            self.data.samples.get(id).map_or(fallback_end, |sample| {
                                let source = sample_source(sample, self.data.slices.get(id));
                                time + source.remaining_seconds() * 1000.0 + 32.0
                            })
                        })
                        .reduce(f64::max)
                })
                .unwrap_or(fallback_end)
            })
            .reduce(f64::max);
        let judgment_end = crate::game::judgment_deadline_ms(chart);
        // Leave one frame after the strict miss boundary for judgment processing.
        let invisible_end = chart
            .invisible_notes
            .iter()
            .map(|note| note.time_ms + 2500.0)
            .fold(0.0, f64::max);
        let event_end = invisible_end
            .max(chart.visual_deadline_ms())
            .max(chart.trailing_stop_completion_ms.unwrap_or(0.0));
        audio_end
            .into_iter()
            .chain(judgment_end.map(|end| end + 32.0))
            .chain((event_end > 0.0).then_some(event_end))
            .reduce(f64::max)
            .unwrap_or(chart.duration_ms)
    }

    pub fn sample_count(&self) -> usize {
        self.data.samples.len()
    }

    pub fn play(&self, id: u32) {
        self.play_with_gain(id, 1.0);
    }

    pub fn play_with_gain(&self, id: u32, gain: f32) {
        self.start_sound(id, gain);
    }

    pub fn play_synth(&self, freq: f32, duration_ms: u32) {
        self.play_synth_with_gain(freq, duration_ms, 1.0);
    }

    fn play_synth_with_gain(&self, freq: f32, duration_ms: u32, gain: f32) {
        let Some(bus) = &self.bus else {
            return;
        };
        let sr: u32 = 44_100;
        let data = synth_ping(freq, duration_ms, sr);
        bus.add(SamplesBuffer::new(rodio::nz!(1), rodio::nz!(44_100), data).amplify(gain));
    }

    pub fn play_hit(&self, lane: usize, keysound: Option<u32>, synth_mode: bool) {
        self.play_hit_with_gain(lane, keysound, synth_mode, 1.0);
    }

    pub fn play_hit_with_gain(
        &self,
        lane: usize,
        keysound: Option<u32>,
        synth_mode: bool,
        gain: f32,
    ) {
        self.start_hit(lane, keysound, synth_mode, gain);
    }

    pub(crate) fn start_hit(
        &self,
        lane: usize,
        keysound: Option<u32>,
        synth_mode: bool,
        gain: f32,
    ) -> Option<Duration> {
        match self.hit_sound(keysound, synth_mode) {
            HitSound::Synth => {
                let bus = self.bus.as_ref()?;
                let source = synth::hit_source(lane);
                let duration = source.total_duration();
                bus.add(source.amplify(gain));
                duration
            }
            HitSound::Sample(id) => self.start_sound(id, gain),
            HitSound::Silent => None,
        }
    }

    pub(crate) fn start_sound(&self, id: u32, gain: f32) -> Option<Duration> {
        let bus = self.bus.as_ref()?;
        self.sound_ids(&id)
            .iter()
            .filter_map(|&id| {
                let voice = self.start_voice(id, gain)?;
                let duration = voice.total_duration();
                bus.add(voice);
                duration
            })
            .max()
    }

    fn sound_ids<'a>(&'a self, id: &'a u32) -> &'a [u32] {
        sound_ids(&self.data.layers, id)
    }

    fn start_voice(&self, id: u32, gain: f32) -> Option<impl Source<Item = f32> + Send> {
        let (source, handle) = voice::voice(self.sample_with_gain(id, gain)?);
        self.replace_sample(id, handle);
        Some(source)
    }

    fn sample_with_gain(&self, id: u32, gain: f32) -> Option<impl Source<Item = f32> + Send> {
        self.data
            .samples
            .get(&id)
            .map(|sample| sample_source(sample, self.data.slices.get(&id)).amplify(gain))
    }

    /// Number of stale handles checked per start. Bounding this keeps starting
    /// a batch of voices linear in the batch size instead of rescanning every
    /// live handle for each voice started (see issue #468).
    const CLEANUP_BATCH: usize = 4;

    fn replace_sample(&self, id: u32, handle: voice::VoiceHandle) {
        let mut playing = self.playing.borrow_mut();
        if let Some(previous) = playing.insert(id, handle) {
            previous.stop();
        }
        let mut cleanup_queue = self.cleanup_queue.borrow_mut();
        let mut queued_ids = self.queued_ids.borrow_mut();
        if queued_ids.insert(id) {
            cleanup_queue.push_back(id);
        }
        for _ in 0..Self::CLEANUP_BATCH {
            let Some(candidate) = cleanup_queue.pop_front() else {
                break;
            };
            queued_ids.remove(&candidate);
            match playing.get(&candidate).map(voice::VoiceHandle::is_live) {
                Some(true) => {
                    queued_ids.insert(candidate);
                    cleanup_queue.push_back(candidate);
                }
                Some(false) => {
                    playing.remove(&candidate);
                }
                None => {}
            }
        }
    }

    fn hit_sound(&self, keysound: Option<u32>, synth_mode: bool) -> HitSound {
        if synth_mode || self.data.samples.is_empty() {
            return HitSound::Synth;
        }
        match keysound.filter(|id| {
            self.sound_ids(id)
                .iter()
                .any(|id| self.data.samples.contains_key(id))
        }) {
            Some(id) => HitSound::Sample(id),
            None => HitSound::Silent,
        }
    }
}

fn apply_sample_settings(
    samples: &mut HashMap<u32, DecodedSample>,
    settings: &HashMap<u32, crate::sample_settings::SampleSettings>,
) {
    samples.iter_mut().for_each(|(id, sample)| {
        if let Some(settings) = settings.get(id) {
            apply_settings(sample, settings);
        }
    });
}

/// Assets an attempt needs decoded. In explicit synth mode, keysounds hit by
/// notes and invisible notes are synthesized rather than sampled, so only
/// BGM assets (and any sample IDs notes happen to share with BGM) are kept.
fn gameplay_paths(
    chart: &Chart,
    synth_mode: bool,
) -> impl Iterator<Item = (u32, &Path, &[PathBuf])> {
    let bgm = chart.bgm.iter().map(|event| &event.keysound);
    let keysounds = (!synth_mode)
        .then(|| {
            chart
                .notes
                .iter()
                .filter_map(|note| note.keysound.as_ref())
                .chain(chart.invisible_notes.iter().map(|note| &note.keysound))
        })
        .into_iter()
        .flatten();
    let required: HashSet<_> = bgm
        .chain(keysounds)
        .flat_map(|id| sound_ids(&chart.sound_layers, id))
        .collect();
    required.into_iter().filter_map(|id| {
        let path = chart.wav_paths.get(id)?;
        let fallbacks = chart.wav_fallbacks.get(id).map_or(&[][..], Arc::as_ref);
        Some((*id, path.as_ref(), fallbacks))
    })
}

fn sound_ids<'a>(layers: &'a HashMap<u32, Vec<u32>>, id: &'a u32) -> &'a [u32] {
    layers
        .get(id)
        .map_or(std::slice::from_ref(id), Vec::as_slice)
}

fn open_output() -> Option<MixerDeviceSink> {
    let mut stream = DeviceSinkBuilder::open_default_sink().ok()?;
    stream.log_on_drop(false);
    Some(stream)
}

fn open_master_bus() -> Option<(MixerDeviceSink, MasterBus)> {
    let stream = open_output()?;
    let bus = master::master_bus(stream.mixer());
    Some((stream, bus))
}

fn sample_source(s: &DecodedSample, slice: Option<&crate::chart::SampleSlice>) -> SharedSamples {
    let frame = |ms: f64| (ms / 1000.0 * s.sample_rate as f64).round() as usize;
    let start_frame = slice.map_or(0, |slice| frame(slice.start_ms));
    let end_frame = slice.and_then(|slice| slice.duration_ms.map(|d| frame(slice.start_ms + d)));
    let channels = usize::from(s.channels);
    let sample_offset = |frame: usize| frame.saturating_mul(channels).min(s.sample_limit);
    let channel_repeat = if channels == 1 && s.gains.is_some() {
        2
    } else {
        1
    };
    SharedSamples {
        data: Arc::clone(&s.data),
        pos: sample_offset(start_frame) * channel_repeat,
        end: end_frame.map_or(s.sample_limit, sample_offset) * channel_repeat,
        gains: s.gains,
        channel_repeat,
        channels: s.channels * channel_repeat as u16,
        sample_rate: s.sample_rate,
    }
}

#[derive(Debug, PartialEq)]
enum HitSound {
    Synth,
    Sample(u32),
    Silent,
}

fn decode_all(wav_paths: &HashMap<u32, impl AsRef<Path>>) -> (HashMap<u32, DecodedSample>, usize) {
    decode_all_with(wav_paths, decode)
}

fn decode_all_with<'a, P: AsRef<Path> + ?Sized + 'a>(
    wav_paths: impl IntoIterator<Item = (&'a u32, &'a P)>,
    decode_sample: impl Fn(&Path) -> anyhow::Result<DecodedSample> + Sync,
) -> (HashMap<u32, DecodedSample>, usize) {
    decode_candidates(
        wav_paths
            .into_iter()
            .map(|(&id, path)| (id, path.as_ref(), &[][..])),
        decode_sample,
    )
}

fn decode_candidates<'a>(
    paths: impl IntoIterator<Item = (u32, &'a Path, &'a [PathBuf])>,
    decode_sample: impl Fn(&Path) -> anyhow::Result<DecodedSample> + Sync,
) -> (HashMap<u32, DecodedSample>, usize) {
    let mut ids_by_paths = HashMap::<_, Vec<_>>::new();
    paths.into_iter().for_each(|(id, primary, fallbacks)| {
        ids_by_paths
            .entry((primary, fallbacks))
            .or_default()
            .push(id);
    });
    ids_by_paths
        .par_iter()
        .map(|((primary, fallbacks), ids)| {
            let sample = std::iter::once(*primary)
                .chain(fallbacks.iter().map(PathBuf::as_path))
                .find_map(|path| decode_sample(path).ok());
            (ids, sample)
        })
        .collect::<Vec<_>>()
        .into_iter()
        .fold(
            (HashMap::new(), 0),
            |(mut samples, failures), (ids, result)| match result {
                Some(sample) => {
                    samples.extend(ids.iter().map(|&id| (id, sample.clone())));
                    (samples, failures)
                }
                None => (samples, failures + ids.len()),
            },
        )
}

fn apply_settings(sample: &mut DecodedSample, settings: &crate::sample_settings::SampleSettings) {
    let rate = settings.frequency.unwrap_or(sample.sample_rate) as f64
        * 2.0_f64.powf((settings.pitch.unwrap_or(60) as f64 - 60.0) / 12.0);
    sample.sample_rate = rate.round().clamp(1.0, u32::MAX as f64) as u32;
    let (left, right) = settings.gains();
    sample.gains = (left != 1.0 || right != 1.0).then_some([left, right]);
    if let Some(length) = settings.length.filter(|&length| length > 0) {
        // WAVCMD time units are half milliseconds; truncate only on frame boundaries.
        let frames = u64::from(sample.sample_rate) * u64::from(length) / 2000;
        let count = frames.saturating_mul(u64::from(sample.channels));
        sample.sample_limit = count.min(sample.data.len() as u64) as usize;
    }
}

const HIT_SYNTH_DURATION_MS: u32 = 80;

const LANE_PITCHES: [f32; 7] = [261.63, 329.63, 392.00, 523.25, 659.25, 783.99, 1046.50];

fn synth_ping(freq: f32, duration_ms: u32, sample_rate: u32) -> Vec<f32> {
    let total = (sample_rate * duration_ms / 1000) as usize;
    let sr = sample_rate as f32;
    (0..total)
        .map(|i| {
            let t = i as f32 / sr;
            let env = (-t * 18.0).exp();
            let s1 = (2.0 * std::f32::consts::PI * freq * t).sin();
            let s2 = (2.0 * std::f32::consts::PI * freq * 2.0 * t).sin() * 0.3;
            (s1 + s2) * env * 0.35
        })
        .collect()
}

/// Upper bound on the number of `f32` samples a single `#WAVxx` file may decode
/// into (10 minutes of 48kHz stereo audio). Lossy codecs can compress long
/// runs of near-silent audio by enormous ratios, so without a cap a tiny
/// chart-referenced file could decode into gigabytes of PCM before gameplay
/// even starts; this is far beyond any real keysound or BGM track, so it never
/// affects legitimate charts.
pub(crate) const MAX_DECODED_SAMPLES: usize = 48_000 * 60 * 10 * 2;

fn decode(path: &std::path::Path) -> anyhow::Result<DecodedSample> {
    decode_capped(path, MAX_DECODED_SAMPLES)
}

fn decode_capped(path: &std::path::Path, max_samples: usize) -> anyhow::Result<DecodedSample> {
    let file = BufReader::new(file::open(path)?);
    let decoder = Decoder::try_from(file)?;
    let channels = decoder.channels().get();
    let sample_rate = decoder.sample_rate().get();
    let data = collect_capped(decoder, max_samples)?;
    Ok(DecodedSample::new(channels, sample_rate, Arc::new(data)))
}

/// `.take()` stops pulling further items from `samples` once the cap is
/// reached, so a decoder backed by an oversized (or unbounded) source never
/// gets fully drained into memory.
fn collect_capped(
    samples: impl Iterator<Item = f32>,
    max_samples: usize,
) -> anyhow::Result<Vec<f32>> {
    let data: Vec<f32> = samples.take(max_samples.saturating_add(1)).collect();
    anyhow::ensure!(
        data.len() <= max_samples,
        "decoded audio exceeds the {max_samples}-sample limit"
    );
    Ok(data)
}

#[cfg(unix)]
fn silence_stderr<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    use std::os::fd::AsRawFd;
    let saved = unsafe { libc::dup(2) };
    let devnull = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .ok();
    if let Some(ref d) = devnull {
        if saved >= 0 {
            unsafe {
                libc::dup2(d.as_raw_fd(), 2);
            }
        }
    }
    let out = f();
    if saved >= 0 {
        unsafe {
            libc::dup2(saved, 2);
            libc::close(saved);
        }
    }
    drop(devnull);
    out
}

#[cfg(test)]
pub(crate) fn playback_test_bank() -> (SampleBank, rodio::mixer::MixerSource) {
    let (mixer, output) = rodio::mixer::mixer(rodio::nz!(2), rodio::nz!(44_100));
    let mut bank = tests::duration_bank_with_length(12_000);
    let mut short = tests::duration_bank_with_length(80).data.samples[&1].clone();
    Arc::make_mut(&mut short.data).fill(0.25);
    Arc::make_mut(&mut bank.data).samples.insert(2, short);
    bank.bus = Some(master::master_bus(&mixer));
    (bank, output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn duration_bank() -> SampleBank {
        duration_bank_with_length(10000)
    }

    pub(super) fn duration_bank_with_length(duration_ms: u32) -> SampleBank {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("tapline-duration-{}-{id}.wav", std::process::id()));
        let mut wav = b"RIFF".to_vec();
        let data_size = 8000u32 * 2 * 2 * duration_ms / 1000;
        wav.extend((36 + data_size).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(8000u32.to_le_bytes());
        wav.extend(32000u32.to_le_bytes());
        wav.extend(4u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(data_size.to_le_bytes());
        wav.resize(44 + data_size as usize, 0);
        std::fs::write(&path, wav).unwrap();
        let sample = decode(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        SampleBank {
            enabled: true,
            data: Arc::new(SampleData {
                samples: HashMap::from([(1, sample)]),
                ..SampleData::default()
            }),
            ..SampleBank::silent()
        }
    }

    fn bmson_duration_chart(channels: serde_json::Value) -> Chart {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "tapline-bmson-duration-{}-{}.bmson",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let data = serde_json::json!({
            "version": "1.0.0",
            "info": {"title": "Duration", "artist": "Test",
                "init_bpm": 60, "resolution": 240, "mode_hint": "generic-4keys"},
            "sound_channels": channels
        });
        std::fs::write(&path, data.to_string()).unwrap();
        let chart = crate::bmson::load(&path, 0.0).unwrap();
        std::fs::remove_file(path).unwrap();
        chart
    }

    fn bank_for_bmson(chart: &Chart) -> SampleBank {
        let mut bank = duration_bank()
            .with_layers(&chart.sound_layers)
            .with_slices(&chart.sample_slices);
        let sample = bank.data.samples[&1].clone();
        Arc::make_mut(&mut bank.data).samples = chart
            .sample_slices
            .keys()
            .map(|id| (*id, sample.clone()))
            .collect();
        bank
    }

    #[test]
    fn explicit_synth_duration_ignores_unused_samples_and_finishes_after_judgments() {
        let chart = bmson_duration_chart(serde_json::json!([
            {"name": "long.wav", "notes": [{"x": 1, "y": 0}]}
        ]));
        let mut bank = bank_for_bmson(&chart);
        let sample = duration_bank_with_length(60000).data.samples[&1].clone();
        Arc::make_mut(&mut bank.data)
            .samples
            .values_mut()
            .for_each(|value| *value = sample.clone());
        [false, true].into_iter().for_each(|auto_ks| {
            let mut chart = bmson_duration_chart(serde_json::json!([
                {"name": "long.wav", "notes": [{"x": 1, "y": 0}]}
            ]));
            let expected = 192.0;
            assert_eq!(
                bank.hit_sound(chart.notes[0].keysound, true),
                HitSound::Synth
            );
            chart.duration_ms = bank.chart_duration_ms(&chart, auto_ks, true, 0.0);
            assert_eq!(chart.duration_ms, expected);
            let mut game = crate::game::Game::new(chart);
            assert!(!game.advance_completion(80.0));
            assert!(game.advance_completion(expected));
        });
    }

    #[test]
    fn synth_mode_preserves_bgm_sample_duration_and_audio_lead() {
        let chart = bmson_duration_chart(serde_json::json!([
            {"name": "sample.wav", "notes": [{"x": 1, "y": 0}, {"x": 0, "y": 240}]}
        ]));
        let bank = bank_for_bmson(&chart);
        [false, true].into_iter().for_each(|auto_ks| {
            [false, true].into_iter().for_each(|synth_mode| {
                assert_eq!(
                    bank.chart_duration_ms(&chart, auto_ks, synth_mode, 100.0),
                    10932.0
                );
            });
        });
    }

    #[test]
    fn duration_preserves_trailing_bmson_stops_with_and_without_audio() {
        let mut bank = duration_bank_with_length(1000);
        let sample = Arc::make_mut(&mut bank.data).samples.remove(&1).unwrap();
        Arc::make_mut(&mut bank.data).samples.insert(0, sample);
        for (note, stop_duration, expected_silent, expected_audio) in [
            (0, 1920, 4500.0, 4500.0),
            (240, 1920, 4500.0, 4500.0),
            (480, 1920, 7500.0, 6032.0),
            (0, 480, 2500.0, 1500.0),
            (0, 0, 2500.0, 1032.0),
        ] {
            let data = serde_json::json!({
                "version": "1.0.0",
                "info": {"title": "Duration", "artist": "Test", "init_bpm": 120, "resolution": 240},
                "sound_channels": [{"name": "sample.wav", "notes": [{"x": 1, "y": note}]}],
                "stop_events": [{"y": 240, "duration": stop_duration}]
            });
            let chart = crate::bmson::load_bytes(
                std::path::Path::new("song.bmson"),
                data.to_string().as_bytes(),
                0.0,
            )
            .unwrap();
            for (bank, expected) in [
                (&SampleBank::silent(), expected_silent),
                (&bank, expected_audio),
            ] {
                let mut chart = chart.clone();
                chart.duration_ms = bank.chart_duration_ms(&chart, true, false, 0.0);
                let end = chart.duration_ms;
                assert!((end - expected).abs() < 0.001, "{end} != {expected}");
                let mut game = crate::game::Game::new(chart);
                assert!(!game.advance_completion(expected - 1.0));
                assert!(game.advance_completion(end));
            }
        }
    }

    #[test]
    fn bmson_duration_expands_layers_and_keeps_the_longest_decoded_sound() {
        let chart = bmson_duration_chart(serde_json::json!([
            {"name": "first.wav", "notes": [{"x": 1, "y": 0}]},
            {"name": "second.wav", "notes": [{"x": 1, "y": 0}]}
        ]));
        assert_eq!(chart.duration_ms, 2500.0);
        let mut bank = bank_for_bmson(&chart);
        [false, true].into_iter().for_each(|auto_ks| {
            assert_eq!(
                bank.chart_duration_ms(&chart, auto_ks, false, 0.0),
                if auto_ks { 10032.0 } else { 192.0 }
            );
        });
        let short_id = chart.sound_layers.values().next().unwrap()[0];
        let short_sample = DecodedSample::new(2, 8000, Arc::new(vec![0.0; 16000]));
        Arc::make_mut(&mut bank.data)
            .samples
            .insert(short_id, short_sample);
        let short_source = sample_source(
            &bank.data.samples[&short_id],
            bank.data.slices.get(&short_id),
        );
        assert_eq!(short_source.remaining_seconds(), 1.0);
        [false, true].into_iter().for_each(|auto_ks| {
            assert_eq!(
                bank.chart_duration_ms(&chart, auto_ks, false, 0.0),
                if auto_ks { 10032.0 } else { 192.0 }
            );
        });
        Arc::make_mut(&mut bank.data).samples.remove(&short_id);
        assert_eq!(bank.chart_duration_ms(&chart, true, false, 0.0), 10032.0);
        Arc::make_mut(&mut bank.data).samples.clear();
        assert_eq!(bank.chart_duration_ms(&chart, true, false, 0.0), 192.0);
    }

    #[test]
    fn bmson_duration_uses_remaining_audio_for_continuations_and_bgm() {
        [0, 1].into_iter().for_each(|lane| {
            let chart = bmson_duration_chart(serde_json::json!([
                {"name": "sample.wav", "notes": [
                    {"x": lane, "y": 0},
                    {"x": lane, "y": 2160, "c": true}
                ]}
            ]));
            let bank = bank_for_bmson(&chart);
            [false, true].into_iter().for_each(|auto_ks| {
                let expected = if auto_ks || lane == 0 {
                    10032.0
                } else {
                    9192.0
                };
                assert_eq!(
                    bank.chart_duration_ms(&chart, auto_ks, false, 0.0),
                    expected
                );
            });
        });
    }

    #[test]
    fn duration_clamps_explicit_slices_to_decoded_frames() {
        let chart = bmson_duration_chart(serde_json::json!([
            {"name": "sample.wav", "notes": [{"x": 0, "y": 0}]}
        ]));
        let mut bank = bank_for_bmson(&chart);
        [
            (9000.0, Some(500.0), 532.0),
            (9000.0, Some(5000.0), 1032.0),
            (11000.0, None, 32.0),
        ]
        .into_iter()
        .for_each(|(start_ms, duration_ms, expected)| {
            Arc::make_mut(&mut bank.data).slices.insert(
                0,
                crate::chart::SampleSlice {
                    start_ms,
                    duration_ms,
                },
            );
            assert_eq!(bank.chart_duration_ms(&chart, true, false, 0.0), expected);
        });
    }

    #[test]
    fn duration_waits_for_decoded_stereo_bgm_and_removes_empty_measures() {
        let bank = duration_bank();
        let path =
            std::env::temp_dir().join(format!("tapline-duration-{}.bms", std::process::id()));
        std::fs::write(&path, "#BPM 60\n#00101:01\n#02011:00\n").unwrap();
        let mut chart = crate::bms::load(&path, 0.0).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(chart.duration_ms > 14032.0);
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 14032.0);
        chart.duration_ms = 60000.0;
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 14032.0);
    }

    #[test]
    fn duration_preserves_trailing_bms_stops_with_audio() {
        let bank = duration_bank();
        let dir =
            std::env::temp_dir().join(format!("tapline-trailing-stops-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.bms");
        for stop in ["#STP 002.500 1000", "#STOP01 96\n#00209:0001"] {
            std::fs::write(&path, format!("#BPM 120\n#00011:01\n{stop}\n")).unwrap();
            let mut chart = crate::bms::load(&path, 0.0).unwrap();
            assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 9500.0);
            chart.duration_ms = bank.chart_duration_ms(&chart, false, true, 0.0);
            assert_eq!(chart.duration_ms, 9500.0);
            let mut game = crate::game::Game::new(chart);
            assert!(!game.advance_completion(5000.0));
            assert!(!game.advance_completion(9499.0));
            assert!(game.advance_completion(9500.0));
        }
        for (stop, expected) in [("", 1192.0), ("#STP 000.000 1000", 2192.0)] {
            std::fs::write(&path, format!("#BPM 120\n#00011:0001\n{stop}\n")).unwrap();
            let chart = crate::bms::load(&path, 0.0).unwrap();
            assert_eq!(bank.chart_duration_ms(&chart, false, true, 0.0), expected);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn duration_classifies_bms_stops_using_eligible_visual_effects() {
        let bank = duration_bank();
        for (visual, trailing_stop, completion) in [
            ("#0020B:80", None, 10500.0),
            ("#ARGB01 255,1,2,3\n#002A1:01", None, 10500.0),
            (
                "#SWBGA01 100:500:11:0:255,0,0,0 01\n#002A5:01",
                None,
                10500.0,
            ),
            ("#002A1:01", Some(12500.0), 12500.0),
            (
                "#SWBGA01 100:500:17:0:255,0,0,0 01\n#002A5:01",
                Some(10500.0),
                10500.0,
            ),
            ("#0000B:80", Some(10500.0), 10500.0),
        ] {
            let source = format!("#BPM 120\n#00011:01\n#STOP01 384\n#00109:01\n{visual}\n");
            let chart = crate::bms::load_bytes(
                std::path::Path::new("chart.bms"),
                source.as_bytes(),
                0.0,
                0,
            )
            .unwrap();
            assert_eq!(chart.trailing_stop_completion_ms, trailing_stop, "{visual}");
            assert_eq!(
                bank.chart_duration_ms(&chart, false, false, 0.0),
                completion,
                "{visual}"
            );
        }
    }

    #[test]
    fn duration_reaches_trailing_bga_with_and_without_audio() {
        let mut bank = duration_bank();
        let dir = std::env::temp_dir().join(format!("tapline-trailing-bga-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (channel, events) in [
            ("04", "bga_events"),
            ("07", "layer_events"),
            ("06", "poor_events"),
        ] {
            for extension in ["bms", "bmson"] {
                let path = dir.join(format!("{channel}.{extension}"));
                let content = if extension == "bms" {
                    format!("#BPM 120\n#WAV01 tone.wav\n#BMP01 image.png\n#00001:01\n#010{channel}:01\n#02011:00\n")
                } else {
                    serde_json::json!({
                        "version": "1.0.0",
                        "info": {"title": "Trailing BGA", "artist": "tapline test",
                            "init_bpm": 120, "mode_hint": "generic-4keys"},
                        "sound_channels": [{"name": "tone.wav", "notes": [
                            {"x": 0, "y": 0, "l": 0, "c": false}
                        ]}],
                        "bga": {"bga_header": [{"id": 1, "name": "image.png"}],
                            events: [{"y": 9600, "id": 1}]}
                    })
                    .to_string()
                };
                std::fs::write(&path, content).unwrap();
                let mut chart = if extension == "bms" {
                    crate::bms::load(&path, 0.0).unwrap()
                } else {
                    crate::bmson::load(&path, 0.0).unwrap()
                };
                std::fs::remove_file(path).unwrap();
                assert_eq!(chart.bga.len(), 1);
                assert_eq!(chart.bga[0].time_ms, 20000.0);
                let sample = bank.data.samples.values().next().unwrap().clone();
                Arc::make_mut(&mut bank.data)
                    .samples
                    .insert(chart.bgm[0].keysound, sample);
                let loaded_duration = chart.duration_ms;
                for enabled in [false, true] {
                    bank.enabled = enabled;
                    for auto_ks in [false, true] {
                        chart.duration_ms = loaded_duration;
                        chart.duration_ms = bank.chart_duration_ms(&chart, auto_ks, false, 0.0);
                        assert!(chart.bga[0].time_ms + 16.0 < chart.duration_ms);
                        assert_eq!(
                            chart.duration_ms,
                            if enabled { 22500.0 } else { loaded_duration }
                        );
                    }
                }
                if extension == "bms" {
                    assert!(loaded_duration > 22500.0);
                }
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn duration_leaves_time_for_empty_presses_after_invisible_notes() {
        let bank = duration_bank();
        let chart = crate::chart::Chart {
            bgm: vec![crate::chart::BgmEvent {
                time_ms: 0.0,
                keysound: 1,
            }],
            invisible_notes: vec![crate::chart::InvisibleNote {
                time_ms: 20000.0,
                lane: 0,
                keysound: 1,
            }],
            ..Default::default()
        };
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 22500.0);
        assert_eq!(bank.chart_duration_ms(&chart, true, false, 0.0), 22500.0);
    }

    #[test]
    fn duration_covers_scheduled_audio_and_pending_judgments() {
        let mut bank = duration_bank();
        let mut chart = crate::chart::Chart {
            duration_ms: 30000.0,
            notes: vec![crate::chart::Note {
                time_ms: 4000.0,
                keysound: Some(1),
                ..Default::default()
            }],
            bgm: vec![crate::chart::BgmEvent {
                time_ms: 0.0,
                keysound: 1,
            }],
            ..Default::default()
        };
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 10032.0);
        assert_eq!(bank.chart_duration_ms(&chart, true, false, 0.0), 14032.0);
        chart.notes[0].end_ms = Some(20000.0);
        assert_eq!(bank.chart_duration_ms(&chart, true, false, 0.0), 20192.0);
        chart.mines.push(crate::chart::Mine {
            time_ms: 25000.0,
            ..Default::default()
        });
        assert_eq!(bank.chart_duration_ms(&chart, true, false, 0.0), 25072.0);
        chart.notes[0].time_ms = 0.0;
        chart.notes[0].end_ms = None;
        chart.mines.clear();
        chart.bgm[0].time_ms = 1000.0;
        assert_eq!(bank.chart_duration_ms(&chart, true, false, 0.0), 11032.0);
        Arc::make_mut(&mut bank.data)
            .samples
            .insert(2, DecodedSample::new(1, 8000, Arc::new(vec![0.0; 800])));
        chart.notes[0].time_ms = 9000.0;
        chart.notes[0].keysound = Some(2);
        assert_eq!(bank.chart_duration_ms(&chart, true, false, 0.0), 11032.0);
    }

    #[test]
    fn duration_uses_scheduled_bgm_and_auto_keysound_start_times() {
        let bank = duration_bank_with_length(1000);
        [false, true].into_iter().for_each(|auto_ks| {
            [-5000.0, -80.0, 0.0, 80.0, 5000.0]
                .into_iter()
                .for_each(|lead| {
                    let mut chart = Chart {
                        lane_count: 4,
                        duration_ms: 4500.0,
                        ..Default::default()
                    };
                    if auto_ks {
                        chart.notes.push(crate::chart::Note {
                            time_ms: 2000.0,
                            keysound: Some(1),
                            ..Default::default()
                        });
                    } else {
                        chart.bgm.push(crate::chart::BgmEvent {
                            time_ms: 2000.0,
                            keysound: 1,
                        });
                    }
                    let start = (2000.0_f64 - lead).max(0.0);
                    let judgment_end = if auto_ks { 2192.0 } else { 32.0 };
                    let end = (start + 1032.0).max(judgment_end);
                    chart.duration_ms = bank.chart_duration_ms(&chart, auto_ks, false, lead);
                    assert_eq!(chart.duration_ms, end);
                    let mut game = crate::game::Game::new(chart);
                    assert!(!game.advance_completion(start));
                    assert!(!game.advance_completion(end - 1.0));
                    assert!(game.advance_completion(end));
                });
        });
    }

    #[test]
    fn duration_waits_for_delayed_auto_synth_without_decoded_samples() {
        let bank = SampleBank {
            enabled: true,
            ..SampleBank::silent()
        };
        let chart = Chart {
            duration_ms: 4500.0,
            notes: vec![crate::chart::Note {
                time_ms: 2000.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(bank.chart_duration_ms(&chart, true, false, -5000.0), 7112.0);
    }

    #[test]
    fn audio_lead_preserves_manual_judgment_deadline_and_silent_duration() {
        let bank = duration_bank_with_length(1000);
        let chart = Chart {
            lane_count: 4,
            duration_ms: 4500.0,
            notes: vec![crate::chart::Note {
                time_ms: 2000.0,
                keysound: Some(1),
                ..Default::default()
            }],
            ..Default::default()
        };
        [-5000.0, 0.0, 5000.0].into_iter().for_each(|lead| {
            assert_eq!(bank.chart_duration_ms(&chart, false, false, lead), 2192.0);
            [false, true].into_iter().for_each(|auto_ks| {
                let silent_chart = Chart {
                    duration_ms: SampleBank::silent()
                        .chart_duration_ms(&chart, auto_ks, false, lead),
                    lane_count: 4,
                    notes: vec![crate::chart::Note {
                        time_ms: 2000.0,
                        keysound: Some(1),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                assert_eq!(silent_chart.duration_ms, 4500.0);
                let mut game = crate::game::Game::new(silent_chart);
                assert!(!game.advance_completion(4499.0));
                assert!(game.advance_completion(4500.0));
            });
        });
    }

    #[test]
    fn duration_allows_ranked_long_note_completion_without_release() {
        let bank = duration_bank_with_length(80);
        for (rank, delay) in [(0, 80.0), (1, 120.0), (2, 160.0), (3, 200.0), (4, 240.0)] {
            for auto_ks in [false, true] {
                let mut chart = Chart {
                    rank: Some(rank),
                    lane_count: 4,
                    notes: vec![crate::chart::Note {
                        time_ms: 1000.0,
                        end_ms: Some(5000.0),
                        keysound: Some(1),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                chart.duration_ms = bank.chart_duration_ms(&chart, auto_ks, false, 0.0);
                assert_eq!(chart.duration_ms, 5000.0 + delay + 32.0);
                let mut game = crate::game::Game::new(chart);
                game.hit(0, 1000.0);
                game.check_misses(5000.0 + delay);
                assert_eq!(game.perfect, 1);
                assert!(game.note_state(0).held_since.is_some());
                let mut now = 5000.0 + delay + 16.0;
                while now < game.chart().duration_ms {
                    game.check_misses(now);
                    now += 16.0;
                }
                assert!(game.note_state(0).hit);
                assert!(game.note_state(0).held_since.is_none());
                assert_eq!(game.perfect, 2);
                assert_eq!(game.miss, 0);
            }
        }
    }

    #[test]
    fn ln_mode_tail_deadline_skips_the_rank_scaled_wait() {
        let bank = duration_bank_with_length(80);
        let mut chart = Chart {
            lane_count: 4,
            def_exrank: Some(10000.0),
            notes: vec![crate::chart::Note {
                time_ms: 1000.0,
                end_ms: Some(5000.0),
                keysound: Some(1),
                ..Default::default()
            }],
            ..Default::default()
        };
        chart.ln_mode = crate::chart::LnMode::Ln;
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 5032.0);

        for mode in [crate::chart::LnMode::Cn, crate::chart::LnMode::Hcn] {
            chart.ln_mode = mode;
            assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 21032.0);
        }

        chart.ln_mode = crate::chart::LnMode::Ln;
        chart.duration_ms = bank.chart_duration_ms(&chart, false, false, 0.0);
        let mut game = crate::game::Game::new(chart);
        game.hit(0, 1000.0);
        game.check_misses(5000.0);
        assert!(game.chart().notes[0].hit);
        assert_eq!(game.perfect, 2);
        assert!(game.advance_completion(game.chart().duration_ms));
    }

    #[test]
    fn duration_tracks_extended_rank_at_judgment_deadline() {
        let bank = duration_bank_with_length(80);
        let mut chart = Chart {
            rank: Some(0),
            def_exrank: Some(200.0),
            notes: vec![crate::chart::Note {
                time_ms: 1000.0,
                keysound: Some(1),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 1352.0);
        assert_eq!(bank.chart_duration_ms(&chart, true, false, 0.0), 1352.0);
        chart.exrank_events = vec![crate::chart::ExRankEvent {
            time_ms: 2000.0,
            percent: 300.0,
        }];
        chart.notes[0].end_ms = Some(5000.0);
        for auto_ks in [false, true] {
            chart.duration_ms = bank.chart_duration_ms(&chart, auto_ks, false, 0.0);
            assert_eq!(chart.duration_ms, 5512.0);
            let mut game = crate::game::Game::new(chart.clone());
            game.hit(0, 1000.0);
            game.check_misses(5496.0);
            assert_eq!(game.perfect, 2);
            assert!(game.note_state(0).hit);
        }
        chart.notes[0].time_ms = 5000.0;
        chart.notes[0].end_ms = None;
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 5512.0);
    }

    #[test]
    fn duration_preserves_ranked_judgment_windows() {
        let bank = duration_bank_with_length(80);
        for (rank, good, miss) in [
            (Some(0), 70.0, 80.0),
            (Some(1), 105.0, 120.0),
            (Some(2), 140.0, 160.0),
            (Some(3), 175.0, 200.0),
            (Some(4), 210.0, 240.0),
            (None, 140.0, 160.0),
            (Some(255), 140.0, 160.0),
        ] {
            let mut chart = Chart {
                rank,
                lane_count: 4,
                notes: vec![crate::chart::Note {
                    time_ms: 1000.0,
                    keysound: Some(1),
                    ..Default::default()
                }],
                ..Default::default()
            };
            chart.duration_ms = bank.chart_duration_ms(&chart, false, false, 0.0);
            assert_eq!(chart.duration_ms, 1000.0 + miss + 32.0);
            assert_eq!(
                bank.chart_duration_ms(&chart, true, false, 0.0),
                1000.0 + miss + 32.0
            );
            let mut game = crate::game::Game::new(chart);
            assert_eq!(game.hit(0, 1000.0 + good), Some(1));
            assert_eq!(game.good, 1);
            assert!(game.advance_completion(1000.0 + miss + 32.0));
        }
    }

    #[test]
    fn duration_falls_back_for_disabled_missing_or_unused_samples() {
        let mut bank = duration_bank();
        let mut chart = crate::chart::Chart {
            duration_ms: 30000.0,
            ..Default::default()
        };
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 30000.0);
        chart.bgm.push(crate::chart::BgmEvent {
            time_ms: 4000.0,
            keysound: 1,
        });
        bank.enabled = false;
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 30000.0);
        bank.enabled = true;
        chart.bgm[0].keysound = 2;
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 30000.0);
        chart.notes.push(crate::chart::Note {
            time_ms: 4000.0,
            keysound: Some(1),
            ..Default::default()
        });
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 30000.0);
        chart.notes[0].keysound = None;
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 30000.0);
        Arc::make_mut(&mut bank.data).samples.clear();
        assert_eq!(bank.chart_duration_ms(&chart, false, false, 0.0), 30000.0);
    }

    #[test]
    fn missing_bgm_and_silent_auto_keysound_do_not_extend_past_ordinary_deadline() {
        let large_negative_lead = -60000.0;
        let chart = crate::chart::Chart {
            duration_ms: 2500.0,
            notes: vec![crate::chart::Note {
                time_ms: 1000.0,
                ..Default::default()
            }],
            bgm: vec![crate::chart::BgmEvent {
                time_ms: 2000.0,
                keysound: 2,
            }],
            ..Default::default()
        };
        let bank = duration_bank_with_length(1000);
        assert!(!bank.data.samples.contains_key(&2));
        // Without the fix this would be 2000 - (-60000) + 1032 == 63032.
        assert_eq!(
            bank.chart_duration_ms(&chart, false, false, large_negative_lead),
            2500.0
        );
        // A silent automatic keysound (no decoded sample, synth fallback
        // disabled) must not extend playback either.
        let mut auto_chart = chart.clone();
        auto_chart.notes[0].keysound = Some(2);
        auto_chart.bgm.clear();
        assert_eq!(
            bank.chart_duration_ms(&auto_chart, true, false, large_negative_lead),
            2500.0
        );
        // Delayed sounds that can actually start still extend playback.
        let mut playable_chart = crate::chart::Chart {
            duration_ms: 2500.0,
            bgm: vec![crate::chart::BgmEvent {
                time_ms: 2000.0,
                keysound: 1,
            }],
            ..Default::default()
        };
        let lead = -5000.0;
        let start = (2000.0_f64 - lead).max(0.0);
        let expected = start + 1032.0;
        playable_chart.duration_ms = bank.chart_duration_ms(&playable_chart, false, false, lead);
        assert_eq!(playable_chart.duration_ms, expected);
        let mut game = crate::game::Game::new(playable_chart);
        assert!(!game.advance_completion(expected - 1.0));
        assert!(game.advance_completion(expected));
    }

    #[test]
    fn settings_apply_pan_volume_frequency_pitch_and_frame_aligned_length() {
        let mut sample = DecodedSample::new(1, 1000, Arc::new(vec![1.0; 20]));
        let settings = crate::sample_settings::SampleSettings {
            pan: 10000,
            attenuation: -2000,
            frequency: Some(2000),
            pitch: Some(72),
            volume: Some(50),
            length: Some(2),
        };
        apply_settings(&mut sample, &settings);
        assert_eq!(sample.data.len(), 20);
        let source = sample_source(&sample, None);
        assert_eq!(source.sample_rate().get(), 4000);
        assert_eq!(source.channels().get(), 2);
        let output: Vec<_> = source.collect();
        assert_eq!(output.len(), 8);
        output.as_chunks::<2>().0.iter().for_each(|frame| {
            assert_eq!(frame[0], 0.0);
            assert!((frame[1] - 0.05).abs() < 1e-6);
        });
    }

    #[test]
    fn duration_uses_processed_sample_rate_channels_and_length() {
        let mut bank = duration_bank();
        apply_settings(
            Arc::make_mut(&mut bank.data).samples.get_mut(&1).unwrap(),
            &crate::sample_settings::SampleSettings {
                frequency: Some(16000),
                pitch: Some(72),
                length: Some(200),
                ..Default::default()
            },
        );
        let chart = crate::chart::Chart {
            duration_ms: 30000.0,
            bgm: vec![crate::chart::BgmEvent {
                time_ms: 1000.0,
                keysound: 1,
            }],
            ..Default::default()
        };
        assert_eq!(bank.chart_duration_ms(&chart, true, false, 0.0), 1132.0);
    }

    #[test]
    fn stereo_pan_preserves_channels_and_does_not_modify_shared_original() {
        let original = Arc::new(vec![0.5, 0.25]);
        let mut sample = DecodedSample::new(2, 44100, original.clone());
        let settings = crate::sample_settings::SampleSettings {
            pan: -2000,
            ..Default::default()
        };
        apply_settings(&mut sample, &settings);
        let mut source = sample_source(&sample, None);
        assert_eq!(source.channels().get(), 2);
        assert_eq!(source.next(), Some(0.5));
        assert!((source.next().unwrap() - 0.025).abs() < 1e-6);
        assert!(Arc::ptr_eq(&sample.data, &original));
        assert_eq!(*original, vec![0.5, 0.25]);
        let settings = crate::sample_settings::SampleSettings {
            attenuation: -10000,
            ..Default::default()
        };
        apply_settings(&mut sample, &settings);
        assert_eq!(sample_source(&sample, None).collect::<Vec<_>>(), [0.0, 0.0]);
    }

    #[test]
    fn processed_samples_use_updated_frames_when_sliced() {
        let original = Arc::new(vec![1.0; 20]);
        let mut sample = DecodedSample::new(1, 1000, original.clone());
        apply_settings(
            &mut sample,
            &crate::sample_settings::SampleSettings {
                pan: 10000,
                frequency: Some(2000),
                length: Some(10),
                ..Default::default()
            },
        );
        let slice = crate::chart::SampleSlice {
            start_ms: 1.0,
            duration_ms: Some(2.0),
        };
        let source = sample_source(&sample, Some(&slice));
        assert_eq!(source.channels().get(), 2);
        assert_eq!(source.sample_rate().get(), 2000);
        assert_eq!(source.collect::<Vec<_>>(), [0.0, 1.0].repeat(4));
        assert_eq!(original.len(), 20);
        assert!(original.iter().all(|&value| value == 1.0));
    }

    #[test]
    fn playback_gain_defaults_to_unity_and_applies_volwav() {
        let mut chart = Chart::default();
        assert_eq!(
            PlaybackVolume::new(&chart).gain(VolumeTarget::Bgm, 0.0),
            1.0
        );
        chart.vol_wav = Some(50);
        [VolumeTarget::Bgm, VolumeTarget::Key]
            .into_iter()
            .for_each(|target| {
                assert_eq!(PlaybackVolume::new(&chart).gain(target, 0.0), 0.5);
            });
        chart.vol_wav = Some(0);
        assert_eq!(
            PlaybackVolume::new(&chart).gain(VolumeTarget::Key, 0.0),
            0.0
        );
    }

    #[test]
    fn parsed_volume_events_change_each_target_from_the_event_time() {
        let path = std::env::temp_dir().join(format!("tapline-volume-{}.bms", std::process::id()));
        std::fs::write(
            &path,
            "#BPM 120\n#VOLWAV 50\n#00197:0040\n#00198:0080\n#00297:FF\n#00398:FF\n",
        )
        .unwrap();
        let chart = crate::bms::load(&path, 100.0).unwrap();
        std::fs::remove_file(path).unwrap();
        [VolumeTarget::Bgm, VolumeTarget::Key]
            .into_iter()
            .for_each(|target| {
                assert_eq!(PlaybackVolume::new(&chart).gain(target, 3099.0), 0.5);
                let level = if target == VolumeTarget::Bgm {
                    64.0
                } else {
                    128.0
                };
                assert_eq!(
                    PlaybackVolume::new(&chart).gain(target, 3100.0),
                    0.5 * level / 255.0
                );
                assert_eq!(
                    PlaybackVolume::new(&chart).gain(target, 4000.0),
                    0.5 * level / 255.0
                );
            });
        assert_eq!(
            PlaybackVolume::new(&chart).gain(VolumeTarget::Bgm, 4100.0),
            0.5
        );
        assert_eq!(
            PlaybackVolume::new(&chart).gain(VolumeTarget::Key, 4100.0),
            0.5 * 128.0 / 255.0
        );
        assert_eq!(
            PlaybackVolume::new(&chart).gain(VolumeTarget::Key, 6100.0),
            0.5
        );
    }

    #[test]
    fn layers_resolve_all_available_slices_even_if_one_is_missing() {
        let (samples, _) = decode_all(&HashMap::from([
            (
                1,
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.wav"),
            ),
            (
                2,
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.wav"),
            ),
        ]));
        let bank = SampleBank {
            data: Arc::new(SampleData {
                samples,
                ..SampleData::default()
            }),
            ..SampleBank::silent()
        }
        .with_layers(&HashMap::from([(3, vec![0, 1, 2])]));
        assert_eq!(bank.sound_ids(&3), &[0, 1, 2]);
        assert_eq!(bank.hit_sound(Some(3), false), HitSound::Sample(3));
        assert_eq!(bank.hit_sound(Some(3), true), HitSound::Synth);
        assert_eq!(bank.sound_ids(&1), &[1]);
    }

    #[test]
    fn layered_slices_apply_gain_and_preserve_slice_boundaries() {
        let mut bank = SampleBank::silent()
            .with_layers(&HashMap::from([(3, vec![1, 2])]))
            .with_slices(&HashMap::from([(
                1,
                crate::chart::SampleSlice {
                    start_ms: 1.0,
                    duration_ms: Some(2.0),
                },
            )]));
        [1, 2].into_iter().for_each(|id| {
            Arc::make_mut(&mut bank.data).samples.insert(
                id,
                DecodedSample::new(1, 1000, Arc::new(vec![0.0, 0.4, 0.8, 1.0])),
            );
        });
        let output: Vec<Vec<f32>> = bank
            .sound_ids(&3)
            .iter()
            .map(|id| bank.sample_with_gain(*id, 0.5).unwrap().collect())
            .collect();
        assert_eq!(output, [vec![0.2, 0.4], vec![0.0, 0.2, 0.4, 0.5]]);
        assert!(bank.sample_with_gain(99, 0.5).is_none());
    }

    #[test]
    fn shared_slices_replace_playback_but_other_slices_keep_playing() {
        let buffer = |v: f32| SamplesBuffer::new(rodio::nz!(1), rodio::nz!(44100), vec![v; 1000]);
        let bank = SampleBank::silent();
        let (mut first, first_handle) = voice::voice(buffer(1.0));
        bank.replace_sample(1, first_handle);
        let (mut other, other_handle) = voice::voice(buffer(1.0));
        bank.replace_sample(2, other_handle);
        let (mut replacement, replacement_handle) = voice::voice(buffer(0.5));
        bank.replace_sample(1, replacement_handle);
        assert_eq!(first.next(), None);
        assert_eq!(bank.playing.borrow().len(), 2);
        assert_eq!(other.next(), Some(1.0));
        assert_eq!(replacement.next(), Some(0.5));
    }

    #[test]
    fn slice_source_preserves_stereo_frames_and_clamps_to_audio_length() {
        let sample = DecodedSample::new(2, 1000, Arc::new((0..20).map(|n| n as f32).collect()));
        let slice = crate::chart::SampleSlice {
            start_ms: 2.0,
            duration_ms: Some(3.0),
        };
        assert_eq!(
            sample_source(&sample, Some(&slice)).collect::<Vec<_>>(),
            (4..10).map(|n| n as f32).collect::<Vec<_>>()
        );
        let tail = crate::chart::SampleSlice {
            start_ms: 8.0,
            duration_ms: None,
        };
        assert_eq!(
            sample_source(&sample, Some(&tail)).collect::<Vec<_>>(),
            vec![16.0, 17.0, 18.0, 19.0]
        );
        let beyond = crate::chart::SampleSlice {
            start_ms: 100.0,
            duration_ms: Some(1.0),
        };
        assert_eq!(sample_source(&sample, Some(&beyond)).count(), 0);
        let clipped = crate::chart::SampleSlice {
            start_ms: 8.0,
            duration_ms: Some(100.0),
        };
        assert_eq!(sample_source(&sample, Some(&clipped)).count(), 4);
        assert_eq!(sample_source(&sample, None).count(), 20);
    }

    #[test]
    fn bmson_fixture_decodes_shared_audio_for_all_slices() {
        let chart = crate::bmson::load(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/minimal.bmson"),
            0.0,
        )
        .unwrap();
        let (samples, failures) = decode_all(&chart.wav_paths);
        assert_eq!(failures, 0);
        assert_eq!(samples.len(), 3);
        assert!(Arc::ptr_eq(&samples[&0].data, &samples[&1].data));
        let lengths: Vec<_> = (0..3)
            .map(|id| sample_source(&samples[&id], chart.sample_slices.get(&id)).count())
            .collect();
        assert_eq!(lengths, [4000, 2000, 8000]);
    }

    #[test]
    fn hit_sound_selection_uses_decoded_samples_and_synth_override() {
        let dir = std::env::temp_dir().join(format!("tapline-hit-sound-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let valid = dir.join("valid.wav");
        let broken = dir.join("broken.wav");
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&38u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&44100u32.to_le_bytes());
        wav.extend_from_slice(&88200u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&2u32.to_le_bytes());
        wav.extend_from_slice(&0i16.to_le_bytes());
        std::fs::write(&valid, wav).unwrap();
        std::fs::write(&broken, b"not audio").unwrap();

        [
            vec![],
            vec![(1, broken.clone())],
            vec![(1, valid.clone()), (2, broken)],
        ]
        .into_iter()
        .for_each(|paths| {
            let paths = paths.into_iter().collect();
            let (samples, failures) = decode_all(&paths);
            assert_eq!(samples.len() + failures, paths.len());
            let loaded = samples.contains_key(&1);
            assert_eq!(loaded, paths.len() == 2);
            let bank = SampleBank {
                data: Arc::new(SampleData {
                    samples,
                    ..SampleData::default()
                }),
                ..SampleBank::silent()
            };
            [None, Some(1), Some(999)].into_iter().for_each(|keysound| {
                assert_eq!(bank.hit_sound(keysound, true), HitSound::Synth);
                let expected = match (loaded, keysound) {
                    (false, _) => HitSound::Synth,
                    (true, Some(1)) => HitSound::Sample(1),
                    _ => HitSound::Silent,
                };
                assert_eq!(bank.hit_sound(keysound, false), expected);
            });
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn sustained_sample() -> DecodedSample {
        DecodedSample::new(1, 44_100, Arc::new(vec![0.5; 44_100]))
    }

    #[test]
    fn sequential_samples_reclaim_finished_playback_handles() {
        let (mixer, mut output) = rodio::mixer::mixer(rodio::nz!(2), rodio::nz!(44_100));
        let sample = DecodedSample::new(2, 44_100, Arc::new(vec![0.5; 2]));
        let data = SampleData {
            samples: (0..256).map(|id| (id, sample.clone())).collect(),
            ..SampleData::default()
        };
        let bank = SampleBank::with_output(Arc::new(data), None, Some(master::master_bus(&mixer)));

        (0..256).for_each(|id| {
            assert!(bank.start_sound(id, 1.0).is_some());
            assert_eq!(bank.playing.borrow().len(), 1, "sample {id}");
            let peak = output.by_ref().take(4096).fold(0.0_f32, f32::max);
            assert_eq!(peak, 0.5, "sample {id}");
            assert_eq!(output.next(), Some(0.0));
        });
    }

    #[test]
    fn starting_a_live_batch_does_not_rescan_every_handle_per_voice() {
        let mut bank = SampleBank::silent();
        let sample = sustained_sample();
        let voice_count = 512u32;
        (0..voice_count).for_each(|id| {
            Arc::make_mut(&mut bank.data)
                .samples
                .insert(id, sample.clone());
        });
        voice::LIVENESS_CHECKS.with(|count| count.set(0));
        let voices: Vec<_> = (0..voice_count)
            .map(|id| bank.start_voice(id, 1.0).unwrap())
            .collect();
        let checks = voice::LIVENESS_CHECKS.with(|count| count.get());
        assert_eq!(bank.playing.borrow().len(), voice_count as usize);
        assert!(
            checks <= voice_count as usize * SampleBank::CLEANUP_BATCH,
            "expected at most {} liveness checks for {voice_count} voices, got {checks}",
            voice_count as usize * SampleBank::CLEANUP_BATCH
        );
        assert_eq!(voices.len(), voice_count as usize);
    }

    #[test]
    fn replaying_same_id_stops_previous_sink_and_restarts_sample() {
        let mut bank = SampleBank::silent();
        let sample = sustained_sample();
        Arc::make_mut(&mut bank.data).samples.insert(1, sample);
        let mut first = bank.start_voice(1, 1.0).unwrap();
        assert_eq!(first.next(), Some(0.5));

        let mut second = bank.start_voice(1, 0.5).unwrap();

        assert_eq!(first.next(), None);
        assert_eq!(second.next(), Some(0.25));
        assert_eq!(bank.playing.borrow().len(), 1);
    }

    #[test]
    fn retriggering_a_live_sample_keeps_one_cleanup_queue_entry() {
        let mut bank = SampleBank::silent();
        Arc::make_mut(&mut bank.data)
            .samples
            .insert(1, sustained_sample());

        let mut previous = bank.start_voice(1, 1.0).unwrap();
        for _ in 0..10_000 {
            let current = bank.start_voice(1, 1.0).unwrap();
            assert_eq!(
                previous.next(),
                None,
                "retriggering should stop the previous voice for the id"
            );
            assert!(
                bank.cleanup_queue.borrow().len() <= 1,
                "cleanup queue should keep at most one entry for a retriggered id, got {:?}",
                bank.cleanup_queue.borrow()
            );
            previous = current;
        }
        assert_eq!(bank.playing.borrow().len(), 1);

        Arc::make_mut(&mut bank.data)
            .samples
            .insert(2, DecodedSample::new(1, 44_100, Arc::new(vec![0.5])));
        drop(bank.start_voice(2, 1.0).unwrap());
        assert!(bank.playing.borrow().contains_key(&2));

        previous = bank.start_voice(1, 1.0).unwrap();
        assert!(
            !bank.playing.borrow().contains_key(&2),
            "finished handles should still be reclaimed"
        );
        assert_eq!(bank.playing.borrow().len(), 1);
        let _ = previous.next();
    }

    #[test]
    fn different_ids_keep_playing_even_when_they_share_sample_data() {
        let mut bank = SampleBank::silent();
        let sample = sustained_sample();
        Arc::make_mut(&mut bank.data)
            .samples
            .insert(1, sample.clone());
        Arc::make_mut(&mut bank.data).samples.insert(2, sample);
        let mut first = bank.start_voice(1, 1.0).unwrap();
        let mut second = bank.start_voice(2, 1.0).unwrap();

        assert_eq!(first.next(), Some(0.5));
        assert_eq!(second.next(), Some(0.5));
        assert_eq!(bank.playing.borrow().len(), 2);
    }

    #[test]
    fn silent_bank_is_disabled() {
        let bank = SampleBank::silent();
        assert!(!bank.enabled);
    }

    #[test]
    fn silent_bank_play_is_a_noop_and_does_not_panic() {
        let bank = SampleBank::silent();
        bank.play(1);
        bank.play(999);
    }

    #[test]
    fn silent_bank_play_synth_is_a_noop_and_does_not_panic() {
        let bank = SampleBank::silent();
        bank.play_synth(440.0, 60);
    }

    #[test]
    fn silent_bank_play_hit_is_a_noop_across_lanes() {
        let bank = SampleBank::silent();
        for lane in 0..7 {
            bank.play_hit(lane, Some(1), true);
            bank.play_hit(lane, None, true);
            bank.play_hit(lane, None, false);
        }
    }

    #[test]
    fn synth_ping_produces_expected_sample_count() {
        let sr = 44_100;
        let dur = 100u32;
        let samples = synth_ping(440.0, dur, sr);
        let expected = (sr * dur / 1000) as usize;
        assert_eq!(samples.len(), expected);
    }

    #[test]
    fn synth_ping_starts_near_zero_and_decays_below_a_hundredth() {
        let sr = 44_100;
        let samples = synth_ping(440.0, 200, sr);
        assert_eq!(samples.len(), (sr * 200 / 1000) as usize);
        assert!(samples[0].abs() < 0.5);
        let tail = samples.last().copied().unwrap().abs();
        assert!(
            tail < 0.05,
            "expected the tail of the exponential decay to be well below the head; got {}",
            tail
        );
    }

    #[test]
    fn synth_ping_stays_within_the_headroom() {
        let samples = synth_ping(440.0, 100, 44_100);
        for s in samples {
            assert!(
                s.abs() < 1.0,
                "synth_ping should stay in [-1, 1); got {}",
                s
            );
        }
    }

    #[test]
    fn synth_ping_zero_duration_is_empty() {
        assert!(synth_ping(440.0, 0, 44_100).is_empty());
    }

    #[test]
    fn lane_pitches_span_seven_lanes() {
        assert_eq!(LANE_PITCHES.len(), 7);
        for pair in LANE_PITCHES.windows(2) {
            assert!(pair[1] > pair[0], "lane pitches should climb monotonically");
        }
    }

    #[test]
    fn duplicate_paths_decode_once_and_share_pcm_across_all_ids() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let paths: HashMap<_, _> = (1..=10)
            .map(|id| (id, PathBuf::from("sample.wav")))
            .collect();
        let calls = AtomicUsize::new(0);
        let (samples, failures) = decode_all_with(&paths, |path| {
            assert_eq!(path, Path::new("sample.wav"));
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(DecodedSample::new(2, 44_100, Arc::new(vec![0.25, -0.25])))
        });

        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(failures, 0);
        assert_eq!(samples.len(), 10);
        (1..=10).for_each(|id| {
            let sample = &samples[&id];
            assert!(Arc::ptr_eq(&sample.data, &samples[&1].data));
            let source = sample_source(sample, None);
            assert_eq!(source.channels().get(), 2);
            assert_eq!(source.sample_rate().get(), 44_100);
            assert_eq!(source.collect::<Vec<_>>(), vec![0.25, -0.25]);
        });
    }

    #[test]
    fn aliases_share_decoded_pcm_and_play_with_independent_gains_and_pan() {
        let path = std::env::temp_dir().join(format!("tapline-aliases-{}.wav", std::process::id()));
        let mut wav = silence_wav(2);
        wav[44..46].copy_from_slice(&16384i16.to_le_bytes());
        wav[46..48].copy_from_slice(&(-8192i16).to_le_bytes());
        std::fs::write(&path, wav).unwrap();
        let paths = (1..=64).map(|id| (id, path.clone())).collect();
        let settings = (1..=64)
            .map(|id| {
                let pan = if id % 2 == 0 { 10000 } else { -10000 };
                (
                    id,
                    crate::sample_settings::SampleSettings {
                        pan,
                        volume: Some(id),
                        ..Default::default()
                    },
                )
            })
            .collect();

        let bank = SampleBank::with_settings(&paths, &settings);
        std::fs::remove_file(path).unwrap();
        assert_eq!(bank.sample_count(), 64);
        assert_eq!(bank.decode_failures, 0);
        let shared_pcm = &bank.data.samples[&1].data;
        assert_eq!(shared_pcm.as_slice(), [0.5, -0.25]);
        (1..=64).for_each(|id| {
            assert!(Arc::ptr_eq(&bank.data.samples[&id].data, shared_pcm));
            let gain = id as f32 / 100.0 * 0.5;
            let expected = if id % 2 == 0 {
                [0.0, 0.5 * gain, 0.0, -0.25 * gain]
            } else {
                [0.5 * gain, 0.0, -0.25 * gain, 0.0]
            };
            let source = bank.sample_with_gain(id, 0.5).unwrap();
            assert_eq!(source.channels().get(), 2);
            assert_eq!(source.collect::<Vec<_>>(), expected);
        });
    }

    #[test]
    fn duplicate_failures_are_counted_per_id_and_other_paths_still_load() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let paths = HashMap::from([
            (1, PathBuf::from("missing.wav")),
            (2, PathBuf::from("missing.wav")),
            (3, PathBuf::from("valid.wav")),
        ]);
        let calls = AtomicUsize::new(0);
        let (samples, failures) = decode_all_with(&paths, |path| {
            calls.fetch_add(1, Ordering::Relaxed);
            anyhow::ensure!(path == Path::new("valid.wav"), "missing sample");
            Ok(DecodedSample::new(1, 44_100, Arc::new(vec![0.5])))
        });

        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(failures, 2);
        assert_eq!(samples.len(), 1);
        assert_eq!(*samples[&3].data, vec![0.5]);
    }

    #[test]
    fn decode_reports_error_for_missing_file() {
        let missing = PathBuf::from("/nonexistent-tapline-audio-test-xyz.wav");
        assert!(decode(&missing).is_err());
    }

    fn silence_wav(sample_count: u32) -> Vec<u8> {
        let mut wav = b"RIFF".to_vec();
        let data_size = sample_count * 2; // 16-bit mono => 2 bytes per decoded sample
        wav.extend((36 + data_size).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes()); // PCM
        wav.extend(1u16.to_le_bytes()); // mono
        wav.extend(8000u32.to_le_bytes()); // sample rate
        wav.extend(16000u32.to_le_bytes()); // byte rate
        wav.extend(2u16.to_le_bytes()); // block align
        wav.extend(16u16.to_le_bytes()); // bits per sample
        wav.extend(b"data");
        wav.extend(data_size.to_le_bytes());
        wav.resize(44 + data_size as usize, 0);
        wav
    }

    #[test]
    fn pcm_decoding_preserves_normalized_float_amplitudes() {
        let path = std::env::temp_dir().join(format!("tapline-pcm-{}.wav", std::process::id()));
        let mut wav = silence_wav(5);
        let pcm = [i16::MIN, -16384, 0, 16384, i16::MAX];
        wav[44..].copy_from_slice(
            &pcm.into_iter()
                .flat_map(i16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        std::fs::write(&path, wav).unwrap();
        let decoded = decode(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!((decoded.channels, decoded.sample_rate), (1, 8000));
        assert_eq!(*decoded.data, vec![-1.0, -0.5, 0.0, 0.5, 32767.0 / 32768.0]);
    }

    #[test]
    fn decode_capped_rejects_audio_past_the_limit_but_allows_audio_within_it() {
        let dir =
            std::env::temp_dir().join(format!("tapline-decode-capped-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let within_limit = dir.join("within.wav");
        let past_limit = dir.join("past.wav");
        std::fs::write(&within_limit, silence_wav(1_000)).unwrap();
        std::fs::write(&past_limit, silence_wav(1_001)).unwrap();

        assert_eq!(
            decode_capped(&within_limit, 1_000).unwrap().data.len(),
            1_000
        );
        assert!(decode_capped(&past_limit, 1_000).is_err());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn chart_loading_treats_an_oversized_sample_as_a_decode_failure_and_still_loads_the_rest() {
        let dir =
            std::env::temp_dir().join(format!("tapline-decode-cap-chart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let huge = dir.join("huge.wav");
        let normal = dir.join("normal.wav");
        std::fs::write(&huge, silence_wav(2_000)).unwrap();
        std::fs::write(&normal, silence_wav(500)).unwrap();
        let paths = HashMap::from([(1, huge), (2, normal)]);

        let max_samples = 1_000usize;
        let (samples, failures) = decode_all_with(&paths, |path| decode_capped(path, max_samples));

        assert_eq!(failures, 1);
        assert!(!samples.contains_key(&1));
        assert_eq!(samples[&2].data.len(), 500);

        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(not(unix))]
fn silence_stderr<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    f()
}

#[cfg(test)]
pub(crate) mod allocation_tests;
