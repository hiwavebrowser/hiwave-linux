//! Support for quickly finding potential match locations.
use crate::bytesearch::ByteBitmap;
use crate::codepointset;
use crate::insn::StartPredicate;
#[cfg(feature = "utf16")]
use crate::insn::U16StartPredicate;
use crate::ir;
use crate::ir::Node;
use crate::util::{add_utf8_first_bytes_to_bitmap, utf8_first_byte};
#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, vec::Vec};
use memchr::memmem;

/// Check if a node is anchored to the start of the line/string.
/// Returns true if the node begins with a StartOfLine anchor.
fn is_start_anchored(n: &Node) -> bool {
    match n {
        Node::Anchor {
            anchor_type: ir::AnchorType::StartOfLine,
            multiline,
        } => !multiline,
        Node::Cat(nodes) => {
            // For concatenation, check if the first node is start-anchored
            nodes.first().is_some_and(is_start_anchored)
        }
        Node::CaptureGroup { contents, .. } => is_start_anchored(contents),
        // For alternation, both arms must be start-anchored
        Node::Alt(left, right) => is_start_anchored(left) && is_start_anchored(right),
        // Other nodes are not anchored
        _ => false,
    }
}

/// Convert the code point set to a first-byte bitmap.
/// That is, make a list of all of the possible first bytes of every contained
/// code point, and store that in a bitmap.
fn cps_to_first_byte_bitmap(input: &codepointset::CodePointSet) -> Box<ByteBitmap> {
    let mut bitmap = Box::<ByteBitmap>::default();
    for iv in input.intervals() {
        add_utf8_first_bytes_to_bitmap(*iv, &mut bitmap);
    }
    bitmap
}

/// The "IR" for a start predicate.
enum AbstractStartPredicate {
    /// No predicate.
    Arbitrary,

    /// Sequence of non-empty bytes.
    Sequence(Vec<u8>),

    /// Set of bytes.
    Set(Box<ByteBitmap>),
}

impl AbstractStartPredicate {
    /// \return the disjunction of two predicates.
    /// That is, a predicate that matches x OR y.
    fn disjunction(x: Self, y: Self) -> Self {
        match (x, y) {
            (Self::Arbitrary, _) => Self::Arbitrary,
            (_, Self::Arbitrary) => Self::Arbitrary,

            (Self::Sequence(s1), Self::Sequence(s2)) => {
                // Compute the length of the shared prefix.
                let shared_len = s1.iter().zip(s2.iter()).take_while(|(a, b)| a == b).count();
                debug_assert!(s1[..shared_len] == s2[..shared_len]);
                if shared_len > 0 {
                    // Use the shared prefix.
                    Self::Sequence(s1[..shared_len].to_vec())
                } else {
                    // Use a set of their first byte.
                    Self::Set(Box::new(ByteBitmap::new(&[s1[0], s2[0]])))
                }
            }

            (Self::Set(mut s1), Self::Set(s2)) => {
                s1.bitor(s2.as_ref());
                Self::Set(s1)
            }

            (Self::Set(mut s1), Self::Sequence(s2)) => {
                // Add first byte to set.
                s1.set(s2[0]);
                Self::Set(s1)
            }

            (Self::Sequence(s1), Self::Set(mut s2)) => {
                s2.set(s1[0]);
                Self::Set(s2)
            }
        }
    }

    /// Resolve ourselves to a concrete start predicate.
    fn resolve_to_insn(self) -> StartPredicate {
        match self {
            Self::Arbitrary => StartPredicate::Arbitrary,
            Self::Sequence(vals) => match vals.len() {
                0 => StartPredicate::Arbitrary,
                1 => StartPredicate::ByteSet1([vals[0]]),
                _ => StartPredicate::ByteSeq(Box::new(memmem::Finder::new(&vals).into_owned())),
            },
            Self::Set(bm) => match bm.count_bits() {
                0 => StartPredicate::Arbitrary,
                1 => StartPredicate::ByteSet1(bm.as_array()),
                2 => StartPredicate::ByteSet2(bm.as_array()),
                3 => StartPredicate::ByteSet3(bm.as_array()),
                _ => StartPredicate::ByteBracket(*bm),
            },
        }
    }
}

