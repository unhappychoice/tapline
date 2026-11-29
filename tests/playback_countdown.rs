use clap::Parser;
use tapline::{
    audio::ChartAudio,
    chart,
    cli::Args,
    render::ResultDestination,
    runtime::{play_loaded_attempt, ChartPlayback},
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
