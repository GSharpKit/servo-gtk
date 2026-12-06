/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::{Arc, Mutex};

use dom_struct::dom_struct;
use embedder_traits::AllowOrDeny;
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::reflector::reflect_dom_object;
use servo_base::generic_channel::GenericCallback;
use servo_media::ServoMedia;
use servo_media::streams::MediaStreamType;
use servo_media::streams::capture::{Constrain, ConstrainRange, MediaTrackConstraintSet};

use crate::conversions::Convert;
use crate::dom::bindings::codegen::Bindings::MediaDevicesBinding::{
    MediaDevicesMethods, MediaStreamConstraints,
};
use crate::dom::bindings::codegen::Bindings::PermissionStatusBinding::{
    PermissionName, PermissionState,
};
use crate::dom::bindings::codegen::UnionTypes::{
    BooleanOrMediaTrackConstraints, ClampedUnsignedLongOrConstrainULongRange as ConstrainULong,
    DoubleOrConstrainDoubleRange as ConstrainDouble,
};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::media::mediadeviceinfo::MediaDeviceInfo;
use crate::dom::media::mediastream::MediaStream;
use crate::dom::media::mediastreamtrack::MediaStreamTrack;
use crate::dom::permissions::{
    AsyncPermissionRequest, record_permission_request_result, request_permission_to_use_async,
};
use crate::dom::promise::{Promise, RootedPromise};

#[dom_struct]
pub(crate) struct MediaDevices {
    eventtarget: EventTarget,
}

