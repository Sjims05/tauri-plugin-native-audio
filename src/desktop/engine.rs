//! Gapless playback on desktop.
//!
//! A feeder thread decodes the tracks in play order into a ring buffer, opening the next track (asked
//! from the queue, see NextTrack) while the current one is still playing, so the next track's first
//! sample follows the previous track's last one with nothing in between. One output stream (cpal)
//! plays the buffer for as long as something plays.
//! Pausing outputs silence, so resuming has no startup delay. The stream itself is only open while
//! it's wanted (open_output / release_output: the player lets go of it a few seconds after playback
//! stops, and opens it again on play): an open stream, even a silent one, is an app that's playing to
//! the system (its mixer, a headset that would go to sleep, the computer's own sleep), and wakes a
//! thread a hundred times a second. Closed, the buffer keeps what was decoded, so playing goes on at
//! once.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use rtrb::{Consumer, Producer, RingBuffer};

use super::pipeline::{NextTrack, Pipeline, Step, Track};

/// Seconds of audio the feeder keeps ready ahead of the output.
const BUFFER_SECONDS: f32 = 2.0;
/// How long the feeder waits for room when the buffer is full (well inside BUFFER_SECONDS).
const FULL_WAIT: Duration = Duration::from_millis(40);

/// Where playback is.
#[derive(Debug, Clone)]
pub struct Status {
    /// The playing track's key, None when nothing is loaded.
    pub key: Option<u64>,
    /// The track already prepared to follow it (decoding moves on a couple of seconds early), if any.
    pub upcoming: Option<u64>,
    /// Decoding reached the end: nothing follows what's prepared.
    pub end_prepared: bool,
    /// A start() / stop() isn't done yet (the track is being opened).
    pub loading: bool,
    /// Counts the plays: each track start (a new track, the same one again with repeat one, or
    /// after start()) has its own number. None while nothing plays.
    pub play: Option<u64>,
    /// How many start() / stop() calls there were: a new `play` without one is the queue moving on
    /// by itself (the previous track played to the end).
    pub requests: u64,
    pub position_secs: f64,
    pub duration_secs: Option<f64>,
    pub playing: bool,
    /// The last track finished and nothing follows.
    pub ended: bool,
    /// Output frames that had to be filled with silence because nothing was decoded yet (a gap).
    pub underrun_frames: u64,
    pub error: Option<String>,
}

enum Command {
    /// `id`: confirmed in Shared::done once the track is open (or nothing could be played).
    Start { track: Track, position: f64, id: u64 },
    Stop { id: u64 },
    /// Playing again: the buffer drains from now on (the feeder waits for a command while nothing plays).
    Wake,
    Shutdown,
}

/// For the output thread, which owns the stream.
enum Output {
    /// Open the stream (when it isn't): something plays.
    Open,
    /// Let go of it: nothing plays.
    Close,
    Quit,
}

/// A track start in the output stream: from output frame `start_frame` on, `track` plays,
/// beginning `offset_secs` into it.
#[derive(Clone)]
struct Marker {
    /// Numbers the plays (see Status::play).
    play: u64,
    start_frame: u64,
    track: Track,
    offset_secs: f64,
    duration_secs: Option<f64>,
}

struct Shared {
    playing: AtomicBool,
    volume_bits: AtomicU32,
    /// Output frames played (popped from the buffer) so far.
    frames_played: AtomicU64,
    underrun_frames: AtomicU64,
    /// Decoding reached the end (nothing follows) ...
    end_prepared: AtomicBool,
    /// ... and its audio is all in the buffer ...
    ended: AtomicBool,
    /// ... and this is the output frame where it stops.
    end_frame: AtomicU64,
    /// Bumped to make the output drop everything buffered (seek, skip); acknowledged in flush_ack.
    flush_gen: AtomicU64,
    flush_ack: AtomicU64,
    markers: Mutex<VecDeque<Marker>>,
    error: Mutex<Option<String>>,
    /// The last start() / stop() asked for, and the last one done.
    requested: AtomicU64,
    done: AtomicU64,
    /// The output stream stopped working (device unplugged or disabled, the system default changed):
    /// it needs reopening.
    device_lost: AtomicBool,
    /// Pause once the current track is over (the end-of-track sleep timer) ...
    pause_after_current: AtomicBool,
    /// ... at this output frame, where the next track starts (u64::MAX: not known yet / none) ...
    pause_at_frame: AtomicU64,
    /// ... and it did.
    paused_after_current: AtomicBool,
    /// The output stream is open (see open_output).
    output_open: AtomicBool,
}

