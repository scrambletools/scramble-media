//! The few FFmpeg calls the safe wrapper lacks: hardware decoding and
//! encoding, moving a decoded picture out of graphics memory, a stream's
//! rotation, colors and index of keyframes, cutting sound frames, and the
//! cameras a device input lists.
#![allow(unsafe_code)]

use ffmpeg::ffi;
use ffmpeg_next as ffmpeg;

/// A graphics card decoder FFmpeg can open, in the order to try them on
/// this system.
const DEVICES: &[ffi::AVHWDeviceType] = {
    use ffi::AVHWDeviceType::*;
    if cfg!(target_os = "linux") {
        &[
            AV_HWDEVICE_TYPE_VAAPI,
            AV_HWDEVICE_TYPE_CUDA,
            AV_HWDEVICE_TYPE_VULKAN,
        ]
    } else if cfg!(windows) {
        &[
            AV_HWDEVICE_TYPE_D3D11VA,
            AV_HWDEVICE_TYPE_CUDA,
            AV_HWDEVICE_TYPE_DXVA2,
        ]
    } else if cfg!(target_vendor = "apple") {
        &[AV_HWDEVICE_TYPE_VIDEOTOOLBOX]
    } else {
        &[]
    }
};

/// Held while a graphics card's driver may start, one start at a time: CUDA loads libraries while it holds a lock of its own, and NVIDIA's VAAPI driver starts CUDA as it loads, so two starting at once on two threads can wait on each other for ever.
pub(crate) fn driver_starting() -> std::sync::MutexGuard<'static, ()> {
    static STARTING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    STARTING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Sets `context` up to decode on the graphics card, before it is opened.
/// Returns the device's name, or `None` when no device opens for this
/// codec, which leaves the context decoding on the processor.
pub fn attach_hardware(context: &mut ffmpeg::codec::Context) -> Option<&'static str> {
    let _starting = driver_starting();
    // SAFETY: `context` owns a valid AVCodecContext that has not been
    // opened; the codec pointer FFmpeg returns is static, and each device
    // reference is either handed to the context or released.
    unsafe {
        let context = context.as_mut_ptr();
        // The decoder the context was made for, else the codec's first.
        let codec = if (*context).codec.is_null() {
            ffi::avcodec_find_decoder((*context).codec_id)
        } else {
            (*context).codec
        };
        if codec.is_null() {
            return None;
        }
        // NVIDIA's VAAPI driver, kept for when nothing else opens.
        let mut deferred: Option<(*mut ffi::AVBufferRef, ffi::AVPixelFormat)> = None;
        for &device in DEVICES {
            let Some(pixel) = hardware_format(codec, device) else {
                continue;
            };
            let mut reference = std::ptr::null_mut();
            let opened = ffi::av_hwdevice_ctx_create(
                &mut reference,
                device,
                std::ptr::null(),
                std::ptr::null_mut(),
                0,
            );
            if opened < 0 || reference.is_null() {
                continue;
            }
            #[cfg(target_os = "linux")]
            if device == ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI
                && deferred.is_none()
                && wraps_nvidia(reference)
            {
                deferred = Some((reference, pixel));
                continue;
            }
            if let Some((mut unused, _)) = deferred.take() {
                ffi::av_buffer_unref(&mut unused);
            }
            return Some(use_device(context, reference, pixel, device));
        }
        deferred.map(|(reference, pixel)| {
            use_device(
                context,
                reference,
                pixel,
                ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            )
        })
    }
}

/// Hands `reference`, a device of type `device`, to `context`, to decode
/// to `pixel`. Returns the device's name.
unsafe fn use_device(
    context: *mut ffi::AVCodecContext,
    reference: *mut ffi::AVBufferRef,
    pixel: ffi::AVPixelFormat,
    device: ffi::AVHWDeviceType,
) -> &'static str {
    // SAFETY: the caller passes a valid, unopened context and a device
    // reference it gives up; FFmpeg's device names are static strings.
    unsafe {
        (*context).hw_device_ctx = reference;
        // The format to pick, read back by `choose_format`.
        (*context).opaque = pixel as i32 as isize as *mut std::ffi::c_void;
        (*context).get_format = Some(choose_format);
        let name = ffi::av_hwdevice_get_type_name(device);
        if name.is_null() {
            "hardware"
        } else {
            std::ffi::CStr::from_ptr(name)
                .to_str()
                .unwrap_or("hardware")
        }
    }
}

/// Whether a VAAPI device is NVIDIA's VAAPI driver. It decodes on the same
/// engine CUDA does but copies pictures out of graphics memory several
/// times slower, so CUDA goes first.
#[cfg(target_os = "linux")]
unsafe fn wraps_nvidia(device: *mut ffi::AVBufferRef) -> bool {
    type QueryVendor = unsafe extern "C" fn(*mut std::ffi::c_void) -> *const std::ffi::c_char;
    // SAFETY: libva, which FFmpeg loaded to open the device, has this
    // function with this signature; the device is a VAAPI one, whose
    // context holds its display; the vendor string is libva's own.
    unsafe {
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, c"vaQueryVendorString".as_ptr());
        if symbol.is_null() {
            return false;
        }
        let query = std::mem::transmute::<*mut std::ffi::c_void, QueryVendor>(symbol);
        let context = (*device).data.cast::<ffi::AVHWDeviceContext>();
        let vaapi = (*context).hwctx.cast::<ffi::AVVAAPIDeviceContext>();
        let vendor = query((*vaapi).display);
        !vendor.is_null()
            && std::ffi::CStr::from_ptr(vendor)
                .to_string_lossy()
                .contains("NVDEC")
    }
}

/// The pixel format `codec` decodes to on `device`, if it can.
unsafe fn hardware_format(
    codec: *const ffi::AVCodec,
    device: ffi::AVHWDeviceType,
) -> Option<ffi::AVPixelFormat> {
    let mut index = 0;
    loop {
        // SAFETY: FFmpeg returns null past the last configuration.
        let config = unsafe { ffi::avcodec_get_hw_config(codec, index) };
        if config.is_null() {
            return None;
        }
        // SAFETY: not null, and static.
        let config = unsafe { &*config };
        let by_device = config.methods & ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 != 0;
        if by_device && config.device_type == device {
            return Some(config.pix_fmt);
        }
        index += 1;
    }
}

