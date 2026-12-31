use std::ffi::{CStr, c_char, c_void};
use std::ptr::null_mut;

use ndk::native_window::NativeWindow;

use crate::Picture;

type Pointer = *mut c_void;

#[link(name = "EGL")]
unsafe extern "C" {
    fn eglGetDisplay(native: Pointer) -> Pointer;
    fn eglInitialize(display: Pointer, major: *mut i32, minor: *mut i32) -> u32;
    fn eglChooseConfig(
        display: Pointer,
        wanted: *const i32,
        configs: *mut Pointer,
        room: i32,
        found: *mut i32,
    ) -> u32;
    fn eglCreateContext(
        display: Pointer,
        config: Pointer,
        share: Pointer,
        wanted: *const i32,
    ) -> Pointer;
    fn eglCreateWindowSurface(
        display: Pointer,
        config: Pointer,
        window: Pointer,
        wanted: *const i32,
    ) -> Pointer;
    fn eglCreatePbufferSurface(display: Pointer, config: Pointer, wanted: *const i32) -> Pointer;
    fn eglMakeCurrent(display: Pointer, draw: Pointer, read: Pointer, context: Pointer) -> u32;
    fn eglPresentationTimeANDROID(display: Pointer, surface: Pointer, time: i64) -> u32;
    fn eglSwapBuffers(display: Pointer, surface: Pointer) -> u32;
    fn eglDestroySurface(display: Pointer, surface: Pointer) -> u32;
    fn eglDestroyContext(display: Pointer, context: Pointer) -> u32;
    fn eglReleaseThread() -> u32;
}

#[link(name = "GLESv2")]
unsafe extern "C" {
    fn glCreateProgram() -> u32;
    fn glCreateShader(kind: u32) -> u32;
    fn glShaderSource(shader: u32, count: i32, text: *const *const c_char, lengths: *const i32);
    fn glCompileShader(shader: u32);
    fn glAttachShader(program: u32, shader: u32);
    fn glLinkProgram(program: u32);
    fn glGetProgramiv(program: u32, name: u32, value: *mut i32);
    fn glUseProgram(program: u32);
    fn glGetAttribLocation(program: u32, name: *const c_char) -> i32;
    fn glGetUniformLocation(program: u32, name: *const c_char) -> i32;
    fn glEnableVertexAttribArray(place: u32);
    fn glVertexAttribPointer(
        place: u32,
        size: i32,
        kind: u32,
        scaled: u8,
        stride: i32,
        from: *const c_void,
    );
    fn glUniformMatrix4fv(place: i32, count: i32, turned: u8, values: *const f32);
    fn glGenTextures(count: i32, names: *mut u32);
    fn glBindTexture(kind: u32, name: u32);
    fn glTexParameteri(kind: u32, name: u32, value: i32);
    fn glTexImage2D(
        kind: u32,
        level: i32,
        inside: i32,
        width: i32,
        height: i32,
        border: i32,
        format: u32,
        part: u32,
        pixels: *const c_void,
    );
    fn glViewport(x: i32, y: i32, width: i32, height: i32);
    fn glClear(what: u32);
    fn glDrawArrays(mode: u32, first: i32, count: i32);
    fn glReadPixels(
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        format: u32,
        part: u32,
        pixels: *mut c_void,
    );
}

const EGL_ALPHA_SIZE: i32 = 0x3021;
const EGL_BLUE_SIZE: i32 = 0x3022;
const EGL_GREEN_SIZE: i32 = 0x3023;
const EGL_RED_SIZE: i32 = 0x3024;
const EGL_SURFACE_TYPE: i32 = 0x3033;
const EGL_NONE: i32 = 0x3038;
const EGL_RENDERABLE_TYPE: i32 = 0x3040;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_WIDTH: i32 = 0x3057;
const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;
const EGL_RECORDABLE_ANDROID: i32 = 0x3142;
const EGL_PBUFFER_BIT: i32 = 1;
const EGL_WINDOW_BIT: i32 = 4;
const EGL_OPENGL_ES2_BIT: i32 = 4;

