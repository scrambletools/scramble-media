//! The cameras macOS lists, through AVFoundation: built in, plugged in,
//! and iPhones as Continuity Camera, by name, as `camera_avf` opens them
//! and FFmpeg's avfoundation input could.

#![allow(unsafe_code)]

use objc2::rc::Retained;
use objc2_av_foundation::{
    AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDevicePosition,
    AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeContinuityCamera,
    AVCaptureDeviceTypeExternal, AVMediaTypeVideo,
};
use objc2_foundation::NSArray;

use super::Camera;

/// The video devices macOS lists: built in, plugged in, and iPhones.
fn devices() -> Vec<Retained<AVCaptureDevice>> {
    // SAFETY: AVFoundation's discovery of video devices, with its own
    // constants.
    unsafe {
        let Some(video) = AVMediaTypeVideo else {
            return Vec::new();
        };
        let types = NSArray::from_slice(&[
            AVCaptureDeviceTypeBuiltInWideAngleCamera,
            AVCaptureDeviceTypeExternal,
            AVCaptureDeviceTypeContinuityCamera,
        ]);
        let session =
            AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
                &types,
                Some(video),
                AVCaptureDevicePosition::Unspecified,
            );
        session.devices().to_vec()
    }
}

pub fn cameras() -> Vec<Camera> {
    devices()
        .iter()
        .map(|device| {
            // SAFETY: a plain query of a device the system listed.
            let name = unsafe { device.localizedName() }.to_string();
            Camera {
                input: "avfoundation".to_owned(),
                id: name.clone(),
                name,
            }
        })
        .collect()
}

/// The device `cameras` lists by `name`.
pub(super) fn device(name: &str) -> Option<Retained<AVCaptureDevice>> {
    devices()
        .into_iter()
        // SAFETY: as in `cameras`.
        .find(|device| unsafe { device.localizedName() }.to_string() == name)
}

pub fn is_front(name: &str) -> bool {
    device(name)
        // SAFETY: as in `cameras`.
        .is_some_and(|device| unsafe { device.position() } == AVCaptureDevicePosition::Front)
}