/// Picks the hardware format `attach_hardware` chose when the decoder
/// offers it, else the first format it can decode to on the processor.
unsafe extern "C" fn choose_format(
    context: *mut ffi::AVCodecContext,
    formats: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    // SAFETY: FFmpeg passes its context and a list ending in
    // AV_PIX_FMT_NONE.
    unsafe {
        let wanted = (*context).opaque as isize as i32;
        let mut software = ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        let mut cursor = formats;
        while *cursor != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *cursor as i32 == wanted {
                return *cursor;
            }
            let descriptor = ffi::av_pix_fmt_desc_get(*cursor);
            let hardware = !descriptor.is_null()
                && (*descriptor).flags & ffi::AV_PIX_FMT_FLAG_HWACCEL as u64 != 0;
            if software == ffi::AVPixelFormat::AV_PIX_FMT_NONE && !hardware {
                software = *cursor;
            }
            cursor = cursor.add(1);
        }
        software
    }
}

/// Whether `frame` is still in graphics memory.
pub fn is_hardware(frame: &ffmpeg::frame::Video) -> bool {
    // SAFETY: a valid frame; `hw_frames_ctx` is null for frames in memory.
    unsafe { !(*frame.as_ptr()).hw_frames_ctx.is_null() }
}

/// Rows and planes start on this many bytes, as in FFmpeg's own buffers.
const ALIGN: usize = 64;

/// ENOMEM, the same on every system plaa runs on.
const NO_MEMORY: ffmpeg::Error = ffmpeg::Error::Other { errno: 12 };

/// Memory that pictures are copied into from graphics memory, reused
/// rather than fresh for each one: at 8K, the system handing out fresh
/// memory a page at a time costs several times what the copy does.
pub struct Downloads {
    pool: *mut ffi::AVBufferPool,
    /// The format and size the pool's buffers fit.
    shape: (ffi::AVPixelFormat, i32, i32),
    linesizes: [i32; 4],
    offsets: [usize; 4],
}

// SAFETY: FFmpeg's buffer pools take a lock of their own, and buffers go
// back to them from whichever thread lets go of a picture.
unsafe impl Send for Downloads {}

impl Default for Downloads {
    fn default() -> Self {
        Self {
            pool: std::ptr::null_mut(),
            shape: (ffi::AVPixelFormat::AV_PIX_FMT_NONE, 0, 0),
            linesizes: [0; 4],
            offsets: [0; 4],
        }
    }
}

impl Downloads {
    /// Copies `frame` from graphics memory into memory, with its timing and
    /// colors.
    pub fn download(
        &mut self,
        frame: &ffmpeg::frame::Video,
    ) -> Result<ffmpeg::frame::Video, ffmpeg::Error> {
        let mut copy = ffmpeg::frame::Video::empty();
        // SAFETY: `frame` is a valid frame in graphics memory; the copy is
        // empty until it takes one of the pool's buffers, laid out for its
        // format and size by `reshape`, and FFmpeg only writes inside it.
        unsafe {
            let source = frame.as_ptr();
            let format = transfer_format(source)?;
            let shape = (format, (*source).width, (*source).height);
            if self.pool.is_null() || self.shape != shape {
                self.reshape(shape)?;
            }
            let buffer = ffi::av_buffer_pool_get(self.pool);
            if buffer.is_null() {
                return Err(NO_MEMORY);
            }
            let target = copy.as_mut_ptr();
            (*target).buf[0] = buffer;
            for plane in 0..4 {
                if self.linesizes[plane] > 0 {
                    (*target).data[plane] = (*buffer).data.add(self.offsets[plane]);
                    (*target).linesize[plane] = self.linesizes[plane];
                }
            }
            (*target).format = format as i32;
            (*target).width = shape.1;
            (*target).height = shape.2;
            let result = ffi::av_hwframe_transfer_data(target, source, 0);
            if result < 0 {
                return Err(ffmpeg::Error::from(result));
            }
            let result = ffi::av_frame_copy_props(target, source);
            if result < 0 {
                return Err(ffmpeg::Error::from(result));
            }
        }
        Ok(copy)
    }

    /// Starts a pool of buffers for pictures of `shape`; the last one goes
    /// once its buffers come back.
    unsafe fn reshape(
        &mut self,
        shape: (ffi::AVPixelFormat, i32, i32),
    ) -> Result<(), ffmpeg::Error> {
        let (format, width, height) = shape;
        let mut linesizes = [0i32; 4];
        // SAFETY: FFmpeg fills four line sizes and four plane sizes; the
        // old pool is released, not freed, while its buffers are out.
        let offsets = unsafe {
            let result = ffi::av_image_fill_linesizes(linesizes.as_mut_ptr(), format, width);
            if result < 0 {
                return Err(ffmpeg::Error::from(result));
            }
            let mut strides = [0isize; 4];
            for (linesize, stride) in linesizes.iter_mut().zip(&mut strides) {
                *linesize = (*linesize as usize).next_multiple_of(ALIGN) as i32;
                *stride = *linesize as isize;
            }
            let mut sizes = [0usize; 4];
            let result = ffi::av_image_fill_plane_sizes(
                sizes.as_mut_ptr(),
                format,
                height,
                strides.as_ptr(),
            );
            if result < 0 {
                return Err(ffmpeg::Error::from(result));
            }
            let mut offsets = [0usize; 4];
            let mut total = 0;
            for (offset, size) in offsets.iter_mut().zip(sizes) {
                *offset = total;
                total += size.next_multiple_of(ALIGN);
            }
            if !self.pool.is_null() {
                ffi::av_buffer_pool_uninit(&mut self.pool);
            }
            // Room past the end, as FFmpeg's readers may read a little over.
            self.pool = ffi::av_buffer_pool_init(total + ALIGN, None);
            if self.pool.is_null() {
                return Err(NO_MEMORY);
            }
            offsets
        };
        self.shape = shape;
        self.linesizes = linesizes;
        self.offsets = offsets;
        Ok(())
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        if !self.pool.is_null() {
            // SAFETY: the pool is freed once the last buffer out comes back.
            unsafe { ffi::av_buffer_pool_uninit(&mut self.pool) };
        }
    }
}

