mod camera;
mod encode;
pub mod studio;

pub use camera::{largest as camera_size, run as run_camera};
use windows::Win32::Foundation::E_ACCESSDENIED;

fn problem_of(problem: windows::core::Error) -> crate::Error {
    match problem.code() {
        E_ACCESSDENIED => crate::Error::Denied,
        _ => crate::Error::Unavailable,
    }
}