/// Compute any start-predicate for a node..
/// If this returns None, then the instruction is conceptually zero-width (e.g.
/// lookahead assertion) and does not contribute to the predicate.
/// If this returns StartPredicate::Arbitrary, then there is no predicate.
fn compute_start_predicate(n: &Node) -> Option<AbstractStartPredicate> {
    let arbitrary = Some(AbstractStartPredicate::Arbitrary);
    match n {
        Node::ByteSequence(bytevec) => Some(AbstractStartPredicate::Sequence(bytevec.clone())),
        Node::ByteSet(bytes) => Some(AbstractStartPredicate::Set(Box::new(ByteBitmap::new(
            bytes,
        )))),

        Node::Empty => arbitrary,
        Node::Goal => arbitrary,
        Node::BackRef { .. } | Node::BackRefAny { .. } => arbitrary,

        Node::CharSet(chars) => {
            // Pick the first bytes out.
            let bytes = chars
                .iter()
                .map(|&c| utf8_first_byte(c))
                .collect::<Vec<_>>();
            Some(AbstractStartPredicate::Set(Box::new(ByteBitmap::new(
                &bytes,
            ))))
        }

        // StringSets come from TC39 "sequence properties" and are very rare - not worth optimizing.
        Node::StringSet { .. } => arbitrary,

        // We assume that most char nodes have been optimized to ByteSeq or AnyBytes2, so skip
        // these.
        // TODO: we could support icase through bitmap of de-folded first bytes.
        Node::Char { .. } => arbitrary,

        // Cats return the first non-None value, if any.
        Node::Cat(nodes) => nodes.iter().filter_map(compute_start_predicate).next(),

        // MatchAny (aka .) is too common to do a fast prefix search for.
        Node::MatchAny => arbitrary,

        // MatchAnyExceptLineTerminator (aka .) is too common to do a fast prefix search for.
        Node::MatchAnyExceptLineTerminator => arbitrary,

        // TODO: can probably exploit some of these.
        Node::Anchor { .. } => arbitrary,
        Node::WordBoundary { .. } => arbitrary,

        // Capture groups delegate to their contents.
        Node::CaptureGroup { contents, .. } => compute_start_predicate(contents),

        // Zero-width assertions are one of the few instructions that impose no start predicate.
        Node::LookaroundAssertion { .. } => None,

        Node::Loop { loopee, quant, .. } => {
            // TODO: we could try to join two predicates if the loop were optional.
            if quant.min > 0 {
                compute_start_predicate(loopee)
            } else {
                arbitrary
            }
        }

        Node::Loop1CharBody { loopee, quant } => {
            // TODO: we could try to join two predicates if the loop were optional.
            if quant.min > 0 {
                compute_start_predicate(loopee)
            } else {
                arbitrary
            }
        }

        // This one is interesting - we compute the disjunction of the predicates of our two arms.
        Node::Alt(left, right) => {
            if let (Some(x), Some(y)) = (
                compute_start_predicate(left),
                compute_start_predicate(right),
            ) {
                Some(AbstractStartPredicate::disjunction(x, y))
            } else {
                // This indicates that one of our branches could match the empty string.
                arbitrary
            }
        }

        // Brackets get a bitmap.
        Node::Bracket(bc) => {
            // If our bracket is inverted, construct the set of code points not contained.
            let storage;
            let cps = if bc.invert {
                storage = bc.cps.inverted();
                &storage
            } else {
                &bc.cps
            };
            let bitmap = cps_to_first_byte_bitmap(cps);
            Some(AbstractStartPredicate::Set(bitmap))
        }
    }
}

/// \return the start predicate for a Regex.
pub fn predicate_for_re(re: &ir::Regex) -> StartPredicate {
    // Check if the regex is anchored to the start - if so, we can optimize
    // by avoiding string searching entirely. However, only do this when
    // multiline mode is disabled, since in multiline mode ^ can match
    // at the beginning of any line, not just the string start.
    if is_start_anchored(&re.node) && !re.flags.multiline {
        return StartPredicate::StartAnchored;
    }

    compute_start_predicate(&re.node)
        .unwrap_or(AbstractStartPredicate::Arbitrary)
        .resolve_to_insn()
}

