# tapline

[![CI](https://github.com/unhappychoice/tapline/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/unhappychoice/tapline/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/unhappychoice/tapline/branch/main/graph/badge.svg)](https://codecov.io/gh/unhappychoice/tapline)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A simple rhythm game in your terminal. Plays a built-in chart, or loads BMS / bmson
files with keysound + BGM playback via `rodio`.

Notes fall down the lanes. Tap the letters as they cross the judgment line.
Chain hits for combo, chase accuracy, panic-quit with Esc.

```
                          Sample Song
                        — tapline test
              score      0    combo   0    acc 100.0%

               │      │      │      │      │      │      │      │
               │      │      │      │      │      │      │      │
               │      │  ▄▄▄▄│      │      │      │      │      │
               │      │  ▀▀▀▀│      │      │      │      │      │
               │  ████│      │      │      │      │      │      │
               │      │      │      │      │      │  ▆▆▆▆│      │
               │      │      │      │      │      │      │      │
               ═══════════════════════════════════════════════════
                  S      D      F     ___     J      K      L

                              PERFECT!

              keys S D F SPACE J K L  ·  quit Esc / Q
```

## Features

- Play BMS, PMS, and bmson charts with keysounds, background music, and
  terminal-rendered artwork.
- Search charts by title, subtitle, or artist, filter by lane count, and hear
  previews when the chart provides one.
- Practice with the built-in four-lane chart at an adjustable tempo.
- Shuffle (`--modifier random`) or reverse (`--modifier mirror`) each
  player's key lanes for replay value on memorized charts.
- Track local personal bests for score, accuracy, max combo, and clears.

## Install

Build from source with Git and a stable Rust toolchain with Cargo. On Ubuntu
or Debian, install `libasound2-dev` before building. See
[Getting started](docs/getting-started.md) for the prerequisite commands.

```sh
git clone https://github.com/unhappychoice/tapline.git
cd tapline
cargo install --locked --path .
```

## Quick start

```sh
tapline --built-in
```

After the countdown, press `S`, `D`, `K`, and `L` as notes in the four
lanes cross the judgment line. Finish the chart to see your score and accuracy,
then press `R` to retry or any other key to exit.

For build prerequisites and a first-play walkthrough, see
[Getting started](docs/getting-started.md).

## Play

For all options, defaults, and selection priority, see the [CLI reference](docs/cli-reference.md).

```sh
tapline                                # open the chart selector (see "Song discovery")
tapline --dir ~/bms                    # open selector on a specific directory
tapline --file song.bms                # skip selector, play one chart (auto lane detection)
tapline --file song.bms --no-audio     # play a chart, silent
tapline --built-in --bpm 160           # play the built-in practice chart
```

Charts with a BMS `#PREVIEW` or bmson `info.preview_music` file loop their preview
audio while selected. Charts that share a preview file keep it playing when you
move between them. Selecting a chart without a preview or leaving the selector
stops playback. Use `--no-audio` to disable it.

Inside the selector: `↑ ↓` / `j k` to move, `PageUp` / `PageDown` to page,
`Home` / `End` (or `g` / `G`) to jump, `Enter` to play, `Esc` / `q` to quit.
Press `/` to edit a live, case-insensitive search across title, subtitle, and
artist. Type to search, `Backspace` to delete, and `Enter` / `Esc` to finish
editing without starting a chart or quitting. Press `l` outside search editing
to cycle through the collection's lane counts and back to all lanes, and `v`
to cycle the clear-status filter (all → cleared → uncleared/unplayed → all,
based on each chart's personal-best record); `c` clears all three conditions.
The selector shows the active conditions and matching count. Empty results
stop preview playback and cannot be played. Search, lane, and clear-status
conditions persist when returning from play within the same session.

Gameplay requires at least `7 × lane count + 1` columns and 13 rows (99×13
for 14 lanes). If the terminal is too small, a size notice replaces the field.
Chart time, judgments, and audio pause until the terminal fits again; Esc / Q
still quits while paused.

### Fixing audio delay

On high-latency backends (WSL2, PulseAudio) the per-hit beep can trail the
visual note. Two flags:

```sh
tapline --auto-ks                          # play note sounds at their scheduled times
tapline --auto-ks --audio-lead-ms 80       # additionally pre-play by 80 ms
tapline --file song.bms --audio-lead-ms 60 # BGM-only pre-play
```

`--auto-ks` decouples the audio from your key press so what you hear stays
locked to what you see. `--audio-lead-ms` shifts every scheduled sound
(BGM + auto keysounds) that many milliseconds earlier — start around
`50–120` on WSL2 and tune by ear.

### Play modifiers

`--modifier random` shuffles each player's key lanes once per play;
`--modifier mirror` reverses them. `--modifier off` (the default) keeps the
chart's original layout. Physical key bindings and scratch lanes stay fixed,
and notes stay on their own side in double play. With manual keysounds,
a judged hit plays the remapped visible note's sound. Empty presses use
assignments from the remapped visible and invisible note events in that lane.
Retrying with `R` keeps the same shuffle. Returning to the selector and
loading a chart again draws a new one.
The active modifier appears in the HUD next to BPM and lane count. Set
`TAPLINE_MODIFIER_SEED` to the same unsigned 64-bit integer to reproduce a
RANDOM shuffle.

```sh
tapline --file song.bms --modifier random
tapline --file song.bms --modifier mirror
```

## Song discovery

Without `--file` or `--built-in`, tapline scans the first directory it finds:

1. `$TAPLINE_SONGS_DIR`
2. `./songs`
3. `./tests/fixtures`
4. `~/.tapline/songs`, with `%USERPROFILE%\.tapline\songs` as a Windows fallback

If the initial scan finds no playable charts, the built-in practice chart
plays. Scanning is recursive (up to 5 levels deep) and picks up `.bms`, `.bml`,
`.bme`, `.pms`, `.bmson`.

## Bundled sample charts

The `songs/` directory ships eight hand-written charts across all three
lane counts and difficulty tiers:

| chart                        | lanes | difficulty  | BPM | flavor                                    |
| ---------------------------- | ----- | ----------- | --- | ----------------------------------------- |
| `01-first-steps.bmson`       | 4     | BEGINNER 1  | 100 | lane recognition + first chords           |
| `02-steady-rain.bms`         | 5     | NORMAL 4    | 130 | 8ths + 16th runs + syncopation            |
| `03-rolling-thunder.bms`     | 7     | HYPER 8     | 155 | rolls, jacks, dense finales               |
| `04-neon-drive.bmson`        | 4     | NORMAL 3    | 128 | synthwave groove, chord shots             |
| `05-circuit-breaker.bms`     | 5     | HYPER 7     | 148 | breakbeat runs, alternating hands         |
| `06-blue-hour.bms`           | 7     | NORMAL 5    | 140 | gentler 7K to learn all seven keys        |
| `07-final-cascade.bms`       | 7     | ANOTHER 11  | 175 | endgame chart: streams, jacks, staircases |
| `08-arcade-hero.bmson`       | 4     | HYPER 7     | 165 | chiptune 4K with 16th runs                |

The 4K charts use bmson’s explicit `generic-4keys` mode for the `S D K L` layout.

All charts play with the synth fallback — no WAV assets required.

## BMS support

Encoding is auto-detected (UTF-8 → fallback Shift-JIS). Object IDs default to
case-insensitive base 36; `#BASE 62` enables case-sensitive base-62 IDs.

### Supported

| category      | items                                                       |
| ------------- | ----------------------------------------------------------- |
| headers       | `#PLAYER`, `#TITLE`, `#SUBTITLE`, `#ARTIST`, `#SUBARTIST`, `#GENRE`, `#MAKER`, `#STAGEFILE`, `#BANNER`, `#PREVIEW`, `#BACKBMP`, `#COMMENT`, `#BPM`, `#PLAYLEVEL`, `#DIFFICULTY`, `#RANK`, `#DEFEXRANK`, `#EXRANKxx`, `#TOTAL`, `#VOLWAV`, `#WAVxx`, `#EXWAVxx`, `#WAVCMD`, `#BPMxx` / `#EXBPMxx`, `#STOPxx`, `#STP` (millisecond stops), `#SCROLLxx`, `#SPEEDxx`, `#BMPxx`, `#TEXTxx` / `#SONGxx`, `#LNOBJ`, `#LNTYPE`, `#LNMODE`, `#BGAxx`, `#SWBGAxx`, `#ARGBxx`, `#POORBGA` |
| channels      | `01` (BGM auto-play), `02` (measure-length change), `03`/`08` (BPM change), `04`/`06`/`07` (BGA base/poor/overlay), `0A` (second BGA overlay), `0B–0E` (BGA opacity), `A1–A4` (BGA transparent color), `A5` (key-bound BGA), `09` (STOP), `SC` (scroll factor), `SP` (spacing factor), `97`/`98` (BGM/keysound volume), `99` (song text), `A0` (judgment-width change), `11–19` (P1 visible notes), `21–29` (P2 visible notes), `31–39` / `41–49` (P1/P2 invisible keysound changes), `51–59` (P1 long notes), `61–69` (P2 long notes), `D1–D9` (P1 landmines), `E1–E9` (P2 landmines) |
| lane modes    | 4K, 5K (`11–15`), 7K (`11–15 + 18/19`), 9K PMS (`.pms`: `11–15 + 22–25`); 10K, 14K, and asymmetric double-play (`#PLAYER 3` or playable P2 channels); scratch (`16` / `26`) adds a lane on each populated side |
| audio formats | WAV / OGG / MP3 (extension fallback on lookup)              |
| polyphony     | Overlapping BGM events (for example, from multiple `#00101` lines) mix when they use distinct WAV IDs. Retriggering the same WAV ID restarts its voice from the beginning. |
| control flow  | `#RANDOM`, `#SETRANDOM`, `#ENDRANDOM`, `#IF`, `#ELSEIF`, `#ELSE`, `#ENDIF`, `#SWITCH`, `#SETSWITCH`, `#CASE`, `#SKIP`, `#DEF`, `#ENDSW` (nesting and switch fallthrough supported) |

PMS mode is selected by the `.pms` extension (case-insensitive) and always uses
nine lanes. Long notes (`51–55 + 62–65`) and landmines (`D1–D5 + E2–E5`)
follow the same button order as visible notes.

On each visit, the selector draws `#RANDOM` branches while scanning charts,
before displaying the list. Returning to the selector can therefore change
branch-dependent metadata such as titles and BPM. Moving the highlight uses
the entries from the current scan. Pressing Enter loads the chart with the
entry's seed, so gameplay uses the same branch as the displayed metadata.

With `--file`, tapline draws the branches when it opens the chart. In either
mode, retrying uses the same loaded chart and branch. Set
`TAPLINE_RANDOM_SEED` to the same unsigned 64-bit integer to reproduce the
draw for an unchanged chart across selector visits and direct opens.

Song text from `#TEXTxx` (or `#SONGxx`) appears at the top of the HUD when
channel `99` triggers its object ID (base 36 by default, or base 62 with `#BASE 62`). It remains until the next defined text
event; an empty definition clears it. Undefined IDs and `00` are ignored.
Terminal control characters are removed, and long text is clipped to fit.

The selector displays the selected chart’s `#BANNER` and `#COMMENT` when the
terminal is at least 16 rows tall. During the countdown, `#STAGEFILE` appears
above the song information. PNG, JPEG, BMP, and GIF artwork is rendered with
true-color half-block characters; missing or invalid images are skipped.
`#BACKBMP` is stored as metadata for future background rendering.

Scratch channels `16/26`, `56/66` (long notes), and `D6/E6` (landmines)
are playable. Free-zone / pedal channels `17/27` and their long-note /
landmine counterparts are ignored. Scratch is the last lane on each side.
Channel-based inference uses populated channels; empty channels do not count.
Each side keeps its own ordinary-key width and optional scratch lane. Bindings
and scratch styling follow those roles and player boundaries, including asymmetric DP.

`#VOLWAV` scales sample and synth playback by a percentage (default 100).
Channels `97` (BGM) and `98` (keysounds) set independent volume multipliers
for sounds triggered at or after each event: hexadecimal `01`–`FF`, with
`FF` at full volume and `00` leaving the volume unchanged. These multipliers
combine with `#VOLWAV`; already playing sounds retain their starting gain.

In manual audio mode, the first visible or invisible keysound event on each
lane sets the sound for empty presses from the start of the chart. Later
assignments take effect at their event timestamps. Invisible notes change the
assigned sound without triggering playback. They are also hidden and excluded
from judgments and note counts.

For example, with `#BPM 60`, `#00131:02`, and `#00211:01`, an empty press in
the first lane at 1,000 ms plays keysound `02` because the invisible `31` event
at 4,000 ms is the lane's first keysound event. The visible `11` event changes
the assignment to `01` at 8,000 ms.

### BGA

BMP, PNG, JPEG, and GIF still images are loaded before playback and drawn with
true-color half-block characters to the left of the lanes when space permits.
Channel `04` selects the base; `07` overlays it with pure black treated as
transparent. Channel `0A` adds a second overlay. Channel `06` replaces the image for
500 ms after each MISS; `#POORBGA 1` overlays it instead, and `#POORBGA 2`
disables it. Channels `0B`–`0E` set base/overlay/overlay-2/poor opacity using
hexadecimal values (`00` leaves the current value unchanged). `#ARGBxx a,r,g,b`
and channels `A1`–`A4` select each layer's transparent color.

`#BGAxx image x1 y1 x2 y2 dx dy` crops the original bitmap and places it on
a 256×256 canvas before terminal scaling. `#SWBGAxx` definitions activated by
channel `A5` play on the corresponding playable lane's key press, above the
normal BGA. Frame timing, finite or held duration, looping, transparent color,
and image `00` are supported. The latest matching press replaces the animation;
scratch inputs without a playable lane are unavailable. Missing or
undecodable images are skipped. Narrow terminals hide BGA without moving the
lanes. Animated images use their first frame. Video BGA (including MP4 and WebM)
uses an optional `ffmpeg` executable on PATH, with no build-time dependency.
Frames are decoded in the background at 30 fps and start at each layer event,
including repeated events for the same file. Playback holds the last frame at
the end; video audio is ignored. Missing decoders and unsupported or corrupt
videos are silently skipped. Sixel and Kitty graphics are not supported.

Charts with `SC` events use accumulated scroll distance for note positions.
`#SCROLLxx` changes the rate from its event onward (0.5 gives half speed,
0 freezes scrolling, and negative values reverse it). `#SPEEDxx` / `SP`
scales the entire visible spacing at the current time. Both default to 1;
judgment and audio timing are unaffected. Positions outside the terminal
playfield are clipped, including positions below the judgment line.

Mode detection uses the extension, `#PLAYER`, and materialized note channels.
`.bme` reserves seven keys per side even when channels `18`/`19` are unused;
`.bms` and `.bml` infer seven keys from extended key channels, otherwise five.
`#PLAYER 2` (Couple) and `#PLAYER 3` (DP) declare two sides. Populated playable P2 channels also select two-sided playback.
For `.bms` and `.bml`, each side infers its own width, allowing asymmetric DP.
`.pms` identifies nine keys without scratch; BMS scratch usage is detected from
channel `16`/`26` and their long-note/landmine equivalents.

PMS uses the full 9K playback layout. 10K makes all five keys on each side playable,
and sparse undeclared `.bms`/`.bml`
charts retain the legacy 4K fallback. In `.bme` DP charts, including sparse charts,
P2 starts after all seven P1 key lanes and the optional P1 scratch lane.
The zero-based indices for P2's ordinary key lanes are 7–13 without P1 scratch
and 8–14 with P1 scratch.

### Long notes and landmines

Long-note starts are judged like regular notes. `#LNMODE` selects the hold behavior:

- `1` (LN): holding through the end automatically completes as PERFECT, without
  judging release timing. Releasing before the end is a MISS.
- `2` (CN): the release is judged against the end time as described below.
- `3` (HCN): currently uses CN judgments. Continuous hold gauge gains/losses
  are not implemented yet.

Omitted or invalid `#LNMODE` defaults to CN to preserve existing behavior.
Both long-note channels and `#LNOBJ` notes use this setting.

For CN/HCN on terminals that report key
release events, releasing a held long note is judged separately against its end:
the rank-dependent windows below apply. A release outside the GOOD window
is a MISS and resets the combo.

For CN/HCN, if no release event arrives and the note remains held in the game, it
automatically completes as PERFECT once the current time passes its end plus
the rank-dependent MISS delay. A long note whose start was never hit instead
becomes a MISS after its start plus the same delay.

Pressing a landmine's lane within ±40 ms of its timestamp detonates it once,
subtracts `damage / 2` percentage points from the gauge and resets the combo.
Damage is case-insensitive base 36 (`01`–`ZZ`), regardless of `#BASE`; `00`
means no mine. For example, `0A` subtracts 5 points and `10` subtracts 18.
Each matching mine detonates independently and only once. Mines do not add
MISS judgments or change score, accuracy, or judgment/BGA flashes. `ZZ` (1295)
empties the gauge; it does not end play early, and later notes can recover it.

## bmson support

bmson 1.0.0 (UTF-8 JSON) charts can be selected or loaded with
`tapline --file chart.bmson`. BPM changes, stops, long notes (`l`),
background audio, and keysound slicing (`c`) are supported. Sound slices
use elapsed chart time, including BPM changes and stops, and share decoded
audio buffers. Notes at the same lane and pulse are judged once and play all
layered keysounds. Shared slices have a polyphony of one, and background notes
sharing a playable slice are discarded. Layered notes with unequal lengths are
rejected. Missing audio extensions fall back to WAV / OGG / MP3.

Supported layouts are `beat-5k`, `beat-7k`, `beat-14k`, `popn-5k`, and
`generic-4keys` / `generic-5keys` / `generic-7keys` / `generic-14keys`.
Turntable notes play automatically as background audio. Other layouts and
legacy bmson versions are rejected. BGA base, overlay, and poor events are
rendered using the same half-block image support as BMS charts.

The format follows the [bmson specification](https://bmson-spec.readthedocs.io/en/master/doc/index.html).
A playable example is available at `tests/fixtures/minimal.bmson`.

## Judgment windows

`#RANK` selects tap and long-note start/release windows. Missing or invalid
ranks use NORMAL, preserving the original behavior. These are tapline's windows,
scaled from NORMAL by 0.5 / 0.75 / 1 / 1.25 / 1.5 respectively.

| #RANK | difficulty | PERFECT | GREAT | GOOD | MISS delay |
| ----- | ---------- | ------- | ----- | ---- | ---------- |
| 0 | VERY HARD | ±22.5 ms | ±45 ms | ±70 ms | > 80 ms |
| 1 | HARD | ±33.75 ms | ±67.5 ms | ±105 ms | > 120 ms |
| 2 (default) | NORMAL | ±45 ms | ±90 ms | ±140 ms | > 160 ms |
| 3 | EASY | ±56.25 ms | ±112.5 ms | ±175 ms | > 200 ms |
| 4 | VERY EASY | ±67.5 ms | ±135 ms | ±210 ms | > 240 ms |

Window boundaries are inclusive. Presses outside GOOD are ignored; unhit notes
become MISS strictly after the MISS delay. Landmine timing remains ±40 ms.
Base points are PERFECT: 300, GREAT: 200, GOOD: 100, MISS: 0.

`#DEFEXRANK` overrides `#RANK` with a percentage of NORMAL (50 halves the
windows). `#EXRANKxx` defines percentages selected by channel `A0`, effective
from the event timestamp. Undefined objects, non-positive or non-finite
percentages, and percentages that overflow judgment windows are ignored.
Tap and long-note start windows use the note timestamp;
release windows use the long-note end timestamp. Automatic MISS and held-note
completion deadlines scale too; landmine windows remain fixed.

Combo (up to +50) is added on top of every non-miss hit.

## NORMAL gauge

The gauge starts at 20%, stays between 0% and 100%, and clears at 80% or
higher when the chart ends. Reaching 0% does not end play early. The play HUD
and result screen show the gauge and its current CLEAR / FAILED status.
Quitting early always results in FAILED. Results wait for all pending judgments,
including rank-dependent misses and held long-note endings. Displayed percentages
are truncated to one decimal place so values below 80% never display as 80.0%.

PERFECT and GREAT recover gauge percentage points according to the chart format.
The formulas give the recovery before clamping.

- **BMS** uses `#TOTAL / note count`. Missing, non-finite, or non-positive `#TOTAL`
  defaults to 260.
- **bmson** uses `(260 / note count) × (abs(info.total) / 100)`. Missing or null
  `info.total` defaults to 100 (a multiplier of 1). Zero disables recovery,
  and negative values use their absolute value. For ten tap notes with
  `info.total: 50`, a PERFECT recovers `(260 / 10) × (50 / 100) = 13`
  percentage points.

GOOD recovers half the corresponding amount. Each MISS subtracts 6 percentage
points. Long-note starts and ends each count as one note because both are
judged separately; mines and background sounds do not count toward recovery.
An empty chart has no recovery. Mines subtract half their base-36 damage
value in percentage points. Other gauge types are not implemented yet.

## Keys

DJMax-style layout. In 5K the center lane accepts either `F` or `J` — press
whichever finger is closer.

| layout / lanes | keys                    | notes                             |
| -------------- | ----------------------- | --------------------------------- |
| 4     | `S D       K L`               | outer 2+2, index fingers rest     |
| 5     | `S D  F/J  K L`               | center lane bound to both F and J |
| 7     | `S D  F SPACE J  K L`         | spacebar is the center            |
| 6     | `S D F/J K L A/;` | 5K plus scratch on either A or ; |
| 8     | `S D F SPACE J K L A/;` | 7K plus scratch on either A or ; |
| 12    | `S D F/J K L A / Z X C V B ;` | 5K+scratch per side; P1 scratch uses A, P2 uses ; |
| 16    | `S D F SPACE J K L A / Z X C V B N M ;` | 7K+scratch per side; P1 scratch uses A, P2 uses ; |
| PMS (9 buttons) | `A S D F SPACE J K L ;` | spacebar is the center |
| 9 (4+5 BMS DP) | `S D K L / Z X C N M` | four P1 keys and five P2 keys |
| 10    | `S D F K L / Z X C N M` | five keys per side |
| asymmetric DP | P1: `S D K L` (4K), `S D F K L` (5K), or `S D F SPACE J K L` (7K); P2: `Z X N M` (4K), `Z X C N M` (5K), or `Z X C V B N M` (7K) | each side keeps its own width; scratch uses A for P1 and ; for P2 (5K with scratch uses F/J for the P1 center and `Z X C V B` for P2) |
| 14    | `S D F SPACE J K L / Z X C V B N M` | 7K SP layout on the home row for P1, ZXCVBNM below for P2 |

A 4+5 BMS double-play chart has nine lanes and uses `S D K L / Z X C N M`.
Nine-button PMS uses the bindings in the PMS row.

### Custom gameplay keys

Pass a local JSON file with `tapline --keymap keys.json`. Tapline reads it
once at startup and applies the matching entry to each chart you play,
including charts opened from the selector. Layouts omitted from the file
use the default bindings above.

```json
[
  { "layout": "KKKKK", "keys": ["a", "s", "df", "j", "k"] },
  { "layout": "KKKKKS", "keys": ["a", "s", "d", "j", "k", "z;"] },
  {
    "layout": "KKKKKS/KKKKKKK",
    "keys": ["a", "s", "d", "j", "k", "z;", "1", "2", "3", "4", "5", "6", " "]
  }
]
```

Each `K` is an ordinary lane and each `S` is a scratch lane, in chart order.
For double play, `/` separates the first player's lanes from the second
player's lanes. Supply one non-empty string per lane. Each character in
a string is an alternative binding for that lane, so `"z;"` accepts either
Z or semicolon. The lane label shows the first key if the aliases are too
wide to fit together.

Use printable ASCII characters, including a literal space (`" "`) for
Space. Letters are case-insensitive. Each key may appear only once per
layout, and Q and Esc are reserved for quitting. Invalid keymaps are
reported before the game opens the terminal interface.

## Personal bests

Press `R` on the result screen to retry the same chart with the same pattern
and the configured countdown. Any other key returns to the selector or exits
when playing directly.

Completed plays save the best score, accuracy, max combo, and CLEAR achievement
independently, along with the latest completed result. The result screen compares
your play with the previous bests; the selector shows best accuracy and clear
status. Interrupted plays do not change records. Storage errors leave gameplay
available and display a notice on the result screen; unreadable records are not
overwritten.

Records are keyed by SHA-256 of the chart file contents and its format, so moving
a chart preserves progress and editing it starts a new record. BMS random branches
share bests; the latest result retains its random seed for reproduction with
`TAPLINE_RANDOM_SEED`. Auto-keysound plays share records because note judgments
still require input; the latest result records whether it was enabled. RANDOM and
MIRROR plays likewise share records with unmodified plays; the latest result
records which modifier, if any, was active. Built-in practice records are
separate for each BPM. Countdown and audio settings do not split records.

Results are stored in `results.json` inside:

- Linux: `$XDG_DATA_HOME/tapline`, or `~/.local/share/tapline`
- macOS: `~/Library/Application Support/tapline`
- Windows: `%LOCALAPPDATA%\tapline`

Set `TAPLINE_DATA_DIR` to override this directory. No accounts or network service
are used. Writes replace the file only after a complete temporary file is flushed.
When multiple instances save completed plays to the same directory, an exclusive
lock lets one instance at a time read, merge, and replace `results.json`. This
preserves records for different charts and keeps the best values for each chart.

## License

MIT
