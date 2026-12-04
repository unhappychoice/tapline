use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use tapline::bms;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn tempdir() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("tapline-bms-edge-{}-{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_bytes(bytes: &[u8]) -> PathBuf {
    let dir = tempdir();
    let path = dir.join("song.bms");
    std::fs::write(&path, bytes).unwrap();
    path
}

fn write_text(text: &str) -> PathBuf {
    write_bytes(text.as_bytes())
}

#[test]
fn empty_file_loads_with_defaults_and_no_notes() {
    let path = write_text("");
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.title, "");
    assert_eq!(chart.artist, "");
    assert_eq!(chart.bpm, 130.0);
    assert!(chart.notes.is_empty());
    assert!(chart.bgm.is_empty());
    assert!(chart.playlevel.is_none());
    assert!(chart.difficulty.is_none());
}

#[test]
fn header_only_file_still_reports_metadata() {
    let path = write_text(
        "\
#TITLE Header Only
#ARTIST Someone
#BPM 200
#PLAYLEVEL 8
#DIFFICULTY 4
",
    );
    let m = bms::read_meta(&path).unwrap();
    assert_eq!(m.title, "Header Only");
    assert_eq!(m.artist, "Someone");
    assert_eq!(m.bpm, 200.0);
    assert_eq!(m.playlevel, Some(8));
    assert_eq!(m.difficulty, Some(4));
}

#[test]
fn plain_wav_replaces_extended_sample_settings_but_keeps_wav_commands() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("song.bms");
    let replacement = dir.path().join("replacement.wav");
    let original = dir.path().join("original.wav");
    std::fs::write(&replacement, []).unwrap();
    std::fs::write(&original, []).unwrap();
    std::fs::write(
        &path,
        "\
#EXWAV01 pvf 10000 -2000 22050 original.wav
#WAVCMD 00 01 72
#WAVCMD 01 01 50
#WAVCMD 02 01 200
#WAV01 replacement.wav
#EXWAV01 p 10001 original.wav
#00011:01
",
    )
    .unwrap();

    let chart = bms::load_with_seed(&path, 0.0, 1).unwrap();
    assert_eq!(chart.notes[0].keysound, Some(1));
    assert_eq!(chart.wav_paths[&1].as_ref(), replacement.as_path());
    let settings = &chart.sample_settings[&1];
    assert_eq!(
        (settings.pan, settings.attenuation, settings.frequency),
        (0, 0, None)
    );
    assert_eq!(
        (settings.pitch, settings.volume, settings.length),
        (Some(72), Some(50), Some(200))
    );
}

#[test]
fn utf8_bom_is_stripped_before_parsing() {
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(b"#TITLE BOM Test\n#BPM 140\n#00111:0100\n");
    let path = write_bytes(&bytes);
    let m = bms::read_meta(&path).unwrap();
    assert_eq!(m.title, "BOM Test", "BOM should not leak into the title");
    assert_eq!(m.bpm, 140.0);
}

#[test]
fn shift_jis_bytes_decode_into_japanese_headers() {
    // "#TITLE 挑戦\n#ARTIST 太郎\n" in Shift-JIS
    let title_kanji = &[0x92, 0xA7, 0x90, 0xED]; // 挑戦
    let artist_kanji = &[0x91, 0xBE, 0x98, 0x59]; // 太郎
    let mut bytes: Vec<u8> = Vec::new();
    bytes.extend_from_slice(b"#TITLE ");
    bytes.extend_from_slice(title_kanji);
    bytes.push(b'\n');
    bytes.extend_from_slice(b"#ARTIST ");
    bytes.extend_from_slice(artist_kanji);
    bytes.push(b'\n');
    bytes.extend_from_slice(b"#BPM 145\n");
    let path = write_bytes(&bytes);
    let m = bms::read_meta(&path).unwrap();
    assert_eq!(m.title, "挑戦");
    assert_eq!(m.artist, "太郎");
    assert_eq!(m.bpm, 145.0);
}

#[test]
fn lines_not_starting_with_hash_are_treated_as_comments() {
    let path = write_text(
        "\
This is a comment.
So is this.
#TITLE Comments Are Fine
    // more chatter
#BPM 128
#00111:0100
",
    );
    let m = bms::read_meta(&path).unwrap();
    assert_eq!(m.title, "Comments Are Fine");
    assert_eq!(m.bpm, 128.0);
}