/// HIWAVE PATCH (regex-one-byte-startpred): Latin-1 code-unit start predicate for `Text::OneByte` inputs.
/// Unlike UTF-8 `start_pred`, every byte here is an exact code unit in `0x00..=0xFF` (never a UTF-8 lead byte),
/// so `memchr`/`memmem`/`ByteBitmap` scanning on `&[u8]` is exact for all Latin-1 strings.
#[cfg(feature = "utf16")]
const MAX_ONE_BYTE_SEQ: usize = 32;
#[cfg(feature = "utf16")]
const MAX_ONE_BYTE_BRACKET_BITS: usize = 192;

#[cfg(feature = "utf16")]
enum OneBytePred {
    Arbitrary,
    /// Cannot start at any byte `<= 0xFF` (e.g. a required non-Latin-1 code point `> 0xFF`).
    Impossible,
    Sequence(Vec<u8>),
    Set(Box<ByteBitmap>),
}

#[cfg(feature = "utf16")]
impl OneBytePred {
    fn disjunction(x: Self, y: Self) -> Self {
        match (x, y) {
            (Self::Impossible, other) | (other, Self::Impossible) => other,
            (Self::Arbitrary, _) | (_, Self::Arbitrary) => Self::Arbitrary,
            (Self::Sequence(s1), Self::Sequence(s2)) => {
                let shared = s1.iter().zip(s2.iter()).take_while(|(a, b)| a == b).count();
                if shared > 0 {
                    Self::Sequence(s1[..shared].to_vec())
                } else {
                    Self::Set(Box::new(ByteBitmap::new(&[s1[0], s2[0]])))
                }
            }
            (Self::Set(mut s1), Self::Set(s2)) => {
                s1.bitor(s2.as_ref());
                Self::Set(s1)
            }
            (Self::Set(mut s1), Self::Sequence(s2)) => {
                s1.set(s2[0]);
                Self::Set(s1)
            }
            (Self::Sequence(s1), Self::Set(mut s2)) => {
                s2.set(s1[0]);
                Self::Set(s2)
            }
        }
    }

    fn resolve(self) -> StartPredicate {
        match self {
            Self::Arbitrary | Self::Impossible => StartPredicate::Arbitrary,
            Self::Sequence(vals) => match vals.len() {
                0 => StartPredicate::Arbitrary,
                1 => StartPredicate::ByteSet1([vals[0]]),
                _ => StartPredicate::ByteSeq(Box::new(memmem::Finder::new(&vals).into_owned())),
            },
            Self::Set(bm) => {
                let count = bm.count_bits() as usize;
                match count {
                    0 => StartPredicate::Arbitrary,
                    1 => StartPredicate::ByteSet1(bm.as_array()),
                    2 => StartPredicate::ByteSet2(bm.as_array()),
                    3 => StartPredicate::ByteSet3(bm.as_array()),
                    c if c <= MAX_ONE_BYTE_BRACKET_BITS => StartPredicate::ByteBracket(*bm),
                    _ => StartPredicate::Arbitrary,
                }
            }
        }
    }
}

