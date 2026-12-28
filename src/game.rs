use crate::chart::{Chart, LnMode, Note};
use crate::gauge::{Gauge, GaugeKind};
use crate::interval_index::IntervalIndex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Judgment {
    Perfect,
    Great,
    Good,
    Miss,
}

impl Judgment {
    pub fn points(self) -> u32 {
        match self {
            Judgment::Perfect => 300,
            Judgment::Great => 200,
            Judgment::Good => 100,
            Judgment::Miss => 0,
        }
    }
}

pub struct FlashState {
    pub last_judgment: Option<Judgment>,
    pub(crate) last_offset_ms: Option<f64>,
    pub last_lane_hit: Vec<f64>,
    pub last_judgment_at: f64,
    pub last_miss_at: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoteState {
    /// Whether the note has been resolved by gameplay.
    pub hit: bool,
    /// When the player started holding the note, while the hold is active.
    pub held_since: Option<f64>,
}

impl NoteState {
    fn started(self) -> bool {
        self.hit || self.held_since.is_some()
    }
}

pub struct Game {
    pub(crate) volume: crate::audio::PlaybackVolume,
    pub(crate) scroll: crate::scroll::ScrollMap,
    chart: Chart,
    note_states: Vec<NoteState>,
    exploded_mines: Vec<bool>,
    pub gauge: Gauge,
    pub completed: bool,
    pub bga_switch: crate::bga::SwitchPlayback,
    pub score: u32,
    pub combo: u32,
    pub max_combo: u32,
    pub perfect: u32,
    pub great: u32,
    pub good: u32,
    pub miss: u32,
    pub flash: FlashState,
    timing_count: u64,
    timing_sum_ms: f64,
    next_miss: usize,
    miss_order: Vec<usize>,
    next_deadline: usize,
    hit_indexes: Vec<IntervalIndex>,
    lane_notes: Vec<Vec<usize>>,
    lane_mines: Vec<Vec<usize>>,
    mine_index: crate::mine_visibility::MineIndex,
    note_index: IntervalIndex,
    #[cfg(test)]
    mine_visits: usize,
    held_notes: Vec<usize>,
    #[cfg(test)]
    miss_visits: usize,
    #[cfg(test)]
    render_visits: std::cell::Cell<usize>,
    lane_keysounds: Vec<Option<u32>>,
    keysound_events: std::iter::Peekable<std::vec::IntoIter<Note>>,
}

pub const WINDOW_PERFECT: f64 = 45.0;
pub const WINDOW_GREAT: f64 = 90.0;
pub const WINDOW_GOOD: f64 = 140.0;
pub const MISS_AFTER: f64 = 160.0;
/// A mine detonates only if the player presses its lane within this many ms
/// of the mine's own timestamp. Kept tight so hitting a legitimate note that
/// happens to sit close to a mine doesn't accidentally punish the player.
pub const MINE_WINDOW: f64 = 40.0;

#[derive(Clone, Copy)]
pub(crate) struct JudgmentWindows {
    perfect: f64,
    great: f64,
    pub(crate) good: f64,
    pub(crate) miss_after: f64,
}

impl JudgmentWindows {
    pub(crate) fn valid_percent(percent: f64) -> bool {
        let windows = Self::for_scale(percent / 100.0);
        percent.is_finite()
            && percent > 0.0
            && [
                windows.perfect,
                windows.great,
                windows.good,
                windows.miss_after,
            ]
            .into_iter()
            .all(f64::is_finite)
    }

    pub(crate) fn for_scale(scale: f64) -> Self {
        Self {
            perfect: WINDOW_PERFECT * scale,
            great: WINDOW_GREAT * scale,
            good: WINDOW_GOOD * scale,
            miss_after: MISS_AFTER * scale,
        }
    }

    fn judge(self, dt: f64) -> Judgment {
        if dt <= self.perfect {
            Judgment::Perfect
        } else if dt <= self.great {
            Judgment::Great
        } else if dt <= self.good {
            Judgment::Good
        } else {
            Judgment::Miss
        }
    }
}

/// The deadline by which a note's judgment must be resolved, following the
/// chart's long note mode. `#LNMODE 1` holds resolve the instant their tail
/// is reached; CN/HCN holds (and every tap) keep a rank-scaled miss window
/// past their reference time.
pub(crate) fn note_deadline_ms(chart: &Chart, note: &Note) -> f64 {
    match note.end_ms {
        Some(end) if chart.ln_mode == LnMode::Ln => end,
        Some(end) => end + JudgmentWindows::for_scale(chart.judgment_scale(end)).miss_after,
        None => {
            note.time_ms + JudgmentWindows::for_scale(chart.judgment_scale(note.time_ms)).miss_after
        }
    }
}

/// The latest time any note or mine in the chart could still have a pending
/// judgment, used to gate chart completion alongside audio and other event
/// deadlines.
pub(crate) fn judgment_deadline_ms(chart: &Chart) -> Option<f64> {
    chart
        .notes
        .iter()
        .map(|note| note_deadline_ms(chart, note))
        .chain(chart.mines.iter().map(|mine| mine.time_ms + MINE_WINDOW))
        .reduce(f64::max)
}

impl Game {
    /// Builds gameplay indexes for the chart. Notes and scroll/speed events
    /// must be time-sorted. Mines may be in any order.
    pub fn new(chart: Chart) -> Self {
        let lane_count = chart.lane_count;
        let mut lane_notes = vec![Vec::new(); lane_count];
        chart.notes.iter().enumerate().for_each(|(i, note)| {
            if let Some(lane) = lane_notes.get_mut(note.lane) {
                lane.push(i);
            }
        });
        let mut lane_mines = vec![Vec::new(); lane_count];
        chart.mines.iter().enumerate().for_each(|(i, mine)| {
            if let Some(lane) = lane_mines.get_mut(mine.lane) {
                lane.push(i);
            }
        });
        lane_mines.iter_mut().for_each(|ids| {
            ids.sort_by(|&a, &b| chart.mines[a].time_ms.total_cmp(&chart.mines[b].time_ms));
        });
        let mut miss_order: Vec<usize> = (0..chart.notes.len()).collect();
        let deadline = |i: usize| {
            let note = &chart.notes[i];
            note.time_ms + JudgmentWindows::for_scale(chart.judgment_scale(note.time_ms)).miss_after
        };
        miss_order.sort_by(|&a, &b| deadline(a).total_cmp(&deadline(b)).then(a.cmp(&b)));
        let hit_indexes = lane_notes
            .iter()
            .map(|ids| IntervalIndex::new(ids.iter().map(|&i| hit_interval(&chart, i))))
            .collect();
        let mut events = chart.notes.clone();
        events.extend(chart.invisible_notes.iter().map(|note| Note {
            time_ms: note.time_ms,
            lane: note.lane,
            keysound: Some(note.keysound),
            ..Note::default()
        }));
        events.sort_by(|a, b| a.time_ms.total_cmp(&b.time_ms));
        let mut lane_keysounds = vec![None; lane_count];
        events.iter().rev().for_each(|note| {
            if let Some(sound) = lane_keysounds.get_mut(note.lane) {
                *sound = note.keysound;
            }
        });
        let scroll = crate::scroll::ScrollMap::new(&chart.scroll);
        let mine_index = crate::mine_visibility::MineIndex::new(&chart.mines, &scroll);
        let note_index = IntervalIndex::new(chart.notes.iter().map(|note| {
            let end = note.end_ms.unwrap_or(note.time_ms);
            scroll.range(note.time_ms, end)
        }));
        Self {
            scroll,
            mine_index,
            note_index,
            volume: crate::audio::PlaybackVolume::new(&chart),
            gauge: Gauge::new(GaugeKind::Normal, &chart),
            completed: false,
            next_miss: 0,
            miss_order,
            next_deadline: 0,
            hit_indexes,
            lane_notes,
            lane_mines,
            #[cfg(test)]
            mine_visits: 0,
            held_notes: Vec::new(),
            #[cfg(test)]
            miss_visits: 0,
            #[cfg(test)]
            render_visits: std::cell::Cell::new(0),
            lane_keysounds,
            keysound_events: events.into_iter().peekable(),
            bga_switch: crate::bga::SwitchPlayback::new(&chart.bga_extensions),
            note_states: vec![NoteState::default(); chart.notes.len()],
            exploded_mines: vec![false; chart.mines.len()],
            chart,
            score: 0,
            combo: 0,
            max_combo: 0,
            perfect: 0,
            great: 0,
            good: 0,
            miss: 0,
            timing_count: 0,
            timing_sum_ms: 0.0,
            flash: FlashState {
                last_judgment: None,
                last_offset_ms: None,
                last_lane_hit: vec![-9999.0; lane_count],
                last_judgment_at: -9999.0,
                last_miss_at: None,
            },
        }
    }

