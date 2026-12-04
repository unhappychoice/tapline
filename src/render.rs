use crate::chart::{difficulty_label, BgaLayer, Modifier, TextEvent};
use crate::game::{Game, Judgment};
use crossterm::{
    cursor, queue,
    style::{self, Color, Print, ResetColor, SetForegroundColor},
    terminal,
};
use std::io::{Stdout, Write};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

mod note_span;

pub const APPROACH_MS: f64 = 1000.0;
pub const LANE_WIDTH: u16 = 7;

/// Look up the anchor-key color for labels and ordinary notes.
fn lane_key_color(game: &Game, lane: usize) -> Color {
    let keys = game
        .chart()
        .keys
        .get(lane)
        .map(|v| v.as_slice())
        .unwrap_or(&[]);
    key_label_color(keys)
}

fn note_style(game: &Game, lane: usize, held: bool) -> (u16, u16, Color) {
    let scratch = game
        .chart()
        .lanes
        .get(lane)
        .is_some_and(|lane| lane.role == crate::chart::LaneRole::Scratch);
    let (offset, width) = if scratch { (1, 6) } else { (2, 4) };
    let color = match (held, scratch) {
        (true, _) => Color::Yellow,
        (_, true) => Color::Red,
        _ => lane_key_color(game, lane),
    };
    (offset, width, color)
}

/// Highlight `D`, `K`, and Space in blue (they're the anchor keys the player
/// uses to orient their hands); every other key label stays white.
fn key_label_color(keys: &[char]) -> Color {
    if keys.iter().any(|c| {
        let up = c.to_ascii_uppercase();
        up == 'D' || up == 'K' || *c == ' '
    }) {
        Color::Blue
    } else {
        Color::White
    }
}

/// Rectangles for the play field, computed from terminal size and lane count.
/// Extracted so the layout math is testable without a real terminal.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PlayLayout {
    x0: u16,
    field_width: u16,
    top: u16,
    bottom: u16,
    lane_height: u16,
    approach_distance: f64,
}

impl PlayLayout {
    fn compute(cols: u16, rows: u16, lane_count: usize) -> Option<Self> {
        let lanes = lane_count as u16;
        let field_width = LANE_WIDTH * lanes + 1;
        let x0 = cols.saturating_sub(field_width) / 2;
        let top = 5u16;
        let bottom = rows.saturating_sub(4);
        if cols < field_width || bottom < top + 4 {
            return None;
        }
        Some(Self {
            x0,
            field_width,
            top,
            bottom,
            lane_height: bottom - top,
            approach_distance: APPROACH_MS,
        })
    }

    fn with_scroll_speed(mut self, scroll_speed: f64) -> Self {
        self.approach_distance = APPROACH_MS / scroll_speed;
        self
    }

    fn judgment_row(&self) -> u16 {
        self.bottom - 1
    }
}

pub(crate) fn playfield_fits(cols: u16, rows: u16, lanes: usize) -> bool {
    PlayLayout::compute(cols, rows, lanes).is_some()
}

pub(crate) fn draw_size_warning(out: &mut impl Write, lanes: usize) -> anyhow::Result<()> {
    queue!(
        out,
        terminal::Clear(terminal::ClearType::All),
        cursor::MoveTo(0, 0),
        Print(format!(
            "Paused: need {}x13",
            LANE_WIDTH as usize * lanes + 1
        ))
    )?;
    Ok(())
}

/// Vertical screen position for a note whose scroll distance from now is
/// `remain` normal-speed milliseconds. `None` if the note is outside the approach or already
/// past the miss window.
fn note_screen_y(remain: f64, layout: &PlayLayout) -> Option<u16> {
    note_screen_pos(remain, layout).map(|pos| pos as u16)
}

/// Fractional screen row of a note, used for sub-cell rendering.
fn note_screen_pos(remain: f64, layout: &PlayLayout) -> Option<f64> {
    if !(-60.0..=layout.approach_distance).contains(&remain) {
        return None;
    }
    let frac = (1.0 - (remain / layout.approach_distance)).clamp(0.0, 1.0);
    Some(layout.top as f64 + frac * (layout.lane_height - 1) as f64)
}

/// Vertical screen range (top row, bottom row) covered by a long note whose
/// endpoints have the given `remain` offsets. Returns `None` when the note is
/// entirely off-screen — either both endpoints past the miss window or both
/// past the approach horizon.
#[cfg(test)]
fn long_note_screen_range(
    start_remain: f64,
    end_remain: f64,
    layout: &PlayLayout,
) -> Option<(u16, u16)> {
    long_note_screen_span(start_remain, end_remain, layout)
        .map(|(top, bottom)| (top as u16, bottom as u16))
}

/// Fractional (top, bottom) rows of a long note's head positions.
fn long_note_screen_span(
    start_remain: f64,
    end_remain: f64,
    layout: &PlayLayout,
) -> Option<(f64, f64)> {
    if start_remain > layout.approach_distance && end_remain > layout.approach_distance {
        return None;
    }
    if start_remain < -60.0 && end_remain < -60.0 {
        return None;
    }
    let start_y = note_screen_pos(start_remain.clamp(0.0, layout.approach_distance), layout)?;
    let end_y = note_screen_pos(end_remain.clamp(0.0, layout.approach_distance), layout)?;
    Some((start_y.min(end_y), start_y.max(end_y)))
}

#[cfg(test)]
fn long_note_scroll_range(
    scroll: &crate::scroll::ScrollFrame<'_>,
    start_ms: f64,
    end_ms: f64,
    layout: &PlayLayout,
) -> Option<(u16, u16)> {
    long_note_scroll_span(scroll, start_ms, end_ms, layout)
        .map(|(top, bottom)| (top as u16, bottom as u16))
}

fn long_note_scroll_span(
    scroll: &crate::scroll::ScrollFrame<'_>,
    start_ms: f64,
    end_ms: f64,
    layout: &PlayLayout,
) -> Option<(f64, f64)> {
    let (min, max) = scroll.range(start_ms, end_ms);
    long_note_screen_span(min, max, layout)
}

/// A note is one row tall; its drawn bar spans from its top edge to one row
/// below its lowest head position.
fn note_bar(span: (f64, f64)) -> (f64, f64) {
    (span.0, span.1 + 1.0)
}

fn draw_judgment_flash(
    out: &mut impl Write,
    game: &Game,
    cols: u16,
    judgment_row: u16,
    now_ms: f64,
) -> anyhow::Result<()> {
    let elapsed = now_ms - game.flash.last_judgment_at;
    if elapsed >= 500.0 || game.flash.last_judgment.is_none() {
        return Ok(());
    }
    let (label, color) = match game.flash.last_judgment.unwrap() {
        Judgment::Perfect => ("P E R F E C T", Color::Magenta),
        Judgment::Great => ("G R E A T", Color::Green),
        Judgment::Good => ("G O O D", Color::Yellow),
        Judgment::Miss => ("M I S S", Color::Red),
    };
    let row = judgment_row.saturating_sub(2);
    let timing = match game.flash.last_offset_ms {
        Some(offset) if offset < 0.0 => " EARLY",
        Some(offset) if offset > 0.0 => " LATE",
        _ => "",
    };
    let width = (label.len() + timing.len()) as u16;
    let x = cols.saturating_sub(width) / 2;
    let fade = elapsed < 120.0;
    queue!(out, cursor::MoveTo(x, row), SetForegroundColor(color))?;
    if fade {
        queue!(out, style::SetAttribute(style::Attribute::Reverse))?;
    }
    queue!(
        out,
        style::SetAttribute(style::Attribute::Bold),
        Print(label),
        Print(timing),
        style::SetAttribute(style::Attribute::Reset),
        ResetColor
    )?;
    Ok(())
}

fn draw_judgment_counters(out: &mut impl Write, game: &Game, cols: u16) -> anyhow::Result<()> {
    let counts = [game.perfect, game.great, game.good, game.miss];
    let colors = [Color::Magenta, Color::Green, Color::Yellow, Color::Red];
    let full = ["PERFECT", "GREAT", "GOOD", "MISS"];
    let short = ["P", "Gr", "Gd", "M"];
    let cells = |labels: [&str; 4], separator: &str| {
        std::array::from_fn(|i| format!("{}{separator}{}", labels[i], counts[i]))
    };
    let width = |cells: &[String; 4], gap: u16| {
        cells.iter().map(|cell| cell.len() as u16).sum::<u16>() + 3 * gap
    };

    let mut counters = cells(full, " ");
    let mut gap = 4;
    if width(&counters, gap) > cols {
        gap = 1;
    }
    if width(&counters, gap) > cols {
        counters = cells(["PERF", "GREAT", "GOOD", "MISS"], " ");
    }
    if width(&counters, gap) > cols {
        counters = cells(short, "");
    }
    if width(&counters, gap) > cols {
        counters = std::array::from_fn(|i| format!("{}{}", short[i], compact_count(counts[i])));
    }

    let mut x = cols.saturating_sub(width(&counters, gap)) / 2;
    queue!(
        out,
        cursor::MoveTo(0, 3),
        terminal::Clear(terminal::ClearType::CurrentLine)
    )?;
    for (counter, color) in counters.iter().zip(colors) {
        queue!(
            out,
            cursor::MoveTo(x, 3),
            SetForegroundColor(color),
            Print(counter),
            ResetColor
        )?;
        x += counter.len() as u16 + gap;
    }
    Ok(())
}

fn compact_count(count: u32) -> String {
    match count {
        0..=99_999 => count.to_string(),
        100_000..=999_999 => format!("{}k", count / 1_000),
        _ => format!("{}M", count / 1_000_000),
    }
}

fn format_lane_key(keys: &[char]) -> String {
    let labels: Vec<String> = keys.iter().map(display_key).collect();
    let joined = labels.join("/");
    let joined = if joined.chars().count() > usize::from(LANE_WIDTH) {
        labels[0].clone()
    } else {
        joined
    };
    let visible_width = joined.chars().count();
    let target = 3;
    if visible_width >= target {
        joined
    } else {
        format!("{:^3}", joined)
    }
}

