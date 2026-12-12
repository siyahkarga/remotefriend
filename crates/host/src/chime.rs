//! Soft sounds for connections: someone connected, a connection ended, someone asks to connect.
//! Only the desktop app plays them (a host started from a terminal stays quiet), the same sound
//! at most once in 1.5 s (several sessions ending together), and none when they are turned off
//! in Settings or with RF_NO_SOUNDS=1 (tests).

use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chime {
    /// A session started: two notes going up.
    Connected,
    /// A session ended: two notes going down.
    Disconnected,
    /// Someone asks to connect: a soft two-note bell.
    Request,
}

/// Sounds are on (Settings) and this is the desktop app.
pub fn enabled() -> bool {
    std::env::var("RF_NO_SOUNDS").map(|v| v != "1").unwrap_or(true)
        && crate::status::ui_prompts()
        && !remote_friend_common::identity::load_host_settings().sounds_off
}

/// The Settings switch: sounds are not turned off.
pub fn turned_on() -> bool {
    !remote_friend_common::identity::load_host_settings().sounds_off
}

pub fn set_enabled(on: bool) {
    let mut s = remote_friend_common::identity::load_host_settings();
    s.sounds_off = !on;
    remote_friend_common::identity::save_host_settings(&s);
}

/// Plays a sound in the background (nothing happens without a sound output).
pub fn play(kind: Chime) {
    if !enabled() {
        return;
    }
    play_anyway(kind);
}

/// Plays a sound even when sounds are off (the Settings preview).
pub fn play_anyway(kind: Chime) {
    static LAST: Mutex<Vec<(Chime, Instant)>> = Mutex::new(Vec::new());
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.iter().any(|(k, t)| *k == kind && t.elapsed() < Duration::from_millis(1500)) {
            return;
        }
        last.retain(|(k, _)| *k != kind);
        last.push((kind, Instant::now()));
    }
    let _ = std::thread::Builder::new().name("rf-chime".into()).spawn(move || {
        if let Err(e) = output(kind) {
            tracing::debug!("sound {kind:?} not played: {e}");
        }
    });
}

/// (frequency in Hz, start in seconds) of each note, and how fast the notes fade.
fn notes(kind: Chime) -> (&'static [(f32, f32)], f32) {
    match kind {
        // E5 then B5.
        Chime::Connected => (&[(659.25, 0.0), (987.77, 0.11)], 0.16),
        // G5 then C5.
        Chime::Disconnected => (&[(783.99, 0.0), (523.25, 0.12)], 0.16),
        // A5 then D6, ringing longer like a small bell.
        Chime::Request => (&[(880.0, 0.0), (1174.66, 0.17)], 0.32),
    }
}

/// The sound as mono samples at `rate`: soft sine notes (a little of the next two harmonics
/// for warmth), 8 ms fade-in, exponential fade-out, quiet (peak about 0.2).
pub(crate) fn render(kind: Chime, rate: u32) -> Vec<f32> {
    let (notes, tau) = notes(kind);
    let rate = rate.max(8000) as f32;
    let length = notes.iter().map(|(_, t)| *t).fold(0.0, f32::max) + tau * 6.0;
    let n = (length * rate) as usize;
    let mut out = vec![0.0f32; n];
    for &(freq, start) in notes {
        let first = (start * rate) as usize;
        for (i, sample) in out.iter_mut().enumerate().skip(first) {
            let t = (i - first) as f32 / rate;
            let attack = (t / 0.008).min(1.0);
            let env = attack * (-t / tau).exp();
            let phase = std::f32::consts::TAU * freq * t;
            *sample += 0.13 * env * (phase.sin() + 0.25 * (2.0 * phase).sin() + 0.08 * (3.0 * phase).sin());
        }
    }
    // The last 20 ms fade to silence (no click at the end).
    let tail = ((0.02 * rate) as usize).min(n);
    for k in 0..tail {
        out[n - 1 - k] *= k as f32 / tail as f32;
    }
    out
}

fn output(kind: Chime) -> anyhow::Result<()> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let device = cpal::default_host().default_output_device().ok_or_else(|| anyhow::anyhow!("no sound output"))?;
    let config = device.default_output_config()?;
    let channels = config.channels().max(1) as usize;
    let samples = render(kind, config.sample_rate());
    let duration = Duration::from_secs_f32(samples.len() as f32 / config.sample_rate().max(1) as f32);
    let mut pos = 0usize;
    let mut next = move || {
        let s = samples.get(pos).copied().unwrap_or(0.0);
        pos += 1;
        s
    };
    let on_error = |e: cpal::Error| tracing::debug!("sound output error: {e}");
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_output_stream(
            config.config(),
            move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
                for frame in out.chunks_mut(channels) {
                    frame.fill(next());
                }
            },
            on_error,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_output_stream(
            config.config(),
            move |out: &mut [i16], _: &cpal::OutputCallbackInfo| {
                for frame in out.chunks_mut(channels) {
                    frame.fill((next().clamp(-1.0, 1.0) * 32767.0) as i16);
                }
            },
            on_error,
            None,
        )?,
        other => anyhow::bail!("unsupported output format {other:?}"),
    };
    stream.play()?;
    std::thread::sleep(duration + Duration::from_millis(250));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sounds_are_short_quiet_and_end_in_silence() {
        for kind in [Chime::Connected, Chime::Disconnected, Chime::Request] {
            let s = render(kind, 48_000);
            let secs = s.len() as f32 / 48_000.0;
            assert!((0.5..2.5).contains(&secs), "{kind:?}: {secs} s");
            let peak = s.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            assert!((0.05..0.3).contains(&peak), "{kind:?}: peak {peak}");
            assert!(s.last().unwrap().abs() < 1e-4, "{kind:?} ends with a click");
            assert!(s[0].abs() < 0.01, "{kind:?} starts with a click");
        }
    }
}