impl MediaDevices {
    pub(crate) fn new_inherited() -> MediaDevices {
        MediaDevices {
            eventtarget: EventTarget::new_inherited(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<MediaDevices> {
        reflect_dom_object(cx, Box::new(MediaDevices::new_inherited()), global)
    }
}

impl MediaDevicesMethods<crate::DomTypeHolder> for MediaDevices {
    /// <https://w3c.github.io/mediacapture-main/#dom-mediadevices-getusermedia>
    ///
    /// LOCAL PATCH (servo-gtk): ask for permission first. Upstream created
    /// the capture streams and resolved right away, so any page got the
    /// microphone (and camera) without the user being asked. Now each
    /// requested kind needs its permission ("microphone", "camera") from the
    /// embedder through the Permissions machinery -- the same asynchronous
    /// path geolocation uses, so `permissions.query()` reflects the answer --
    /// and a refusal rejects with NotAllowedError. An embedder that does not
    /// answer denies. A requested kind without a device rejects with
    /// NotFoundError instead of resolving with a stream that lacks it, and
    /// asking for neither audio nor video is a TypeError, as specified.
    fn GetUserMedia(
        &self,
        cx: &mut CurrentRealm,
        constraints: &MediaStreamConstraints,
    ) -> RootedPromise {
        let p = Promise::new_in_realm(cx);
        let audio = convert_constraints(&constraints.audio);
        let video = convert_constraints(&constraints.video);

        // Step 3 (requestedMediaTypes is empty).
        if audio.is_none() && video.is_none() {
            p.reject_error(
                cx,
                Error::Type(c"getUserMedia() needs audio or video to be requested".to_owned()),
            );
            return p;
        }

        // Popped from the end: the microphone is asked for first.
        let mut permissions = Vec::new();
        if video.is_some() {
            permissions.push(PermissionName::Camera);
        }
        if audio.is_some() {
            permissions.push(PermissionName::Microphone);
        }

        let request = GetUserMediaRequest {
            promise: TrustedPromise::from(&p),
            media_devices: Trusted::new(self),
            audio,
            video,
        };
        obtain_permissions(cx, request, permissions);
        p
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediadevices-enumeratedevices>
    fn EnumerateDevices(&self, cx: &mut JSContext) -> RootedPromise {
        // Step 1.
        let mut realm = CurrentRealm::assert(cx);
        let p = Promise::new_in_realm(&mut realm);

        // Step 2.
        // XXX These steps should be run in parallel.
        // XXX Steps 2.1 - 2.4

        // Step 2.5
        let media = ServoMedia::get();
        let device_monitor = media.get_device_monitor();
        let result_list = device_monitor
            .enumerate_devices()
            .map(|devices| {
                devices
                    .iter()
                    .map(|device| {
                        // XXX The media backend has no way to group devices yet.
                        MediaDeviceInfo::new(
                            cx,
                            &self.global(),
                            &device.device_id,
                            device.kind.convert(),
                            &device.label,
                            "",
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        p.resolve_native(cx, &result_list);

        // Step 3.
        p
    }
}

/// A getUserMedia() call waiting for its permissions. LOCAL PATCH, see
/// [`MediaDevices::GetUserMedia`].
struct GetUserMediaRequest {
    promise: TrustedPromise,
    media_devices: Trusted<MediaDevices>,
    audio: Option<MediaTrackConstraintSet>,
    video: Option<MediaTrackConstraintSet>,
}

/// Obtain the permissions in `needed` one after the other -- asking the user
/// through the embedder where they are not settled yet -- then create the
/// streams. The first one not granted rejects with NotAllowedError.
fn obtain_permissions(
    cx: &mut JSContext,
    request: GetUserMediaRequest,
    mut needed: Vec<PermissionName>,
) {
    let Some(name) = needed.pop() else {
        return create_streams(cx, request);
    };
    let global = request.media_devices.root().global();

    // The callback is an Fn but answers once: it takes the request out.
    let pending = Arc::new(Mutex::new(Some((request, needed))));
    let answer = pending.clone();
    let task_source = global
        .task_manager()
        .dom_manipulation_task_source()
        .to_sendable();
    let callback = GenericCallback::new(move |response: Result<AllowOrDeny, _>| {
        let Some((request, needed)) = answer.lock().ok().and_then(|mut pending| pending.take())
        else {
            return;
        };
        task_source.queue(task!(get_user_media_permission: move |cx| {
            let global = request.media_devices.root().global();
            let state = match response {
                Ok(response) => record_permission_request_result(name, &global, response),
                Err(_) => PermissionState::Denied,
            };
            permission_settled(cx, request, needed, name, state);
        }));
    })
    .expect("Could not create callback in script.");

    if let AsyncPermissionRequest::Settled(state) =
        request_permission_to_use_async(name, &global, callback)
    {
        // Already known (granted or denied before): no prompt, no callback.
        let Some((request, needed)) = pending.lock().ok().and_then(|mut pending| pending.take())
        else {
            return;
        };
        permission_settled(cx, request, needed, name, state);
    }
}

fn permission_settled(
    cx: &mut JSContext,
    request: GetUserMediaRequest,
    needed: Vec<PermissionName>,
    name: PermissionName,
    state: PermissionState,
) {
    if state == PermissionState::Granted {
        return obtain_permissions(cx, request, needed);
    }
    let what = match name {
        PermissionName::Camera => "camera",
        _ => "microphone",
    };
    request.promise.root(cx).reject_error(
        cx,
        Error::NotAllowed(Some(format!("Permission to use the {what} was denied"))),
    );
}

/// Every requested permission is granted: create the capture streams.
fn create_streams(cx: &mut JSContext, request: GetUserMediaRequest) {
    let global = request.media_devices.root().global();
    let promise = request.promise.root(cx);
    let media = ServoMedia::get();
    let stream = MediaStream::new(cx, &global);
    if let Some(constraints) = request.audio {
        let Some(audio) = media.create_audioinput_stream(constraints) else {
            promise.reject_error(cx, Error::NotFound(Some("No microphone found".to_owned())));
            return;
        };
        let track = MediaStreamTrack::new(cx, &global, audio, MediaStreamType::Audio);
        stream.add_track(&track);
    }
    if let Some(constraints) = request.video {
        let Some(video) = media.create_videoinput_stream(constraints) else {
            promise.reject_error(cx, Error::NotFound(Some("No camera found".to_owned())));
            return;
        };
        let track = MediaStreamTrack::new(cx, &global, video, MediaStreamType::Video);
        stream.add_track(&track);
    }
    promise.resolve_native(cx, &stream);
}

fn convert_constraints(js: &BooleanOrMediaTrackConstraints) -> Option<MediaTrackConstraintSet> {
    match js {
        BooleanOrMediaTrackConstraints::Boolean(false) => None,
        BooleanOrMediaTrackConstraints::Boolean(true) => Some(Default::default()),
        BooleanOrMediaTrackConstraints::MediaTrackConstraints(c) => Some(MediaTrackConstraintSet {
            height: c.parent.height.as_ref().and_then(convert_culong),
            width: c.parent.width.as_ref().and_then(convert_culong),
            aspect: c.parent.aspectRatio.as_ref().and_then(convert_cdouble),
            frame_rate: c.parent.frameRate.as_ref().and_then(convert_cdouble),
            sample_rate: c.parent.sampleRate.as_ref().and_then(convert_culong),
        }),
    }
}

fn convert_culong(js: &ConstrainULong) -> Option<Constrain<u32>> {
    match js {
        ConstrainULong::ClampedUnsignedLong(val) => Some(Constrain::Value(*val)),
        ConstrainULong::ConstrainULongRange(range) => {
            if range.parent.min.is_some() || range.parent.max.is_some() {
                Some(Constrain::Range(ConstrainRange {
                    min: range.parent.min,
                    max: range.parent.max,
                    ideal: range.ideal,
                }))
            } else {
                range.exact.map(Constrain::Value)
            }
        },
    }
}

fn convert_cdouble(js: &ConstrainDouble) -> Option<Constrain<f64>> {
    match js {
        ConstrainDouble::Double(val) => Some(Constrain::Value(**val)),
        ConstrainDouble::ConstrainDoubleRange(range) => {
            if range.parent.min.is_some() || range.parent.max.is_some() {
                Some(Constrain::Range(ConstrainRange {
                    min: range.parent.min.map(|x| *x),
                    max: range.parent.max.map(|x| *x),
                    ideal: range.ideal.map(|x| *x),
                }))
            } else {
                range.exact.map(|exact| Constrain::Value(*exact))
            }
        },
    }
}