#[cfg(feature = "utf16")]
fn compute_one_byte_predicate(n: &Node) -> Option<OneBytePred> {
    let arbitrary = Some(OneBytePred::Arbitrary);
    match n {
        // Zero-width assertions / empty nodes do not consume a starting character; skipped in `Cat`,
        // treated as potentially empty in `Alt`.
        Node::Empty
        | Node::Anchor { .. }
        | Node::WordBoundary { .. }
        | Node::LookaroundAssertion { .. } => None,

        Node::Goal | Node::BackRef { .. } | Node::BackRefAny { .. } => arbitrary,
        Node::MatchAny | Node::MatchAnyExceptLineTerminator => arbitrary,

        Node::ByteSequence(bytevec) => {
            if bytevec.is_empty() {
                None
            } else {
                Some(OneBytePred::Sequence(bytevec.clone()))
            }
        }
        Node::ByteSet(bytes) => {
            if bytes.is_empty() {
                Some(OneBytePred::Impossible)
            } else {
                Some(OneBytePred::Set(Box::new(ByteBitmap::new(bytes))))
            }
        }

        Node::Char { c } => {
            if *c <= 0xFF {
                let mut v = Vec::with_capacity(1);
                v.push(*c as u8);
                Some(OneBytePred::Sequence(v))
            } else {
                Some(OneBytePred::Impossible)
            }
        }

        Node::CharSet(chars) => {
            let mut bm = Box::<ByteBitmap>::default();
            let mut any = false;
            for &c in chars {
                if c <= 0xFF {
                    bm.set(c as u8);
                    any = true;
                }
            }
            Some(if any { OneBytePred::Set(bm) } else { OneBytePred::Impossible })
        }

        Node::StringSet { alternatives, icase } => {
            if *icase {
                return arbitrary;
            }
            let mut acc = OneBytePred::Impossible;
            for alt in alternatives {
                let Some(&first) = alt.first() else {
                    return arbitrary;
                };
                let p = if first <= 0xFF {
                    let mut v = Vec::with_capacity(1);
                    v.push(first as u8);
                    OneBytePred::Sequence(v)
                } else {
                    OneBytePred::Impossible
                };
                acc = OneBytePred::disjunction(acc, p);
            }
            Some(acc)
        }

        Node::Cat(nodes) => {
            let mut iter = nodes.iter().enumerate();
            for (idx, child) in iter.by_ref() {
                if let Some(pred) = compute_one_byte_predicate(child) {
                    if let OneBytePred::Sequence(mut seq) = pred {
                        if matches!(child, Node::Char { .. }) {
                            for next in &nodes[idx + 1..] {
                                if seq.len() >= MAX_ONE_BYTE_SEQ {
                                    break;
                                }
                                match next {
                                    Node::Char { c } if *c <= 0xFF => seq.push(*c as u8),
                                    Node::Empty => {}
                                    _ => break,
                                }
                            }
                        }
                        return Some(OneBytePred::Sequence(seq));
                    }
                    return Some(pred);
                }
            }
            None
        }

        Node::CaptureGroup { contents, .. } => compute_one_byte_predicate(contents),

        Node::Loop { loopee, quant, .. } | Node::Loop1CharBody { loopee, quant } => {
            if quant.min > 0 {
                compute_one_byte_predicate(loopee)
            } else {
                arbitrary
            }
        }

        Node::Alt(left, right) => {
            if let (Some(x), Some(y)) = (
                compute_one_byte_predicate(left),
                compute_one_byte_predicate(right),
            ) {
                Some(OneBytePred::disjunction(x, y))
            } else {
                arbitrary
            }
        }

        Node::Bracket(bc) => {
            let storage;
            let cps = if bc.invert {
                storage = bc.cps.inverted();
                &storage
            } else {
                &bc.cps
            };
            let mut bm = Box::<ByteBitmap>::default();
            let mut any = false;
            for iv in cps.intervals() {
                if iv.first > 0xFF {
                    break;
                }
                let end = iv.last.min(0xFF) as u8;
                for b in (iv.first as u8)..=end {
                    bm.set(b);
                    any = true;
                }
            }
            Some(if any { OneBytePred::Set(bm) } else { OneBytePred::Impossible })
        }
    }
}

#[cfg(feature = "utf16")]
pub fn one_byte_predicate_for_re(re: &ir::Regex) -> StartPredicate {
    if is_start_anchored(&re.node) && !re.flags.multiline {
        return StartPredicate::StartAnchored;
    }
    compute_one_byte_predicate(&re.node)
        .unwrap_or(OneBytePred::Arbitrary)
        .resolve()
}

/// HIWAVE PATCH (regex-u16-startpred): exact non-surrogate BMP start predicate for `&[u16]` inputs.
/// Returns `Arbitrary` whenever any branch could start with a surrogate or astral code point (`> 0xFFFF`),
/// or with > 4 non-Latin-1 BMP code points, guaranteeing 100% soundness on both UCS-2 and UTF-16 inputs.
#[cfg(feature = "utf16")]
#[inline]
fn is_bmp_non_surrogate(c: u32) -> Option<u16> {
    if c <= 0xFFFF && !(0xD800..=0xDFFF).contains(&c) {
        Some(c as u16)
    } else {
        None
    }
}

#[cfg(feature = "utf16")]
enum U16Pred {
    Arbitrary,
    Sequence(Vec<u16>),
    /// Small set of up to 4 non-surrogate BMP units (sorted/deduped).
    SmallSet(Vec<u16>),
    /// Latin-1 bitmap (`0x00..=0xFF` only — guaranteed no code points `> 0xFF`).
    Latin1(Box<ByteBitmap>),
}

