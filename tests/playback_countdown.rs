use clap::Parser;
use tapline::{
    audio::ChartAudio,
    chart,
    cli::Args,
    render::ResultDestination,
    runtime::{
        play_attempt, play_chart, play_chart_with_destination, play_loaded_attempt, ChartPlayback,
    },
};

#[test]
fn prepared_playback_rejects_a_countdown_that_differs_from_the_chart_lead_in() {
    let args = Args::parse_from(["tapline", "--no-audio"]);
    let chart = chart::built_in(120.0, 0.0);
    let mut out = std::io::stdout();
    let audio = ChartAudio::load(&chart, true);
    let mut playback = ChartPlayback::new(&chart, true);
    let expected = "Playback countdown (2000 ms) must match the chart lead-in (0 ms)";

    let result = play_loaded_attempt(&mut out, &args, &audio, None, ResultDestination::Exit);
    assert_eq!(result.unwrap_err().to_string(), expected);

    let result = playback.play_attempt(&mut out, &args, None, ResultDestination::Exit, None);
    assert_eq!(result.unwrap_err().to_string(), expected);
}

#[test]
fn direct_playback_rejects_invalid_countdowns_before_starting() {
    let mut args = Args::parse_from(["tapline", "--no-audio"]);
    let chart = chart::built_in(120.0, 0.0);
    let mut out = std::io::stdout();

    for countdown_ms in [-1.0, f64::INFINITY, f64::NAN] {
        args.countdown_ms = countdown_ms;
        let errors = [
            play_attempt(&mut out, &args, &chart, None, ResultDestination::Exit).unwrap_err(),
            play_chart(&mut out, &args, chart.clone(), None).unwrap_err(),
            play_chart_with_destination(
                &mut out,
                &args,
                chart.clone(),
                None,
                ResultDestination::Selector,
            )
            .unwrap_err(),
        ];
        for error in errors {
            assert_eq!(
                error.to_string(),
                "Playback countdown must be finite and non-negative",
                "countdown: {countdown_ms}"
            );
        }
    }
}