const GL_TRIANGLE_STRIP: u32 = 5;
const GL_TEXTURE_2D: u32 = 0x0de1;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_FLOAT: u32 = 0x1406;
const GL_RGBA: u32 = 0x1908;
const GL_LINEAR: i32 = 0x2601;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_CLAMP_TO_EDGE: i32 = 0x812f;
const GL_FRAGMENT_SHADER: u32 = 0x8b30;
const GL_VERTEX_SHADER: u32 = 0x8b31;
const GL_LINK_STATUS: u32 = 0x8b82;
const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8d65;

const VERTEX: &CStr = c"
    uniform mat4 placing;
    attribute vec2 corner;
    varying vec2 place;
    void main() {
        gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
        place = (placing * vec4(corner, 0.0, 1.0)).xy;
    }
";
const PLAIN: &CStr = c"
    precision mediump float;
    uniform sampler2D picture;
    varying vec2 place;
    void main() {
        gl_FragColor = vec4(texture2D(picture, place).rgb, 1.0);
    }
";
const FROM_DECODER: &CStr = c"
    #extension GL_OES_EGL_image_external : require
    precision mediump float;
    uniform samplerExternalOES picture;
    varying vec2 place;
    void main() {
        gl_FragColor = vec4(texture2D(picture, place).rgb, 1.0);
    }
";
static CORNERS: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];

/// Draws one picture over everything. It belongs to the thread that made it.
pub struct Drawing {
    display: Pointer,
    context: Pointer,
    target: Pointer,
    size: (i32, i32),
    placing: i32,
    pub texture: u32,
}

impl Drawing {
    /// Onto an encoder's window.
    pub fn onto(window: &NativeWindow, size: (i32, i32)) -> Option<Self> {
        Self::new(Some(window), size)
    }

    /// Of a decoder's pictures, to be read back.
    pub fn aside(size: (i32, i32)) -> Option<Self> {
        Self::new(None, size)
    }

    fn new(window: Option<&NativeWindow>, size: (i32, i32)) -> Option<Self> {
        let mut wanted = vec![
            EGL_RED_SIZE,
            8,
            EGL_GREEN_SIZE,
            8,
            EGL_BLUE_SIZE,
            8,
            EGL_ALPHA_SIZE,
            8,
            EGL_RENDERABLE_TYPE,
            EGL_OPENGL_ES2_BIT,
            EGL_SURFACE_TYPE,
            if window.is_some() {
                EGL_WINDOW_BIT
            } else {
                EGL_PBUFFER_BIT
            },
        ];
        if window.is_some() {
            wanted.extend([EGL_RECORDABLE_ANDROID, 1]);
        }
        wanted.push(EGL_NONE);
        // SAFETY: every list ends with `EGL_NONE`, and what is made is checked before it is used.
        unsafe {
            let display = eglGetDisplay(null_mut());
            let (mut config, mut found) = (null_mut(), 0);
            if eglInitialize(display, null_mut(), null_mut()) == 0
                || eglChooseConfig(display, wanted.as_ptr(), &mut config, 1, &mut found) == 0
                || found == 0
            {
                return None;
            }
            let version = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
            let context = eglCreateContext(display, config, null_mut(), version.as_ptr());
            let target = match window {
                Some(window) => eglCreateWindowSurface(
                    display,
                    config,
                    window.ptr().as_ptr().cast(),
                    [EGL_NONE].as_ptr(),
                ),
                None => {
                    let shape = [EGL_WIDTH, size.0, EGL_HEIGHT, size.1, EGL_NONE];
                    eglCreatePbufferSurface(display, config, shape.as_ptr())
                }
            };
            let mut drawing = Self {
                display,
                context,
                target,
                size,
                placing: 0,
                texture: 0,
            };
            if eglMakeCurrent(display, target, target, context) == 0 {
                return None;
            }
            drawing.prepare(window.is_none())?;
            Some(drawing)
        }
    }