#[cfg(feature = "utf16")]
impl U16Pred {
    fn from_small_set(mut v: Vec<u16>) -> Self {
        v.sort_unstable();
        v.dedup();
        if v.is_empty() {
            Self::Arbitrary
        } else if v.len() <= 4 {
            Self::SmallSet(v)
        } else if v.iter().all(|&u| u <= 0xFF) {
            let mut bm = Box::<ByteBitmap>::default();
            for u in v {
                bm.set(u as u8);
            }
            Self::Latin1(bm)
        } else {
            Self::Arbitrary
        }
    }

    fn disjunction(x: Self, y: Self) -> Self {
        match (x, y) {
            (Self::Arbitrary, _) | (_, Self::Arbitrary) => Self::Arbitrary,
            (Self::Sequence(s1), Self::Sequence(s2)) => {
                let shared = s1.iter().zip(s2.iter()).take_while(|(a, b)| a == b).count();
                if shared > 0 {
                    Self::Sequence(s1[..shared].to_vec())
                } else {
                    let mut v = Vec::with_capacity(2);
                    v.push(s1[0]);
                    v.push(s2[0]);
                    Self::from_small_set(v)
                }
            }
            (Self::SmallSet(mut a), Self::SmallSet(b)) => {
                a.extend_from_slice(&b);
                Self::from_small_set(a)
            }
            (Self::SmallSet(mut a), Self::Sequence(s)) | (Self::Sequence(s), Self::SmallSet(mut a)) => {
                a.push(s[0]);
                Self::from_small_set(a)
            }
            (Self::Latin1(mut bm), Self::Latin1(bm2)) => {
                bm.bitor(bm2.as_ref());
                Self::Latin1(bm)
            }
            (Self::Latin1(mut bm), Self::Sequence(s)) | (Self::Sequence(s), Self::Latin1(mut bm)) => {
                if s[0] <= 0xFF {
                    bm.set(s[0] as u8);
                    Self::Latin1(bm)
                } else {
                    Self::Arbitrary
                }
            }
            (Self::Latin1(mut bm), Self::SmallSet(v)) | (Self::SmallSet(v), Self::Latin1(mut bm)) => {
                if v.iter().all(|&u| u <= 0xFF) {
                    for u in v {
                        bm.set(u as u8);
                    }
                    Self::Latin1(bm)
                } else {
                    Self::Arbitrary
                }
            }
        }
    }

    fn resolve(self) -> U16StartPredicate {
        match self {
            Self::Arbitrary => U16StartPredicate::Arbitrary,
            Self::Sequence(v) => match v.len() {
                0 => U16StartPredicate::Arbitrary,
                1 => U16StartPredicate::Unit1(v[0]),
                _ => U16StartPredicate::UnitSeq(v.into_boxed_slice()),
            },
            Self::SmallSet(v) => match v.as_slice() {
                [a] => U16StartPredicate::Unit1(*a),
                [a, b] => U16StartPredicate::Unit2(*a, *b),
                [a, b, c] => U16StartPredicate::Unit3(*a, *b, *c),
                [a, b, c, d] => U16StartPredicate::Unit4(*a, *b, *c, *d),
                _ => U16StartPredicate::Arbitrary,
            },
            Self::Latin1(bm) => {
                let count = bm.count_bits() as usize;
                match count {
                    0 => U16StartPredicate::Arbitrary,
                    1 => {
                        let [a] = bm.as_array();
                        U16StartPredicate::Unit1(a as u16)
                    }
                    2 => {
                        let [a, b] = bm.as_array();
                        U16StartPredicate::Unit2(a as u16, b as u16)
                    }
                    3 => {
                        let [a, b, c] = bm.as_array();
                        U16StartPredicate::Unit3(a as u16, b as u16, c as u16)
                    }
                    c if c <= MAX_ONE_BYTE_BRACKET_BITS => U16StartPredicate::Latin1Bitmap(*bm),
                    _ => U16StartPredicate::Arbitrary,
                }
            }
        }
    }
}

