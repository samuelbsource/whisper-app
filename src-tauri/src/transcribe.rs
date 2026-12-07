//! Running whisper on 16 kHz mono samples, and formatting the result.

use crate::config::Profile;
use anyhow::{Result, bail};
use serde::Serialize;
use std::{
    fmt::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperState};

pub const SAMPLE_RATE: usize = 16_000;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Segment {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Default)]
pub struct RunOptions {
    /// 0 = automatic.
    pub threads: u32,
    /// Maximum segment length in characters, 0 = whisper's default segmentation.
    pub max_len: u32,
    pub timestamps: bool,
    pub progress: Option<Box<dyn FnMut(i32) + 'static>>,
    pub cancel: Option<Arc<AtomicBool>>,
}

pub fn auto_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4)
        .clamp(1, 8)
}

/// Longest piece handed to whisper in one go when long audio is split: one 30 s window.
const CHUNK_MAX: usize = SAMPLE_RATE * 30;
/// Never cut before this point, so pieces stay long enough to give whisper context.
const CHUNK_MIN: usize = SAMPLE_RATE * 20;
/// Resolution used to look for a pause: 200 ms frames, stepped every 100 ms.
const PAUSE_FRAME: usize = SAMPLE_RATE / 5;

/// Cut long audio into pieces of at most 30 s, each cut placed in the quietest spot between 20 s and 30 s so it
/// falls into a pause and not into a word. Returns `(start, end)` sample ranges covering the whole input.
fn split_at_pauses(samples: &[f32]) -> Vec<(usize, usize)> {
    let energy = |from: usize| -> f32 {
        samples[from..from + PAUSE_FRAME]
            .iter()
            .map(|s| s * s)
            .sum()
    };
    let mut pieces = Vec::new();
    let mut start = 0;
    while samples.len() - start > CHUNK_MAX {
        let mut best = (f32::MAX, start + CHUNK_MAX);
        let mut frame = start + CHUNK_MIN;
        while frame + PAUSE_FRAME <= start + CHUNK_MAX {
            let e = energy(frame);
            // `<=` prefers the later of equally quiet spots, giving longer pieces.
            if e <= best.0 {
                best = (e, frame + PAUSE_FRAME / 2);
            }
            frame += PAUSE_FRAME / 2;
        }
        pieces.push((start, best.1));
        start = best.1;
    }
    pieces.push((start, samples.len()));
    pieces
}

/// Transcribe `samples`.
///
/// With `no_context` set, audio longer than 30 s is transcribed as independent pieces. whisper.cpp's own
/// `no_context` only forgets history at the start of a call: inside one long call every window is primed with the
/// previous window's text, so one bad line can repeat until the end of the file. Separate calls make that
/// impossible, and each piece still gets the initial prompt, which keeps punctuation and vocabulary.
pub fn run(
    ctx: &WhisperContext,
    profile: &Profile,
    samples: &[f32],
    mut opts: RunOptions,
) -> Result<Vec<Segment>> {
    let pieces = if profile.no_context && samples.len() > CHUNK_MAX {
        split_at_pauses(samples)
    } else {
        vec![(0, samples.len())]
    };
    let cancelled = |opts: &RunOptions| {
        opts.cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
    };

    // One state for all pieces: creating it allocates the (GPU) working buffers.
    let mut state = ctx.create_state()?;
    let mut segments = Vec::new();
    for &(start, end) in &pieces {
        if cancelled(&opts) {
            bail!("Cancelled");
        }
        let piece = &samples[start..end];

        let mut found = transcribe_piece(&mut state, profile, &opts, piece)?;
        // A piece the decoder can't make sense of may come back as the initial prompt echoed, or as a phrase
        // repeated over and over, losing the speech in it. Such a piece is done again without the prompt.
        let prompt = profile.initial_prompt.trim();
        if pieces.len() > 1 && !prompt.is_empty() && (is_looping(&found) || echoes(&found, prompt))
        {
            let unprompted = Profile {
                initial_prompt: String::new(),
                ..profile.clone()
            };
            let retry = transcribe_piece(&mut state, &unprompted, &opts, piece)?;
            if !is_looping(&retry) {
                found = retry;
            }
        }

        let offset_ms = (start * 1000 / SAMPLE_RATE) as i64;
        let end_ms = (end.max(start + MIN_INPUT) * 1000 / SAMPLE_RATE) as i64;
        segments.extend(found.into_iter().map(|s| Segment {
            start_ms: (offset_ms + s.start_ms).min(end_ms),
            end_ms: (offset_ms + s.end_ms).min(end_ms),
            text: s.text,
        }));
        if let Some(progress) = opts.progress.as_mut() {
            progress((end * 100 / samples.len().max(1)) as i32);
        }
    }
    Ok(segments)
}

