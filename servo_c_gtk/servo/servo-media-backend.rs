//! Our own servo-media backend: a running Web Audio clock, and a microphone
//! the host feeds.
//!
//! Without the `media-gstreamer` feature Servo uses `servo-media-dummy`, and
//! there Web Audio is dead: its sink always claims to have enough data, so
//! the render thread never renders a block, `AudioContext.currentTime` stays
//! 0 and no node -- analyser, gain, MediaStreamAudioSource -- ever processes
//! anything. `getUserMedia` hands out a stream that never carries audio.
//!
//! This backend keeps the dummy for everything else (media players, video,
//! WebRTC) and replaces the audio side:
//!
//!   * [`ClockSink`] paces rendering by wall-clock time, a little ahead, like
//!     a sound card would, so Servo's native Web Audio graph runs. What it
//!     renders is discarded for now: nothing is played.
//!   * The microphone is the host's. Once the host registers itself with
//!     [`servo_audio_input_set_provider`], `getUserMedia({audio})` and
//!     `enumerateDevices()` report one audio input, and whatever the host
//!     pushes with [`servo_audio_input_push`] -- e.g. captured with GStreamer
//!     -- comes out of every `MediaStreamAudioSourceNode` reading it. Without
//!     a provider there is no microphone, as before.
//!
//! servo-media is process-global (a `OnceLock` in `ServoMedia`), so this is
//! too: one microphone for the process, shared by every web view. It is
//! installed before Servo is built; Servo's own initialisation then finds
//! the instance taken and leaves it alone.
//!
//! The host decides when audio flows. The provider callback says when the
//! page has started (or stopped) reading the microphone; capturing before
//! that, or without asking the user, is the host's responsibility to avoid.

use std::collections::{HashSet, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::sync::mpsc::Sender;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Once, Weak};
use std::time::{Duration, Instant};

use servo_base::generic_channel::GenericCallback;
use servo_media::{Backend, ServoMedia, SupportsMediaType};
use servo_media_audio::block::{Block, Chunk, FRAMES_PER_BLOCK_USIZE};
use servo_media_audio::context::{AudioContext, AudioContextOptions};
use servo_media_audio::decoder::AudioDecoder;
use servo_media_audio::render_thread::{AudioRenderThreadMsg, SinkEosCallback};
use servo_media_audio::sink::{AudioSink, AudioSinkError};
use servo_media_audio::{AudioBackend, AudioStreamReader};
use servo_media_dummy::{DummyAudioDecoder, DummyBackend};
use servo_media_player::context::PlayerGLContext;
use servo_media_player::{Player, PlayerEvent, StreamType, audio, video};
use servo_media_streams::capture::MediaTrackConstraintSet;
use servo_media_streams::device_monitor::{MediaDeviceInfo, MediaDeviceKind, MediaDeviceMonitor};
use servo_media_streams::registry::{MediaStreamId, register_stream, unregister_stream};
use servo_media_streams::{MediaOutput, MediaSocket, MediaStream, MediaStreamType};
use servo_media_traits::ClientContextId;
use servo_media_webrtc::{WebRtcController, WebRtcSignaller};

/// Install the backend, once per process, before Servo is built.
///
/// `init_with_backend` fills the instance from a thread of its own; waiting
/// for it here makes sure it is ours before Servo asks for its default.
pub(crate) fn install() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        ServoMedia::init_with_backend(|| Box::new(HostMediaBackend));
        let _ = ServoMedia::get();
    });
}

// ==========================================================================
// Backend
// ==========================================================================

/// The dummy backend for everything but audio, see the module docs.
pub(crate) struct HostMediaBackend;

