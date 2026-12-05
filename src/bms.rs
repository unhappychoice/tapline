mod bga_extensions;
use crate::assets::AssetIndex;
use crate::chart::{
    BgaEvent, BgaLayer, BgmEvent, Chart, ExRankEvent, InvisibleNote, Lane, LnMode, Mine, Modifier,
    Note, ScrollEvent, TextEvent, VolumeEvent, VolumeTarget,
};
use anyhow::{ensure, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const AUDIO_EXTENSIONS: &[&str] = &["wav", "ogg", "mp3", "flac"];
// A power of two bounds the hit and visibility tree sizes after rounding.
const MAX_NOTE_SLOTS: usize = 1 << 18;

#[derive(Debug, Clone)]
pub struct ChartMeta {
    pub path: PathBuf,
    /// Reuse this seed when loading the selected chart.
    pub random_seed: u64,
    pub title: String,
    pub subtitle: String,
    pub artist: String,
    pub subartist: String,
    pub genre: String,
    pub preview: Option<PathBuf>,
    pub banner: String,
    pub comment: String,
    pub bpm: f64,
    pub playlevel: Option<u32>,
    pub difficulty: Option<u8>,
    pub lane_count: usize,
}

pub fn read_meta(path: &Path) -> Result<ChartMeta> {
    read_meta_with_seed(path, random_seed())
}

/// Read metadata using an explicit seed instead of the environment override.
pub fn read_meta_with_seed(path: &Path, seed: u64) -> Result<ChartMeta> {
    read_meta_bytes(path, &crate::chart_file::read(path)?, seed)
}

pub(crate) fn read_meta_bytes(path: &Path, bytes: &[u8], seed: u64) -> Result<ChartMeta> {
    let (mut meta, preview, _) = parse_meta(path, bytes, seed)?;
    meta.preview = resolve_preview(path, preview.as_deref());
    Ok(meta)
}

pub(crate) fn parse_meta(
    path: &Path,
    bytes: &[u8],
    seed: u64,
) -> Result<(ChartMeta, Option<String>, bool)> {
    #[cfg(test)]
    crate::select::count_metadata_parse();
    let ParsedSource {
        headers: mut pass,
        channels: raw,
        draws_random,
    } = parse_source(path, bytes, seed)?;
    let timeline = build_timeline(&raw, &pass, 0.0)?;
    let acc = collect_lane_occupancy(&raw, &pass, if is_pms(path) { PMS_LANES } else { P1_LANES });
    let p2_acc = if is_pms(path) {
        SideOccupancy::default()
    } else {
        collect_lane_occupancy(&raw, &pass, P2_LANES)
    };
    let mode = detect_mode(path, pass.player, &acc, &p2_acc);
    let p1_lane_count = mode.side_lane_count(&acc);
    let p2_lane_count = mode.double_play.then(|| mode.side_lane_count(&p2_acc));
    resolve_switch_lanes(&mut pass, p1_lane_count, p2_lane_count, is_pms(path));
    validated_scroll(&raw, &pass, &timeline)?;
    let meta = ChartMeta {
        preview: None,
        path: path.to_path_buf(),
        random_seed: seed,
        title: pass.title,
        subtitle: pass.subtitle,
        artist: pass.artist,
        subartist: pass.subartist,
        genre: pass.genre,
        banner: pass.banner,
        comment: pass.comment,
        bpm: pass.bpm,
        playlevel: pass.playlevel.map(u32::from),
        difficulty: pass.difficulty,
        lane_count: mode.playable_lane_count(&acc, &p2_acc),
    };
    Ok((meta, pass.preview, draws_random))
}

pub(crate) fn resolve_preview(path: &Path, preview: Option<&str>) -> Option<PathBuf> {
    let name = preview.filter(|name| !name.is_empty())?;
    let assets = AssetIndex::new(path.parent().unwrap_or(Path::new(".")));
    resolve_indexed_preview(&assets, name)
}

pub(crate) fn resolve_indexed_preview(assets: &AssetIndex, name: &str) -> Option<PathBuf> {
    assets.resolve_path(name, AUDIO_EXTENSIONS)
}

pub fn load(path: &Path, lead_in_ms: f64) -> Result<Chart> {
    load_with_seed(path, lead_in_ms, random_seed())
}

/// Load the same control-flow branches used by metadata with this seed.
pub fn load_with_seed(path: &Path, lead_in_ms: f64, seed: u64) -> Result<Chart> {
    load_bytes(path, &crate::chart_file::read(path)?, lead_in_ms, seed)
}

pub(crate) fn load_bytes(path: &Path, bytes: &[u8], lead_in_ms: f64, seed: u64) -> Result<Chart> {
    let ParsedSource {
        headers, channels, ..
    } = parse_source(path, bytes, seed)?;
    let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    build_chart(headers, channels, dir, path, lead_in_ms)
}

struct ParsedSource {
    headers: HeaderPass,
    channels: Vec<(u32, String, String)>,
    draws_random: bool,
}

fn parse_source(path: &Path, bytes: &[u8], seed: u64) -> Result<ParsedSource> {
    let (text, draws_random) = resolve_branches(&decode_text(bytes), seed);
    let mut headers = HeaderPass::for_text(&text);
    let mut channels = Vec::new();
    for line in header_lines(&text) {
        match parse_channel_line(line) {
            Some(parsed) => channels.push(parsed),
            None => headers.absorb(line)?,
        }
    }
    check_note_slot_budget(&channels, is_pms(path))?;
    Ok(ParsedSource {
        headers,
        channels,
        draws_random,
    })
}

fn check_note_slot_budget(channels: &[(u32, String, String)], pms: bool) -> Result<()> {
    let mut slots = 0;
    for (_, _, data) in channels.iter().filter(|(_, channel, _)| {
        if pms {
            is_side_channel(channel, PMS_LANES)
        } else {
            is_side_channel(channel, P1_LANES) || is_side_channel(channel, P2_LANES)
        }
    }) {
        // Empty and duplicate slots also occupy space in decoded rows.
        slots += data.len() / 2;
        ensure!(
            slots <= MAX_NOTE_SLOTS,
            "BMS chart exceeds the note slot budget of {MAX_NOTE_SLOTS} slots"
        );
    }
    Ok(())
}

fn is_pms(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pms"))
}

#[derive(Default)]
struct ChartAcc {
    occupancy: SideOccupancy,
    notes: Vec<Note>,
    invisible_notes: Vec<InvisibleNote>,
    mines: Vec<Mine>,
    bgm: Vec<BgmEvent>,
}

#[derive(Copy, Clone)]
struct LaneMap {
    normal: fn(&str) -> Option<usize>,
    invisible: fn(&str) -> Option<usize>,
    long: fn(&str) -> Option<usize>,
    mine: fn(&str) -> Option<usize>,
}

const P1_LANES: LaneMap = LaneMap {
    normal: channel_to_lane,
    invisible: |ch| {
        ch.strip_prefix('3')
            .and_then(|suffix| channel_to_lane(&format!("1{suffix}")))
    },
    long: long_channel_to_lane,
    mine: mine_channel_to_lane,
};

const P2_LANES: LaneMap = LaneMap {
    normal: p2_channel_to_lane,
    invisible: |ch| {
        ch.strip_prefix('4')
            .and_then(|suffix| p2_channel_to_lane(&format!("2{suffix}")))
    },
    long: p2_long_channel_to_lane,
    mine: p2_mine_channel_to_lane,
};

const PMS_LANES: LaneMap = LaneMap {
    normal: |ch| pms_channel_to_lane(ch, "1", "2"),
    invisible: |ch| pms_channel_to_lane(ch, "3", "4"),
    long: |ch| pms_channel_to_lane(ch, "5", "6"),
    mine: |ch| pms_channel_to_lane(ch, "D", "E"),
};

/// Shared digit->lane correspondence for P1/P2 normal, long, and mine channels.
fn suffix_to_lane(suffix: &str) -> Option<usize> {
    match suffix {
        "1" => Some(0),
        "2" => Some(1),
        "3" => Some(2),
        "4" => Some(3),
        "5" => Some(4),
        "6" => Some(7),
        "7" => None, // Free zone / pedal is not a playable lane.
        "8" => Some(5),
        "9" => Some(6),
        _ => None,
    }
}

fn pms_channel_to_lane(ch: &str, left: &str, right: &str) -> Option<usize> {
    match (ch.strip_prefix(left), ch.strip_prefix(right)) {
        (Some("1"), _) => Some(0),
        (Some("2"), _) => Some(1),
        (Some("3"), _) => Some(2),
        (Some("4"), _) => Some(3),
        (Some("5"), _) => Some(4),
        (_, Some("2")) => Some(5),
        (_, Some("3")) => Some(6),
        (_, Some("4")) => Some(7),
        (_, Some("5")) => Some(8),
        _ => None,
    }
}

fn build_chart(
    mut pass: HeaderPass,
    raw: Vec<(u32, String, String)>,
    dir: PathBuf,
    path: &Path,
    lead_in_ms: f64,
) -> Result<Chart> {
    let assets = AssetIndex::new(&dir);
    let wav_paths = resolve_wavs(&assets, &pass.wav_defs)
        .into_iter()
        .map(|(id, path)| (id, path.into()))
        .collect();
    let (timeline, acc, p2_acc) = collect_chart_sides(&raw, &pass, lead_in_ms, true, is_pms(path))?;
    let mut bga = collect_bga_events(&raw, &timeline, pass.base);
    let text_events = collect_text_events(&raw, &timeline, &pass.text_defs, pass.base);
    let exrank_events = collect_exrank_events(&raw, &timeline, &pass.exrank_defs, pass.base);
    let bmp_paths = resolve_bmp_paths(&assets, &pass.bmp_defs);
    let mode = detect_mode(path, pass.player, &acc.occupancy, &p2_acc.occupancy);
    let lane_count = mode.playable_lane_count(&acc.occupancy, &p2_acc.occupancy);
    let p1_lane_count = mode.side_lane_count(&acc.occupancy);
    let p2_lane_count = mode.side_lane_count(&p2_acc.occupancy);
    let lanes = Lane::sides(
        p1_lane_count,
        mode.double_play.then_some(p2_lane_count),
        mode.keys_per_side != 9 && acc.occupancy.lanes.0.contains(&7),
        mode.keys_per_side != 9 && p2_acc.occupancy.lanes.0.contains(&7),
    );
    resolve_switch_lanes(
        &mut pass,
        p1_lane_count,
        mode.double_play.then_some(p2_lane_count),
        is_pms(path),
    );
    let (scroll, duration_ms) = validated_scroll(&raw, &pass, &timeline)?;
    let speed = collect_scroll_events(&raw, &timeline, "SP", &pass.speed_defs, pass.base);
    let mut notes = acc.notes;
    let mut invisible_notes = acc.invisible_notes;
    let mut mines = acc.mines;
    let mut bgm = acc.bgm;
    let mut p2_notes = p2_acc.notes;
    let mut p2_invisible_notes = p2_acc.invisible_notes;
    let mut p2_mines = p2_acc.mines;
    notes.retain(|n| n.lane < p1_lane_count || n.lane == 7);
    mines.retain(|n| n.lane < p1_lane_count || n.lane == 7);
    p2_notes.retain(|n| n.lane < p2_lane_count || n.lane == 7);
    p2_mines.retain(|n| n.lane < p2_lane_count || n.lane == 7);
    invisible_notes.retain(|n| n.lane < p1_lane_count || n.lane == 7);
    p2_invisible_notes.retain(|n| n.lane < p2_lane_count || n.lane == 7);
    compact_invisible_scratch(&mut invisible_notes, p1_lane_count);
    compact_invisible_scratch(&mut p2_invisible_notes, p2_lane_count);
    // Scratch is collected as lane 7, then compacted after the five keys in 6K.
    compact_scratch(&mut notes, &mut mines, p1_lane_count);
    compact_scratch(&mut p2_notes, &mut p2_mines, p2_lane_count);
    if lane_count > p1_lane_count {
        invisible_notes.extend(p2_invisible_notes.drain(..).map(|mut n| {
            n.lane += p1_lane_count;
            n
        }));
        notes.extend(p2_notes.drain(..).map(|mut n| {
            n.lane += p1_lane_count;
            n
        }));
        mines.extend(p2_mines.drain(..).map(|mut m| {
            m.lane += p1_lane_count;
            m
        }));
    }
    invisible_notes.sort_by(|a, b| a.time_ms.total_cmp(&b.time_ms));
    notes.sort_by(|a, b| a.time_ms.partial_cmp(&b.time_ms).unwrap());
    mines.sort_by(|a, b| a.time_ms.partial_cmp(&b.time_ms).unwrap());
    bgm.sort_by(|a, b| a.time_ms.partial_cmp(&b.time_ms).unwrap());
    bga.sort_by(|a, b| a.time_ms.partial_cmp(&b.time_ms).unwrap());
    let mut chart = Chart {
        title: pass.title,
        subtitle: pass.subtitle,
        artist: pass.artist,
        subartist: pass.subartist,
        genre: pass.genre,
        stagefile: pass.stagefile,
        banner: pass.banner,
        backbmp: pass.backbmp,
        comment: pass.comment,
        asset_dir: dir.clone(),
        maker: pass.maker,
        bpm: pass.bpm,
        playlevel: pass.playlevel.map(u32::from),
        difficulty: pass.difficulty,
        rank: pass.rank,
        def_exrank: pass.def_exrank,
        exrank_defs: pass.exrank_defs,
        exrank_events,
        total: pass.total,
        gauge_recovery_multiplier: 1.0,
        vol_wav: pass.vol_wav,
        ln_mode: pass.ln_mode,
        volume_events: collect_volume_events(&raw, &timeline),
        notes,
        mines,
        invisible_notes,
        bgm,
        object_id_base: pass.base,
        bga,
        bga_extensions: bga_extensions::collect(pass.bga_extensions, &raw, &timeline, pass.base),
        text_events,
        bmp_paths,
        scroll,
        speed,
        lead_in_ms,
        duration_ms,
        trailing_stop_completion_ms: None,
        lane_count,
        keys: Lane::bindings(&lanes),
        lanes,
        modifier: Modifier::Off,
        wav_paths,
        wav_fallbacks: HashMap::new(),
        sample_settings: pass.sample_settings,
        sample_slices: HashMap::new(),
        sound_layers: HashMap::new(),
    };
    let last_event_ms = chart
        .notes
        .iter()
        .map(|note| note.end_ms.unwrap_or(note.time_ms))
        .chain(chart.mines.iter().map(|mine| mine.time_ms))
        .chain(chart.invisible_notes.iter().map(|note| note.time_ms))
        .chain(chart.bgm.iter().map(|event| event.time_ms))
        .chain(chart.last_visual_event_ms())
        .fold(f64::NEG_INFINITY, f64::max);
    chart.trailing_stop_completion_ms = timeline
        .has_stop_after(last_event_ms)
        .then_some(duration_ms);
    Ok(chart)
}

fn resolve_switch_lanes(
    pass: &mut HeaderPass,
    p1_lane_count: usize,
    p2_lane_count: Option<usize>,
    pms: bool,
) {
    pass.bga_extensions
        .switches
        .values_mut()
        .for_each(|switch| {
            switch.lane = bga_switch_lane(&switch.channel, p1_lane_count, p2_lane_count, pms);
        });
}

fn validated_scroll(
    raw: &[(u32, String, String)],
    pass: &HeaderPass,
    timeline: &Timeline,
) -> Result<(Vec<ScrollEvent>, f64)> {
    let scroll = collect_scroll_events(raw, timeline, "SC", &pass.scroll_defs, pass.base);
    let max_measure = raw
        .iter()
        .filter(|(_, channel, data)| {
            channel != "A5"
                || parse_slots(data, pass.base)
                    .into_iter()
                    .any(|id| id != 0 && pass.bga_extensions.has_playable_switch(id))
        })
        .map(|(measure, _, _)| *measure)
        .chain(pass.stp_events.iter().map(|event| event.measure))
        .max()
        .unwrap_or(0);
    let duration_ms = timeline.end_time(max_measure) + 2500.0;
    ensure!(duration_ms.is_finite(), "BMS duration must be finite");
    ensure!(
        crate::scroll::coordinates_are_finite(&scroll, duration_ms),
        "BMS scroll rate change overflows to a non-finite position"
    );
    Ok((scroll, duration_ms))
}

fn collect_chart_sides(
    raw: &[(u32, String, String)],
    pass: &HeaderPass,
    lead_in_ms: f64,
    collect_bgm: bool,
    pms: bool,
) -> Result<(Timeline, ChartAcc, ChartAcc)> {
    let timeline = build_timeline(raw, pass, lead_in_ms)?;
    let lanes = if pms { PMS_LANES } else { P1_LANES };
    let acc = accumulate_side(raw, &timeline, lanes, collect_bgm, pass);
    let p2_acc = if pms {
        ChartAcc::default()
    } else {
        accumulate_side(raw, &timeline, P2_LANES, false, pass)
    };
    Ok((timeline, acc, p2_acc))
}

#[derive(Default)]
struct SideOccupancy {
    lanes: LaneSet,
    playable: bool,
}

fn build_timeline(
    raw: &[(u32, String, String)],
    pass: &HeaderPass,
    lead_in_ms: f64,
) -> Result<Timeline> {
    let max_measure = raw
        .iter()
        .map(|(m, _, _)| *m)
        .chain(pass.stp_events.iter().map(|event| event.measure))
        .max()
        .unwrap_or(0);
    let scales = collect_measure_scales(raw);
    let events = collect_timing_events(
        raw,
        &pass.bpm_defs,
        &pass.stop_defs,
        &pass.stp_events,
        pass.base,
    );
    Timeline::build(lead_in_ms, pass.bpm, &scales, &events, max_measure)
}

fn is_side_channel(ch: &str, lanes: LaneMap) -> bool {
    (lanes.normal)(ch).is_some()
        || (lanes.long)(ch).is_some()
        || (lanes.invisible)(ch).is_some()
        || (lanes.mine)(ch).is_some()
}

fn collect_lane_occupancy(
    raw: &[(u32, String, String)],
    pass: &HeaderPass,
    lanes: LaneMap,
) -> SideOccupancy {
    let note_lines = raw.iter().filter(|(_, ch, _)| is_side_channel(ch, lanes));
    let merged = merge_note_lines(note_lines, lanes, pass);
    let mut occupancy = SideOccupancy::default();
    let mut long_counts = HashMap::<usize, usize>::new();
    for (_, ch, slots) in &merged {
        let mine = (lanes.mine)(ch);
        let count = slots.iter().filter(|slot| **slot != 0).count();
        if let Some(lane) = (lanes.long)(ch) {
            *long_counts.entry(lane).or_default() += count;
        } else if count > 0 {
            let playable = (lanes.normal)(ch).or(mine);
            if let Some(lane) = playable.or_else(|| (lanes.invisible)(ch)) {
                occupancy.lanes.observe_lane(lane);
                occupancy.playable |= playable.is_some();
            }
        }
    }
    for (lane, count) in long_counts {
        if long_lane_is_populated(count, pass.lntype) {
            occupancy.lanes.observe_lane(lane);
            occupancy.playable = true;
        }
    }
    occupancy
}

fn long_lane_is_populated(endpoint_count: usize, lntype: u8) -> bool {
    endpoint_count >= if lntype == 2 { 1 } else { 2 }
}

#[derive(Debug, PartialEq, Eq)]
struct BmsMode {
    keys_per_side: usize,
    double_play: bool,
    reserve_seven: bool,
    declared_sides: bool,
}

impl BmsMode {
    fn side_lane_count(&self, acc: &SideOccupancy) -> usize {
        match self.keys_per_side {
            9 => 9,
            _ if self.reserve_seven => 7 + usize::from(acc.lanes.0.contains(&7)),
            _ if self.declared_sides => acc.lanes.count().max(5),
            _ => acc.lanes.count(),
        }
    }

    fn playable_lane_count(&self, acc: &SideOccupancy, p2_acc: &SideOccupancy) -> usize {
        let p1 = self.side_lane_count(acc);
        let p2 = self.side_lane_count(p2_acc);
        if self.double_play {
            p1 + p2
        } else {
            p1
        }
    }
}

fn detect_mode(
    path: &Path,
    player: Option<u8>,
    acc: &SideOccupancy,
    p2_acc: &SideOccupancy,
) -> BmsMode {
    let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    if extension.eq_ignore_ascii_case("pms") {
        return BmsMode {
            keys_per_side: 9,
            double_play: false,
            reserve_seven: false,
            declared_sides: false,
        };
    }
    let extended = extension.eq_ignore_ascii_case("bme")
        || acc.lanes.0.iter().any(|lane| matches!(lane, 5 | 6))
        || (matches!(player, Some(2 | 3))
            && p2_acc.lanes.0.iter().any(|lane| matches!(lane, 5 | 6)));
    let double_play = matches!(player, Some(2 | 3)) || p2_acc.playable;
    BmsMode {
        keys_per_side: if extended { 7 } else { 5 },
        double_play,
        reserve_seven: extension.eq_ignore_ascii_case("bme"),
        declared_sides: matches!(player, Some(2 | 3)),
    }
}

fn compact_invisible_scratch(notes: &mut [InvisibleNote], lane_count: usize) {
    if lane_count == 6 {
        notes
            .iter_mut()
            .filter(|n| n.lane == 7)
            .for_each(|n| n.lane = 5);
    }
}

fn compact_scratch(notes: &mut [Note], mines: &mut [Mine], lane_count: usize) {
    if lane_count == 6 {
        notes
            .iter_mut()
            .filter(|n| n.lane == 7)
            .for_each(|n| n.lane = 5);
        mines
            .iter_mut()
            .filter(|m| m.lane == 7)
            .for_each(|m| m.lane = 5);
    }
}

fn p2_channel_to_lane(ch: &str) -> Option<usize> {
    suffix_to_lane(ch.strip_prefix('2')?)
}

fn p2_long_channel_to_lane(ch: &str) -> Option<usize> {
    suffix_to_lane(ch.strip_prefix('6')?)
}

fn p2_mine_channel_to_lane(ch: &str) -> Option<usize> {
    suffix_to_lane(ch.strip_prefix('E')?)
}

#[cfg(test)]
thread_local! {
    static MATERIALIZATION_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DECODED_SLOTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn accumulate_side(
    raw: &[(u32, String, String)],
    timeline: &Timeline,
    lanes: LaneMap,
    collect_bgm: bool,
    pass: &HeaderPass,
) -> ChartAcc {
    #[cfg(test)]
    MATERIALIZATION_CALLS.with(|calls| calls.set(calls.get() + 1));
    let base = pass.base;
    let note_lines = raw.iter().filter(|(_, ch, _)| is_side_channel(ch, lanes));
    let merged = merge_note_lines(note_lines, lanes, pass);
    let merged = merged.as_slice();
    let mut acc = ChartAcc::default();
    for (measure, ch, slots) in merged {
        if let Some(lane) = (lanes.normal)(ch) {
            push_normal_slots(&mut acc, lane, *measure, slots, timeline);
        } else if let Some(lane) = (lanes.invisible)(ch) {
            slots
                .iter()
                .enumerate()
                .filter(|(_, slot)| **slot != 0)
                .for_each(|(i, slot)| {
                    acc.occupancy.lanes.observe_lane(lane);
                    acc.invisible_notes.push(InvisibleNote {
                        time_ms: timeline.time_at(*measure, i as f64 / slots.len() as f64),
                        lane,
                        keysound: *slot,
                    });
                });
        }
    }
    if collect_bgm {
        for (measure, ch, data) in raw {
            if ch == "01" {
                push_bgm_slots(&mut acc, *measure, data, timeline, base);
            }
        }
    }
    if let Some(lnobj) = pass.lnobj {
        promote_lnobj(&mut acc.notes, lnobj);
    }
    if pass.lntype == 2 {
        materialize_continuous_long_notes(&mut acc, merged, timeline, lanes.long);
    } else {
        materialize_long_notes_with(&mut acc, merged, timeline, lanes.long);
    }
    materialize_mines_with(&mut acc, merged, timeline, lanes.mine);
    acc
}

type DecodedNoteRow<'a> = (u32, &'a str, Vec<u32>);

fn merge_note_lines<'a>(
    raw: impl Iterator<Item = &'a (u32, String, String)>,
    lanes: LaneMap,
    pass: &HeaderPass,
) -> Vec<DecodedNoteRow<'a>> {
    let mut merged: Vec<_> = raw
        .map(|(measure, ch, data)| {
            let base = if (lanes.mine)(ch).is_some() {
                36
            } else {
                pass.base
            };
            (*measure, ch.as_str(), parse_slots(data, base))
        })
        .collect();
    let mut seen = HashSet::new();
    for (measure, ch, slots) in merged.iter_mut().rev() {
        if pass.lntype == 2 && (lanes.long)(ch).is_some() {
            continue;
        }
        let n = slots.len();
        for (i, slot) in slots.iter_mut().enumerate().filter(|(_, slot)| **slot != 0) {
            let divisor = greatest_common_divisor(i, n);
            let position = (*measure, *ch, i / divisor, n / divisor);
            if !seen.insert(position) {
                *slot = 0;
            }
        }
    }
    merged
}

