//! Android's files: apps hand one another `content://` addresses, which
//! FFmpeg opens through the Java machine it is given here. An address says
//! nothing of the file's name, so the app says what each is called.
#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::{c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

pub use crate::camera_android::set_display_rotation;

unsafe extern "C" {
    fn av_jni_set_java_vm(vm: *mut c_void, log: *mut c_void) -> c_int;
    fn av_jni_set_android_app_ctx(context: *mut c_void, log: *mut c_void) -> c_int;
}

static NAMES: Mutex<Option<HashMap<PathBuf, String>>> = Mutex::new(None);

/// Gives FFmpeg the Java machine and the app, for `content://` files and
/// the phone's own decoders and encoders.
///
/// # Safety
///
/// `vm` is the process's `JavaVM`, and `context` a global reference to an
/// `android.content.Context` that is never let go of.
pub unsafe fn set_java(vm: *mut c_void, context: *mut c_void) {
    // SAFETY: both live as long as the process, as the caller promises.
    unsafe {
        av_jni_set_java_vm(vm, std::ptr::null_mut());
        av_jni_set_android_app_ctx(context, std::ptr::null_mut());
    }
}

/// Says what the file at the `content://` address `path` is called.
pub fn set_name(path: PathBuf, name: String) {
    NAMES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_default()
        .insert(path, name);
}

/// What `path` is called, where the app said.
pub fn name(path: &Path) -> Option<String> {
    NAMES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()?
        .get(path)
        .cloned()
}
