#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_119_titles_keep_growing_above_the_largest_curve() {
    for text in ["一二三四五", "abcdefgh", "00000000"] {
        let widths = [11., 24., 36., 48., 72.]
            .map(|size| excel_autofit_chars_wrapped_at_size_font(text, false, 0, false, size, "等线"));
        assert!(
            widths.windows(2).all(|pair| pair[1] > pair[0]),
            "{text} {widths:?}"
        );
    }
}