#[test]
fn duplicate_channel_lines_preserve_notes_at_different_positions() {
    let path = write_text(
        "\
#TITLE Dup
#BPM 60
#WAV01 kick.wav
#00111:0100
#00111:0001
",
    );
    let chart = bms::load(&path, 0.0).unwrap();
    // Two note events, one from each line, at different offsets.
    assert_eq!(chart.notes.len(), 2);
    assert!(
        chart.notes[0].time_ms < chart.notes[1].time_ms,
        "duplicate lines should still be materialised in time order"
    );
}

#[test]
fn single_slot_data_places_a_note_at_the_measure_start() {
    let path = write_text(
        "\
#TITLE Single
#BPM 60
#WAV01 kick.wav
#00111:01
",
    );
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 1);
    // BPM 60, measure = 4000 ms, slot 0 → t = 4000 * 1 + 0 = 4000
    assert!(
        (chart.notes[0].time_ms - 4000.0).abs() < 1e-6,
        "expected t=4000ms, got {}",
        chart.notes[0].time_ms
    );
}

#[test]
fn wav_id_zero_is_ignored_in_channel_data() {
    let path = write_text(
        "\
#TITLE Zero Slots
#BPM 60
#WAV01 kick.wav
#00111:00000000
",
    );
    let chart = bms::load(&path, 0.0).unwrap();
    assert!(chart.notes.is_empty());
}

#[test]
fn zero_bpm_is_rejected() {
    let path = write_text("#BPM 0\n#00111:0100\n");
    let error = bms::load(&path, 0.0).err().unwrap();
    assert!(error.to_string().contains("BPM"));
}

#[test]
fn invalid_base_bpm_is_rejected() {
    for bpm in ["0", "-1", "NaN", "inf", "-inf", "1e309", "invalid"] {
        for base in [36, 62] {
            let path = write_text(&format!(
                "#BASE {base}\n#BPM {bpm}\n#00108:01\n#00111:0100\n"
            ));
            assert!(bms::load(&path, 0.0).is_err(), "{base} BPM {bpm}");
            assert!(bms::read_meta(&path).is_err(), "{base} BPM {bpm}");
        }
    }
}

#[test]
fn invalid_extended_bpm_referenced_by_a_channel_08_event_is_ignored_not_fatal() {
    // Channel 08 slot "01" resolves to id 1 regardless of base, matching the
    // "01" id in the header below, so this id is actually referenced.
    for bpm in ["0", "-1", "NaN", "inf", "-inf", "1e309", "invalid"] {
        for base in [36, 62] {
            for header in ["BPM01", "EXBPM01"] {
                let path = write_text(&format!(
                    "#BASE {base}\n#{header} {bpm}\n#00108:01\n#00111:0100\n"
                ));
                let chart =
                    bms::load(&path, 0.0).unwrap_or_else(|e| panic!("{base} {header} {bpm}: {e}"));
                assert_eq!(chart.notes.len(), 1, "{base} {header} {bpm}");
                assert!(bms::read_meta(&path).is_ok(), "{base} {header} {bpm}");
            }
        }
    }
}

#[test]
fn invalid_unreferenced_extended_bpm_does_not_abort_an_otherwise_valid_chart() {
    // "0a" (id 10) is never referenced by the channel 08 event below, which
    // uses slot "01" (id 1), so this invalid definition is dead code.
    for header in ["BPM05", "EXBPM05", "BPM0a", "EXBPM0a"] {
        let path = write_text(&format!(
            "#TITLE Example\n#BPM 120\n#{header} -1\n#00108:01\n#00111:0100\n"
        ));
        let chart = bms::load(&path, 0.0).unwrap_or_else(|e| panic!("{header}: {e}"));
        assert_eq!(chart.bpm, 120.0);
        assert_eq!(chart.notes.len(), 1);
        let meta = bms::read_meta(&path).unwrap();
        assert_eq!(meta.bpm, 120.0);
    }
}