fn format_key_hint(keys: &[Vec<char>]) -> String {
    keys.iter()
        .map(|ks| ks.iter().map(display_key).collect::<Vec<_>>().join("/"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn display_key(c: &char) -> String {
    if *c == ' ' {
        "SPACE".to_string()
    } else {
        c.to_string()
    }
}

pub enum AudioMode {
    Silent,
    Samples,
    Synth,
}

pub fn format_audio_badge(
    mode: AudioMode,
    audio_on: bool,
    samples: usize,
    failures: usize,
) -> String {
    match mode {
        AudioMode::Silent => return "silent (--no-audio)".to_string(),
        _ if !audio_on => return "silent (audio backend unavailable)".to_string(),
        _ => {}
    }
    let mut badge = match (mode, samples) {
        (_, 0) => "audio on · synth mode".to_string(),
        (AudioMode::Synth, _) => format!("synth notes · {samples} samples"),
        _ => format!("audio on · {samples} samples"),
    };
    if failures > 0 {
        badge.push_str(&format!(" · {failures} failed to decode"));
    }
    badge
}

/// Compact HUD tag with chart-local object IDs and dashes for inactive layers.
pub fn format_bga_badge(
    bga_bank: &crate::bga::ImageBank,
    now_ms: f64,
    object_id_base: u32,
) -> Option<String> {
    if !bga_bank.has_bga_events() {
        return None;
    }
    let fmt = |layer: BgaLayer| -> String {
        bga_bank
            .active_bga_id(layer, now_ms)
            .map(|id| bmp_id_label(id, object_id_base))
            .unwrap_or_else(|| "--".to_string())
    };
    Some(format!(
        "BGA {}·{}·{}",
        fmt(BgaLayer::Base),
        fmt(BgaLayer::Overlay),
        fmt(BgaLayer::Poor)
    ))
}

fn bmp_id_label(id: u32, object_id_base: u32) -> String {
    const DIGITS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let base = if object_id_base == 62 { 62 } else { 36 };
    if id >= base * base {
        return format!("{:2X}", id.min(0xFF));
    }
    let a = (id / base) as usize;
    let b = (id % base) as usize;
    format!("{}{}", DIGITS[a] as char, DIGITS[b] as char)
}

/// Appends the subtitle in `~…~` after the title when present.
pub fn format_title_line(title: &str, subtitle: &str) -> String {
    let title = crate::terminal_text::sanitize(title);
    let subtitle = crate::terminal_text::sanitize(subtitle);
    let t = if title.is_empty() { "TAPLINE" } else { &title };
    if subtitle.is_empty() {
        t.to_string()
    } else {
        format!("{}  ~{}~", t, subtitle)
    }
}

/// Formats the artist line (with optional subartist) as `— artist / subartist`.
pub fn format_artist_line(artist: &str, subartist: &str) -> Option<String> {
    let artist = crate::terminal_text::sanitize(artist);
    let subartist = crate::terminal_text::sanitize(subartist);
    if artist.is_empty() && subartist.is_empty() {
        return None;
    }
    let core = match (artist.is_empty(), subartist.is_empty()) {
        (true, _) => subartist.to_string(),
        (_, true) => artist.to_string(),
        _ => format!("{} / {}", artist, subartist),
    };
    Some(format!("— {}", core))
}

fn format_difficulty_badge(game: &Game) -> String {
    let lv = game.chart().playlevel.map(|v| format!("Lv {}", v));
    let dif = match difficulty_label(game.chart().difficulty) {
        "" => None,
        s => Some(s.to_string()),
    };
    let bpm = format!("BPM {:.0}", game.chart().bpm);
    let mut parts: Vec<String> = Vec::new();
    if let Some(d) = dif {
        parts.push(d);
    }
    if let Some(l) = lv {
        parts.push(l);
    }
    parts.push(bpm);
    parts.push(format!("{}K", game.chart().lane_count));
    match game.chart().modifier {
        Modifier::Off => {}
        Modifier::Random => parts.push("RANDOM".into()),
        Modifier::Mirror => parts.push("MIRROR".into()),
    }
    if !game.chart().genre.is_empty() {
        parts.push(crate::terminal_text::sanitize(&game.chart().genre));
    }
    parts.join("  ·  ")
}

fn song_text_at(events: &[TextEvent], now_ms: f64) -> Option<String> {
    #[cfg(test)]
    tests::SONG_TEXT_COMPARISONS.set(0);
    let index = crate::search::latest_at_or_before(
        events,
        now_ms,
        |event| event.time_ms,
        || {
            #[cfg(test)]
            tests::SONG_TEXT_COMPARISONS.set(tests::SONG_TEXT_COMPARISONS.get() + 1);
        },
    )?;
    Some(crate::terminal_text::sanitize(&events[index].text))
}

fn draw_song_text(
    out: &mut impl Write,
    events: &[TextEvent],
    now_ms: f64,
    cols: u16,
) -> anyhow::Result<()> {
    queue!(
        out,
        cursor::MoveTo(0, 0),
        terminal::Clear(terminal::ClearType::CurrentLine)
    )?;
    if let Some(text) = song_text_at(events, now_ms) {
        let mut width = 0;
        let visible: String = text
            .chars()
            .take_while(|c| {
                width += unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0);
                width <= usize::from(cols)
            })
            .collect();
        queue!(out, Print(visible))?;
    }
    Ok(())
}

fn format_gauge(game: &Game, cols: u16) -> String {
    format_gauge_to_width(game, game.gauge.is_clear(), cols)
}

fn format_result_gauge(game: &Game, cols: u16) -> String {
    format_gauge_to_width(game, game.completed && game.gauge.is_clear(), cols)
}

fn format_gauge_to_width(game: &Game, clear: bool, cols: u16) -> String {
    let full = format_gauge_status(game, clear, true);
    if full.len() <= usize::from(cols) {
        full
    } else {
        format_gauge_status(game, clear, false)
    }
}

fn format_gauge_status(game: &Game, clear: bool, show_bar: bool) -> String {
    let gauge = &game.gauge;
    let filled = (gauge.value() / 5.0).floor() as usize;
    let bar = if show_bar {
        format!(" [{}{}]", "=".repeat(filled), "-".repeat(20 - filled))
    } else {
        String::new()
    };
    format!(
        "{}{bar} {:>5.1}%  {:<6}",
        gauge.label(),
        (gauge.value() * 10.0).floor() / 10.0,
        if clear { "CLEAR" } else { "FAILED" }
    )
}

pub(crate) fn bga_panel_visible(cols: u16, rows: u16, lanes: usize) -> bool {
    PlayLayout::compute(cols, rows, lanes)
        .is_some_and(|layout| crate::bga::panel_width(layout.x0, layout.lane_height).is_some())
}

fn format_gameplay_score(game: &Game, cols: u16) -> String {
    let (score, combo, acc) = (game.score, game.combo, game.accuracy());
    let full = format!("score {score:>6}    combo {combo:>3}    acc {acc:>5.1}%");
    if full.len() <= usize::from(cols) {
        return full;
    }
    let compact = format!("score {score} combo {combo} acc {acc:.1}%");
    if compact.len() <= usize::from(cols) {
        return compact;
    }
    let short = format!("S{score} C{combo} {acc:.1}%");
    if short.len() <= usize::from(cols) {
        return short;
    }
    format!("S{score}C{combo} {acc:.1}%")
}

fn draw_gameplay_stats(
    out: &mut impl Write,
    game: &Game,
    bank: &crate::bga::ImageBank,
    cols: u16,
    now_ms: f64,
) -> anyhow::Result<()> {
    let hud = format_gameplay_score(game, cols);
    let hud_width = hud.len() as u16;
    let hud_x = cols.saturating_sub(hud_width) / 2;
    queue!(
        out,
        cursor::MoveTo(hud_x, 2),
        terminal::Clear(terminal::ClearType::CurrentLine),
        Print(hud)
    )?;

    if let Some(tag) = format_bga_badge(bank, now_ms, game.chart().object_id_base) {
        let tag_x = cols.saturating_sub(tag.width() as u16 + 2);
        if tag_x > hud_x + hud_width {
            queue!(
                out,
                cursor::MoveTo(tag_x, 2),
                SetForegroundColor(Color::Blue),
                Print(tag),
                ResetColor
            )?;
        }
    }

    draw_judgment_counters(out, game, cols)?;
    let gauge = format_gauge(game, cols);
    queue!(
        out,
        cursor::MoveTo(cols.saturating_sub(gauge.len() as u16) / 2, 4),
        Print(gauge)
    )?;
    Ok(())
}

/// Draw the play field using notes near the current time and active long notes.
pub fn draw(
    out: &mut impl Write,
    game: &Game,
    bga: &crate::bga::Presentation,
    now_ms: f64,
) -> anyhow::Result<()> {
    draw_at_size(out, game, bga, terminal::size()?, now_ms, 1.0)
}

pub(crate) fn draw_at_size(
    out: &mut impl Write,
    game: &Game,
    bga: &crate::bga::Presentation,
    (cols, rows): (u16, u16),
    now_ms: f64,
    scroll_speed: f64,
) -> anyhow::Result<()> {
    let lanes = game.chart().lane_count as u16;
    let Some(layout) = PlayLayout::compute(cols, rows, game.chart().lane_count) else {
        return Ok(());
    };
    let layout = layout.with_scroll_speed(scroll_speed);
    let PlayLayout {
        x0,
        field_width,
        top,
        bottom,
        ..
    } = layout;

    queue!(out, terminal::BeginSynchronizedUpdate)?;

    draw_song_text(out, &game.chart().text_events, now_ms, cols)?;

    let title = format_title_line(&game.chart().title, &game.chart().subtitle);
    queue!(
        out,
        cursor::MoveTo(cols.saturating_sub(title.chars().count() as u16) / 2, 1),
        SetForegroundColor(Color::Magenta),
        Print(&title),
        ResetColor
    )?;

    draw_gameplay_stats(out, game, &bga.bank, cols, now_ms)?;

    crate::bga::draw(out, game, &bga.bank, now_ms, x0, top, bottom - top)?;

    for lane in 0..lanes {
        let lx = x0 + 1 + lane * LANE_WIDTH;
        for r in top..bottom {
            queue!(
                out,
                cursor::MoveTo(lx, r),
                SetForegroundColor(Color::DarkGrey),
                Print("│      ")
            )?;
        }
        queue!(out, cursor::MoveTo(lx + LANE_WIDTH, top), Print("│"))?;
    }
    queue!(out, ResetColor)?;

    let judgment_row = layout.judgment_row();
    for x in x0..(x0 + field_width) {
        queue!(
            out,
            cursor::MoveTo(x, judgment_row),
            SetForegroundColor(Color::White),
            Print("═")
        )?;
    }
    queue!(out, ResetColor)?;

    for lane in 0..(lanes as usize) {
        let lane_left = x0 + 1 + lane as u16 * LANE_WIDTH;
        let flash = now_ms
            - game
                .flash
                .last_lane_hit
                .get(lane)
                .copied()
                .unwrap_or(-9999.0)
            < 120.0;
        let keys = game
            .chart()
            .keys
            .get(lane)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        let color = if flash {
            Color::Yellow
        } else {
            lane_key_color(game, lane)
        };
        let display = format_lane_key(keys);
        let lx = lane_left + (LANE_WIDTH - display.chars().count() as u16) / 2;
        queue!(
            out,
            cursor::MoveTo(lx, bottom + 1),
            SetForegroundColor(color),
            style::SetAttribute(style::Attribute::Bold),
            Print(display),
            style::SetAttribute(style::Attribute::Reset),
            ResetColor
        )?;
    }

    draw_notes_and_mines(out, game, now_ms, &layout)?;

    draw_judgment_flash(out, game, cols, layout.judgment_row(), now_ms)?;

    let key_hint = format_key_hint(&game.chart().keys);
    let quit_hint = "  ·  quit Esc / Q";
    let (keys, _) = fit_terminal_line(
        &format!("keys {key_hint}"),
        cols.saturating_sub(quit_hint.chars().count() as u16),
    );
    let hint = format!("{keys}{quit_hint}");
    queue!(
        out,
        cursor::MoveTo(
            cols.saturating_sub(hint.chars().count() as u16) / 2,
            rows - 1
        ),
        SetForegroundColor(Color::DarkGrey),
        Print(hint),
        ResetColor
    )?;

    queue!(out, terminal::EndSynchronizedUpdate)?;
    out.flush()?;
    Ok(())
}

fn draw_notes_and_mines(
    out: &mut impl Write,
    game: &Game,
    now_ms: f64,
    layout: &PlayLayout,
) -> anyhow::Result<()> {
    let x0 = layout.x0;
    let scroll = game.scroll.frame(game.chart(), now_ms);
    for mine in game.visible_mines(now_ms, layout.approach_distance) {
        let Some(y) = note_screen_y(scroll.distance(mine.time_ms), layout) else {
            continue;
        };
        let lx = x0 + 1 + mine.lane as u16 * LANE_WIDTH + 2;
        queue!(
            out,
            cursor::MoveTo(lx, y),
            SetForegroundColor(Color::Red),
            style::SetAttribute(style::Attribute::Bold),
            Print("[><]"),
            style::SetAttribute(style::Attribute::Reset),
            ResetColor
        )?;
    }

    let mut bars = Vec::new();
    for (note, state) in game.visible_notes(now_ms, layout.approach_distance) {
        let (offset, width, color) = note_style(game, note.lane, state.held_since.is_some());
        let lx = x0 + 1 + note.lane as u16 * LANE_WIDTH + offset;
        match note.end_ms {
            None => {
                let Some(y) = note_screen_pos(scroll.distance(note.time_ms), layout) else {
                    continue;
                };
                bars.push(note_span::Bar {
                    x: lx,
                    width,
                    span: note_bar((y, y)),
                    color,
                });
            }
            Some(end_ms) => {
                if let Some(span) = long_note_scroll_span(&scroll, note.time_ms, end_ms, layout) {
                    bars.push(note_span::Bar {
                        x: lx,
                        width,
                        span: note_bar(span),
                        color,
                    });
                }
            }
        }
    }
    note_span::draw_bars(out, &bars)
}

#[derive(Default)]
pub(crate) struct IntroArtwork {
    size: (u16, u16),
    pixels: Option<image::RgbaImage>,
}

impl IntroArtwork {
    pub(crate) fn prepare(&mut self, chart: &crate::chart::Chart, size: (u16, u16)) {
        if self.size != size {
            self.size = size;
            let (_, _, width, height) = stagefile_area(size);
            self.pixels =
                crate::artwork::prepare(&chart.asset_dir, &chart.stagefile, (width, height));
        }
    }

    fn draw(&self, out: &mut impl Write) -> std::io::Result<()> {
        if let Some(pixels) = &self.pixels {
            crate::artwork::draw_pixels(out, pixels, stagefile_area(self.size))?;
        }
        Ok(())
    }
}

fn stagefile_area((cols, rows): (u16, u16)) -> (u16, u16, u16, u16) {
    (0, 0, cols, (rows / 2).saturating_sub(4))
}

pub fn draw_intro(
    out: &mut impl Write,
    game: &Game,
    countdown_ms: f64,
    audio_on: bool,
) -> anyhow::Result<()> {
    draw_intro_full(out, game, countdown_ms, AudioMode::Samples, audio_on, 0, 0)
}

pub fn draw_intro_full(
    out: &mut impl Write,
    game: &Game,
    countdown_ms: f64,
    mode: AudioMode,
    audio_on: bool,
    samples_loaded: usize,
    decode_failures: usize,
) -> anyhow::Result<()> {
    let size = terminal::size()?;
    queue!(out, terminal::BeginSynchronizedUpdate)?;
    crate::artwork::draw(
        out,
        &game.chart().asset_dir,
        &game.chart().stagefile,
        stagefile_area(size),
    )?;
    draw_intro_content(
        out,
        game,
        countdown_ms,
        mode,
        audio_on,
        (samples_loaded, decode_failures),
        size,
    )
}

pub(crate) fn draw_prepared_intro(
    out: &mut impl Write,
    game: &Game,
    countdown_ms: f64,
    mode: AudioMode,
    audio_on: bool,
    samples: (usize, usize),
    artwork: &IntroArtwork,
) -> anyhow::Result<()> {
    queue!(out, terminal::BeginSynchronizedUpdate)?;
    artwork.draw(out)?;
    draw_intro_content(
        out,
        game,
        countdown_ms,
        mode,
        audio_on,
        samples,
        artwork.size,
    )
}

fn draw_intro_content(
    out: &mut impl Write,
    game: &Game,
    countdown_ms: f64,
    mode: AudioMode,
    audio_on: bool,
    (samples_loaded, decode_failures): (usize, usize),
    (cols, rows): (u16, u16),
) -> anyhow::Result<()> {
    let title = format_title_line(&game.chart().title, &game.chart().subtitle);
    queue!(
        out,
        cursor::MoveTo(
            cols.saturating_sub(title.chars().count() as u16) / 2,
            (rows / 2).saturating_sub(3)
        ),
        SetForegroundColor(Color::Magenta),
        style::SetAttribute(style::Attribute::Bold),
        Print(&title),
        style::SetAttribute(style::Attribute::Reset),
        ResetColor
    )?;
    if let Some(art) = format_artist_line(&game.chart().artist, &game.chart().subartist) {
        queue!(
            out,
            cursor::MoveTo(
                cols.saturating_sub(art.chars().count() as u16) / 2,
                (rows / 2).saturating_sub(2)
            ),
            SetForegroundColor(Color::DarkGrey),
            Print(&art),
            ResetColor
        )?;
    }
    let badge = format_difficulty_badge(game);
    if !badge.is_empty() {
        queue!(
            out,
            cursor::MoveTo(
                cols.saturating_sub(badge.chars().count() as u16) / 2,
                (rows / 2).saturating_sub(1)
            ),
            SetForegroundColor(Color::Cyan),
            Print(&badge),
            ResetColor
        )?;
    }
    let key_hint = format_key_hint(&game.chart().keys);
    let (msg, width) = fit_terminal_line(&format!("hit  {key_hint}  on the line"), cols);
    queue!(
        out,
        cursor::MoveTo(cols.saturating_sub(width) / 2, rows / 2),
        Print(msg)
    )?;
    let n = (countdown_ms / 1000.0).ceil() as u32;
    let count = format!("{}", n.max(1));
    queue!(
        out,
        cursor::MoveTo(cols.saturating_sub(count.len() as u16) / 2, rows / 2 + 2),
        SetForegroundColor(Color::Yellow),
        style::SetAttribute(style::Attribute::Bold),
        Print(count),
        style::SetAttribute(style::Attribute::Reset),
        ResetColor
    )?;
    let badge = format_audio_badge(mode, audio_on, samples_loaded, decode_failures);
    queue!(
        out,
        cursor::MoveTo(
            cols.saturating_sub(badge.chars().count() as u16) / 2,
            rows.saturating_sub(2)
        ),
        SetForegroundColor(if decode_failures > 0 {
            Color::Yellow
        } else {
            Color::DarkGrey
        }),
        Print(&badge),
        ResetColor
    )?;
    queue!(out, terminal::EndSynchronizedUpdate)?;
    out.flush()?;
    Ok(())
}

pub fn format_progress(game: &Game, previous: Option<&crate::results::Record>) -> String {
    if !game.completed {
        return "Interrupted: not saved".into();
    }
    match previous {
        None => "First completed play!".into(),
        Some(record) => format!(
            "vs best: score {:+} | accuracy {:+.2}pp | combo {:+}{}",
            i64::from(game.score) - i64::from(record.best.score),
            game.accuracy() - record.best.accuracy,
            i64::from(game.max_combo) - i64::from(record.best.max_combo),
            if game.gauge.is_clear() && !record.best.clear {
                " | NEW CLEAR!"
            } else {
                ""
            }
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultDestination {
    Selector,
    Exit,
}

pub fn draw_result_with_progress(
    out: &mut Stdout,
    game: &Game,
    progress: &str,
) -> anyhow::Result<()> {
    draw_result_with_destination(out, game, progress, ResultDestination::Exit)
}

pub fn draw_result_with_destination(
    out: &mut Stdout,
    game: &Game,
    progress: &str,
    destination: ResultDestination,
) -> anyhow::Result<()> {
    let (cols, rows) = terminal::size()?;
    draw_result_content(out, game, cols, rows, progress, destination)
}

pub fn draw_result(out: &mut Stdout, game: &Game) -> anyhow::Result<()> {
    let (cols, rows) = terminal::size()?;
    draw_result_to(out, game, cols, rows)
}

fn draw_result_to<W: Write>(out: &mut W, game: &Game, cols: u16, rows: u16) -> anyhow::Result<()> {
    draw_result_content(out, game, cols, rows, "", ResultDestination::Exit)
}

pub(crate) fn draw_result_content<W: Write>(
    out: &mut W,
    game: &Game,
    cols: u16,
    rows: u16,
    progress: &str,
    destination: ResultDestination,
) -> anyhow::Result<()> {
    queue!(out, terminal::BeginSynchronizedUpdate)?;
    let lines = result_lines(game, cols, progress, destination);
    let visible = lines.len().min(usize::from(rows));
    let start = (usize::from(rows) - visible) / 2;
    let skipped = lines.len() - visible;
    for (y, (text, color)) in (start..).zip(lines.into_iter().skip(skipped)) {
        let (text, width) = fit_terminal_line(&text, cols);
        if !text.is_empty() {
            queue!(
                out,
                cursor::MoveTo((cols - width) / 2, y as u16),
                SetForegroundColor(color),
                Print(text),
                ResetColor
            )?;
        }
    }
    queue!(out, terminal::EndSynchronizedUpdate)?;
    out.flush()?;
    Ok(())
}

fn result_lines(
    game: &Game,
    cols: u16,
    progress: &str,
    destination: ResultDestination,
) -> Vec<(String, Color)> {
    let mut lines = vec![
        ("R E S U L T".into(), Color::Magenta),
        (format!("score       {:>6}", game.score), Color::White),
        (format!("max combo   {:>6}", game.max_combo), Color::Cyan),
        (
            format!("accuracy    {:>5.1}%", game.accuracy()),
            Color::Green,
        ),
        (format_result_gauge(game, cols), Color::Yellow),
    ];
    lines.extend(judgment_lines(game, cols).map(|line| (line, Color::DarkGrey)));
    if let Some(offset) = game.average_offset_ms() {
        let summary = if offset.abs() < 0.05 {
            "Avg timing: 0.0 ms".into()
        } else {
            let direction = if offset < 0.0 { "early" } else { "late" };
            format!("Avg timing: {:.1} ms {direction}", offset.abs())
        };
        lines.push((summary, Color::DarkGrey));
    }
    if !game.chart().maker.is_empty() {
        lines.push((format!("chart by {}", game.chart().maker), Color::DarkGrey));
    }
    lines.extend(progress_lines(progress, cols).map(|line| (line, Color::Yellow)));
    let prompt = match destination {
        ResultDestination::Selector => "R: retry / other: selector",
        ResultDestination::Exit => "R: retry / other: exit",
    };
    lines.push((prompt.into(), Color::DarkGrey));
    lines
}

fn judgment_lines(game: &Game, cols: u16) -> impl Iterator<Item = String> {
    let full = format!(
        "perfect {}   great {}   good {}   miss {}",
        game.perfect, game.great, game.good, game.miss
    );
    let first = format!("P {} Gr {}", game.perfect, game.great);
    let second = format!("Gd {} M {}", game.good, game.miss);
    let cols = usize::from(cols);
    let lines = if full.len() <= cols {
        [Some(full), None]
    } else if first.len() + 1 + second.len() <= cols {
        [Some(format!("{first} {second}")), None]
    } else {
        [Some(first), Some(second)]
    };
    lines.into_iter().flatten()
}

fn progress_lines(progress: &str, cols: u16) -> impl Iterator<Item = String> {
    let mut lines: Vec<String> = Vec::new();
    for section in progress.split(" | ").filter(|section| !section.is_empty()) {
        match lines.last_mut() {
            Some(line) if line.len() + 3 + section.len() <= usize::from(cols) => {
                line.push_str(" | ");
                line.push_str(section);
            }
            _ => lines.push(section.into()),
        }
    }
    lines.into_iter()
}

fn fit_terminal_line(text: &str, cols: u16) -> (String, u16) {
    let mut text = crate::terminal_text::sanitize(text);
    let mut width = 0;
    let mut end = 0;
    for grapheme in text.graphemes(true) {
        let next = width + grapheme.width();
        if next > usize::from(cols) {
            break;
        }
        width = next;
        end += grapheme.len();
    }
    text.truncate(end);
    (text, width as u16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart::{keys_for, BgaEvent, Chart, Note};
    use crate::game::Game;

    #[test]
    fn result_sanitizes_maker_controls_and_preserves_unicode_credits() {
        let controls: String = (0..=0x9f)
            .filter_map(char::from_u32)
            .filter(|c| c.is_control())
            .collect();
        let credit = "Author 日本語 café 🎵";
        let mut chart = base_chart(4);
        chart.maker = format!("{credit}\x1b]52;c;VEVTVA==\x07\x1b[2J\u{9b}2J{controls}");
        let mut out = Vec::new();
        draw_result_to(&mut out, &Game::new(chart.clone()), 120, 40).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        let expected = format!("chart by {credit}]52;c;VEVTVA==[2J2J");
        chart.maker = format!("{credit}]52;c;VEVTVA==[2J2J");
        let mut sanitized_out = Vec::new();
        draw_result_to(&mut sanitized_out, &Game::new(chart), 120, 40).unwrap();
        assert_eq!(rendered, String::from_utf8(sanitized_out).unwrap());
        assert!(rendered.contains(&expected));
        assert!(!rendered.contains("\x1b]52"));
        assert!(!rendered.contains("\x1b[2J"));
        assert!(rendered.contains("R E S U L T"));
    }

    #[test]
    fn result_credit_fits_complete_emoji_within_the_terminal_width() {
        let prefix = "chart by 123456789012345678";
        for emoji in ["❤️", "1️⃣", "👩‍💻"] {
            let credit = format!("{prefix}{emoji}!");
            assert_eq!(fit_terminal_line(&credit, 28), (prefix.into(), 27));
            assert_eq!(
                fit_terminal_line(&credit, 29),
                (format!("{prefix}{emoji}"), 29)
            );
        }
    }

    #[test]
    fn result_prompts_for_its_dismissal_destination() {
        let game = Game::new(base_chart(4));
        for (destination, prompt) in [
            (ResultDestination::Selector, "R: retry / other: selector"),
            (ResultDestination::Exit, "R: retry / other: exit"),
        ] {
            let mut out = Vec::new();
            draw_result_content(
                &mut out,
                &game,
                120,
                40,
                "First completed play!",
                destination,
            )
            .unwrap();
            let rendered = String::from_utf8(out).unwrap();
            assert!(rendered.contains(prompt));
            assert_eq!(rendered.matches("R: retry").count(), 1);
        }
    }

    thread_local! {
        pub(super) static SONG_TEXT_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn base_chart(lane_count: usize) -> Chart {
        Chart {
            title: "Song".into(),
            artist: "Artist".into(),
            bpm: 140.0,
            playlevel: Some(4),
            difficulty: Some(2),
            notes: vec![Note {
                time_ms: 1000.0,
                lane: 0,
                keysound: None,
                end_ms: None,
            }],
            duration_ms: 30_000.0,
            lane_count,
            keys: keys_for(lane_count),
            lanes: crate::chart::Lane::ordinary(lane_count),
            ..Chart::default()
        }
    }

    #[test]
    fn scratch_styles_follow_layout_and_fit_lane_interiors() {
        for (count, scratches) in [
            (6, vec![5]),
            (8, vec![7]),
            (12, vec![5, 11]),
            (16, vec![7, 15]),
        ] {
            let mut chart = base_chart(count);
            chart.lanes = crate::chart::Lane::sides(
                if count >= 12 { count / 2 } else { count },
                (count >= 12).then_some(count / 2),
                true,
                true,
            );
            let game = Game::new(chart);
            for lane in 0..count {
                let scratch = scratches.contains(&lane);
                let (offset, width, color) = note_style(&game, lane, false);
                assert_eq!((offset, width), if scratch { (1, 6) } else { (2, 4) });
                assert!(offset > 0 && offset + width <= LANE_WIDTH);
                assert_eq!(
                    color,
                    if scratch {
                        Color::Red
                    } else {
                        lane_key_color(&game, lane)
                    }
                );
                assert_eq!(
                    note_style(&game, lane, true),
                    (offset, width, Color::Yellow)
                );
            }
        }
    }

    #[test]
    fn loaded_asymmetric_layouts_style_only_actual_scratch_lanes() {
        for (source, scratches) in [
            ("#PLAYER 3\n#00118:01\n#00125:01", vec![]),
            ("#00116:01\n#00126:01", vec![5, 11]),
            ("#00116:01\n#00129:01", vec![5]),
            ("#00119:01\n#00126:01", vec![12]),
        ] {
            let chart = crate::bms::load_bytes(
                std::path::Path::new("layout.bms"),
                source.as_bytes(),
                0.0,
                0,
            )
            .unwrap();
            let game = Game::new(chart);
            for lane in 0..game.chart().lane_count {
                let scratch = scratches.contains(&lane);
                let (offset, width, color) = note_style(&game, lane, false);
                assert_eq!((offset, width), if scratch { (1, 6) } else { (2, 4) });
                assert_eq!(
                    color,
                    if scratch {
                        Color::Red
                    } else {
                        lane_key_color(&game, lane)
                    }
                );
            }
        }
    }

    #[test]
    fn ordinary_layouts_keep_key_colors_and_four_column_notes() {
        for count in [4, 5, 7, 9, 10, 11, 13, 14, 15] {
            let game = Game::new(base_chart(count));
            for lane in 0..count {
                assert_eq!(
                    note_style(&game, lane, false),
                    (2, 4, lane_key_color(&game, lane))
                );
            }
        }
        let game = Game::new(base_chart(9));
        assert_eq!(game.chart().keys[0], vec!['A']);
        assert_eq!(note_style(&game, 0, false), (2, 4, Color::White));
    }

    #[test]
    fn trailing_song_text_is_drawn_before_completion_with_and_without_audio() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "target/tapline-trailing-text-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.bms");
        let wav = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.wav");
        std::fs::copy(wav, dir.join("tone.wav")).unwrap();
        std::fs::write(
            &path,
            "#BPM 120\n#WAV01 tone.wav\n#00001:01\n#TEXT01 Ending\n#00599:01\n",
        )
        .unwrap();
        let chart = crate::bms::load(&path, 0.0).unwrap();
        let mut bank = crate::audio::SampleBank::new(&chart.wav_paths);
        assert_eq!(bank.sample_count(), 1);
        assert_eq!(chart.text_events[0].time_ms, 10000.0);
        assert!(chart.notes.is_empty());
        assert!(chart.bga.is_empty());
        [false, true].into_iter().for_each(|enabled| {
            bank.enabled = enabled;
            [false, true].into_iter().for_each(|auto_ks| {
                let mut loaded = crate::bms::load(&path, 0.0).unwrap();
                loaded.duration_ms = bank.chart_duration_ms(&loaded, auto_ks, false, 0.0);
                assert_eq!(
                    loaded.duration_ms,
                    if enabled { 12500.0 } else { chart.duration_ms }
                );
                let mut game = Game::new(loaded);
                let mut saw_ending = false;
                (0..=game.chart().duration_ms.ceil() as u64 + 16)
                    .step_by(16)
                    .try_for_each(|now| {
                        if game.advance_completion(now as f64) {
                            return Err(());
                        }
                        let mut out = Vec::new();
                        draw_song_text(&mut out, &game.chart().text_events, now as f64, 80)
                            .unwrap();
                        saw_ending |= String::from_utf8(out).unwrap().contains("Ending");
                        Ok(())
                    })
                    .unwrap_err();
                assert!(saw_ending);
                assert!(game.completed);
            });
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn song_text_switches_at_event_times_and_can_be_cleared() {
        let events = vec![
            TextEvent {
                time_ms: 100.0,
                text: "First".into(),
            },
            TextEvent {
                time_ms: 200.0,
                text: "Second".into(),
            },
            TextEvent {
                time_ms: 300.0,
                text: "".into(),
            },
        ];
        assert_eq!(song_text_at(&[], 0.0), None);
        assert_eq!(song_text_at(&events, 99.0), None);
        assert_eq!(song_text_at(&events, 100.0).as_deref(), Some("First"));
        assert_eq!(song_text_at(&events, 199.0).as_deref(), Some("First"));
        assert_eq!(song_text_at(&events, 200.0).as_deref(), Some("Second"));
        assert_eq!(song_text_at(&events, 299.0).as_deref(), Some("Second"));
        assert_eq!(song_text_at(&events, 300.0).as_deref(), Some(""));
        assert_eq!(song_text_at(&events, 400.0).as_deref(), Some(""));
    }

    #[test]
    fn song_text_uses_last_definition_at_the_same_time() {
        let events: Vec<_> = [
            (100.0, "First"),
            (100.0, "Last"),
            (200.0, "Text"),
            (200.0, ""),
        ]
        .into_iter()
        .map(|(time_ms, text)| TextEvent {
            time_ms,
            text: text.into(),
        })
        .collect();
        [
            (99.0, None),
            (100.0, Some("Last")),
            (199.0, Some("Last")),
            (200.0, Some("")),
            (300.0, Some("")),
            (100.0, Some("Last")),
        ]
        .into_iter()
        .for_each(|(now, expected)| assert_eq!(song_text_at(&events, now).as_deref(), expected));
    }

    #[test]
    fn song_text_search_comparisons_grow_logarithmically_with_future_events() {
        assert_eq!(song_text_at(&[], 0.0), None);
        assert_eq!(SONG_TEXT_COMPARISONS.get(), 0);
        [1_usize, 100, 100_000].into_iter().for_each(|count| {
            let events: Vec<_> = (0..count)
                .map(|index| TextEvent {
                    time_ms: (index + 1) as f64 * 1000.0,
                    text: "Message".into(),
                })
                .collect();
            [0.0, 999.0, 1000.0, count as f64 * 1000.0]
                .into_iter()
                .for_each(|now| {
                    let expected = (now >= 1000.0).then_some("Message");
                    assert_eq!(song_text_at(&events, now).as_deref(), expected);
                    assert!(SONG_TEXT_COMPARISONS.get() <= count.ilog2() as usize + 2);
                });
        });
    }

    #[test]
    fn judgment_timing_flash_fits_the_minimum_playfield() {
        let layout = PlayLayout::compute(29, 13, 4).unwrap();
        for (offset, expected, column) in [
            (-20.0, "P E R F E C T EARLY", 6),
            (20.0, "P E R F E C T LATE", 6),
            (0.0, "P E R F E C T", 9),
        ] {
            let mut game = Game::new(crate::chart::built_in(120.0, 0.0));
            let note = &game.chart().notes[0];
            let now = note.time_ms + offset;
            game.hit(note.lane, now);

            let mut out = Vec::new();
            draw_judgment_flash(&mut out, &game, 29, layout.judgment_row(), now).unwrap();
            let rendered = String::from_utf8(out).unwrap();
            assert!(rendered.contains(&format!("\x1b[7;{column}H")));
            assert!(rendered.contains(&format!("{expected}\x1b[")));
        }
    }

    #[test]
    fn gameplay_stats_fit_the_minimum_four_lane_terminal() {
        let mut game = Game::new(crate::chart::built_in(120.0, 0.0));
        assert!(playfield_fits(29, 13, game.chart().lane_count));
        let bank = image_bank(&[]);
        let mut screen = crate::screen::Screen::new();
        screen.resize(29, 13);
        draw_gameplay_stats(&mut screen, &game, &bank, 29, 0.0).unwrap();
        let mut out = Vec::new();
        screen.present(&mut out).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        for expected in [
            "score 0 combo 0 acc 100.0%",
            "PERF 0",
            "GREAT 0",
            "GOOD 0",
            "MISS 0",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in {rendered:?}"
            );
        }

        game.score = 123456;
        game.combo = 123;
        game.perfect = 100;
        game.great = 20;
        game.good = 10;
        game.miss = 5;
        draw_gameplay_stats(&mut screen, &game, &bank, 29, 0.0).unwrap();
        screen.invalidate();
        let mut out = Vec::new();
        screen.present(&mut out).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        for expected in ["S123456 C123 85.9%", "P100", "Gr20", "Gd10", "M5"] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in {rendered:?}"
            );
        }
    }

    #[test]
    fn gameplay_stats_fit_when_score_and_counts_have_many_digits() {
        let mut game = Game::new(crate::chart::built_in(120.0, 0.0));
        game.score = u32::MAX;
        game.combo = u32::MAX;
        game.perfect = 1_000_000_000;
        let mut screen = crate::screen::Screen::new();
        screen.resize(29, 13);
        draw_gameplay_stats(&mut screen, &game, &image_bank(&[]), 29, 0.0).unwrap();
        let mut out = Vec::new();
        screen.present(&mut out).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("S4294967295C4294967295 100.0%"));

        game.great = 100_000;
        game.good = 100_000;
        game.miss = 100_000;
        draw_gameplay_stats(&mut screen, &game, &image_bank(&[]), 29, 0.0).unwrap();
        screen.invalidate();
        let mut out = Vec::new();
        screen.present(&mut out).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        for expected in ["P1000M", "Gr100k", "Gd100k", "M100k"] {
            assert!(rendered.contains(expected));
        }
    }

    #[test]
    fn gameplay_bga_badge_uses_the_loaded_chart_object_id_base() {
        for (header, labels) in [
            ("#BASE 62", ["0A", "0a", "zz", "zy"]),
            ("", ["0A", "0A", "ZZ", "ZY"]),
        ] {
            let source = format!("{header}\n#BPM 120\n#00104:0A0azzzy\n#00111:01\n");
            let path = std::path::Path::new("badge.bms");
            let game = Game::new(crate::bms::load_bytes(path, source.as_bytes(), 0.0, 0).unwrap());
            let bank = crate::bga::Presentation::load_assets(game.chart());
            assert_eq!(game.chart().bga.len(), labels.len());
            for (event, label) in game.chart().bga.iter().zip(labels) {
                let mut out = Vec::new();
                draw_gameplay_stats(&mut out, &game, &bank, 80, event.time_ms).unwrap();
                assert!(String::from_utf8(out)
                    .unwrap()
                    .contains(&format!("BGA {label}·--·--")));
            }
        }
    }

    #[test]
    fn gameplay_bga_badge_requires_space_to_the_right_of_accuracy() {
        let mut chart = base_chart(7);
        chart.bga.push(BgaEvent {
            time_ms: 0.0,
            layer: BgaLayer::Base,
            bmp_id: 1,
        });
        let bank = image_bank(&chart.bga);
        chart.bga.clear();
        let game = Game::new(chart);

        for (cols, badge_visible) in [(50, false), (80, true)] {
            assert!(playfield_fits(cols, 13, game.chart().lane_count));
            let mut screen = crate::screen::Screen::new();
            screen.resize(cols, 13);
            draw_gameplay_stats(&mut screen, &game, &bank, cols, 0.0).unwrap();
            let mut out = Vec::new();
            screen.present(&mut out).unwrap();
            let rendered = String::from_utf8(out).unwrap();
            assert!(rendered.contains("acc 100.0%"));
            assert_eq!(rendered.contains("BGA 01·--·--"), badge_visible);
        }
    }

    #[test]
    fn song_text_hud_clips_wide_text_and_handles_narrow_terminals() {
        let events = vec![TextEvent {
            time_ms: 0.0,
            text: "日本語の歌詞".into(),
        }];
        let mut out = Vec::new();
        draw_song_text(&mut out, &events, 0.0, 7).unwrap();
        assert!(String::from_utf8(out).unwrap().ends_with("日本語"));
        let mut narrow = Vec::new();
        draw_song_text(&mut narrow, &events, 0.0, 1).unwrap();
        assert!(!String::from_utf8(narrow).unwrap().contains('日'));
    }

    #[test]
    fn song_text_hud_uses_all_available_columns() {
        [
            ("Hello", 5, "Hello"),
            ("日本語", 6, "日本語"),
            ("a日本", 4, "a日"),
            ("e\u{301}x", 1, "e\u{301}"),
            ("x", 1, "x"),
            ("x", 0, ""),
        ]
        .into_iter()
        .for_each(|(text, cols, expected)| {
            let events = [TextEvent {
                time_ms: 0.0,
                text: text.into(),
            }];
            let mut out = Vec::new();
            draw_song_text(&mut out, &events, 0.0, cols).unwrap();
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("\x1b[1;1H\x1b[2K{expected}")
            );
        });
    }

    #[test]
    fn song_text_hud_writes_only_due_sanitized_text_and_clears_previous_content() {
        let events = vec![TextEvent {
            time_ms: 100.0,
            text: "Hello\x1b\x07".into(),
        }];
        let mut out = Vec::new();
        draw_song_text(&mut out, &events, 99.0, 80).unwrap();
        assert!(!String::from_utf8(out.clone()).unwrap().contains("Hello"));
        out.clear();
        draw_song_text(&mut out, &events, 100.0, 80).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("\x1b[2K"));
        assert!(rendered.ends_with("Hello"));
    }

    #[test]
    fn scroll_speed_changes_rendered_rows_and_visibility_without_changing_judgments() {
        use crate::chart::{Mine, ScrollEvent};

        for reversing in [false, true] {
            let time = if reversing { 2450.0 } else { 750.0 };
            let end = time + 100.0;
            let mut chart = base_chart(4);
            if reversing {
                chart.scroll.push(ScrollEvent {
                    time_ms: 1600.0,
                    multiplier: -1.0,
                });
            }
            chart.notes = vec![
                Note {
                    time_ms: time,
                    ..Note::default()
                },
                Note {
                    time_ms: time,
                    lane: 1,
                    end_ms: Some(end),
                    ..Note::default()
                },
            ];
            chart.mines = vec![
                Mine {
                    time_ms: time,
                    lane: 2,
                    damage: 10,
                },
                Mine {
                    time_ms: 1500.0,
                    lane: 3,
                    damage: 10,
                },
            ];

            let mut outcomes = Vec::new();
            for speed in [0.5, 1.0, 2.0] {
                let mut game = Game::new(chart.clone());
                let layout = PlayLayout::compute(80, 24, 4)
                    .unwrap()
                    .with_scroll_speed(speed);
                let mut output = Vec::new();
                draw_notes_and_mines(&mut output, &game, 0.0, &layout).unwrap();
                let rendered = String::from_utf8(output).unwrap();

                if speed == 2.0 {
                    assert!(rendered.is_empty());
                } else {
                    let row = if speed == 0.5 { 14 } else { 9 };
                    for lane in 0..3 {
                        let column = layout.x0 + 4 + lane * LANE_WIDTH;
                        assert!(rendered.contains(&format!("\x1b[{row};{column}H")));
                    }
                    assert_eq!(
                        rendered.matches("[><]").count(),
                        if speed == 0.5 { 2 } else { 1 }
                    );
                }

                game.hit(0, time + 60.0);
                game.hit(1, time);
                game.release(1, end);
                game.hit(2, time);
                assert_eq!((game.perfect, game.great, game.miss), (2, 1, 0));
                assert!(game.mine_exploded(0));
                outcomes.push((game.score, game.max_combo, game.gauge.value()));
            }
            assert!(outcomes.windows(2).all(|pair| pair[0] == pair[1]));
        }
    }

    #[test]
    fn long_note_body_remains_visible_across_scroll_reversals() {
        for speed in [1.0, -1.0, 0.0] {
            let mut chart = base_chart(4);
            chart.scroll = vec![
                crate::chart::ScrollEvent {
                    time_ms: 2000.0,
                    multiplier: -1.0,
                },
                crate::chart::ScrollEvent {
                    time_ms: 4000.0,
                    multiplier: 1.0,
                },
            ];
            chart.speed.push(crate::chart::ScrollEvent {
                time_ms: 0.0,
                multiplier: speed,
            });
            chart.notes = vec![Note {
                time_ms: 2000.0,
                end_ms: Some(6000.0),
                ..Note::default()
            }];
            let game = Game::new(chart);
            let layout = PlayLayout::compute(80, 24, 4).unwrap();
            let (note, _) = game.visible_notes(0.0, APPROACH_MS).next().unwrap();
            let range = long_note_scroll_range(
                &game.scroll.frame(game.chart(), 0.0),
                note.time_ms,
                note.end_ms.unwrap(),
                &layout,
            );
            let expected_top = if speed > 0.0 {
                layout.top
            } else {
                layout.judgment_row()
            };
            assert_eq!(range, Some((expected_top, layout.judgment_row())));
            if speed != 0.0 {
                assert!(long_note_screen_range(
                    game.chart().scroll_distance(2000.0, 0.0),
                    game.chart().scroll_distance(6000.0, 0.0),
                    &layout,
                )
                .is_none());
            }
        }
    }

    #[test]
    fn long_note_range_ignores_scroll_reversals_outside_its_duration() {
        let mut chart = base_chart(4);
        chart.scroll.push(crate::chart::ScrollEvent {
            time_ms: 4000.0,
            multiplier: -1.0,
        });
        let layout = PlayLayout::compute(80, 24, 4).unwrap();
        assert_eq!(
            long_note_scroll_range(
                &crate::scroll::ScrollMap::new(&chart.scroll).frame(&chart, 0.0),
                2000.0,
                3000.0,
                &layout
            ),
            None
        );
        assert_eq!(
            long_note_scroll_range(
                &crate::scroll::ScrollMap::new(&chart.scroll).frame(&chart, 0.0),
                9000.0,
                10000.0,
                &layout
            ),
            None
        );
    }

    #[test]
    fn bmson_stop_freezes_note_row_without_delaying_judgment() {
        let chart = crate::bmson::load_bytes(
            std::path::Path::new("stop.bmson"),
            br#"{
                "version": "1.0.0",
                "info": {"title": "Stop", "artist": "Test", "init_bpm": 120, "resolution": 240},
                "stop_events": [{"y": 240, "duration": 480}],
                "sound_channels": [
                    {"name": "test.wav", "notes": [
                        {"x": 1, "y": 240}, {"x": 2, "y": 360, "c": true}
                    ]},
                    {"name": "bgm.wav", "notes": [{"x": 0, "y": 360}]}
                ]
            }"#,
            0.0,
        )
        .unwrap();
        assert!((chart.notes[0].time_ms - 500.0).abs() < 1e-9);
        let upcoming = chart.notes[1].time_ms;
        assert!((upcoming - 1750.0).abs() < 1e-9);
        assert_eq!(chart.bgm[0].time_ms, upcoming);
        assert!((chart.sample_slices[&0].duration_ms.unwrap() - 1250.0).abs() < 1e-9);

        let layout = PlayLayout::compute(80, 24, chart.lane_count).unwrap();
        let mut game = Game::new(chart);
        let row = |now| {
            let (note, _) = game
                .visible_notes(now, layout.approach_distance)
                .find(|(note, _)| note.lane == 1)
                .unwrap();
            let scroll = game.scroll.frame(game.chart(), now);
            note_screen_y(scroll.distance(note.time_ms), &layout).unwrap()
        };
        assert_eq!(row(500.0), row(1000.0));
        assert_eq!(row(500.0), row(1500.0));
        assert!(row(1600.0) > row(1500.0));

        assert_eq!(game.hit(0, 500.0), Some(0));
        assert_eq!(game.hit(1, 1750.0), Some(1));
        assert_eq!(game.perfect, 2);
    }

    #[test]
    fn half_scroll_moves_notes_half_as_fast_and_extends_visibility() {
        let mut chart = crate::chart::Chart::default();
        chart.scroll.push(crate::chart::ScrollEvent {
            time_ms: 0.0,
            multiplier: 0.5,
        });
        let layout = PlayLayout::compute(80, 109, 4).unwrap();
        let y = |time, now| note_screen_y(chart.scroll_distance(time, now), &layout).unwrap();
        assert_eq!(y(1000.0, 200.0) - y(1000.0, 0.0), 10);
        assert!(note_screen_y(chart.scroll_distance(1800.0, 0.0), &layout).is_some());
        assert_eq!(y(1000.0, 1000.0), layout.judgment_row());
    }

    #[test]
    fn scroll_candidates_include_distant_notes_and_long_notes() {
        for (scroll, speed) in [(0.5, 1.0), (1.0, 0.5), (0.0, 1.0), (-0.5, -1.0)] {
            let mut chart = base_chart(4);
            chart
                .scroll
                .extend((scroll != 1.0).then_some(crate::chart::ScrollEvent {
                    time_ms: 0.0,
                    multiplier: scroll,
                }));
            chart.speed.push(crate::chart::ScrollEvent {
                time_ms: 0.0,
                multiplier: speed,
            });
            chart.notes = vec![
                Note {
                    time_ms: 1800.0,
                    lane: 0,
                    ..Note::default()
                },
                Note {
                    time_ms: 1800.0,
                    end_ms: Some(2000.0),
                    lane: 1,
                    ..Note::default()
                },
            ];
            let game = Game::new(chart);
            let layout = PlayLayout::compute(80, 109, 4).unwrap();
            let visible: Vec<_> = game.visible_notes(0.0, APPROACH_MS).collect();
            assert_eq!(visible.len(), 2, "scroll={scroll}, speed={speed}");
            assert!(note_screen_y(game.chart().scroll_distance(1800.0, 0.0), &layout).is_some());
            assert!(long_note_screen_range(
                game.chart().scroll_distance(1800.0, 0.0),
                game.chart().scroll_distance(2000.0, 0.0),
                &layout,
            )
            .is_some());
        }
    }

    #[test]
    fn gauge_display_shows_value_and_clear_threshold() {
        let mut chart = base_chart(4);
        chart.total = Some(60.0);
        let mut game = Game::new(chart);
        assert_eq!(
            format_gauge(&game, 44),
            "NORMAL [====----------------]  20.0%  FAILED"
        );
        game.hit(0, 1000.0);
        assert_eq!(
            format_gauge(&game, 44),
            "NORMAL [================----]  80.0%  CLEAR "
        );
    }

    #[test]
    fn gameplay_gauge_fits_the_minimum_four_lane_terminal() {
        let mut chart = base_chart(4);
        chart.total = Some(60.0);
        let mut game = Game::new(chart);
        let bank = image_bank(&[]);
        let render = |game: &Game, now_ms| {
            let mut screen = crate::screen::Screen::new();
            screen.resize(29, 13);
            draw_gameplay_stats(&mut screen, game, &bank, 29, now_ms).unwrap();
            let mut out = Vec::new();
            screen.present(&mut out).unwrap();
            String::from_utf8(out).unwrap()
        };

        assert!(render(&game, 0.0).contains("NORMAL  20.0%  FAILED"));
        game.hit(0, 1000.0);
        assert!(render(&game, 1000.0).contains("NORMAL  80.0%  CLEAR"));
    }

    #[test]
    fn result_requires_completion_even_above_clear_threshold() {
        let mut chart = base_chart(4);
        chart.total = Some(60.0);
        let mut game = Game::new(chart);
        game.hit(0, 1000.0);
        assert!(format_result_gauge(&game, 80).ends_with("FAILED"));
        assert!(game.advance_completion(game.chart().duration_ms.max(2000.0)));
        assert!(format_result_gauge(&game, 80).ends_with("CLEAR "));
    }

    #[test]
    fn gauge_display_does_not_round_up_to_clear_threshold() {
        let mut chart = base_chart(4);
        chart.total = Some(59.99);
        let mut game = Game::new(chart);
        game.hit(0, 1000.0);
        assert!(format_gauge(&game, 80).contains("79.9%  FAILED"));
    }

    #[test]
    fn play_layout_supports_thirteen_rows() {
        let layout = PlayLayout::compute(80, 13, 4).unwrap();
        assert_eq!(layout.lane_height, 4);
        assert!(note_screen_y(0.0, &layout).is_some());
    }

    #[test]
    fn intro_reuses_stagefile_until_resize_or_replay() {
        use crate::assets::DIRECTORY_VISITS;

        crossterm::style::force_color_output(true);
        let dir = std::path::PathBuf::from("target/intro-artwork-test");
        std::fs::create_dir_all(dir.join("art")).unwrap();
        let stage = dir.join("art/stage.png");
        let save = |color| {
            image::RgbImage::from_pixel(16, 16, image::Rgb(color))
                .save(&stage)
                .unwrap();
        };
        let chart = crate::chart::Chart {
            asset_dir: dir,
            stagefile: "art/stage.png".into(),
            ..Default::default()
        };
        let draw = |artwork: &IntroArtwork| {
            let mut out = Vec::new();
            artwork.draw(&mut out).unwrap();
            String::from_utf8(out).unwrap()
        };

        save([0, 255, 0]);
        let mut artwork = IntroArtwork::default();
        artwork.prepare(&chart, (80, 24));
        let original = draw(&artwork);
        assert_eq!(original.matches('▀').count(), 128);
        assert!(original.contains("38;2;0;255;0"));

        save([255, 0, 0]);
        let visits = DIRECTORY_VISITS.get();
        artwork.prepare(&chart, (80, 24));
        assert_eq!(draw(&artwork), original);
        assert_eq!(DIRECTORY_VISITS.get(), visits);

        let mut replay = IntroArtwork::default();
        replay.prepare(&chart, (80, 24));
        assert!(draw(&replay).contains("38;2;255;0;0"));

        artwork.prepare(&chart, (80, 16));
        let resized = draw(&artwork);
        assert_eq!(resized.matches('▀').count(), 32);
        assert!(resized.contains("38;2;255;0;0"));
        artwork.prepare(&chart, (10, 8));
        assert!(draw(&artwork).is_empty());
        std::fs::remove_file(stage).unwrap();
    }

    #[test]
    fn bounded_candidates_match_full_scan_screen_geometry() {
        let mut chart = base_chart(4);
        chart.notes = vec![
            Note {
                time_ms: 1000.0,
                lane: 0,
                end_ms: Some(5000.0),
                ..Note::default()
            },
            Note {
                time_ms: 1000.0,
                lane: 1,
                end_ms: Some(3000.0),
                ..Note::default()
            },
            Note {
                time_ms: 2000.0,
                lane: 2,
                ..Note::default()
            },
            Note {
                time_ms: 2000.0,
                lane: 3,
                ..Note::default()
            },
            Note {
                time_ms: 100_000.0,
                lane: 0,
                ..Note::default()
            },
        ];
        let mut game = Game::new(chart);
        let layout = PlayLayout::compute(80, 24, 4).unwrap();
        for now in [0.0, 1000.0, 1160.0, 2000.0, 2060.0, 3000.0, 5000.0, 5161.0] {
            if now == 1000.0 {
                game.hit(0, now);
            }
            if now == 2000.0 {
                game.hit(2, now);
            }
            game.check_misses(now);
            let geometry = |(note, state): (&Note, crate::game::NoteState)| {
                if state.hit {
                    return None;
                }
                let range = match note.end_ms {
                    Some(end) => long_note_screen_range(note.time_ms - now, end - now, &layout),
                    None => note_screen_y(note.time_ms - now, &layout).map(|y| (y, y)),
                }?;
                Some((note.lane, range, state.held_since.is_some()))
            };
            let expected: Vec<_> = game
                .chart()
                .notes
                .iter()
                .zip(game.note_states().iter().copied())
                .filter_map(geometry)
                .collect();
            let actual: Vec<_> = game
                .visible_notes(now, APPROACH_MS)
                .filter_map(geometry)
                .collect();
            assert_eq!(actual, expected, "at {now} ms");
        }
    }

    #[test]
    fn indexed_scroll_candidates_match_full_scan_screen_geometry() {
        use crate::chart::ScrollEvent;

        let layout = PlayLayout::compute(80, 24, 4).unwrap();
        for (rate, speed) in [
            (0.5, 1.0),
            (0.0, 1.0),
            (-1.0, 1.0),
            (1.0, 0.5),
            (1.0, -1.0),
            (1.0, 0.0),
        ] {
            let mut chart = base_chart(4);
            chart.scroll = vec![
                ScrollEvent {
                    time_ms: 2000.0,
                    multiplier: rate,
                },
                ScrollEvent {
                    time_ms: 4000.0,
                    multiplier: -rate,
                },
            ];
            chart.speed = vec![ScrollEvent {
                time_ms: 0.0,
                multiplier: speed,
            }];
            chart.notes = [
                (0.0, 0, Some(6000.0)),
                (1000.0, 1, None),
                (1060.0, 1, None),
                (2000.0, 2, Some(6000.0)),
                (2000.0, 3, None),
                (3500.0, 1, None),
                (6000.0, 2, None),
                (100_000.0, 3, Some(101_000.0)),
            ]
            .into_iter()
            .map(|(time_ms, lane, end_ms)| Note {
                time_ms,
                lane,
                end_ms,
                ..Note::default()
            })
            .collect();
            let mut game = Game::new(chart);
            game.hit(0, 0.0);
            for now in [0.0, 500.0, 1060.0, 2000.0, 3500.0, 4000.0, 5900.0, 6200.0] {
                game.check_misses(now);
                let scroll = game.scroll.frame(game.chart(), now);
                let geometry = |(note, state): (&Note, crate::game::NoteState)| {
                    if state.hit {
                        return None;
                    }
                    let span = match note.end_ms {
                        Some(end) => long_note_scroll_span(&scroll, note.time_ms, end, &layout),
                        None => {
                            note_screen_pos(scroll.distance(note.time_ms), &layout).map(|y| (y, y))
                        }
                    }?;
                    Some((
                        note.time_ms,
                        note.lane,
                        note_bar(span),
                        state.held_since.is_some(),
                    ))
                };
                let expected: Vec<_> = game
                    .chart()
                    .notes
                    .iter()
                    .zip(game.note_states().iter().copied())
                    .filter_map(geometry)
                    .collect();
                let actual: Vec<_> = game
                    .visible_notes(now, APPROACH_MS)
                    .filter_map(geometry)
                    .collect();
                assert_eq!(actual, expected, "rate={rate}, speed={speed}, now={now}");
            }
        }
    }

    #[test]
    fn display_metadata_removes_terminal_controls_and_preserves_unicode() {
        let payload = "\x1b]52;c;VEVTVA==\x07\u{9b}2J\r\n\t\x7f";
        let unsafe_text = format!("日本語{payload}");
        let safe_text = "日本語]52;c;VEVTVA==2J";
        assert_eq!(
            format_title_line(&unsafe_text, &unsafe_text),
            format!("{safe_text}  ~{safe_text}~")
        );
        assert_eq!(
            format_artist_line(&unsafe_text, &unsafe_text),
            Some(format!("— {safe_text} / {safe_text}"))
        );
        let mut chart = base_chart(4);
        chart.genre = unsafe_text;
        let badge = format_difficulty_badge(&Game::new(chart));
        assert!(badge.ends_with(safe_text));
        assert!(!badge.chars().any(char::is_control));
    }

    #[test]
    fn format_title_line_falls_back_to_tapline_when_title_is_blank() {
        assert_eq!(format_title_line("", ""), "TAPLINE");
    }

    #[test]
    fn format_title_line_appends_subtitle_in_tildes_when_present() {
        assert_eq!(format_title_line("Song", "hard mix"), "Song  ~hard mix~");
    }

    #[test]
    fn format_title_line_omits_the_tilde_wrapper_when_subtitle_is_empty() {
        assert_eq!(format_title_line("Song", ""), "Song");
    }

    #[test]
    fn format_artist_line_returns_none_when_both_fields_are_blank() {
        assert!(format_artist_line("", "").is_none());
    }

    #[test]
    fn format_artist_line_joins_artist_and_subartist_with_a_slash() {
        assert_eq!(format_artist_line("A", "B"), Some("— A / B".to_string()));
    }

    #[test]
    fn format_artist_line_returns_just_one_side_when_the_other_is_empty() {
        assert_eq!(format_artist_line("A", ""), Some("— A".to_string()));
        assert_eq!(format_artist_line("", "B"), Some("— B".to_string()));
    }

    #[test]
    fn audio_badge_reports_the_backend_being_missing() {
        assert_eq!(
            format_audio_badge(AudioMode::Samples, false, 0, 0),
            "silent (audio backend unavailable)"
        );
    }

    #[test]
    fn audio_badge_says_synth_when_no_samples_and_no_failures() {
        assert_eq!(
            format_audio_badge(AudioMode::Samples, true, 0, 0),
            "audio on · synth mode"
        );
    }

    #[test]
    fn audio_badge_reports_synth_and_failures_when_all_samples_fail() {
        assert_eq!(
            format_audio_badge(AudioMode::Samples, true, 0, 1),
            "audio on · synth mode · 1 failed to decode"
        );
    }

    #[test]
    fn audio_badge_reports_a_healthy_sample_bank() {
        assert_eq!(
            format_audio_badge(AudioMode::Samples, true, 12, 0),
            "audio on · 12 samples"
        );
    }

    #[test]
    fn audio_badge_calls_out_decode_failures_when_present() {
        assert_eq!(
            format_audio_badge(AudioMode::Samples, true, 8, 3),
            "audio on · 8 samples · 3 failed to decode"
        );
    }

    #[test]
    fn audio_badge_reports_intentional_silence() {
        assert_eq!(
            format_audio_badge(AudioMode::Silent, false, 0, 0),
            "silent (--no-audio)"
        );
    }

    #[test]
    fn audio_badge_reports_backend_failure_in_synth_mode() {
        assert_eq!(
            format_audio_badge(AudioMode::Synth, false, 0, 0),
            "silent (audio backend unavailable)"
        );
    }

    #[test]
    fn audio_badge_reports_synth_notes_alongside_decoded_samples() {
        assert_eq!(
            format_audio_badge(AudioMode::Synth, true, 12, 0),
            "synth notes · 12 samples"
        );
        assert_eq!(
            format_audio_badge(AudioMode::Synth, true, 8, 3),
            "synth notes · 8 samples · 3 failed to decode"
        );
    }

    #[test]
    fn bmp_id_label_uses_base36_with_two_digits() {
        assert_eq!(bmp_id_label(0, 36), "00");
        assert_eq!(bmp_id_label(1, 36), "01");
        assert_eq!(bmp_id_label(35, 36), "0Z");
        assert_eq!(bmp_id_label(36, 36), "10");
        assert_eq!(bmp_id_label(36 * 36 - 1, 36), "ZZ");
    }

    fn image_bank(events: &[BgaEvent]) -> crate::bga::ImageBank {
        crate::bga::ImageBank::load(
            &std::collections::HashMap::new(),
            events,
            &crate::bga::Extensions::default(),
        )
    }

    #[test]
    fn active_bga_id_returns_none_when_no_event_has_passed_yet() {
        let evs = vec![BgaEvent {
            time_ms: 1000.0,
            layer: BgaLayer::Base,
            bmp_id: 1,
        }];
        let bank = image_bank(&evs);
        assert!(bank.active_bga_id(BgaLayer::Base, 500.0).is_none());
    }

    #[test]
    fn active_bga_id_returns_the_last_matching_event_before_now() {
        let evs = vec![
            BgaEvent {
                time_ms: 500.0,
                layer: BgaLayer::Base,
                bmp_id: 1,
            },
            BgaEvent {
                time_ms: 1500.0,
                layer: BgaLayer::Base,
                bmp_id: 2,
            },
            BgaEvent {
                time_ms: 3000.0,
                layer: BgaLayer::Base,
                bmp_id: 3,
            },
        ];
        let bank = image_bank(&evs);
        assert_eq!(bank.active_bga_id(BgaLayer::Base, 2000.0), Some(2));
    }

    #[test]
    fn active_bga_id_ignores_events_on_other_layers() {
        let evs = vec![
            BgaEvent {
                time_ms: 500.0,
                layer: BgaLayer::Base,
                bmp_id: 1,
            },
            BgaEvent {
                time_ms: 1000.0,
                layer: BgaLayer::Overlay,
                bmp_id: 7,
            },
        ];
        let bank = image_bank(&evs);
        assert_eq!(bank.active_bga_id(BgaLayer::Base, 2000.0), Some(1));
        assert_eq!(bank.active_bga_id(BgaLayer::Overlay, 2000.0), Some(7));
        assert_eq!(bank.active_bga_id(BgaLayer::Poor, 2000.0), None);
    }

    #[test]
    fn format_bga_badge_returns_none_when_the_chart_has_no_bga() {
        assert!(format_bga_badge(&image_bank(&[]), 0.0, 36).is_none());
    }

    #[test]
    fn format_bga_badge_shows_dashes_for_layers_that_havent_fired() {
        let evs = vec![BgaEvent {
            time_ms: 100.0,
            layer: BgaLayer::Base,
            bmp_id: 1,
        }];
        let bank = image_bank(&evs);
        assert_eq!(format_bga_badge(&bank, 200.0, 36).unwrap(), "BGA 01·--·--");
    }

    #[test]
    fn difficulty_badge_appends_genre_when_present() {
        let mut c = base_chart(5);
        c.genre = "hardcore".into();
        let g = Game::new(c);
        assert!(format_difficulty_badge(&g).contains("hardcore"));
    }

    #[test]
    fn key_label_color_paints_anchor_keys_blue() {
        assert_eq!(key_label_color(&['D']), Color::Blue);
        assert_eq!(key_label_color(&['K']), Color::Blue);
        assert_eq!(key_label_color(&[' ']), Color::Blue);
        // Case-insensitive anchor detection.
        assert_eq!(key_label_color(&['d']), Color::Blue);
    }

    #[test]
    fn key_label_color_paints_the_other_lanes_white() {
        for k in ['S', 'F', 'J', 'L', 'A', 'H'] {
            assert_eq!(
                key_label_color(&[k]),
                Color::White,
                "{k} should not be highlighted"
            );
        }
    }

    #[test]
    fn key_label_color_treats_multi_bind_lanes_as_anchor_if_any_key_matches() {
        // The 5K center lane binds both F and J → neither is an anchor.
        assert_eq!(key_label_color(&['F', 'J']), Color::White);
        // A synthetic lane that happens to include D is still an anchor.
        assert_eq!(key_label_color(&['D', 'A']), Color::Blue);
    }

    #[test]
    fn display_key_shows_letters_verbatim_and_expands_space() {
        assert_eq!(display_key(&'A'), "A");
        assert_eq!(display_key(&'S'), "S");
        assert_eq!(display_key(&' '), "SPACE");
    }

    #[test]
    fn format_lane_key_centers_a_single_letter_in_a_three_wide_cell() {
        assert_eq!(format_lane_key(&['S']), " S ");
    }

    #[test]
    fn format_lane_key_joins_multiple_bindings_with_slash() {
        assert_eq!(format_lane_key(&['F', 'J']), "F/J");
    }

    #[test]
    fn format_lane_key_renders_space_as_word() {
        assert_eq!(format_lane_key(&[' ']), "SPACE");
    }

    #[test]
    fn format_lane_key_shows_the_primary_key_when_aliases_overflow() {
        let keys = [' ', '1', '2', '3'];
        assert_eq!(format_lane_key(&keys), "SPACE");
        assert_eq!(format_key_hint(&[keys.to_vec()]), "SPACE/1/2/3");
    }

    #[test]
    fn format_lane_key_handles_empty_bindings() {
        assert_eq!(format_lane_key(&[]), "   ");
    }

    #[test]
    fn format_key_hint_lists_each_lane_space_separated() {
        let keys = keys_for(5);
        // 5K: S D F/J K L
        assert_eq!(format_key_hint(&keys), "S D F/J K L");
    }

    #[test]
    fn format_key_hint_swaps_space_char_for_the_word_space() {
        let keys = keys_for(7);
        assert_eq!(format_key_hint(&keys), "S D F SPACE J K L");
    }

    #[test]
    fn format_difficulty_badge_full_metadata() {
        let g = Game::new(base_chart(5));
        assert_eq!(
            format_difficulty_badge(&g),
            "NORMAL  ·  Lv 4  ·  BPM 140  ·  5K"
        );
    }

    #[test]
    fn format_difficulty_badge_drops_missing_pieces() {
        let mut chart = base_chart(4);
        chart.difficulty = None;
        chart.playlevel = None;
        let g = Game::new(chart);
        assert_eq!(format_difficulty_badge(&g), "BPM 140  ·  4K");
    }

    #[test]
    fn format_difficulty_badge_shows_only_bpm_and_lanes_for_bare_chart() {
        let mut chart = base_chart(7);
        chart.difficulty = None;
        chart.playlevel = None;
        chart.bpm = 200.0;
        let g = Game::new(chart);
        assert_eq!(format_difficulty_badge(&g), "BPM 200  ·  7K");
    }

    #[test]
    fn format_difficulty_badge_surfaces_the_active_modifier() {
        let mut chart = base_chart(4);
        chart.difficulty = None;
        chart.playlevel = None;
        chart.apply_modifier(Modifier::Random, 0);
        let g = Game::new(chart);
        assert_eq!(format_difficulty_badge(&g), "BPM 140  ·  4K  ·  RANDOM");

        let mut chart = base_chart(4);
        chart.difficulty = None;
        chart.playlevel = None;
        chart.apply_modifier(Modifier::Mirror, 0);
        let g = Game::new(chart);
        assert_eq!(format_difficulty_badge(&g), "BPM 140  ·  4K  ·  MIRROR");
    }

    #[test]
    fn format_difficulty_badge_omits_the_modifier_when_off() {
        let chart = base_chart(4);
        assert!(!format_difficulty_badge(&Game::new(chart)).contains("RANDOM"));
    }

    #[test]
    fn playfield_requires_every_lane_and_minimum_height() {
        assert!(!playfield_fits(80, 24, 14));
        assert!(!playfield_fits(98, 24, 14));
        assert!(!playfield_fits(99, 12, 14));
        assert!(playfield_fits(99, 13, 14));
        let mut output = Vec::new();
        draw_size_warning(&mut output, 14).unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("Paused: need 99x13"));
    }

    // ---------- PlayLayout / note_screen_y ----------

    #[test]
    fn play_layout_computes_the_centered_playfield_for_4k() {
        let l = PlayLayout::compute(80, 24, 4).unwrap();
        assert_eq!(l.top, 5);
        assert_eq!(l.bottom, 20);
        assert_eq!(l.lane_height, 15);
        assert_eq!(l.field_width, LANE_WIDTH * 4 + 1);
        // Field is centered on 80 cols.
        assert_eq!(l.x0, (80 - l.field_width) / 2);
        assert_eq!(l.judgment_row(), 19);
    }

    #[test]
    fn play_layout_returns_none_for_tiny_windows() {
        // A window that can't fit `top + 4` rows below the header returns
        // None, which draw() uses to bail out early instead of panicking.
        assert!(PlayLayout::compute(80, 8, 4).is_none());
        assert!(PlayLayout::compute(80, 6, 4).is_none());
        assert!(PlayLayout::compute(80, 4, 4).is_none());
    }

    #[test]
    fn play_layout_field_width_scales_with_lane_count() {
        let four = PlayLayout::compute(80, 24, 4).unwrap();
        let seven = PlayLayout::compute(80, 24, 7).unwrap();
        assert!(
            seven.field_width > four.field_width,
            "7K should be wider than 4K"
        );
    }

    #[test]
    fn note_screen_y_returns_none_when_note_is_far_in_the_future() {
        let l = PlayLayout::compute(80, 24, 4).unwrap();
        assert!(note_screen_y(APPROACH_MS + 1.0, &l).is_none());
    }

    #[test]
    fn note_screen_y_returns_none_when_note_is_more_than_60ms_stale() {
        let l = PlayLayout::compute(80, 24, 4).unwrap();
        assert!(note_screen_y(-100.0, &l).is_none());
    }

    #[test]
    fn note_screen_y_at_approach_horizon_sits_near_the_top() {
        let l = PlayLayout::compute(80, 24, 4).unwrap();
        let y = note_screen_y(APPROACH_MS, &l).unwrap();
        assert_eq!(y, l.top);
    }

    #[test]
    fn note_screen_y_on_the_beat_sits_near_the_bottom_of_the_lane() {
        let l = PlayLayout::compute(80, 24, 4).unwrap();
        let y = note_screen_y(0.0, &l).unwrap();
        assert_eq!(y, l.top + (l.lane_height - 1));
    }

    #[test]
    fn long_note_range_covers_the_span_between_start_and_end_when_both_visible() {
        let l = PlayLayout::compute(80, 24, 4).unwrap();
        // Start is on-beat, end is halfway into the approach horizon.
        let (top_y, bot_y) = long_note_screen_range(0.0, APPROACH_MS / 2.0, &l).unwrap();
        // Start on-beat → bottom; end mid-air → higher up.
        assert_eq!(bot_y, l.top + (l.lane_height - 1));
        assert!(top_y < bot_y, "start should sit below end on screen");
        assert!(top_y > l.top, "end shouldn't clamp to the top of the field");
    }

    #[test]
    fn long_note_range_clamps_end_to_the_top_when_far_in_the_future() {
        let l = PlayLayout::compute(80, 24, 4).unwrap();
        let (top_y, _) = long_note_screen_range(0.0, APPROACH_MS * 5.0, &l).unwrap();
        assert_eq!(top_y, l.top, "off-screen end should clamp to the field top");
    }

    #[test]
    fn long_note_range_clamps_start_to_the_judgment_row_when_already_past() {
        let l = PlayLayout::compute(80, 24, 4).unwrap();
        // Start has passed 200ms ago (well beyond the -60 stale window),
        // end still 500ms in the future → we're mid-hold.
        let (_, bot_y) = long_note_screen_range(-200.0, 500.0, &l).unwrap();
        assert_eq!(bot_y, l.judgment_row());
    }

    #[test]
    fn long_note_range_returns_none_when_fully_past() {
        let l = PlayLayout::compute(80, 24, 4).unwrap();
        assert!(long_note_screen_range(-200.0, -100.0, &l).is_none());
    }

    #[test]
    fn long_note_range_returns_none_when_fully_in_the_future() {
        let l = PlayLayout::compute(80, 24, 4).unwrap();
        assert!(long_note_screen_range(APPROACH_MS + 10.0, APPROACH_MS + 500.0, &l).is_none());
    }

    #[test]
    fn note_screen_y_grows_monotonically_as_remain_shrinks() {
        let l = PlayLayout::compute(80, 24, 4).unwrap();
        let mut prev = None::<u16>;
        for step in (0..=APPROACH_MS as u32).step_by(100) {
            let remain = APPROACH_MS - step as f64;
            let y = note_screen_y(remain, &l).unwrap();
            if let Some(p) = prev {
                assert!(
                    y >= p,
                    "y went backwards at remain={}: {} < {}",
                    remain,
                    y,
                    p
                );
            }
            prev = Some(y);
        }
    }

    // ------------- property tests -------------

    use proptest::prelude::*;

    proptest! {
        #[test]
        fn display_key_is_never_empty_for_any_char(c in any::<char>()) {
            let out = display_key(&c);
            prop_assert!(!out.is_empty());
        }

        #[test]
        fn format_lane_key_never_panics_on_arbitrary_keys(
            keys in prop::collection::vec(any::<char>(), 0..8)
        ) {
            let _ = format_lane_key(&keys);
        }

        #[test]
        fn format_lane_key_is_at_least_three_wide_for_letter_input(
            keys in prop::collection::vec("[A-Z]", 1..4)
        ) {
            let chars: Vec<char> = keys.iter().map(|s| s.chars().next().unwrap()).collect();
            let out = format_lane_key(&chars);
            prop_assert!(out.chars().count() >= 3, "got {:?}", out);
        }

        #[test]
        fn format_key_hint_yields_one_group_per_lane(
            n in 1usize..8
        ) {
            let lanes: Vec<Vec<char>> = (0..n).map(|_| vec!['A']).collect();
            let out = format_key_hint(&lanes);
            let parts: Vec<_> = out.split_whitespace().collect();
            prop_assert_eq!(parts.len(), n);
        }

        #[test]
        fn format_difficulty_badge_always_contains_bpm_and_lane_marker(
            bpm in 30.0f64..300.0,
            lane_count in prop_oneof![Just(4usize), Just(5), Just(7)],
            playlevel in prop::option::of(1u32..=12),
            difficulty in prop::option::of(1u8..=5),
        ) {
            let mut chart = base_chart(lane_count);
            chart.bpm = bpm;
            chart.playlevel = playlevel;
            chart.difficulty = difficulty;
            let g = Game::new(chart);
            let badge = format_difficulty_badge(&g);
            prop_assert!(badge.contains("BPM"), "expected BPM in {}", badge);
            prop_assert!(
                badge.contains(&format!("{}K", lane_count)),
                "expected {}K in {}",
                lane_count,
                badge
            );
        }
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;

    #[test]
    fn result_screen_renders_previous_best_comparison() {
        let mut game = Game::new(crate::chart::built_in(120.0, 0.0));
        game.completed = true;
        let progress = "vs best: score +100 | accuracy +1.00pp | combo +2";
        let mut output = Vec::new();
        draw_result_content(
            &mut output,
            &game,
            120,
            40,
            progress,
            ResultDestination::Exit,
        )
        .unwrap();
        assert!(String::from_utf8(output).unwrap().contains(progress));
    }

    #[test]
    fn minimum_result_screen_fits_comparisons_clear_credit_and_dismissal() {
        use crate::results::{Identity, Store};

        let mut chart = crate::chart::built_in(120.0, 0.0);
        chart.maker = "Chart Author 日本語❤️".into();
        let mut game = Game::new(chart);
        game.completed = true;
        let mut store = Store::default();
        let identity = Identity::built_in(120.0);
        game.miss = 1;
        store.record(&identity, &game, false);
        let note = &game.chart().notes[0];
        game.hit(note.lane, note.time_ms - 20.0);
        game.score = 100;
        game.max_combo = u32::MAX;
        game.perfect = 100000;
        game.great = 200000;
        game.good = 300000;
        game.miss = 400000;
        while !game.gauge.is_clear() {
            game.gauge.apply(crate::game::Judgment::Perfect);
        }
        let progress = format_progress(&game, store.get(&identity));
        let progress = format!("Storage error: result unsaved | {progress}");
        for (destination, prompt, prompt_column) in [
            (ResultDestination::Selector, "R: retry / other: selector", 2),
            (ResultDestination::Exit, "R: retry / other: exit", 4),
        ] {
            let mut output = Vec::new();
            draw_result_content(&mut output, &game, 29, 13, &progress, destination).unwrap();
            let rendered = String::from_utf8(output).unwrap();
            for expected in [
                "vs best: score +100",
                "accuracy +32.00pp",
                "combo +4294967295",
                "NEW CLEAR!",
                "P 100000 Gr 200000",
                "Gd 300000 M 400000",
                "Storage error: result unsaved",
                "chart by Chart Author 日本語",
                "Avg timing: 20.0 ms early",
            ] {
                assert!(
                    rendered.contains(expected),
                    "missing {expected:?} in {rendered:?}"
                );
            }
            assert!(!rendered.contains("❤️"));
            assert!(rendered
                .rsplit_once(&format!("\x1b[13;{prompt_column}H"))
                .is_some_and(|(_, last_row)| last_row.contains(prompt)));
            assert!(!rendered.contains("\x1b[14;"));
        }
    }
}