    /// Returns the reusable chart data for this attempt.
    /// To edit chart data, update a separate chart and construct a new game.
    ///
    /// ```compile_fail,E0596
    /// use tapline::{chart::Chart, game::Game};
    ///
    /// let mut game = Game::new(Chart::default());
    /// game.chart().notes.clear();
    /// ```
    ///
    /// ```compile_fail,E0616
    /// use tapline::{chart::Chart, game::Game};
    ///
    /// let mut game = Game::new(Chart::default());
    /// game.chart.notes.clear();
    /// ```
    pub fn chart(&self) -> &Chart {
        &self.chart
    }

    /// Returns the current attempt's note states in chart order.
    pub fn note_states(&self) -> &[NoteState] {
        &self.note_states
    }

    /// Returns the current state of the note at the given chart index.
    pub fn note_state(&self, index: usize) -> NoteState {
        self.note_states[index]
    }

    /// Returns whether the mine at the given chart index has detonated.
    pub fn mine_exploded(&self, index: usize) -> bool {
        self.exploded_mines[index]
    }

    /// Finish only after the chart duration and all pending judgments have elapsed.
    pub fn advance_completion(&mut self, now_ms: f64) -> bool {
        self.check_misses(now_ms);
        self.completed = self.gameplay_ended(now_ms);
        self.completed
    }

    pub(crate) fn gameplay_ended(&self, now_ms: f64) -> bool {
        now_ms >= self.chart.duration_ms
            && self.next_miss == self.chart.notes.len()
            && self.held_notes.is_empty()
    }

    /// Judge the nearest unhit note in the lane within the inclusive hit window.
    /// In LN mode, skip holds whose tails have already passed.
    /// Equal timing distances prefer the earlier note in chart order.
    pub fn hit(&mut self, lane: usize, now_ms: f64) -> Option<u32> {
        if lane >= self.flash.last_lane_hit.len() {
            return None;
        }
        self.bga_switch.press(&self.chart, lane, now_ms);
        self.update_keysounds(now_ms);
        self.trigger_mines(lane, now_ms);
        let mut best: Option<(usize, f64)> = None;
        for i in self.hit_candidates(lane, now_ms) {
            let n = &self.chart.notes[i];
            if self.note_states[i].started() || n.lane != lane {
                continue;
            }
            if self.chart.ln_mode == LnMode::Ln && n.end_ms.is_some_and(|end| end < now_ms) {
                continue;
            }
            let offset_ms = now_ms - n.time_ms;
            let dt = offset_ms.abs();
            if dt > JudgmentWindows::for_scale(self.chart.judgment_scale(n.time_ms)).good {
                continue;
            }
            if best.is_none_or(|(_, b)| dt < b.abs()) {
                best = Some((i, offset_ms));
            }
        }
        self.flash.last_lane_hit[lane] = now_ms;
        if let Some((i, offset_ms)) = best {
            let keysound = self.chart.notes[i].keysound;
            let is_ln = self.chart.notes[i].end_ms.is_some();
            let j =
                JudgmentWindows::for_scale(self.chart.judgment_scale(self.chart.notes[i].time_ms))
                    .judge(offset_ms.abs());
            if is_ln {
                self.note_states[i].held_since = Some(now_ms);
                self.held_notes.push(i);
                self.held_notes.sort_unstable();
            } else {
                self.mark_hit(i);
            }
            self.apply(j, now_ms, Some(offset_ms));
            return keysound;
        }
        self.lane_keysounds[lane]
    }

    fn update_keysounds(&mut self, now_ms: f64) {
        while let Some(note) = self.keysound_events.next_if(|note| note.time_ms <= now_ms) {
            if let Some(sound) = self.lane_keysounds.get_mut(note.lane) {
                *sound = note.keysound;
            }
        }
    }

    /// Detonate each nearby untriggered mine in the pressed lane once.
    fn trigger_mines(&mut self, lane: usize, now_ms: f64) {
        let ids = &self.lane_mines[lane];
        let start = ids.partition_point(|&i| self.chart.mines[i].time_ms < now_ms - MINE_WINDOW);
        let end = ids.partition_point(|&i| self.chart.mines[i].time_ms <= now_ms + MINE_WINDOW);
        for &i in &ids[start..end] {
            #[cfg(test)]
            {
                self.mine_visits += 1;
            }
            let mine = &self.chart.mines[i];
            if !self.exploded_mines[i] && (mine.time_ms - now_ms).abs() <= MINE_WINDOW {
                self.exploded_mines[i] = true;
                self.gauge.apply_mine(mine.damage);
                self.combo = 0;
            }
        }
    }

    /// Release every long note currently held on `lane` using the chart mode.
    /// No-op if the lane isn't holding anything.
    pub fn release(&mut self, lane: usize, now_ms: f64) {
        if self
            .bga_switch
            .active
            .is_some_and(|(_, active, _)| active == lane)
        {
            self.bga_switch.held = false;
        }
        if lane >= self.flash.last_lane_hit.len() {
            return;
        }
        let mut held_notes = std::mem::take(&mut self.held_notes);
        held_notes.retain(|&i| {
            if self.chart.notes[i].lane != lane {
                return true;
            }
            self.release_note(i, now_ms);
            false
        });
        self.held_notes = held_notes;
    }

