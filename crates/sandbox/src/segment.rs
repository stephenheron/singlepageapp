//! Text segmentation behind the runtime's `Intl.Segmenter`
//! (`crates/sandbox/runtime/intl.lazy.js`): the Unicode Text Segmentation
//! rules (UAX #29) from the `unicode-segmentation` crate.
//!
//! The rules are the default ones, the same for every locale, and there is no
//! dictionary: a run of Han, Thai or other unspaced script is not split into
//! the words ICU would find (see `docs/sandbox-web-apis.md`).

use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Granularity {
    Grapheme,
    Word,
    Sentence,
}

impl Granularity {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "grapheme" => Some(Self::Grapheme),
            "word" => Some(Self::Word),
            "sentence" => Some(Self::Sentence),
            _ => None,
        }
    }
}

/// Where each segment of a text ends, in UTF-16 code units (what JS string
/// indices count), in order; the last is the text's length.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Segments {
    pub ends: Vec<u32>,
    /// For [`Granularity::Word`]: whether each segment is a word (has a
    /// letter or a digit) rather than spaces or punctuation.
    pub word_like: Option<Vec<bool>>,
}

/// Segment `text`. `None` if it is longer than a JS string can be.
pub(crate) fn segment(text: &str, granularity: Granularity) -> Option<Segments> {
    let mut out = Segments {
        ends: Vec::new(),
        word_like: (granularity == Granularity::Word).then(Vec::new),
    };
    let mut end: u32 = 0;
    let mut push = |out: &mut Segments, piece: &str| -> Option<()> {
        let units: usize = piece.chars().map(char::len_utf16).sum();
        end = end.checked_add(u32::try_from(units).ok()?)?;
        out.ends.push(end);
        if let Some(flags) = &mut out.word_like {
            flags.push(piece.chars().any(char::is_alphanumeric));
        }
        Some(())
    };
    match granularity {
        Granularity::Grapheme => {
            for piece in text.graphemes(true) {
                push(&mut out, piece)?;
            }
        }
        Granularity::Word => {
            for piece in text.split_word_bounds() {
                push(&mut out, piece)?;
            }
        }
        Granularity::Sentence => {
            for piece in text.split_sentence_bounds() {
                push(&mut out, piece)?;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ends(text: &str, g: Granularity) -> Vec<u32> {
        segment(text, g).map(|s| s.ends).unwrap_or_default()
    }

    #[test]
    fn graphemes_count_utf16_units() {
        // "e" + combining acute, a family emoji (ZWJ sequence), a flag.
        let text = "e\u{301}👨‍👩‍👧🇬🇧a";
        assert_eq!(ends(text, Granularity::Grapheme), vec![2, 10, 14, 15]);
    }

    #[test]
    fn words_are_flagged() {
        let s = segment("Hi, there 42!", Granularity::Word).unwrap_or_default();
        assert_eq!(s.ends, vec![2, 3, 4, 9, 10, 12, 13]);
        assert_eq!(
            s.word_like,
            Some(vec![true, false, false, true, false, true, false])
        );
    }

    #[test]
    fn sentences_and_empty_text() {
        assert_eq!(ends("One. Two? Three", Granularity::Sentence), vec![5, 10, 15]);
        assert_eq!(ends("", Granularity::Word), Vec::<u32>::new());
        assert_eq!(Granularity::parse("line"), None);
    }
}