#[test]
fn invalid_stop_definitions_do_not_change_note_timing() {
    for stop in ["0", "-48", "NaN", "invalid"] {
        let path = write_text(&format!(
            "#BPM 120\n#STOP01 {stop}\n#STOP02 48\n#00109:0102\n#00111:01010101\n"
        ));
        let chart = bms::load(&path, 0.0).unwrap_or_else(|e| panic!("STOP01 {stop}: {e}"));
        let note_times: Vec<_> = chart.notes.iter().map(|note| note.time_ms).collect();

        assert_eq!(note_times, [2000.0, 2500.0, 3000.0, 4000.0], "{stop}");
        assert!(bms::read_meta(&path).is_ok(), "STOP01 {stop}");
    }
}

#[test]
fn overflowing_timing_is_rejected_before_creating_notes() {
    for text in [
        "#BPM 1e-308\n#00111:0101\n",
        "#BPM01 1e-308\n#00108:01\n#00111:0101\n",
        "#EXBPM01 1e-308\n#00108:01\n#00111:0101\n",
        "#STOP01 inf\n#00109:01\n#00111:0101\n",
        "#STOP01 1e308\n#00109:01\n#00111:0101\n",
        "#BPM 120\n#00111:01\n#STP 010.000 1e308\n#STP 010.500 1e308\n",
    ] {
        let path = write_text(text);
        assert!(bms::load(&path, 0.0).is_err(), "{text}");
        assert!(bms::read_meta(&path).is_err(), "{text}");
    }
}

#[test]
fn normal_bpm_produces_finite_note_times_and_duration() {
    let path = write_text("#BPM 120\n#00111:0101\n");
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.bpm, 120.0);
    assert_eq!(chart.duration_ms, 6500.0);
    assert_eq!(chart.notes.len(), 2);
    assert_eq!(chart.notes[0].time_ms, 2000.0);
    assert_eq!(chart.notes[1].time_ms, 3000.0);
    assert!(chart.notes.iter().all(|note| note.time_ms.is_finite()));
}

#[test]
fn bpm_changes_and_stops_keep_all_event_times_finite() {
    let path = write_text(
        "#BPM 120\n#BPM01 240\n#STOP01 48\n#00108:0001\n#00109:0001\n\
         #00111:0101\n#00151:0101\n#00121:0101\n#00161:0101\n\
         #001D1:0101\n#001E1:0101\n#00131:0101\n#00141:0101\n#00101:0101\n#00104:0101\n#00197:0101\n#00198:0101\n",
    );
    let chart = bms::load(&path, 500.0).unwrap();
    assert_eq!(chart.duration_ms, 6750.0);
    assert!(chart
        .notes
        .iter()
        .all(|note| { note.time_ms.is_finite() && note.end_ms.is_none_or(f64::is_finite) }));
    assert!(chart.mines.iter().all(|mine| mine.time_ms.is_finite()));
    assert!(!chart.invisible_notes.is_empty());
    assert!(chart.invisible_notes.iter().any(|note| note.lane == 4));
    assert!(chart
        .invisible_notes
        .iter()
        .all(|note| note.time_ms.is_finite()));
    assert!(chart.bgm.iter().all(|event| event.time_ms.is_finite()));
    assert!(chart.bga.iter().all(|event| event.time_ms.is_finite()));
    assert!(!chart.volume_events.is_empty());
    assert!(chart
        .volume_events
        .iter()
        .all(|event| event.time_ms.is_finite()));
}

#[test]
fn non_finite_lead_in_is_rejected() {
    let path = write_text("#BPM 120\n#00111:0100\n");
    for lead_in in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(bms::load(&path, lead_in).is_err());
    }
}

#[test]
fn bgm_channel_01_populates_the_bgm_list_not_the_note_list() {
    let path = write_text(
        "\
#TITLE BGM
#BPM 60
#WAV0A hat.wav
#00101:0A000A00
#00111:0100
",
    );
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.bgm.len(), 2);
    assert_eq!(chart.notes.len(), 1);
    assert_eq!(chart.bgm[0].keysound, 10);
}

#[test]
fn wav_references_that_do_not_exist_are_dropped_from_wav_paths() {
    let path = write_text(
        "\
#TITLE Missing WAVs
#BPM 60
#WAV01 kick.wav
#WAV02 snare.wav
#00111:0100
",
    );
    let chart = bms::load(&path, 0.0).unwrap();
    // Neither kick.wav nor snare.wav exists next to the .bms file.
    assert!(chart.wav_paths.is_empty());
}

