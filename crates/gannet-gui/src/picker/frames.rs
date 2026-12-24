//! Image sequences: files that differ only in their frame number are shown
//! as one row, so a folder of 12,000 frames reads like one of a few files.

pub use gannet_api::copy::{Frames, sequences};

/// "12,000 frames", "238 frames, 2 missing".
pub fn frames_text(frames: &Frames) -> String {
    let mut text = format!(
        "{} frames",
        crate::model::thousands(frames.members.len() as u64)
    );
    if frames.missing > 0 {
        text += &format!(", {} missing", crate::model::thousands(frames.missing));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sequence_says_how_many_frames_it_has_and_lacks() {
        let text = |without: Option<u64>| {
            let names: Vec<String> = (8..=1010)
                .filter(|n| Some(*n) != without)
                .map(|n| format!("a.{n}.EXR"))
                .collect();
            let all = sequences(names.iter().map(String::as_str).enumerate());
            frames_text(&all[0])
        };
        assert_eq!(text(None), "1,003 frames");
        assert_eq!(text(Some(500)), "1,002 frames, 1 missing");
    }
}
