use std::ffi::c_void;
use std::sync::OnceLock;

use jni::objects::{JObject, JValue};
use jni::{JNIEnv, JavaVM};

pub type Java<T> = jni::errors::Result<T>;

static JAVA: OnceLock<(usize, usize)> = OnceLock::new();

/// To be called before anything else here. `vm` must be the process's `JavaVM`, and `context` a global reference to a
/// `Context` that is never freed.
#[allow(clippy::missing_safety_doc)]
pub unsafe fn set_java(vm: *mut c_void, context: *mut c_void) {
    let _ = JAVA.set((vm as usize, context as usize));
}

/// The thread belongs to the Java machine until this returns.
pub fn with<T>(run: impl FnOnce(&mut JNIEnv, &JObject) -> Java<T>) -> Option<T> {
    let &(vm, context) = JAVA.get()?;
    // SAFETY: both live as long as the process, as the caller of `set_java` promised.
    let (vm, context) = unsafe {
        (
            JavaVM::from_raw(vm as *mut _).ok()?,
            JObject::from_raw(context as *mut _),
        )
    };
    let mut env = vm.attach_current_thread().ok()?;
    let result = env.with_local_frame(32, |env| run(env, &context));
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    result.ok()
}

pub fn allowed(permission: &str) -> bool {
    let granted = with(|env, context| {
        let name = env.new_string(format!("android.permission.{permission}"))?;
        env.call_method(
            context,
            "checkSelfPermission",
            "(Ljava/lang/String;)I",
            &[JValue::from(&name)],
        )?
        .i()
    });
    granted == Some(0)
}

/// Whether the app is on the screen, or has a foreground service.
pub fn is_shown() -> bool {
    const VISIBLE: i32 = 200;
    let importance = with(|env, _| {
        let state = env.new_object(
            "android/app/ActivityManager$RunningAppProcessInfo",
            "()V",
            &[],
        )?;
        env.call_static_method(
            "android/app/ActivityManager",
            "getMyMemoryState",
            "(Landroid/app/ActivityManager$RunningAppProcessInfo;)V",
            &[JValue::from(&state)],
        )?;
        env.get_field(&state, "importance", "I")?.i()
    });
    importance.is_none_or(|importance| importance <= VISIBLE)
}

/// The quarters by which the screen is turned.
pub fn screen_turned() -> u8 {
    let turned = with(|env, context| {
        let name = env.new_string("display")?;
        let screens = env
            .call_method(
                context,
                "getSystemService",
                "(Ljava/lang/String;)Ljava/lang/Object;",
                &[JValue::from(&name)],
            )?
            .l()?;
        let screen = env
            .call_method(
                screens,
                "getDisplay",
                "(I)Landroid/view/Display;",
                &[JValue::Int(0)],
            )?
            .l()?;
        env.call_method(screen, "getRotation", "()I", &[])?.i()
    });
    turned.map_or(0, |turned| turned.rem_euclid(4) as u8)
}

/// Whether the first encoder of this kind, which is the one that will be used, takes this size.
pub fn encoder_takes(kind: &str, (width, height): (i32, i32)) -> bool {
    let takes = with(|env, _| {
        let list = env.new_object("android/media/MediaCodecList", "(I)V", &[JValue::Int(0)])?;
        let codecs: jni::objects::JObjectArray = env
            .call_method(
                list,
                "getCodecInfos",
                "()[Landroid/media/MediaCodecInfo;",
                &[],
            )?
            .l()?
            .into();
        let kind = env.new_string(kind)?;
        for number in 0..env.get_array_length(&codecs)? {
            let codec = env.get_object_array_element(&codecs, number)?;
            if !env.call_method(&codec, "isEncoder", "()Z", &[])?.z()? {
                continue;
            }
            let about = env.call_method(
                &codec,
                "getCapabilitiesForType",
                "(Ljava/lang/String;)Landroid/media/MediaCodecInfo$CodecCapabilities;",
                &[JValue::from(&kind)],
            );
            let Ok(about) = about else {
                env.exception_clear()?;
                continue;
            };
            let sizes = env
                .call_method(
                    about.l()?,
                    "getVideoCapabilities",
                    "()Landroid/media/MediaCodecInfo$VideoCapabilities;",
                    &[],
                )?
                .l()?;
            return env
                .call_method(
                    sizes,
                    "isSizeSupported",
                    "(II)Z",
                    &[JValue::Int(width), JValue::Int(height)],
                )?
                .z();
        }
        Ok(false)
    });
    takes == Some(true)
}

/// A file descriptor for a `content://` address, which is the caller's to close.
pub fn open(address: &str) -> Option<i32> {
    with(|env, context| {
        let address = uri(env, address)?;
        let resolver = env
            .call_method(
                context,
                "getContentResolver",
                "()Landroid/content/ContentResolver;",
                &[],
            )?
            .l()?;
        let mode = env.new_string("r")?;
        let file = env
            .call_method(
                resolver,
                "openFileDescriptor",
                "(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;",
                &[JValue::from(&address), JValue::from(&mode)],
            )?
            .l()?;
        env.call_method(file, "detachFd", "()I", &[])?.i()
    })
}

pub fn uri<'a>(env: &mut JNIEnv<'a>, address: &str) -> Java<JObject<'a>> {
    let address = env.new_string(address)?;
    env.call_static_method(
        "android/net/Uri",
        "parse",
        "(Ljava/lang/String;)Landroid/net/Uri;",
        &[JValue::from(&address)],
    )?
    .l()
}