pub struct Engine {
    shared: Arc<Shared>,
    commands: Sender<Command>,
    pub sample_rate: u32,
    pub channels: usize,
    /// The chosen output device's id (see output_devices), or None when following the system default.
    pub device_id: Option<String>,
    output_thread: Option<thread::JoinHandle<()>>,
    feeder_thread: Option<thread::JoinHandle<()>>,
    output: Sender<Output>,
    /// Tests: the output, pulled by hand instead of by an audio device.
    #[cfg(test)]
    manual: Option<Arc<Mutex<Renderer>>>,
}

/// The renderer, also after a panic while it was held (it has no state a panic could leave half-done).
fn locked(renderer: &Mutex<Renderer>) -> MutexGuard<'_, Renderer> {
    renderer.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Engine {
    /// For the output device with id `device` (from output_devices), or the system default when None or
    /// not there: its rate and channels are read now, its stream opens when something plays
    /// (open_output). `next_track` tells what follows each track.
    pub fn new(next_track: NextTrack, device: Option<&str>) -> Result<Self, String> {
        let shared = new_shared();

        // One thread owns the output: it finds the device, opens the stream and keeps it (cpal streams can't move
        // between threads on every platform). The device is found there too, not here: on Windows it's a COM object,
        // and one made on the caller's thread (the app's main thread, for a command) may have to be called back on
        // that thread, which is waiting here for the output to be ready: the app would hang.
        let wanted = device.map(str::to_string);
        let (output, output_rx) = mpsc::channel::<Output>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<Opened, String>>();
        let output_shared = shared.clone();
        let output_thread = thread::Builder::new()
            .name("native-audio-output".into())
            .spawn(move || run_output(wanted.as_deref(), output_shared, ready_tx, output_rx))
            .map_err(|e| e.to_string())?;
        let Opened { device_id, sample_rate, channels, producer, renderer } =
            ready_rx.recv().map_err(|_| "audio output thread stopped".to_string())??;

        let (commands, feeder_thread) = start_feeder(producer, renderer, shared.clone(), sample_rate, channels, next_track)?;

        Ok(Self {
            shared,
            commands,
            sample_rate,
            channels,
            device_id,
            output_thread: Some(output_thread),
            feeder_thread: Some(feeder_thread),
            output,
            #[cfg(test)]
            manual: None,
        })
    }

    /// Tests: an engine without an audio device, whose output is pulled with `pull`.
    #[cfg(test)]
    pub fn new_manual(next_track: NextTrack, sample_rate: u32, channels: usize) -> Result<Self, String> {
        let shared = new_shared();
        let capacity = (sample_rate as f32 * BUFFER_SECONDS) as usize * channels;
        let (producer, consumer) = RingBuffer::<f32>::new(capacity);
        let renderer = Arc::new(Mutex::new(Renderer::new(consumer, shared.clone(), channels)));
        // No stream to open: only whether one would be.
        let (output, output_rx) = mpsc::channel::<Output>();
        let output_shared = shared.clone();
        let output_thread = thread::spawn(move || {
            for command in output_rx {
                match command {
                    Output::Open => output_shared.output_open.store(true, Ordering::SeqCst),
                    Output::Close => output_shared.output_open.store(false, Ordering::SeqCst),
                    Output::Quit => return,
                }
            }
        });
        let (commands, feeder_thread) = start_feeder(producer, renderer.clone(), shared.clone(), sample_rate, channels, next_track)?;
        Ok(Self {
            shared,
            commands,
            sample_rate,
            channels,
            device_id: None,
            output_thread: Some(output_thread),
            feeder_thread: Some(feeder_thread),
            output,
            manual: Some(renderer),
        })
    }

    /// Tests: the next `frames` of output, waiting (up to a few seconds) until they're decoded or
    /// nothing more comes. Paused: silence, and the position doesn't move, like a real output.
    #[cfg(test)]
    pub fn pull(&self, frames: usize) -> Vec<f32> {
        let renderer = self.manual.as_ref().expect("a manual engine");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let ready = {
                let renderer = locked(renderer);
                renderer.consumer.slots() >= frames * self.channels
                    || self.shared.end_prepared.load(Ordering::SeqCst)
                    || !self.shared.playing.load(Ordering::SeqCst)
            };
            if ready || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        let mut out = vec![0.0f32; frames * self.channels];
        locked(renderer).render(&mut out);
        out
    }

    /// Plays `track` from `position` seconds on (once playing: play() / pause() don't change),
    /// dropping whatever was prepared.
    pub fn start(&self, track: Track, position: f64) {
        let id = self.shared.requested.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.commands.send(Command::Start { track, position, id });
        // Playing (another track picked while one plays, or after the queue had ended): heard at once.
        if self.shared.playing.load(Ordering::SeqCst) {
            self.open_output();
        }
    }

    /// Opens the output stream, if it isn't open: something plays. Asked of the output thread, which
    /// does it in a moment (the buffer holds what's decoded meanwhile). If it can't be opened (the
    /// device is gone, or has another format by now), `device_lost` says so: open a new Engine.
    pub fn open_output(&self) {
        let _ = self.output.send(Output::Open);
    }

    /// Lets go of the output stream: nothing plays (see the top of this file). What's decoded stays
    /// buffered; a seek or another track meanwhile works as ever.
    pub fn release_output(&self) {
        let _ = self.output.send(Output::Close);
    }

    pub fn output_open(&self) -> bool {
        self.shared.output_open.load(Ordering::SeqCst)
    }

    /// Whether the output is wanted now: playing, and not at the end of everything.
    pub fn wants_output(&self) -> bool {
        let shared = &self.shared;
        let ended = shared.ended.load(Ordering::SeqCst) && shared.frames_played.load(Ordering::SeqCst) >= shared.end_frame.load(Ordering::SeqCst);
        shared.playing.load(Ordering::SeqCst) && !ended
    }

    /// Drops everything: nothing loaded.
    pub fn stop(&self) {
        let id = self.shared.requested.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.commands.send(Command::Stop { id });
    }

    /// Waits for the engine to finish the start() / stop() calls made so far, without holding on
    /// to the engine (so the caller can let go of its locks while waiting).
    pub fn waiter(&self) -> Waiter {
        Waiter(self.shared.clone())
    }

    /// Seconds into the current track.
    pub fn seek(&self, position: f64) {
        if let Some(track) = self.current_track() {
            self.start(track, position);
        }
    }

    /// The output device stopped working: open a new Engine.
    /// Pause exactly where the current track ends (the next one is then ready at its start), or not.
    pub fn pause_after_current(&self, on: bool) {
        // Under the markers lock, like the feeder adding a track start: one of the two always sees
        // the other's change.
        let markers = self.shared.markers.lock().unwrap();
        self.shared.pause_after_current.store(on, Ordering::SeqCst);
        let at = if on {
            // The next track may be prepared already.
            let played = self.shared.frames_played.load(Ordering::SeqCst);
            markers.iter().find(|m| m.start_frame > played).map_or(u64::MAX, |m| m.start_frame)
        } else {
            u64::MAX
        };
        self.shared.pause_at_frame.store(at, Ordering::SeqCst);
    }

    /// Playback paused at the end of a track (pause_after_current) since the last call.
    pub fn take_paused_after_current(&self) -> bool {
        self.shared.paused_after_current.swap(false, Ordering::SeqCst)
    }

    pub fn device_lost(&self) -> bool {
        self.shared.device_lost.load(Ordering::SeqCst)
    }

    /// The playing track.
    pub fn current_track(&self) -> Option<Track> {
        let played = self.shared.frames_played.load(Ordering::SeqCst);
        let markers = self.shared.markers.lock().unwrap();
        markers.iter().take_while(|m| m.start_frame <= played).last().map(|m| m.track.clone())
    }

    pub fn play(&self) {
        self.shared.playing.store(true, Ordering::SeqCst);
        self.open_output();
        // The feeder waits while nothing plays: the buffer drains again.
        let _ = self.commands.send(Command::Wake);
    }

    pub fn pause(&self) {
        self.shared.playing.store(false, Ordering::SeqCst);
    }

    /// 0.0 to 1.0.
    pub fn set_volume(&self, volume: f32) {
        self.shared.volume_bits.store(volume.clamp(0.0, 1.0).to_bits(), Ordering::SeqCst);
    }

    pub fn status(&self) -> Status {
        let played = self.shared.frames_played.load(Ordering::SeqCst);
        let mut markers = self.shared.markers.lock().unwrap();
        // Markers of tracks that finished playing aren't needed anymore.
        while markers.len() > 1 && markers[1].start_frame <= played {
            markers.pop_front();
        }
        let current = markers.front().filter(|m| m.start_frame <= played).cloned();
        let upcoming = markers.iter().find(|m| m.start_frame > played).map(|m| m.track.key);
        let ended = self.shared.ended.load(Ordering::SeqCst) && played >= self.shared.end_frame.load(Ordering::SeqCst);
        Status {
            key: current.as_ref().map(|m| m.track.key),
            upcoming,
            end_prepared: self.shared.end_prepared.load(Ordering::SeqCst),
            loading: self.shared.done.load(Ordering::SeqCst) < self.shared.requested.load(Ordering::SeqCst),
            play: current.as_ref().map(|m| m.play),
            requests: self.shared.requested.load(Ordering::SeqCst),
            position_secs: current
                .as_ref()
                .map_or(0.0, |m| m.offset_secs + (played - m.start_frame) as f64 / self.sample_rate as f64),
            duration_secs: current.and_then(|m| m.duration_secs),
            playing: self.shared.playing.load(Ordering::SeqCst),
            ended,
            underrun_frames: self.shared.underrun_frames.load(Ordering::SeqCst),
            error: self.shared.error.lock().unwrap().clone(),
        }
    }
}