    fn release_note(&mut self, i: usize, now_ms: f64) {
        let Some(end_ms) = self.chart.notes[i].end_ms else {
            return;
        };
        let offset_ms = (self.chart.ln_mode != LnMode::Ln).then_some(now_ms - end_ms);
        let j = if let Some(offset_ms) = offset_ms {
            JudgmentWindows::for_scale(self.chart.judgment_scale(end_ms)).judge(offset_ms.abs())
        } else if now_ms >= end_ms {
            Judgment::Perfect
        } else {
            Judgment::Miss
        };
        self.mark_hit(i);
        self.apply(j, now_ms, offset_ms);
    }

    /// Advance pending starts once, then judge tails only for currently held LNs.
    pub fn check_misses(&mut self, now_ms: f64) {
        self.update_keysounds(now_ms);
        while let Some(&i) = self.miss_order.get(self.next_deadline) {
            let note = &self.chart.notes[i];
            let miss_after =
                JudgmentWindows::for_scale(self.chart.judgment_scale(note.time_ms)).miss_after;
            if note.time_ms + miss_after >= now_ms {
                break;
            }
            #[cfg(test)]
            {
                self.miss_visits += 1;
            }
            self.next_deadline += 1;
            if !self.note_states[i].started() {
                self.mark_hit(i);
                self.apply(Judgment::Miss, now_ms, None);
            }
        }
        while self
            .note_states
            .get(self.next_miss)
            .is_some_and(|state| state.started())
        {
            self.next_miss += 1;
        }
        let mut position = 0;
        while position < self.held_notes.len() {
            #[cfg(test)]
            {
                self.miss_visits += 1;
            }
            let i = self.held_notes[position];
            let resolved = self.chart.notes[i].end_ms.is_some() && {
                let deadline = note_deadline_ms(&self.chart, &self.chart.notes[i]);
                if self.chart.ln_mode == LnMode::Ln {
                    deadline <= now_ms
                } else {
                    deadline < now_ms
                }
            };
            if resolved {
                self.held_notes.remove(position);
                self.mark_hit(i);
                self.apply(Judgment::Perfect, now_ms, None);
            } else {
                position += 1;
            }
        }
    }

    fn mark_hit(&mut self, index: usize) {
        self.note_states[index] = NoteState {
            hit: true,
            held_since: None,
        };
        self.note_index.remove(index);
    }

    /// Select lane-local candidates in chart order.
    fn hit_candidates(
        &self,
        lane: usize,
        now_ms: f64,
    ) -> impl ExactSizeIterator<Item = usize> + '_ {
        self.hit_indexes[lane]
            .matching(|min, max| min <= now_ms && now_ms <= max)
            .into_iter()
            .map(move |index| self.lane_notes[lane][index])
    }

    /// Select unexpired mines inside the current scroll-distance window.
    pub fn visible_mines(&self, now_ms: f64, approach_ms: f64) -> Vec<&crate::chart::Mine> {
        self.mine_index
            .visible(&self.scroll.frame(&self.chart, now_ms), now_ms, approach_ms)
            .into_iter()
            .filter(|&i| !self.mine_exploded(i))
            .map(|i| &self.chart.mines[i])
            .collect()
    }

    /// Select notes whose scroll spans overlap the playfield, including held tails.
    pub fn visible_notes(
        &self,
        now_ms: f64,
        approach_ms: f64,
    ) -> impl Iterator<Item = (&Note, NoteState)> {
        let frame = self.scroll.frame(&self.chart, now_ms);
        self.note_index
            .matching(|min, max| {
                let (a, b) = (frame.transform(min), frame.transform(max));
                !(a > approach_ms && b > approach_ms || a < -60.0 && b < -60.0)
            })
            .into_iter()
            .map(|i| {
                #[cfg(test)]
                self.render_visits.set(self.render_visits.get() + 1);
                (&self.chart.notes[i], self.note_states[i])
            })
    }

    pub(crate) fn average_offset_ms(&self) -> Option<f64> {
        (self.timing_count > 0).then_some(self.timing_sum_ms / self.timing_count as f64)
    }

    /// Record the judgment, updating score, combo, and visual feedback.
    fn apply(&mut self, j: Judgment, now_ms: f64, offset_ms: Option<f64>) {
        if let Some(offset_ms) = offset_ms {
            self.timing_count += 1;
            self.timing_sum_ms += offset_ms;
        }
        self.flash.last_offset_ms = offset_ms;
        self.gauge.apply(j);
        match j {
            Judgment::Perfect => self.perfect += 1,
            Judgment::Great => self.great += 1,
            Judgment::Good => self.good += 1,
            Judgment::Miss => self.miss += 1,
        }
        if j == Judgment::Miss {
            self.combo = 0;
            self.flash.last_miss_at = Some(now_ms);
        } else {
            self.combo += 1;
            self.max_combo = self.max_combo.max(self.combo);
        }
        self.score += j.points() + self.combo.min(50);
        self.flash.last_judgment = Some(j);
        self.flash.last_judgment_at = now_ms;
    }

    pub fn accuracy(&self) -> f64 {
        let total = self.perfect + self.great + self.good + self.miss;
        if total == 0 {
            return 100.0;
        }
        let weighted =
            self.perfect as f64 * 1.0 + self.great as f64 * 0.65 + self.good as f64 * 0.3;
        weighted / total as f64 * 100.0
    }
}

