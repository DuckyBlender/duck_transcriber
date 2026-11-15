use crate::media::{SPEECH_RATE, wav_file, wav_part, wav_samples};
use crate::utils::post_json;
use serde::Deserialize;
use std::env;
use std::time::Duration;

pub const FLUID_MODEL: &str = "Fluid Speech Pro (a Parakeet TDT 0.6B v3 fine-tune)";
const DEFAULT_FLUID_URL: &str = "http://host.docker.internal:8082/v1/audio/transcriptions";
// The server transcribes one piece at a time on the CPU, at roughly 13x
// realtime, so a piece takes about 3 seconds. The rest is room for the pieces
// of other recordings that are ahead of it.
const PIECE_TIMEOUT: Duration = Duration::from_secs(120);

// parakeet.cpp looks at a whole recording at once, so its memory grows with
// the square of the length: 10 minutes need about 19 GB of RAM. Recordings are
// cut into pieces of 25 to 35 seconds instead. That keeps the server at about
// 1.3 GB and, measured on Polish recordings, makes fewer mistakes than sending
// them whole.
const BYTES_PER_SECOND: usize = SPEECH_RATE as usize * 2;
const SHORTEST_PIECE: usize = 25 * BYTES_PER_SECOND;
const LONGEST_PIECE: usize = 35 * BYTES_PER_SECOND;
// A cut goes in the middle of the quietest tenth of a second it can.
const QUIET_FRAME: usize = BYTES_PER_SECOND / 10;

/// Transcribes 16 kHz mono WAV with the local parakeet.cpp server running
/// Fluid Speech Pro. An empty string means the audio has no speech.
pub async fn transcribe(wav: Vec<u8>) -> Result<String, String> {
    let url = env::var("FLUID_URL").unwrap_or_else(|_| DEFAULT_FLUID_URL.to_string());
    let samples = wav_samples(&wav);
    // The server refuses a WAV file without samples.
    if samples.is_empty() {
        return Ok(String::new());
    }

    let client = reqwest::Client::new();
    let mut texts = Vec::new();
    for piece in pieces(samples) {
        let form =
            reqwest::multipart::Form::new().part("file", wav_part(wav_file(piece, SPEECH_RATE)));
        let request = client.post(&url).timeout(PIECE_TIMEOUT).multipart(form);
        let res: FluidResponse = post_json("Fluid", request).await?;
        let text = res.text.trim();
        if !text.is_empty() {
            texts.push(text.to_string());
        }
    }
    Ok(texts.join(" "))
}

/// Cuts mono 16-bit samples into pieces of at most `LONGEST_PIECE`, each cut
/// at the quietest moment after `SHORTEST_PIECE`.
fn pieces(mut samples: &[u8]) -> Vec<&[u8]> {
    let mut pieces = Vec::new();
    while samples.len() > LONGEST_PIECE {
        let (frames, _) = samples[SHORTEST_PIECE..LONGEST_PIECE].as_chunks::<QUIET_FRAME>();
        let quietest = (0..frames.len())
            .min_by_key(|&frame| energy(&frames[frame]))
            .unwrap_or(0);
        let cut = SHORTEST_PIECE + quietest * QUIET_FRAME + QUIET_FRAME / 2;
        let (piece, rest) = samples.split_at(cut);
        pieces.push(piece);
        samples = rest;
    }
    pieces.push(samples);
    pieces
}

/// How loud a stretch of 16-bit samples is: the sum of their squares.
fn energy(samples: &[u8]) -> u64 {
    let (samples, _) = samples.as_chunks::<2>();
    samples
        .iter()
        .map(|&sample| i64::from(i16::from_le_bytes(sample)).pow(2) as u64)
        .sum()
}

/// The `json` response of the OpenAI-compatible transcription endpoint.
#[derive(Debug, Deserialize)]
struct FluidResponse {
    #[serde(default)]
    text: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `seconds` of a constant loud signal, silent where `quiet` says so.
    fn audio(seconds: f64, quiet: impl Fn(f64) -> bool) -> Vec<u8> {
        let count = (seconds * f64::from(SPEECH_RATE)) as usize;
        (0..count)
            .flat_map(|i| {
                let at = i as f64 / f64::from(SPEECH_RATE);
                let sample: i16 = if quiet(at) { 0 } else { 1000 };
                sample.to_le_bytes()
            })
            .collect()
    }

    fn seconds(piece: &[u8]) -> f64 {
        piece.len() as f64 / BYTES_PER_SECOND as f64
    }

    #[test]
    fn parses_text() {
        let res: FluidResponse = serde_json::from_str(r#"{"text": "Hello."}"#).unwrap();
        assert_eq!(res.text, "Hello.");
        let res: FluidResponse = serde_json::from_str("{}").unwrap();
        assert_eq!(res.text, "");
    }

    #[test]
    fn short_audio_stays_whole() {
        let samples = audio(35.0, |_| false);
        assert_eq!(pieces(&samples), [samples.as_slice()]);
        assert_eq!(pieces(&[]), [&[] as &[u8]]);
    }

    #[test]
    fn cuts_long_audio_at_the_quietest_moment() {
        // A pause from 30.0 to 30.1 seconds, and none in the rest.
        let samples = audio(80.0, |at| (30.0..30.1).contains(&at));
        let pieces = pieces(&samples);

        // The first cut is in the middle of the pause. Without a pause, the
        // next is as early as it can be.
        let lengths: Vec<f64> = pieces.iter().map(|piece| seconds(piece)).collect();
        assert_eq!(lengths, [30.05, 25.05, 24.9]);
        assert_eq!(pieces.concat(), samples);
    }

    /// Needs ffmpeg and a running parakeet.cpp server:
    /// `FLUID_URL=... FLUID_TEST_AUDIO=clip.ogg cargo test -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn transcribes_with_a_running_server() {
        let path = env::var("FLUID_TEST_AUDIO").expect("FLUID_TEST_AUDIO not set");
        let audio = std::fs::read(path).unwrap();
        let wav = crate::media::to_wav(audio, SPEECH_RATE, 1800)
            .await
            .unwrap();
        let text = transcribe(wav.bytes).await.unwrap();
        println!("{text}");
        assert!(!text.trim().is_empty());
    }
}