pub struct Waiter(Arc<Shared>);

impl Waiter {
    /// Returns whether the engine caught up within `timeout`.
    pub fn wait(&self, timeout: Duration) -> bool {
        let target = self.0.requested.load(Ordering::SeqCst);
        let deadline = Instant::now() + timeout;
        while self.0.done.load(Ordering::SeqCst) < target {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
    }
}

/// An output device: `id` is stable across runs (for setOutputDevice), `name` is for people.
pub struct OutputDevice {
    pub id: String,
    pub name: String,
}

/// The output devices, and the system default's id.
pub fn output_devices() -> (Vec<OutputDevice>, Option<String>) {
    let host = cpal::default_host();
    let devices = host
        .output_devices()
        .map(|devices| {
            devices
                .filter_map(|d| Some(OutputDevice { id: d.id().ok()?.to_string(), name: d.to_string() }))
                .collect()
        })
        .unwrap_or_default();
    (devices, default_output_device().map(|d| d.id))
}

/// The device that's the system default right now.
pub fn default_output_device() -> Option<OutputDevice> {
    let device = cpal::default_host().default_output_device()?;
    Some(OutputDevice { id: device.id().ok()?.to_string(), name: device.to_string() })
}

/// What the output thread found: the device (its id, or None for the system default), its own rate and channels
/// (tracks are converted to them), the buffer's end that the feeder fills, and what plays the other end.
struct Opened {
    device_id: Option<String>,
    sample_rate: u32,
    channels: usize,
    producer: Producer<f32>,
    renderer: Arc<Mutex<Renderer>>,
}

/// The output thread: finds the device and says what it found (`ready`), then opens and closes its stream as told.
fn run_output(wanted: Option<&str>, shared: Arc<Shared>, ready: Sender<Result<Opened, String>>, commands: Receiver<Output>) {
    let found = (|| {
        let host = cpal::default_host();
        let (device_id, device) = pick_device(&host, wanted)?;
        let supported = device.default_output_config().map_err(|e| e.to_string())?;
        let sample_rate = supported.sample_rate();
        let channels = supported.channels() as usize;
        let capacity = (sample_rate as f32 * BUFFER_SECONDS) as usize * channels;
        let (producer, consumer) = RingBuffer::<f32>::new(capacity);
        let renderer = Arc::new(Mutex::new(Renderer::new(consumer, shared.clone(), channels)));
        Ok::<_, String>((device_id, sample_rate, channels, producer, renderer))
    })();
    let (device_id, sample_rate, channels, renderer) = match found {
        Ok((device_id, sample_rate, channels, producer, renderer)) => {
            let opened = Opened { device_id: device_id.clone(), sample_rate, channels, producer, renderer: renderer.clone() };
            if ready.send(Ok(opened)).is_err() {
                return;
            }
            (device_id, sample_rate, channels, renderer)
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let mut stream: Option<cpal::Stream> = None;
    for command in commands {
        match command {
            Output::Open if stream.is_none() => match open_stream(wanted, &device_id, sample_rate, channels, renderer.clone(), shared.clone()) {
                Ok(opened) => {
                    stream = Some(opened);
                    shared.output_open.store(true, Ordering::SeqCst);
                }
                // The device went, or isn't what it was: a new Engine finds what's there now.
                Err(e) => {
                    eprintln!("native-audio output: can't open: {e}");
                    shared.device_lost.store(true, Ordering::SeqCst);
                }
            },
            Output::Open => {}
            Output::Close => {
                stream = None;
                shared.output_open.store(false, Ordering::SeqCst);
            }
            Output::Quit => break,
        }
    }
}

/// The device to play on: `wanted` (its id), else the system default, with its id (None: the default).
fn pick_device(host: &cpal::Host, wanted: Option<&str>) -> Result<(Option<String>, cpal::Device), String> {
    match wanted.and_then(|id| find_device(host, id).map(|d| (id.to_string(), d))) {
        Some((id, device)) => Ok((Some(id), device)),
        // The system default itself (on Windows its virtual endpoint), not the device that's
        // the default right now: so per-app routing (Windows settings, SteelSeries Sonar, ...)
        // applies, and a change of default is reported (device_lost) to reopen on the new one.
        None => Ok((None, host.default_output_device().ok_or("no audio output device")?)),
    }
}

/// On the output thread: opens the device's stream and starts it. The device as the engine found it (`device_id`),
/// with the rate and channels the buffer's audio was converted to; anything else by now is an error.
fn open_stream(
    wanted: Option<&str>,
    device_id: &Option<String>,
    sample_rate: u32,
    channels: usize,
    renderer: Arc<Mutex<Renderer>>,
    shared: Arc<Shared>,
) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let (id, device) = pick_device(&host, wanted)?;
    if &id != device_id {
        return Err("the chosen output device isn't there".into());
    }
    let supported = device.default_output_config().map_err(|e| e.to_string())?;
    if supported.sample_rate() != sample_rate || supported.channels() as usize != channels {
        return Err("the output device's format changed".into());
    }
    let stream = build_stream(&device, supported, renderer, shared)?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn find_device(host: &cpal::Host, id: &str) -> Option<cpal::Device> {
    host.output_devices().ok()?.find(|d| d.id().is_ok_and(|d| d.to_string() == id))
}

fn new_shared() -> Arc<Shared> {
    Arc::new(Shared {
        playing: AtomicBool::new(false),
        volume_bits: AtomicU32::new(1.0f32.to_bits()),
        frames_played: AtomicU64::new(0),
        underrun_frames: AtomicU64::new(0),
        end_prepared: AtomicBool::new(true),
        ended: AtomicBool::new(true),
        end_frame: AtomicU64::new(0),
        flush_gen: AtomicU64::new(0),
        flush_ack: AtomicU64::new(0),
        markers: Mutex::new(VecDeque::new()),
        error: Mutex::new(None),
        requested: AtomicU64::new(0),
        done: AtomicU64::new(0),
        device_lost: AtomicBool::new(false),
        pause_after_current: AtomicBool::new(false),
        pause_at_frame: AtomicU64::new(u64::MAX),
        paused_after_current: AtomicBool::new(false),
        output_open: AtomicBool::new(false),
    })
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        let _ = self.output.send(Output::Quit);
        if let Some(t) = self.feeder_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.output_thread.take() {
            let _ = t.join();
        }
    }
}

fn build_stream(
    device: &cpal::Device,
    supported: cpal::SupportedStreamConfig,
    renderer: Arc<Mutex<Renderer>>,
    shared: Arc<Shared>,
) -> Result<cpal::Stream, String> {
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    match format {
        cpal::SampleFormat::F32 => output_stream::<f32>(device, &config, renderer, shared),
        cpal::SampleFormat::I16 => output_stream::<i16>(device, &config, renderer, shared),
        cpal::SampleFormat::U16 => output_stream::<u16>(device, &config, renderer, shared),
        cpal::SampleFormat::I32 => output_stream::<i32>(device, &config, renderer, shared),
        other => Err(format!("unsupported output sample format {other:?}")),
    }
}

fn output_stream<T: SizedSample + FromSample<f32> + Send + 'static>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    renderer: Arc<Mutex<Renderer>>,
    shared: Arc<Shared>,
) -> Result<cpal::Stream, String> {
    let error_shared = shared;
    device
        .build_output_stream(
            *config,
            // Only the feeder ever takes the renderer besides (to drop the buffer on a seek: a moment).
            move |data: &mut [T], _| locked(&renderer).render(data),
            move |e: cpal::Error| match e.kind() {
                // A glitch, or the system moved the stream itself: it keeps playing.
                cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged => {}
                _ => {
                    eprintln!("native-audio output: {e}");
                    error_shared.device_lost.store(true, Ordering::SeqCst);
                }
            },
            None,
        )
        .map_err(|e| e.to_string())
}

/// What the output does with each buffer it has to fill: the buffered audio at the volume, silence
/// while paused, stopping exactly at the end-of-track sleep timer's frame, and dropping what's
/// buffered when a seek or skip asks for it.
struct Renderer {
    consumer: Consumer<f32>,
    shared: Arc<Shared>,
    channels: usize,
    seen_flush: u64,
}

impl Renderer {
    fn new(consumer: Consumer<f32>, shared: Arc<Shared>, channels: usize) -> Self {
        Self { consumer, shared, channels, seen_flush: 0 }
    }

