//! An iPhone's microphone without cpal, whose callback waits for good for a unit that is still starting, and holds up all other sound.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_audio_toolbox::{
    AURenderCallbackStruct, AudioComponentDescription, AudioComponentFindNext,
    AudioComponentInstanceDispose, AudioComponentInstanceNew, AudioOutputUnitStart,
    AudioOutputUnitStop, AudioUnit, AudioUnitInitialize, AudioUnitRender,
    AudioUnitRenderActionFlags, AudioUnitSetProperty, AudioUnitUninitialize,
    kAudioOutputUnitProperty_EnableIO, kAudioOutputUnitProperty_SetInputCallback,
    kAudioUnitManufacturer_Apple, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Global,
    kAudioUnitScope_Input, kAudioUnitScope_Output, kAudioUnitType_Output,
};
use objc2_avf_audio::{
    AVAudioSession, AVAudioSessionInterruptionNotification, AVAudioSessionInterruptionOptionKey,
    AVAudioSessionInterruptionOptions, AVAudioSessionInterruptionType,
    AVAudioSessionInterruptionTypeKey, AVAudioSessionMediaServicesWereLostNotification,
    AVAudioSessionMediaServicesWereResetNotification, AVAudioSessionRouteChangeNotification,
    AVAudioSessionRouteChangeReason, AVAudioSessionRouteChangeReasonKey,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp,
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked, kAudioFormatLinearPCM,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSNumber, NSString};

/// The system's unit for a device's sound, which the bindings leave out.
const REMOTE_IO: u32 = u32::from_be_bytes(*b"rioc");

const SPEAKER: u32 = 0;
const MICROPHONE: u32 = 1;

/// The most frames a unit hands over at once.
const MOST_FRAMES: usize = 4096;

const SAMPLE: u32 = size_of::<f32>() as u32;

type Heard = Box<dyn FnMut(&[f32]) + Send>;

type Observer = Retained<ProtocolObject<dyn NSObjectProtocol>>;

/// Dropping it closes the microphone.
pub(crate) struct Input {
    observers: Vec<Observer>,
    _unit: Arc<Mutex<Unit>>,
}

struct Unit {
    unit: AudioUnit,
    taking: *mut Taking,
    interrupted: bool,
}

// SAFETY: a unit may be started and stopped from any thread, one at a time.
unsafe impl Send for Unit {}

struct Taking {
    unit: AudioUnit,
    channels: u32,
    samples: Vec<f32>,
    heard: Heard,
}

impl Input {
    /// `heard` takes the sound, interleaved, and `lost` hears why the microphone has to be opened again.
    pub(crate) fn start(
        (rate, channels): (u32, u16),
        heard: impl FnMut(&[f32]) + Send + 'static,
        lost: impl Fn(&str) + Clone + 'static,
    ) -> Result<Self, String> {
        if rate == 0 || channels == 0 {
            return Err("no sound input device".to_owned());
        }
        let unit = Arc::new(Mutex::new(Unit::new((rate, channels), Box::new(heard))?));
        let input = Self {
            observers: watch(&unit, lost),
            _unit: unit.clone(),
        };
        held(&unit).start()?;
        Ok(input)
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        let center = NSNotificationCenter::defaultCenter();
        for observer in &self.observers {
            // SAFETY: what the center gave for it.
            unsafe { center.removeObserver(observer.as_ref()) };
        }
    }
}

fn held(unit: &Mutex<Unit>) -> MutexGuard<'_, Unit> {
    unit.lock().unwrap_or_else(PoisonError::into_inner)
}

fn done(status: i32) -> Result<(), String> {
    match status {
        0 => Ok(()),
        status => Err(format!("CoreAudio's error {status}")),
    }
}

