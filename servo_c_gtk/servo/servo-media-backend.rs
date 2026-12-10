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

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::sync::mpsc::Sender;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Once, Weak};
use std::time::{Duration, Instant};

use servo_base::generic_channel::GenericCallback;
use servo_media::{Backend, ServoMedia, SupportsMediaType};
use servo_media_audio::block::{Block, Chunk, FRAMES_PER_BLOCK_USIZE};
use servo_media_audio::context::{AudioContext, AudioContextOptions};
use servo_media_audio::decoder::{
    AudioDecoder, AudioDecoderCallbacks, AudioDecoderError, AudioDecoderOptions,
};
use servo_media_audio::render_thread::{AudioRenderThreadMsg, SinkEosCallback};
use servo_media_audio::sink::{AudioSink, AudioSinkError};
use servo_media_audio::{AudioBackend, AudioStreamReader};
use servo_media_dummy::DummyBackend;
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

    /// The stream of a `MediaStreamAudioDestinationNode`. Its socket carries
    /// the stream id, so the node's sink can be tapped (see [`Tap`]).
    fn create_stream_and_socket(
        &self,
        ty: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        if ty != MediaStreamType::Audio {
            return DummyBackend.create_stream_and_socket(ty);
        }
        let id = register_stream(Arc::new(Mutex::new(SocketStream { id: None })));
        (Box::new(TapSocket { id }), id)
    }

    /// A stream carrying the host's microphone, or `None` -- no audio track
    /// -- while no host provides one.
    fn create_audioinput_stream(&self, _: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        if !input().provider_registered() {
            return None;
        }
        let id = register_stream(Arc::new(Mutex::new(HostInputStream { id: None })));
        input().streams.insert(id.id().to_string(), Arc::new(TrackState::default()));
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
        let context = Arc::new(Mutex::new(AudioContext::new::<Self>(
            0,
            &ClientContextId::build(1, 1),
            sender,
            options,
        )?));
        let mut contexts = CONTEXTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        contexts.retain(|context| context.strong_count() > 0);
        contexts.push(Arc::downgrade(&context));
        Ok(context)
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

    /// `decodeAudioData`: decoded by the host, see [`servo_audio_set_decoder`].
    fn make_decoder() -> Box<dyn AudioDecoder> {
        Box::new(HostDecoder)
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
        let Some(track) = input.streams.get(&id.id().to_string()).cloned() else {
            return Ok(Box::new(SilentReader));
        };
        let queue = Arc::new(ReaderQueue::new(sample_rate, track));
        input.readers.push(Arc::downgrade(&queue));
        Ok(Box::new(HostInputReader { queue }))
    }
}

/// One audio input -- the host's -- while a provider is registered.
struct HostDeviceMonitor;

/// Between label and group id in the labels Servo gets, see
/// [`HostDeviceMonitor::enumerate_devices`]. Must match the page shim.
const LABEL_GROUP_SEPARATOR: char = '\0';

impl MediaDeviceMonitor for HostDeviceMonitor {
    /// The host's inputs ([`servo_audio_input_set_devices`]), the default
    /// first; one generic input if it gave none. The page shim hides labels
    /// and ids until the page may use the microphone, as browsers do.
    ///
    /// Servo's `MediaDeviceInfo` has no group id, so it rides in the label,
    /// after a NUL ([`LABEL_GROUP_SEPARATOR`]); the shim's `label` and
    /// `groupId` getters split it.
    fn enumerate_devices(&self) -> Option<Vec<MediaDeviceInfo>> {
        let input = input();
        let Some(provider) = &input.provider else {
            return Some(Vec::new());
        };
        if input.devices.is_empty() {
            return Some(vec![MediaDeviceInfo {
                device_id: "default".to_owned(),
                kind: MediaDeviceKind::AudioInput,
                label: provider.label.clone(),
            }]);
        }
        let mut devices: Vec<_> = input.devices.iter().collect();
        devices.sort_by_key(|device| !device.is_default);
        Some(
            devices
                .into_iter()
                .map(|device| MediaDeviceInfo {
                    device_id: device.id.clone(),
                    kind: MediaDeviceKind::AudioInput,
                    label: if device.group_id.is_empty() {
                        device.label.clone()
                    } else {
                        format!("{}{LABEL_GROUP_SEPARATOR}{}", device.label, device.group_id)
                    },
                })
                .collect(),
        )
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

/// The stream of a `MediaStreamAudioDestinationNode`.
struct SocketStream {
    id: Option<MediaStreamId>,
}

impl MediaStream for SocketStream {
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

impl Drop for SocketStream {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            unregister_stream(&id);
        }
    }
}

/// Hands a destination node's stream id to its sink, see [`ClockSink::init_stream`].
struct TapSocket {
    id: MediaStreamId,
}

/// Holds nothing on the heap.
impl servo_malloc_size_of::MallocSizeOf for TapSocket {
    fn size_of(&self, _ops: &mut servo_malloc_size_of::MallocSizeOfOps) -> usize {
        0
    }
}

impl MediaSocket for TapSocket {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Drop for HostInputStream {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            input().streams.remove(&id.id().to_string());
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
    /// Set for the sink of a `MediaStreamAudioDestinationNode`: where its
    /// audio goes instead of being discarded.
    tap: Mutex<Option<Arc<Tap>>>,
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
            tap: Mutex::new(None),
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