    /// Seek / skip: drop what's buffered for the old position.
    fn drop_flushed(&mut self) {
        let flush = self.shared.flush_gen.load(Ordering::SeqCst);
        if flush != self.seen_flush {
            let available = self.consumer.slots();
            if let Ok(chunk) = self.consumer.read_chunk(available) {
                chunk.commit_all();
            }
            self.seen_flush = flush;
            self.shared.flush_ack.store(flush, Ordering::SeqCst);
        }
    }

    fn render<T: Sample + FromSample<f32>>(&mut self, data: &mut [T]) {
        let shared = self.shared.clone();
        let silence = T::from_sample(0.0f32);
        self.drop_flushed();
        if !shared.playing.load(Ordering::SeqCst) {
            data.fill(silence);
            return;
        }
        let volume = f32::from_bits(shared.volume_bits.load(Ordering::SeqCst));
        // The end-of-track sleep timer: stop right where the next track starts.
        let pause_at = shared.pause_at_frame.load(Ordering::SeqCst);
        let until_pause = pause_at.saturating_sub(shared.frames_played.load(Ordering::SeqCst));
        let mut played = 0u64;
        let mut missing = 0u64;
        for frame in data.chunks_mut(self.channels) {
            if played >= until_pause {
                frame.fill(silence);
            } else if self.consumer.slots() >= self.channels {
                for sample in frame.iter_mut() {
                    *sample = T::from_sample(self.consumer.pop().unwrap_or(0.0) * volume);
                }
                played += 1;
            } else {
                frame.fill(silence);
                missing += 1;
            }
        }
        shared.frames_played.fetch_add(played, Ordering::SeqCst);
        if played >= until_pause {
            shared.playing.store(false, Ordering::SeqCst);
            shared.pause_at_frame.store(u64::MAX, Ordering::SeqCst);
            shared.pause_after_current.store(false, Ordering::SeqCst);
            shared.paused_after_current.store(true, Ordering::SeqCst);
        }
        if missing > 0 && !shared.ended.load(Ordering::SeqCst) {
            shared.underrun_frames.fetch_add(missing, Ordering::SeqCst);
        }
    }
}

fn start_feeder(
    producer: Producer<f32>,
    renderer: Arc<Mutex<Renderer>>,
    shared: Arc<Shared>,
    sample_rate: u32,
    channels: usize,
    next_track: NextTrack,
) -> Result<(Sender<Command>, thread::JoinHandle<()>), String> {
    let (commands, command_rx) = mpsc::channel();
    let feeder = thread::Builder::new()
        .name("native-audio-feeder".into())
        .spawn(move || Feeder::new(producer, renderer, shared, sample_rate, channels, next_track).run(command_rx))
        .map_err(|e| e.to_string())?;
    Ok((commands, feeder))
}

/// Moves the pipeline's output into the ring buffer.
struct Feeder {
    producer: Producer<f32>,
    /// What plays the buffer's other end: for dropping what's buffered (reset).
    renderer: Arc<Mutex<Renderer>>,
    shared: Arc<Shared>,
    sample_rate: u32,
    channels: usize,
    next_track: NextTrack,
    pipeline: Option<Pipeline>,
    /// Converted samples that didn't fit in the ring buffer yet.
    pending: VecDeque<f32>,
    /// Output frames written to the ring buffer so far (same clock as Shared::frames_played).
    frames_written: u64,
    /// The start() being opened, confirmed at its first track start (or end).
    starting: Option<u64>,
    /// Decoding ended: "ended" once the rest of the audio is in the buffer.
    draining_end: bool,
    plays: u64,
}

impl Feeder {
    fn new(producer: Producer<f32>, renderer: Arc<Mutex<Renderer>>, shared: Arc<Shared>, sample_rate: u32, channels: usize, next_track: NextTrack) -> Self {
        Self {
            producer,
            renderer,
            shared,
            sample_rate,
            channels,
            next_track,
            pipeline: None,
            pending: VecDeque::new(),
            frames_written: 0,
            starting: None,
            draining_end: false,
            plays: 0,
        }
    }

