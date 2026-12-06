//! C ABI for the permission prompts Servo asks the embedder to answer.
//!
//! Page features that need the user's consent -- the microphone and camera
//! for `getUserMedia()`, geolocation, notifications -- ask through
//! `WebViewDelegate::request_permission`. The request reaches C as one opaque
//! [`ServoPermissionRequest`]; the host owns it until it calls exactly one of
//! [`servo_permission_request_allow`] or [`servo_permission_request_deny`],
//! which may happen later -- after a dialog. Servo remembers the answer for
//! the page (so `navigator.permissions.query()` reports it) until it is
//! reloaded; remembering it longer is up to the host.
//!
//! Failing closed: a request that is freed unanswered, or that arrives while
//! no callback is registered, is denied.

use std::ffi::{CString, c_char};
use std::ptr;

use servo::{PermissionFeature, PermissionRequest};

/// `SERVO_PERMISSION_*` values, part of the ABI; keep in sync with
/// `servo-webview.h`.
mod servo_permission {
    pub const GEOLOCATION: u32 = 0;
    pub const NOTIFICATIONS: u32 = 1;
    pub const PUSH: u32 = 2;
    pub const MIDI: u32 = 3;
    pub const CAMERA: u32 = 4;
    pub const MICROPHONE: u32 = 5;
    pub const SPEAKER: u32 = 6;
    pub const DEVICE_INFO: u32 = 7;
    pub const BACKGROUND_SYNC: u32 = 8;
    pub const BLUETOOTH: u32 = 9;
    pub const PERSISTENT_STORAGE: u32 = 10;
    pub const SCREEN_WAKE_LOCK: u32 = 11;
    pub const GAMEPAD: u32 = 12;
}

fn feature_to_c(feature: PermissionFeature) -> u32 {
    use servo_permission::*;
    match feature {
        PermissionFeature::Geolocation => GEOLOCATION,
        PermissionFeature::Notifications => NOTIFICATIONS,
        PermissionFeature::Push => PUSH,
        PermissionFeature::Midi => MIDI,
        PermissionFeature::Camera => CAMERA,
        PermissionFeature::Microphone => MICROPHONE,
        PermissionFeature::Speaker => SPEAKER,
        PermissionFeature::DeviceInfo => DEVICE_INFO,
        PermissionFeature::BackgroundSync => BACKGROUND_SYNC,
        PermissionFeature::Bluetooth => BLUETOOTH,
        PermissionFeature::PersistentStorage => PERSISTENT_STORAGE,
        PermissionFeature::ScreenWakeLock(_) => SCREEN_WAKE_LOCK,
        PermissionFeature::Gamepad => GAMEPAD,
    }
}

/// A pending permission request, owned by the host until it is answered.
pub struct ServoPermissionRequest {
    request: PermissionRequest,
    feature: u32,
    /// The URL of the page asking, converted once so the accessor can hand
    /// out a pointer that stays valid for the request's lifetime.
    url: Option<CString>,
}

impl ServoPermissionRequest {
    pub(crate) fn new(request: PermissionRequest, url: Option<&str>) -> Self {
        Self {
            feature: feature_to_c(request.feature()),
            url: url.and_then(|url| CString::new(url).ok()),
            request,
        }
    }
}

/// The `SERVO_PERMISSION_*` feature asked for.
///
/// # Safety
/// `request` must be a live request from the permission callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_permission_request_get_feature(
    request: *const ServoPermissionRequest,
) -> u32 {
    unsafe { request.as_ref() }.map_or(u32::MAX, |request| request.feature)
}

/// The URL of the page asking (UTF-8), or NULL if unknown. Valid until the
/// request is answered. Show its origin to the user: that is who gets the
/// permission.
///
/// # Safety
/// `request` must be a live request from the permission callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_permission_request_get_url(
    request: *const ServoPermissionRequest,
) -> *const c_char {
    unsafe { request.as_ref() }
        .and_then(|request| request.url.as_ref())
        .map_or(ptr::null(), |url| url.as_ptr())
}

/// Grant the permission, and free the request.
///
/// # Safety
/// `request` must be a live request from the permission callback; it is
/// freed and must not be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_permission_request_allow(request: *mut ServoPermissionRequest) {
    if !request.is_null() {
        unsafe { Box::from_raw(request) }.request.allow();
    }
}

/// Refuse the permission, and free the request.
///
/// # Safety
/// `request` must be a live request from the permission callback; it is
/// freed and must not be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_permission_request_deny(request: *mut ServoPermissionRequest) {
    if !request.is_null() {
        unsafe { Box::from_raw(request) }.request.deny();
    }
}

#[cfg(test)]
mod tests {
    use servo::WakeLockType;

    use super::*;

    #[test]
    fn media_features_have_stable_values() {
        assert_eq!(feature_to_c(PermissionFeature::Microphone), servo_permission::MICROPHONE);
        assert_eq!(feature_to_c(PermissionFeature::Camera), servo_permission::CAMERA);
        assert_eq!(
            feature_to_c(PermissionFeature::ScreenWakeLock(WakeLockType::Screen)),
            servo_permission::SCREEN_WAKE_LOCK
        );
    }
}