impl Unit {
    fn new((rate, channels): (u32, u16), heard: Heard) -> Result<Self, String> {
        let wanted = AudioComponentDescription {
            componentType: kAudioUnitType_Output,
            componentSubType: REMOTE_IO,
            componentManufacturer: kAudioUnitManufacturer_Apple,
            componentFlags: 0,
            componentFlagsMask: 0,
        };
        let mut unit: AudioUnit = ptr::null_mut();
        // SAFETY: `wanted` and `unit` outlive the calls.
        unsafe {
            let component = AudioComponentFindNext(ptr::null_mut(), NonNull::from(&wanted));
            if component.is_null() {
                return Err("iOS has no microphone unit".to_owned());
            }
            done(AudioComponentInstanceNew(
                component,
                NonNull::from(&mut unit),
            ))?;
        }
        let channels = u32::from(channels);
        let made = Self {
            unit,
            taking: Box::into_raw(Box::new(Taking {
                unit,
                channels,
                samples: Vec::with_capacity(MOST_FRAMES * channels as usize),
                heard,
            })),
            interrupted: false,
        };
        let frame = channels * SAMPLE;
        let format = AudioStreamBasicDescription {
            mSampleRate: f64::from(rate),
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: frame,
            mFramesPerPacket: 1,
            mBytesPerFrame: frame,
            mChannelsPerFrame: channels,
            mBitsPerChannel: SAMPLE * 8,
            mReserved: 0,
        };
        let callback = AURenderCallbackStruct {
            inputProc: Some(take),
            inputProcRefCon: made.taking.cast(),
        };
        let (input, output) = (kAudioUnitScope_Input, kAudioUnitScope_Output);
        made.set(
            kAudioOutputUnitProperty_EnableIO,
            (input, MICROPHONE),
            &1u32,
        )?;
        made.set(kAudioOutputUnitProperty_EnableIO, (output, SPEAKER), &0u32)?;
        made.set(
            kAudioUnitProperty_StreamFormat,
            (output, MICROPHONE),
            &format,
        )?;
        made.set(
            kAudioOutputUnitProperty_SetInputCallback,
            (kAudioUnitScope_Global, SPEAKER),
            &callback,
        )?;
        // SAFETY: a unit just made.
        done(unsafe { AudioUnitInitialize(unit) })?;
        Ok(made)
    }

    fn set<T>(&self, property: u32, (scope, side): (u32, u32), value: &T) -> Result<(), String> {
        // SAFETY: `value` is of the property's type, and the unit copies it.
        done(unsafe {
            AudioUnitSetProperty(
                self.unit,
                property,
                scope,
                side,
                ptr::from_ref(value).cast::<c_void>(),
                size_of::<T>() as u32,
            )
        })
    }

    fn start(&mut self) -> Result<(), String> {
        self.interrupted = false;
        // SAFETY: a unit that is ready.
        done(unsafe { AudioOutputUnitStart(self.unit) })
    }

    fn interrupt(&mut self) {
        self.interrupted = true;
        // SAFETY: as in `start`.
        unsafe { AudioOutputUnitStop(self.unit) };
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        // SAFETY: nothing else has the unit, and its thread has ended once it is disposed of.
        unsafe {
            AudioOutputUnitStop(self.unit);
            AudioUnitUninitialize(self.unit);
            AudioComponentInstanceDispose(self.unit);
            drop(Box::from_raw(self.taking));
        }
    }
}

/// Asks the unit for nothing but the sound, as anything else waits for the unit's lock.
unsafe extern "C-unwind" fn take(
    taking: NonNull<c_void>,
    flags: NonNull<AudioUnitRenderActionFlags>,
    time: NonNull<AudioTimeStamp>,
    side: u32,
    frames: u32,
    _: *mut AudioBufferList,
) -> i32 {
    // SAFETY: the unit's `Taking`, which only this thread uses.
    let taking = unsafe { taking.cast::<Taking>().as_mut() };
    let count = (frames * taking.channels) as usize;
    taking.samples.resize(count, 0.0);
    let mut list = AudioBufferList {
        mNumberBuffers: 1,
        mBuffers: [AudioBuffer {
            mNumberChannels: taking.channels,
            mDataByteSize: count as u32 * SAMPLE,
            mData: taking.samples.as_mut_ptr().cast(),
        }],
    };
    // SAFETY: a list with room for `frames`.
    let status = unsafe {
        AudioUnitRender(
            taking.unit,
            flags.as_ptr(),
            time,
            side,
            frames,
            NonNull::from(&mut list),
        )
    };
    if status == 0 {
        let count = count.min((list.mBuffers[0].mDataByteSize / SAMPLE) as usize);
        (taking.heard)(&taking.samples[..count]);
    }
    status
}