fn greatest_common_divisor(a: usize, b: usize) -> usize {
    if b == 0 {
        a
    } else {
        greatest_common_divisor(b, a % b)
    }
}

fn push_normal_slots(
    acc: &mut ChartAcc,
    lane: usize,
    measure: u32,
    slots: &[u32],
    timeline: &Timeline,
) {
    let n = slots.len();
    if n == 0 {
        return;
    }
    for (i, slot) in slots.iter().enumerate() {
        if *slot == 0 {
            continue;
        }
        let t = timeline.time_at(measure, i as f64 / n as f64);
        acc.occupancy.lanes.observe_lane(lane);
        acc.occupancy.playable = true;
        acc.notes.push(Note {
            time_ms: t,
            lane,
            keysound: Some(*slot),
            end_ms: None,
        });
    }
}

fn push_bgm_slots(acc: &mut ChartAcc, measure: u32, data: &str, timeline: &Timeline, base: u32) {
    let slots = parse_slots(data, base);
    let n = slots.len();
    if n == 0 {
        return;
    }
    for (i, slot) in slots.iter().enumerate() {
        if *slot == 0 {
            continue;
        }
        let t = timeline.time_at(measure, i as f64 / n as f64);
        acc.bgm.push(BgmEvent {
            time_ms: t,
            keysound: *slot,
        });
    }
}