#[test]
fn lntype_two_merges_runs_and_preserves_the_first_keysound_on_both_sides() {
    let path = write_text("#BPM 60\n#LNTYPE 2\n#00151:0102030000040000\n#00161:0102030000040000\n");
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 4);
    for lane in [0, 4] {
        let notes = chart
            .notes
            .iter()
            .filter(|note| note.lane == lane)
            .collect::<Vec<_>>();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].time_ms, 4000.0);
        assert_eq!(notes[0].end_ms, Some(5500.0));
        assert_eq!(notes[0].keysound, Some(1));
        assert_eq!(notes[1].time_ms, 6500.0);
        assert_eq!(notes[1].end_ms, Some(7000.0));
        assert_eq!(notes[1].keysound, Some(4));
    }
}

#[test]
fn lntype_two_preserves_base62_keysounds_on_both_sides() {
    let path = write_text(
        "#BASE 62\n#BPM 60\n#LNTYPE 2\n#00151:0A000a00\n#00161:0A000a00\n#00197:0a\n#00198:FF\n",
    );
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 4);
    for lane in [0, 4] {
        let notes = chart
            .notes
            .iter()
            .filter(|note| note.lane == lane)
            .collect::<Vec<_>>();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].keysound, Some(10));
        assert_eq!(notes[0].time_ms, 4000.0);
        assert_eq!(notes[0].end_ms, Some(5000.0));
        assert_eq!(notes[1].keysound, Some(36));
        assert_eq!(notes[1].time_ms, 6000.0);
        assert_eq!(notes[1].end_ms, Some(7000.0));
    }
    assert_eq!(chart.volume_events.len(), 2);
    assert_eq!(chart.volume_events[0].volume, 10);
    assert_eq!(chart.volume_events[1].volume, 255);
}

#[test]
fn lntype_two_merges_across_measures_with_different_resolutions_in_time_order() {
    let path = write_text("#BPM 60\n#LNTYPE 2\n#00251:02020300\n#00151:0001\n#00351:04\n");
    let chart = bms::load(&path, 250.0).unwrap();
    assert_eq!(chart.notes.len(), 2);
    assert_eq!(chart.notes[0].time_ms, 6250.0);
    assert_eq!(chart.notes[0].end_ms, Some(11250.0));
    assert_eq!(chart.notes[0].keysound, Some(1));
    assert_eq!(chart.notes[1].time_ms, 12250.0);
    assert_eq!(chart.notes[1].end_ms, Some(16250.0));
}

#[test]
fn lntype_two_does_not_bridge_missing_measures_or_lanes() {
    let path = write_text("#BPM 60\n#LNTYPE 2\n#00151:01\n#00351:02\n#00252:03\n#00451:\n");
    let chart = bms::load(&path, 0.0).unwrap();
    let spans: Vec<_> = chart
        .notes
        .iter()
        .map(|n| (n.lane, n.time_ms, n.end_ms))
        .collect();
    assert_eq!(
        spans,
        vec![
            (0, 4000.0, Some(8000.0)),
            (1, 8000.0, Some(12000.0)),
            (0, 12000.0, Some(16000.0))
        ]
    );
}

#[test]
fn lntype_two_endpoints_follow_measure_scales_bpm_changes_and_stops() {
    let path = write_text(
        "#BPM 60\n#LNTYPE 2\n#BPM01 120\n#STOP01 48\n#00102:0.5\n#00108:00010000\n#00109:00000100\n#00151:01020300\n",
    );
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 1);
    assert_eq!(chart.notes[0].time_ms, 4000.0);
    assert_eq!(chart.notes[0].end_ms, Some(5500.0));
}

#[test]
fn lntype_two_start_at_fractional_stop_uses_arrival_time() {
    let path = write_text("#BPM 120\n#LNTYPE 2\n#STOP01 48\n#00209:000100\n#00251:000100\n");
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 1);
    let note = &chart.notes[0];
    assert!((note.time_ms - (4000.0 + 2000.0 / 3.0)).abs() < 1e-6);
    assert!((note.end_ms.unwrap() - (4500.0 + 4000.0 / 3.0)).abs() < 1e-6);
}

