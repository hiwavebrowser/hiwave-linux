//! Linux-carried (not upstream): the word shaper on the Linux text backend.
//!
//! The word store shapes each word alone. HarfBuzz picks a buffer's script from its contents, so
//! a word with no letters (digits, punctuation) is shaped under the default script when alone and
//! under Latin inside a sentence. The face probe (`word_safe`) only compares single characters
//! between spaces, so it does not see a difference between the two for a word of several such
//! characters. These tests compare the composed run with the run shaped whole on text made of
//! such words, for every family the probe passes.

use super::*;
use rustkit_css::{FontStretch, FontStyle, FontWeight};

fn chain(family: &str) -> crate::text::FontFamilyChain {
    crate::text::FontFamilyChain { primary: family.into(), fallbacks: vec![], stand_ins: 0, options: None }
}

const FAMILIES: [&str; 9] =
    ["Times", "Helvetica", "Arial", "Georgia", "Verdana", "Menlo", "-apple-system", "sans-serif", "serif"];

const TEXTS: [&str; 6] = [
    "Total 1,174.17 of 11/11/2011 (77%) at 4:47 - 7.1.1 and 1-1",
    "AV. To: \u{201C}Yes\u{201D} \u{2018}no\u{2019} \u{2014} 17\u{2013}71 \u{2026} \u{2019}11 \u{2019} 7\u{2019}",
    "11 77 17 71 47 74 1.1 7.7 (1) [7] {11} <17> \"71\" '47' 1/7 7/1",
    "!? ?! ... --- ::: ;;; ,,, \u{2019}\u{2019} \u{201D}. .\u{201C} (\u{2018}) -- //",
    "T. V, W; Y: P. F, r. y, 7. 7, 1' 1\" A' A\" L' L\"",
    "\u{2019} \u{2018} \u{201D} \u{201C} \u{2014} \u{2013} \u{2026} ' \" - . , : ;",
];

/// A composed run is the run shaped whole, on text whose words are digits and punctuation.
#[test]
fn a_run_of_digit_and_punctuation_words_composes_to_the_run_shaped_whole() {
    let shaper = crate::text::TextShaper::new();
    let mut composed_runs = 0;
    let mut wrong = Vec::new();
    for family in FAMILIES {
        for (weight, style) in [(400, FontStyle::Normal), (700, FontStyle::Normal), (400, FontStyle::Italic)] {
            for size in [13.0f32, 16.0, 32.0] {
                for text in TEXTS {
                    let Some(composed) =
                        shaper.shape_by_words_for_test(text, &chain(family), FontWeight(weight), style, size)
                    else {
                        continue;
                    };
                    composed_runs += 1;
                    let whole = shaper
                        .shape_whole_for_test(text, &chain(family), FontWeight(weight), style, FontStretch::Normal, size)
                        .expect("shapes");
                    if format!("{composed:?}") != format!("{whole:?}") {
                        let at = composed
                            .glyphs
                            .iter()
                            .zip(&whole.glyphs)
                            .position(|(a, b)| a.advance.to_bits() != b.advance.to_bits() || a.glyph_id != b.glyph_id);
                        wrong.push(format!(
                            "{family} {weight} {style:?} {size}px {text:?}: first glyph that differs {:?}, widths {} / {}",
                            at.map(|i| (i, composed.glyphs[i].character, composed.glyphs[i].advance, whole.glyphs[i].advance)),
                            composed.metrics.width,
                            whole.metrics.width
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} of {composed_runs} composed runs differ:\n{}", wrong.len(), wrong.join("\n"));
    // Where the probe refuses every family (a host with none of these faces), nothing was compared.
    assert!(composed_runs > 0, "no family shaped by words: the test compared nothing");
    eprintln!("composed runs compared: {composed_runs}");
}