impl Backend for HostMediaBackend {
    fn create_player(
        &self,
        id: &ClientContextId,
        stream_type: StreamType,
        sender: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn video::VideoFrameRenderer>>>,
        audio_renderer: Option<Arc<Mutex<dyn audio::AudioRenderer>>>,
        gl_context: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>> {
        DummyBackend.create_player(
            id,
            stream_type,
            sender,
            video_renderer,
            audio_renderer,
            gl_context,
        )
    }

    fn create_audiostream(&self) -> MediaStreamId {
        DummyBackend.create_audiostream()
    }

    fn create_videostream(&self) -> MediaStreamId {
        DummyBackend.create_videostream()
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        DummyBackend.create_stream_output()
    }

    fn create_stream_and_socket(
        &self,
        ty: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        DummyBackend.create_stream_and_socket(ty)
    }

    /// A stream carrying the host's microphone, or `None` -- no audio track
    /// -- while no host provides one.
    fn create_audioinput_stream(&self, _: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        if !input().provider_registered() {
            return None;
        }
        let id = register_stream(Arc::new(Mutex::new(HostInputStream { id: None })));
        input().streams.insert(id);
        Some(id)
    }

    fn create_videoinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        DummyBackend.create_videoinput_stream(set)
    }

    fn create_audio_context(
        &self,
        _id: &ClientContextId,
        options: AudioContextOptions,
    ) -> Result<Arc<Mutex<AudioContext>>, AudioSinkError> {
        // As the dummy does: the backend channel is only for the backend's
        // own bookkeeping, which this one does not need.
        let (sender, _) = std::sync::mpsc::channel();
        let sender = Arc::new(Mutex::new(sender));
        Ok(Arc::new(Mutex::new(AudioContext::new::<Self>(
            0,
            &ClientContextId::build(1, 1),
            sender,
            options,
        )?)))
    }

    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController {
        DummyBackend.create_webrtc(signaller)
    }

    fn can_play_type(&self, media_type: &str) -> SupportsMediaType {
        DummyBackend.can_play_type(media_type)
    }

    fn get_device_monitor(&self) -> Box<dyn MediaDeviceMonitor> {
        Box::new(HostDeviceMonitor)
    }
}

impl AudioBackend for HostMediaBackend {
    type Sink = ClockSink;

    /// `decodeAudioData` stays unsupported, as with the dummy.
    fn make_decoder() -> Box<dyn AudioDecoder> {
        Box::new(DummyAudioDecoder)
    }

    fn make_sink() -> Result<Self::Sink, AudioSinkError> {
        Ok(ClockSink::new())
    }

    /// A reader of the host microphone for one of our input streams; silence
    /// for any other stream (a remote WebRTC track, a destination node's).
    fn make_streamreader(
        id: MediaStreamId,
        sample_rate: f32,
    ) -> Result<Box<dyn AudioStreamReader + Send>, AudioSinkError> {
        let mut input = input();
        if !input.streams.contains(&id) {
            return Ok(Box::new(SilentReader));
        }
        let queue = Arc::new(ReaderQueue::new(sample_rate));
        input.readers.push(Arc::downgrade(&queue));
        Ok(Box::new(HostInputReader { queue }))
    }
}

/// One audio input -- the host's -- while a provider is registered.
struct HostDeviceMonitor;

impl MediaDeviceMonitor for HostDeviceMonitor {
    fn enumerate_devices(&self) -> Option<Vec<MediaDeviceInfo>> {
        let input = input();
        let devices = match &input.provider {
            Some(provider) => vec![MediaDeviceInfo {
                device_id: "default".to_owned(),
                kind: MediaDeviceKind::AudioInput,
                label: provider.label.clone(),
            }],
            None => Vec::new(),
        };
        Some(devices)
    }
}

/// A `getUserMedia` audio stream. The audio itself goes to its readers.
struct HostInputStream {
    id: Option<MediaStreamId>,
}

impl MediaStream for HostInputStream {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_mut_any(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn set_id(&mut self, id: MediaStreamId) {
        self.id = Some(id);
    }
    fn ty(&self) -> MediaStreamType {
        MediaStreamType::Audio
    }
}

impl Drop for HostInputStream {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            input().streams.remove(&id);
            unregister_stream(&id);
        }
    }
}

// ==========================================================================
// The clock
// ==========================================================================

/// How far ahead of the wall clock rendering may run (~46 ms at 44.1 kHz):
/// enough to ride out scheduling jitter, little enough to keep the graph
/// close to real time.
const LEAD_FRAMES: u64 = 2048;

/// Rendering that falls this far behind -- the machine slept, the process
/// was stopped -- is not caught up on: the clock starts over from now
/// instead of rendering seconds of audio in a burst.
const MAX_BEHIND: Duration = Duration::from_secs(1);