#[test]
fn lntype_two_end_at_fractional_stop_uses_arrival_time() {
    let path = write_text("#BPM 120\n#LNTYPE 2\n#STOP01 48\n#00209:000100\n#00251:010000\n");
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 1);
    let note = &chart.notes[0];
    assert_eq!(note.time_ms, 4000.0);
    assert!((note.end_ms.unwrap() - (4000.0 + 2000.0 / 3.0)).abs() < 1e-6);
}

#[test]
fn lntype_two_merges_across_fractional_stop_and_measure_boundary() {
    let path = write_text(
        "#BPM 120\n#LNTYPE 2\n#STOP01 48\n#00209:000100\n#00251:010000\n#00251:000002020202\n#00351:0300\n",
    );
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 1);
    let note = &chart.notes[0];
    assert_eq!(note.keysound, Some(1));
    assert_eq!(note.time_ms, 4000.0);
    assert!((note.end_ms.unwrap() - 7500.0).abs() < 1e-6);
}

#[test]
fn default_and_explicit_lntype_one_keep_pairing_slots_and_ignore_unmatched_starts() {
    for header in ["", "#LNTYPE 1\n"] {
        let path = write_text(&format!("#BPM 60\n{header}#00151:010203040500\n"));
        let chart = bms::load(&path, 0.0).unwrap();
        assert_eq!(chart.notes.len(), 2);
        assert_eq!(chart.notes[0].time_ms, 4000.0);
        assert!((chart.notes[0].end_ms.unwrap() - (4000.0 + 4000.0 / 6.0)).abs() < 1e-6);
        assert_eq!(chart.notes[1].end_ms, Some(6000.0));
        assert_eq!(chart.notes[1].keysound, Some(3));
    }
}

#[test]
fn duplicate_normal_notes_use_the_last_keysound_on_both_sides() {
    for channel in ["11", "21"] {
        let path = write_text(&format!("#BPM 60\n#001{channel}:01\n#001{channel}:02\n"));
        let chart = bms::load(&path, 0.0).unwrap();
        let notes = &chart.notes;
        assert_eq!(notes[0].lane, if channel == "11" { 0 } else { 5 });
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].keysound, Some(2));
        assert_eq!(notes[0].time_ms, 4000.0);
    }
}

#[test]
fn duplicate_positions_merge_across_different_slot_counts() {
    let path =
        write_text("#BPM 60\n#BASE 62\n#00111:0A0203\n#00111:00000a000500\n#00112:06\n#00211:07\n");
    let chart = bms::load(&path, 0.0).unwrap();
    let keysounds: Vec<_> = chart
        .notes
        .iter()
        .map(|note| note.keysound.unwrap())
        .collect();
    assert_eq!(keysounds, vec![10, 6, 36, 5, 7]);
    assert!((chart.notes[2].time_ms - (4000.0 + 4000.0 / 3.0)).abs() < 1e-6);
}

#[test]
fn duplicate_long_note_endpoints_merge_before_pairing_on_both_sides() {
    for channel in ["51", "61"] {
        let path = write_text(&format!(
            "#BPM 60\n#001{channel}:0101\n#001{channel}:02000200\n"
        ));
        let chart = bms::load(&path, 0.0).unwrap();
        let notes = &chart.notes;
        assert_eq!(notes[0].lane, if channel == "51" { 0 } else { 5 });
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].keysound, Some(2));
        assert_eq!(notes[0].time_ms, 4000.0);
        assert_eq!(notes[0].end_ms, Some(6000.0));
    }
}

#[test]
fn duplicate_landmines_use_the_last_base36_damage_on_both_sides() {
    for channel in ["D1", "E1"] {
        let path = write_text(&format!(
            "#BPM 60\n#BASE 62\n#001{channel}:0A\n#001{channel}:zz00\n"
        ));
        let chart = bms::load(&path, 0.0).unwrap();
        let mines = &chart.mines;
        assert_eq!(mines[0].lane, if channel == "D1" { 0 } else { 5 });
        assert_eq!(mines.len(), 1);
        assert_eq!(mines[0].damage, 1295);
        assert_eq!(mines[0].time_ms, 4000.0);
    }
}

