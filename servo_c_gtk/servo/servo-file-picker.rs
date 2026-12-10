//! C ABI for the file picker Servo asks the embedder to show.
//!
//! Activating an `<input type="file">` -- a click on it, or the page's own
//! `input.click()` -- makes Servo ask for files. Servo has no dialog of its
//! own, so the request reaches C as one opaque [`ServoFilePicker`]. The host
//! owns it until it calls exactly one of [`servo_file_picker_submit`] or
//! [`servo_file_picker_dismiss`], which may happen later -- a native file
//! dialog is asynchronous. The chosen files then show up in the input's
//! `files`, and the page reads or uploads them as usual.
//!
//! Only paths the user picked are ever handed to Servo: the picker cannot be
//! answered with anything the page chose.

use std::ffi::{CStr, CString, c_char};
use std::path::PathBuf;
use std::ptr;

use servo::FilePicker;

/// A pending file picker, owned by the host until it is submitted or
/// dismissed. The filters are converted once so the accessors can hand out
/// pointers that stay valid for the picker's lifetime.
pub struct ServoFilePicker {
    picker: FilePicker,
    /// File extensions from the input's `accept` attribute, without the
    /// leading dot ("mp3", "wav"). Empty: any file.
    filters: Vec<CString>,
}

impl ServoFilePicker {
    pub(crate) fn new(picker: FilePicker) -> Self {
        let filters = picker
            .filter_patterns()
            .iter()
            .filter_map(|pattern| CString::new(pattern.0.as_str()).ok())
            .collect();
        Self { picker, filters }
    }
}

/// Turn a path from the host back into a `PathBuf`. GLib hands out file names
/// in the platform's own encoding -- raw bytes on Unix, UTF-8 on Windows -- so
/// that is what is expected here.
fn path_from_c(path: &CStr) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.to_bytes();
        (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        path.to_str()
            .ok()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    }
}

/// Whether the page allows more than one file (`<input multiple>`).
///
/// # Safety
/// `picker` must be a live picker from the file-picker callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_file_picker_get_select_multiple(
    picker: *const ServoFilePicker,
) -> bool {
    unsafe { picker.as_ref() }.is_some_and(|picker| picker.picker.allow_select_multiple())
}

/// Whether the page wants a folder rather than files (`<input
/// webkitdirectory>`). Submit the folder's path; Servo hands the page every
/// file below it.
///
/// # Safety
/// `picker` must be a live picker from the file-picker callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_file_picker_get_select_directory(
    picker: *const ServoFilePicker,
) -> bool {
    unsafe { picker.as_ref() }.is_some_and(|picker| picker.picker.select_directory())
}

/// Number of file-extension filters from the input's `accept` attribute. 0
/// means the page accepts any file.
///
/// # Safety
/// `picker` must be a live picker from the file-picker callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_file_picker_get_n_filters(picker: *const ServoFilePicker) -> usize {
    unsafe { picker.as_ref() }.map_or(0, |picker| picker.filters.len())
}

/// Filter `index`: a file extension without the leading dot, e.g. "mp3"; NULL
/// for an index out of range. Valid until the picker is finished.
///
/// # Safety
/// `picker` must be a live picker from the file-picker callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_file_picker_get_filter(
    picker: *const ServoFilePicker,
    index: usize,
) -> *const c_char {
    unsafe { picker.as_ref() }
        .and_then(|picker| picker.filters.get(index))
        .map_or(ptr::null(), |filter| filter.as_ptr())
}

/// Hand the chosen files to the page and free the picker. `paths` holds
/// `n_paths` file names in the platform's file-name encoding (what GLib's
/// `g_file_get_path()` returns). NULL or empty entries are skipped; with no
/// usable path left this is a dismiss. When the page does not allow multiple
/// files only the first is used.
///
/// # Safety
/// `picker` must be a live picker from the file-picker callback; it is freed
/// and must not be used again. `paths` must point to `n_paths` pointers, each
/// NULL or a NUL-terminated string, or be NULL when `n_paths` is 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_file_picker_submit(
    picker: *mut ServoFilePicker,
    paths: *const *const c_char,
    n_paths: usize,
) {
    if picker.is_null() {
        return;
    }
    let mut picker = unsafe { Box::from_raw(picker) }.picker;

    let mut chosen: Vec<PathBuf> = if paths.is_null() {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(paths, n_paths) }
            .iter()
            .filter(|path| !path.is_null())
            .filter_map(|&path| path_from_c(unsafe { CStr::from_ptr(path) }))
            .collect()
    };
    if !picker.allow_select_multiple() {
        chosen.truncate(1);
    }

    if chosen.is_empty() {
        picker.dismiss();
    } else {
        picker.select(&chosen);
        picker.submit();
    }
}

/// Close the picker without choosing anything, and free it. The input keeps
/// the files it had.
///
/// # Safety
/// `picker` must be a live picker from the file-picker callback; it is freed
/// and must not be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_file_picker_dismiss(picker: *mut ServoFilePicker) {
    if !picker.is_null() {
        unsafe { Box::from_raw(picker) }.picker.dismiss();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_paths_are_rejected() {
        assert!(path_from_c(c"").is_none());
    }

    #[test]
    fn paths_round_trip() {
        assert_eq!(
            path_from_c(c"/tmp/optagelse.mp3"),
            Some(PathBuf::from("/tmp/optagelse.mp3"))
        );
    }
}
