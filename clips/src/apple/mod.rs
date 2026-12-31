mod capture;
mod pixels;
mod playing;
pub mod studio;

pub use capture::{largest as camera_size, run as run_camera};
use objc2::runtime::AnyObject;
use objc2_foundation::{NSDictionary, NSError, NSNumber, NSString};

/// The constants are missing only on systems older than those AVFoundation came with.
fn known<T: ?Sized>(constant: Option<&'static T>) -> &'static T {
    constant.expect("AVFoundation has this constant")
}

fn why(problem: Option<&NSError>, otherwise: &str) -> crate::Error {
    crate::failed(problem.map_or_else(
        || otherwise.to_owned(),
        |problem| problem.localizedDescription().to_string(),
    ))
}

type Values = objc2::rc::Retained<NSDictionary<NSString, AnyObject>>;

fn values(pairs: &[(&NSString, &AnyObject)]) -> Values {
    let (names, values): (Vec<_>, Vec<_>) = pairs.iter().copied().unzip();
    NSDictionary::from_slices(&names, &values)
}

fn number(value: u32) -> objc2::rc::Retained<NSNumber> {
    NSNumber::new_u32(value)
}