fn materialize_long_notes_with(
    acc: &mut ChartAcc,
    rows: &[DecodedNoteRow<'_>],
    timeline: &Timeline,
    lane_of: fn(&str) -> Option<usize>,
) {
    let mut per_lane: HashMap<usize, Vec<(f64, u32)>> = HashMap::new();
    for (measure, ch, slots) in rows {
        let Some(lane) = lane_of(ch) else {
            continue;
        };
        let n = slots.len();
        if n == 0 {
            continue;
        }
        for (i, slot) in slots.iter().enumerate() {
            if *slot == 0 {
                continue;
            }
            let t = timeline.time_at(*measure, i as f64 / n as f64);
            per_lane.entry(lane).or_default().push((t, *slot));
        }
    }
    for (lane, mut events) in per_lane {
        if !long_lane_is_populated(events.len(), 1) {
            continue;
        }
        events.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        for pair in events.chunks(2) {
            if pair.len() != 2 {
                continue;
            }
            let (start_ms, ks) = pair[0];
            let (end_ms, _) = pair[1];
            acc.occupancy.lanes.observe_lane(lane);
            acc.occupancy.playable = true;
            acc.notes.push(Note {
                time_ms: start_ms,
                lane,
                keysound: Some(ks),
                end_ms: Some(end_ms),
            });
        }
    }
}

fn materialize_continuous_long_notes(
    acc: &mut ChartAcc,
    rows: &[DecodedNoteRow<'_>],
    timeline: &Timeline,
    lane_of: fn(&str) -> Option<usize>,
) {
    let mut per_lane: HashMap<usize, Vec<(MeasurePosition, MeasurePosition, u32)>> = HashMap::new();
    // The stable sort keeps the last-defined slot first among equal starts.
    for (measure, ch, slots) in rows.iter().rev() {
        let Some(lane) = lane_of(ch) else {
            continue;
        };
        let n = slots.len();
        per_lane.entry(lane).or_default().extend(
            slots
                .iter()
                .enumerate()
                .filter(|(_, slot)| **slot != 0)
                .map(|(i, slot)| {
                    let start = MeasurePosition::from_subdivision(*measure, i, n);
                    let end = MeasurePosition::from_subdivision(*measure, i + 1, n);
                    (start, end, *slot)
                }),
        );
    }
    for (lane, mut spans) in per_lane {
        if !long_lane_is_populated(spans.len(), 2) {
            continue;
        }
        spans.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        let mut merged: Vec<(MeasurePosition, MeasurePosition, u32)> = Vec::new();
        for (start, end, keysound) in spans {
            if let Some(previous) = merged.last_mut().filter(|span| start <= span.1) {
                if end > previous.1 {
                    previous.1 = end;
                }
            } else {
                merged.push((start, end, keysound));
            }
        }
        for (start, end, keysound) in merged {
            acc.occupancy.lanes.observe_lane(lane);
            acc.occupancy.playable = true;
            acc.notes.push(Note {
                time_ms: timeline.time_at(start.measure, start.fraction),
                lane,
                keysound: Some(keysound),
                end_ms: Some(timeline.time_at(end.measure, end.fraction)),
            });
        }
    }
}

#[derive(Clone, Copy, PartialEq, PartialOrd)]
struct MeasurePosition {
    measure: u32,
    fraction: f64,
}

impl MeasurePosition {
    fn from_subdivision(measure: u32, index: usize, count: usize) -> Self {
        if index == count {
            Self {
                measure: measure + 1,
                fraction: 0.0,
            }
        } else {
            Self {
                measure,
                fraction: index as f64 / count as f64,
            }
        }
    }
}

fn materialize_mines_with(
    acc: &mut ChartAcc,
    rows: &[DecodedNoteRow<'_>],
    timeline: &Timeline,
    lane_of: fn(&str) -> Option<usize>,
) {
    for (measure, ch, slots) in rows {
        let Some(lane) = lane_of(ch) else {
            continue;
        };
        let n = slots.len();
        if n == 0 {
            continue;
        }
        for (i, slot) in slots.iter().enumerate() {
            if *slot == 0 {
                continue;
            }
            let t = timeline.time_at(*measure, i as f64 / n as f64);
            acc.occupancy.lanes.observe_lane(lane);
            acc.occupancy.playable = true;
            acc.mines.push(Mine {
                time_ms: t,
                lane,
                damage: *slot,
            });
        }
    }
}

fn bga_switch_lane(
    channel: &str,
    p1_lanes: usize,
    p2_lanes: Option<usize>,
    pms: bool,
) -> Option<usize> {
    if pms {
        return (PMS_LANES.normal)(channel);
    }
    let (lane, side_lanes, offset) = channel_to_lane(channel)
        .map(|lane| (lane, p1_lanes, 0))
        .or_else(|| Some((p2_channel_to_lane(channel)?, p2_lanes?, p1_lanes)))?;
    let scratch = matches!(side_lanes, 6 | 8);
    match lane {
        7 if scratch => Some(offset + side_lanes - 1),
        lane if lane < side_lanes - usize::from(scratch) => Some(offset + lane),
        _ => None,
    }
}

fn positive_percent(value: &str) -> Option<f64> {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| crate::game::JudgmentWindows::valid_percent(*v))
}

fn collect_exrank_events(
    raw: &[(u32, String, String)],
    timeline: &Timeline,
    defs: &HashMap<u32, f64>,
    base: u32,
) -> Vec<ExRankEvent> {
    let mut events: Vec<_> = raw
        .iter()
        .filter(|(_, ch, _)| ch == "A0")
        .flat_map(|(measure, _, data)| {
            let slots = parse_slots(data, base);
            let count = slots.len();
            slots.into_iter().enumerate().filter_map(move |(i, id)| {
                defs.get(&id).map(|percent| ExRankEvent {
                    time_ms: timeline.time_at(*measure, i as f64 / count as f64),
                    percent: *percent,
                })
            })
        })
        .collect();
    events.sort_by(|a, b| a.time_ms.total_cmp(&b.time_ms));
    events
}

fn bga_channel_to_layer(ch: &str) -> Option<BgaLayer> {
    match ch {
        "04" => Some(BgaLayer::Base),
        "06" => Some(BgaLayer::Poor),
        "07" => Some(BgaLayer::Overlay),
        "0A" => Some(BgaLayer::Overlay2),
        _ => None,
    }
}

fn collect_text_events(
    raw: &[(u32, String, String)],
    timeline: &Timeline,
    defs: &HashMap<u32, Arc<str>>,
    base: u32,
) -> Vec<TextEvent> {
    let mut events: Vec<_> = raw
        .iter()
        .filter(|(_, ch, _)| ch == "99")
        .flat_map(|(measure, _, data)| {
            let slots = parse_slots(data, base);
            let count = slots.len();
            slots.into_iter().enumerate().filter_map(move |(i, id)| {
                defs.get(&id).filter(|_| id != 0).map(|text| TextEvent {
                    time_ms: timeline.time_at(*measure, i as f64 / count as f64),
                    text: Arc::clone(text),
                })
            })
        })
        .collect();
    events.sort_by(|a, b| a.time_ms.total_cmp(&b.time_ms));
    events
}

fn collect_scroll_events(
    raw: &[(u32, String, String)],
    timeline: &Timeline,
    channel: &str,
    definitions: &HashMap<u32, f64>,
    base: u32,
) -> Vec<ScrollEvent> {
    let mut events: Vec<_> = raw
        .iter()
        .filter(|(_, ch, _)| ch == channel)
        .flat_map(|(measure, _, data)| {
            let slots = parse_slots(data, base);
            let count = slots.len();
            slots.into_iter().enumerate().filter_map(move |(i, id)| {
                definitions
                    .get(&id)
                    .filter(|_| id != 0)
                    .map(|&multiplier| ScrollEvent {
                        time_ms: timeline.time_at(*measure, i as f64 / count as f64),
                        multiplier,
                    })
            })
        })
        .collect();
    events.sort_by(|a, b| a.time_ms.total_cmp(&b.time_ms));
    events
}

fn collect_volume_events(raw: &[(u32, String, String)], timeline: &Timeline) -> Vec<VolumeEvent> {
    let mut events = Vec::new();
    for (measure, channel, data) in raw {
        let target = match channel.as_str() {
            "97" => VolumeTarget::Bgm,
            "98" => VolumeTarget::Key,
            _ => continue,
        };
        let slots = parse_slots_hex(data);
        events.extend(
            slots
                .iter()
                .enumerate()
                .filter(|(_, v)| **v != 0)
                .map(|(i, &volume)| VolumeEvent {
                    time_ms: timeline.time_at(*measure, i as f64 / slots.len() as f64),
                    target,
                    volume: volume as u8,
                }),
        );
    }
    events.sort_by(|a, b| a.time_ms.total_cmp(&b.time_ms));
    events
}

fn collect_bga_events(
    raw: &[(u32, String, String)],
    timeline: &Timeline,
    base: u32,
) -> Vec<BgaEvent> {
    let mut out: Vec<BgaEvent> = Vec::new();
    for (measure, ch, data) in raw {
        let Some(layer) = bga_channel_to_layer(ch) else {
            continue;
        };
        let slots = parse_slots(data, base);
        let n = slots.len();
        if n == 0 {
            continue;
        }
        for (i, slot) in slots.iter().enumerate() {
            if *slot == 0 {
                continue;
            }
            let t = timeline.time_at(*measure, i as f64 / n as f64);
            out.push(BgaEvent {
                time_ms: t,
                layer,
                bmp_id: *slot,
            });
        }
    }
    out
}

fn resolve_bmp_paths(assets: &AssetIndex, defs: &HashMap<u32, String>) -> HashMap<u32, PathBuf> {
    assets.resolve(defs, &["png", "bmp", "jpg", "jpeg", "gif", "mp4", "webm"])
}

fn mine_channel_to_lane(ch: &str) -> Option<usize> {
    suffix_to_lane(ch.strip_prefix('D')?)
}

fn long_channel_to_lane(ch: &str) -> Option<usize> {
    suffix_to_lane(ch.strip_prefix('5')?)
}

fn promote_lnobj(notes: &mut Vec<Note>, lnobj: u32) {
    let mut per_lane: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut indices: Vec<usize> = (0..notes.len()).collect();
    indices.sort_by(|&a, &b| notes[a].time_ms.partial_cmp(&notes[b].time_ms).unwrap());
    for i in indices {
        per_lane.entry(notes[i].lane).or_default().push(i);
    }
    let mut drop_set: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for lane_indices in per_lane.values() {
        let mut prev: Option<usize> = None;
        for &i in lane_indices {
            if notes[i].keysound == Some(lnobj) {
                drop_set.insert(i);
                if let Some(p) = prev.take() {
                    notes[p].end_ms = Some(notes[i].time_ms);
                }
            } else {
                prev = Some(i);
            }
        }
    }
    let mut idx = 0;
    notes.retain(|_| {
        let keep = !drop_set.contains(&idx);
        idx += 1;
        keep
    });
}

fn collect_measure_scales(raw: &[(u32, String, String)]) -> HashMap<u32, f64> {
    let mut out: HashMap<u32, f64> = HashMap::new();
    for (measure, ch, data) in raw {
        if ch != "02" {
            continue;
        }
        if let Ok(v) = data.trim().parse::<f64>() {
            // A sane BMS measure scales the standard 4/4 bar by roughly
            // 0.001..=100. Non-standard extensions abuse channel 02 to encode
            // BPM references as fat integers; those blow up the timeline into
            // hours of silence. Drop anything that clearly isn't a scale.
            if (0.001..=100.0).contains(&v) {
                out.insert(*measure, v);
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy)]
enum TimingEventKind {
    Bpm(f64),
    Stop(f64),
    StopMs(f64),
}

#[derive(Debug, Clone, Copy)]
struct TimingEvent {
    measure: u32,
    frac: f64,
    kind: TimingEventKind,
}

impl TimingEvent {
    fn sort_bucket(&self) -> u8 {
        match self.kind {
            TimingEventKind::Bpm(_) => 0,
            TimingEventKind::Stop(_) | TimingEventKind::StopMs(_) => 1,
        }
    }
}

fn collect_timing_events(
    raw: &[(u32, String, String)],
    bpm_defs: &HashMap<u32, f64>,
    stop_defs: &HashMap<u32, f64>,
    stp_events: &[TimingEvent],
    base: u32,
) -> Vec<TimingEvent> {
    type TimingResolver<'a> = Box<dyn Fn(u32) -> Option<TimingEventKind> + 'a>;
    let mut out = stp_events.to_vec();
    for (measure, ch, data) in raw {
        let (slots, resolve): (Vec<u32>, TimingResolver) = match ch.as_str() {
            "03" => (
                parse_slots_hex(data),
                Box::new(|v| Some(TimingEventKind::Bpm(v as f64))),
            ),
            "08" => (
                parse_slots(data, base),
                Box::new(|v| bpm_defs.get(&v).copied().map(TimingEventKind::Bpm)),
            ),
            "09" => (
                parse_slots(data, base),
                Box::new(|v| stop_defs.get(&v).copied().map(TimingEventKind::Stop)),
            ),
            _ => continue,
        };
        let n = slots.len();
        if n == 0 {
            continue;
        }
        for (i, slot) in slots.iter().enumerate() {
            if *slot == 0 {
                continue;
            }
            if let Some(kind) = resolve(*slot) {
                if kind_is_positive(&kind) {
                    out.push(TimingEvent {
                        measure: *measure,
                        frac: i as f64 / n as f64,
                        kind,
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| {
        a.measure
            .cmp(&b.measure)
            .then_with(|| {
                a.frac
                    .partial_cmp(&b.frac)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.sort_bucket().cmp(&b.sort_bucket()))
    });
    out
}

fn parse_stp(value: &str) -> Option<TimingEvent> {
    let mut fields = value.split_whitespace();
    let (measure, position) = fields.next()?.split_once('.')?;
    let valid_part = |part: &str| part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit());
    if !valid_part(measure) || !valid_part(position) {
        return None;
    }
    let ms = fields.next()?.parse::<f64>().ok()?;
    (fields.next().is_none() && ms.is_finite() && ms > 0.0).then_some(TimingEvent {
        measure: measure.parse().ok()?,
        frac: position.parse::<u32>().ok()? as f64 / 1000.0,
        kind: TimingEventKind::StopMs(ms),
    })
}

fn kind_is_positive(kind: &TimingEventKind) -> bool {
    match *kind {
        TimingEventKind::Bpm(v) | TimingEventKind::Stop(v) | TimingEventKind::StopMs(v) => v > 0.0,
    }
}

fn parse_slots_hex(data: &str) -> Vec<u32> {
    let bytes = data.as_bytes();
    let take = bytes.len() - (bytes.len() % 2);
    (0..take)
        .step_by(2)
        .map(|i| {
            std::str::from_utf8(&bytes[i..i + 2])
                .ok()
                .and_then(|s| u32::from_str_radix(s, 16).ok())
                .unwrap_or(0)
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
struct Segment {
    frac_start: f64,
    arrival_ms: f64,
    departure_ms: f64,
    bpm: f64,
}

struct MeasureSlice {
    beats: f64,
    segments: Vec<Segment>,
}

struct Timeline {
    measures: Vec<MeasureSlice>,
    tail_ms: f64,
    tail_bpm: f64,
    default_beats: f64,
}

impl Timeline {
    fn build(
        lead_in_ms: f64,
        default_bpm: f64,
        scales: &HashMap<u32, f64>,
        events: &[TimingEvent],
        max_measure: u32,
    ) -> Result<Self> {
        ensure!(lead_in_ms.is_finite(), "BMS lead-in must be finite");
        let n = (max_measure as usize).saturating_add(2);
        let mut measures: Vec<MeasureSlice> = Vec::with_capacity(n);
        let mut current_ms = lead_in_ms;
        let mut current_bpm = default_bpm;
        let mut ev_idx = 0;
        for m in 0..n {
            let beats = 4.0 * scales.get(&(m as u32)).copied().unwrap_or(1.0);
            let mut segments: Vec<Segment> = vec![Segment {
                frac_start: 0.0,
                arrival_ms: current_ms,
                departure_ms: current_ms,
                bpm: current_bpm,
            }];
            while ev_idx < events.len() && events[ev_idx].measure as usize == m {
                let ev = events[ev_idx];
                ev_idx += 1;
                let frac = ev.frac.clamp(0.0, 1.0);
                if frac >= 1.0 {
                    continue;
                }
                let last = *segments.last().unwrap();
                let ms_here =
                    last.departure_ms + (frac - last.frac_start) * beats * 60_000.0 / last.bpm;
                match ev.kind {
                    TimingEventKind::Bpm(new_bpm) => {
                        if (frac - last.frac_start).abs() < f64::EPSILON {
                            segments.last_mut().unwrap().bpm = new_bpm;
                        } else {
                            segments.push(Segment {
                                frac_start: frac,
                                arrival_ms: ms_here,
                                departure_ms: ms_here,
                                bpm: new_bpm,
                            });
                        }
                        current_bpm = new_bpm;
                    }
                    TimingEventKind::Stop(_) | TimingEventKind::StopMs(_) => {
                        let pause_ms = match ev.kind {
                            TimingEventKind::Stop(ticks) => ticks / 48.0 * 60_000.0 / last.bpm,
                            TimingEventKind::StopMs(ms) => ms,
                            TimingEventKind::Bpm(_) => unreachable!(),
                        };
                        segments.push(Segment {
                            frac_start: frac,
                            arrival_ms: if frac == last.frac_start {
                                last.arrival_ms
                            } else {
                                ms_here
                            },
                            departure_ms: ms_here + pause_ms,
                            bpm: last.bpm,
                        });
                    }
                }
            }
            let last = *segments.last().unwrap();
            let end_ms = last.departure_ms + (1.0 - last.frac_start) * beats * 60_000.0 / last.bpm;
            ensure!(
                end_ms.is_finite(),
                "BMS timeline must be finite at measure {m}"
            );
            measures.push(MeasureSlice { beats, segments });
            current_ms = end_ms;
        }
        Ok(Self {
            measures,
            tail_ms: current_ms,
            tail_bpm: current_bpm,
            default_beats: 4.0,
        })
    }

    fn time_at(&self, measure: u32, frac: f64) -> f64 {
        let m = measure as usize;
        if let Some(slice) = self.measures.get(m) {
            let segs = &slice.segments;
            let idx = segs
                .partition_point(|s| s.frac_start <= frac)
                .saturating_sub(1);
            let seg = segs[idx];
            if frac == seg.frac_start {
                seg.arrival_ms
            } else {
                seg.departure_ms + (frac - seg.frac_start) * slice.beats * 60_000.0 / seg.bpm
            }
        } else {
            let extra = m - self.measures.len();
            let step = self.default_beats * 60_000.0 / self.tail_bpm;
            self.tail_ms + extra as f64 * step + frac * step
        }
    }

    fn end_time(&self, max_measure: u32) -> f64 {
        self.time_at(max_measure, 1.0)
    }

    fn has_stop_after(&self, time_ms: f64) -> bool {
        self.measures
            .iter()
            .flat_map(|measure| &measure.segments)
            .any(|segment| {
                segment.departure_ms > segment.arrival_ms && segment.departure_ms > time_ms
            })
    }
}

struct HeaderPass {
    player: Option<u8>,
    base: u32,
    title: String,
    subtitle: String,
    artist: String,
    subartist: String,
    genre: String,
    preview: Option<String>,
    stagefile: String,
    banner: String,
    backbmp: String,
    comment: String,
    maker: String,
    bpm: f64,
    playlevel: Option<u8>,
    difficulty: Option<u8>,
    rank: Option<u8>,
    def_exrank: Option<f64>,
    exrank_defs: HashMap<u32, f64>,
    total: Option<f64>,
    vol_wav: Option<u8>,
    sample_settings: HashMap<u32, crate::sample_settings::SampleSettings>,
    wav_defs: HashMap<u32, String>,
    bpm_defs: HashMap<u32, f64>,
    stop_defs: HashMap<u32, f64>,
    scroll_defs: HashMap<u32, f64>,
    speed_defs: HashMap<u32, f64>,
    stp_events: Vec<TimingEvent>,
    bmp_defs: HashMap<u32, String>,
    text_defs: HashMap<u32, Arc<str>>,
    lnobj: Option<u32>,
    lntype: u8,
    bga_extensions: crate::bga::Extensions,
    ln_mode: LnMode,
}

impl Default for HeaderPass {
    fn default() -> Self {
        Self {
            player: None,
            base: 36,
            title: String::new(),
            subtitle: String::new(),
            artist: String::new(),
            subartist: String::new(),
            genre: String::new(),
            preview: None,
            stagefile: String::new(),
            banner: String::new(),
            backbmp: String::new(),
            comment: String::new(),
            maker: String::new(),
            bpm: 130.0,
            playlevel: None,
            difficulty: None,
            rank: None,
            def_exrank: None,
            exrank_defs: HashMap::new(),
            total: None,
            vol_wav: None,
            sample_settings: HashMap::new(),
            wav_defs: HashMap::new(),
            bpm_defs: HashMap::new(),
            stop_defs: HashMap::new(),
            scroll_defs: HashMap::new(),
            speed_defs: HashMap::new(),
            stp_events: Vec::new(),
            bmp_defs: HashMap::new(),
            text_defs: HashMap::new(),
            lnobj: None,
            lntype: 1,
            bga_extensions: Default::default(),
            ln_mode: LnMode::default(),
        }
    }
}

impl HeaderPass {
    fn absorb_wavcmd(&mut self, value: &str) {
        let parts: Vec<_> = value.split_whitespace().collect();
        if let [command, id, value] = parts.as_slice() {
            if let (Some(id), Ok(value)) = (parse_id(id, self.base), value.parse::<u32>()) {
                let settings = self.sample_settings.entry(id).or_default();
                match *command {
                    "00" if value <= 127 => settings.pitch = Some(value as u8),
                    "01" => settings.volume = Some(value),
                    "02" => settings.length = Some(value),
                    _ => {}
                }
            }
        }
    }

    fn for_text(text: &str) -> Self {
        let base = header_lines(text)
            .filter_map(|line| {
                let (cmd, val) = split_cmd_value(line);
                cmd.eq_ignore_ascii_case("BASE")
                    .then(|| val.trim().parse::<u32>().ok())
                    .flatten()
                    .filter(|base| matches!(base, 36 | 62))
            })
            .last()
            .unwrap_or(36);
        Self {
            base,
            ..Self::default()
        }
    }

    fn absorb(&mut self, line: &str) -> Result<()> {
        let (cmd, val) = split_cmd_value(line);
        let up = cmd.to_ascii_uppercase();
        if bga_extensions::absorb(&mut self.bga_extensions, cmd, val, self.base) {
            return Ok(());
        }
        match up.as_str() {
            "PLAYER" => {
                if let Ok(value @ 1..=3) = val.trim().parse::<u8>() {
                    self.player = Some(value);
                }
            }
            "STP" => self.stp_events.extend(parse_stp(val)),
            "TITLE" => self.title = val.to_string(),
            "SUBTITLE" => self.subtitle = val.to_string(),
            "ARTIST" => self.artist = val.to_string(),
            "SUBARTIST" => self.subartist = val.to_string(),
            "GENRE" => self.genre = val.to_string(),
            "PREVIEW" => self.preview = Some(val.to_string()),
            "STAGEFILE" => self.stagefile = val.trim().to_string(),
            "BANNER" => self.banner = val.trim().to_string(),
            "BACKBMP" => self.backbmp = val.trim().to_string(),
            "COMMENT" => self.comment = crate::terminal_text::sanitize(val.trim()),
            "MAKER" => self.maker = val.to_string(),
            "BPM" => {
                self.bpm = parse_bpm(val)?;
            }
            "PLAYLEVEL" => {
                if let Ok(v) = val.trim().parse() {
                    self.playlevel = Some(v);
                }
            }
            "DIFFICULTY" => {
                if let Ok(v) = val.trim().parse() {
                    self.difficulty = Some(v);
                }
            }
            "DEFEXRANK" => {
                if let Some(v) = positive_percent(val) {
                    self.def_exrank = Some(v);
                }
            }
            "RANK" => {
                if let Ok(v) = val.trim().parse::<u8>() {
                    if v <= 4 {
                        self.rank = Some(v);
                    }
                }
            }
            "TOTAL" => {
                if let Ok(v) = val.trim().parse::<f64>() {
                    if v > 0.0 {
                        self.total = Some(v);
                    }
                }
            }
            "VOLWAV" => {
                if let Ok(v) = val.trim().parse::<u8>() {
                    if v <= 100 {
                        self.vol_wav = Some(v);
                    }
                }
            }
            "LNMODE" => match val.trim() {
                "1" => self.ln_mode = LnMode::Ln,
                "2" => self.ln_mode = LnMode::Cn,
                "3" => self.ln_mode = LnMode::Hcn,
                _ => self.ln_mode = LnMode::Cn,
            },
            "WAVCMD" => self.absorb_wavcmd(val),
            "LNOBJ" => {
                if let Some(id) = parse_id(val.trim(), self.base) {
                    if id > 0 {
                        self.lnobj = Some(id);
                    }
                }
            }
            "LNTYPE" => {
                if let Ok(v) = val.trim().parse::<u8>() {
                    if (1..=2).contains(&v) {
                        self.lntype = v;
                    }
                }
            }
            _ => {
                if let Some(rest) = up
                    .strip_prefix("TEXT")
                    .or_else(|| up.strip_prefix("SONG"))
                    .and_then(|_| cmd.get(4..))
                {
                    if rest.len() == 2 {
                        if let Some(id) = parse_id(rest, self.base) {
                            self.text_defs
                                .insert(id, crate::terminal_text::sanitize(val).into());
                        }
                    }
                } else if let Some((rest, definitions)) = up
                    .strip_prefix("SCROLL")
                    .and_then(|_| cmd.get(6..))
                    .map(|rest| (rest, &mut self.scroll_defs))
                    .or_else(|| {
                        up.strip_prefix("SPEED")
                            .and_then(|_| cmd.get(5..))
                            .map(|rest| (rest, &mut self.speed_defs))
                    })
                {
                    if rest.len() == 2 {
                        if let (Some(id), Ok(value)) =
                            (parse_id(rest, self.base), val.trim().parse::<f64>())
                        {
                            if id != 0 && value.is_finite() {
                                definitions.insert(id, value);
                            }
                        }
                    }
                } else if let Some(rest) = up.strip_prefix("EXWAV").and_then(|_| cmd.get(5..)) {
                    if let (Some(id), Some((settings, path))) = (
                        parse_id(rest, self.base),
                        crate::sample_settings::SampleSettings::parse_exwav(val),
                    ) {
                        let current = self.sample_settings.entry(id).or_default();
                        current.pan = settings.pan;
                        current.attenuation = settings.attenuation;
                        current.frequency = settings.frequency;
                        self.wav_defs.insert(id, path.to_string());
                    }
                } else if let Some(rest) = up.strip_prefix("EXRANK").and_then(|_| cmd.get(6..)) {
                    if rest.len() == 2 {
                        if let (Some(id), Some(v)) =
                            (parse_id(rest, self.base), positive_percent(val))
                        {
                            if id > 0 {
                                self.exrank_defs.insert(id, v);
                            }
                        }
                    }
                } else if let Some(rest) = up.strip_prefix("WAV").and_then(|_| cmd.get(3..)) {
                    if let Some(id) = parse_id(rest, self.base) {
                        self.wav_defs.insert(id, val.trim().to_string());
                        if let Some(settings) = self.sample_settings.get_mut(&id) {
                            settings.pan = 0;
                            settings.attenuation = 0;
                            settings.frequency = None;
                        }
                    }
                } else if let Some(rest) = up
                    .strip_prefix("BPM")
                    .and_then(|_| cmd.get(3..))
                    .or_else(|| up.strip_prefix("EXBPM").and_then(|_| cmd.get(5..)))
                {
                    if !rest.is_empty() {
                        if let Some(id) = parse_id(rest, self.base) {
                            if let Ok(bpm) = parse_bpm(val) {
                                self.bpm_defs.insert(id, bpm);
                            }
                        }
                    }
                } else if let Some(rest) = up.strip_prefix("STOP").and_then(|_| cmd.get(4..)) {
                    if !rest.is_empty() {
                        if let (Some(id), Ok(v)) =
                            (parse_id(rest, self.base), val.trim().parse::<f64>())
                        {
                            if v > 0.0 {
                                self.stop_defs.insert(id, v);
                            }
                        }
                    }
                } else if let Some(rest) = up.strip_prefix("BMP").and_then(|_| cmd.get(3..)) {
                    if !rest.is_empty() {
                        if let Some(id) = parse_id(rest, self.base) {
                            self.bmp_defs.insert(id, val.trim().to_string());
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn parse_bpm(value: &str) -> Result<f64> {
    let bpm: f64 = value.trim().parse().context("Invalid BMS BPM")?;
    ensure!(
        bpm.is_finite() && bpm > 0.0,
        "BMS BPM must be finite and greater than zero"
    );
    Ok(bpm)
}

#[derive(Default)]
struct LaneSet(HashSet<usize>);

impl LaneSet {
    fn observe_lane(&mut self, lane: usize) {
        self.0.insert(lane);
    }
    fn count(&self) -> usize {
        let scratch = self.0.contains(&7);
        let max = self
            .0
            .iter()
            .copied()
            .filter(|lane| *lane != 7)
            .max()
            .unwrap_or(3);
        if scratch {
            return if max >= 5 { 8 } else { 6 };
        }
        if max >= 5 {
            7
        } else if max >= 3 {
            5
        } else {
            4
        }
    }
}

pub(crate) fn random_seed() -> u64 {
    crate::random_seed::from_env_or_random("TAPLINE_RANDOM_SEED")
}

const RNG_OFFSET: u64 = 0x9E3779B97F4A7C15;

#[cfg(test)]
fn resolve_control_flow(text: &str, seed: u64) -> String {
    resolve_branches(text, seed).0
}

#[cfg(test)]
thread_local! {
    static BRANCH_FRAME_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct BranchStack<T>(Vec<T>);

impl<T> BranchStack<T> {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn push(&mut self, frame: T) {
        self.0.push(frame);
    }

    fn pop(&mut self) {
        self.0.pop();
    }

    fn iter(&self) -> impl DoubleEndedIterator<Item = &T> {
        let frames = self.0.iter();
        #[cfg(test)]
        let frames =
            frames.inspect(|_| BRANCH_FRAME_READS.with(|reads| reads.set(reads.get() + 1)));
        frames
    }

    fn last_mut(&mut self) -> Option<&mut T> {
        let frame = self.0.last_mut()?;
        #[cfg(test)]
        BRANCH_FRAME_READS.with(|reads| reads.set(reads.get() + 1));
        Some(frame)
    }
}

fn resolve_branches(text: &str, seed: u64) -> (String, bool) {
    let mut rng = seed.wrapping_add(RNG_OFFSET);
    let mut draws_random = false;
    let mut draw = |n| {
        draws_random |= n > 1;
        xorshift_pick(&mut rng, n)
    };
    #[derive(Clone, Copy)]
    struct IfLevel {
        parents_active: bool,
        matched_yet: bool,
        included: bool,
    }
    #[derive(Default)]
    struct SwitchLevel {
        parents_active: bool,
        pick: Option<u32>,
        included: bool,
        skipped: bool,
        default: bool,
    }
    let mut switch_stack = BranchStack::<SwitchLevel>::new();
    let mut random_stack: Vec<u32> = Vec::new();
    let mut if_stack = BranchStack::<IfLevel>::new();
    // Each stack only changes its top frame, so its saved parent activity stays valid.
    let ifs_active = |ifs: &BranchStack<IfLevel>| {
        ifs.iter()
            .next_back()
            .is_none_or(|top| top.parents_active && top.included)
    };
    let switches_active = |switches: &BranchStack<SwitchLevel>| {
        switches
            .iter()
            .next_back()
            .is_none_or(|top| top.parents_active && top.included)
    };
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let if_active = ifs_active(&if_stack);
        let switch_active = switches_active(&switch_stack);
        let active = if_active && switch_active;
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if let Some(body) = trimmed.strip_prefix('#') {
            let (head, rest) = split_first_word(body);
            let up = head.to_ascii_uppercase();
            match up.as_str() {
                "SWITCH" | "SETSWITCH" => {
                    let pick = rest.trim().parse::<u32>().ok().filter(|&n| n > 0);
                    let pick = pick.filter(|_| active);
                    switch_stack.push(SwitchLevel {
                        parents_active: switch_active,
                        pick: pick.map(|n| if up == "SWITCH" { draw(n) } else { n }),
                        ..SwitchLevel::default()
                    });
                    continue;
                }
                "CASE" | "DEF" | "SKIP" => {
                    if if_active {
                        if let Some(top) = switch_stack.last_mut() {
                            if !top.skipped && !top.default {
                                match up.as_str() {
                                    "CASE" => {
                                        top.included |= top.pick.is_some_and(|p| {
                                            rest.trim().parse::<u32>().ok() == Some(p)
                                        });
                                    }
                                    "DEF" => {
                                        top.included = top.pick.is_some();
                                        top.default = true;
                                    }
                                    _ if top.included => {
                                        top.included = false;
                                        top.skipped = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    continue;
                }
                "ENDSW" => {
                    switch_stack.pop();
                    continue;
                }
                "RANDOM" => {
                    if active {
                        if let Ok(n) = rest.trim().parse::<u32>() {
                            if n > 0 {
                                random_stack.push(draw(n));
                            }
                        }
                    }
                    continue;
                }
                "SETRANDOM" => {
                    if active {
                        if let Ok(n) = rest.trim().parse::<u32>() {
                            random_stack.push(n);
                        }
                    }
                    continue;
                }
                "ENDRANDOM" => {
                    if active {
                        random_stack.pop();
                    }
                    continue;
                }
                "IF" => {
                    let ok = random_stack
                        .last()
                        .is_some_and(|&p| rest.trim().parse::<u32>().ok() == Some(p));
                    if_stack.push(IfLevel {
                        parents_active: if_active,
                        matched_yet: ok,
                        included: ok,
                    });
                    continue;
                }
                "ELSEIF" => {
                    if let Some(top) = if_stack.last_mut() {
                        if top.matched_yet {
                            top.included = false;
                        } else {
                            let ok = random_stack
                                .last()
                                .is_some_and(|&p| rest.trim().parse::<u32>().ok() == Some(p));
                            top.included = ok;
                            top.matched_yet = ok;
                        }
                    }
                    continue;
                }
                "ELSE" => {
                    if let Some(top) = if_stack.last_mut() {
                        top.included = !top.matched_yet;
                        top.matched_yet = true;
                    }
                    continue;
                }
                "ENDIF" | "END" => {
                    if_stack.pop();
                    continue;
                }
                _ => {}
            }
        }
        if active {
            out.push_str(line);
            out.push('\n');
        }
    }
    (out, draws_random)
}

fn xorshift_pick(state: &mut u64, n: u32) -> u32 {
    let mut x = *state;
    if x == 0 {
        x = 0xdeadbeef;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    (x % n as u64) as u32 + 1
}

fn split_first_word(s: &str) -> (&str, &str) {
    match s.find(char::is_whitespace) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    }
}

fn header_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter_map(|line| {
        let line = line.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        line.strip_prefix('#').filter(|s| !s.is_empty())
    })
}

fn decode_text(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    encoding_rs::SHIFT_JIS.decode(bytes).0.into_owned()
}

fn parse_channel_line(body: &str) -> Option<(u32, String, String)> {
    if body.len() < 7 || !body.is_ascii() {
        return None;
    }
    let colon = body.find(':')?;
    if colon != 5 {
        return None;
    }
    let measure = body.get(0..3)?.parse::<u32>().ok()?;
    let channel = body.get(3..5)?.to_ascii_uppercase();
    if !channel.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let data = body.get(colon + 1..)?.trim().to_string();
    Some((measure, channel, data))
}

fn split_cmd_value(body: &str) -> (&str, &str) {
    match body.find(char::is_whitespace) {
        Some(i) => (&body[..i], body[i..].trim_start()),
        None => (body, ""),
    }
}

fn parse_id(value: &str, base: u32) -> Option<u32> {
    if base == 36 {
        return u32::from_str_radix(value, 36).ok();
    }
    if value.is_empty() {
        return None;
    }
    value.bytes().try_fold(0u32, |id, byte| {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'A'..=b'Z' => byte - b'A' + 10,
            b'a'..=b'z' => byte - b'a' + 36,
            _ => return None,
        };
        id.checked_mul(base)?.checked_add(u32::from(digit))
    })
}

fn parse_slots(data: &str, base: u32) -> Vec<u32> {
    let bytes = data.as_bytes();
    let take = bytes.len() - (bytes.len() % 2);
    #[cfg(test)]
    DECODED_SLOTS.with(|slots| slots.set(slots.get() + take / 2));
    (0..take)
        .step_by(2)
        .map(|i| {
            std::str::from_utf8(&bytes[i..i + 2])
                .ok()
                .and_then(|s| parse_id(s, base))
                .unwrap_or(0)
        })
        .collect()
}

fn channel_to_lane(ch: &str) -> Option<usize> {
    suffix_to_lane(ch.strip_prefix('1')?)
}

fn resolve_wavs(assets: &AssetIndex, defs: &HashMap<u32, String>) -> HashMap<u32, PathBuf> {
    assets.resolve(defs, AUDIO_EXTENSIONS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_dense_charts_before_decoding_note_rows() {
        let dir = tempfile::tempdir().unwrap();
        for (extension, second_channel) in [("bms", "21"), ("pms", "24")] {
            let path = dir.path().join(format!("dense.{extension}"));
            let dense = "01".repeat(MAX_NOTE_SLOTS / 2);
            let source = format!("#BPM 120\n#00111:{dense}\n#001{second_channel}:{dense}01\n");
            assert!((source.len() as u64) < crate::chart_file::MAX_CHART_BYTES);
            std::fs::write(&path, source).unwrap();

            DECODED_SLOTS.with(|slots| slots.set(0));
            MATERIALIZATION_CALLS.with(|calls| calls.set(0));
            let errors = [
                read_meta_with_seed(&path, 0).unwrap_err(),
                load_with_seed(&path, 0.0, 0)
                    .err()
                    .expect("dense chart accepted"),
            ];
            for error in errors {
                assert_eq!(
                    error.to_string(),
                    format!("BMS chart exceeds the note slot budget of {MAX_NOTE_SLOTS} slots")
                );
            }
            DECODED_SLOTS.with(|slots| assert_eq!(slots.get(), 0));
            MATERIALIZATION_CALLS.with(|calls| assert_eq!(calls.get(), 0));
        }
    }

    #[test]
    fn note_slot_budget_preserves_deduplication_and_timing_at_the_limit() {
        let path = Path::new("boundary.bms");
        let padding = "00".repeat(MAX_NOTE_SLOTS - 6);
        let source = format!("#BPM 120\n#00111:0001\n#00111:00000203\n#00211:{padding}\n");
        read_meta_bytes(path, source.as_bytes(), 0).unwrap();
        let chart = load_bytes(path, source.as_bytes(), 0.0, 0).unwrap();
        let notes: Vec<_> = chart
            .notes
            .iter()
            .map(|n| (n.time_ms, n.keysound))
            .collect();
        assert_eq!(notes, [(3000.0, Some(2)), (3500.0, Some(3))]);
    }

    fn tempdir() -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("tapline-bms-test-{}-{}", pid, n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn read_meta_preserves_preview_and_selector_details() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::create_dir(dir.join("audio")).unwrap();
        std::fs::write(dir.join("audio/preview song.ogg"), b"audio").unwrap();
        std::fs::write(
            &path,
            "#TITLE Song\n#preview audio\\preview song.ogg\n#BANNER banner.png\n#COMMENT Song details\n#TEXT01 Chorus\n#00199:01\n",
        )
        .unwrap();
        let meta = read_meta(&path).unwrap();
        assert_eq!(meta.preview, Some(dir.join("audio/preview song.ogg")));
        assert_eq!(meta.banner, "banner.png");
        assert_eq!(meta.comment, "Song details");
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.text_events.len(), 1);
        assert_eq!(chart.text_events[0].text.as_ref(), "Chorus");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn previews_and_keysounds_share_audio_resolution() {
        let dir = tempdir();
        std::fs::create_dir(dir.join("audio")).unwrap();
        let audio = dir.join("audio/preview.wav");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.wav"),
            &audio,
        )
        .unwrap();
        let path = dir.join("song.bms");
        [
            "AUDIO\\PREVIEW.WAV",
            "audio\\preview.wav",
            "AUDIO/PREVIEW.ogg",
            "audio/preview",
        ]
        .iter()
        .for_each(|name| {
            std::fs::write(&path, format!("#PREVIEW {name}\n#WAV01 {name}\n")).unwrap();
            let meta = read_meta(&path).unwrap();
            let chart = load(&path, 0.0).unwrap();
            assert_eq!(meta.preview.as_ref(), Some(&audio));
            assert_eq!(
                meta.preview.as_deref(),
                chart.wav_paths.get(&1).map(|path| path.as_ref())
            );
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preview_prefers_exact_case_when_names_collide() {
        let dir = tempdir();
        std::fs::write(dir.join("Preview.wav"), b"audio").unwrap();
        if !dir.join("preview.wav").exists() {
            std::fs::write(dir.join("preview.wav"), b"audio").unwrap();
            let path = dir.join("song.bms");
            std::fs::write(&path, "#PREVIEW preview.wav\n").unwrap();
            assert_eq!(
                read_meta(&path).unwrap().preview,
                Some(dir.join("preview.wav"))
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preview_prefers_original_extension() {
        let dir = tempdir();
        ["preview.wav", "preview.ogg"].iter().for_each(|name| {
            std::fs::write(dir.join(name), b"audio").unwrap();
        });
        let path = dir.join("song.bms");
        std::fs::write(&path, "#PREVIEW preview.wav\n").unwrap();
        assert_eq!(
            read_meta(&path).unwrap().preview,
            Some(dir.join("preview.wav"))
        );
        std::fs::write(&path, "#PREVIEW preview.ogg\n").unwrap();
        assert_eq!(
            read_meta(&path).unwrap().preview,
            Some(dir.join("preview.ogg"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preview_and_loaded_chart_use_the_selected_random_branch() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "#RANDOM 2\n#IF 1\n#TITLE First\n#PREVIEW first.ogg\n#ELSE\n#TITLE Second\n#PREVIEW second.ogg\n#ENDIF\n#ENDRANDOM\n",
        )
        .unwrap();
        ["first.ogg", "second.ogg"].iter().for_each(|name| {
            std::fs::write(dir.join(name), b"audio").unwrap();
        });
        (0..16).for_each(|seed| {
            let meta = read_meta_with_seed(&path, seed).unwrap();
            let chart = load_with_seed(&meta.path, 0.0, meta.random_seed).unwrap();
            assert_eq!(chart.title, meta.title);
            assert_eq!(
                meta.preview,
                Some(dir.join(format!("{}.ogg", meta.title.to_ascii_lowercase())))
            );
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn read_meta_has_no_preview_for_missing_empty_or_non_file_reference() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::create_dir(dir.join("audio.wav")).unwrap();
        [
            "#TITLE Song\n",
            "#TITLE Song\n#PREVIEW \n",
            "#PREVIEW missing.wav\n",
            "#PREVIEW audio.wav\n",
        ]
        .iter()
        .for_each(|text| {
            std::fs::write(&path, text).unwrap();
            assert!(read_meta(&path).unwrap().preview.is_none());
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn text_events_resolve_aliases_sanitize_and_follow_the_timeline() {
        let dir = tempdir();
        let path = dir.join("text.bms");
        std::fs::write(&path, "#BPM 120\n#BPM01 240\n#STOP01 48\n#TEXT01 First\x1b[2J\x07\n#songZZ 日本語\n#TEXT02\n#00299:ZZ02\n#00199:000100XX\n#00102:0.5\n#00108:01\n#00109:01\n#TEXT00 Ignored\n#00099:00\n").unwrap();
        let chart = load(&path, 500.0).unwrap();
        let texts: Vec<_> = chart.text_events.iter().map(|e| e.text.as_ref()).collect();
        assert_eq!(texts, vec!["First[2J", "日本語", ""]);
        let times: Vec<_> = chart.text_events.iter().map(|e| e.time_ms).collect();
        assert_eq!(times, vec![2875.0, 3250.0, 3750.0]);
        assert!(chart.duration_ms > times[2]);
    }

    #[test]
    fn repeated_song_text_events_share_the_sanitized_definition() {
        let dir = tempdir();
        let path = dir.join("repeated_text.bms");
        std::fs::write(
            &path,
            "#BPM 120\n#TEXT01 日本\x1b\x07語\n#00199:01000100\n#00299:01\n",
        )
        .unwrap();
        let chart = load(&path, 500.0).unwrap();
        assert_eq!(chart.text_events.len(), 3);
        for (event, time_ms) in chart.text_events.iter().zip([2500.0, 3500.0, 4500.0]) {
            assert_eq!(event.time_ms, time_ms);
            assert_eq!(event.text.as_ref(), "日本語");
            assert!(Arc::ptr_eq(&event.text, &chart.text_events[0].text));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn song_text_and_bga_extensions_share_the_timeline() {
        let dir = tempdir();
        let path = dir.join("text_and_bga.bms");
        std::fs::write(
            &path,
            "#BPM 120\n#TEXT01 Chorus\n#POORBGA 2\n#ARGB01 255,1,2,3\n#00199:01\n#0010A:01\n#0010B:80\n#001A1:01\n",
        )
        .unwrap();
        let chart = load(&path, 500.0).unwrap();
        assert_eq!(chart.text_events[0].text.as_ref(), "Chorus");
        assert_eq!(chart.text_events[0].time_ms, 2500.0);
        assert_eq!(chart.bga[0].layer, BgaLayer::Overlay2);
        assert_eq!(chart.bga[0].time_ms, chart.text_events[0].time_ms);
        assert_eq!(chart.bga_extensions.poor_mode, 2);
        assert_eq!(chart.bga_extensions.argb[&1], [255, 1, 2, 3]);
        assert_eq!(chart.bga_extensions.events.len(), 2);
        assert!(chart
            .bga_extensions
            .events
            .iter()
            .all(|event| event.time_ms == 2500.0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn song_text_and_volume_events_coexist_with_note_channels() {
        let dir = tempdir();
        let path = dir.join("text_and_keysounds.bms");
        std::fs::write(
            &path,
            "#BPM 120\n#TEXT01 Chorus\n#00199:01\n#00197:40\n#00198:80\n#00131:02\n#00111:03\n",
        )
        .unwrap();
        let chart = load(&path, 500.0).unwrap();
        assert_eq!(chart.text_events.len(), 1);
        assert_eq!(chart.text_events[0].text.as_ref(), "Chorus");
        assert_eq!(chart.text_events[0].time_ms, 2500.0);
        assert_eq!(chart.volume_events.len(), 2);
        assert_eq!(chart.volume_events[0].target, VolumeTarget::Bgm);
        assert_eq!(chart.volume_events[0].volume, 64);
        assert_eq!(chart.volume_events[1].target, VolumeTarget::Key);
        assert_eq!(chart.volume_events[1].volume, 128);
        assert!(chart
            .volume_events
            .iter()
            .all(|event| event.time_ms == 2500.0));
        assert_eq!(chart.invisible_notes.len(), 1);
        assert_eq!(chart.invisible_notes[0].keysound, 2);
        assert_eq!(chart.invisible_notes[0].time_ms, 2500.0);
        assert_eq!(chart.notes.len(), 1);
        assert_eq!(chart.notes[0].keysound, Some(3));
        assert_eq!(chart.notes[0].time_ms, 2500.0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn song_text_uses_the_selected_object_id_base() {
        let dir = tempdir();
        let path = dir.join("text_base.bms");
        [
            ("#BASE 62", vec!["Upper", "Lower"]),
            ("#BASE 36", vec!["Lower", "Lower"]),
        ]
        .into_iter()
        .for_each(|(base, expected)| {
            std::fs::write(
                &path,
                format!("#BPM 120\n#TEXT0A Upper\n#song0a Lower\n#00099:0A0a\n{base}\n"),
            )
            .unwrap();
            let chart = load(&path, 0.0).unwrap();
            assert_eq!(
                chart
                    .text_events
                    .iter()
                    .map(|e| e.text.as_ref())
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(chart.text_events[0].time_ms, 0.0);
            assert_eq!(chart.text_events[1].time_ms, 1000.0);
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn text_headers_require_two_base36_digits_and_last_definition_wins() {
        let mut pass = HeaderPass::default();
        [
            "TEXT01 First",
            "SONG01 Last",
            "TEXT1 Short",
            "TEXT001 Long",
            "TEXT!! Invalid",
        ]
        .iter()
        .for_each(|line| pass.absorb(line).unwrap());
        assert_eq!(pass.text_defs.len(), 1);
        assert_eq!(pass.text_defs[&1].as_ref(), "Last");
    }

    #[test]
    fn scroll_and_speed_preserve_judgment_and_audio_timing_with_stops() {
        let dir = tempdir();
        let path = dir.join("scroll.bms");
        let source =
            "#BPM 120\n#DEFEXRANK 75\n#EXRANK01 50\n#001A0:01\n#STP 000.500 250\n#STOP01 48\n#00109:01\n#00111:0101\n#00251:0101\n#00101:01\n#001D2:01\n";
        std::fs::write(&path, source).unwrap();
        let original = load(&path, 300.0).unwrap();
        std::fs::write(
            &path,
            format!("{source}#SCROLLzz 0.5\n#SPEED01 2\n#001SC:zz\n#002SP:01\n"),
        )
        .unwrap();
        let chart = load(&path, 300.0).unwrap();
        assert_eq!(chart.def_exrank, Some(75.0));
        assert_eq!(chart.exrank_events.len(), 1);
        assert_eq!(chart.judgment_scale(chart.notes[0].time_ms), 0.5);
        assert_eq!(chart.scroll.len(), 1);
        assert_eq!(chart.scroll[0].time_ms, 2550.0);
        assert_eq!(chart.scroll[0].multiplier, 0.5);
        assert_eq!(chart.speed[0].multiplier, 2.0);
        assert_eq!(chart.duration_ms, original.duration_ms);
        assert_eq!(chart.bgm[0].time_ms, original.bgm[0].time_ms);
        assert_eq!(chart.mines[0].time_ms, original.mines[0].time_ms);
        for (note, expected) in chart.notes.iter().zip(&original.notes) {
            assert_eq!(note.time_ms, expected.time_ms);
            assert_eq!(note.end_ms, expected.end_ms);
        }
        let time = chart.notes[0].time_ms;
        let mut game = crate::game::Game::new(chart);
        game.hit(0, time);
        assert_eq!(game.perfect, 1);
    }

    #[test]
    fn scroll_and_speed_preserve_sparse_bme_double_play_layout() {
        let dir = tempdir();
        let path = dir.join("scroll.bme");
        std::fs::write(
            &path,
            "#PLAYER 3\n#BPM 120\n#SCROLL01 0.5\n#SPEED01 2\n#000SC:01\n#000SP:01\n#00011:01\n#00021:01\n",
        )
        .unwrap();
        let chart = load(&path, 300.0).unwrap();
        assert_eq!(chart.lane_count, 14);
        assert_eq!(
            chart.notes.iter().map(|note| note.lane).collect::<Vec<_>>(),
            vec![0, 7]
        );
        assert_eq!(chart.scroll[0].multiplier, 0.5);
        assert_eq!(chart.speed[0].multiplier, 2.0);
    }

    #[test]
    fn scroll_and_speed_preserve_base62_ids_in_pms_charts() {
        let dir = tempdir();
        let path = dir.join("scroll.pms");
        std::fs::write(
            &path,
            "#BASE 62\n#BPM 120\n#scroll0A 0.5\n#SCROLL0a -1\n#speed0A 2\n#SPEED0a 0\n#000SC:0A0a\n#000SP:0A0a\n#00045:0a\n#00011:01\n",
        )
        .unwrap();
        let chart = load(&path, 300.0).unwrap();
        assert_eq!(chart.lane_count, 9);
        assert_eq!(chart.invisible_notes[0].keysound, 36);
        assert_eq!(chart.scroll.len(), 2);
        assert_eq!(chart.speed.len(), 2);
        assert_eq!(chart.scroll[0].time_ms, 300.0);
        assert_eq!(chart.scroll[1].time_ms, 1300.0);
        assert_eq!(chart.scroll[0].multiplier, 0.5);
        assert_eq!(chart.scroll[1].multiplier, -1.0);
        assert_eq!(chart.speed[0].multiplier, 2.0);
        assert_eq!(chart.speed[1].multiplier, 0.0);
    }

    #[test]
    fn scroll_definitions_allow_zero_and_reverse_but_reject_nonfinite_values() {
        let mut pass = HeaderPass::default();
        [
            "SCROLL01 0",
            "SCROLL02 -1",
            "SCROLL03 NaN",
            "SPEED01 inf",
            "SPEED02 0.5",
            "SCROLL00 2",
            "SCROLL001 3",
        ]
        .iter()
        .for_each(|line| pass.absorb(line).unwrap());
        assert_eq!(pass.scroll_defs.len(), 2);
        assert_eq!(pass.scroll_defs[&1], 0.0);
        assert_eq!(pass.scroll_defs[&2], -1.0);
        assert_eq!(pass.speed_defs.len(), 1);
    }

    #[test]
    fn load_rejects_a_finite_scroll_rate_that_overflows_the_accumulated_coordinate() {
        let path = std::path::Path::new("overflow.bms");
        let source = "#BPM 120\n#SCROLL01 1e308\n#SCROLL02 1\n#000SC:01\n#001SC:02\n#00211:0101\n";
        assert!(load_bytes(path, source.as_bytes(), 0.0, 0).is_err());
    }

    #[test]
    fn load_rejects_an_extreme_scroll_rate_left_active_with_no_later_reset() {
        let path = std::path::Path::new("unreset_overflow.bms");
        let source = "#BPM 120\n#SCROLL01 1e308\n#000SC:01\n#00111:0101\n";
        assert!(load_bytes(path, source.as_bytes(), 0.0, 0).is_err());
    }

    #[test]
    fn metadata_scroll_validation_accounts_for_playable_bga_switches() {
        let path = Path::new("switch-scroll.bms");
        for (channel, valid) in [("11", false), ("17", true)] {
            let source = format!(
                "#BPM 120\n#SCROLL01 1e304\n#000SC:01\n#00011:01\n\
                 #SWBGA01 100:0:{channel}:1:255,0,0,0 01\n#010A5:01\n"
            );
            assert_eq!(parse_meta(path, source.as_bytes(), 0).is_ok(), valid);
            assert_eq!(load_bytes(path, source.as_bytes(), 0.0, 0).is_ok(), valid);
        }
    }

    #[test]
    fn extended_wav_parses_flags_in_order_and_keeps_filename_spaces() {
        let mut pass = HeaderPass::default();
        pass.absorb("exwav0E vFp -2000 22050 -10000 sound file.wav")
            .unwrap();
        pass.absorb("WAVCMD 00 0E 72").unwrap();
        pass.absorb("WAVCMD 01 0E 50").unwrap();
        pass.absorb("WAVCMD 02 0E 200").unwrap();
        let settings = pass.sample_settings[&14].clone();
        assert_eq!(pass.wav_defs[&14], "sound file.wav");
        assert_eq!(settings.pan, -10000);
        assert_eq!(settings.attenuation, -2000);
        assert_eq!(settings.frequency, Some(22050));
        assert_eq!(settings.pitch, Some(72));
        assert_eq!(settings.volume, Some(50));
        assert_eq!(settings.length, Some(200));
        pass.absorb("EXWAV0E p 10001 invalid.wav").unwrap();
        pass.absorb("WAVCMD 00 0E 128").unwrap();
        assert_eq!(pass.sample_settings[&14], settings);
    }

    #[test]
    fn load_extended_wav_combines_base62_settings_volume_exrank_and_text_events() {
        let dir = tempdir();
        let path = dir.join("extended-base62.bms");
        ["upper.wav", "lower.wav"].iter().for_each(|name| {
            std::fs::write(dir.join(name), b"").unwrap();
        });
        std::fs::write(
            &path,
            "#BPM 120\n#DEFEXRANK 75\n#EXRANK0a 50\n#000A0:0a\n#TEXT0A Upper\n#SONG0a Lower\n#00099:0A0a\n#SCROLL0A 0.5\n#SPEED0a 2\n#000SC:0A\n#000SP:0a\n#EXWAV0A p -10000 upper.wav\n#exwav0a v -2000 lower.wav\n#WAVCMD 00 0A 72\n#WAVCMD 01 0a 50\n#WAVCMD 02 0a 200\n#00011:0A0a\n#00097:80\n#00098:40\n#BASE 62\n",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.text_events.len(), 2);
        assert_eq!(chart.text_events[0].text.as_ref(), "Upper");
        assert_eq!(chart.text_events[0].time_ms, chart.notes[0].time_ms);
        assert_eq!(chart.text_events[1].text.as_ref(), "Lower");
        assert_eq!(chart.text_events[1].time_ms, chart.notes[1].time_ms);
        assert_eq!(chart.scroll[0].multiplier, 0.5);
        assert_eq!(chart.speed[0].multiplier, 2.0);
        assert_eq!(chart.wav_paths[&10].as_ref(), dir.join("upper.wav"));
        assert_eq!(chart.wav_paths[&36].as_ref(), dir.join("lower.wav"));
        assert_eq!(chart.sample_settings[&10].pan, -10000);
        assert_eq!(chart.sample_settings[&10].pitch, Some(72));
        assert_eq!(chart.sample_settings[&10].volume, None);
        assert_eq!(chart.sample_settings[&36].attenuation, -2000);
        assert_eq!(chart.sample_settings[&36].pitch, None);
        assert_eq!(chart.sample_settings[&36].volume, Some(50));
        assert_eq!(chart.sample_settings[&36].length, Some(200));
        assert_eq!(chart.notes[0].keysound, Some(10));
        assert_eq!(chart.notes[1].keysound, Some(36));
        assert_eq!(chart.volume_events.len(), 2);
        assert_eq!(chart.exrank_defs[&36], 50.0);
        assert_eq!(chart.judgment_scale(0.0), 0.5);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parse_slots_distinguishes_base62_letters_and_keeps_base36_case_insensitive() {
        assert_eq!(parse_slots("0A0aZZzz10", 62), vec![10, 36, 2205, 3843, 62]);
        assert_eq!(parse_slots("0A0aZZzz10", 36), vec![10, 10, 1295, 1295, 36]);
        assert_eq!(parse_slots("!!é0?", 62), vec![0, 0, 0]);
        assert_eq!(parse_id("", 62), None);
        assert_eq!(parse_id("zzzzzzzz", 62), None);
    }

    #[test]
    fn header_prescan_uses_the_last_supported_base_in_active_control_flow() {
        let text = resolve_control_flow(
            "#BASE 62\n#SETRANDOM 1\n#IF 2\n#BASE 36\n#ENDIF\n#BASE 16\n",
            0,
        );
        assert_eq!(HeaderPass::for_text(&text).base, 62);
        assert_eq!(HeaderPass::for_text("#BASE 62\n#BASE 36").base, 36);
        assert_eq!(HeaderPass::for_text("#BASE invalid").base, 36);
    }

    #[test]
    fn load_prescans_base62_and_preserves_object_ids_across_channels() {
        let dir = tempdir();
        let path = dir.join("base62.bms");
        ["upper.wav", "lower.wav", "upper.png", "lower.png"]
            .iter()
            .for_each(|name| std::fs::write(dir.join(name), b"").unwrap());
        std::fs::write(
            &path,
            "#BPM 60
#wav0A upper.wav
#WaV0a lower.wav
#BMP0A upper.png
#bmp0a lower.png
#BPM0A 120
#bpm0a 240
#STOP0A 48
#stop0a 96
#LNOBJ 0a
#00011:0A0a
#00021:0a
#00052:0a0A
#00062:0a0A
#00001:0A0a
#00004:0A0a
#00008:0A0a
#00009:0A0a
#00003:0a
#000D1:0a
#bAsE 62
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.wav_paths[&10].as_ref(), dir.join("upper.wav"));
        assert_eq!(chart.wav_paths[&36].as_ref(), dir.join("lower.wav"));
        assert_eq!(chart.bmp_paths[&10], dir.join("upper.png"));
        assert_eq!(chart.bmp_paths[&36], dir.join("lower.png"));
        assert_eq!(
            chart.bgm.iter().map(|e| e.keysound).collect::<Vec<_>>(),
            vec![10, 36]
        );
        assert_eq!(
            chart.bga.iter().map(|e| e.bmp_id).collect::<Vec<_>>(),
            vec![10, 36]
        );
        assert!(chart
            .notes
            .iter()
            .any(|n| n.keysound == Some(10) && n.end_ms.is_some()));
        assert!(chart
            .notes
            .iter()
            .any(|n| n.keysound == Some(36) && n.end_ms.is_some()));
        assert_eq!(chart.mines[0].damage, 10);
        assert_eq!(read_meta(&path).unwrap().lane_count, chart.lane_count);
    }

    #[test]
    fn base62_timing_references_are_case_sensitive_and_direct_bpm_stays_hexadecimal() {
        let text = "#BPM0A 120\n#bpm0a 240\n#STOP0A 48\n#stop0a 96\n#BASE 62";
        let mut pass = HeaderPass::for_text(text);
        header_lines(text).for_each(|line| pass.absorb(line).unwrap());
        assert_eq!(pass.bpm_defs[&10], 120.0);
        assert_eq!(pass.bpm_defs[&36], 240.0);
        assert_eq!(pass.stop_defs[&10], 48.0);
        assert_eq!(pass.stop_defs[&36], 96.0);
        let raw = vec![
            (0, "08".into(), "0A0a".into()),
            (0, "09".into(), "0A0a".into()),
        ];
        let events = collect_timing_events(
            &raw,
            &pass.bpm_defs,
            &pass.stop_defs,
            &pass.stp_events,
            pass.base,
        );
        assert!(matches!(events[0].kind, TimingEventKind::Bpm(120.0)));
        assert!(matches!(events[2].kind, TimingEventKind::Bpm(240.0)));
        assert!(matches!(events[1].kind, TimingEventKind::Stop(48.0)));
        assert!(matches!(events[3].kind, TimingEventKind::Stop(96.0)));
        let hex = collect_timing_events(
            &[(0, "03".into(), "0a".into())],
            &pass.bpm_defs,
            &pass.stop_defs,
            &pass.stp_events,
            pass.base,
        );
        assert!(matches!(hex[0].kind, TimingEventKind::Bpm(10.0)));
    }

    #[test]
    fn load_base62_keeps_uppercase_and_lowercase_notes_separate() {
        let dir = tempdir();
        let path = dir.join("notes.bms");
        std::fs::write(&path, "#00011:0A0a\n#BASE 62").unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(
            chart.notes.iter().map(|n| n.keysound).collect::<Vec<_>>(),
            vec![Some(10), Some(36)]
        );
    }

    #[test]
    fn load_keeps_default_and_explicit_base36_ids_case_insensitive() {
        let dir = tempdir();
        let path = dir.join("base36.bms");
        std::fs::write(dir.join("last.wav"), b"").unwrap();
        for base in ["", "#BASE 36"] {
            std::fs::write(
                &path,
                format!("#WAV0A first.wav\n#WAV0a last.wav\n#00011:0A0a\n{base}"),
            )
            .unwrap();
            let chart = load(&path, 0.0).unwrap();
            assert_eq!(chart.wav_paths.len(), 1);
            assert_eq!(chart.wav_paths[&10].as_ref(), dir.join("last.wav"));
            assert_eq!(
                chart.notes.iter().map(|n| n.keysound).collect::<Vec<_>>(),
                vec![Some(10), Some(10)]
            );
        }
    }

    #[test]
    fn pms_maps_all_buttons_for_visible_long_lnobj_and_mine_channels() {
        let dir = tempdir();
        let families = [
            ("11 12 13 14 15 22 23 24 25", "01", false),
            ("51 52 53 54 55 62 63 64 65", "0101", true),
            ("11 12 13 14 15 22 23 24 25", "01ZZ", true),
            ("D1 D2 D3 D4 D5 E2 E3 E4 E5", "64", false),
        ];
        for extension in ["pms", "PMS"] {
            let path = dir.join(format!("song.{extension}"));
            for (channels, slots, long) in families {
                let lines = channels
                    .split_whitespace()
                    .map(|channel| format!("#001{channel}:{slots}\n"))
                    .collect::<String>();
                std::fs::write(&path, format!("#BPM 60\n#LNOBJ ZZ\n#00101:01\n{lines}")).unwrap();
                let chart = load(&path, 500.0).unwrap();
                assert_eq!(chart.lane_count, 9);
                assert_eq!(read_meta(&path).unwrap().lane_count, 9);
                assert_eq!(chart.keys, crate::chart::keys_for(9));
                assert_eq!(chart.bgm.len(), 1);
                let mut lanes = if channels.starts_with('D') {
                    assert!(chart.notes.is_empty());
                    assert!(chart.mines.iter().all(|mine| mine.damage == 220));
                    chart.mines.iter().map(|mine| mine.lane).collect::<Vec<_>>()
                } else {
                    assert!(chart.notes.iter().all(|note| note.keysound == Some(1)));
                    assert!(chart.notes.iter().all(|note| note.time_ms == 4500.0));
                    assert!(chart
                        .notes
                        .iter()
                        .all(|note| note.end_ms == long.then_some(6500.0)));
                    chart.notes.iter().map(|note| note.lane).collect::<Vec<_>>()
                };
                lanes.sort_unstable();
                assert_eq!(lanes, (0..9).collect::<Vec<_>>());
                let mut game = crate::game::Game::new(chart);
                (0..9).for_each(|lane| {
                    game.hit(lane, 4500.0);
                    if long {
                        game.release(lane, 6500.0);
                    }
                });
                if channels.starts_with('D') {
                    assert_eq!(game.miss, 0);
                    assert!((0..game.chart().mines.len()).all(|i| game.mine_exploded(i)));
                } else {
                    assert_eq!(game.perfect, if long { 18 } else { 9 });
                    assert!(game.note_states().iter().all(|note| note.hit));
                }
            }
        }
    }

    #[test]
    fn sparse_pms_and_bme_reserve_their_declared_lanes() {
        let dir = tempdir();
        let cases = [
            ("#00111:01", 4, 1),
            ("#00115:01", 5, 1),
            ("#00119:01", 7, 1),
            ("#00119:01\n#00129:01", 14, 2),
            ("#00115:01\n#00125:01", 10, 2),
            ("#00116:01", 6, 1),
            ("#00119:01\n#00116:01", 8, 2),
            ("#00116:01\n#00126:01", 12, 2),
            ("#00119:01\n#00129:01\n#00116:01\n#00126:01", 16, 4),
        ];
        for extension in ["bms", "bme"] {
            for (channels, count, notes) in cases {
                let path = dir.join(format!("song.{extension}"));
                std::fs::write(&path, format!("#BPM 120\n{channels}\n")).unwrap();
                let chart = load(&path, 0.0).unwrap();
                let expected = match (extension, count) {
                    ("bme", 4 | 5) => 7,
                    ("bme", 6) => 8,
                    ("bme", 10) => 14,
                    ("bme", 12) => 16,
                    _ => count,
                };
                assert_eq!(chart.lane_count, expected);
                assert_eq!(read_meta(&path).unwrap().lane_count, expected);
                assert_eq!(chart.notes.len(), notes);
            }
        }
        let path = dir.join("sparse.pms");
        ["11", "24", "25"].iter().for_each(|channel| {
            std::fs::write(&path, format!("#BPM 120\n#001{channel}:01\n")).unwrap();
            let chart = load(&path, 0.0).unwrap();
            assert_eq!(chart.lane_count, 9);
            assert_eq!(read_meta(&path).unwrap().lane_count, 9);
            let expected_lane = match *channel {
                "24" => 7,
                "25" => 8,
                _ => 0,
            };
            assert_eq!(chart.notes[0].lane, expected_lane);
        });
    }

    #[test]
    fn base62_preserves_pms_invisible_ids_and_exbpm_aliases() {
        let dir = tempdir();
        let path = dir.join("base62.pms");
        std::fs::write(
            &path,
            "#BASE 62\n#BPM 60\n#EXBPM0A 120\n#exbpm0a 240\n#00008:0A0a\n#00011:0A0a\n#00045:0A0a\n#00045:000A\n",
        )
        .unwrap();
        let chart = load_with_seed(&path, 0.0, 42).unwrap();
        assert_eq!(read_meta_with_seed(&path, 42).unwrap().lane_count, 9);
        assert_eq!(chart.lane_count, 9);
        assert_eq!(chart.notes[0].keysound, Some(10));
        assert_eq!(chart.notes[1].keysound, Some(36));
        assert_eq!(chart.notes[1].time_ms, 1000.0);
        assert_eq!(chart.invisible_notes.len(), 2);
        assert!(chart.invisible_notes.iter().all(|note| note.lane == 8));
        assert!(chart.invisible_notes.iter().all(|note| note.keysound == 10));
        let text = "#BASE 62\n#EXBPM0A 120\n#exbpm0a 240";
        let mut pass = HeaderPass::for_text(text);
        header_lines(text).for_each(|line| pass.absorb(line).unwrap());
        assert_eq!(pass.bpm_defs[&10], 120.0);
        assert_eq!(pass.bpm_defs[&36], 240.0);
    }

    #[test]
    fn parse_slots_reads_base36_pairs() {
        assert_eq!(parse_slots("00010203", 36), vec![0, 1, 2, 3]);
    }

    #[test]
    fn parse_slots_handles_base36_letters() {
        assert_eq!(parse_slots("0AZZ10", 36), vec![10, 1295, 36]);
    }

    #[test]
    fn parse_slots_drops_a_trailing_odd_char() {
        assert_eq!(parse_slots("010", 36), vec![1]);
    }

    #[test]
    fn parse_slots_treats_bad_hex_as_zero() {
        assert_eq!(parse_slots("!!!!", 36), vec![0, 0]);
    }

    #[test]
    fn channel_to_lane_covers_p1_visible_channels() {
        assert_eq!(channel_to_lane("11"), Some(0));
        assert_eq!(channel_to_lane("12"), Some(1));
        assert_eq!(channel_to_lane("13"), Some(2));
        assert_eq!(channel_to_lane("14"), Some(3));
        assert_eq!(channel_to_lane("15"), Some(4));
        assert_eq!(channel_to_lane("18"), Some(5));
        assert_eq!(channel_to_lane("19"), Some(6));
    }

    #[test]
    fn channel_to_lane_ignores_bgm_and_unknown_channels() {
        assert_eq!(channel_to_lane("01"), None);
        assert_eq!(channel_to_lane("16"), Some(7));
        assert_eq!(channel_to_lane("21"), None);
        assert_eq!(channel_to_lane("D1"), None);
    }

    #[test]
    fn parse_channel_line_extracts_measure_channel_data() {
        let parsed = parse_channel_line("00111:0100").unwrap();
        assert_eq!(parsed.0, 1);
        assert_eq!(parsed.1, "11");
        assert_eq!(parsed.2, "0100");
    }

    #[test]
    fn parse_channel_line_uppercases_hex_channels() {
        let parsed = parse_channel_line("001d1:0100").unwrap();
        assert_eq!(parsed.1, "D1");
    }

    #[test]
    fn parse_channel_line_rejects_short_or_missing_colon() {
        assert!(parse_channel_line("TITLE Foo").is_none());
        assert!(parse_channel_line("0011").is_none());
        assert!(parse_channel_line("001110100").is_none());
    }

    #[test]
    fn parse_channel_line_rejects_non_numeric_measure() {
        assert!(parse_channel_line("abc11:0100").is_none());
    }

    #[test]
    fn split_cmd_value_splits_at_first_whitespace() {
        assert_eq!(split_cmd_value("TITLE Foo Bar"), ("TITLE", "Foo Bar"));
        assert_eq!(split_cmd_value("BPM   180"), ("BPM", "180"));
    }

    #[test]
    fn split_cmd_value_returns_empty_value_when_no_whitespace() {
        assert_eq!(split_cmd_value("SOLO"), ("SOLO", ""));
    }

    #[test]
    fn header_lines_strips_hash_and_trims_bom_and_whitespace() {
        let text = "\u{feff}#TITLE Foo\n\n  #BPM 130  \nnot a header\n#\n";
        let collected: Vec<_> = header_lines(text).collect();
        assert_eq!(collected, vec!["TITLE Foo", "BPM 130"]);
    }

    #[test]
    fn decode_text_prefers_utf8() {
        assert_eq!(decode_text("hello".as_bytes()), "hello");
    }

    #[test]
    fn decode_text_falls_back_to_shift_jis_for_non_utf8() {
        // "あ" in Shift-JIS is 0x82 0xA0.
        let decoded = decode_text(&[0x82, 0xA0]);
        assert_eq!(decoded, "あ");
    }

    #[test]
    fn header_pass_absorbs_the_standard_headers() {
        let mut p = HeaderPass::default();
        p.absorb("TITLE Foo Song").unwrap();
        p.absorb("ARTIST Bar").unwrap();
        p.absorb("BPM 180").unwrap();
        p.absorb("PLAYLEVEL 7").unwrap();
        p.absorb("DIFFICULTY 3").unwrap();
        p.absorb("WAV01 kick.wav").unwrap();
        p.absorb("WAVZZ hihat.ogg").unwrap();
        assert_eq!(p.title, "Foo Song");
        assert_eq!(p.artist, "Bar");
        assert_eq!(p.bpm, 180.0);
        assert_eq!(p.playlevel, Some(7));
        assert_eq!(p.difficulty, Some(3));
        assert_eq!(p.wav_defs.get(&1).unwrap(), "kick.wav");
        assert_eq!(p.wav_defs.get(&1295).unwrap(), "hihat.ogg");
    }

    #[test]
    fn header_pass_absorbs_optional_metadata_headers() {
        let mut p = HeaderPass::default();
        p.absorb("SUBTITLE ~an interlude~").unwrap();
        p.absorb("SUBARTIST arr. someone").unwrap();
        p.absorb("GENRE electronic").unwrap();
        p.absorb("STAGEFILE  cover.png ").unwrap();
        p.absorb("BANNER  banner.png ").unwrap();
        p.absorb("MAKER unhappychoice").unwrap();
        assert_eq!(p.subtitle, "~an interlude~");
        assert_eq!(p.subartist, "arr. someone");
        assert_eq!(p.genre, "electronic");
        assert_eq!(p.stagefile, "cover.png");
        assert_eq!(p.banner, "banner.png");
        assert_eq!(p.maker, "unhappychoice");
    }

    #[test]
    fn read_meta_surfaces_genre_subtitle_and_subartist() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "\
#TITLE Testing
#SUBTITLE ~beta~
#ARTIST alice
#SUBARTIST bob
#GENRE electronic
#BPM 130
#00111:0100
",
        )
        .unwrap();
        let m = read_meta(&path).unwrap();
        assert_eq!(m.subtitle, "~beta~");
        assert_eq!(m.subartist, "bob");
        assert_eq!(m.genre, "electronic");
    }

    #[test]
    fn header_pass_absorbs_rank_total_and_volwav() {
        let mut p = HeaderPass::default();
        p.absorb("RANK 2").unwrap();
        p.absorb("TOTAL 260").unwrap();
        p.absorb("VOLWAV 80").unwrap();
        assert_eq!(p.rank, Some(2));
        assert_eq!(p.total, Some(260.0));
        assert_eq!(p.vol_wav, Some(80));
    }

    #[test]
    fn header_pass_rejects_out_of_range_rank_total_volwav() {
        let mut p = HeaderPass::default();
        p.absorb("RANK 9").unwrap();
        p.absorb("TOTAL 0").unwrap();
        p.absorb("TOTAL -5").unwrap();
        p.absorb("VOLWAV 250").unwrap();
        p.absorb("VOLWAV nonsense").unwrap();
        assert_eq!(p.rank, None, "RANK > 4 is not a valid difficulty tier");
        assert_eq!(p.total, None, "TOTAL must be positive");
        assert_eq!(p.vol_wav, None, "VOLWAV is a 0..=100 percent");
    }

    #[test]
    fn timeline_defaults_every_measure_to_base_length() {
        // 240 BPM → 4 beats / (240/60) = 1 second per measure.
        let t = Timeline::build(0.0, 240.0, &HashMap::new(), &[], 3).unwrap();
        assert_eq!(t.time_at(0, 0.0), 0.0);
        assert_eq!(t.time_at(1, 0.0), 1000.0);
        assert_eq!(t.time_at(2, 0.0), 2000.0);
        assert_eq!(t.end_time(2), 3000.0);
    }

    #[test]
    fn timeline_scales_a_single_measure_and_shifts_the_rest() {
        let scales: HashMap<u32, f64> = [(1u32, 0.5)].into();
        let t = Timeline::build(100.0, 240.0, &scales, &[], 3).unwrap();
        assert_eq!(t.time_at(0, 0.0), 100.0);
        assert_eq!(t.time_at(1, 0.0), 1100.0);
        assert!((t.time_at(1, 1.0) - 1600.0).abs() < 1e-6);
        assert_eq!(t.time_at(2, 0.0), 1600.0);
    }

    #[test]
    fn timeline_extrapolates_past_the_max_measure() {
        let t = Timeline::build(0.0, 240.0, &HashMap::new(), &[], 1).unwrap();
        assert!((t.time_at(5, 0.0) - 5000.0).abs() < 1e-6);
    }

    #[test]
    fn timeline_applies_a_mid_measure_bpm_change() {
        // 120 BPM → 2 seconds per measure. Halfway through measure 0 the BPM
        // doubles to 240 → the second half plays in 500ms instead of 1000ms,
        // and measure 1 starts at 1500ms not 2000ms.
        let evs = vec![TimingEvent {
            measure: 0,
            frac: 0.5,
            kind: TimingEventKind::Bpm(240.0),
        }];
        let t = Timeline::build(0.0, 120.0, &HashMap::new(), &evs, 1).unwrap();
        assert!((t.time_at(0, 0.5) - 1000.0).abs() < 1e-6);
        assert!((t.time_at(1, 0.0) - 1500.0).abs() < 1e-6);
    }

    #[test]
    fn timeline_bpm_change_persists_into_later_measures() {
        // Change BPM at start of measure 1, ensure measure 2 uses the new tempo.
        let evs = vec![TimingEvent {
            measure: 1,
            frac: 0.0,
            kind: TimingEventKind::Bpm(240.0),
        }];
        let t = Timeline::build(0.0, 120.0, &HashMap::new(), &evs, 3).unwrap();
        assert!((t.time_at(1, 0.0) - 2000.0).abs() < 1e-6);
        assert!((t.time_at(2, 0.0) - 3000.0).abs() < 1e-6);
        assert!((t.time_at(3, 0.0) - 4000.0).abs() < 1e-6);
    }

    #[test]
    fn timeline_stop_preserves_arrival_and_delays_later_positions() {
        // 120 BPM → 2 seconds per measure. STOP of 48 ticks = 1 beat at 120 BPM = 500ms.
        // Halfway through measure 0 we pause 500ms. Then the second half of the
        // measure still plays at 120 BPM = 1000ms. Measure 1 starts at 2500ms.
        let evs = vec![TimingEvent {
            measure: 0,
            frac: 0.5,
            kind: TimingEventKind::Stop(48.0),
        }];
        let t = Timeline::build(0.0, 120.0, &HashMap::new(), &evs, 1).unwrap();
        assert!((t.time_at(0, 0.25) - 500.0).abs() < 1e-6);
        assert!((t.time_at(0, 0.5) - 1000.0).abs() < 1e-6);
        assert!((t.time_at(0, 0.75) - 2000.0).abs() < 1e-6);
        assert!((t.time_at(1, 0.0) - 2500.0).abs() < 1e-6);
    }

    #[test]
    fn parse_slots_hex_reads_two_digit_hex_bpm_slots() {
        // 0x78 = 120, 0x64 = 100. Pairs: 00 78 64 00.
        assert_eq!(parse_slots_hex("00786400"), vec![0, 120, 100, 0]);
    }

    #[test]
    fn collect_timing_events_reads_bpm_and_stop_channels() {
        let raw = vec![
            (1u32, "03".to_string(), "0078".to_string()),
            (2u32, "08".to_string(), "0001".to_string()),
            (3u32, "09".to_string(), "0001".to_string()),
        ];
        let bpm_defs: HashMap<u32, f64> = [(1u32, 175.5)].into();
        let stop_defs: HashMap<u32, f64> = [(1u32, 96.0)].into();
        let evs = collect_timing_events(&raw, &bpm_defs, &stop_defs, &[], 36);
        assert_eq!(evs.len(), 3);
        assert!(matches!(evs[0].kind, TimingEventKind::Bpm(v) if (v - 120.0).abs() < 1e-6));
        assert!(matches!(evs[1].kind, TimingEventKind::Bpm(v) if (v - 175.5).abs() < 1e-6));
        assert!(matches!(evs[2].kind, TimingEventKind::Stop(v) if (v - 96.0).abs() < 1e-6));
    }

    #[test]
    fn collect_timing_events_ignores_references_without_definitions() {
        let raw = vec![
            (1u32, "08".to_string(), "0099".to_string()),
            (2u32, "09".to_string(), "0099".to_string()),
        ];
        let empty: HashMap<u32, f64> = HashMap::new();
        assert!(collect_timing_events(&raw, &empty, &empty, &[], 36).is_empty());
    }

    #[test]
    fn header_pass_absorbs_stop_definitions() {
        let mut p = HeaderPass::default();
        p.absorb("STOP01 96").unwrap();
        p.absorb("STOP02 -1").unwrap();
        p.absorb("STOPZZ 24").unwrap();
        assert_eq!(p.stop_defs.get(&1), Some(&96.0));
        assert!(!p.stop_defs.contains_key(&2));
        assert_eq!(p.stop_defs.get(&1295), Some(&24.0));
    }

    #[test]
    fn p2_channel_to_lane_mirrors_the_p1_map_on_2x_prefix() {
        assert_eq!(p2_channel_to_lane("21"), Some(0));
        assert_eq!(p2_channel_to_lane("25"), Some(4));
        assert_eq!(p2_channel_to_lane("28"), Some(5));
        assert_eq!(p2_channel_to_lane("29"), Some(6));
        assert_eq!(p2_channel_to_lane("26"), Some(7));
        assert_eq!(p2_channel_to_lane("11"), None);
    }

    #[test]
    fn p2_long_and_mine_channels_map_to_the_same_lanes_as_p2_normal() {
        assert_eq!(p2_long_channel_to_lane("61"), Some(0));
        assert_eq!(p2_long_channel_to_lane("69"), Some(6));
        assert_eq!(p2_mine_channel_to_lane("E1"), Some(0));
        assert_eq!(p2_mine_channel_to_lane("E9"), Some(6));
    }

    #[test]
    fn load_merges_p2_notes_mines_and_long_notes() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "\
#TITLE DP
#BPM 60
#00111:0100
#00121:0100
#00161:01000100
#001E1:0064
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.lane_count, 8);
        assert_eq!(chart.notes.len(), 3);
        assert!(chart
            .notes
            .iter()
            .any(|n| n.lane == 4 && n.end_ms.is_some()));
        assert_eq!(chart.mines.len(), 1);
        assert_eq!(chart.mines[0].lane, 4);
        assert_eq!(chart.mines[0].damage, 220);
    }

    #[test]
    fn load_folds_canonical_7k_double_play_into_a_single_14_lane_chart() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        // Force 7-lane inference on both sides by touching the scratch/high
        // lanes: P1 channels 15/18/19 and P2 channels 25/28/29.
        std::fs::write(
            &path,
            "\
#TITLE DP-14K
#BPM 60
#00111:0100
#00115:0100
#00118:0100
#00119:0100
#00121:0100
#00125:0100
#00128:0100
#00129:0100
#00161:01000100
#001E9:0064
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(read_meta(&path).unwrap().lane_count, chart.lane_count);
        assert_eq!(chart.lane_count, 14, "P1 7K + P2 7K → single 14K chart");
        assert_eq!(
            chart.notes.len(),
            9,
            "P2 pool is drained into the main pool"
        );
        // The lane-0 P2 note should be relocated to lane 7 (P1 lane_count offset).
        assert!(
            chart.notes.iter().any(|n| n.lane == 7),
            "P2 lane 0 should live at merged lane 7"
        );
        assert!(chart.notes.iter().any(|n| n.lane == 13));
        assert!(chart
            .notes
            .iter()
            .any(|n| n.lane == 7 && n.end_ms.is_some()));
        assert_eq!(chart.mines.len(), 1);
        assert_eq!(chart.mines[0].lane, 13);
    }

    #[test]
    fn bga_switches_follow_materialized_lanes() {
        let dir = tempdir();
        for (extension, header, channels) in [
            ("bms", "", "11"),
            ("bms", "", "15"),
            ("bms", "", "16"),
            ("bme", "", "19"),
            ("bme", "", "16"),
            ("bms", "", "11 25"),
            ("bms", "", "11 29"),
            ("bms", "", "19 21"),
            ("bms", "#PLAYER 3", "15 25"),
            ("bms", "#PLAYER 3", "15 29"),
            ("bms", "#PLAYER 3", "19 25"),
            ("bms", "#PLAYER 3", "16 25"),
            ("bms", "#PLAYER 3", "15 26"),
            ("bms", "#PLAYER 3", "16 29"),
            ("bms", "#PLAYER 3", "19 26"),
            ("bms", "#PLAYER 3", "16 26"),
            ("bme", "#PLAYER 3", "19 29"),
            ("bme", "#PLAYER 3", "16 26"),
            ("pms", "", "11 25"),
        ] {
            let path = dir.join(format!("switch.{extension}"));
            let notes = channels
                .split_whitespace()
                .map(|channel| format!("#001{channel}:01\n"))
                .collect::<String>();
            for channel in [
                "11", "15", "16", "17", "18", "19", "21", "25", "26", "27", "28", "29",
            ] {
                let text = format!(
                    "#BPM 120\n{header}\n{notes}#SWBGA01 100:0:{channel}:1:255,0,0,0 01\n#000A5:01\n"
                );
                std::fs::write(&path, text).unwrap();
                let chart = load(&path, 0.0).unwrap();
                let expected = match channel {
                    "17" | "27" => None,
                    _ if channels.split_whitespace().any(|ch| ch == channel) => {
                        let index = channels
                            .split_whitespace()
                            .position(|ch| ch == channel)
                            .unwrap();
                        Some(chart.notes[index].lane)
                    }
                    _ => continue,
                };
                assert_eq!(
                    chart.bga_extensions.switches[&1].lane, expected,
                    "{extension} {header} {channels}: {channel}"
                );
                let mut playback = crate::bga::SwitchPlayback::new(&chart.bga_extensions);
                for lane in 0..chart.lane_count {
                    playback.active = None;
                    playback.press(&chart, lane, 0.0);
                    assert_eq!(
                        playback.active.map(|(_, lane, _)| lane),
                        expected.filter(|expected| *expected == lane)
                    );
                }
            }
        }
    }

    #[test]
    fn bga_switch_triggers_follow_modified_lanes() {
        let path = tempdir().join("switch.bms");
        for channel in ["11", "16", "17"] {
            std::fs::write(
                &path,
                format!(
                    "#BPM 120\n#00111:01\n#00216:01\n#SWBGA01 100:0:{channel}:1:255,0,0,0 01\n#000A5:01\n"
                ),
            )
            .unwrap();
            let original = load(&path, 0.0).unwrap();
            for modifier in [Modifier::Mirror, Modifier::Random] {
                let mut chart = original.clone();
                chart.apply_modifier(modifier, 0);
                let expected = match channel {
                    "11" => {
                        assert_ne!(chart.notes[0].lane, original.notes[0].lane);
                        Some(chart.notes[0].lane)
                    }
                    "16" => {
                        assert_eq!(chart.notes[1].lane, original.notes[1].lane);
                        Some(chart.notes[1].lane)
                    }
                    _ => None,
                };
                assert_eq!(chart.bga_extensions.switches[&1].lane, expected);
                for lane in 0..chart.lane_count {
                    let mut playback = crate::bga::SwitchPlayback::new(&chart.bga_extensions);
                    playback.press(&chart, lane, 0.0);
                    assert_eq!(
                        playback.active,
                        expected
                            .filter(|&target| target == lane)
                            .map(|target| (1, target, 0.0))
                    );
                }
            }
        }
    }

    #[test]
    fn double_play_merges_both_sides_and_matches_metadata() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        let cases = [
            ("", "#00115:01", "#00125:01", 5, 5),
            ("#PLAYER 3", "#00115:01", "#00125:01", 5, 5),
            ("", "#00119:01", "#00125:01", 7, 5),
            ("", "#00115:01", "#00129:01", 5, 7),
            ("#PLAYER 3", "#00115:01", "", 5, 5),
            ("#PLAYER 2", "#00111:01", "", 5, 5),
            ("#PLAYER 3", "#00119:01", "#00125:01", 7, 5),
            ("#PLAYER 3", "#00115:01", "#00129:01", 5, 7),
        ];
        for (header, p1, p2, left, right) in cases {
            let text = format!("#BPM 120\n{header}\n#00111:01\n{p1}\n{p2}\n");
            std::fs::write(&path, text).unwrap();
            let chart = load(&path, 0.0).unwrap();
            assert_eq!(chart.lane_count, left + right);
            assert_eq!(read_meta(&path).unwrap().lane_count, chart.lane_count);
            assert_eq!(chart.keys.len(), chart.lane_count);
            if !p2.is_empty() {
                assert!(chart.notes.iter().any(|n| n.lane == left + right - 1));
            }
        }
    }

    #[test]
    fn double_play_preserves_bga_extensions_and_ln_mode() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "#BPM 120\n#PLAYER 3\n#LNMODE 1\n#POORBGA 1\n#ARGB01 255,20,40,60\n#00115:01\n#00125:01\n#0010A:01\n",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.lane_count, 10);
        assert_eq!(chart.ln_mode, LnMode::Ln);
        assert_eq!(chart.bga_extensions.poor_mode, 1);
        assert_eq!(chart.bga_extensions.argb[&1], [255, 20, 40, 60]);
        assert_eq!(chart.bga[0].layer, BgaLayer::Overlay2);
    }

    #[test]
    fn ten_key_chart_makes_every_lane_playable() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        let channels = [11, 12, 13, 14, 15, 21, 22, 23, 24, 25];
        let text = channels
            .iter()
            .map(|ch| format!("#001{ch}:01\n"))
            .collect::<String>();
        std::fs::write(&path, format!("#BPM 120\n{text}")).unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.lane_count, 10);
        let mut lanes = chart.notes.iter().map(|n| n.lane).collect::<Vec<_>>();
        lanes.sort_unstable();
        assert_eq!(lanes, (0..10).collect::<Vec<_>>());
        let mut game = crate::game::Game::new(chart);
        for key in "sdfklzxcnm".chars() {
            let lane = crate::runtime::lane_for_key(key, &game.chart().keys).unwrap();
            game.hit(lane, 2000.0);
        }
        assert_eq!(game.combo, 10);
    }

    #[test]
    fn metadata_lane_count_matches_materialized_notes() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        let cases = [
            ("long note", "#00111:01\n#00159:0101", 7),
            ("empty channel", "#00111:01\n#00119:00", 4),
            ("unpaired long note", "#00111:01\n#00159:01", 4),
            ("split long pair", "#00159:01\n#00259:01", 7),
            ("long note DP", "#00159:0101\n#00169:0101", 14),
            ("empty P2", "#00119:01\n#00129:00", 7),
            ("asymmetric DP", "#00111:01\n#00129:01", 11),
            ("mine", "#00111:01\n#001D9:01", 7),
            ("P2 mine only", "#00119:01\n#001E9:01", 14),
            ("invalid slot", "#00111:01\n#00119:!!", 4),
            ("invisible P2 channel", "#00111:01\n#00101:01\n#00149:01", 4),
            ("LNOBJ DP", "#LNOBJ ZZ\n#00119:01ZZ\n#00129:01ZZ", 14),
        ];
        for (name, channels, expected) in cases {
            std::fs::write(&path, format!("#BPM 120\n{channels}\n")).unwrap();
            let meta = read_meta(&path).unwrap();
            let chart = load(&path, 0.0).unwrap();
            assert_eq!(chart.lane_count, expected, "{name}");
            assert_eq!(meta.lane_count, chart.lane_count, "{name}");
        }
    }

    #[test]
    fn metadata_preserves_timing_validation() {
        let dir = tempdir();
        let path = dir.join("invalid.bms");
        for channels in [
            "#BPM 0",
            "#BPM 1e-308\n#00102:100",
            "#BPM 120\n#BPM01 1e-308\n#00108:01\n#00102:100",
        ] {
            std::fs::write(&path, channels).unwrap();
            assert!(load_with_seed(&path, 0.0, 0).is_err(), "{channels}");
            assert!(read_meta_with_seed(&path, 0).is_err(), "{channels}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metadata_skips_bgm_and_opposite_side_slots_during_lane_detection() {
        let dir = tempdir();
        let path = dir.join("dense-bgm.bms");
        for count in [1, 10_000] {
            let bgm = "01".repeat(count);
            std::fs::write(&path, format!("#BPM 120\n#00101:{bgm}\n#00111:01\n")).unwrap();
            DECODED_SLOTS.with(|slots| slots.set(0));
            assert_eq!(read_meta_with_seed(&path, 0).unwrap().lane_count, 4);
            // Only the P1 slot is decoded.
            DECODED_SLOTS.with(|slots| assert_eq!(slots.get(), 1));
            assert_eq!(load_with_seed(&path, 0.0, 0).unwrap().lane_count, 4);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn loading_decodes_each_slot_of_a_dense_note_row_once() {
        let dir = tempdir();
        let path = dir.join("dense-notes.bms");
        let empty_slots = "00".repeat(9_999);
        std::fs::write(
            &path,
            format!("#BPM 60\n#BASE 62\n#00111:{empty_slots}0a\n"),
        )
        .unwrap();

        DECODED_SLOTS.with(|slots| slots.set(0));
        let chart = load_with_seed(&path, 0.0, 0).unwrap();
        DECODED_SLOTS.with(|slots| assert_eq!(slots.get(), 10_000));
        assert_eq!(chart.notes.len(), 1);
        assert_eq!(chart.notes[0].keysound, Some(36));
        assert!((chart.notes[0].time_ms - 7999.6).abs() < 1e-6);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn loading_decodes_bgm_and_note_slots_once_as_bgm_size_grows() {
        let dir = tempdir();
        let path = dir.join("dense-bgm-load.bms");
        for count in [1, 10_000] {
            let bgm = "01".repeat(count);
            // Single-play chart: no P2 channels present.
            std::fs::write(&path, format!("#BPM 120\n#00101:{bgm}\n#00111:01\n")).unwrap();
            DECODED_SLOTS.with(|slots| slots.set(0));
            let chart = load_with_seed(&path, 0.0, 0).unwrap();
            DECODED_SLOTS.with(|slots| assert_eq!(slots.get(), count + 1));
            assert_eq!(chart.bgm.len(), count);
            assert_eq!(chart.notes.len(), 1);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn single_play_load_keeps_bgm_multiplicity_and_dedupes_every_note_kind() {
        let dir = tempdir();
        let path = dir.join("dedup-sp.bms");
        std::fs::write(
            &path,
            "\
#TITLE SP
#BPM 120
#00101:0102030405060708
#00111:0100
#00111:0200
#00131:0100
#00131:0200
#00152:0100
#00152:0200
#00152:0009
#001D1:0100
#001D1:0200
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(
            chart.bgm.iter().map(|e| e.keysound).collect::<Vec<_>>(),
            (1..=8).collect::<Vec<_>>(),
            "BGM keeps every slot; duplicate-note merging never touches channel 01"
        );
        assert_eq!(
            chart.notes.len(),
            2,
            "the duplicate definitions each collapse to a single note"
        );
        let plain = chart
            .notes
            .iter()
            .find(|n| n.end_ms.is_none())
            .expect("deduplicated plain note");
        assert_eq!(plain.lane, 0);
        assert_eq!(
            plain.keysound,
            Some(2),
            "the later definition wins the duplicate slot"
        );
        let long = chart
            .notes
            .iter()
            .find(|n| n.end_ms.is_some())
            .expect("long note survives the duplicate start");
        assert_eq!(long.lane, 1);
        assert_eq!(long.keysound, Some(2));
        assert_eq!(chart.invisible_notes.len(), 1);
        assert_eq!(chart.invisible_notes[0].keysound, 2);
        assert_eq!(chart.mines.len(), 1);
        assert_eq!(chart.mines[0].damage, 2);
    }

    #[test]
    fn double_play_load_keeps_bgm_multiplicity_and_dedupes_every_p2_note_kind() {
        let dir = tempdir();
        let path = dir.join("dedup-dp.bms");
        std::fs::write(
            &path,
            "\
#TITLE DP
#PLAYER 2
#BPM 120
#00101:0102030405060708
#00111:01
#00121:0100
#00121:0200
#00141:0100
#00141:0200
#00162:0100
#00162:0200
#00162:0009
#001E1:0100
#001E1:0200
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(
            chart.bgm.iter().map(|e| e.keysound).collect::<Vec<_>>(),
            (1..=8).collect::<Vec<_>>()
        );
        assert_eq!(
            chart.notes.len(),
            3,
            "P2 pool is drained into the main pool"
        );
        let plain_p2 = chart
            .notes
            .iter()
            .find(|n| n.end_ms.is_none() && n.keysound == Some(2))
            .expect("deduplicated P2 plain note");
        assert_eq!(plain_p2.keysound, Some(2));
        let long_p2 = chart
            .notes
            .iter()
            .find(|n| n.end_ms.is_some())
            .expect("P2 long note survives the duplicate start");
        assert_eq!(long_p2.keysound, Some(2));
        assert_eq!(chart.mines.len(), 1);
        assert_eq!(chart.mines[0].damage, 2);
        assert_eq!(chart.invisible_notes.len(), 1);
        assert_eq!(chart.invisible_notes[0].keysound, 2);
    }

    #[test]
    fn metadata_never_materializes_gameplay_as_note_counts_grow() {
        let dir = tempdir();
        let path = dir.join("dense.bms");
        for count in [1, 100, 10_000] {
            let slots = "01".repeat(count);
            std::fs::write(
                &path,
                format!(
                    "#BPM 120\n#00111:{slots}\n#00131:{slots}\n#00151:{slots}\n#001D1:{slots}\n"
                ),
            )
            .unwrap();
            MATERIALIZATION_CALLS.with(|calls| calls.set(0));
            read_meta_with_seed(&path, 0).unwrap();
            MATERIALIZATION_CALLS.with(|calls| assert_eq!(calls.get(), 0));
            load_with_seed(&path, 0.0, 0).unwrap();
            MATERIALIZATION_CALLS.with(|calls| assert_eq!(calls.get(), 2));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metadata_occupancy_matches_loading_across_bms_formats() {
        let dir = tempdir();
        let cases = [
            "#00111:01\n#00129:01",
            "#00159:01\n#00159:02", // Duplicate endpoints must not form a pair.
            "#00159:01\n#00259:01\n#00166:0101",
            "#LNTYPE 2\n#00159:01\n#00169:01",
            "#BASE 62\n#00159:zzzz\n#001E6:01",
            "#00139:01\n#00149:01",
            "#PLAYER 3\n#00111:01\n#00169:0101",
            "#00156:01\n#00156:0001\n#001E9:01",
            "#00162:0101\n#001E5:01",
        ];
        for extension in ["bms", "bml", "bme", "pms"] {
            let path = dir.join(format!("song.{extension}"));
            for channels in cases {
                std::fs::write(&path, format!("#BPM 120\n{channels}\n")).unwrap();
                let meta = read_meta_with_seed(&path, 0).unwrap();
                let chart = load_with_seed(&path, 0.0, 0).unwrap();
                assert_eq!(meta.lane_count, chart.lane_count, "{extension}: {channels}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn load_leaves_p2_pools_empty_for_single_play_charts() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "\
#TITLE SP
#BPM 60
#00111:0100
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.lane_count, 4, "single play keeps a single lane width");
        assert_eq!(chart.notes.len(), 1);
        assert!(chart.mines.is_empty());
    }

    #[test]
    fn bga_channel_to_layer_covers_the_documented_channels() {
        assert_eq!(bga_channel_to_layer("04"), Some(BgaLayer::Base));
        assert_eq!(bga_channel_to_layer("06"), Some(BgaLayer::Poor));
        assert_eq!(bga_channel_to_layer("07"), Some(BgaLayer::Overlay));
        assert_eq!(bga_channel_to_layer("05"), None);
        assert_eq!(bga_channel_to_layer("11"), None);
    }

    #[test]
    fn header_pass_absorbs_bmp_definitions() {
        let mut p = HeaderPass::default();
        p.absorb("BMP01 cover.png").unwrap();
        p.absorb("BMPZZ  scene.mp4  ").unwrap();
        assert_eq!(p.bmp_defs.get(&1).unwrap(), "cover.png");
        assert_eq!(p.bmp_defs.get(&1295).unwrap(), "scene.mp4");
    }

    #[test]
    fn volume_events_use_hex_skip_rests_and_follow_the_timeline() {
        let dir = tempdir();
        let path = dir.join("volume.bms");
        std::fs::write(&path, "#BPM 120\n#STOP01 192\n#00109:01\n#00103:003C\n#00102:0.5\n#00298:ff\n#00197:004000GG\n#00198:0080\n").unwrap();
        let chart = load(&path, 100.0).unwrap();
        assert_eq!(chart.volume_events.len(), 3);
        let events = &chart.volume_events;
        assert_eq!(events[0].target, VolumeTarget::Bgm);
        assert_eq!(events[0].volume, 64);
        assert_eq!(events[0].time_ms, 4350.0);
        assert_eq!(events[1].target, VolumeTarget::Key);
        assert_eq!(events[1].volume, 128);
        assert_eq!(events[1].time_ms, 4600.0);
        assert_eq!(events[2].volume, 255);
        assert_eq!(events[2].time_ms, 5600.0);
    }

    #[test]
    fn load_records_bga_events_from_channels_04_06_07() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "\
#TITLE Bga
#BPM 60
#BMP01 cover.png
#BMP02 poor.png
#BMP03 layer.png
#00104:01
#00106:02
#00107:03
#00111:0100
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.bga.len(), 3);
        let layers: Vec<_> = chart.bga.iter().map(|e| e.layer).collect();
        assert!(layers.contains(&BgaLayer::Base));
        assert!(layers.contains(&BgaLayer::Poor));
        assert!(layers.contains(&BgaLayer::Overlay));
    }

    #[test]
    fn resolve_bmp_paths_falls_back_to_alternate_extensions() {
        let dir = tempdir();
        std::fs::write(dir.join("cover.jpg"), b"").unwrap();
        let defs: HashMap<u32, String> = [(1u32, "cover.png".to_string())].into();
        let out = resolve_bmp_paths(&AssetIndex::new(&dir), &defs);
        assert_eq!(out.get(&1).unwrap(), &dir.join("cover.jpg"));
    }

    #[test]
    fn resolve_control_flow_passes_through_when_no_directives() {
        let text = "#TITLE Plain\n#BPM 130\n";
        assert_eq!(resolve_control_flow(text, 0), "#TITLE Plain\n#BPM 130\n");
    }

    #[test]
    fn resolve_control_flow_keeps_the_matching_setrandom_branch() {
        let text = "\
#SETRANDOM 2
#IF 1
#TITLE Never
#ENDIF
#IF 2
#TITLE Chosen
#ENDIF
";
        let out = resolve_control_flow(text, 0);
        assert!(out.contains("#TITLE Chosen"));
        assert!(!out.contains("#TITLE Never"));
    }

    #[test]
    fn resolve_control_flow_else_fires_when_no_prior_branch_matched() {
        let text = "\
#SETRANDOM 5
#IF 1
#TITLE A
#ELSEIF 2
#TITLE B
#ELSE
#TITLE Default
#ENDIF
";
        let out = resolve_control_flow(text, 0);
        assert!(out.contains("#TITLE Default"));
        assert!(!out.contains("#TITLE A"));
        assert!(!out.contains("#TITLE B"));
    }

    #[test]
    fn resolve_control_flow_drops_if_blocks_when_random_never_ran() {
        let text = "\
#IF 1
#TITLE Should not be included
#ENDIF
#TITLE Always
";
        let out = resolve_control_flow(text, 0);
        assert!(!out.contains("Should not be included"));
        assert!(out.contains("#TITLE Always"));
    }

    #[test]
    fn resolve_control_flow_supports_nested_ifs() {
        let text = "\
#SETRANDOM 1
#IF 1
#SETRANDOM 3
#IF 3
#TITLE Inner
#ENDIF
#ENDIF
";
        let out = resolve_control_flow(text, 0);
        assert!(out.contains("#TITLE Inner"));
    }

    #[test]
    fn metadata_and_loading_use_the_same_random_headers_and_channels() {
        let bytes = b"\
#BPM 120
#RANDOM 2
#IF 1
#TITLE First branch
#PREVIEW first.ogg
#00111:01
#ELSE
#TITLE Second branch
#PREVIEW second.ogg
#00118:0101
#ENDIF
";
        let path = Path::new("random.bms");
        let mut seen = HashSet::new();
        for seed in 0..32 {
            let (meta, preview, draws_random) = parse_meta(path, bytes, seed).unwrap();
            let chart = load_bytes(path, bytes, 0.0, seed).unwrap();
            let (expected_preview, expected_notes) = match meta.title.as_str() {
                "First branch" => ("first.ogg", 1),
                "Second branch" => ("second.ogg", 2),
                title => panic!("Unexpected title: {title}"),
            };
            assert!(draws_random);
            assert_eq!(meta.random_seed, seed);
            assert_eq!(chart.title, meta.title);
            assert_eq!(preview.as_deref(), Some(expected_preview));
            assert_eq!(chart.notes.len(), expected_notes);
            seen.insert(meta.title);
        }
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn deeply_nested_branches_resolve_for_metadata_and_loading() {
        let depth = 512;
        let text = [
            "#SETRANDOM 1\n".to_owned(),
            "#IF 1\n#SETSWITCH 1\n#CASE 1\n".repeat(depth),
            "Active branch content\n".repeat(depth),
            "#TITLE Deep branch\n#BPM 120\n#00111:01\n".to_owned(),
            "#SKIP\n#TITLE Skipped branch\n#ENDSW\n#ELSE\n#TITLE Inactive branch\n#ENDIF\n"
                .repeat(depth),
            "#ARTIST After branches\n".to_owned(),
        ]
        .concat();
        let path = Path::new("deep.bms");
        // Each line can read both stack tops and update at most one of them.
        let max_frame_reads = 3 * text.lines().count();
        BRANCH_FRAME_READS.set(0);
        let (meta, _, _) = parse_meta(path, text.as_bytes(), 0).unwrap();
        let metadata_reads = BRANCH_FRAME_READS.replace(0);
        assert!(
            (1..=max_frame_reads).contains(&metadata_reads),
            "metadata parsing accessed {metadata_reads} branch frames, expected 1..={max_frame_reads}"
        );

        let chart = load_bytes(path, text.as_bytes(), 0.0, 0).unwrap();
        let loading_reads = BRANCH_FRAME_READS.replace(0);
        assert!(
            (1..=max_frame_reads).contains(&loading_reads),
            "chart loading accessed {loading_reads} branch frames, expected 1..={max_frame_reads}"
        );

        assert_eq!(meta.title, "Deep branch");
        assert_eq!(chart.title, meta.title);
        assert_eq!(meta.artist, "After branches");
        assert_eq!(chart.artist, meta.artist);
        assert_eq!(chart.notes.len(), 1);
    }

    #[test]
    fn switch_selects_cases_with_skip_and_fallthrough() {
        let branches = "\
#CASE 1
#00111:01
#SKIP
#CASE 2
#00112:02
#CASE 3
#00113:03
#SKIP
#DEF
#00114:04
#ENDSW
#TITLE After
";
        for (pick, expected) in [
            (1, "#00111:01\n"),
            (2, "#00112:02\n#00113:03\n"),
            (3, "#00113:03\n"),
            (4, "#00114:04\n"),
        ] {
            let text = format!("#SETSWITCH {pick}\n{branches}");
            assert_eq!(
                resolve_control_flow(&text, 0),
                format!("{expected}#TITLE After\n")
            );
        }
    }

    #[test]
    fn load_switch_keeps_only_selected_notes_and_metadata() {
        let dir = tempdir();
        let path = dir.join("switch.bms");
        std::fs::write(
            &path,
            "\
#BPM 120
#SETSWITCH 2
#CASE 1
#TITLE Hidden
#00111:01
#SKIP
#CASE 2
#TITLE Chosen
#00112:02
#SKIP
#DEF
#TITLE Default
#00113:03
#ENDSW
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.notes.len(), 1);
        assert_eq!(chart.notes[0].keysound, Some(2));
        assert_eq!(read_meta(&path).unwrap().title, "Chosen");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn switch_falls_through_default_until_endsw() {
        let text = "\
#SETSWITCH 2
#CASE 2
#TITLE Chosen
#DEF
#ARTIST Default
#SKIP
#CASE 3
#BPM 150
#ENDSW
";
        assert_eq!(
            resolve_control_flow(text, 0),
            "#TITLE Chosen\n#ARTIST Default\n#BPM 150\n"
        );
    }

    #[test]
    fn switch_random_choice_is_deterministic_and_in_range() {
        let text = "\
#SWITCH 3
#CASE 1
#TITLE A
#SKIP
#CASE 2
#TITLE B
#SKIP
#CASE 3
#TITLE C
#SKIP
#DEF
#TITLE Invalid
#ENDSW
";
        for seed in 0..32 {
            let out = resolve_control_flow(text, seed);
            assert_eq!(out, resolve_control_flow(text, seed));
            assert!(["#TITLE A\n", "#TITLE B\n", "#TITLE C\n"].contains(&out.as_str()));
        }
    }

    #[test]
    fn switches_nest_with_random_and_if_in_both_directions() {
        let text = "\
#RANDOM 1
#IF 1
#SETSWITCH 2
#CASE 1
#SETSWITCH 1
#CASE 1
#TITLE Hidden switch
#ENDSW
#SETRANDOM 9
#CASE 2
#IF 9
#TITLE Hidden random
#ELSE
#TITLE Chosen
#ENDIF
#IF 9
#SKIP
#ENDIF
#SETSWITCH 1
#CASE 1
#ARTIST Nested
#SKIP
#DEF
#ARTIST Hidden default
#ENDSW
#BPM 150
#SKIP
#CASE 3
#TITLE Hidden case
#ENDSW
#ELSE
#SETSWITCH 1
#CASE 1
#TITLE Hidden if
#ENDSW
#ENDIF
#TITLE After
";
        assert_eq!(
            resolve_control_flow(text, 0),
            "#TITLE Chosen\n#ARTIST Nested\n#BPM 150\n#TITLE After\n"
        );
    }

    #[test]
    fn switch_directives_are_case_insensitive_and_ignore_invalid_ranges() {
        let text = "\
#switch 0
#case 1
#TITLE Invalid
#def
#TITLE Invalid default
#endsw
#setswitch 1
#case 1
#TITLE Chosen
#skip
#def
#TITLE Hidden
#endsw
";
        assert_eq!(resolve_control_flow(text, 0), "#TITLE Chosen\n");
    }

    #[test]
    fn switch_branches_preserve_and_restore_random_scopes() {
        let text = "\
#SETRANDOM 2
#SETSWITCH 1
#CASE 2
#RANDOM 3
#ENDRANDOM
#CASE 1
#RANDOM 1
#IF 1
Inner
#ENDIF
#ENDRANDOM
#IF 2
Outer
#ENDIF
#SKIP
#CASE 3
#ENDRANDOM
#ENDSW
#IF 2
After
#ENDIF
#ENDRANDOM
";
        assert_eq!(resolve_control_flow(text, 0), "Inner\nOuter\nAfter\n");
    }

    #[test]
    fn resolve_control_flow_restores_outer_random_after_nested_scope() {
        let text = "\
#RANDOM 2
#IF 1
#RANDOM 3
#IF 1
Inner
#ELSEIF 2
Inner
#ELSE
Inner
#ENDIF
#ENDRANDOM
#ENDIF
#IF 2
Outer two
#ELSEIF 1
Outer one
#ENDIF
";
        (0u64..64).for_each(|seed| {
            let mut rng = seed.wrapping_add(RNG_OFFSET);
            let expected = match xorshift_pick(&mut rng, 2) {
                1 => "Inner\nOuter one\n",
                _ => "Outer two\n",
            };
            assert_eq!(resolve_control_flow(text, seed), expected, "seed {seed}");
        });
    }

    #[test]
    fn resolve_control_flow_ignores_random_scopes_in_skipped_branches() {
        let text = "\
#RANDOM 1
#IF 2
#RANDOM 3
#SETRANDOM 2
#ENDRANDOM
#ENDRANDOM
#ENDIF
#IF 1
Outer
#ENDIF
#ENDRANDOM
";
        assert_eq!(resolve_control_flow(text, 0), "Outer\n");
    }

    #[test]
    fn resolve_control_flow_keeps_latest_pick_without_endrandom() {
        let text = "\
#RANDOM 1
#IF 1
#SETRANDOM 2
#ENDIF
#IF 2
Latest
#ENDIF
#RANDOM 1
#IF 1
Next
#ENDIF
";
        assert_eq!(resolve_control_flow(text, 0), "Latest\nNext\n");
    }

    #[test]
    fn resolve_control_flow_endrandom_restores_setrandom_and_clears_last_pick() {
        let text = "\
#SETRANDOM 2
#RANDOM 1
#IF 1
Inner
#ENDIF
#ENDRANDOM
#IF 2
Outer
#ENDIF
#ENDRANDOM
#ENDRANDOM
#IF 2
Unexpected
#ENDIF
Always
";
        assert_eq!(resolve_control_flow(text, 0), "Inner\nOuter\nAlways\n");
    }

    #[test]
    fn xorshift_pick_stays_in_range_and_is_deterministic_for_a_seed() {
        let mut a = 12345u64;
        let mut b = 12345u64;
        for _ in 0..50 {
            let x = xorshift_pick(&mut a, 10);
            let y = xorshift_pick(&mut b, 10);
            assert_eq!(x, y);
            assert!((1..=10).contains(&x));
        }
    }

    #[test]
    fn mine_channel_to_lane_mirrors_the_regular_visible_channel_map() {
        assert_eq!(mine_channel_to_lane("D1"), Some(0));
        assert_eq!(mine_channel_to_lane("D5"), Some(4));
        assert_eq!(mine_channel_to_lane("D8"), Some(5));
        assert_eq!(mine_channel_to_lane("D9"), Some(6));
        assert_eq!(mine_channel_to_lane("D6"), Some(7));
        assert_eq!(mine_channel_to_lane("11"), None);
    }

    #[test]
    fn load_extracts_mines_from_channel_d1() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        // BPM 60 → 4000ms/measure. Slot 0 (00 = no mine), slot 1 (base-36 64 = 220
        // damage). Also a regular note in channel 11 so lane 0 counts.
        std::fs::write(
            &path,
            "\
#TITLE Miner
#BPM 60
#001D1:0064
#00111:0100
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.mines.len(), 1);
        assert_eq!(chart.mines[0].lane, 0);
        assert_eq!(chart.mines[0].damage, 220);
        assert!((chart.mines[0].time_ms - 6000.0).abs() < 1e-6);
    }

    #[test]
    fn load_drops_mines_whose_lane_is_above_the_detected_lane_count() {
        // Only lane 0 is used by real notes, so lane_count clamps to 4.
        // A mine on channel D9 (lane 6) should be dropped.
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "\
#TITLE OobMine
#BPM 60
#00111:0100
#001D9:0064
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        // lane_count is 4 → the mine on lane 6 is filtered.
        assert!(chart.mines.iter().all(|m| m.lane < chart.lane_count));
    }

    #[test]
    fn long_channel_to_lane_mirrors_the_regular_visible_channel_map() {
        assert_eq!(long_channel_to_lane("51"), Some(0));
        assert_eq!(long_channel_to_lane("55"), Some(4));
        assert_eq!(long_channel_to_lane("58"), Some(5));
        assert_eq!(long_channel_to_lane("59"), Some(6));
        assert_eq!(long_channel_to_lane("56"), Some(7));
        assert_eq!(long_channel_to_lane("11"), None);
    }

    #[test]
    fn header_pass_absorbs_lnobj_and_lntype() {
        let mut p = HeaderPass::default();
        p.absorb("LNOBJ ZZ").unwrap();
        p.absorb("LNTYPE 2").unwrap();
        assert_eq!(p.lnobj, Some(1295));
        assert_eq!(p.lntype, 2);
    }

    #[test]
    fn header_pass_clamps_lntype_to_supported_variants() {
        let mut p = HeaderPass::default();
        p.absorb("LNTYPE 9").unwrap();
        assert_eq!(p.lntype, 1, "unsupported LN types fall back to the default");
    }

    #[test]
    fn load_pairs_channel_51_slots_into_long_notes() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        // BPM 60 → 4000ms/measure. On channel 51 (LN lane 0), slot 0 (start)
        // and slot 2 (end) of measure 1: LN from 4000ms to 6000ms.
        std::fs::write(
            &path,
            "\
#TITLE LNPair
#BPM 60
#00151:01000100
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.notes.len(), 1);
        assert_eq!(chart.notes[0].lane, 0);
        assert!((chart.notes[0].time_ms - 4000.0).abs() < 1e-6);
        assert_eq!(chart.notes[0].end_ms, Some(6000.0));
    }

    #[test]
    fn load_promotes_lnobj_terminator_into_an_ln_end() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        // BPM 60 → 4000ms/measure. Slot 0 uses WAV01 (LN start), slot 2 uses
        // WAV ZZ which matches #LNOBJ → LN terminator. Result: one LN.
        std::fs::write(
            &path,
            "\
#TITLE LNObj
#BPM 60
#LNOBJ ZZ
#00111:010000ZZ
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.notes.len(), 1);
        assert!((chart.notes[0].time_ms - 4000.0).abs() < 1e-6);
        assert_eq!(chart.notes[0].end_ms, Some(7000.0));
    }

    #[test]
    fn load_discards_unpaired_visible_lnobj_terminators() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        for (rows, start_ms, end_ms, keysound) in [
            ("#00111:ZZ\n#00211:01ZZ\n", 4000.0, 5000.0, 1),
            ("#00111:01ZZZZ00\n", 2000.0, 2500.0, 1),
            ("#00111:ZZ\n#00251:ZZ01\n", 4000.0, 5000.0, 1295),
        ] {
            std::fs::write(&path, format!("#BPM 120\n#LNOBJ ZZ\n{rows}")).unwrap();
            let chart = load(&path, 0.0).unwrap();
            assert_eq!(chart.notes.len(), 1, "{rows}");
            let note = &chart.notes[0];
            assert_eq!(note.time_ms, start_ms);
            assert_eq!(note.end_ms, Some(end_ms));
            assert_eq!(note.keysound, Some(keysound));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn load_schedules_notes_and_bgm_before_coincident_stops() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        [
            ("#STOP01 48\n#00109:01\n", 3500.0, 4500.0),
            (
                "#STOP01 48\n#BPM01 240\n#00109:01\n#00108:01\n#STP 001.000 125\n#STP 001.000 375\n",
                3250.0,
                3750.0,
            ),
        ]
        .iter()
        .for_each(|(timing, later_ms, next_measure_ms)| {
            std::fs::write(
                &path,
                format!("#BPM 120\n{timing}#00111:0101\n#00101:0101\n#00211:01\n"),
            )
            .unwrap();
            let chart = load(&path, 0.0).unwrap();
            let times: Vec<_> = chart.notes.iter().map(|note| note.time_ms).collect();
            assert_eq!(times, vec![2000.0, *later_ms, *next_measure_ms]);
            let bgm: Vec<_> = chart.bgm.iter().map(|event| event.time_ms).collect();
            assert_eq!(bgm, vec![2000.0, *later_ms]);
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn load_schedules_long_note_endpoints_before_coincident_stops() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        [
            "#00151:0101\n#00152:0001\n#00252:01\n",
            "#LNOBJ ZZ\n#00111:01ZZ\n#00112:0001\n#00212:ZZ\n",
        ]
        .iter()
        .for_each(|notes| {
            std::fs::write(&path, format!("#BPM 120\n#STOP01 48\n#00109:0101\n{notes}")).unwrap();
            let chart = load(&path, 0.0).unwrap();
            let endpoints: Vec<_> = chart
                .notes
                .iter()
                .map(|note| (note.time_ms, note.end_ms))
                .collect();
            assert_eq!(
                endpoints,
                vec![(2000.0, Some(3500.0)), (3500.0, Some(5000.0))]
            );
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn load_applies_channel_09_stop_to_note_timing() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        // BPM 120 → 2000ms/measure. STOP 96 = 2 beats = 1000ms at 120 BPM.
        // Note in measure 2 should be shifted by 1000ms compared to no-stop.
        std::fs::write(
            &path,
            "\
#TITLE Stopper
#BPM 120
#STOP01 96
#00109:01
#00211:0100
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.notes.len(), 1);
        // No stop would put the note at 4000ms; with a 1000ms stop it lands at 5000ms.
        assert!((chart.notes[0].time_ms - 5000.0).abs() < 1e-6);
    }

    #[test]
    fn load_applies_stp_at_mid_measure() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "#BPM 120\n#STP 002.500 1000\n#00211:01010101\n#00311:01\n",
        )
        .unwrap();
        let chart = load(&path, 250.0).unwrap();
        let times: Vec<_> = chart.notes.iter().map(|note| note.time_ms).collect();
        assert_eq!(times, vec![4250.0, 4750.0, 5250.0, 6750.0, 7250.0]);
    }

    #[test]
    fn load_pms_combines_stp_with_extended_bpm() {
        let dir = tempdir();
        let path = dir.join("song.pms");
        std::fs::write(
            &path,
            "#BPM 120\n#EXBPM01 240\n#STP 002.500 1000\n#00208:0001\n#00222:0101\n#00325:01\n",
        )
        .unwrap();
        let chart = load(&path, 250.0).unwrap();
        assert_eq!(chart.lane_count, 9);
        let notes: Vec<_> = chart
            .notes
            .iter()
            .map(|note| (note.lane, note.time_ms))
            .collect();
        assert_eq!(notes, vec![(5, 4250.0), (5, 5250.0), (8, 6750.0)]);
        assert_eq!(chart.duration_ms, 10250.0);
    }

    #[test]
    fn stp_combines_with_bpm_changes_and_tick_stops() {
        let mut pass = HeaderPass::default();
        pass.absorb("BPM 120").unwrap();
        pass.absorb("STOP01 48").unwrap();
        pass.absorb("stp 002.500 1000").unwrap();
        pass.absorb("STP 002.500 250").unwrap();
        let raw = vec![
            (2, "03".into(), "00F0".into()),
            (2, "09".into(), "0001".into()),
        ];
        let (timeline, _, _) = collect_chart_sides(&raw, &pass, 0.0, false, false).unwrap();
        assert_eq!(timeline.time_at(2, 0.25), 4500.0);
        assert_eq!(timeline.time_at(2, 0.5), 5000.0);
        assert_eq!(timeline.time_at(2, 0.75), 6750.0);
        assert_eq!(timeline.time_at(3, 0.0), 7000.0);
    }

    #[test]
    fn stp_combines_with_case_sensitive_base62_timing_references() {
        let text =
            "#BASE 62\n#BPM 120\n#BPM0A 60\n#BPM0a 240\n#STOP0A 192\n#STOP0a 48\n#STP 002.500 1000";
        let mut pass = HeaderPass::for_text(text);
        header_lines(text).for_each(|line| pass.absorb(line).unwrap());
        let raw = vec![
            (2, "08".into(), "000a".into()),
            (2, "09".into(), "000a".into()),
        ];
        let (timeline, _, _) = collect_chart_sides(&raw, &pass, 0.0, false, false).unwrap();
        assert_eq!(timeline.time_at(2, 0.25), 4500.0);
        assert_eq!(timeline.time_at(2, 0.5), 5000.0);
        assert_eq!(timeline.time_at(3, 0.0), 6750.0);
    }

    #[test]
    fn load_includes_stp_after_last_note_in_duration() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(&path, "#BPM 120\n#00011:01\n#STP 002.500 1000\n").unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.duration_ms, 9500.0);
    }

    #[test]
    fn stp_ignores_invalid_positions_and_durations() {
        [
            "",
            "002.500",
            "002.500 0",
            "002.500 -1000",
            "002.500 NaN",
            "002.500 inf",
            "002.500 1000 extra",
            "002.1000 1000",
            "002.abc 1000",
            "-02.500 1000",
            "002500 1000",
        ]
        .iter()
        .for_each(|value| assert!(parse_stp(value).is_none(), "{value}"));
        let event = parse_stp("002.000 12.5").unwrap();
        assert_eq!(event.measure, 2);
        assert_eq!(event.frac, 0.0);
        assert!(matches!(event.kind, TimingEventKind::StopMs(12.5)));
    }

    #[test]
    fn header_pass_absorbs_bpm_definitions() {
        let mut p = HeaderPass::default();
        p.absorb("BPM01 175.5").unwrap();
        p.absorb("BPMZZ 60").unwrap();
        p.absorb("BPM02 -20").unwrap();
        assert_eq!(p.bpm_defs.get(&1), Some(&175.5));
        assert_eq!(p.bpm_defs.get(&1295), Some(&60.0));
        assert!(
            !p.bpm_defs.contains_key(&2),
            "non-positive BPM is silently ignored, not an error"
        );
    }

    #[test]
    fn header_pass_absorbs_exbpm_definitions_as_bpm_aliases() {
        let mut p = HeaderPass::default();
        p.absorb("EXBPM01 180").unwrap();
        p.absorb("exbpmZZ 60").unwrap();
        p.absorb("EXBPM02 -20").unwrap();
        p.absorb("EXBPM03 invalid").unwrap();
        p.absorb("EXBPM 240").unwrap();
        assert_eq!(p.bpm_defs.get(&1), Some(&180.0));
        assert_eq!(p.bpm_defs.get(&1295), Some(&60.0));
        assert!(
            !p.bpm_defs.contains_key(&2),
            "non-positive BPM is silently ignored, not an error"
        );
        assert!(
            !p.bpm_defs.contains_key(&3),
            "unparsable BPM is silently ignored, not an error"
        );
        assert_eq!(p.bpm_defs.len(), 2);
        assert_eq!(p.bpm, 130.0);
        p.absorb("BPM01 150").unwrap();
        assert_eq!(p.bpm_defs.get(&1), Some(&150.0));
        p.absorb("EXBPM01 180").unwrap();
        assert_eq!(p.bpm_defs.get(&1), Some(&180.0));
    }

    #[test]
    fn load_honors_a_channel_08_exbpm_change_mid_song() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "#BPM 120\n#EXBPM01 180\n#00108:01\n#00111:01\n#00211:01\n",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.notes.len(), 2);
        assert!((chart.notes[0].time_ms - 2000.0).abs() < 1e-6);
        assert!((chart.notes[1].time_ms - (2000.0 + 4.0 * 60_000.0 / 180.0)).abs() < 1e-6);
    }

    #[test]
    fn load_honors_a_channel_08_bpm_change_mid_song() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        // BPM starts at 120 (2000ms/measure). At the top of measure 1 we
        // switch to 240 via #BPM01. Note at measure 2 should therefore be at
        // 2000 (measure 0) + 1000 (measure 1 at 240) + 0 = 3000ms.
        std::fs::write(
            &path,
            "\
#TITLE BpmSwap
#BPM 120
#BPM01 240
#00108:01
#00211:0100
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.notes.len(), 1);
        assert!((chart.notes[0].time_ms - 3000.0).abs() < 1e-6);
    }

    #[test]
    fn collect_measure_scales_reads_channel_02_floats_and_drops_others() {
        let raw = vec![
            (0u32, "02".to_string(), "0.5".to_string()),
            (1u32, "11".to_string(), "0100".to_string()),
            (2u32, "02".to_string(), "1.25".to_string()),
            (3u32, "02".to_string(), "not a number".to_string()),
            (4u32, "02".to_string(), "-1".to_string()),
            (5u32, "02".to_string(), "150000".to_string()),
        ];
        let out = collect_measure_scales(&raw);
        assert_eq!(out.get(&0), Some(&0.5));
        assert_eq!(out.get(&2), Some(&1.25));
        assert!(!out.contains_key(&1));
        assert!(!out.contains_key(&3), "unparseable data is skipped");
        assert!(!out.contains_key(&4), "non-positive scale is skipped");
        assert!(
            !out.contains_key(&5),
            "wildly out-of-range values (non-standard extensions) are dropped"
        );
    }

    #[test]
    fn load_applies_measure_length_change_to_note_timing() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        // BPM 60 → base measure = 4000ms. Measure 1 is halved to 2000ms,
        // so the measure-2 note should land 2000ms after the measure-1 note
        // instead of the usual 4000ms.
        std::fs::write(
            &path,
            "\
#TITLE MeasureLen
#BPM 60
#00102:0.5
#00111:0100
#00211:0100
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.notes.len(), 2);
        assert!((chart.notes[0].time_ms - 4000.0).abs() < 1e-6);
        assert!((chart.notes[1].time_ms - 6000.0).abs() < 1e-6);
    }

    #[test]
    fn load_populates_rank_total_and_volwav() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "\
#TITLE Testing
#BPM 130
#RANK 2
#TOTAL 260.5
#VOLWAV 75
#00111:0100
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.rank, Some(2));
        assert_eq!(chart.total, Some(260.5));
        assert_eq!(chart.vol_wav, Some(75));
    }

    #[test]
    fn load_populates_optional_metadata_on_chart() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "\
#TITLE Testing
#SUBTITLE ~beta~
#ARTIST alice
#SUBARTIST bob
#GENRE electronic
#STAGEFILE cover.png
#BANNER banner.png
#BACKBMP background.bmp
#COMMENT Nice song!\x1b[2J\u{9b}\x07
#MAKER unhappychoice
#BPM 130
#00111:0100
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.subtitle, "~beta~");
        assert_eq!(chart.subartist, "bob");
        assert_eq!(chart.genre, "electronic");
        assert_eq!(chart.stagefile, "cover.png");
        assert_eq!(chart.banner, "banner.png");
        assert_eq!(chart.backbmp, "background.bmp");
        assert_eq!(chart.comment, "Nice song![2J");
        assert_eq!(chart.asset_dir, dir);
        let meta = read_meta(&path).unwrap();
        assert_eq!(meta.banner, chart.banner);
        assert_eq!(meta.comment, chart.comment);
        assert_eq!(chart.maker, "unhappychoice");
    }

    #[test]
    fn header_pass_defaults_bpm_to_130() {
        let p = HeaderPass::default();
        assert_eq!(p.bpm, 130.0);
    }

    #[test]
    fn header_pass_rejects_malformed_bpm_and_ignores_other_malformed_numbers() {
        let mut p = HeaderPass::default();
        assert!(p.absorb("BPM  not-a-number").is_err());
        p.absorb("PLAYLEVEL huh").unwrap();
        assert_eq!(p.bpm, 130.0);
        assert_eq!(p.playlevel, None);
    }

    #[test]
    fn mode_detection_combines_extension_player_and_channels() {
        let cases = [
            ("song.bms", None, "15", 5, false),
            ("song.bme", Some(1), "11", 7, false),
            ("song.BME", Some(3), "11", 7, true),
            ("song.bml", Some(3), "19", 7, true),
            ("song.bms", Some(3), "11", 5, true),
            ("song.bme", Some(2), "26", 7, true),
            ("song.bml", None, "56", 5, false),
            ("song.pms", Some(3), "16", 9, false),
        ];
        for (name, player, channel, keys_per_side, double_play) in cases {
            let raw = vec![(1, channel.to_string(), "0101".to_string())];
            let (_, acc, p2_acc) = collect_chart_sides(
                &raw,
                &HeaderPass::default(),
                0.0,
                false,
                is_pms(Path::new(name)),
            )
            .unwrap();
            assert_eq!(
                detect_mode(Path::new(name), player, &acc.occupancy, &p2_acc.occupancy),
                BmsMode {
                    keys_per_side,
                    double_play,
                    reserve_seven: name.to_ascii_lowercase().ends_with(".bme"),
                    declared_sides: !name.ends_with("pms") && matches!(player, Some(2 | 3)),
                },
                "{name}"
            );
        }
    }

    #[test]
    fn sparse_bme_uses_declared_sides_in_metadata_and_playback() {
        let dir = tempdir();
        let path = dir.join("sparse.bme");
        for (player, channels, expected) in [
            (1, "#00111:01", 7),
            (3, "#00111:01", 14),
            (3, "#00111:01\n#00121:01", 14),
            (2, "#00121:01", 14),
        ] {
            std::fs::write(&path, format!("#PLAYER {player}\n{channels}\n")).unwrap();
            let chart = load(&path, 0.0).unwrap();
            assert_eq!(chart.lane_count, expected);
            assert_eq!(read_meta(&path).unwrap().lane_count, expected);
            if channels.contains("21") {
                assert!(chart.notes.iter().any(|note| note.lane == 7));
            }
        }
    }

    #[test]
    fn bme_double_play_offsets_p2_keys_by_the_full_p1_width() {
        let dir = tempdir();
        let path = dir.join("double.bme");
        for (p1_channels, first, last) in [("", 7, 13), ("#00116:01\n", 8, 14)] {
            std::fs::write(
                &path,
                format!("#PLAYER 3\n{p1_channels}#00121:02\n#00129:03\n"),
            )
            .unwrap();
            let chart = load(&path, 0.0).unwrap();
            assert_eq!(chart.lane_count, last + 1);
            assert!(chart.notes.iter().any(|note| note.lane == first));
            assert!(chart.notes.iter().any(|note| note.lane == last));
        }
    }

    #[test]
    fn declared_modes_preserve_scratch_layouts_and_millisecond_stops() {
        let dir = tempdir();
        for (name, player, channels, count, notes_len, scratch_lanes) in [
            ("single.bme", 1, "#00116:01", 8, 1, vec![7]),
            ("double.bme", 3, "#00116:01\n#00126:02", 16, 2, vec![7, 15]),
            ("double.bms", 2, "#00116:01\n#00126:02", 12, 2, vec![5, 11]),
            (
                "extended.bms",
                3,
                "#00116:01\n#00129:02\n#00126:03",
                14,
                3,
                vec![5, 13],
            ),
        ] {
            let path = dir.join(name);
            std::fs::write(
                &path,
                format!("#BPM 60\n#PLAYER {player}\n#STP 001.000 500\n{channels}\n"),
            )
            .unwrap();
            let chart = load(&path, 0.0).unwrap();
            assert_eq!(chart.lane_count, count, "{name}");
            assert_eq!(read_meta(&path).unwrap().lane_count, count, "{name}");
            assert_eq!(
                chart.notes.len(),
                notes_len,
                "{name}: P2 pool is drained into the main pool"
            );
            scratch_lanes.iter().for_each(|lane| {
                assert!(
                    chart
                        .notes
                        .iter()
                        .any(|note| note.lane == *lane && (note.time_ms - 4000.0).abs() < 0.01),
                    "{name}: {lane}"
                );
            });
        }
    }

    #[test]
    fn sparse_dp_preserves_base62_invisible_notes_on_both_sides() {
        let dir = tempdir();
        let path = dir.join("sparse.bme");
        std::fs::write(
            &path,
            "#BASE 62\n#PLAYER 3\n#00111:01\n#00139:0a\n#00149:0A\n",
        )
        .unwrap();
        let chart = load_with_seed(&path, 0.0, 42).unwrap();
        assert_eq!(chart.lane_count, 14);
        assert_eq!(read_meta_with_seed(&path, 42).unwrap().lane_count, 14);
        assert_eq!(chart.invisible_notes.len(), 2);
        assert_eq!(chart.invisible_notes[0].lane, 6);
        assert_eq!(chart.invisible_notes[0].keysound, 36);
        assert_eq!(chart.invisible_notes[1].lane, 13);
        assert_eq!(chart.invisible_notes[1].keysound, 10);
    }

    #[test]
    fn header_pass_accepts_only_supported_player_values() {
        let mut pass = HeaderPass::default();
        assert_eq!(pass.player, None);
        for value in 1..=3 {
            pass.absorb(&format!("player {value}")).unwrap();
            assert_eq!(pass.player, Some(value));
        }
        for value in ["0", "4", "invalid"] {
            pass.absorb(&format!("PLAYER {value}")).unwrap();
            assert_eq!(pass.player, Some(3));
        }
    }

    #[test]
    fn lane_set_count_climbs_with_channel_max() {
        let mut s = LaneSet::default();
        s.observe_lane(0);
        s.observe_lane(1);
        // Only lanes 0..=1 seen so far → clamp down to the 4K keymap.
        assert_eq!(s.count(), 4);
        s.observe_lane(3);
        // Lane 3 pushes us out of pure 4K into the 5K keymap.
        assert_eq!(s.count(), 5);
        s.observe_lane(6);
        // Lane 6 is the seventh key column.
        assert_eq!(s.count(), 7);
    }

    #[test]
    fn load_resolves_windows_assets_and_preserves_exrank_events() {
        let dir = tempdir();
        std::fs::create_dir_all(dir.join("sub/nested")).unwrap();
        [
            "sub/kick.wav",
            "sub/nested/Snare.OGG",
            "Cover.PNG",
            "sub/Background.JPG",
        ]
        .iter()
        .for_each(|name| std::fs::write(dir.join(name), b"").unwrap());
        let chart_path = dir.join("chart.bms");
        std::fs::write(
            &chart_path,
            "#BPM 120\n#WAV01 SUB\\KICK.WAV\n#WAV02 SUB\\NESTED\\SNARE.WAV\n\
             #BMP01 cover.png\n#BMP02 SUB\\BACKGROUND.BMP\n\
             #DEFEXRANK 75\n#EXRANK01 50\n#001A0:01\n#00111:0102\n",
        )
        .unwrap();
        let chart = load(&chart_path, 0.0).unwrap();
        assert_eq!(chart.def_exrank, Some(75.0));
        assert_eq!(chart.exrank_defs.get(&1), Some(&50.0));
        assert_eq!(chart.exrank_events.len(), 1);
        assert_eq!(chart.exrank_events[0].time_ms, 2000.0);
        assert_eq!(chart.judgment_scale(1999.0), 0.75);
        assert_eq!(chart.judgment_scale(2000.0), 0.5);
        assert_eq!(
            chart.wav_paths.get(&1).map(|path| path.as_ref()),
            Some(dir.join("sub/kick.wav").as_path())
        );
        assert_eq!(
            chart.wav_paths.get(&2).map(|path| path.as_ref()),
            Some(dir.join("sub/nested/Snare.OGG").as_path())
        );
        assert_eq!(chart.bmp_paths.get(&1), Some(&dir.join("Cover.PNG")));
        assert_eq!(
            chart.bmp_paths.get(&2),
            Some(&dir.join("sub/Background.JPG"))
        );
    }

    #[test]
    fn load_pms_resolves_windows_assets_and_preserves_ninth_lane() {
        let dir = tempdir();
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/Kick.OGG"), b"").unwrap();
        std::fs::write(dir.join("assets/Cover.PNG"), b"").unwrap();
        let path = dir.join("chart.pms");
        std::fs::write(
            &path,
            "#BPM 120\n#WAV01 ASSETS\\KICK.WAV\n#BMP01 ASSETS\\COVER.BMP\n#00125:01\n",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.lane_count, 9);
        assert_eq!(chart.notes.len(), 1);
        assert_eq!(chart.notes[0].lane, 8);
        assert_eq!(chart.notes[0].keysound, Some(1));
        assert_eq!(
            chart.wav_paths.get(&1).map(|path| path.as_ref()),
            Some(dir.join("assets/Kick.OGG").as_path())
        );
        assert_eq!(chart.bmp_paths.get(&1), Some(&dir.join("assets/Cover.PNG")));
    }

    #[test]
    fn resolve_assets_normalizes_leading_current_directory_components() {
        let dir = tempdir();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        [
            "kick.wav",
            "Cover.PNG",
            "sub/Snare.OGG",
            "sub/Background.JPG",
        ]
        .iter()
        .for_each(|name| std::fs::write(dir.join(name), b"").unwrap());
        let assets = AssetIndex::new(&dir);
        ["./", ".\\", "././", ".\\.\\"].iter().for_each(|prefix| {
            let wavs = [
                (1, format!("{prefix}kick.wav")),
                (2, format!("{prefix}SUB\\SNARE.WAV")),
            ]
            .into();
            let bmps = [
                (1, format!("{prefix}cover.png")),
                (2, format!("{prefix}SUB\\BACKGROUND.BMP")),
            ]
            .into();
            let wav_paths = resolve_wavs(&assets, &wavs);
            let bmp_paths = resolve_bmp_paths(&assets, &bmps);
            assert_eq!(wav_paths.get(&1), Some(&dir.join("kick.wav")));
            assert_eq!(wav_paths.get(&2), Some(&dir.join("sub/Snare.OGG")));
            assert_eq!(bmp_paths.get(&1), Some(&dir.join("Cover.PNG")));
            assert_eq!(bmp_paths.get(&2), Some(&dir.join("sub/Background.JPG")));
        });
    }

    #[test]
    fn resolve_assets_prefers_requested_extension_over_fallback() {
        let dir = tempdir();
        ["Kick.WAV", "kick.ogg", "Cover.BMP", "cover.png"]
            .iter()
            .for_each(|name| std::fs::write(dir.join(name), b"").unwrap());
        let assets = AssetIndex::new(&dir);
        let wavs = [(1, "kick.wav".to_string())].into();
        let bmps = [(1, "cover.bmp".to_string())].into();
        assert_eq!(
            resolve_wavs(&assets, &wavs).get(&1),
            Some(&dir.join("Kick.WAV"))
        );
        assert_eq!(
            resolve_bmp_paths(&assets, &bmps).get(&1),
            Some(&dir.join("Cover.BMP"))
        );
    }

    #[test]
    fn resolve_assets_prefers_exact_case_when_names_collide() {
        let dir = tempdir();
        std::fs::write(dir.join("Kick.wav"), b"").unwrap();
        if dir.join("kick.wav").exists() {
            return;
        }
        std::fs::write(dir.join("kick.wav"), b"").unwrap();
        let defs = [(1, "kick.wav".to_string()), (2, "KICK.WAV".to_string())].into();
        let out = resolve_wavs(&AssetIndex::new(&dir), &defs);
        assert_eq!(out.get(&1), Some(&dir.join("kick.wav")));
        assert_eq!(out.get(&2), Some(&dir.join("Kick.wav")));
    }

    #[test]
    fn resolve_bmp_paths_does_not_fall_back_to_chart_directory() {
        let dir = tempdir();
        std::fs::write(dir.join("cover.jpg"), b"").unwrap();
        let defs = [(1, "sub/cover.bmp".to_string())].into();
        assert!(resolve_bmp_paths(&AssetIndex::new(&dir), &defs).is_empty());
    }

    #[test]
    fn resolve_wavs_returns_direct_match_when_file_exists() {
        let dir = tempdir();
        std::fs::write(dir.join("kick.wav"), b"").unwrap();
        let defs: HashMap<u32, String> = [(1u32, "kick.wav".to_string())].into();
        let out = resolve_wavs(&AssetIndex::new(&dir), &defs);
        assert_eq!(out.get(&1).unwrap(), &dir.join("kick.wav"));
    }

    #[test]
    fn resolve_wavs_tries_alternate_extensions_when_direct_missing() {
        let dir = tempdir();
        std::fs::write(dir.join("kick.ogg"), b"").unwrap();
        let defs: HashMap<u32, String> = [(1u32, "kick.wav".to_string())].into();
        let out = resolve_wavs(&AssetIndex::new(&dir), &defs);
        assert_eq!(out.get(&1).unwrap(), &dir.join("kick.ogg"));
    }

    #[test]
    fn resolve_wavs_drops_entries_with_no_matching_file() {
        let dir = tempdir();
        let defs: HashMap<u32, String> = [(1u32, "missing.wav".to_string())].into();
        let out = resolve_wavs(&AssetIndex::new(&dir), &defs);
        assert!(out.is_empty());
    }

    #[test]
    fn resolve_wavs_preserves_subdirectories_when_trying_alternate_extensions() {
        let dir = tempdir();
        std::fs::create_dir_all(dir.join("audio")).unwrap();
        std::fs::write(dir.join("audio/kick.ogg"), b"").unwrap();
        std::fs::write(dir.join("kick.ogg"), b"").unwrap();
        let defs: HashMap<u32, String> = [(1u32, "audio/kick.wav".to_string())].into();
        let out = resolve_wavs(&AssetIndex::new(&dir), &defs);
        assert_eq!(out.get(&1).unwrap(), &dir.join("audio/kick.ogg"));
    }

    #[test]
    fn resolve_wavs_does_not_fall_back_to_chart_directory() {
        let dir = tempdir();
        std::fs::write(dir.join("kick.ogg"), b"").unwrap();
        let defs: HashMap<u32, String> = [(1u32, "audio/kick.wav".to_string())].into();
        let out = resolve_wavs(&AssetIndex::new(&dir), &defs);
        assert!(out.is_empty());
    }

    #[test]
    fn read_meta_extracts_headers_and_infers_lane_count() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(
            &path,
            "\
#TITLE Testing
#ARTIST unhappychoice
#BPM 148
#PLAYLEVEL 7
#DIFFICULTY 3
#WAV01 kick.wav
#00111:0100
#00119:0001
",
        )
        .unwrap();

        let m = read_meta(&path).unwrap();
        assert_eq!(m.title, "Testing");
        assert_eq!(m.artist, "unhappychoice");
        assert_eq!(m.bpm, 148.0);
        assert_eq!(m.playlevel, Some(7));
        assert_eq!(m.difficulty, Some(3));
        assert_eq!(m.lane_count, 7);
    }

    #[test]
    fn load_materialises_notes_bgm_and_sorts_by_time() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        // BPM 60 → measure = 4000ms. Slot step for 4-slot data = 1000ms.
        std::fs::write(
            &path,
            "\
#TITLE Loader Test
#BPM 60
#WAV01 kick.wav
#00111:01000100
#00201:01000000
",
        )
        .unwrap();

        let chart = load(&path, 500.0).unwrap();
        assert_eq!(chart.title, "Loader Test");
        assert_eq!(chart.bpm, 60.0);
        assert_eq!(chart.lane_count, 4);
        assert_eq!(chart.notes.len(), 2);
        assert_eq!(chart.bgm.len(), 1);
        // Sorted ascending by time
        for pair in chart.notes.windows(2) {
            assert!(pair[0].time_ms <= pair[1].time_ms);
        }
        // First note is at measure 1, slot 0 → t = 4000 + 500 = 4500 ms.
        assert!((chart.notes[0].time_ms - 4500.0).abs() < 1e-6);
        assert!(chart.wav_paths.is_empty(), "no wav file bundled");
    }

    #[test]
    fn load_preserves_coincident_bgm_events_with_repeated_and_distinct_wav_ids() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        std::fs::write(&path, "#BPM 60\n#00101:01\n#00101:01\n#00101:02\n").unwrap();

        let chart = load(&path, 0.0).unwrap();
        let events: Vec<_> = chart
            .bgm
            .iter()
            .map(|event| (event.time_ms, event.keysound))
            .collect();
        assert_eq!(events, [(4000.0, 1), (4000.0, 1), (4000.0, 2)]);
    }

    #[test]
    fn load_drops_notes_that_exceed_the_detected_lane_count() {
        let dir = tempdir();
        let path = dir.join("song.bms");
        // Only channel 11 is used, so lane_count should be 4.
        // Channel 15 references lane 4, which sits beyond the 4-lane keymap.
        std::fs::write(
            &path,
            "\
#TITLE Filter Test
#BPM 120
#00111:0100
#00115:0100
",
        )
        .unwrap();
        let chart = load(&path, 0.0).unwrap();
        assert_eq!(chart.lane_count, 5);
        assert!(chart.notes.iter().all(|n| n.lane < 5));
    }

    #[test]
    fn load_reports_context_for_missing_file() {
        let dir = tempdir();
        let missing = dir.join("nope.bms");
        let err = match load(&missing, 0.0) {
            Ok(_) => panic!("expected load to fail for a missing file"),
            Err(e) => e,
        };
        let msg = format!("{}", err);
        assert!(
            msg.contains("cannot read") && msg.contains("nope.bms"),
            "expected path context in error message, got: {}",
            msg
        );
    }
}
