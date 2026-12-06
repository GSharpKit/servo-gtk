//! AudioWorklet emulation: the library's half of the bridge to
//! `servo-audio-worklet.js`.
//!
//! Servo 0.8.0 has no AudioWorklet, and pages that record -- PCM capture,
//! Opus encoders, level meters -- are built on it. The JS shim, injected into
//! every document before its own scripts, provides the API and runs the
//! page's processor code; see its header for how. What it cannot do from
//! inside the page is reach the audio the native graph renders, or evaluate
//! module code past a CSP. That is this side:
//!
//!   * [`WorkletBridge::poll`], called from every `servo_webview_spin`,
//!     exchanges data with the shim through `evaluate_javascript`: it hands
//!     over what the worklet nodes' taps (`media_backend::drain_tap`)
//!     collected, and learns which taps are wanted and which modules to load.
//!   * Modules the shim fetched are evaluated here, inside the scope object
//!     the shim provides, so `registerProcessor` and friends resolve.
//!
//! The exchange runs every frame while a page uses worklets, every
//! [`IDLE_INTERVAL`] while only an `AudioContext` or a microphone stream
//! exists (to notice `addModule()`, and for the microphone indicator), and not
//! at all otherwise.
//!
//! It also reports whether the page holds a live microphone track, for the
//! host's indicator ([`WorkletBridge::set_microphone_callback`]).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use base64::Engine;
use servo::{JSValue, UserScript, WebView};

use crate::media_backend;

/// An exchange not answered by then is given up: the page it went to was
/// replaced (navigation, reload) and its answer will never come.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(1);

/// How often an idle page is asked whether it started using a worklet, or
/// stopped using the microphone. Short, because a worklet node gets no audio
/// until the next exchange.
const IDLE_INTERVAL: Duration = Duration::from_millis(50);

/// The name the shim's bridge object is registered under
/// (`Symbol.for(KEY)`). Random per process, so pages cannot count on it.
static KEY: LazyLock<String> = LazyLock::new(|| {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos()),
    );
    format!("servo.audio.{:016x}", hasher.finish())
});

/// The shim, with this process's key, to inject into every document.
pub(crate) fn user_script() -> UserScript {
    let source = include_str!("servo-audio-worklet.js").replace(
        "@@SERVO_AUDIO_WORKLET_KEY@@",
        &KEY,
    );
    UserScript::new(source, None)
}

/// A JS string literal for `text`.
fn js_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned())
}

/// One web view's side of the bridge.
#[derive(Default)]
pub(crate) struct WorkletBridge {
    state: Rc<BridgeState>,
}

#[derive(Default)]
struct BridgeState {
    /// An exchange is under way since then; the next waits for its answer
    /// (or for [`EXCHANGE_TIMEOUT`]).
    in_flight: Cell<Option<Instant>>,
    /// The page has worklet nodes, or modules loading.
    active: Cell<bool>,
    last: Cell<Option<Instant>>,
    /// The taps the page's worklet nodes read.
    taps: RefCell<HashSet<String>>,
    /// Modules to evaluate: (id, source).
    loads: RefCell<Vec<(u64, String)>>,
    /// Evaluated modules to report back: (id, error).
    results: RefCell<Vec<(u64, Option<String>)>>,
    /// The page holds a live microphone track, as it last said.
    microphone: Cell<bool>,
    /// What the host was last told about it.
    microphone_reported: Cell<bool>,
    on_microphone: RefCell<Option<Box<dyn Fn(bool)>>>,
}

impl BridgeState {
    fn set_taps(&self, wanted: HashSet<String>) {
        let mut taps = self.taps.borrow_mut();
        for gone in taps.difference(&wanted) {
            media_backend::set_tap_wanted(gone, false);
        }
        for new in wanted.difference(&taps) {
            media_backend::set_tap_wanted(new, true);
        }
        *taps = wanted;
    }

    /// The page stopped answering -- it navigated, or never had the shim.
    fn reset(&self) {
        self.set_taps(HashSet::new());
        self.active.set(false);
        self.microphone.set(false);
        self.loads.borrow_mut().clear();
        self.results.borrow_mut().clear();
    }
}

impl Drop for BridgeState {
    fn drop(&mut self) {
        self.set_taps(HashSet::new());
    }
}

impl WorkletBridge {
    /// Called with `true` when the page starts holding a live microphone
    /// track and `false` when it stops (or navigates away), from [`poll`]
    /// (`WorkletBridge::poll`), so outside Servo's result callbacks.
    pub(crate) fn set_microphone_callback(&self, callback: Option<Box<dyn Fn(bool)>>) {
        *self.state.on_microphone.borrow_mut() = callback;
    }

    /// Tell the host if the page's microphone use changed.
    fn report_microphone(&self) {
        let state = &self.state;
        let now = state.microphone.get();
        if now == state.microphone_reported.get() {
            return;
        }
        state.microphone_reported.set(now);
        if let Some(callback) = state.on_microphone.borrow().as_ref() {
            callback(now);
        }
    }