/// How often the render thread is woken to check whether it is due.
const TICK: Duration = Duration::from_millis(5);

/// The real-time sink of an `AudioContext`, see the module docs.
///
/// Rendering only happens while the render thread thinks the sink needs
/// data, and it only checks when a message wakes it. So this sink answers
/// [`AudioSink::has_enough_data`] from the wall clock, and a ticker thread
/// sends `SinkNeedData` while it is playing.
pub(crate) struct ClockSink {
    clock: Arc<Mutex<Clock>>,
}

struct Clock {
    sample_rate: f64,
    /// Frames rendered so far.
    pushed: u64,
    /// While playing: when, and at which frame count, the clock (re)started.
    started: Option<(Instant, u64)>,
}

impl Clock {
    /// Whether rendering is at least [`LEAD_FRAMES`] ahead of `now`.
    fn has_enough_data(&mut self, now: Instant) -> bool {
        let Some((since, base)) = self.started else {
            return true;
        };
        let elapsed = now.saturating_duration_since(since);
        let due = base + (elapsed.as_secs_f64() * self.sample_rate) as u64;
        let behind = due.saturating_sub(self.pushed);
        if behind as f64 > MAX_BEHIND.as_secs_f64() * self.sample_rate {
            self.started = Some((now, self.pushed));
            return false;
        }
        self.pushed >= due + LEAD_FRAMES
    }
}

impl ClockSink {
    fn new() -> Self {
        Self {
            clock: Arc::new(Mutex::new(Clock {
                sample_rate: 44_100.,
                pushed: 0,
                started: None,
            })),
        }
    }

    fn clock(&self) -> MutexGuard<'_, Clock> {
        self.clock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Wake the render thread every [`TICK`] while the clock plays. Ends when
/// the sink is dropped or the render thread is gone.
fn run_ticker(clock: Weak<Mutex<Clock>>, render_thread: Sender<AudioRenderThreadMsg>) {
    loop {
        std::thread::sleep(TICK);
        let Some(clock) = clock.upgrade() else {
            return;
        };
        let playing = clock
            .lock()
            .map(|clock| clock.started.is_some())
            .unwrap_or(false);
        drop(clock);
        if playing && render_thread.send(AudioRenderThreadMsg::SinkNeedData).is_err() {
            return;
        }
    }
}

impl AudioSink for ClockSink {
    fn init(
        &self,
        sample_rate: f32,
        render_thread: Sender<AudioRenderThreadMsg>,
    ) -> Result<(), AudioSinkError> {
        if sample_rate <= 0. {
            return Err(AudioSinkError::Backend(format!("invalid sample rate {sample_rate}")));
        }
        self.clock().sample_rate = f64::from(sample_rate);
        let clock = Arc::downgrade(&self.clock);
        std::thread::Builder::new()
            .name("AudioClock".to_owned())
            .spawn(move || run_ticker(clock, render_thread))
            .map(drop)
            .map_err(|error| AudioSinkError::Backend(error.to_string()))
    }

    /// The sink of a `MediaStreamAudioDestinationNode`. Its audio is
    /// discarded, like everything rendered here for now.
    fn init_stream(&self, _: u8, _: f32, _: Box<dyn MediaSocket>) -> Result<(), AudioSinkError> {
        Ok(())
    }

    fn play(&self) -> Result<(), AudioSinkError> {
        let mut clock = self.clock();
        if clock.started.is_none() {
            let pushed = clock.pushed;
            clock.started = Some((Instant::now(), pushed));
        }
        Ok(())
    }

    fn stop(&self) -> Result<(), AudioSinkError> {
        self.clock().started = None;
        Ok(())
    }

    fn has_enough_data(&self) -> bool {
        self.clock().has_enough_data(Instant::now())
    }

    fn push_data(&self, _chunk: Chunk) -> Result<(), AudioSinkError> {
        self.clock().pushed += FRAMES_PER_BLOCK_USIZE as u64;
        Ok(())
    }

