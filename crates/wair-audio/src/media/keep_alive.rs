//! The low-latency keep-alive (`LowLatencyKeepAlive.cs`): loops an inaudible 18.5 kHz, 1-LSB tone
//! on the default output so Windows keeps the Bluetooth audio stream open (no wake-up delay).
//! Active only while a session is attached and that pair's `low_latency` host setting is on.
//!
//! The rules are plain code fed by the app's events; Windows' `PlaySound` sits behind
//! [`TonePlayer`], so tests use a fake.

use std::sync::{Mutex, MutexGuard, OnceLock};

use wair_core::settings::HostSettings;

const SAMPLE_RATE: u32 = 44_100;
const TONE_HZ: u32 = 18_500;
const CHANNELS: u16 = 2;
/// One second: 18 500 whole cycles, so it loops seamlessly.
const DATA_LENGTH: usize = SAMPLE_RATE as usize * CHANNELS as usize * 2;
const HEADER_LENGTH: usize = 44;

/// Plays the keep-alive sound.
pub trait TonePlayer: Send {
    /// Starts looping `wave` (a whole RIFF WAVE file) asynchronously; false when Windows refused.
    fn play_loop(&mut self, wave: &'static [u8]) -> bool;
    /// Stops whatever this player plays.
    fn stop(&mut self);
}

struct Inner<P> {
    player: P,
    /// The attached pair, 0 = none.
    address: u64,
    /// That pair's `low_latency` host setting, as last fed.
    low_latency: bool,
    playing: bool,
}

/// Starts and stops the keep-alive tone. Feed it the attached pair and its host settings.
pub struct LowLatencyKeepAlive<P: TonePlayer> {
    inner: Mutex<Inner<P>>,
    failed: Box<dyn Fn() + Send + Sync>,
}

impl<P: TonePlayer> LowLatencyKeepAlive<P> {
    /// `failed` runs when Windows refused to play the sound, on the thread that fed the change;
    /// it must not block.
    pub fn new(player: P, failed: impl Fn() + Send + Sync + 'static) -> Self {
        Self { inner: Mutex::new(Inner { player, address: 0, low_latency: false, playing: false }), failed: Box::new(failed) }
    }

    /// A session attached; `settings` are that pair's host settings.
    pub fn attached(&self, address: u64, settings: &HostSettings) {
        let mut inner = self.lock();
        inner.address = address;
        inner.low_latency = settings.low_latency;
        self.apply(inner);
    }

    pub fn detached(&self, address: u64) {
        let mut inner = self.lock();
        if inner.address == address {
            inner.address = 0;
            self.apply(inner);
        }
    }

    /// A pair's host settings changed.
    pub fn host_settings_changed(&self, address: u64, settings: &HostSettings) {
        let mut inner = self.lock();
        if address == inner.address {
            inner.low_latency = settings.low_latency;
            self.apply(inner);
        }
    }

    /// The tone is looping.
    pub fn playing(&self) -> bool { self.lock().playing }

    fn lock(&self) -> MutexGuard<'_, Inner<P>> { self.inner.lock().unwrap_or_else(|e| e.into_inner()) }

    fn apply(&self, mut inner: MutexGuard<'_, Inner<P>>) {
        let wanted = inner.address != 0 && inner.low_latency;
        if wanted == inner.playing {
            return;
        }
        if !wanted {
            inner.player.stop();
            inner.playing = false;
            log::info!("keepalive: stopped");
            return;
        }
        let playing = inner.player.play_loop(wave());
        inner.playing = playing;
        let address = wair_core::mac::format(inner.address);
        drop(inner);
        if playing {
            log::info!("keepalive: started for {address}");
        } else {
            log::warn!("keepalive: PlaySound refused for {address}");
            (self.failed)();
        }
    }
}

/// The keep-alive sound: a 1 s, 44.1 kHz stereo 16-bit RIFF WAVE of the tone at 1 LSB, built
/// once and kept for the process (`PlaySound` reads it for as long as it loops).
pub fn wave() -> &'static [u8] {
    static WAVE: OnceLock<Vec<u8>> = OnceLock::new();
    WAVE.get_or_init(|| {
        let mut w = Vec::with_capacity(HEADER_LENGTH + DATA_LENGTH);
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&((HEADER_LENGTH - 8 + DATA_LENGTH) as u32).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes()); // PCM
        w.extend_from_slice(&CHANNELS.to_le_bytes());
        w.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        w.extend_from_slice(&(SAMPLE_RATE * u32::from(CHANNELS) * 2).to_le_bytes());
        w.extend_from_slice(&(CHANNELS * 2).to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&(DATA_LENGTH as u32).to_le_bytes());
        for n in 0..SAMPLE_RATE {
            let phase = 2.0 * std::f64::consts::PI * f64::from(TONE_HZ) * f64::from(n) / f64::from(SAMPLE_RATE);
            let value = phase.sin().round_ties_even() as i16;
            for _ in 0..CHANNELS {
                w.extend_from_slice(&value.to_le_bytes());
            }
        }
        w
    })
}