#[cfg(feature = "utf16")]
fn compute_u16_predicate(n: &Node) -> Option<U16Pred> {
    let arbitrary = Some(U16Pred::Arbitrary);
    match n {
        Node::Empty
        | Node::Anchor { .. }
        | Node::WordBoundary { .. }
        | Node::LookaroundAssertion { .. } => None,

        Node::Goal
        | Node::BackRef { .. }
        | Node::BackRefAny { .. }
        | Node::MatchAny
        | Node::MatchAnyExceptLineTerminator
        | Node::ByteSequence(_)
        | Node::ByteSet(_) => arbitrary,

        Node::Char { c } => match is_bmp_non_surrogate(*c) {
            Some(u) => {
                let mut v = Vec::with_capacity(1);
                v.push(u);
                Some(U16Pred::Sequence(v))
            }
            None => arbitrary,
        },

        Node::CharSet(chars) => {
            if chars.is_empty() {
                return arbitrary;
            }
            let mut units = Vec::with_capacity(chars.len());
            for &c in chars {
                match is_bmp_non_surrogate(c) {
                    Some(u) => units.push(u),
                    None => return arbitrary,
                }
            }
            Some(U16Pred::from_small_set(units))
        }

        Node::StringSet { alternatives, icase } => {
            if *icase || alternatives.is_empty() {
                return arbitrary;
            }
            let mut units = Vec::with_capacity(alternatives.len());
            for alt in alternatives {
                let Some(&first) = alt.first() else {
                    return arbitrary;
                };
                match is_bmp_non_surrogate(first) {
                    Some(u) => units.push(u),
                    None => return arbitrary,
                }
            }
            Some(U16Pred::from_small_set(units))
        }

        Node::Cat(nodes) => {
            for (idx, child) in nodes.iter().enumerate() {
                if let Some(pred) = compute_u16_predicate(child) {
                    if let U16Pred::Sequence(mut seq) = pred {
                        if matches!(child, Node::Char { .. }) {
                            for next in &nodes[idx + 1..] {
                                if seq.len() >= MAX_ONE_BYTE_SEQ {
                                    break;
                                }
                                match next {
                                    Node::Char { c } => match is_bmp_non_surrogate(*c) {
                                        Some(u) => seq.push(u),
                                        None => break,
                                    },
                                    Node::Empty => {}
                                    _ => break,
                                }
                            }
                        }
                        return Some(U16Pred::Sequence(seq));
                    }
                    return Some(pred);
                }
            }
            None
        }

        Node::CaptureGroup { contents, .. } => compute_u16_predicate(contents),

        Node::Loop { loopee, quant, .. } | Node::Loop1CharBody { loopee, quant } => {
            if quant.min > 0 {
                compute_u16_predicate(loopee)
            } else {
                arbitrary
            }
        }

        Node::Alt(left, right) => {
            if let (Some(x), Some(y)) = (
                compute_u16_predicate(left),
                compute_u16_predicate(right),
            ) {
                Some(U16Pred::disjunction(x, y))
            } else {
                arbitrary
            }
        }

        Node::Bracket(bc) => {
            // An inverted bracket always includes code points > 0xFF.
            if bc.invert {
                return arbitrary;
            }
            // All intervals must be <= 0xFF to use the Latin1Bitmap (or <= 4 BMP units).
            let mut all_latin1 = true;
            let mut small: Vec<u16> = Vec::new();
            for iv in bc.cps.intervals() {
                if iv.last > 0xFF {
                    all_latin1 = false;
                }
                if small.len() <= 4 {
                    if iv.last.saturating_sub(iv.first) > 4 {
                        small.clear();
                        // Mark overflow by pushing 5 dummy items if needed.
                        if !all_latin1 {
                            return arbitrary;
                        }
                        small.resize(5, 0);
                    } else {
                        for c in iv.first..=iv.last {
                            match is_bmp_non_surrogate(c) {
                                Some(u) => small.push(u),
                                None => return arbitrary,
                            }
                        }
                    }
                } else if !all_latin1 {
                    return arbitrary;
                }
            }
            if !all_latin1 {
                return Some(U16Pred::from_small_set(small));
            }
            let mut bm = Box::<ByteBitmap>::default();
            let mut any = false;
            for iv in bc.cps.intervals() {
                for b in (iv.first as u8)..=(iv.last as u8) {
                    bm.set(b);
                    any = true;
                }
            }
            Some(if any { U16Pred::Latin1(bm) } else { U16Pred::Arbitrary })
        }
    }
}

#[cfg(feature = "utf16")]
pub fn u16_predicate_for_re(re: &ir::Regex) -> U16StartPredicate {
    if is_start_anchored(&re.node) && !re.flags.multiline {
        return U16StartPredicate::Arbitrary;
    }
    compute_u16_predicate(&re.node)
        .unwrap_or(U16Pred::Arbitrary)
        .resolve()
}
