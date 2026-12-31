use std::ptr::{NonNull, null_mut};

use ndk_sys as ffi;

const DONE: i32 = ffi::AAUDIO_OK;
const WAIT: i64 = 100_000_000;

/// The microphone, with one channel of whole numbers.
pub struct Stream(NonNull<ffi::AAudioStream>);

impl Stream {
    /// Runs once it is open.
    pub fn open(rate: i32) -> Option<Self> {
        let (mut builder, mut stream) = (null_mut(), null_mut());
        // SAFETY: each thing made is checked, and the builder is freed once.
        unsafe {
            if ffi::AAudio_createStreamBuilder(&mut builder) != DONE {
                return None;
            }
            ffi::AAudioStreamBuilder_setDirection(builder, ffi::AAUDIO_DIRECTION_INPUT as i32);
            ffi::AAudioStreamBuilder_setChannelCount(builder, 1);
            ffi::AAudioStreamBuilder_setSampleRate(builder, rate);
            ffi::AAudioStreamBuilder_setFormat(builder, ffi::AAUDIO_FORMAT_PCM_I16);
            let status = ffi::AAudioStreamBuilder_openStream(builder, &mut stream);
            ffi::AAudioStreamBuilder_delete(builder);
            let stream = NonNull::new(stream).filter(|_| status == DONE).map(Self)?;
            (ffi::AAudioStream_requestStart(stream.0.as_ptr()) == DONE).then_some(stream)
        }
    }

    /// How many samples came by now, waiting a moment for them. None once the system has ended the stream, as it does
    /// when a headset is plugged in or out.
    pub fn read(&self, room: &mut [i16]) -> Option<usize> {
        let (into, count) = (room.as_mut_ptr().cast(), room.len() as i32);
        // SAFETY: there is room for as many samples as are asked for.
        let read = unsafe { ffi::AAudioStream_read(self.0.as_ptr(), into, count, WAIT) };
        usize::try_from(read).ok()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: it's this one's own.
        unsafe {
            ffi::AAudioStream_requestStop(self.0.as_ptr());
            ffi::AAudioStream_close(self.0.as_ptr());
        }
    }
}
