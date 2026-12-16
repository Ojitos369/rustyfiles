//! Linux stand-in for video_thumb_helper.rs (the Windows helper process that decodes video thumbnails). Not started here.

pub const ARG: &str = "--thumb-helper";

pub fn is_arg(arg: Option<&str>) -> bool {
    arg == Some(ARG)
}

pub fn run() -> i32 {
    1
}