/// The format a picture comes out of graphics memory in: the first the
/// card offers.
unsafe fn transfer_format(frame: *const ffi::AVFrame) -> Result<ffi::AVPixelFormat, ffmpeg::Error> {
    let mut formats = std::ptr::null_mut();
    // SAFETY: a frame in graphics memory has a frames context; FFmpeg
    // allocates the list, ending in AV_PIX_FMT_NONE, and it is freed here.
    unsafe {
        let result = ffi::av_hwframe_transfer_get_formats(
            (*frame).hw_frames_ctx,
            ffi::AVHWFrameTransferDirection::AV_HWFRAME_TRANSFER_DIRECTION_FROM,
            &mut formats,
            0,
        );
        if result < 0 {
            return Err(ffmpeg::Error::from(result));
        }
        if formats.is_null() {
            return Err(NO_MEMORY);
        }
        let format = *formats;
        ffi::av_free(formats.cast());
        if format == ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            return Err(ffmpeg::Error::InvalidData);
        }
        Ok(format)
    }
}

/// The clockwise turn, in quarter turns, a stream's display matrix asks
/// for, as phones record portrait video.
pub fn quarter_turns(stream: &ffmpeg::format::stream::Stream) -> u8 {
    // SAFETY: the stream and its parameters are valid while `stream` is
    // borrowed; the side data FFmpeg finds is nine 32 bit integers.
    let degrees = unsafe {
        let parameters = (*stream.as_ptr()).codecpar;
        if parameters.is_null() {
            return 0;
        }
        let side = ffi::av_packet_side_data_get(
            (*parameters).coded_side_data,
            (*parameters).nb_coded_side_data,
            ffi::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
        );
        if side.is_null() || (*side).size < 9 * 4 {
            return 0;
        }
        ffi::av_display_rotation_get((*side).data as *const i32)
    };
    if !degrees.is_finite() {
        return 0;
    }
    // FFmpeg gives the counterclockwise angle.
    let clockwise = (-degrees).rem_euclid(360.0);
    ((clockwise / 90.0).round() as u8) % 4
}

/// The picture a stream carries as cover art, such as an album's, still
/// encoded.
pub fn attached_picture(stream: &ffmpeg::format::stream::Stream) -> Option<Vec<u8>> {
    // SAFETY: `attached_pic` is a packet the demuxer filled for streams
    // with the attached picture disposition, valid while the stream is.
    unsafe {
        let packet = &(*stream.as_ptr()).attached_pic;
        if packet.data.is_null() || packet.size <= 0 {
            return None;
        }
        Some(std::slice::from_raw_parts(packet.data, packet.size as usize).to_vec())
    }
}

// Channel layouts are read from FFmpeg's own `ch_layout` fields, which
// every FFmpeg since 5.1 has, as the wrapper's layout type differs between
// FFmpeg versions.

/// The name of a decoder's channel layout, such as "stereo" or
/// "5.1(side)", or "" when it has none.
pub fn decoder_layout(decoder: &ffmpeg::decoder::Audio) -> String {
    // SAFETY: the decoder's context is valid while it is borrowed.
    unsafe { describe(&(*decoder.as_ptr()).ch_layout) }
}

/// The name of a frame's channel layout, as FFmpeg's filters take it: the
/// usual layout for its number of channels when the file gives none.
pub fn frame_layout(frame: &ffmpeg::frame::Audio) -> String {
    // SAFETY: the frame is valid while it is borrowed.
    let layout = unsafe { &(*frame.as_ptr()).ch_layout };
    if layout.order == ffi::AVChannelOrder::AV_CHANNEL_ORDER_UNSPEC {
        default_layout(layout.nb_channels)
    } else {
        // SAFETY: as above.
        unsafe { describe(layout) }
    }
}

/// The name of the usual layout for `channels` channels.
pub fn default_layout(channels: i32) -> String {
    // SAFETY: FFmpeg fills the zeroed layout, which is released after.
    unsafe {
        let mut layout: ffi::AVChannelLayout = std::mem::zeroed();
        ffi::av_channel_layout_default(&mut layout, channels);
        let name = describe(&layout);
        ffi::av_channel_layout_uninit(&mut layout);
        name
    }
}