    unsafe fn prepare(&mut self, from_decoder: bool) -> Option<()> {
        let (kind, fragment) = if from_decoder {
            (GL_TEXTURE_EXTERNAL_OES, FROM_DECODER)
        } else {
            (GL_TEXTURE_2D, PLAIN)
        };
        // SAFETY: the context is this thread's, and the texts and corners last forever.
        unsafe {
            let program = glCreateProgram();
            for (kind, text) in [(GL_VERTEX_SHADER, VERTEX), (GL_FRAGMENT_SHADER, fragment)] {
                let shader = glCreateShader(kind);
                glShaderSource(shader, 1, &text.as_ptr(), std::ptr::null());
                glCompileShader(shader);
                glAttachShader(program, shader);
            }
            glLinkProgram(program);
            let mut linked = 0;
            glGetProgramiv(program, GL_LINK_STATUS, &mut linked);
            if linked == 0 {
                return None;
            }
            glUseProgram(program);
            self.placing = glGetUniformLocation(program, c"placing".as_ptr());
            let corner = glGetAttribLocation(program, c"corner".as_ptr()) as u32;
            glEnableVertexAttribArray(corner);
            glVertexAttribPointer(corner, 2, GL_FLOAT, 0, 0, CORNERS.as_ptr().cast());
            glGenTextures(1, &mut self.texture);
            glBindTexture(kind, self.texture);
            for (name, value) in [
                (GL_TEXTURE_MIN_FILTER, GL_LINEAR),
                (GL_TEXTURE_MAG_FILTER, GL_LINEAR),
                (GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE),
                (GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE),
            ] {
                glTexParameteri(kind, name, value);
            }
            glViewport(0, 0, self.size.0, self.size.1);
        }
        Some(())
    }

    /// Gives the encoder a picture for a time in nanoseconds. One of another shape gets black bars.
    pub fn show(&self, picture: &Picture, mirrored: bool, time: i64) -> bool {
        let (width, height) = (picture.width as i32, picture.height as i32);
        let share = (self.size.0 as f32 / width as f32).min(self.size.1 as f32 / height as f32);
        let across = ((width as f32 * share).round() as i32).min(self.size.0);
        let down = ((height as f32 * share).round() as i32).min(self.size.1);
        // A picture's first row is its top one, and a texture's is its bottom one.
        let (turn, from) = if mirrored { (-1.0, 1.0) } else { (1.0, 0.0) };
        let placing = [
            turn, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, from, 1.0, 0.0, 1.0,
        ];
        if picture.pixels.len() < (width as usize) * (height as usize) * 4 {
            return false;
        }
        // SAFETY: the context is this thread's, and the picture has all the pixels its size asks for.
        unsafe {
            glClear(GL_COLOR_BUFFER_BIT);
            glViewport(
                (self.size.0 - across) / 2,
                (self.size.1 - down) / 2,
                across,
                down,
            );
            let pixels = picture.pixels.as_ptr().cast();
            glTexImage2D(
                GL_TEXTURE_2D,
                0,
                GL_RGBA as i32,
                width,
                height,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                pixels,
            );
            glUniformMatrix4fv(self.placing, 1, 0, placing.as_ptr());
            glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
            eglPresentationTimeANDROID(self.display, self.target, time);
            eglSwapBuffers(self.display, self.target) != 0
        }
    }

    /// What the decoder left in the texture, placed as it says.
    pub fn read(&self, placing: &[f32; 16]) -> Picture {
        let (width, height) = self.size;
        let mut pixels = vec![0; width as usize * height as usize * 4];
        // Pixels are read from the bottom row up, so it is drawn upside down.
        let mut placing = *placing;
        for row in 0..4 {
            placing[12 + row] += placing[4 + row];
            placing[4 + row] = -placing[4 + row];
        }
        // SAFETY: the context is this thread's, and there is room for every pixel.
        unsafe {
            glUniformMatrix4fv(self.placing, 1, 0, placing.as_ptr());
            glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
            glReadPixels(
                0,
                0,
                width,
                height,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                pixels.as_mut_ptr().cast(),
            );
        }
        Picture {
            width: width as u32,
            height: height as u32,
            pixels,
        }
    }
}

impl Drop for Drawing {
    fn drop(&mut self) {
        // SAFETY: these are this one's own. The display is the whole app's, so it stays.
        unsafe {
            eglMakeCurrent(self.display, null_mut(), null_mut(), null_mut());
            if !self.target.is_null() {
                eglDestroySurface(self.display, self.target);
            }
            if !self.context.is_null() {
                eglDestroyContext(self.display, self.context);
            }
            eglReleaseThread();
        }
    }
}