    fn run(mut self, commands: Receiver<Command>) {
        // A command that came while waiting for room in the buffer: handled first.
        let mut waiting: Option<Command> = None;
        loop {
            // Idle (nothing to decode): wait for a command, however long. Busy: just check for one.
            let idle = self.pipeline.is_none() && self.pending.is_empty() && !self.draining_end;
            let command = if let Some(command) = waiting.take() {
                Some(command)
            } else if idle {
                match commands.recv() {
                    Ok(c) => Some(c),
                    Err(_) => return,
                }
            } else {
                commands.try_recv().ok()
            };
            match command {
                Some(Command::Shutdown) => return,
                Some(Command::Wake) => {}
                Some(Command::Start { track, position, id }) => {
                    self.reset();
                    self.starting = Some(id);
                    self.pipeline = Some(Pipeline::new(
                        track,
                        position,
                        self.next_track.clone(),
                        self.sample_rate,
                        self.channels,
                        self.frames_written,
                    ));
                }
                Some(Command::Stop { id }) => {
                    self.reset();
                    self.shared.end_prepared.store(true, Ordering::SeqCst);
                    self.shared.end_frame.store(self.frames_written, Ordering::SeqCst);
                    self.shared.ended.store(true, Ordering::SeqCst);
                    self.shared.done.store(id, Ordering::SeqCst);
                }
                None => {}
            }
            // Nothing written (the buffer is full: it holds BUFFER_SECONDS): wait a while for room, or for a command (a
            // skip or a seek goes on at once). Not every 5 ms: that woke this thread 200 times a second while playing.
            // Nothing playing, there'll be no room until something does (play() wakes this): wait for a command, not
            // 25 times a second for as long as the app is open.
            if !self.fill() {
                if self.shared.playing.load(Ordering::SeqCst) {
                    match commands.recv_timeout(FULL_WAIT) {
                        Ok(command) => waiting = Some(command),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                } else {
                    match commands.recv() {
                        Ok(command) => waiting = Some(command),
                        Err(_) => return,
                    }
                }
            }
        }
    }

    /// Drops everything prepared and queued for output.
    fn reset(&mut self) {
        let flush = self.shared.flush_gen.fetch_add(1, Ordering::SeqCst) + 1;
        // The old audio is dropped, so the frame clocks line up: from here, between two of the output's buffers (it
        // would do it at its next one, but with the stream closed there is none), or by the output if it gets there
        // first.
        let deadline = Instant::now() + Duration::from_millis(500);
        while self.shared.flush_ack.load(Ordering::SeqCst) != flush && Instant::now() < deadline {
            match self.renderer.try_lock() {
                Ok(mut renderer) => renderer.drop_flushed(),
                Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner().drop_flushed(),
                Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(1)),
            }
        }
        self.pending.clear();
        self.frames_written = self.shared.frames_played.load(Ordering::SeqCst);
        self.shared.markers.lock().unwrap().clear();
        self.shared.end_prepared.store(false, Ordering::SeqCst);
        self.shared.ended.store(false, Ordering::SeqCst);
        *self.shared.error.lock().unwrap() = None;
        self.pipeline = None;
        self.starting = None;
        self.shared.pause_at_frame.store(u64::MAX, Ordering::SeqCst);
        self.draining_end = false;
    }