    /// The sink of a `MediaStreamAudioDestinationNode`: its audio can be
    /// tapped by stream id, see [`Tap`].
    fn init_stream(
        &self,
        _: u8,
        _: f32,
        socket: Box<dyn MediaSocket>,
    ) -> Result<(), AudioSinkError> {
        if let Some(socket) = socket.as_any().downcast_ref::<TapSocket>() {
            let tap = Arc::new(Tap::default());
            let key = socket.id.id().to_string();
            let mut taps = taps();
            taps.retain(|_, tap| tap.strong_count() > 0);
            taps.insert(key, Arc::downgrade(&tap));
            *self.tap.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tap);
        }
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

    fn push_data(&self, chunk: Chunk) -> Result<(), AudioSinkError> {
        let tap = self.tap.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        match tap {
            // A destination node's sink is driven by the graph, not paced.
            Some(tap) => tap.push(chunk),
            None => self.clock().pushed += FRAMES_PER_BLOCK_USIZE as u64,
        }
        Ok(())
    }

    /// Only offline contexts end; a real-time one never calls it.
    fn set_eos_callback(&self, _: SinkEosCallback) {}
}

// ==========================================================================
// Taps
// ==========================================================================

/// At most this much tapped audio waits to be collected; the oldest is
/// dropped beyond it. Generous on purpose: the AudioWorklet emulation runs on
/// the page's main thread, so a page busy for a while (a heavy render, a long
/// task) must not lose what was recorded meanwhile -- in a browser the
/// worklet's own thread would have kept it. 30 s is ~11 MB for stereo.
const MAX_TAPPED_SECONDS: usize = 30;

/// The audio reaching one `MediaStreamAudioDestinationNode`, kept -- while
/// someone asked for it with [`set_tap_wanted`] -- until [`drain_tap`]
/// collects it. This is how the AudioWorklet emulation
/// (servo-audio-worklet.rs) reads what the graph feeds a worklet node.
#[derive(Default)]
struct Tap {
    inner: Mutex<TapState>,
}

#[derive(Default)]
struct TapState {
    wanted: bool,
    /// One queue per channel.
    channels: Vec<VecDeque<f32>>,
    /// Audio was dropped since it was last collected; warned once per gap.
    dropping: bool,
}

impl Tap {
    fn lock(&self) -> MutexGuard<'_, TapState> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn push(&self, chunk: Chunk) {
        let mut state = self.lock();
        if !state.wanted {
            return;
        }
        let Some(block) = chunk.blocks.first() else {
            return;
        };
        let count = usize::from(block.chan_count()).max(1);
        if state.channels.len() != count {
            state.channels = vec![VecDeque::new(); count];
        }
        let mut dropped = false;
        for (index, queue) in state.channels.iter_mut().enumerate() {
            if block.is_silence() {
                queue.extend(std::iter::repeat_n(0., FRAMES_PER_BLOCK_USIZE));
            } else {
                queue.extend(block.data_chan(index as u8).iter().copied());
            }
            // 48 kHz is the most a context runs at in practice.
            let max = MAX_TAPPED_SECONDS * 48_000;
            if queue.len() > max {
                let excess = queue.len() - max;
                queue.drain(..excess);
                dropped = true;
            }
        }
        if dropped && !state.dropping {
            log::warn!(
                "AudioWorklet: the page has not collected its audio for over {MAX_TAPPED_SECONDS} s; \
                 dropping the oldest"
            );
        }
        state.dropping = dropped;
    }
}

fn taps() -> MutexGuard<'static, HashMap<String, Weak<Tap>>> {
    static TAPS: LazyLock<Mutex<HashMap<String, Weak<Tap>>>> = LazyLock::new(Default::default);
    TAPS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn tap(id: &str) -> Option<Arc<Tap>> {
    taps().get(id).and_then(Weak::upgrade)
}

/// Start or stop keeping the audio of the destination node whose stream
/// (track) id is `id`. Returns whether such a node exists.
pub(crate) fn set_tap_wanted(id: &str, wanted: bool) -> bool {
    let Some(tap) = tap(id) else {
        return false;
    };
    let mut state = tap.lock();
    state.wanted = wanted;
    if !wanted {
        state.channels.clear();
    }
    true
}

/// Take what the destination node `id` received since the last call, one
/// vector per channel, or `None` if it is gone. Every channel has the same
/// length, a multiple of one render quantum.
pub(crate) fn drain_tap(id: &str) -> Option<Vec<Vec<f32>>> {
    let tap = tap(id)?;
    let mut state = tap.lock();
    let frames = state.channels.iter().map(VecDeque::len).min().unwrap_or(0);
    let frames = frames - frames % FRAMES_PER_BLOCK_USIZE;
    Some(
        state
            .channels
            .iter_mut()
            .map(|queue| queue.drain(..frames).collect())
            .collect(),
    )
}

/// Every `AudioContext` created so far, to tell whether any is alive.
static CONTEXTS: Mutex<Vec<Weak<Mutex<AudioContext>>>> = Mutex::new(Vec::new());

/// Whether any page might be using media the AudioWorklet bridge has to
/// follow: an `AudioContext`, or a `getUserMedia` microphone stream.
pub(crate) fn media_in_use() -> bool {
    let mut contexts = CONTEXTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    contexts.retain(|context| context.strong_count() > 0);
    !contexts.is_empty() || !input().streams.is_empty()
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

/// One of the host's inputs.
#[derive(PartialEq)]
struct HostDevice {
    id: String,
    label: String,
    is_default: bool,
    /// Shared by the inputs of one physical device; empty for none.
    group_id: String,
}

struct DeviceCallback {
    callback: ServoAudioInputDeviceCallback,
    user_data: *mut c_void,
}

// As for the provider.
unsafe impl Send for DeviceCallback {}

/// The devices to tell the host about, see [`notify_activity`].
#[derive(Default)]
struct Changes {
    active: Option<(ServoAudioInputActiveCallback, *mut c_void, bool)>,
    device: Option<(ServoAudioInputDeviceCallback, *mut c_void, Option<String>)>,
}

/// Orders reader starts, to find the most recent.
static READER_STARTS: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct HostInput {
    provider: Option<Provider>,
    /// The host's inputs, see [`servo_audio_input_set_devices`].
    devices: Vec<HostDevice>,
    /// Bumped whenever `devices` changes, so pages can be told (devicechange).
    devices_version: u64,
    device_callback: Option<DeviceCallback>,
    /// The device the host was last told pages want (`None` inside: the
    /// default); `None` before the first report.
    wanted_device: Option<Option<String>>,
    /// Our `getUserMedia` streams by track id, so readers of them can be told
    /// apart, with what the page did to the track.
    streams: HashMap<String, Arc<TrackState>>,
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
    fn activity_change(&mut self) -> Changes {
        self.readers.retain(|reader| reader.strong_count() > 0);
        // The reading readers; the most recently started decides the device.
        let reading: Vec<(u64, Option<String>)> = self
            .readers
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|reader| {
                let state = reader.lock();
                (state.started && !reader.track.stopped.load(Ordering::Relaxed)).then(|| {
                    let device = reader.track.device.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    (state.started_seq, device)
                })
            })
            .collect();
        let mut changes = Changes::default();

        let wanted = reading.iter().max_by_key(|(seq, _)| *seq).and_then(|(_, device)| device.clone());
        if !reading.is_empty() && self.wanted_device.as_ref() != Some(&wanted) {
            self.wanted_device = Some(wanted.clone());
            if let Some(callback) = &self.device_callback {
                changes.device = Some((callback.callback, callback.user_data, wanted));
            }
        }

        let active = !reading.is_empty();
        if active != self.active {
            self.active = active;
            if let Some(provider) = &self.provider {
                changes.active = Some((provider.callback, provider.user_data, active));
            }
        }
        changes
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
    let changes = input().activity_change();
    // The device first, so capture starts on the right one.
    if let Some((callback, user_data, device)) = changes.device {
        let device = device.and_then(|device| std::ffi::CString::new(device).ok());
        callback(device.as_ref().map_or(std::ptr::null(), |device| device.as_ptr()), user_data);
    }
    if let Some((callback, user_data, active)) = changes.active {
        callback(active, user_data);
    }
}

/// What the page did to a microphone track: `stop()` and `enabled`. The
/// engine's MediaStreamTrack has neither; the page shim
/// (servo-audio-worklet.js) reports them, see [`set_track_state`].
#[derive(Default)]
struct TrackState {
    stopped: AtomicBool,
    disabled: AtomicBool,
    /// The device the page asked for (`getUserMedia({audio: {deviceId}})`,
    /// reported by the shim); `None`: the default.
    device: Mutex<Option<String>>,
}

/// One reader's queue: microphone audio resampled to its context's rate.
struct ReaderQueue {
    inner: Mutex<ReaderState>,
    track: Arc<TrackState>,
}

struct ReaderState {
    started: bool,
    /// When it started, in [`READER_STARTS`] order.
    started_seq: u64,
    sample_rate: f64,
    samples: VecDeque<f32>,
    resampler: Resampler,
}

impl ReaderQueue {
    fn new(sample_rate: f32, track: Arc<TrackState>) -> Self {
        Self {
            track,
            inner: Mutex::new(ReaderState {
                started: false,
                started_seq: 0,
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
        let block: Vec<f32> = state.samples.drain(..FRAMES_PER_BLOCK_USIZE).collect();
        // A stopped or disabled track carries silence (mediacapture-main).
        let track = &self.queue.track;
        if track.stopped.load(Ordering::Relaxed) || track.disabled.load(Ordering::Relaxed) {
            return zeros();
        }
        Block::for_vec(block)
    }

    fn start(&self) {
        {
            let mut state = self.queue.lock();
            state.started = true;
            state.started_seq = READER_STARTS.fetch_add(1, Ordering::Relaxed) + 1;
        }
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

/// The page stopped (`stop()`) or disabled (`enabled = false`) the microphone
/// track `id`. A stopped track no longer counts as reading the microphone, so
/// the provider is told once no other track does. Unknown ids are ignored.
pub(crate) fn set_track_state(id: &str, stopped: bool, enabled: bool) {
    let Some(track) = input().streams.get(id).cloned() else {
        return;
    };
    track.disabled.store(!enabled, Ordering::Relaxed);
    let was_stopped = track.stopped.swap(stopped || track.stopped.load(Ordering::Relaxed), Ordering::Relaxed);
    if stopped && !was_stopped {
        notify_activity();
    }
}

/// The page asked for `device` (a host device id; `None`: the default) on
/// microphone track `id`. Unknown ids are ignored.
pub(crate) fn set_track_device(id: &str, device: Option<String>) {
    let Some(track) = input().streams.get(id).cloned() else {
        return;
    };
    *track.device.lock().unwrap_or_else(|p| p.into_inner()) = device;
    notify_activity();
}

/// Changes whenever the host's device list does.
pub(crate) fn devices_version() -> u64 {
    input().devices_version
}

// ==========================================================================
// decodeAudioData
// ==========================================================================

/// Decodes a page's `decodeAudioData()` (an uploaded recording, a sound) on
/// servo-media's decoder thread by handing the bytes to the host's decoder.
/// The dummy's decoder never answered at all, so the page's promise hung
/// forever; without a host decoder this one at least fails at once.
struct HostDecoder;

/// What the host's decoder reported for one `decodeAudioData()` call.
pub struct ServoAudioDecode {
    callbacks: AudioDecoderCallbacks,
    channels: Option<usize>,
    error: Option<String>,
}

/// Decode `len` bytes at `data` -- a whole file, any format the host can
/// read -- to `sample_rate` Hz. Called on an engine worker thread; decode
/// before returning: report the channel count with
/// [`servo_audio_decode_ready`], the samples with [`servo_audio_decode_push`],
/// or a failure with [`servo_audio_decode_fail`]. `job` is only valid during
/// the call.
pub type ServoAudioDecoderCallback = extern "C" fn(
    data: *const u8,
    len: usize,
    sample_rate: u32,
    job: *mut ServoAudioDecode,
    user_data: *mut c_void,
);

struct Decoder {
    callback: ServoAudioDecoderCallback,
    user_data: *mut c_void,
}

// As for the microphone provider: the host promises the callback may run on
// any thread.
unsafe impl Send for Decoder {}

static DECODER: Mutex<Option<Decoder>> = Mutex::new(None);

impl AudioDecoder for HostDecoder {
    fn decode(
        &self,
        data: Vec<u8>,
        callbacks: AudioDecoderCallbacks,
        options: Option<AudioDecoderOptions>,
    ) {
        let decoder = DECODER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|decoder| (decoder.callback, decoder.user_data));
        let Some((callback, user_data)) = decoder else {
            return callbacks.error(AudioDecoderError::Backend(
                "no audio decoder is available".to_owned(),
            ));
        };
        let sample_rate = options.unwrap_or_default().sample_rate.round().max(1.) as u32;
        let mut job = ServoAudioDecode {
            callbacks,
            channels: None,
            error: None,
        };
        callback(data.as_ptr(), data.len(), sample_rate, &mut job, user_data);
        match (job.error.take(), job.channels) {
            (Some(error), _) => job.callbacks.error(AudioDecoderError::Backend(error)),
            (None, None) => job.callbacks.error(AudioDecoderError::InvalidMediaFormat),
            (None, Some(_)) => job.callbacks.eos(),
        }
    }
}

/// Register the host's decoder for `decodeAudioData()`, or remove it with a
/// NULL `callback` (decoding then fails). Process-wide, like the microphone.
///
/// # Safety
/// `user_data` is handed back to `callback`, from any thread; its lifetime is
/// the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_audio_set_decoder(
    callback: Option<ServoAudioDecoderCallback>,
    user_data: *mut c_void,
) {
    *DECODER.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
        callback.map(|callback| Decoder { callback, user_data });
}

/// The decoded audio has `channels` channels. Call once, before any
/// [`servo_audio_decode_push`].
///
/// # Safety
/// `job` must be the job of a running decoder callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_audio_decode_ready(job: *mut ServoAudioDecode, channels: u32) {
    let Some(job) = (unsafe { job.as_mut() }) else {
        return;
    };
    if job.channels.is_some() || channels == 0 || channels > 32 {
        return;
    }
    job.channels = Some(channels as usize);
    job.callbacks.ready(channels);
}

/// Hand over `frames` frames of interleaved 32-bit float samples, as many
/// channels as announced, at the requested rate. In order; any number of
/// calls.
///
/// # Safety
/// `job` must be the job of a running decoder callback. `samples` must point
/// to `frames * channels` floats.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_audio_decode_push(
    job: *mut ServoAudioDecode,
    samples: *const f32,
    frames: usize,
) {
    let Some(job) = (unsafe { job.as_mut() }) else {
        return;
    };
    let Some(channels) = job.channels else {
        return;
    };
    if samples.is_null() || frames == 0 || job.error.is_some() {
        return;
    }
    let Some(len) = frames.checked_mul(channels) else {
        return;
    };
    let interleaved = unsafe { std::slice::from_raw_parts(samples, len) };
    for channel in 0..channels {
        let data: Vec<f32> = interleaved.iter().skip(channel).step_by(channels).copied().collect();
        // servo-media identifies a channel by its position bit.
        job.callbacks.progress(Box::new(data), 1 << channel);
    }
}

/// Decoding failed: `message` (UTF-8) says why. The page's promise rejects.
///
/// # Safety
/// `job` must be the job of a running decoder callback; `message` NULL or a
/// NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_audio_decode_fail(job: *mut ServoAudioDecode, message: *const c_char) {
    let Some(job) = (unsafe { job.as_mut() }) else {
        return;
    };
    let message = (!message.is_null())
        .then(|| unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned())
        .unwrap_or_else(|| "decoding failed".to_owned());
    job.error.get_or_insert(message);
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

/// One of the host's audio inputs, see [`servo_audio_input_set_devices`].
#[repr(C)]
pub struct ServoAudioInputDevice {
    /// Stable, opaque id (UTF-8): what pages see as `deviceId` and ask for.
    pub id: *const c_char,
    /// Human-readable name (UTF-8): the `label`.
    pub label: *const c_char,
    /// The system's default input.
    pub is_default: bool,
    /// Opaque id (UTF-8) shared by the inputs of one physical device, the
    /// `groupId`; NULL for none.
    pub group_id: *const c_char,
}

/// Called when pages want another input: the device id (UTF-8) the most
/// recently started reading track asked for, or NULL for the default.
/// Capture from it. Called on Servo's audio thread (or where the page's
/// choice arrives), before the matching "active" call when both change.
pub type ServoAudioInputDeviceCallback = extern "C" fn(device_id: *const c_char, user_data: *mut c_void);

/// Tell pages which inputs exist (`enumerateDevices()`, `deviceId`). Replaces
/// the previous list; pages get a `devicechange` event if it changed. With
/// none, pages see one generic input.
///
/// # Safety
/// `devices` must point to `n` entries whose strings are NUL-terminated, or
/// be NULL with `n` 0. Copied: valid only for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_audio_input_set_devices(
    devices: *const ServoAudioInputDevice,
    n: usize,
) {
    let string = |text: *const c_char| {
        (!text.is_null()).then(|| unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned())
    };
    let list: Vec<HostDevice> = if devices.is_null() {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(devices, n) }
            .iter()
            .filter_map(|device| {
                Some(HostDevice {
                    id: string(device.id).filter(|id| !id.is_empty())?,
                    label: string(device.label).unwrap_or_default(),
                    is_default: device.is_default,
                    group_id: string(device.group_id).unwrap_or_default(),
                })
            })
            .collect()
    };
    let mut input = input();
    if input.devices != list {
        input.devices = list;
        input.devices_version += 1;
    }
}

/// Register the callback that is told which input pages want (see
/// [`ServoAudioInputDeviceCallback`]); NULL removes it.
///
/// # Safety
/// `user_data` is handed back to `callback`, from any thread; its lifetime is
/// the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_audio_input_set_device_callback(
    callback: Option<ServoAudioInputDeviceCallback>,
    user_data: *mut c_void,
) {
    let mut input = input();
    input.device_callback = callback.map(|callback| DeviceCallback { callback, user_data });
    input.wanted_device = None;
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

    fn tapped(blocks: &[Block]) -> Vec<Vec<f32>> {
        let tap = Tap::default();
        tap.lock().wanted = true;
        for block in blocks {
            tap.push(Chunk::new(block.clone()));
        }
        let mut state = tap.lock();
        state.channels.iter_mut().map(|queue| queue.drain(..).collect()).collect()
    }

    #[test]
    fn tap_keeps_each_channel() {
        let mut stereo = Vec::with_capacity(2 * FRAMES_PER_BLOCK_USIZE);
        stereo.extend(std::iter::repeat_n(0.25, FRAMES_PER_BLOCK_USIZE));
        stereo.extend(std::iter::repeat_n(-0.5, FRAMES_PER_BLOCK_USIZE));
        let channels = tapped(&[Block::for_vec(stereo.clone()), Block::for_vec(stereo)]);
        assert_eq!(channels.len(), 2);
        assert_eq!(channels[0], vec![0.25; 2 * FRAMES_PER_BLOCK_USIZE]);
        assert_eq!(channels[1], vec![-0.5; 2 * FRAMES_PER_BLOCK_USIZE]);
    }

    #[test]
    fn tap_turns_silent_blocks_into_zeros() {
        let channels = tapped(&[Block::default()]);
        assert_eq!(channels, vec![vec![0.; FRAMES_PER_BLOCK_USIZE]]);
    }

    #[test]
    fn unwanted_tap_keeps_nothing() {
        let tap = Tap::default();
        tap.push(Chunk::new(Block::for_channels_explicit(1)));
        assert!(tap.lock().channels.is_empty());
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