/// whisper.cpp refuses very short inputs, so they are padded with silence up to this.
const MIN_INPUT: usize = SAMPLE_RATE + SAMPLE_RATE / 10;

/// One call to whisper. Timestamps are relative to the start of `piece`.
fn transcribe_piece(
    state: &mut WhisperState,
    profile: &Profile,
    opts: &RunOptions,
    piece: &[f32],
) -> Result<Vec<Segment>> {
    let padded;
    let data = if piece.len() < MIN_INPUT {
        padded = {
            let mut v = piece.to_vec();
            v.resize(MIN_INPUT, 0.0);
            v
        };
        &padded[..]
    } else {
        piece
    };

    let result = state.full(params_for(profile, opts), data);
    if opts
        .cancel
        .as_ref()
        .is_some_and(|c| c.load(Ordering::Relaxed))
    {
        bail!("Cancelled");
    }
    result?;

    let mut segments = Vec::new();
    for segment in state.as_iter() {
        let text = segment.to_str_lossy()?.trim().to_string();
        if text.is_empty() || is_annotation(&text) {
            continue;
        }
        segments.push(Segment {
            start_ms: segment.start_timestamp() * 10,
            end_ms: segment.end_timestamp() * 10,
            text,
        });
    }
    Ok(segments)
}

/// The words of a text, lowercased and without punctuation.
fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect()
        })
        .collect()
}

fn segment_words(segments: &[Segment]) -> Vec<String> {
    segments.iter().flat_map(|s| words(&s.text)).collect()
}

/// True if some phrase of 3 to 12 words occurs three times back to back: the signature of a decoder loop.
/// Single repeated words ("no, no, no") are normal speech and don't count.
fn is_looping(segments: &[Segment]) -> bool {
    let words = segment_words(segments);
    (3..=12).any(|n| {
        words.windows(3 * n).any(|w| {
            let (first, rest) = w.split_at(n);
            // "no no no no no no no no no" is also a 3-word phrase repeated; require some variety.
            first.iter().any(|x| *x != first[0]) && rest.chunks(n).all(|c| c == first)
        })
    })
}

/// True if 10 or more words in a row are copied from the prompt, in runs of at least 4 words each. Echoes often
/// reorder the prompt's sentences, so one long exact match can't be required. Speakers saying a phrase from the
/// prompt ("I was at the event at BCS") stay well under 10 words.
fn echoes(segments: &[Segment], prompt: &str) -> bool {
    const RUN: usize = 4;
    let output = segment_words(segments);
    let prompt = words(prompt);
    let mut copied = vec![false; output.len()];
    for (i, window) in output.windows(RUN).enumerate() {
        if prompt.windows(RUN).any(|p| p == window) {
            copied[i..i + RUN].fill(true);
        }
    }
    copied.split(|c| !c).any(|streak| streak.len() >= 10)
}