    /// Only offline contexts end; a real-time one never calls it.
    fn set_eos_callback(&self, _: SinkEosCallback) {}
}

// ==========================================================================
// The microphone
// ==========================================================================

/// At most this much microphone audio waits for a reader (half a second); the
/// oldest is dropped beyond it, so a stalled graph cannot fall ever further
/// behind.
const MAX_QUEUED_SECONDS: f64 = 0.5;

/// Called when the page starts (`true`) or stops (`false`) reading the
/// microphone; see [`servo_audio_input_set_provider`].
pub type ServoAudioInputActiveCallback = extern "C" fn(active: bool, user_data: *mut c_void);

struct Provider {
    label: String,
    callback: ServoAudioInputActiveCallback,
    user_data: *mut c_void,
}

// The host promises the callback may be called from any thread; user_data is
// its business.
unsafe impl Send for Provider {}

#[derive(Default)]
struct HostInput {
    provider: Option<Provider>,
    /// Our `getUserMedia` streams, so readers of them can be told apart.
    streams: HashSet<MediaStreamId>,
    /// Every reader of one of them; dead ones are pruned as they are met.
    readers: Vec<Weak<ReaderQueue>>,
    /// Whether the provider was last told the microphone is in use.
    active: bool,
}

impl HostInput {
    fn provider_registered(&self) -> bool {
        self.provider.is_some()
    }