#[test]
fn duplicate_lnobj_objects_merge_before_promotion() {
    let path = write_text("#BPM 60\n#LNOBJ ZZ\n#00111:0101\n#00111:0200ZZ00\n");
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 1);
    assert_eq!(chart.notes[0].keysound, Some(2));
    assert_eq!(chart.notes[0].end_ms, Some(6000.0));
}

#[test]
fn lnobj_preserves_dedicated_hold_with_matching_keysound() {
    let path = write_text("#BPM 120\n#LNOBJ ZZ\n#00011:02\n#00151:ZZ01\n#00211:03ZZ\n");
    let chart = bms::load(&path, 0.0).unwrap();
    let notes: Vec<_> = chart
        .notes
        .iter()
        .map(|note| (note.lane, note.time_ms, note.end_ms, note.keysound))
        .collect();
    assert_eq!(
        notes,
        [
            (0, 0.0, None, Some(2)),
            (0, 2000.0, Some(3000.0), Some(1295)),
            (0, 4000.0, Some(5000.0), Some(3)),
        ]
    );
}

#[test]
fn lnobj_pairs_visible_objects_across_a_dedicated_hold() {
    let path = write_text("#BPM 120\n#LNOBJ ZZ\n#00021:02\n#00161:0301\n#00221:ZZ\n");
    let chart = bms::load(&path, 0.0).unwrap();
    let notes: Vec<_> = chart
        .notes
        .iter()
        .map(|note| (note.time_ms, note.end_ms, note.keysound))
        .collect();
    assert_eq!(
        notes,
        [
            (0.0, Some(4000.0), Some(2)),
            (2000.0, Some(3000.0), Some(3))
        ]
    );
}

#[test]
fn duplicate_bgm_lines_keep_simultaneous_sounds() {
    let path = write_text("#BPM 60\n#00101:01\n#00101:0200\n");
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.bgm.len(), 2);
    assert_eq!(chart.bgm[0].keysound, 1);
    assert_eq!(chart.bgm[1].keysound, 2);
    assert!(chart.bgm.iter().all(|event| event.time_ms == 4000.0));
}

#[test]
fn lntype_two_uses_pms_lanes_without_duplicate_p2_notes() {
    let path = write_text("#BPM 60\n#LNTYPE 2\n#00162:01020300\n");
    let pms_path = path.with_extension("pms");
    std::fs::rename(path, &pms_path).unwrap();
    let chart = bms::load(&pms_path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 1);
    assert_eq!(chart.notes[0].lane, 5);
    assert_eq!(chart.notes[0].time_ms, 4000.0);
    assert_eq!(chart.notes[0].end_ms, Some(7000.0));
}

#[test]
fn lntype_two_duplicate_slots_preserve_the_last_keysound() {
    let path = write_text("#BPM 60\n#LNTYPE 2\n#00151:01010000\n#00151:02000000\n");
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 1);
    assert_eq!(chart.notes[0].keysound, Some(2));
    assert_eq!(chart.notes[0].time_ms, 4000.0);
    assert_eq!(chart.notes[0].end_ms, Some(6000.0));
}

#[test]
fn lntype_two_shared_start_preserves_wider_slot_and_uses_last_keysound() {
    for lines in ["#00151:01\n#00151:0200", "#00151:0100\n#00151:02"] {
        let path = write_text(&format!("#BPM 60\n#LNTYPE 2\n{lines}\n"));
        let chart = bms::load(&path, 0.0).unwrap();
        assert_eq!(chart.notes.len(), 1);
        assert_eq!(chart.notes[0].time_ms, 4000.0);
        assert_eq!(chart.notes[0].end_ms, Some(8000.0));
        assert_eq!(chart.notes[0].keysound, Some(2));
    }
}

#[test]
fn lntype_two_shared_interior_slot_extends_hold_without_changing_its_keysound() {
    let path = write_text("#BPM 60\n#LNTYPE 2\n#00151:0102\n#00151:00000300\n");
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 1);
    assert_eq!(chart.notes[0].time_ms, 4000.0);
    assert_eq!(chart.notes[0].end_ms, Some(8000.0));
    assert_eq!(chart.notes[0].keysound, Some(1));
}