fn watch(unit: &Arc<Mutex<Unit>>, lost: impl Fn(&str) + Clone + 'static) -> Vec<Observer> {
    let unit = Arc::downgrade(unit);
    let interrupted = move |notification: &NSNotification| {
        // SAFETY: constants of the system.
        let (kind, options) = unsafe {
            (
                number(notification, AVAudioSessionInterruptionTypeKey),
                number(notification, AVAudioSessionInterruptionOptionKey),
            )
        };
        let (Some(kind), Some(unit)) = (kind, unit.upgrade()) else {
            return;
        };
        if AVAudioSessionInterruptionType(kind) == AVAudioSessionInterruptionType::Began {
            held(&unit).interrupt();
        } else if AVAudioSessionInterruptionOptions(options.unwrap_or(0))
            .contains(AVAudioSessionInterruptionOptions::ShouldResume)
            // SAFETY: the app's one audio session.
            && unsafe { AVAudioSession::sharedInstance().setActive_error(true) }.is_ok()
        {
            let mut unit = held(&unit);
            if unit.interrupted
                && let Err(error) = unit.start()
            {
                eprintln!("plaa: sound input after an interruption: {error}");
            }
        }
    };
    let rerouted = {
        let lost = lost.clone();
        move |notification: &NSNotification| {
            // SAFETY: a constant of the system.
            let reason = number(notification, unsafe { AVAudioSessionRouteChangeReasonKey });
            let Some(reason) = reason.map(AVAudioSessionRouteChangeReason) else {
                return;
            };
            if [
                AVAudioSessionRouteChangeReason::CategoryChange,
                AVAudioSessionRouteChangeReason::Override,
                AVAudioSessionRouteChangeReason::RouteConfigurationChange,
                AVAudioSessionRouteChangeReason::NoSuitableRouteForCategory,
            ]
            .contains(&reason)
            {
                lost("the sound's route changed");
            }
        }
    };
    let gone = move |_: &NSNotification| lost("the system's sound started anew");
    // SAFETY: constants of the system.
    unsafe {
        [
            on(AVAudioSessionInterruptionNotification, interrupted),
            on(AVAudioSessionRouteChangeNotification, rerouted),
            on(
                AVAudioSessionMediaServicesWereLostNotification,
                gone.clone(),
            ),
            on(AVAudioSessionMediaServicesWereResetNotification, gone),
        ]
    }
    .into_iter()
    .flatten()
    .collect()
}

fn on(name: Option<&NSString>, then: impl Fn(&NSNotification) + 'static) -> Option<Observer> {
    let block = RcBlock::new(move |notification: NonNull<NSNotification>| {
        // SAFETY: the center's own, for as long as the call.
        then(unsafe { notification.as_ref() });
    });
    // SAFETY: the block keeps what it uses.
    Some(unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(name?),
            None,
            None,
            &block,
        )
    })
}

fn number(notification: &NSNotification, key: Option<&NSString>) -> Option<usize> {
    let told = notification.userInfo()?.objectForKey(key?)?;
    Some(told.downcast::<NSNumber>().ok()?.unsignedIntegerValue())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use crate::record::Microphone;
    use crate::ring::{Ringer, Tone};

    /// With cpal's input, CoreAudio locked up within some twenty of these.
    #[test]
    fn a_microphone_opens_each_time_a_ring_ends() {
        // A simulator just started has no sound for a while.
        let began = Instant::now();
        while let Err(error) = Microphone::open(None) {
            assert!(began.elapsed() < Duration::from_secs(120), "{error}");
            std::thread::sleep(Duration::from_secs(1));
        }
        eprintln!("sound after {:?}", began.elapsed());
        for round in 1..=120 {
            let ringer = Ringer::start(None, 0.3, Tone::Chime);
            std::thread::sleep(Duration::from_millis(250));
            let microphone = Microphone::open(None);
            let began = Instant::now();
            drop(ringer);
            assert!(began.elapsed() < Duration::from_secs(1), "round {round}");
            let microphone = microphone.unwrap_or_else(|error| panic!("round {round}: {error}"));
            let tap = microphone.tap();
            tap.start();
            let heard = (0..20).any(|_| !tap.take(Duration::from_millis(100)).is_empty());
            tap.end();
            assert!(heard, "round {round}: no sound");
        }
    }

    /// A call opens its sound and its microphone at once. Two at once locked each
    /// other up at times as a process opened its first, and iOS ended it.
    #[test]
    fn sound_opens_and_closes_all_at_once() {
        fn opens<T>(open: impl Fn() -> Option<T>) -> T {
            let began = Instant::now();
            loop {
                if let Some(opened) = open() {
                    return opened;
                }
                assert!(began.elapsed() < Duration::from_secs(60), "no sound");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        for _ in 1..=20 {
            let ringer = Ringer::start(None, 0.1, Tone::Chime);
            let microphones = [true, false].map(|call| {
                std::thread::spawn(move || {
                    drop(opens(|| {
                        if call {
                            Microphone::open_for_call(None, Duration::from_millis(10)).ok()
                        } else {
                            Microphone::open(None).ok()
                        }
                    }));
                })
            });
            let output = opens(|| {
                let clock = std::sync::Arc::new(crate::clock::Clock::new());
                crate::audio::Output::open(clock, 0.1, false, None).ok()
            });
            drop(ringer);
            for microphone in microphones {
                microphone.join().unwrap();
            }
            drop(output);
        }
    }
}