fn hit_interval(chart: &Chart, index: usize) -> (f64, f64) {
    let time = chart.notes[index].time_ms;
    // Round outward so the index includes boundaries accepted by the distance check.
    let good = JudgmentWindows::for_scale(chart.judgment_scale(time))
        .good
        .next_up();
    ((time - good).next_down(), (time + good).next_up())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart::{keys_for, Chart, InvisibleNote, Lane, Modifier, Note};

    fn chart_with(notes: Vec<Note>, lane_count: usize) -> Chart {
        Chart {
            title: "test".into(),
            bpm: 120.0,
            notes,
            duration_ms: 60_000.0,
            lane_count,
            keys: keys_for(lane_count),
            ..Chart::default()
        }
    }

    fn note(time_ms: f64, lane: usize) -> Note {
        Note {
            time_ms,
            lane,
            keysound: Some(1),
            end_ms: None,
        }
    }

    fn ranked_game(rank: Option<u8>, long: bool) -> Game {
        let notes = vec![if long {
            ln(1000.0, 2000.0, 0)
        } else {
            note(1000.0, 0)
        }];
        let mut chart = chart_with(notes, 4);
        chart.rank = rank;
        Game::new(chart)
    }

    #[test]
    fn very_hard_downgrades_a_normal_perfect_to_great() {
        for (rank, expected) in [
            (Some(0), Judgment::Great),
            (Some(2), Judgment::Perfect),
            (None, Judgment::Perfect),
        ] {
            let mut game = ranked_game(rank, false);
            game.hit(0, 1030.0);
            assert_eq!(game.flash.last_judgment, Some(expected));
        }
    }

    #[test]
    fn rank_windows_apply_at_both_sides_of_hit_and_release_boundaries() {
        let rows = [
            (Some(0), [22.5, 45.0, 70.0]),
            (Some(1), [33.75, 67.5, 105.0]),
            (Some(2), [45.0, 90.0, 140.0]),
            (Some(3), [56.25, 112.5, 175.0]),
            (Some(4), [67.5, 135.0, 210.0]),
            (None, [45.0, 90.0, 140.0]),
            (Some(255), [45.0, 90.0, 140.0]),
        ];
        for (rank, boundaries) in rows {
            for (boundary, within, outside) in [
                (boundaries[0], Judgment::Perfect, Judgment::Great),
                (boundaries[1], Judgment::Great, Judgment::Good),
                (boundaries[2], Judgment::Good, Judgment::Miss),
            ] {
                for sign in [-1.0, 1.0] {
                    for (offset, expected) in [(boundary, within), (boundary + 0.5, outside)] {
                        for long in [false, true] {
                            let mut game = ranked_game(rank, long);
                            if long {
                                game.hit(0, 1000.0);
                                game.release(0, 2000.0 + sign * offset);
                                assert!(game.note_state(0).hit);
                                assert!(game.note_state(0).held_since.is_none());
                            } else {
                                game.hit(0, 1000.0 + sign * offset);
                            }
                            let expected = if !long && expected == Judgment::Miss {
                                None
                            } else {
                                Some(expected)
                            };
                            assert_eq!(
                                game.flash.last_judgment, expected,
                                "rank={rank:?}, offset={offset}, sign={sign}, long={long}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn rank_miss_delays_apply_to_taps_unstarted_and_held_long_notes() {
        for (rank, delay) in [
            (Some(0), 80.0),
            (Some(1), 120.0),
            (Some(2), 160.0),
            (Some(3), 200.0),
            (Some(4), 240.0),
            (None, 160.0),
            (Some(255), 160.0),
        ] {
            for (long, held) in [(false, false), (true, false), (true, true)] {
                let mut game = ranked_game(rank, long);
                let time = if held {
                    game.hit(0, 1000.0);
                    2000.0
                } else {
                    1000.0
                };
                game.check_misses(time + delay);
                assert!(!game.note_state(0).hit);
                game.check_misses(time + delay + 0.5);
                assert!(game.note_state(0).hit);
                assert!(game.note_state(0).held_since.is_none());
                assert_eq!(
                    game.flash.last_judgment,
                    Some(if held {
                        Judgment::Perfect
                    } else {
                        Judgment::Miss
                    })
                );
                let score = game.score;
                game.check_misses(time + delay + 1.0);
                assert_eq!(game.score, score);
            }
        }
    }

    fn sound_note(time_ms: f64, lane: usize, keysound: Option<u32>) -> Note {
        Note {
            keysound,
            ..note(time_ms, lane)
        }
    }

    #[test]
    fn lane_modifiers_move_hit_and_empty_press_keysounds() {
        for modifier in [Modifier::Mirror, Modifier::Random] {
            let lanes = Lane::ordinary(4);
            let seed = 42;
            let (original, moved) = Lane::permutation(&lanes, modifier, seed)
                .into_iter()
                .enumerate()
                .find(|&(original, moved)| original != moved)
                .expect("modifier should move at least one lane");
            let mut chart = chart_with(vec![note(1000.0, original)], 4);
            chart.invisible_notes.push(InvisibleNote {
                time_ms: 500.0,
                lane: original,
                keysound: 2,
            });
            chart.apply_modifier(modifier, seed);
            assert_eq!(chart.keys, keys_for(4));

            let mut game = Game::new(chart);
            assert_eq!(game.hit(original, 0.0), None);
            assert_eq!(game.hit(moved, 0.0), Some(2));
            // An early judged hit uses the note's sound before its assignment takes effect.
            assert_eq!(game.hit(moved, 980.0), Some(1));
            assert_eq!(game.perfect, 1);
            assert_eq!(game.hit(moved, 1200.0), Some(1));
        }
    }

    #[test]
    fn rank_windows_preserve_passed_keysounds_on_empty_presses() {
        for (rank, offset, judged) in [(0, 100.0, false), (4, 180.0, true)] {
            let mut chart = chart_with(vec![note(1000.0, 0), sound_note(2000.0, 0, Some(2))], 4);
            chart.rank = Some(rank);
            let mut game = Game::new(chart);
            assert_eq!(game.hit(0, 2000.0 + offset), Some(2));
            assert_eq!(game.note_state(1).hit, judged);
            assert_eq!(game.good, u32::from(judged));
            game.check_misses(2500.0);
            assert_eq!(game.miss, if judged { 1 } else { 2 });
            assert_eq!(game.hit(0, 3000.0), Some(2));
        }
    }

    #[test]
    fn empty_presses_use_each_lanes_first_sound_without_changing_gameplay() {
        let mut g = Game::new(chart_with(
            vec![
                sound_note(3000.0, 0, Some(3)),
                note(1000.0, 0),
                sound_note(2000.0, 1, Some(2)),
            ],
            4,
        ));
        assert_eq!(g.hit(0, 0.0), Some(1));
        assert_eq!(g.hit(1, 0.0), Some(2));
        assert_eq!(g.hit(2, 0.0), None);
        assert_eq!((g.score, g.combo, g.max_combo), (0, 0, 0));
        assert_eq!((g.perfect, g.great, g.good, g.miss), (0, 0, 0, 0));
        assert_eq!(g.accuracy(), 100.0);
        assert_eq!(g.gauge.value(), 20.0);
        assert_eq!(g.flash.last_judgment, None);
        assert!(g.note_states().iter().all(|n| !n.hit));
    }

    #[test]
    fn empty_presses_use_latest_passed_sound_even_before_miss_window_expires() {
        let mut g = Game::new(chart_with(
            vec![
                note(1000.0, 0),
                sound_note(2000.0, 0, Some(2)),
                sound_note(3000.0, 0, Some(3)),
            ],
            4,
        ));
        g.check_misses(2000.0);
        assert_eq!(g.hit(0, 2145.0), Some(2));
        assert_eq!(g.miss, 1);
        assert!(!g.note_state(1).hit);
        g.check_misses(3200.0);
        assert_eq!(g.hit(0, 4000.0), Some(3));
        assert_eq!(g.miss, 3);
        assert_eq!(g.score, 0);
    }

    #[test]
    fn empty_presses_after_hits_preserve_score_combo_and_judgment() {
        let mut g = Game::new(chart_with(
            vec![note(1000.0, 0), sound_note(2000.0, 0, Some(2))],
            4,
        ));
        assert_eq!(g.hit(0, 1000.0), Some(1));
        assert_eq!(g.hit(0, 1500.0), Some(1));
        assert_eq!(g.hit(0, 2000.0), Some(2));
        g.check_misses(2500.0);
        assert_eq!(g.hit(0, 3000.0), Some(2));
        assert_eq!((g.score, g.combo, g.max_combo), (603, 2, 2));
        assert_eq!((g.perfect, g.great, g.good, g.miss), (2, 0, 0, 0));
        assert_eq!(g.flash.last_judgment, Some(Judgment::Perfect));
        assert_eq!(g.flash.last_judgment_at, 2000.0);
    }

    #[test]
    fn passing_notes_updates_only_their_lane_and_can_clear_the_sound() {
        let mut g = Game::new(chart_with(
            vec![
                note(1000.0, 0),
                sound_note(2000.0, 0, Some(2)),
                sound_note(1000.0, 1, Some(3)),
                sound_note(3000.0, 0, None),
            ],
            4,
        ));
        assert_eq!(g.hit(0, 2500.0), Some(2));
        assert_eq!(g.hit(1, 2500.0), Some(3));
        assert_eq!(g.hit(0, 3500.0), None);
        assert_eq!(g.hit(1, 3500.0), Some(3));
    }

    #[test]
    fn early_hit_plays_target_sound_and_passage_updates_held_long_note_sound() {
        let mut held = ln(2000.0, 4000.0, 0);
        held.keysound = Some(2);
        let mut g = Game::new(chart_with(vec![note(1000.0, 0), held], 4));
        assert_eq!(g.hit(0, 1900.0), Some(2));
        g.check_misses(2100.0);
        assert_eq!(g.hit(0, 2500.0), Some(2));
        assert!(g.note_state(1).held_since.is_some());
        assert_eq!(g.good, 1);
    }

    #[test]
    fn gauge_tracks_hits_releases_auto_releases_and_misses() {
        let mut chart = chart_with(
            vec![
                note(1000.0, 0),
                ln(2000.0, 3000.0, 0),
                ln(4000.0, 5000.0, 0),
                note(6000.0, 0),
            ],
            4,
        );
        chart.total = Some(60.0);
        let mut g = Game::new(chart);
        g.hit(0, 1000.0);
        assert_eq!(g.gauge.value(), 30.0);
        g.hit(0, 2000.0);
        g.release(0, 3000.0);
        assert_eq!(g.gauge.value(), 50.0);
        g.hit(0, 4000.0);
        g.check_misses(5200.0);
        assert_eq!(g.gauge.value(), 70.0);
        g.check_misses(6200.0);
        assert_eq!(g.gauge.value(), 64.0);
    }

    #[test]
    fn frame_and_hit_candidates_stay_bounded_with_large_charts() {
        let work = |extra, rank| {
            let mut notes: Vec<_> = (0..extra).map(|i| note(i as f64, 0)).collect();
            notes.extend([ln(200_000.0, 210_000.0, 0), note(205_000.0, 1)]);
            notes.extend((0..extra).map(|i| note(300_000.0 + i as f64, 1)));
            let mut chart = chart_with(notes, 4);
            chart.rank = rank;
            let mut g = Game::new(chart);
            g.check_misses(200_000.0);
            g.hit(0, 200_000.0);
            g.check_misses(204_999.0);
            g.miss_visits = 0;
            g.check_misses(205_000.0);
            let candidates = g.hit_candidates(1, 205_000.0).len();
            let visible: Vec<_> = g
                .visible_notes(205_000.0, 1000.0)
                .map(|(note, _)| (note.time_ms, note.lane))
                .collect();
            assert_eq!(visible, vec![(200_000.0, 0), (205_000.0, 1)]);
            g.hit(1, 205_000.0);
            assert_eq!(g.perfect, 2);
            (g.miss_visits, g.render_visits.get(), candidates)
        };
        for rank in [None, Some(0), Some(1), Some(2), Some(3), Some(4)] {
            assert_eq!(work(0, rank), (1, 2, 1));
            assert_eq!(work(100_000, rank), (1, 2, 1));
        }
    }

    #[test]
    fn one_wide_window_does_not_force_scans_of_distant_or_judged_taps() {
        const NOW: f64 = 600_000.0;
        for extra in [0, 10_000] {
            let mut notes = vec![note(0.0, 0)];
            let past = (1..=extra).map(|i| i as f64 * 50.0);
            notes.extend(past.clone().map(|time| note(time, 0)));
            notes.extend([ln(550_000.0, NOW + 500.0, 1), note(NOW, 0)]);
            notes.extend((0..extra).map(|i| note(NOW + 5000.0 + i as f64 * 50.0, 0)));
            let mut chart = chart_with(notes, 4);
            chart.def_exrank = Some(1_000_000.0);
            chart.exrank_events.push(crate::chart::ExRankEvent {
                time_ms: 1.0,
                percent: 100.0,
            });
            let mut game = Game::new(chart);
            for time in past {
                game.hit(0, time);
            }
            game.hit(1, 550_000.0);
            game.check_misses(NOW);
            assert_eq!(game.next_miss, 0);
            assert_eq!(game.perfect, extra + 1);

            let hit_index = &game.hit_indexes[0];
            hit_index.visits.set(0);
            assert_eq!(
                game.hit_candidates(0, NOW).collect::<Vec<_>>(),
                [0, extra as usize + 2]
            );
            assert!(
                hit_index.visits.get()
                    <= 1 + 4 * (2 * extra + 2).next_power_of_two().ilog2() as usize
            );

            let visible: Vec<_> = game
                .visible_notes(NOW, 1000.0)
                .map(|(note, state)| (note.time_ms, state.held_since.is_some()))
                .collect();
            assert_eq!(visible, [(550_000.0, true), (NOW, false)]);
            assert_eq!(game.render_visits.get(), 2);
            assert!(
                game.note_index.visits.get()
                    <= 1 + 4 * (2 * extra + 3).next_power_of_two().ilog2() as usize
            );
            game.hit(0, NOW);
            assert_eq!(game.perfect, extra + 2);
            assert!(!game.note_state(0).hit);
        }
    }

    #[test]
    fn distant_notes_and_spans_only_add_logarithmic_visits_with_a_speed_event() {
        for extra in [0usize, 100, 10_000] {
            let mut notes = vec![note(100.0, 0), ln(200.0, 300.0, 1)];
            notes.extend((0..extra).map(|i| {
                let time = 300_000.0 + i as f64 * 100.0;
                if i % 2 == 0 {
                    note(time, 0)
                } else {
                    ln(time, time + 50.0, 1)
                }
            }));
            let mut chart = chart_with(notes, 4);
            chart.speed.push(crate::chart::ScrollEvent {
                time_ms: 0.0,
                multiplier: 1.0,
            });
            let game = Game::new(chart);
            assert_eq!(game.visible_notes(0.0, 1000.0).count(), 2);
            assert_eq!(game.render_visits.get(), 2);
            let index = &game.note_index;
            assert!(index.visits.get() <= 1 + 2 * (extra + 2).next_power_of_two().ilog2() as usize);
        }
    }

    #[test]
    fn completed_holds_leave_the_active_set_in_every_mode() {
        for mode in [LnMode::Ln, LnMode::Cn, LnMode::Hcn] {
            let mut chart = chart_with(vec![ln(1000.0, 2000.0, 0), ln(1000.0, 3000.0, 1)], 4);
            chart.ln_mode = mode;
            let mut g = Game::new(chart);
            g.hit(0, 1000.0);
            g.hit(1, 1000.0);
            let deadline = if mode == LnMode::Ln { 2000.0 } else { 2160.1 };
            g.check_misses(deadline);
            assert_eq!(g.held_notes, vec![1]);
            assert_eq!(g.perfect, 3);
            g.release(0, deadline);
            assert_eq!(g.perfect, 3);
            g.check_misses(3200.0);
            assert!(g.held_notes.is_empty());
            assert_eq!(g.perfect, 4);
            g.miss_visits = 0;
            g.check_misses(4000.0);
            assert_eq!(g.miss_visits, 0);
        }
    }

    #[test]
    fn miss_cursor_preserves_strict_deadlines_and_never_revisits_notes() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 0), note(1000.0, 1)], 4));
        g.check_misses(1160.0);
        assert_eq!(g.next_miss, 0);
        g.check_misses(1160.1);
        assert_eq!(g.miss, 2);
        assert_eq!(g.next_miss, 2);
        g.miss_visits = 0;
        g.check_misses(5000.0);
        assert_eq!(g.miss_visits, 0);
        assert_eq!(g.visible_notes(5000.0, 1000.0).count(), 0);
        assert_eq!(g.render_visits.get(), 0);
    }

    #[test]
    fn lane_search_includes_window_edges_and_keeps_first_note_on_ties() {
        let mut g = Game::new(chart_with(
            vec![note(860.0, 0), note(1000.0, 1), note(1140.0, 0)],
            4,
        ));
        assert_eq!(g.hit_candidates(0, 1000.0).collect::<Vec<_>>(), [0, 2]);
        g.hit(0, 1000.0);
        assert!(g.note_state(0).hit);
        assert!(!g.note_state(2).hit);
        g.hit(0, 1000.0);
        assert_eq!(g.good, 2);
    }

    #[test]
    fn visible_candidates_keep_chords_and_old_holds_without_duplicates() {
        let mut g = Game::new(chart_with(
            vec![
                ln(1000.0, 5000.0, 0),
                ln(1000.0, 6000.0, 1),
                note(3000.0, 2),
                note(3000.0, 3),
                note(4000.0, 2),
                note(4000.1, 3),
            ],
            4,
        ));
        g.hit(0, 1000.0);
        g.hit(1, 1000.0);
        assert_eq!(g.visible_notes(1000.0, 1000.0).count(), 2);
        g.check_misses(3000.0);
        assert_eq!(g.visible_notes(3000.0, 1000.0).count(), 5);
        g.release(0, 5000.0);
        assert_eq!(g.held_notes, vec![1]);
        g.check_misses(6160.0);
        assert_eq!(g.held_notes, vec![1]);
        g.check_misses(6160.1);
        assert!(g.held_notes.is_empty());
        assert_eq!(g.perfect, 4);
        assert_eq!(g.visible_notes(6160.1, 1000.0).count(), 0);
    }

    #[test]
    fn judgment_points_ladder() {
        assert_eq!(Judgment::Perfect.points(), 300);
        assert_eq!(Judgment::Great.points(), 200);
        assert_eq!(Judgment::Good.points(), 100);
        assert_eq!(Judgment::Miss.points(), 0);
    }

    #[test]
    fn new_game_starts_zeroed() {
        let g = Game::new(chart_with(vec![note(1000.0, 0)], 4));
        assert_eq!(g.score, 0);
        assert_eq!(g.combo, 0);
        assert_eq!(g.max_combo, 0);
        assert_eq!(g.perfect + g.great + g.good + g.miss, 0);
        assert_eq!(g.flash.last_lane_hit.len(), 4);
        assert!(g.flash.last_lane_hit.iter().all(|&v| v < 0.0));
        assert!(g.flash.last_judgment.is_none());
        assert_eq!(g.accuracy(), 100.0);
    }

    #[test]
    fn hit_within_perfect_window_scores_perfect() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 0)], 4));
        let ks = g.hit(0, 1030.0);
        assert_eq!(ks, Some(1));
        assert_eq!(g.perfect, 1);
        assert_eq!(g.combo, 1);
        assert_eq!(g.score, Judgment::Perfect.points() + 1);
        assert_eq!(g.flash.last_judgment, Some(Judgment::Perfect));
    }

    #[test]
    fn hit_just_past_perfect_is_great() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 0)], 4));
        g.hit(0, 1000.0 + WINDOW_PERFECT + 0.5);
        assert_eq!(g.great, 1);
        assert_eq!(g.perfect, 0);
    }

    #[test]
    fn hit_just_past_great_is_good() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 0)], 4));
        g.hit(0, 1000.0 + WINDOW_GREAT + 0.5);
        assert_eq!(g.good, 1);
        assert_eq!(g.great, 0);
    }

    #[test]
    fn hit_outside_good_window_returns_keysound_without_judgment() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 0)], 4));
        let ks = g.hit(0, 1000.0 + WINDOW_GOOD + 5.0);
        assert_eq!(ks, Some(1));
        assert_eq!(g.perfect + g.great + g.good + g.miss, 0);
        assert_eq!(g.score, 0);
    }

    #[test]
    fn hit_only_scores_notes_on_the_pressed_lane() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 1)], 4));
        assert!(g.hit(0, 1000.0).is_none());
        assert_eq!(g.perfect, 0);
        assert!(!g.note_state(0).hit);
    }

    #[test]
    fn hit_picks_the_closest_pending_note_in_the_lane() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 0), note(1100.0, 0)], 4));
        g.hit(0, 1090.0);
        assert!(g.note_state(1).hit);
        assert!(!g.note_state(0).hit);
    }

    #[test]
    fn hit_ignores_already_hit_notes() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 0)], 4));
        g.hit(0, 1000.0);
        assert_eq!(g.perfect, 1);
        let extra = g.hit(0, 1005.0);
        assert_eq!(extra, Some(1));
        assert_eq!(g.perfect, 1);
    }

    #[test]
    fn hit_on_out_of_range_lane_returns_none() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 0)], 4));
        assert!(g.hit(99, 1000.0).is_none());
    }

    #[test]
    fn miss_check_flags_notes_beyond_the_miss_window() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 0), note(2000.0, 0)], 4));
        g.check_misses(1000.0 + MISS_AFTER + 1.0);
        assert_eq!(g.miss, 1);
        assert!(g.note_state(0).hit);
        assert!(!g.note_state(1).hit);
    }

    #[test]
    fn miss_resets_combo_but_hits_advance_max_combo() {
        let mut g = Game::new(chart_with(
            vec![note(1000.0, 0), note(1100.0, 0), note(1200.0, 0)],
            4,
        ));
        g.hit(0, 1000.0);
        g.hit(0, 1100.0);
        assert_eq!(g.combo, 2);
        assert_eq!(g.max_combo, 2);
        g.check_misses(1200.0 + MISS_AFTER + 1.0);
        assert_eq!(g.combo, 0);
        assert_eq!(g.max_combo, 2);
    }

    #[test]
    fn combo_bonus_caps_at_fifty() {
        let notes: Vec<Note> = (0..60)
            .map(|i| note(1000.0 + i as f64 * 200.0, 0))
            .collect();
        let mut g = Game::new(chart_with(notes, 4));
        for i in 0..60 {
            g.hit(0, 1000.0 + i as f64 * 200.0);
        }
        assert_eq!(g.combo, 60);
        let scored_perfect = 60 * Judgment::Perfect.points();
        let bonus: u32 = (1..=60).map(|c| c.min(50)).sum();
        assert_eq!(g.score, scored_perfect + bonus);
    }

    #[test]
    fn accuracy_weights_tiers() {
        let mut g = Game::new(chart_with(
            vec![
                note(1000.0, 0),
                note(2000.0, 0),
                note(3000.0, 0),
                note(4000.0, 0),
            ],
            4,
        ));
        g.hit(0, 1000.0);
        g.hit(0, 2000.0 + WINDOW_PERFECT + 1.0);
        g.hit(0, 3000.0 + WINDOW_GREAT + 1.0);
        g.check_misses(4000.0 + MISS_AFTER + 1.0);
        let expected = (1.0 + 0.65 + 0.3) / 4.0 * 100.0;
        assert!((g.accuracy() - expected).abs() < 1e-9);
    }

    fn ln(time_ms: f64, end_ms: f64, lane: usize) -> Note {
        Note {
            time_ms,
            lane,
            end_ms: Some(end_ms),
            keysound: Some(1),
        }
    }

    use crate::chart::Mine;

    fn chart_with_mines(mines: Vec<Mine>, lane_count: usize) -> Chart {
        Chart {
            title: "mine".into(),
            bpm: 120.0,
            mines,
            duration_ms: 60_000.0,
            lane_count,
            keys: keys_for(lane_count),
            ..Chart::default()
        }
    }

    fn mine(time_ms: f64, lane: usize) -> Mine {
        Mine {
            time_ms,
            lane,
            damage: 2,
        }
    }

    #[test]
    fn mine_window_includes_both_boundaries_and_excludes_just_outside() {
        let mut g = Game::new(chart_with_mines(
            vec![
                mine(1040.001, 0),
                mine(1040.0, 0),
                mine(960.0, 0),
                mine(959.999, 0),
            ],
            4,
        ));
        g.hit(0, 1000.0);
        assert_eq!(
            (0..g.chart().mines.len())
                .map(|i| g.mine_exploded(i))
                .collect::<Vec<_>>(),
            vec![false, true, true, false]
        );
        assert_eq!(g.mine_visits, 2);
        assert_eq!(g.gauge.value(), 18.0);
    }

    #[test]
    fn simultaneous_mines_apply_each_damage_once_and_preserve_judgments() {
        let mut chart = chart_with_mines(vec![mine(1000.0, 0); 3], 4);
        chart.notes = vec![note(1000.0, 0)];
        chart.total = Some(1.0);
        let mut g = Game::new(chart);
        g.combo = 5;
        g.hit(0, 1000.0);
        assert!((0..g.chart().mines.len()).all(|i| g.mine_exploded(i)));
        assert_eq!(g.gauge.value(), 18.0);
        assert_eq!(g.combo, 1, "mines reset combo before the note judgment");
        assert_eq!(g.score, 301);
        assert_eq!((g.perfect, g.great, g.good, g.miss), (1, 0, 0, 0));
        assert_eq!(g.accuracy(), 100.0);
        assert_eq!(g.flash.last_judgment, Some(Judgment::Perfect));
        assert_eq!(g.flash.last_miss_at, None);
        g.hit(0, 1010.0);
        assert_eq!(g.gauge.value(), 18.0);
        assert_eq!(g.combo, 1, "exploded mines must not reset combo again");
        assert_eq!(g.score, 301);
    }

    #[test]
    fn mine_candidate_visits_do_not_grow_with_distant_or_other_lane_mines() {
        [0, 10_000].into_iter().for_each(|extra| {
            let mut mines = vec![mine(1000.0, 0), mine(1000.0, 0)];
            mines.extend((0..extra).flat_map(|i| {
                [
                    mine(-1000.0 - i as f64, 0),
                    mine(3000.0 + i as f64, 0),
                    mine(1000.0, 1),
                ]
            }));
            let mut g = Game::new(chart_with_mines(mines, 4));
            g.hit(0, 1000.0);
            assert_eq!(g.mine_visits, 2);
            g.hit(0, 1010.0);
            assert_eq!(g.mine_visits, 4);
            g.hit(0, 2000.0);
            assert_eq!(g.mine_visits, 4, "empty windows visit no candidates");
            g.hit(4, 1000.0);
            assert_eq!(g.mine_visits, 4, "invalid lanes visit no candidates");
            assert_eq!(g.gauge.value(), 18.0);
            assert_eq!(
                (0..g.chart().mines.len())
                    .filter(|&i| g.mine_exploded(i))
                    .count(),
                2
            );
        });
    }

    #[test]
    fn pressing_a_lane_within_mine_window_applies_damage_without_a_miss() {
        let mines = vec![Mine {
            time_ms: 1000.0,
            lane: 0,
            damage: 40,
        }];
        let mut g = Game::new(chart_with_mines(mines, 4));
        g.hit(0, 1000.0);
        assert_eq!(g.miss, 0);
        assert!(g.mine_exploded(0));
        assert_eq!(g.gauge.value(), 0.0);
        assert_eq!(g.flash.last_miss_at, None);
        assert_eq!(g.combo, 0);
    }

    #[test]
    fn pressing_a_lane_outside_mine_window_leaves_the_mine_armed() {
        let mines = vec![Mine {
            time_ms: 1000.0,
            lane: 0,
            damage: 40,
        }];
        let mut g = Game::new(chart_with_mines(mines, 4));
        g.hit(0, 1000.0 + MINE_WINDOW + 10.0);
        assert_eq!(g.miss, 0);
        assert!(!g.mine_exploded(0));
    }

    #[test]
    fn pressing_the_wrong_lane_never_triggers_a_mine() {
        let mines = vec![Mine {
            time_ms: 1000.0,
            lane: 0,
            damage: 40,
        }];
        let mut g = Game::new(chart_with_mines(mines, 4));
        g.hit(1, 1000.0);
        assert_eq!(g.miss, 0);
        assert!(!g.mine_exploded(0));
    }

    #[test]
    fn a_mine_only_detonates_once_even_on_repeated_presses() {
        let mines = vec![Mine {
            time_ms: 1000.0,
            lane: 0,
            damage: 40,
        }];
        let mut g = Game::new(chart_with_mines(mines, 4));
        g.hit(0, 1000.0);
        g.hit(0, 1010.0);
        assert_eq!(g.miss, 0);
        assert_eq!(g.gauge.value(), 0.0);
    }

    #[test]
    fn equal_early_and_late_taps_keep_their_sign_and_cancel_in_the_average() {
        let mut game = Game::new(chart_with(vec![note(1000.0, 0), note(2000.0, 0)], 4));
        for (now, offset) in [(980.0, -20.0), (2020.0, 20.0)] {
            game.hit(0, now);
            assert_eq!(game.flash.last_judgment, Some(Judgment::Perfect));
            assert_eq!(game.flash.last_offset_ms, Some(offset));
        }
        assert_eq!(game.average_offset_ms(), Some(0.0));
    }

    #[test]
    fn only_timing_judged_releases_contribute_to_the_press_average() {
        for mode in [LnMode::Ln, LnMode::Cn, LnMode::Hcn] {
            let mut chart = chart_with(vec![ln(1000.0, 2000.0, 0)], 4);
            chart.ln_mode = mode;
            let mut game = Game::new(chart);
            game.hit(0, 990.0);
            assert_eq!(game.flash.last_offset_ms, Some(-10.0));
            game.release(0, 2030.0);

            let timed = mode != LnMode::Ln;
            assert_eq!(game.flash.last_offset_ms, timed.then_some(30.0));
            assert_eq!(
                game.average_offset_ms(),
                Some(if timed { 10.0 } else { -10.0 })
            );
        }
    }

    #[test]
    fn automatic_releases_and_misses_clear_timing_feedback_without_counting() {
        let mut chart = chart_with(vec![ln(1000.0, 2000.0, 0), note(3000.0, 0)], 4);
        chart.ln_mode = LnMode::Cn;
        let mut game = Game::new(chart);
        assert_eq!(game.average_offset_ms(), None);
        game.hit(0, 1010.0);
        game.check_misses(2200.0);
        assert_eq!(game.flash.last_judgment, Some(Judgment::Perfect));
        assert_eq!(game.flash.last_offset_ms, None);
        game.check_misses(3200.0);
        assert_eq!(game.flash.last_judgment, Some(Judgment::Miss));
        assert_eq!(game.flash.last_offset_ms, None);
        assert_eq!(game.visible_notes(3000.0, 100.0).count(), 0);
        assert_eq!(game.render_visits.get(), 0);
        assert_eq!(game.average_offset_ms(), Some(10.0));
    }

    #[test]
    fn ln_start_press_marks_it_held_but_not_hit() {
        let mut g = Game::new(chart_with(vec![ln(1000.0, 2000.0, 0)], 4));
        g.hit(0, 1000.0);
        assert_eq!(g.perfect, 1, "start still scores like a tap");
        assert!(!g.note_state(0).hit, "hit stays false until release");
        assert!(g.note_state(0).held_since.is_some());
    }

    #[test]
    fn ln_release_within_window_scores_and_marks_hit() {
        let mut g = Game::new(chart_with(vec![ln(1000.0, 2000.0, 0)], 4));
        g.hit(0, 1000.0);
        g.release(0, 2000.0);
        assert_eq!(g.perfect, 2, "start + release both perfect");
        assert!(g.note_state(0).hit);
        assert!(g.note_state(0).held_since.is_none());
    }

    #[test]
    fn release_judges_each_tail_by_its_end_time_and_leaves_other_lanes_held() {
        for (mode, perfect, miss) in [(LnMode::Ln, 3, 2), (LnMode::Cn, 4, 1), (LnMode::Hcn, 4, 1)] {
            let mut chart = chart_with(
                vec![
                    ln(1000.0, 2000.0, 0),
                    ln(1500.0, 2500.0, 0),
                    ln(1500.0, 2000.0, 1),
                ],
                4,
            );
            chart.ln_mode = mode;
            let mut game = Game::new(chart);
            game.hit(0, 1000.0);
            game.hit(0, 1500.0);
            game.hit(1, 1500.0);

            game.release(0, 1990.0);

            assert_eq!((game.perfect, game.miss), (perfect, miss), "{mode:?}");
            assert_eq!(game.note_state(2).held_since, Some(1500.0));
            game.check_misses(3000.0);
            assert_eq!((game.perfect, game.miss), (perfect + 1, miss), "{mode:?}");
        }
    }

    #[test]
    fn ln_release_far_from_end_is_a_miss() {
        let mut g = Game::new(chart_with(vec![ln(1000.0, 2000.0, 0)], 4));
        g.hit(0, 1000.0);
        // Release ~500ms early, well outside WINDOW_GOOD.
        g.release(0, 1500.0);
        assert_eq!(g.flash.last_miss_at, Some(1500.0));
        assert_eq!(g.gauge.value(), 94.0);
        assert_eq!(g.miss, 1);
        assert_eq!(g.combo, 0);
    }

    #[test]
    fn hit_will_not_repick_a_held_ln() {
        let mut g = Game::new(chart_with(vec![ln(1000.0, 2000.0, 0)], 4));
        g.hit(0, 1000.0);
        let ks = g.hit(0, 1010.0);
        assert_eq!(ks, Some(1), "second press replays the assigned keysound");
        assert_eq!(g.perfect, 1, "no second Perfect awarded");
    }

    #[test]
    fn check_misses_auto_releases_held_ln_past_end_window_as_perfect() {
        let mut g = Game::new(chart_with(vec![ln(1000.0, 2000.0, 0)], 4));
        g.hit(0, 1000.0);
        g.check_misses(2000.0 + MISS_AFTER + 1.0);
        assert_eq!(g.perfect, 2, "auto-release keeps the perfect tier");
        assert!(g.note_state(0).hit);
    }

    #[test]
    fn check_misses_flags_ln_whose_start_was_never_hit_as_miss() {
        let mut g = Game::new(chart_with(vec![ln(1000.0, 2000.0, 0)], 4));
        g.check_misses(1000.0 + MISS_AFTER + 1.0);
        assert_eq!(g.miss, 1);
        assert!(g.note_state(0).hit);
    }

    #[test]
    fn release_on_lane_that_isnt_holding_is_a_noop() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 0)], 4));
        g.release(0, 1000.0);
        assert_eq!(g.perfect + g.great + g.good + g.miss, 0);
    }

    #[test]
    fn chord_notes_are_hit_independently_per_lane() {
        let mut g = Game::new(chart_with(vec![note(1000.0, 0), note(1000.0, 1)], 4));
        g.hit(0, 1000.0);
        g.hit(1, 1000.0);
        assert_eq!(g.perfect, 2);
        assert_eq!(g.combo, 2);
        assert!(g.note_states().iter().all(|n| n.hit));
    }
}