/// Windows' `PlaySound` (winmm), as the C# app plays it.
#[cfg(windows)]
#[derive(Default)]
pub struct PlaySound;

#[cfg(windows)]
impl TonePlayer for PlaySound {
    fn play_loop(&mut self, wave: &'static [u8]) -> bool {
        use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_LOOP, SND_MEMORY};
        // SAFETY: with SND_MEMORY the "name" is the whole file in memory; it is 'static, so it
        // outlives the asynchronous loop.
        unsafe { PlaySoundW(windows::core::PCWSTR(wave.as_ptr().cast()), None, SND_MEMORY | SND_LOOP | SND_ASYNC).as_bool() }
    }

    fn stop(&mut self) {
        use windows::Win32::Media::Audio::{PlaySoundW, SND_PURGE};
        // SAFETY: a null sound stops the playing one.
        unsafe {
            let _ = PlaySoundW(windows::core::PCWSTR::null(), None, SND_PURGE);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Default, Clone)]
    struct Calls(Arc<Mutex<Vec<&'static str>>>);

    struct FakePlayer {
        calls: Calls,
        accept: bool,
    }

    impl TonePlayer for FakePlayer {
        fn play_loop(&mut self, wave: &'static [u8]) -> bool {
            assert_eq!(wave.len(), HEADER_LENGTH + DATA_LENGTH);
            self.calls.0.lock().unwrap().push("play");
            self.accept
        }
        fn stop(&mut self) { self.calls.0.lock().unwrap().push("stop"); }
    }

    fn keep_alive(accept: bool) -> (LowLatencyKeepAlive<FakePlayer>, Calls, Arc<AtomicUsize>) {
        let calls = Calls::default();
        let failed = Arc::new(AtomicUsize::new(0));
        let f = failed.clone();
        let k = LowLatencyKeepAlive::new(FakePlayer { calls: calls.clone(), accept }, move || {
            f.fetch_add(1, Ordering::SeqCst);
        });
        (k, calls, failed)
    }

    fn host(low_latency: bool) -> HostSettings { HostSettings { low_latency, ..HostSettings::default() } }

    const A: u64 = 0x0011_2233_4455;
    const B: u64 = 0x0066_7788_99AA;

    #[test]
    fn plays_only_while_attached_with_low_latency_on() {
        let (k, calls, _) = keep_alive(true);
        k.attached(A, &host(false));
        assert!(!k.playing());
        k.host_settings_changed(A, &host(true));
        assert!(k.playing());
        // Same wish again: nothing new.
        k.host_settings_changed(A, &host(true));
        k.detached(A);
        assert!(!k.playing());
        assert_eq!(*calls.0.lock().unwrap(), ["play", "stop"]);
    }

    #[test]
    fn other_pairs_are_ignored() {
        let (k, calls, _) = keep_alive(true);
        k.attached(A, &host(true));
        k.host_settings_changed(B, &host(false));
        k.detached(B);
        assert!(k.playing());
        k.host_settings_changed(A, &host(false));
        assert!(!k.playing());
        assert_eq!(*calls.0.lock().unwrap(), ["play", "stop"]);
    }

    #[test]
    fn a_refusal_is_reported_and_retried_on_the_next_change() {
        let (k, calls, failed) = keep_alive(false);
        k.attached(A, &host(true));
        assert!(!k.playing());
        assert_eq!(failed.load(Ordering::SeqCst), 1);
        k.host_settings_changed(A, &host(true));
        assert_eq!(failed.load(Ordering::SeqCst), 2);
        assert_eq!(*calls.0.lock().unwrap(), ["play", "play"]);
    }

    #[test]
    fn the_wave_is_one_second_of_an_lsb_tone() {
        let w = wave();
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(w[4..8].try_into().unwrap()) as usize, w.len() - 8);
        assert_eq!(&w[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes([w[22], w[23]]), 2);
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 44_100);
        assert_eq!(&w[36..40], b"data");
        let samples: Vec<i16> = w[HEADER_LENGTH..].as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        assert_eq!(samples.len(), 2 * 44_100);
        assert!(samples.iter().all(|s| (-1..=1).contains(s)));
        assert!(samples.as_chunks::<2>().0.iter().all(|f| f[0] == f[1]));
        assert_eq!(samples[0], 0);
        assert!(samples.contains(&1) && samples.contains(&-1));
    }
}