    /// Prune dead readers, and work out whether the provider has to be told
    /// that the microphone went into or out of use. The call itself must
    /// happen without the lock held: the host may push audio from it.
    fn activity_change(&mut self) -> Option<(ServoAudioInputActiveCallback, *mut c_void, bool)> {
        self.readers.retain(|reader| reader.strong_count() > 0);
        let active = self
            .readers
            .iter()
            .filter_map(Weak::upgrade)
            .any(|reader| reader.lock().started);
        if active == self.active {
            return None;
        }
        self.active = active;
        let provider = self.provider.as_ref()?;
        Some((provider.callback, provider.user_data, active))
    }
}

fn input() -> MutexGuard<'static, HostInput> {
    static INPUT: LazyLock<Mutex<HostInput>> = LazyLock::new(Default::default);
    // A poisoned lock still holds consistent data: every update is a single
    // assignment or collection operation.
    INPUT.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Re-check whether the microphone is in use and tell the provider if that
/// changed.
fn notify_activity() {
    let change = input().activity_change();
    if let Some((callback, user_data, active)) = change {
        callback(active, user_data);
    }
}

/// One reader's queue: microphone audio resampled to its context's rate.
struct ReaderQueue {
    inner: Mutex<ReaderState>,
}

struct ReaderState {
    started: bool,
    sample_rate: f64,
    samples: VecDeque<f32>,
    resampler: Resampler,
}

impl ReaderQueue {
    fn new(sample_rate: f32) -> Self {
        Self {
            inner: Mutex::new(ReaderState {
                started: false,
                sample_rate: f64::from(sample_rate),
                samples: VecDeque::new(),
                resampler: Resampler::default(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ReaderState> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl ReaderState {
    fn push(&mut self, mono: &[f32], input_rate: f64) {
        if !self.started {
            return;
        }
        let output_rate = self.sample_rate;
        self.resampler
            .process(mono, input_rate, output_rate, &mut self.samples);
        let max = (MAX_QUEUED_SECONDS * output_rate) as usize;
        if self.samples.len() > max {
            let excess = self.samples.len() - max;
            self.samples.drain(..excess);
        }
    }
}

/// A block of explicit zeros. Not `Block::default()`: that is a "silent"
/// block without samples, and servo-media's AnalyserNode skips those without
/// clearing its slot -- it would keep showing audio from 256 blocks ago.
fn zeros() -> Block {
    Block::for_channels_explicit(1)
}

/// Feeds a `MediaStreamAudioSourceNode` from the host microphone, one render
/// quantum per pull; zeros while too little has arrived.
struct HostInputReader {
    queue: Arc<ReaderQueue>,
}

impl AudioStreamReader for HostInputReader {
    fn pull(&self) -> Block {
        let mut state = self.queue.lock();
        if !state.started || state.samples.len() < FRAMES_PER_BLOCK_USIZE {
            return zeros();
        }
        Block::for_vec(state.samples.drain(..FRAMES_PER_BLOCK_USIZE).collect())
    }

    fn start(&self) {
        self.queue.lock().started = true;
        notify_activity();
    }

    fn stop(&self) {
        {
            let mut state = self.queue.lock();
            state.started = false;
            state.samples.clear();
            state.resampler = Resampler::default();
        }
        notify_activity();
    }
}

impl Drop for HostInputReader {
    /// The node is gone without being stopped, e.g. with its context.
    fn drop(&mut self) {
        let was_started = std::mem::replace(&mut self.queue.lock().started, false);
        if was_started {
            notify_activity();
        }
    }
}

/// A reader of a stream that is not the microphone.
struct SilentReader;

impl AudioStreamReader for SilentReader {
    fn pull(&self) -> Block {
        zeros()
    }
    fn start(&self) {}
    fn stop(&self) {}
}

/// Linear-interpolation resampler that carries its position across chunks.
/// Plenty for speech; not meant for music.
struct Resampler {
    /// The last input sample of the previous chunk.
    previous: f32,
    /// Position of the next output sample, in input samples, where 0 is
    /// `previous` and 1 the first sample of the next chunk.
    position: f64,
}

impl Default for Resampler {
    fn default() -> Self {
        Self {
            previous: 0.,
            position: 1.,
        }
    }
}

impl Resampler {
    fn process(&mut self, input: &[f32], input_rate: f64, output_rate: f64, out: &mut VecDeque<f32>) {
        if input.is_empty() || input_rate <= 0. || output_rate <= 0. {
            return;
        }
        let step = input_rate / output_rate;
        let n = input.len();
        // Index k of [previous, input...]: previous for 0, input[k - 1] after.
        let at = |k: usize| if k == 0 { self.previous } else { input[k - 1] };
        while self.position <= n as f64 {
            let index = self.position.floor() as usize;
            let fraction = (self.position - index as f64) as f32;
            let sample = if index >= n {
                at(n)
            } else {
                at(index) * (1. - fraction) + at(index + 1) * fraction
            };
            out.push_back(sample);
            self.position += step;
        }
        self.previous = input[n - 1];
        self.position -= n as f64;
    }
}

// ==========================================================================
// C API
// ==========================================================================

/// Register the host as the process's microphone, or unregister it with a
/// NULL `callback`.
///
/// While registered, `getUserMedia({audio: true})` gives pages an audio track
/// fed by [`servo_audio_input_push`], and `enumerateDevices()` lists one
/// audio input named `label` (UTF-8; NULL for "Microphone"). Without a
/// provider pages get no microphone. Takes effect for streams created
/// afterwards; unregistering does not end the ones pages already hold, they
/// simply receive no more audio.
///
/// `callback` reports whether the page is reading the microphone: `true` when
/// the first reader starts, `false` when the last stops. Start capturing on
/// `true`, stop on `false`. It runs on Servo's audio thread, not the main
/// thread; a GTK host has to pass it on with g_idle_add() or similar.
///
/// Servo grants `getUserMedia` without asking anybody. Registering a provider
/// therefore means the host answers for consent: capture only what the user
/// agreed to, and show that the microphone is in use.
///
/// # Safety
/// `label` must be NULL or a NUL-terminated string. `user_data` is handed
/// back to `callback` verbatim, from any thread; its lifetime is the
/// caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_audio_input_set_provider(
    label: *const c_char,
    callback: Option<ServoAudioInputActiveCallback>,
    user_data: *mut c_void,
) {
    let label = (!label.is_null())
        .then(|| unsafe { CStr::from_ptr(label) }.to_string_lossy().into_owned())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| "Microphone".to_owned());
    {
        let mut input = input();
        input.provider = callback.map(|callback| Provider {
            label,
            callback,
            user_data,
        });
        // A provider that was told "active" and is replaced is not told
        // anything more; a new one is told now if a page is already reading.
        input.active = false;
    }
    notify_activity();
}

/// Hand captured microphone audio to every page reading it.
///
/// `samples` holds `n_frames` frames of `channels` interleaved 32-bit float
/// samples (-1.0 to 1.0) at `sample_rate` Hz; several channels are mixed down
/// to mono. Audio is resampled to each `AudioContext`'s rate. Pushed while no
/// page reads the microphone, it is dropped. May be called from any thread,
/// e.g. a GStreamer streaming thread; push small chunks (10-20 ms) as they
/// are captured.
///
/// # Safety
/// `samples` must point to `n_frames * channels` floats, or be NULL with
/// `n_frames` 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_audio_input_push(
    samples: *const f32,
    n_frames: usize,
    channels: u32,
    sample_rate: u32,
) {
    if samples.is_null() || n_frames == 0 || channels == 0 || sample_rate == 0 {
        return;
    }
    let Some(len) = n_frames.checked_mul(channels as usize) else {
        return;
    };
    let interleaved = unsafe { std::slice::from_raw_parts(samples, len) };
    let mono: Vec<f32> = if channels == 1 {
        interleaved.to_vec()
    } else {
        interleaved
            .chunks_exact(channels as usize)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32)
            .collect()
    };

    let readers: Vec<_> = {
        let mut input = input();
        if input.provider.is_none() {
            return;
        }
        input.readers.retain(|reader| reader.strong_count() > 0);
        input.readers.iter().filter_map(Weak::upgrade).collect()
    };
    for reader in readers {
        reader.lock().push(&mono, f64::from(sample_rate));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resample(input: &[f32], from: f64, to: f64) -> Vec<f32> {
        let mut resampler = Resampler::default();
        let mut out = VecDeque::new();
        resampler.process(input, from, to, &mut out);
        out.into()
    }

    #[test]
    fn same_rate_passes_through() {
        let input: Vec<f32> = (0..300).map(|i| i as f32).collect();
        assert_eq!(resample(&input, 48_000., 48_000.), input);
    }

    #[test]
    fn same_rate_is_seamless_across_chunks() {
        let mut resampler = Resampler::default();
        let mut out = VecDeque::new();
        resampler.process(&[1., 2., 3.], 1., 1., &mut out);
        resampler.process(&[4., 5.], 1., 1., &mut out);
        assert_eq!(Vec::from(out), vec![1., 2., 3., 4., 5.]);
    }

    #[test]
    fn downsampling_halves_and_interpolates() {
        let input: Vec<f32> = (0..8).map(|i| i as f32).collect();
        assert_eq!(resample(&input, 2., 1.), vec![0., 2., 4., 6.]);
    }

    #[test]
    fn upsampling_interpolates_between_chunks() {
        let mut resampler = Resampler::default();
        let mut out = VecDeque::new();
        resampler.process(&[0., 2.], 1., 2., &mut out);
        resampler.process(&[4.], 1., 2., &mut out);
        assert_eq!(Vec::from(out), vec![0., 1., 2., 3., 4.]);
    }

    #[test]
    fn output_length_follows_the_rate_ratio() {
        let mut resampler = Resampler::default();
        let mut out = VecDeque::new();
        for _ in 0..100 {
            resampler.process(&[0.; 441], 44_100., 48_000., &mut out);
        }
        // One second in, one second out, give or take a sample.
        assert!((out.len() as i64 - 48_000).abs() <= 1, "{}", out.len());
    }

    fn clock() -> Clock {
        Clock {
            sample_rate: 48_000.,
            pushed: 0,
            started: None,
        }
    }

    #[test]
    fn stopped_clock_never_asks_for_data() {
        assert!(clock().has_enough_data(Instant::now()));
    }

    #[test]
    fn playing_clock_renders_ahead_then_waits() {
        let mut clock = clock();
        let start = Instant::now();
        clock.started = Some((start, 0));
        assert!(!clock.has_enough_data(start));
        clock.pushed = LEAD_FRAMES;
        assert!(clock.has_enough_data(start));
        // 10 ms later, 480 more frames are due.
        let later = start + Duration::from_millis(10);
        assert!(!clock.has_enough_data(later));
        clock.pushed = LEAD_FRAMES + 480;
        assert!(clock.has_enough_data(later));
    }

    #[test]
    fn clock_far_behind_starts_over() {
        let mut clock = clock();
        let start = Instant::now();
        clock.started = Some((start, 0));
        clock.pushed = LEAD_FRAMES;
        let much_later = start + Duration::from_secs(5);
        assert!(!clock.has_enough_data(much_later));
        assert_eq!(clock.started, Some((much_later, LEAD_FRAMES)));
        // Only the lead is due now, not five seconds of audio.
        clock.pushed = 2 * LEAD_FRAMES;
        assert!(clock.has_enough_data(much_later));
    }
}