/// Decoding parameters for one call to whisper.
fn params_for<'a, 'b>(profile: &'a Profile, opts: &RunOptions) -> FullParams<'a, 'b> {
    let strategy = if profile.beam_size > 1 {
        SamplingStrategy::BeamSearch {
            beam_size: profile.beam_size.min(16) as i32,
            patience: -1.0,
        }
    } else {
        SamplingStrategy::Greedy { best_of: 5 }
    };
    let mut params = FullParams::new(strategy);

    let language = match profile.language.trim() {
        "" => "auto",
        lang => lang,
    };
    params.set_language(Some(language));
    params.set_translate(profile.translate);
    params.set_no_context(profile.no_context);
    params.set_suppress_nst(profile.suppress_non_speech);
    params.set_temperature(profile.temperature.clamp(0.0, 1.0));
    let prompt = profile.initial_prompt.trim();
    if !prompt.is_empty() {
        params.set_initial_prompt(prompt);
    }
    let threads = if opts.threads == 0 {
        auto_threads()
    } else {
        opts.threads
    };
    params.set_n_threads(threads as i32);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_no_timestamps(!opts.timestamps);
    if opts.max_len > 0 {
        params.set_token_timestamps(true);
        params.set_max_len(opts.max_len as i32);
        params.set_split_on_word(true);
    }
    if let Some(cancel) = opts.cancel.clone() {
        // whisper-rs 0.16 bug: `set_abort_callback_safe` stores the closure double-boxed but calls it through
        // `trampoline::<F>`, so a plain closure is read from the wrong memory and "aborts" on every call
        // (whisper then reports "failed to encode", error -6). Passing the callback already boxed as
        // `Box<dyn FnMut() -> bool>` makes the pointer cast read the right object. Covered by the ignored
        // test `abort_callback_only_aborts_when_asked`.
        let abort: Box<dyn FnMut() -> bool> = Box::new(move || cancel.load(Ordering::Relaxed));
        params.set_abort_callback_safe::<_, Box<dyn FnMut() -> bool>>(Some(abort));
    }
    params
}

/// Whisper marks silence and noise with things like `[BLANK_AUDIO]` or `(music)`.
fn is_annotation(text: &str) -> bool {
    let t = text.trim();
    (t.starts_with('[') && t.ends_with(']'))
        || (t.starts_with('(') && t.ends_with(')'))
        || (t.starts_with('*') && t.ends_with('*'))
}