    /// Exchange with the page if it is due. Must not be called from inside a
    /// script-result callback: evaluating then would re-enter Servo's
    /// evaluator (see `SCRIPT_RESULTS` in servo-webview.rs).
    pub(crate) fn poll(&self, webview: &WebView) {
        self.report_microphone();
        let state = &self.state;
        if let Some(since) = state.in_flight.get() {
            if since.elapsed() < EXCHANGE_TIMEOUT {
                return;
            }
            // The page is gone; start over with whatever replaced it.
            state.reset();
            state.in_flight.set(None);
            self.report_microphone();
        }
        if !state.active.get() {
            if !media_backend::media_in_use() {
                state.microphone.set(false);
                return;
            }
            if state.last.get().is_some_and(|last| last.elapsed() < IDLE_INTERVAL) {
                return;
            }
        }
        state.last.set(Some(Instant::now()));

        for (id, source) in state.loads.borrow_mut().drain(..) {
            self.evaluate_module(webview, id, &source);
        }

        let engine = base64::engine::general_purpose::STANDARD;
        let mut taps = serde_json::Map::new();
        for id in state.taps.borrow().iter() {
            let Some(channels) = media_backend::drain_tap(id) else {
                continue;
            };
            if channels.first().is_none_or(Vec::is_empty) {
                continue;
            }
            let channels = channels
                .iter()
                .map(|samples| {
                    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                    serde_json::Value::String(engine.encode(bytes))
                })
                .collect();
            taps.insert(id.clone(), serde_json::Value::Array(channels));
        }
        let modules: Vec<_> = state
            .results
            .borrow_mut()
            .drain(..)
            .map(|(id, error)| serde_json::json!({ "id": id, "error": error }))
            .collect();
        let payload = serde_json::json!({
            "taps": taps,
            "modules": modules,
            "devicesVersion": media_backend::devices_version(),
        });

        let script = format!(
            "(function(){{var s=globalThis[Symbol.for({key})];\
             return s===undefined?null:s.exchange({payload});}})()",
            key = js_string(&KEY),
        );
        state.in_flight.set(Some(Instant::now()));
        let answer = Rc::downgrade(&self.state);
        webview.evaluate_javascript(script, move |result| {
            let Some(state) = answer.upgrade() else {
                return;
            };
            state.in_flight.set(None);
            match result {
                Ok(JSValue::String(json)) => handle_answer(&state, &json),
                // No shim on this page (yet): nothing to say.
                Ok(JSValue::Null) => state.reset(),
                other => {
                    log::warn!("AudioWorklet: the exchange with the page failed: {other:?}");
                    state.reset();
                },
            }
        });
    }

    fn evaluate_module(&self, webview: &WebView, id: u64, source: &str) {
        // Sloppy outer function for `with`; the module itself is strict, as
        // worklet modules (ES modules) always are.
        let script = format!(
            "(function(){{var s=globalThis[Symbol.for({key})];with(s.scopeFor({id})){{\
             (function(){{\"use strict\";\n{source}\n}}).call(undefined);}}return true;}})()",
            key = js_string(&KEY),
        );
        let results = Rc::downgrade(&self.state);
        webview.evaluate_javascript(script, move |result| {
            if let Some(state) = results.upgrade() {
                let error = result.err().map(|error| format!("{error:?}"));
                if let Some(error) = &error {
                    log::warn!("AudioWorklet: module {id} failed to evaluate: {error}");
                }
                state.results.borrow_mut().push((id, error));
            }
        });
    }
}

/// What the shim answered: `{active, microphone, taps: [id...],
/// load: [{id, source}...], tracks: {id: {stopped, enabled}},
/// devices: {track id: device id or null}, errors: [...]}`.
fn handle_answer(state: &BridgeState, json: &str) {
    let Ok(answer) = serde_json::from_str::<serde_json::Value>(json) else {
        return state.reset();
    };
    state
        .active
        .set(answer["active"].as_bool().unwrap_or(false));
    state
        .microphone
        .set(answer["microphone"].as_bool().unwrap_or(false));
    let wanted = answer["taps"]
        .as_array()
        .map(|ids| ids.iter().filter_map(|id| id.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    state.set_taps(wanted);
    for error in answer["errors"].as_array().into_iter().flatten() {
        log::warn!("AudioWorklet: {}", error.as_str().unwrap_or_default());
    }
    if let Some(devices) = answer["devices"].as_object() {
        for (id, device) in devices {
            media_backend::set_track_device(id, device.as_str().map(str::to_owned));
        }
    }
    if let Some(tracks) = answer["tracks"].as_object() {
        for (id, track) in tracks {
            media_backend::set_track_state(
                id,
                track["stopped"].as_bool().unwrap_or(false),
                track["enabled"].as_bool().unwrap_or(true),
            );
        }
    }
    if let Some(loads) = answer["load"].as_array() {
        let mut pending = state.loads.borrow_mut();
        for load in loads {
            if let (Some(id), Some(source)) = (load["id"].as_u64(), load["source"].as_str()) {
                pending.push((id, source.to_owned()));
            }
        }
    }
}