    /// The start() being opened is done.
    fn confirm_start(&mut self) {
        if let Some(id) = self.starting.take() {
            self.shared.done.store(id, Ordering::SeqCst);
        }
    }

    /// Moves audio from the pipeline into the ring buffer. Returns false when there was nothing to
    /// do (buffer full, or nothing left).
    fn fill(&mut self) -> bool {
        // First whatever is still waiting.
        if !self.pending.is_empty() {
            let wrote = self.write_pending();
            if !self.pending.is_empty() {
                return wrote;
            }
        }
        if self.draining_end {
            // Ended once the output has played up to here, not when the last audio is buffered.
            self.draining_end = false;
            self.shared.end_frame.store(self.frames_written, Ordering::SeqCst);
            self.shared.ended.store(true, Ordering::SeqCst);
            return true;
        }
        let Some(pipeline) = self.pipeline.as_mut() else { return false };
        match pipeline.next_step() {
            Step::Samples(samples) => {
                self.pending.extend(samples);
                self.write_pending();
            }
            Step::TrackStart(start) => {
                self.plays += 1;
                let mut markers = self.shared.markers.lock().unwrap();
                // The end-of-track sleep timer pauses where the next track starts: any track start but
                // the first after a start() (that's the one playing). Even if the output already got
                // there (decoding fell behind), it stops right at the start. Checked under the markers
                // lock, like pause_after_current, so a timer set right now isn't missed.
                if self.shared.pause_after_current.load(Ordering::SeqCst) && self.starting.is_none() {
                    let _ = self.shared.pause_at_frame.compare_exchange(u64::MAX, start.output_frame, Ordering::SeqCst, Ordering::SeqCst);
                }
                markers.push_back(Marker {
                    play: self.plays,
                    start_frame: start.output_frame,
                    track: start.track,
                    offset_secs: start.offset_secs,
                    duration_secs: start.duration_secs,
                });
                drop(markers);
                self.confirm_start();
            }
            Step::Error(e) => *self.shared.error.lock().unwrap() = Some(e),
            Step::End => {
                self.pipeline = None;
                self.shared.end_prepared.store(true, Ordering::SeqCst);
                self.confirm_start();
                self.draining_end = true;
            }
        }
        true
    }

    /// Writes pending samples, whole frames only. Returns whether anything was written.
    fn write_pending(&mut self) -> bool {
        let free_frames = self.producer.slots() / self.channels;
        let frames = (self.pending.len() / self.channels).min(free_frames);
        if frames == 0 {
            return false;
        }
        let count = frames * self.channels;
        if let Ok(mut chunk) = self.producer.write_chunk_uninit(count) {
            let (first, second) = chunk.as_mut_slices();
            for slot in first.iter_mut().chain(second.iter_mut()) {
                slot.write(self.pending.pop_front().unwrap_or(0.0));
            }
            unsafe { chunk.commit_all() };
            self.frames_written += frames as u64;
        }
        true
    }
}
