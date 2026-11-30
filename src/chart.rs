use std::path::{Path, PathBuf};
use std::sync::Arc;

mod layout;
pub use layout::{Lane, LaneRole, Modifier, Player};

#[derive(Debug, Clone, Copy, Default)]
pub struct Note {
    pub time_ms: f64,
    pub lane: usize,
    pub hit: bool,
    pub keysound: Option<u32>,
    /// For long notes, the end time of the hold in ms. `None` for taps.
    pub end_ms: Option<f64>,
    /// Timestamp of the frame that started holding this long note. `None` for
    /// taps and for LNs that haven't been pressed yet.
    pub held_since: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
pub struct InvisibleNote {
    pub time_ms: f64,
    pub lane: usize,
    pub keysound: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct BgmEvent {
    pub time_ms: f64,
    pub keysound: u32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Mine {
    pub time_ms: f64,
    pub lane: usize,
    /// Base-36 damage value from the BMS chart (1–1295), in half percentage points.
    pub damage: u32,
    /// Set once the player triggers the mine so it isn't punished twice.
    pub exploded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgaLayer {
    /// Channel 04 — the base background image.
    Base,
    /// Channel 06 — the "POOR" (miss) background image.
    Poor,
    /// Channel 07 — the overlay image that composites on top of the base.
    Overlay,
    Overlay2,
}

#[derive(Debug, Clone, Copy)]
pub struct BgaEvent {
    pub time_ms: f64,
    pub layer: BgaLayer,
    /// #BMPxx id whose image file should be swapped in at `time_ms`.
    pub bmp_id: u32,
}

#[derive(Debug, Clone)]
pub struct TextEvent {
    pub time_ms: f64,
    pub text: Arc<str>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LnMode {
    Ln,
    #[default]
    Cn,
    Hcn,
}

#[derive(Debug, Clone, Copy)]
pub struct ScrollEvent {
    pub time_ms: f64,
    pub multiplier: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeTarget {
    Bgm,
    Key,
}

#[derive(Debug, Clone, Copy)]
pub struct VolumeEvent {
    pub time_ms: f64,
    pub target: VolumeTarget,
    /// Linear volume, 1..=255; 255 is the original volume.
    pub volume: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct ExRankEvent {
    pub time_ms: f64,
    pub percent: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct SampleSlice {
    pub start_ms: f64,
    pub duration_ms: Option<f64>,
}

#[derive(Clone)]
pub struct Chart {
    pub title: String,
    pub subtitle: String,
    pub artist: String,
    pub subartist: String,
    pub genre: String,
    pub stagefile: String,
    pub banner: String,
    pub backbmp: String,
    pub comment: String,
    pub asset_dir: PathBuf,
    pub maker: String,
    pub bpm: f64,
    pub playlevel: Option<u32>,
    pub difficulty: Option<u8>,
    pub rank: Option<u8>,
    pub def_exrank: Option<f64>,
    pub exrank_defs: std::collections::HashMap<u32, f64>,
    pub exrank_events: Vec<ExRankEvent>,
    pub total: Option<f64>,
    pub gauge_recovery_multiplier: f64,
    pub vol_wav: Option<u8>,
    pub ln_mode: LnMode,
    pub volume_events: Vec<VolumeEvent>,
    pub notes: Vec<Note>,
    pub invisible_notes: Vec<InvisibleNote>,
    pub mines: Vec<Mine>,
    pub bgm: Vec<BgmEvent>,
    /// Scroll rate changes in ascending time order.
    pub scroll: Vec<ScrollEvent>,
    /// Display speed changes in ascending time order.
    pub speed: Vec<ScrollEvent>,
    pub object_id_base: u32,
    pub bga: Vec<BgaEvent>,
    pub bga_extensions: crate::bga::Extensions,
    pub text_events: Vec<TextEvent>,
    pub bmp_paths: std::collections::HashMap<u32, PathBuf>,
    /// Lead-in already included in the chart's timestamps, in milliseconds.
    pub lead_in_ms: f64,
    pub duration_ms: f64,
    pub trailing_stop_completion_ms: Option<f64>,
    pub lane_count: usize,
    pub keys: Vec<Vec<char>>,
    pub lanes: Vec<Lane>,
    /// The play modifier applied to this chart's key-lane layout, if any.
    pub modifier: Modifier,
    pub sample_settings: std::collections::HashMap<u32, crate::sample_settings::SampleSettings>,
    pub sound_layers: std::collections::HashMap<u32, Vec<u32>>,
    pub sample_slices: std::collections::HashMap<u32, SampleSlice>,
    /// Ordered fallback paths for bmson sound slices.
    pub wav_fallbacks: std::collections::HashMap<u32, Arc<[PathBuf]>>,
    pub wav_paths: std::collections::HashMap<u32, Arc<Path>>,
}

impl Chart {
    pub fn visual_deadline_ms(&self) -> f64 {
        self.last_visual_event_ms()
            .map_or(0.0, |time_ms| (time_ms + 2500.0).max(0.0))
    }

    pub(crate) fn last_visual_event_ms(&self) -> Option<f64> {
        let visual_effects = self
            .bga_extensions
            .events
            .iter()
            .filter(|event| match event.effect {
                crate::bga::Effect::Opacity(..) => true,
                crate::bga::Effect::Color(_, id) => self.bga_extensions.argb.contains_key(&id),
                crate::bga::Effect::Switch(id) => self.bga_extensions.has_playable_switch(id),
            });
        self.bga
            .iter()
            .map(|event| event.time_ms)
            .chain(self.text_events.iter().map(|event| event.time_ms))
            .chain(visual_effects.map(|event| event.time_ms))
            .reduce(f64::max)
    }

    pub fn judgment_scale(&self, time_ms: f64) -> f64 {
        let index = self.exrank_events.partition_point(|e| e.time_ms <= time_ms);
        if index > 0 {
            return self.exrank_events[index - 1].percent / 100.0;
        }
        self.def_exrank
            .map(|v| v / 100.0)
            .unwrap_or_else(|| match self.rank {
                Some(rank @ 0..=4) => 0.5 + f64::from(rank) * 0.25,
                _ => 1.0,
            })
    }
}

impl Default for Chart {
    fn default() -> Self {
        Self {
            title: String::new(),
            subtitle: String::new(),
            artist: String::new(),
            subartist: String::new(),
            genre: String::new(),
            stagefile: String::new(),
            banner: String::new(),
            backbmp: String::new(),
            comment: String::new(),
            asset_dir: PathBuf::new(),
            maker: String::new(),
            bpm: 130.0,
            playlevel: None,
            difficulty: None,
            rank: None,
            def_exrank: None,
            exrank_defs: std::collections::HashMap::new(),
            exrank_events: Vec::new(),
            total: None,
            gauge_recovery_multiplier: 1.0,
            vol_wav: None,
            ln_mode: LnMode::default(),
            volume_events: Vec::new(),
            notes: Vec::new(),
            invisible_notes: Vec::new(),
            mines: Vec::new(),
            bgm: Vec::new(),
            scroll: Vec::new(),
            speed: Vec::new(),
            object_id_base: 36,
            bga: Vec::new(),
            bga_extensions: Default::default(),
            text_events: Vec::new(),
            bmp_paths: std::collections::HashMap::new(),
            lead_in_ms: 0.0,
            duration_ms: 0.0,
            trailing_stop_completion_ms: None,
            lane_count: 4,
            keys: keys_for(4),
            lanes: Lane::ordinary(4),
            modifier: Modifier::Off,
            sample_settings: Default::default(),
            sound_layers: std::collections::HashMap::new(),
            sample_slices: std::collections::HashMap::new(),
            wav_fallbacks: std::collections::HashMap::new(),
            wav_paths: std::collections::HashMap::new(),
        }
    }
}

impl Chart {
    /// Display distance in normal-speed milliseconds; judgment stays time-based.
    pub fn scroll_distance(&self, time_ms: f64, now_ms: f64) -> f64 {
        crate::scroll::distance(self, time_ms, now_ms)
    }

    /// Applies a RANDOM/MIRROR key-lane permutation to notes, invisible notes,
    /// mines, and resolved BGA switch triggers while keeping lane roles and
    /// physical key bindings fixed. Note events carry their sample IDs with
    /// them, so manual judged hits use the remapped visible note's sound and
    /// empty presses use assignments from remapped visible and invisible events.
    pub fn apply_modifier(&mut self, modifier: Modifier, seed: u64) {
        self.modifier = modifier;
        if modifier == Modifier::Off {
            return;
        }
        let perm = Lane::permutation(&self.lanes, modifier, seed);
        let remap = |lane: &mut usize| *lane = perm.get(*lane).copied().unwrap_or(*lane);
        self.notes.iter_mut().for_each(|note| remap(&mut note.lane));
        self.invisible_notes
            .iter_mut()
            .for_each(|note| remap(&mut note.lane));
        self.mines.iter_mut().for_each(|mine| remap(&mut mine.lane));
        self.bga_extensions
            .switches
            .values_mut()
            .filter_map(|switch| switch.lane.as_mut())
            .for_each(remap);
    }
}

pub fn difficulty_label(d: Option<u8>) -> &'static str {
    match d {
        Some(1) => "BEGINNER",
        Some(2) => "NORMAL",
        Some(3) => "HYPER",
        Some(4) => "ANOTHER",
        Some(5) => "INSANE",
        _ => "",
    }
}

pub fn keys_for(lane_count: usize) -> Vec<Vec<char>> {
    if matches!(lane_count, 6 | 8 | 12 | 16) {
        let side = if lane_count >= 12 {
            lane_count / 2
        } else {
            lane_count
        };
        let mut keys = keys_for(side - 1);
        keys.push(if lane_count >= 12 {
            vec!['A']
        } else {
            vec!['A', ';']
        });
        if lane_count >= 12 {
            let p2 = if side == 6 { "ZXCVB;" } else { "ZXCVBNM;" };
            keys.extend(p2.chars().map(|key| vec![key]));
        }
        return keys;
    }
    if (8..=16).contains(&lane_count) && lane_count != 9 {
        let layout = if lane_count == 10 {
            "SDFKLZXCNM"
        } else {
            "SDF JKLZXCVBNM,A"
        };
        return layout
            .chars()
            .take(lane_count)
            .map(|key| vec![key])
            .collect();
    }
    let raw: &[&[char]] = match lane_count {
        5 => &[&['S'], &['D'], &['F', 'J'], &['K'], &['L']],
        7 => &[&['S'], &['D'], &['F'], &[' '], &['J'], &['K'], &['L']],
        9 => &[
            &['A'],
            &['S'],
            &['D'],
            &['F'],
            &[' '],
            &['J'],
            &['K'],
            &['L'],
            &[';'],
        ],
        _ => &[&['S'], &['D'], &['K'], &['L']],
    };
    raw.iter().map(|ks| ks.to_vec()).collect()
}

/// Beat length of each section in the built-in practice chart, in order.
/// Chart generation and CLI startup validation both derive their section
/// timing from this definition, so adding or resizing a section updates the
/// validated duration along with the notes it places.
pub const PRACTICE_SECTION_BEATS: &[f64] = &[16.0, 16.0, 16.0, 16.0];

/// Silence appended after the final chord, in milliseconds.
pub const PRACTICE_ENDING_MS: f64 = 2000.0;

/// Total built-in chart duration, including the ending silence.
pub fn built_in_duration(bpm: f64, lead_in_ms: f64) -> f64 {
    let beat = 60_000.0 / bpm;
    PRACTICE_SECTION_BEATS
        .iter()
        .fold(lead_in_ms, |time, beats| time + beats * beat)
        + PRACTICE_ENDING_MS
}

pub fn built_in(bpm: f64, lead_in_ms: f64) -> Chart {
    let beat = 60_000.0 / bpm;
    let mut notes: Vec<Note> = Vec::new();

    let section = |offset: f64, pattern: &[(f64, usize)], notes: &mut Vec<Note>| {
        for (frac, lane) in pattern {
            notes.push(Note {
                time_ms: offset + frac * beat,
                lane: *lane,
                hit: false,
                keysound: None,
                end_ms: None,
                held_since: None,
            });
        }
    };

    let mut t = lead_in_ms;
    let mut section_beats = PRACTICE_SECTION_BEATS.iter();
    let mut advance = |t: &mut f64| {
        let beats = section_beats
            .next()
            .expect("built-in chart needs a section length per section");
        *t += beats * beat;
    };

    let easy: Vec<(f64, usize)> = (0..16)
        .map(|i| {
            (
                i as f64,
                match i % 4 {
                    0 => 0,
                    1 => 2,
                    2 => 1,
                    _ => 3,
                },
            )
        })
        .collect();
    section(t, &easy, &mut notes);
    advance(&mut t);

    let mid: Vec<(f64, usize)> = (0..32)
        .map(|i| {
            (
                i as f64 * 0.5,
                match i % 4 {
                    0 => 0,
                    1 => 3,
                    2 => 1,
                    _ => 2,
                },
            )
        })
        .collect();
    section(t, &mid, &mut notes);
    advance(&mut t);

    let syncopated: Vec<(f64, usize)> = (0..16)
        .flat_map(|i| {
            let base = i as f64;
            let lane = match i % 4 {
                0 => 0,
                1 => 1,
                2 => 2,
                _ => 3,
            };
            vec![
                (base, lane),
                (base + 0.5, (lane + 2) % 4),
                (base + 0.75, (lane + 1) % 4),
            ]
        })
        .collect();
    section(t, &syncopated, &mut notes);
    advance(&mut t);

    let finale: Vec<(f64, usize)> = (0..32)
        .flat_map(|i| {
            let base = i as f64 * 0.5;
            vec![(base, i % 4), (base + 0.25, (i + 2) % 4)]
        })
        .collect();
    section(t, &finale, &mut notes);
    advance(&mut t);

    for lane in 0..4 {
        notes.push(Note {
            time_ms: t,
            lane,
            hit: false,
            keysound: None,
            end_ms: None,
            held_since: None,
        });
    }

    notes.sort_by(|a, b| a.time_ms.partial_cmp(&b.time_ms).unwrap());
    let duration_ms = t + PRACTICE_ENDING_MS;
    Chart {
        title: "Built-in Practice".into(),
        artist: "tapline".into(),
        bpm,
        playlevel: Some(3),
        difficulty: Some(2),
        notes,
        lead_in_ms,
        duration_ms,
        ..Chart::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_duration_matches_the_generated_chart_duration() {
        for bpm in [60.0, 120.0, 180.0, 333.0] {
            for lead_in_ms in [0.0, 500.0, 2000.0] {
                let chart = built_in(bpm, lead_in_ms);
                assert_eq!(built_in_duration(bpm, lead_in_ms), chart.duration_ms);
            }
        }
    }

    #[test]
    fn scroll_integrates_changes_and_speed_scales_current_spacing() {
        let mut chart = Chart::default();
        assert_eq!(chart.scroll_distance(2000.0, 500.0), 1500.0);
        chart.scroll = vec![
            ScrollEvent {
                time_ms: 1000.0,
                multiplier: 0.5,
            },
            ScrollEvent {
                time_ms: 2000.0,
                multiplier: 0.0,
            },
            ScrollEvent {
                time_ms: 3000.0,
                multiplier: -1.0,
            },
        ];
        assert_eq!(chart.scroll_distance(2000.0, 500.0), 1000.0);
        assert_eq!(chart.scroll_distance(3000.0, 2000.0), 0.0);
        assert_eq!(chart.scroll_distance(3500.0, 3000.0), -500.0);
        chart.speed.push(ScrollEvent {
            time_ms: 500.0,
            multiplier: 2.0,
        });
        assert_eq!(chart.scroll_distance(2000.0, 500.0), 2000.0);
        assert_eq!(chart.scroll_distance(2000.0, 0.0), 1500.0);
    }

    #[test]
    fn keys_for_9k_binds_each_button_to_a_unique_key() {
        let keys = keys_for(9);
        assert_eq!(
            keys,
            "ASDF JKL;".chars().map(|key| vec![key]).collect::<Vec<_>>()
        );
    }

    #[test]
    fn keys_for_4k_is_dj_max_outer_2_plus_2() {
        assert_eq!(
            keys_for(4),
            vec![vec!['S'], vec!['D'], vec!['K'], vec!['L']]
        );
    }

    #[test]
    fn keys_for_5k_center_lane_dual_binds_f_and_j() {
        let keys = keys_for(5);
        assert_eq!(keys.len(), 5);
        assert_eq!(keys[0], vec!['S']);
        assert_eq!(keys[1], vec!['D']);
        assert_eq!(keys[2], vec!['F', 'J']);
        assert_eq!(keys[3], vec!['K']);
        assert_eq!(keys[4], vec!['L']);
    }

    #[test]
    fn keys_for_7k_uses_spacebar_in_the_center() {
        let keys = keys_for(7);
        assert_eq!(keys.len(), 7);
        assert_eq!(keys[3], vec![' ']);
        assert_eq!(keys[0], vec!['S']);
        assert_eq!(keys[6], vec!['L']);
    }

    #[test]
    fn double_play_keys_are_unique_and_cover_every_lane() {
        for count in 8..=16 {
            let keys = keys_for(count);
            assert_eq!(keys.len(), count);
            let unique: std::collections::HashSet<_> = keys.iter().flatten().collect();
            assert_eq!(unique.len(), keys.iter().map(Vec::len).sum::<usize>());
        }
        assert_eq!(
            keys_for(10).concat(),
            "SDFKLZXCNM".chars().collect::<Vec<_>>()
        );
        assert_eq!(
            keys_for(14).concat(),
            "SDF JKLZXCVBNM".chars().collect::<Vec<_>>()
        );
    }

    #[test]
    fn keys_for_unknown_lane_count_falls_back_to_4k() {
        assert_eq!(keys_for(0), keys_for(4));
        assert_eq!(keys_for(3), keys_for(4));
        assert_eq!(keys_for(99), keys_for(4));
    }

    #[test]
    fn difficulty_label_covers_the_five_tiers() {
        assert_eq!(difficulty_label(Some(1)), "BEGINNER");
        assert_eq!(difficulty_label(Some(2)), "NORMAL");
        assert_eq!(difficulty_label(Some(3)), "HYPER");
        assert_eq!(difficulty_label(Some(4)), "ANOTHER");
        assert_eq!(difficulty_label(Some(5)), "INSANE");
    }

    #[test]
    fn difficulty_label_is_empty_for_missing_or_out_of_range() {
        assert_eq!(difficulty_label(None), "");
        assert_eq!(difficulty_label(Some(0)), "");
        assert_eq!(difficulty_label(Some(6)), "");
        assert_eq!(difficulty_label(Some(255)), "");
    }

    #[test]
    fn built_in_chart_is_4k_labelled_and_populated() {
        let c = built_in(120.0, 2000.0);
        assert_eq!(c.title, "Built-in Practice");
        assert_eq!(c.lane_count, 4);
        assert_eq!(c.keys.len(), 4);
        assert!(c.bgm.is_empty());
        assert!(c.wav_paths.is_empty());
        assert!(!c.notes.is_empty());
        assert!(c.notes.iter().all(|n| n.lane < 4));
    }

    #[test]
    fn built_in_notes_are_time_sorted() {
        let c = built_in(140.0, 0.0);
        for pair in c.notes.windows(2) {
            assert!(pair[0].time_ms <= pair[1].time_ms);
        }
    }

    #[test]
    fn built_in_bpm_scales_first_note_position() {
        let slow = built_in(60.0, 0.0);
        let fast = built_in(240.0, 0.0);
        let slow_last = slow.notes.iter().last().unwrap().time_ms;
        let fast_last = fast.notes.iter().last().unwrap().time_ms;
        assert!(
            slow_last > fast_last * 3.0,
            "expected slow (BPM 60) chart to be much longer than fast (BPM 240): {} vs {}",
            slow_last,
            fast_last
        );
    }

    #[test]
    fn apply_modifier_off_leaves_notes_lanes_and_tag_unchanged() {
        let mut chart = built_in(120.0, 0.0);
        let original: Vec<usize> = chart.notes.iter().map(|n| n.lane).collect();
        chart.apply_modifier(Modifier::Off, 1);
        assert_eq!(chart.modifier, Modifier::Off);
        assert_eq!(
            chart.notes.iter().map(|n| n.lane).collect::<Vec<_>>(),
            original
        );
    }

    #[test]
    fn apply_modifier_mirror_remaps_notes_invisible_notes_and_mines() {
        let mut chart = built_in(120.0, 0.0);
        chart.mines.push(Mine {
            time_ms: 0.0,
            lane: 0,
            damage: 1,
            exploded: false,
        });
        chart.invisible_notes.push(InvisibleNote {
            time_ms: 0.0,
            lane: 1,
            keysound: 1,
        });
        chart.apply_modifier(Modifier::Mirror, 0);
        assert_eq!(chart.modifier, Modifier::Mirror);
        assert!(chart.notes.iter().all(|n| n.lane < 4));
        assert_eq!(chart.mines[0].lane, 3);
        assert_eq!(chart.invisible_notes[0].lane, 2);
    }

    #[test]
    fn built_in_lead_in_shifts_the_first_note() {
        let no_lead = built_in(120.0, 0.0);
        let with_lead = built_in(120.0, 1500.0);
        assert!(
            (with_lead.notes[0].time_ms - no_lead.notes[0].time_ms - 1500.0).abs() < 1e-6,
            "lead-in should offset every note by the given amount"
        );
    }
}