/// `layout`'s name.
///
/// # Safety
/// `layout` must be a valid channel layout.
unsafe fn describe(layout: *const ffi::AVChannelLayout) -> String {
    let mut buffer = [0u8; 64];
    // SAFETY: FFmpeg writes at most `buffer.len()` bytes, ending in a
    // zero, and returns how many it needed.
    let written = unsafe {
        ffi::av_channel_layout_describe(layout, buffer.as_mut_ptr().cast(), buffer.len())
    };
    if written <= 0 {
        return String::new();
    }
    std::ffi::CStr::from_bytes_until_nul(&buffer)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Seconds the file's timestamps start at, which plaa counts from.
pub fn start_time(input: &ffmpeg::format::context::Input) -> f64 {
    // SAFETY: a valid format context.
    let start = unsafe { (*input.as_ptr()).start_time };
    if start == ffi::AV_NOPTS_VALUE {
        0.0
    } else {
        start as f64 / f64::from(ffi::AV_TIME_BASE)
    }
}

/// The media time of the last keyframe at or before `seconds` in
/// `stream`, from the file's index, if it has one there. `start` is where
/// the file's timestamps start.
pub fn keyframe_before(
    input: &ffmpeg::format::context::Input,
    stream: usize,
    seconds: f64,
    start: f64,
) -> Option<f64> {
    let stream = input.stream(stream)?;
    let base = f64::from(stream.time_base());
    if base <= 0.0 {
        return None;
    }
    let timestamp = ((seconds + start) / base).floor() as i64;
    // SAFETY: the stream is valid while `input` is borrowed, and FFmpeg
    // only reads its index; the entry it returns lives in that index.
    let entry = unsafe {
        ffi::avformat_index_get_entry_from_timestamp(
            stream.as_ptr().cast_mut(),
            timestamp,
            ffi::AVSEEK_FLAG_BACKWARD,
        )
        .as_ref()
    }?;
    Some(entry.timestamp as f64 * base - start)
}

/// A bitmap subtitle rectangle's pixels as RGBA with straight alpha, from
/// its palette image.
pub fn bitmap_rgba(rect: &ffmpeg::codec::subtitle::Bitmap) -> Option<Vec<u8>> {
    let (width, height) = (rect.width() as usize, rect.height() as usize);
    if width == 0 || height == 0 || rect.colors() == 0 {
        return None;
    }
    // SAFETY: a bitmap rectangle's first plane holds `height` rows of
    // `width` palette indices, `linesize[0]` apart, and its second the
    // palette, `nb_colors` 32 bit ARGB entries; both live while `rect`
    // does.
    unsafe {
        let raw = rect.as_ptr();
        let indices = (*raw).data[0];
        let palette = (*raw).data[1].cast::<u32>();
        let stride = usize::try_from((*raw).linesize[0]).ok()?;
        if indices.is_null() || palette.is_null() || stride < width {
            return None;
        }
        let palette = std::slice::from_raw_parts(palette, rect.colors().min(256));
        let mut rgba = Vec::with_capacity(width * height * 4);
        for row in 0..height {
            let line = std::slice::from_raw_parts(indices.add(row * stride), width);
            for &index in line {
                let color = palette.get(usize::from(index)).copied().unwrap_or(0);
                rgba.extend_from_slice(&[
                    (color >> 16) as u8,
                    (color >> 8) as u8,
                    color as u8,
                    (color >> 24) as u8,
                ]);
            }
        }
        Some(rgba)
    }
}

/// The size a subtitle decoder says its pictures are placed in, when it
/// knows.
pub fn subtitle_canvas(decoder: &ffmpeg::decoder::Subtitle) -> Option<(u32, u32)> {
    // SAFETY: the decoder's context is valid while it is borrowed.
    let (width, height) = unsafe {
        let context = decoder.as_ptr();
        ((*context).width, (*context).height)
    };
    (width > 0 && height > 0).then_some((width as u32, height as u32))
}

/// A stream's extra data: an ASS track's header, an attached font's
/// bytes.
pub fn stream_extradata(stream: &ffmpeg::format::stream::Stream) -> Option<Vec<u8>> {
    // SAFETY: the stream's parameters live while it is borrowed, and their
    // extra data is `extradata_size` bytes when not null.
    unsafe {
        let parameters = (*stream.as_ptr()).codecpar;
        if parameters.is_null() || (*parameters).extradata.is_null() {
            return None;
        }
        let size = usize::try_from((*parameters).extradata_size).ok()?;
        Some(std::slice::from_raw_parts((*parameters).extradata, size).to_vec())
    }
}

/// A picture stream's profile, pixel format, width and height.
pub type PictureKind = (i32, i32, i32, i32);

/// A picture stream's [`PictureKind`], as its parameters give it.
pub fn picture_kind(stream: &ffmpeg::format::stream::Stream) -> PictureKind {
    // SAFETY: the stream's parameters live while it is borrowed.
    unsafe {
        let parameters = (*stream.as_ptr()).codecpar;
        if parameters.is_null() {
            return (0, 0, 0, 0);
        }
        let parameters = &*parameters;
        (
            parameters.profile,
            parameters.format,
            parameters.width,
            parameters.height,
        )
    }
}

/// The size of the pictures `data` starts, H.264 in Annex B with its
/// parameter sets.
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
pub fn h264_size(data: &[u8]) -> Option<(u32, u32)> {
    let length = i32::try_from(data.len()).ok()?;
    let codec = ffmpeg::decoder::find(ffmpeg::codec::Id::H264)?;
    let mut context = ffmpeg::codec::Context::new_with_codec(codec);
    // FFmpeg reads past the end of what it parses.
    let mut padded = data.to_vec();
    padded.resize(data.len() + ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize, 0);
    // SAFETY: the parser is checked and closed, and reads `length` octets of `padded`, which outlives it.
    unsafe {
        let parser = ffi::av_parser_init(ffi::AVCodecID::AV_CODEC_ID_H264 as _);
        if parser.is_null() {
            return None;
        }
        (*parser).flags |= ffi::PARSER_FLAG_COMPLETE_FRAMES;
        let (mut out, mut size) = (std::ptr::null_mut(), 0);
        ffi::av_parser_parse2(
            parser,
            context.as_mut_ptr(),
            &mut out,
            &mut size,
            padded.as_ptr(),
            length,
            ffi::AV_NOPTS_VALUE,
            ffi::AV_NOPTS_VALUE,
            0,
        );
        let found = ((*parser).width, (*parser).height);
        ffi::av_parser_close(parser);
        u32::try_from(found.0)
            .ok()
            .zip(u32::try_from(found.1).ok())
            .filter(|(width, height)| *width > 0 && *height > 0)
    }
}

/// Tells an unopened decoder its pictures' size and parameter sets, as a
/// phone's own needs before it opens.
#[cfg(target_os = "android")]
pub fn set_stream(context: &mut ffmpeg::codec::Context, size: (u32, u32), sets: &[u8]) -> bool {
    let (Ok(width), Ok(height), Ok(length)) = (
        i32::try_from(size.0),
        i32::try_from(size.1),
        i32::try_from(sets.len()),
    ) else {
        return false;
    };
    // SAFETY: the context is valid and unopened, and owns the memory it is given, which is as long as FFmpeg asks.
    unsafe {
        let context = context.as_mut_ptr();
        let copy =
            ffi::av_mallocz(sets.len() + ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize).cast::<u8>();
        if copy.is_null() || !(*context).extradata.is_null() {
            ffi::av_free(copy.cast());
            return false;
        }
        std::ptr::copy_nonoverlapping(sets.as_ptr(), copy, sets.len());
        (*context).extradata = copy;
        (*context).extradata_size = length;
        (*context).width = width;
        (*context).height = height;
        true
    }
}

#[cfg(target_os = "android")]
pub fn eight_bits(kind: PictureKind) -> bool {
    // SAFETY: FFmpeg gives null for a format it does not know, and a static description otherwise.
    unsafe {
        let format = std::mem::transmute::<i32, ffi::AVPixelFormat>(kind.1);
        let descriptor = ffi::av_pix_fmt_desc_get(format);
        !descriptor.is_null() && (*descriptor).comp[0].depth == 8
    }
}

/// The file name or address `input` was opened from.
pub fn input_url(input: &ffmpeg::format::context::Input) -> Option<String> {
    // SAFETY: the context lives while it is borrowed, and its url is a
    // NUL-terminated string FFmpeg keeps, or null.
    unsafe {
        let url = (*input.as_ptr()).url;
        (!url.is_null()).then(|| std::ffi::CStr::from_ptr(url).to_string_lossy().into_owned())
    }
}

/// The source's programs, as an HLS stream's qualities: each one's
/// streams, and the bit rate it says it needs.
pub fn programs(input: &ffmpeg::format::context::Input) -> Vec<(Vec<usize>, Option<u64>)> {
    // SAFETY: a valid format context, whose `programs` holds
    // `nb_programs` programs, each with `nb_stream_indexes` indices.
    unsafe {
        let context = input.as_ptr();
        let count = (*context).nb_programs as usize;
        if count == 0 || (*context).programs.is_null() {
            return Vec::new();
        }
        std::slice::from_raw_parts((*context).programs, count)
            .iter()
            .filter(|program| !program.is_null())
            .map(|&program| {
                let streams = if (*program).stream_index.is_null() {
                    Vec::new()
                } else {
                    std::slice::from_raw_parts(
                        (*program).stream_index,
                        (*program).nb_stream_indexes as usize,
                    )
                    .iter()
                    .map(|&index| index as usize)
                    .collect()
                };
                let bit_rate = ffmpeg::DictionaryRef::wrap((*program).metadata)
                    .get("variant_bitrate")
                    .and_then(|rate| rate.parse().ok())
                    .filter(|rate: &u64| *rate > 0);
                (streams, bit_rate)
            })
            .collect()
    }
}

/// Lets FFmpeg skip stream `index` of `input`, or read it again: for
/// streams over a network, a skipped stream is not even fetched.
pub fn set_skipped(input: &mut ffmpeg::format::context::Input, index: usize, skipped: bool) {
    if let Some(stream) = input.stream(index) {
        // SAFETY: the stream belongs to `input`, borrowed mutably, and
        // FFmpeg reads the flag on its next read.
        unsafe {
            (*stream.as_ptr().cast_mut()).discard = if skipped {
                ffi::AVDiscard::AVDISCARD_ALL
            } else {
                ffi::AVDiscard::AVDISCARD_DEFAULT
            };
        }
    }
}

/// `keep` samples of `frame` from sample `skip` on, as a frame of their
/// own with its format, rate and channels.
pub fn audio_slice(
    frame: &ffmpeg::frame::Audio,
    skip: usize,
    keep: usize,
) -> Option<ffmpeg::frame::Audio> {
    if skip + keep > frame.samples() || keep == 0 {
        return None;
    }
    let mut out = ffmpeg::frame::Audio::empty();
    // SAFETY: both frames are valid; the new one gets buffers of its own
    // for `keep` samples before they are copied in, from within the old
    // one's, as checked above.
    unsafe {
        let (source, target) = (frame.as_ptr(), out.as_mut_ptr());
        (*target).format = (*source).format;
        (*target).sample_rate = (*source).sample_rate;
        if ffi::av_channel_layout_copy(&mut (*target).ch_layout, &(*source).ch_layout) < 0 {
            return None;
        }
        (*target).nb_samples = i32::try_from(keep).ok()?;
        if ffi::av_frame_get_buffer(target, 0) < 0 {
            return None;
        }
        ffi::av_samples_copy(
            (*target).extended_data,
            (*source).extended_data,
            0,
            i32::try_from(skip).ok()?,
            (*target).nb_samples,
            (*source).ch_layout.nb_channels,
            std::mem::transmute::<i32, ffi::AVSampleFormat>((*source).format),
        );
        ffi::av_frame_copy_props(target, source);
    }
    Some(out)
}

/// Bits per sample of a stream's pictures, from its pixel format.
pub fn bit_depth(stream: &ffmpeg::format::stream::Stream) -> u32 {
    // SAFETY: the stream's parameters live while it is borrowed; FFmpeg's
    // pixel format descriptors are static.
    unsafe {
        let parameters = (*stream.as_ptr()).codecpar;
        if parameters.is_null() || (*parameters).format < 0 {
            return 8;
        }
        let format = std::mem::transmute::<i32, ffi::AVPixelFormat>((*parameters).format);
        let descriptor = ffi::av_pix_fmt_desc_get(format);
        if descriptor.is_null() {
            8
        } else {
            (*descriptor).comp[0].depth as u32
        }
    }
}

/// Bits per sample of a stream's sound, where it says: lossless sound
/// does, and uncompressed sound by how it is stored.
pub fn sample_bits(stream: &ffmpeg::format::stream::Stream) -> Option<u32> {
    // SAFETY: the stream's parameters live while it is borrowed.
    let (raw, coded) = unsafe {
        let parameters = (*stream.as_ptr()).codecpar;
        if parameters.is_null() {
            return None;
        }
        (
            (*parameters).bits_per_raw_sample,
            (*parameters).bits_per_coded_sample,
        )
    };
    let uncompressed = stream.parameters().id().name().starts_with("pcm_");
    let bits = if raw > 0 {
        raw
    } else if uncompressed {
        coded
    } else {
        0
    };
    u32::try_from(bits).ok().filter(|bits| *bits > 0)
}

/// Makes an encoder about to open keep `bits` of each sample, as FLAC and
/// ALAC take 24 bit sound in 32 bit samples.
pub fn set_sample_bits(encoder: &mut ffmpeg::codec::Context, bits: u32) {
    // SAFETY: an unopened encoder's context, borrowed mutably.
    unsafe {
        (*encoder.as_mut_ptr()).bits_per_raw_sample = bits as i32;
    }
}

/// Whether a stream's pictures are HDR: their light PQ or HLG.
pub fn is_hdr(stream: &ffmpeg::format::stream::Stream) -> bool {
    use ffi::AVColorTransferCharacteristic::{AVCOL_TRC_ARIB_STD_B67, AVCOL_TRC_SMPTE2084};
    // SAFETY: the stream's parameters live while it is borrowed.
    unsafe {
        let parameters = (*stream.as_ptr()).codecpar;
        !parameters.is_null()
            && matches!(
                (*parameters).color_trc,
                AVCOL_TRC_SMPTE2084 | AVCOL_TRC_ARIB_STD_B67
            )
    }
}

pub fn encoder_extradata(encoder: &ffmpeg::encoder::video::Encoder) -> Option<Vec<u8>> {
    // SAFETY: valid while borrowed, and `extradata_size` bytes long when not null.
    unsafe {
        let context = encoder.as_ptr();
        if (*context).extradata.is_null() {
            return None;
        }
        let size = usize::try_from((*context).extradata_size).ok()?;
        Some(std::slice::from_raw_parts((*context).extradata, size).to_vec())
    }
}

pub fn set_encoder_extradata(encoder: &mut ffmpeg::encoder::video::Encoder, header: &[u8]) {
    let Ok(size) = i32::try_from(header.len()) else {
        return;
    };
    // SAFETY: valid while borrowed; the encoder frees its extra data, allocated here with FFmpeg's padding.
    unsafe {
        let context = encoder.as_mut_ptr();
        if !(*context).extradata.is_null() {
            return;
        }
        let data =
            ffi::av_mallocz(header.len() + ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize).cast::<u8>();
        if data.is_null() {
            return;
        }
        std::ptr::copy_nonoverlapping(header.as_ptr(), data, header.len());
        (*context).extradata = data;
        (*context).extradata_size = size;
    }
}

/// Gives an encoder about to open the colors of a stream's pictures:
/// their range, primaries, transfer and matrix.
pub fn copy_colors(stream: &ffmpeg::format::stream::Stream, encoder: &mut ffmpeg::codec::Context) {
    // SAFETY: the stream's parameters and the unopened encoder's context
    // are valid while borrowed.
    unsafe {
        let parameters = (*stream.as_ptr()).codecpar;
        if parameters.is_null() {
            return;
        }
        let context = encoder.as_mut_ptr();
        (*context).color_range = (*parameters).color_range;
        (*context).color_primaries = (*parameters).color_primaries;
        (*context).color_trc = (*parameters).color_trc;
        (*context).colorspace = (*parameters).color_space;
        (*context).chroma_sample_location = (*parameters).chroma_location;
    }
}

/// Names an output stream's codec by `tag`, as Apple's players want HEVC
/// called "hvc1".
pub fn set_codec_tag(stream: &mut ffmpeg::format::stream::StreamMut, tag: &[u8; 4]) {
    // SAFETY: the stream belongs to an output being set up.
    unsafe {
        let parameters = (*stream.as_mut_ptr()).codecpar;
        if !parameters.is_null() {
            (*parameters).codec_tag = u32::from_le_bytes(*tag);
        }
    }
}

/// Graphics memory an encoder takes pictures in, as VAAPI's do, and the
/// device it is on.
pub struct HardwareFrames {
    device: *mut ffi::AVBufferRef,
    frames: *mut ffi::AVBufferRef,
}

// SAFETY: FFmpeg's buffer references may be used from any thread, one at
// a time, which owning them makes so.
unsafe impl Send for HardwareFrames {}

impl HardwareFrames {
    /// Opens a VAAPI device and graphics memory for `width` by `height`
    /// pictures of `format`, and hands it to `encoder`, which is yet to
    /// open, to take its pictures in.
    pub fn vaapi(
        encoder: &mut ffmpeg::codec::Context,
        width: u32,
        height: u32,
        format: ffmpeg::format::Pixel,
    ) -> Option<Self> {
        Self::vaapi_on(encoder, None, None, width, height, format)
    }

    /// As [`Self::vaapi`], on the render node `node`, such as
    /// /dev/dri/renderD129, with libva's driver `driver`, such as
    /// radeonsi, in place of the ones libva would pick.
    pub fn vaapi_on(
        encoder: &mut ffmpeg::codec::Context,
        node: Option<&str>,
        driver: Option<&str>,
        width: u32,
        height: u32,
        format: ffmpeg::format::Pixel,
    ) -> Option<Self> {
        let node = match node.map(std::ffi::CString::new) {
            Some(Ok(node)) => Some(node),
            Some(Err(_)) => return None,
            None => None,
        };
        let mut options = ffmpeg::Dictionary::new();
        if let Some(driver) = driver {
            options.set("driver", driver);
        }
        let _starting = driver_starting();
        // SAFETY: each reference made is kept or released; the frames
        // context's data is an AVHWFramesContext, as FFmpeg documents;
        // the options are disowned to FFmpeg and freed after.
        unsafe {
            let mut device = std::ptr::null_mut();
            let mut options = options.disown();
            let created = ffi::av_hwdevice_ctx_create(
                &mut device,
                ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                node.as_ref().map_or(std::ptr::null(), |node| node.as_ptr()),
                options,
                0,
            );
            ffi::av_dict_free(&mut options);
            if created < 0 || device.is_null() {
                return None;
            }
            let mut frames = ffi::av_hwframe_ctx_alloc(device);
            if frames.is_null() {
                ffi::av_buffer_unref(&mut device);
                return None;
            }
            let context = (*frames).data.cast::<ffi::AVHWFramesContext>();
            (*context).format = ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
            (*context).sw_format = format.into();
            (*context).width = width as i32;
            (*context).height = height as i32;
            (*context).initial_pool_size = 20;
            if ffi::av_hwframe_ctx_init(frames) < 0 {
                ffi::av_buffer_unref(&mut frames);
                ffi::av_buffer_unref(&mut device);
                return None;
            }
            let codec = encoder.as_mut_ptr();
            (*codec).hw_frames_ctx = ffi::av_buffer_ref(frames);
            (*codec).pix_fmt = ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
            Some(Self { device, frames })
        }
    }

    /// `frame` copied into graphics memory, with its timestamps.
    pub fn upload(&self, frame: &ffmpeg::frame::Video) -> Option<ffmpeg::frame::Video> {
        let mut out = ffmpeg::frame::Video::empty();
        // SAFETY: the frames context is valid while `self` lives; the new
        // frame gets a buffer from it before the copy.
        unsafe {
            if ffi::av_hwframe_get_buffer(self.frames, out.as_mut_ptr(), 0) < 0
                || ffi::av_hwframe_transfer_data(out.as_mut_ptr(), frame.as_ptr(), 0) < 0
            {
                return None;
            }
            ffi::av_frame_copy_props(out.as_mut_ptr(), frame.as_ptr());
        }
        Some(out)
    }
}

impl Drop for HardwareFrames {
    fn drop(&mut self) {
        // SAFETY: both references are this one's own.
        unsafe {
            ffi::av_buffer_unref(&mut self.frames);
            ffi::av_buffer_unref(&mut self.device);
        }
    }
}

/// Sets the bits a second an encoder codes at, at most, with half a
/// second's worth to spare: before it opens, or as it codes, which NVENC
/// and Quick Sync take up with their next picture.
pub fn set_bit_rate(encoder: &mut ffmpeg::codec::Context, bits: i64) {
    // SAFETY: the context is a valid AVCodecContext; an open encoder
    // reads these fields as it codes each picture.
    unsafe {
        let context = encoder.as_mut_ptr();
        (*context).bit_rate = bits;
        (*context).rc_max_rate = bits;
        (*context).rc_buffer_size = i32::try_from(bits / 2).unwrap_or(i32::MAX);
    }
}

/// Tells a decoder yet to open the rate and channels of its sound, which
/// Opus decoders take from it when no header comes first.
pub fn set_sound(context: &mut ffmpeg::codec::Context, rate: u32, channels: i32) {
    // SAFETY: the context is a valid AVCodecContext that has not been
    // opened; the default layout for a count of channels is set in place.
    unsafe {
        let context = context.as_mut_ptr();
        (*context).sample_rate = i32::try_from(rate).unwrap_or(48_000);
        ffi::av_channel_layout_default(&mut (*context).ch_layout, channels);
    }
}

/// FFmpeg's release, such as "n9.0.1", as it was built.
pub fn version() -> String {
    // SAFETY: FFmpeg returns a static string.
    unsafe {
        let info = ffi::av_version_info();
        if info.is_null() {
            return String::new();
        }
        std::ffi::CStr::from_ptr(info)
            .to_string_lossy()
            .into_owned()
    }
}

/// The video devices input `format` lists: the name it opens each by, and
/// the one people know it by. None where it lists none, as some cannot.
#[cfg(not(any(target_vendor = "apple", target_os = "android")))]
pub fn video_sources(format: &ffmpeg::format::Input) -> Vec<(String, String)> {
    let text = |pointer: *const std::ffi::c_char| {
        // SAFETY: a C string FFmpeg set, or null.
        (!pointer.is_null()).then(|| {
            unsafe { std::ffi::CStr::from_ptr(pointer) }
                .to_string_lossy()
                .into_owned()
        })
    };
    // SAFETY: a device input format; the list FFmpeg fills holds
    // `nb_devices` devices, each with `nb_media_types` types, and is freed
    // once read.
    unsafe {
        let mut list: *mut ffi::AVDeviceInfoList = std::ptr::null_mut();
        let found = ffi::avdevice_list_input_sources(
            format.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut list,
        );
        if found < 0 || list.is_null() {
            return Vec::new();
        }
        let mut sources = Vec::new();
        if !(*list).devices.is_null() {
            for &device in
                std::slice::from_raw_parts((*list).devices, (*list).nb_devices.max(0) as usize)
            {
                if device.is_null() {
                    continue;
                }
                // Those that say what they give: video.
                let types = if (*device).media_types.is_null() {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(
                        (*device).media_types,
                        (*device).nb_media_types.max(0) as usize,
                    )
                };
                if !types.is_empty() && !types.contains(&ffi::AVMediaType::AVMEDIA_TYPE_VIDEO) {
                    continue;
                }
                if let Some(name) = text((*device).device_name) {
                    let description = text((*device).device_description).unwrap_or_default();
                    sources.push((name, description));
                }
            }
        }
        ffi::avdevice_free_list_devices(&mut list);
        sources
    }
}

/// The string options set on filter `context`, by name.
///
/// # Safety
/// `context` is a filter context whose options were set.
unsafe fn string_options(context: *const ffi::AVFilterContext) -> Vec<(String, String)> {
    let mut options = Vec::new();
    // SAFETY: as the caller says; values av_opt_get gives are copies,
    // freed here.
    unsafe {
        let private = (*context).priv_;
        if private.is_null() {
            return options;
        }
        let mut option = ffi::av_opt_next(private, std::ptr::null());
        while !option.is_null() {
            if (*option).type_ == ffi::AVOptionType::AV_OPT_TYPE_STRING {
                let mut value: *mut u8 = std::ptr::null_mut();
                if ffi::av_opt_get(private, (*option).name, 0, &mut value) >= 0 && !value.is_null()
                {
                    let set = c_text(value as *const std::ffi::c_char);
                    ffi::av_free(value.cast());
                    if !set.is_empty() {
                        options.push((c_text((*option).name), set));
                    }
                }
            }
            option = ffi::av_opt_next(private, option);
        }
    }
    options
}

/// A C string as text, empty for none.
fn c_text(pointer: *const std::ffi::c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    // SAFETY: FFmpeg's names and values are NUL-terminated.
    unsafe { std::ffi::CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned()
}

/// Says whether a filter, by its name and the string options set on it,
/// may run, or why not.
pub type Allowed = dyn Fn(&str, &[(String, String)]) -> Result<(), String>;

/// Parses `chain` into `graph`, between its filters named "in" and
/// "out". `allowed` is asked of each filter's name before any is made,
/// then again with the string options set on it, positional ones
/// included, and only once it passes them all do the filters start, so
/// none that would not runs any of its code.
pub fn parse_checked(
    graph: &mut ffmpeg::filter::Graph,
    chain: &str,
    allowed: &Allowed,
) -> Result<(), String> {
    let text = std::ffi::CString::new(chain).map_err(|_| "the filters hold a NUL".to_owned())?;
    // SAFETY: the graph outlives the segment, freed here; every list and
    // pointer read comes from FFmpeg's own structures of it.
    unsafe {
        let raw = graph.as_mut_ptr();
        let mut segment: *mut ffi::AVFilterGraphSegment = std::ptr::null_mut();
        let parsed = ffi::avfilter_graph_segment_parse(raw, text.as_ptr(), 0, &mut segment);
        if parsed < 0 {
            return Err(format!(
                "FFmpeg cannot read the filters: {}",
                ffmpeg::Error::from(parsed)
            ));
        }
        let each = |segment: *mut ffi::AVFilterGraphSegment| {
            let mut all = Vec::new();
            for chain in 0..(*segment).nb_chains {
                let chain = *(*segment).chains.add(chain);
                for filter in 0..(*chain).nb_filters {
                    all.push(*(*chain).filters.add(filter));
                }
            }
            all
        };
        let outcome = (|| {
            for params in each(segment) {
                allowed(&c_text((*params).filter_name), &[])?;
            }
            if ffi::avfilter_graph_segment_create_filters(segment, 0) < 0 {
                return Err("FFmpeg has no such filter".to_owned());
            }
            let applied = ffi::avfilter_graph_segment_apply_opts(segment, 0);
            if applied < 0 {
                return Err(format!(
                    "a filter does not take an option given: {}",
                    ffmpeg::Error::from(applied)
                ));
            }
            // Made, a filter's name is its own; the parsed one is gone.
            for params in each(segment) {
                let context = (*params).filter;
                if !context.is_null() && !(*context).filter.is_null() {
                    allowed(&c_text((*(*context).filter).name), &string_options(context))?;
                }
            }
            let started = ffi::avfilter_graph_segment_init(segment, 0);
            if started < 0 {
                return Err(format!(
                    "a filter will not start: {}",
                    ffmpeg::Error::from(started)
                ));
            }
            let mut inputs: *mut ffi::AVFilterInOut = std::ptr::null_mut();
            let mut outputs: *mut ffi::AVFilterInOut = std::ptr::null_mut();
            let linked = ffi::avfilter_graph_segment_link(segment, 0, &mut inputs, &mut outputs);
            let one = |list: *mut ffi::AVFilterInOut| !list.is_null() && (*list).next.is_null();
            let source = ffi::avfilter_graph_get_filter(raw, c"in".as_ptr());
            let sink = ffi::avfilter_graph_get_filter(raw, c"out".as_ptr());
            let result = if linked < 0 {
                Err(format!(
                    "the filters do not link: {}",
                    ffmpeg::Error::from(linked)
                ))
            } else if !one(inputs) || !one(outputs) {
                Err("the filters must take one input and give one output".to_owned())
            } else if source.is_null()
                || sink.is_null()
                || ffi::avfilter_link(source, 0, (*inputs).filter_ctx, (*inputs).pad_idx as u32) < 0
                || ffi::avfilter_link((*outputs).filter_ctx, (*outputs).pad_idx as u32, sink, 0) < 0
            {
                Err("the filters do not take this kind of input".to_owned())
            } else {
                Ok(())
            };
            ffi::avfilter_inout_free(&mut inputs);
            ffi::avfilter_inout_free(&mut outputs);
            result
        })();
        ffi::avfilter_graph_segment_free(&mut segment);
        outcome
    }
}

/// The size and pixel shape of the pictures a buffer sink takes.
pub fn sink_picture(context: &mut ffmpeg::filter::Context) -> (u32, u32, (i32, i32)) {
    // SAFETY: a configured buffer sink.
    unsafe {
        let sink = context.as_ptr();
        let aspect = ffi::av_buffersink_get_sample_aspect_ratio(sink);
        (
            u32::try_from(ffi::av_buffersink_get_w(sink)).unwrap_or(0),
            u32::try_from(ffi::av_buffersink_get_h(sink)).unwrap_or(0),
            (aspect.num, aspect.den),
        )
    }
}

/// Whether FFmpeg has a muxer named `name`.
pub fn has_muxer(name: &str) -> bool {
    let Ok(name) = std::ffi::CString::new(name) else {
        return false;
    };
    // SAFETY: a NUL-terminated name, and no file name or MIME type;
    // FFmpeg only reads it and returns a static description or null.
    !unsafe { ffi::av_guess_format(name.as_ptr(), std::ptr::null(), std::ptr::null()) }.is_null()
}

/// A PAL8 picture's palette: 256 colors of four bytes, blue, green, red
/// and alpha; none for pictures of other formats.
#[cfg(test)]
pub fn palette(frame: &ffmpeg::frame::Video) -> Option<Vec<u8>> {
    if frame.format() != ffmpeg::format::Pixel::PAL8 {
        return None;
    }
    // SAFETY: a PAL8 frame's second plane is its palette, 1024 bytes,
    // kept as long as the frame is.
    let data = unsafe { (*frame.as_ptr()).data[1] };
    (!data.is_null()).then(|| unsafe { std::slice::from_raw_parts(data, 1024) }.to_vec())
}

/// The pixel format FFmpeg names `name`, if it knows one.
pub fn pixel_named(name: &str) -> Option<ffmpeg::format::Pixel> {
    let name = std::ffi::CString::new(name).ok()?;
    // SAFETY: a NUL-terminated name; FFmpeg only reads it.
    let format = unsafe { ffi::av_get_pix_fmt(name.as_ptr()) };
    (format != ffi::AVPixelFormat::AV_PIX_FMT_NONE).then(|| ffmpeg::format::Pixel::from(format))
}

/// A YCbCr matrix and range, as a scaler takes or makes pictures in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Matrix {
    /// BT.709's matrix, else BT.601's.
    pub bt709: bool,
    /// Full range, else video range.
    pub full: bool,
}

/// Has `scaler` take pictures in matrix `from` and make them in `to`. A
/// picture in RGB takes no matrix, and is made in `to`'s. False where
/// FFmpeg would not.
pub fn set_matrices(
    scaler: &mut ffmpeg::software::scaling::Context,
    from: Matrix,
    to: Matrix,
) -> bool {
    let table = |bt709: bool| {
        if bt709 {
            ffi::SWS_CS_ITU709
        } else {
            ffi::SWS_CS_ITU601
        }
    };
    // SAFETY: the scaler's own context, and FFmpeg's constant tables of
    // four coefficients, which it only reads.
    unsafe {
        ffi::sws_setColorspaceDetails(
            scaler.as_mut_ptr(),
            ffi::sws_getCoefficients(table(from.bt709) as _),
            i32::from(from.full),
            ffi::sws_getCoefficients(table(to.bt709) as _),
            i32::from(to.full),
            0,
            1 << 16,
            1 << 16,
        ) >= 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_input_says_where_it_was_opened_from() {
        crate::init();
        let dir = std::env::temp_dir().join(format!("scramble-media-url-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("silence.wav");
        // A tenth of a second of 8 kHz, 16-bit mono silence.
        let samples = 800u32 * 2;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + samples).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&[1, 0, 1, 0]);
        wav.extend_from_slice(&8000u32.to_le_bytes());
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&[2, 0, 16, 0]);
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&samples.to_le_bytes());
        wav.resize(wav.len() + samples as usize, 0);
        std::fs::write(&path, wav).unwrap();
        let input = ffmpeg::format::input(&path).unwrap();
        assert_eq!(input_url(&input).as_deref(), path.to_str());
        drop(input);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copies_are_laid_out_as_ffmpeg_lays_out_pictures() {
        use ffi::AVPixelFormat::{AV_PIX_FMT_NV12, AV_PIX_FMT_P010LE};
        let mut downloads = Downloads::default();
        // SAFETY: only fills in the layout and starts a pool.
        unsafe { downloads.reshape((AV_PIX_FMT_P010LE, 7680, 4320)) }.expect("a pool");
        assert_eq!(downloads.linesizes, [15360, 15360, 0, 0]);
        assert_eq!(downloads.offsets[1], 15360 * 4320);
        // Rows round up to 64 bytes, and chroma takes the odd row.
        // SAFETY: as above; the first pool goes.
        unsafe { downloads.reshape((AV_PIX_FMT_NV12, 1919, 1081)) }.expect("a pool");
        assert_eq!(downloads.linesizes, [1920, 1920, 0, 0]);
        assert_eq!(downloads.offsets[1], 1920 * 1081);
    }
}