#[test]
fn lntype_one_shared_start_uses_last_keysound_and_pairs_distinct_endpoints() {
    let path = write_text("#BPM 60\n#LNTYPE 1\n#00151:0103\n#00151:02000000\n");
    let chart = bms::load(&path, 0.0).unwrap();
    assert_eq!(chart.notes.len(), 1);
    assert_eq!(chart.notes[0].time_ms, 4000.0);
    assert_eq!(chart.notes[0].end_ms, Some(6000.0));
    assert_eq!(chart.notes[0].keysound, Some(2));
}

#[test]
fn lntype_two_endpoints_include_millisecond_stops() {
    let path = write_text("#BPM 60\n#LNTYPE 2\n#STP 001.500 750\n#00151:01020300\n");
    let chart = bms::load(&path, 250.0).unwrap();
    assert_eq!(chart.notes.len(), 1);
    assert_eq!(chart.notes[0].time_ms, 4250.0);
    assert_eq!(chart.notes[0].end_ms, Some(8000.0));
    assert_eq!(chart.notes[0].keysound, Some(1));
}

#[test]
fn volume_events_follow_millisecond_stops() {
    let path = write_text("#BPM 120\n#STP 001.500 750\n#00197:400080FF\n#00198:0080\n");
    let chart = bms::load(&path, 100.0).unwrap();
    let times: Vec<_> = chart
        .volume_events
        .iter()
        .map(|event| event.time_ms)
        .collect();
    assert_eq!(times, vec![2100.0, 3100.0, 3100.0, 4350.0]);
}

#[test]
fn mines_are_base36_even_with_base62_and_ignore_empty_or_invalid_slots() {
    for base in [36, 62] {
        for channel in ["D1", "E1"] {
            let path = write_text(&format!(
                "#BASE {base}\n#BPM 60\n#001{channel}:000A0a10ZZzz??\n"
            ));
            let chart = bms::load(&path, 0.0).unwrap();
            assert_eq!(
                chart.mines.iter().map(|m| m.damage).collect::<Vec<_>>(),
                vec![10, 10, 36, 1295, 1295]
            );
        }
    }
}

#[test]
fn loaded_mines_scale_damage_break_combo_and_allow_recovery_after_zz() {
    let path = write_text("#BPM 60\n#TOTAL 80\n#00011:0101\n#001D1:010A10ZZ\n#00211:01\n");
    let mut game = tapline::game::Game::new(bms::load(&path, 0.0).unwrap());
    game.hit(0, 0.0);
    game.hit(0, 2000.0);
    let score = game.score;
    let accuracy = game.accuracy();
    let start = game.gauge.value();
    for (time, loss) in [(3960.0, 0.5), (5000.0, 5.5), (6040.0, 23.5)] {
        game.hit(0, time);
        assert!((game.gauge.value() - (start - loss)).abs() < 1e-9);
        let value = game.gauge.value();
        game.hit(0, time);
        assert_eq!(game.gauge.value(), value);
    }
    assert_eq!(game.combo, 0);
    assert_eq!(game.max_combo, 2);
    assert_eq!(game.score, score);
    assert_eq!(game.accuracy(), accuracy);
    assert_eq!(game.miss, 0);
    game.hit(0, 7000.0);
    assert_eq!(game.gauge.value(), 0.0);
    assert!(!game.completed);
    game.hit(0, 8000.0);
    assert!(game.gauge.value() > 0.0);
}

#[test]
fn simultaneous_mines_each_apply_damage_while_a_normal_note_still_scores() {
    let path = write_text("#BPM 60\n#TOTAL 10\n#00011:01\n#00111:01\n#001D1:0A\n#001D1:0001\n");
    let mut chart = bms::load(&path, 0.0).unwrap();
    // Two distinct timestamps within the same press window both detonate.
    chart.mines[1].time_ms = 4040.0;
    let mut game = tapline::game::Game::new(chart);
    game.hit(0, 0.0);
    game.hit(0, 4000.0);
    assert_eq!(game.gauge.value(), 24.5);
    assert_eq!(game.perfect, 2);
    assert_eq!(game.miss, 0);
    assert_eq!(game.combo, 1);
    assert!((0..game.chart().mines.len()).all(|i| game.mine_exploded(i)));
}