pub fn to_plain_text(segments: &[Segment]) -> String {
    segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Text for dictation: one line, single spaces.
pub fn to_dictation(segments: &[Segment]) -> String {
    segments
        .iter()
        .flat_map(|s| s.text.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn to_srt(segments: &[Segment]) -> String {
    let mut out = String::new();
    for (i, s) in segments.iter().enumerate() {
        let end = s.end_ms.max(s.start_ms + 1);
        let _ = write!(
            out,
            "{}\n{} --> {}\n{}\n\n",
            i + 1,
            srt_time(s.start_ms),
            srt_time(end),
            s.text
        );
    }
    out
}

fn srt_time(ms: i64) -> String {
    let ms = ms.max(0);
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        (ms / 60_000) % 60,
        (ms / 1000) % 60,
        ms % 1000
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use whisper_rs::WhisperContextParameters;

    /// Regression test for "failed to encode (-6)" on file transcription: whisper-rs 0.16's
    /// `set_abort_callback_safe` read the wrong memory and reported "abort" on every call.
    /// Needs a real model, so it is ignored by default:
    ///   $env:WW_TEST_MODEL = "C:\path\ggml-base.bin"; cargo test --lib -- --ignored
    #[test]
    #[ignore = "needs a model file: set WW_TEST_MODEL"]
    fn abort_callback_only_aborts_when_asked() {
        let Ok(path) = std::env::var("WW_TEST_MODEL") else {
            panic!("set WW_TEST_MODEL to a ggml model file");
        };
        let ctx = WhisperContext::new_with_params(&path, WhisperContextParameters::default())
            .expect("model loads");
        let profile = Profile {
            beam_size: 1,
            ..Profile::default()
        };
        let silence = vec![0.0f32; SAMPLE_RATE * 2];

        let cancel = Arc::new(AtomicBool::new(false));
        let options = |cancel: &Arc<AtomicBool>| RunOptions {
            cancel: Some(cancel.clone()),
            ..Default::default()
        };
        run(&ctx, &profile, &silence, options(&cancel))
            .expect("must not abort while the cancel flag is false");

        cancel.store(true, Ordering::Relaxed);
        let err = run(&ctx, &profile, &silence, options(&cancel)).expect_err("must abort");
        assert!(err.to_string().contains("Cancelled"), "got: {err}");
    }

    fn seg(start_ms: i64, end_ms: i64, text: &str) -> Segment {
        Segment {
            start_ms,
            end_ms,
            text: text.into(),
        }
    }

    #[test]
    fn long_audio_is_cut_in_pauses_and_fully_covered() {
        // 70 s of "speech" with silent gaps around 25 s and 52 s.
        let mut audio = vec![0.5f32; SAMPLE_RATE * 70];
        for gap in [25, 52] {
            audio[SAMPLE_RATE * gap..SAMPLE_RATE * gap + SAMPLE_RATE / 2].fill(0.0);
        }
        let pieces = split_at_pauses(&audio);
        assert_eq!(pieces.len(), 3, "{pieces:?}");
        assert_eq!(pieces[0].0, 0);
        assert_eq!(pieces.last().unwrap().1, audio.len());
        for pair in pieces.windows(2) {
            assert_eq!(pair[0].1, pair[1].0, "no gap or overlap");
        }
        assert!(pieces.iter().all(|(s, e)| e - s <= CHUNK_MAX));
        // Both cuts land inside the silent gaps.
        for (cut, gap) in [(pieces[0].1, 25), (pieces[1].1, 52)] {
            assert!(
                (SAMPLE_RATE * gap..SAMPLE_RATE * gap + SAMPLE_RATE / 2).contains(&cut),
                "{cut}"
            );
        }
    }

    #[test]
    fn loops_are_detected_but_ordinary_repetition_is_not() {
        let echoed = "I was at the event at BCS. ".repeat(3);
        assert!(is_looping(&[seg(0, 1, &echoed)]));
        // A loop split over several segments counts too.
        let lines: Vec<Segment> = (0..4).map(|i| seg(i, i + 1, "think about it.")).collect();
        assert!(is_looping(&lines));
        assert!(!is_looping(&[seg(
            0,
            1,
            "no no no no no no no no no, blah, blah, blah"
        )]));
        assert!(!is_looping(&[seg(
            0,
            1,
            "I was there and I was there again later"
        )]));
    }

    #[test]
    fn prompt_echo_is_detected_even_when_sentences_are_reordered() {
        let prompt =
            "AI Governance frameworks. My name is Samuel Boczek. I was at the event at BCS.";
        // Seen for real: no phrase repeats three times, but all of it is the prompt.
        let echo =
            "I was at the event at BCS. My name is Samuel Boczek. I was at the event at BCS.";
        assert!(echoes(&[seg(0, 1, echo)], prompt));
        let speech = "So as Samuel said, I was at the event at BCS last week and it was good.";
        assert!(!echoes(&[seg(0, 1, speech)], prompt));
        assert!(!echoes(&[seg(0, 1, echo)], ""));
    }

    #[test]
    fn short_audio_is_one_piece() {
        let audio = vec![0.1f32; SAMPLE_RATE * 12];
        assert_eq!(split_at_pauses(&audio), vec![(0, audio.len())]);
    }

    #[test]
    fn srt_formats_times_and_indices() {
        let srt = to_srt(&[seg(0, 1500, "Hello"), seg(3_723_004, 3_725_000, "there")]);
        assert_eq!(
            srt,
            "1\n00:00:00,000 --> 00:00:01,500\nHello\n\n2\n01:02:03,004 --> 01:02:05,000\nthere\n\n"
        );
    }

    #[test]
    fn dictation_collapses_whitespace() {
        let text = to_dictation(&[seg(0, 1, " Hello  world."), seg(1, 2, "Second  line ")]);
        assert_eq!(text, "Hello world. Second line");
    }

    #[test]
    fn annotations_are_detected() {
        assert!(is_annotation("[BLANK_AUDIO]"));
        assert!(is_annotation("(upbeat music)"));
        assert!(!is_annotation("Hello (world)"));
    }
}
