//! A test signal played to a Windows output device beside the stream (the
//! measurements' second output, for a comparison): generated on the device's
//! own render thread at its mix rate, as fast as the device takes it, so no
//! queue and no drift control. Left and right go to the first two channels
//! (a mono device gets their mean); the others stay silent.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use audio_capture::signal::Signal;
use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};
use win_sys::audio_policy::ComApartment;

use crate::render::RenderError;

/// The shared-mode buffer: 100 ms
const BUFFER_HNS: i64 = 1_000_000;
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// The thread's wait between checks of its stop flag
const WAIT_MS: u32 = 100;

#[derive(Debug, Default)]
struct Shared {
    stop: AtomicBool,
    ended: AtomicBool,
    end_error: OnceLock<String>,
}

/// Plays a signal until dropped
pub struct SignalPlayer {
    rate: u32,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl SignalPlayer {
    /// Opens the output device `device_id` (empty: the default one) in
    /// shared mode at its mix rate and plays `signal` there (the thread
    /// "signal-render", MMCSS "Audio")
    pub fn open(device_id: &str, signal: Signal) -> Result<SignalPlayer, RenderError> {
        let shared = Arc::new(Shared::default());
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let id = device_id.to_owned();
        let thread_shared = shared.clone();
        let thread = thread::Builder::new()
            .name("signal-render".into())
            .spawn(move || thread_main(&id, signal, ready_tx, thread_shared))
            .map_err(|e| RenderError::Thread(e.to_string()))?;
        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(rate)) => Ok(SignalPlayer { rate, shared, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                shared.stop.store(true, Ordering::Release);
                Err(RenderError::Timeout)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = thread.join();
                Err(RenderError::ThreadGone)
            }
        }
    }

    /// The device's rate, which the signal is generated at
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The device went away or failed: nothing more plays
    pub fn ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }

    pub fn end_error(&self) -> Option<&str> {
        self.shared.end_error.get().map(String::as_str)
    }
}

impl Drop for SignalPlayer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl std::fmt::Debug for SignalPlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignalPlayer").field("rate", &self.rate).field("ended", &self.ended()).finish()
    }
}

/// Little-endian f32 frames of `channels` from stereo frames: left and
/// right on the first two, a single channel their mean, the rest silent
pub(crate) fn spread(frames: &[[f32; 2]], channels: usize, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(frames.len() * channels * 4);
    for f in frames {
        for c in 0..channels {
            let v = match (channels, c) {
                (1, _) => (f[0] + f[1]) * 0.5,
                (_, 0) => f[0],
                (_, 1) => f[1],
                _ => 0.0,
            };
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

fn thread_main(
    device_id: &str,
    signal: Signal,
    ready: mpsc::SyncSender<Result<u32, RenderError>>,
    shared: Arc<Shared>,
) {
    let _com = match ComApartment::init_mta() {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(RenderError::Windows {
                context: "CoInitializeEx",
                hresult: e.code().0 as u32,
                message: e.message(),
            }));
            return;
        }
    };
    let result = (|| {
        let enumerator = DeviceEnumerator::new().map_err(|e| RenderError::from_wasapi("device enumerator", e))?;
        let device = if device_id.is_empty() {
            enumerator.get_default_device(&Direction::Render).map_err(|_| RenderError::NoDevice)?
        } else {
            enumerator.get_device(device_id).map_err(|_| RenderError::DeviceNotFound(device_id.to_owned()))?
        };
        if device.get_direction() != Direction::Render {
            return Err(RenderError::DeviceNotFound(device_id.to_owned()));
        }
        let name = device.get_friendlyname().unwrap_or_default();
        let mut client =
            device.get_iaudioclient().map_err(|e| RenderError::from_wasapi("activating the audio client", e))?;
        let mix = client.get_mixformat().map_err(|e| RenderError::from_wasapi("reading the mix format", e))?;
        let rate = mix.get_samplespersec();
        let channels = usize::from(mix.get_nchannels()).max(1);
        let wave = WaveFormat::new(32, 32, &SampleType::Float, rate as usize, channels, Some(mix.get_dwchannelmask()));
        let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: BUFFER_HNS };
        client
            .initialize_client(&wave, &Direction::Render, &mode)
            .map_err(|e| RenderError::from_wasapi("initializing the audio output", e))?;
        let event = client.set_get_eventhandle().map_err(|e| RenderError::from_wasapi("SetEventHandle", e))?;
        let render = client
            .get_audiorenderclient()
            .map_err(|e| RenderError::from_wasapi("GetService(IAudioRenderClient)", e))?;
        Ok((name, rate, channels, client, event, render))
    })();
    let (name, rate, channels, client, event, render) = match result {
        Ok(s) => s,
        Err(e) => {
            // (Not the device ID that DeviceNotFound holds)
            match &e {
                RenderError::DeviceNotFound(_) => tracing::warn!("measurements: second output: device not found"),
                e => tracing::warn!("measurements: second output: {e}"),
            }
            let _ = ready.send(Err(e));
            return;
        }
    };
    let mut generator = signal.generator(rate);
    let (mut frames, mut bytes) = (Vec::new(), Vec::new());
    let mut fill = |space: usize, render: &wasapi::AudioRenderClient| {
        frames.clear();
        frames.extend((0..space).map(|_| generator.next_frame()));
        spread(&frames, channels, &mut bytes);
        render
            .write_to_device(space, &bytes, None)
            .map_err(|e| RenderError::from_wasapi("writing to the audio output", e))
    };
    let start = client.get_available_space_in_frames().map(|n| n as usize).unwrap_or(0);
    if let Err(e) = fill(start, &render) {
        let _ = ready.send(Err(e));
        return;
    }
    if let Err(e) = client.start_stream() {
        let _ = ready.send(Err(RenderError::from_wasapi("starting the audio output", e)));
        return;
    }
    if ready.send(Ok(rate)).is_err() {
        return;
    }
    let _mmcss = win_sys::mmcss::MmcssGuard::register(win_sys::mmcss::MmcssTask::Audio).ok();
    tracing::info!("measurements: second output \u{201C}{name}\u{201D} plays {signal} at {rate} Hz, {channels} ch");
    let result = loop {
        if shared.stop.load(Ordering::Acquire) {
            break Ok(());
        }
        if event.wait_for_event(WAIT_MS).is_err() {
            continue;
        }
        let space = match client.get_available_space_in_frames() {
            Ok(n) => n as usize,
            Err(e) => break Err(RenderError::from_wasapi("GetCurrentPadding", e)),
        };
        if space > 0
            && let Err(e) = fill(space, &render)
        {
            break Err(e);
        }
    };
    let _ = client.stop_stream();
    match result {
        Ok(()) => tracing::info!("measurements: second output stopped"),
        Err(e) => {
            tracing::info!("measurements: second output ended: {e}");
            let _ = shared.end_error.set(e.to_string());
            shared.ended.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn left_and_right_go_to_the_first_two_channels() {
        let mut out = Vec::new();
        spread(&[[0.5, -0.25]], 4, &mut out);
        let v: Vec<f32> = out.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        assert_eq!(v, [0.5, -0.25, 0.0, 0.0]);
        spread(&[[0.5, -0.25]], 1, &mut out);
        assert_eq!(f32::from_le_bytes(out[..4].try_into().unwrap()), 0.125);
    }
}
