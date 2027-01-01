use icu_casemap::CaseMapper;
use icu_locale_core::LanguageIdentifier;
use icu_normalizer::{ComposingNormalizer, DecomposingNormalizer};
use icu_properties::CodePointMapData;
use icu_properties::props::GeneralCategory as Category;

use crate::{Error, Result, invalid};

pub const UNICODE: &str = "17.0.0";
const ESCAPE: char = '\\';
pub const ZERO_WIDTH_SPACE: char = '\u{200b}';

#[derive(Clone, PartialEq, Eq, Debug)]
enum Piece {
    Any,
    One,
    Exact(char),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Pattern {
    pub prefix: String,
    pieces: Vec<Piece>,
    caseless: bool,
}

impl Pattern {
    pub fn like(pattern: &str, caseless: bool) -> Result<Self> {
        let pattern = if caseless {
            one_case(pattern)
        } else {
            pattern.into()
        };
        let (mut pieces, mut prefix, mut literal) = (Vec::new(), String::new(), true);
        let mut characters = pattern.chars();
        while let Some(c) = characters.next() {
            let piece = match c {
                '%' => Piece::Any,
                '_' => Piece::One,
                ESCAPE => match characters.next() {
                    Some(c) => Piece::Exact(c),
                    None => return invalid("A pattern cannot end with an escape"),
                },
                c => Piece::Exact(c),
            };
            match piece {
                Piece::Exact(c) if literal => prefix.push(c),
                Piece::Exact(_) => {}
                _ => literal = false,
            }
            if piece != Piece::Any || pieces.last() != Some(&Piece::Any) {
                pieces.push(piece);
            }
        }
        if caseless {
            prefix.clear();
        }
        Ok(Pattern {
            prefix,
            pieces,
            caseless,
        })
    }

    pub fn matches(&self, value: &str) -> bool {
        let folded = self.caseless.then(|| one_case(value));
        let value = folded.as_deref().unwrap_or(value);
        let (mut left, mut next) = (value.chars(), 0);
        let mut retry = None;
        loop {
            match self.pieces.get(next) {
                Some(Piece::Any) => {
                    next += 1;
                    retry = Some((next, left.clone()));
                    continue;
                }
                None if left.as_str().is_empty() => return true,
                Some(piece) => {
                    let Some(c) = left.next() else { return false };
                    if *piece == Piece::One || *piece == Piece::Exact(c) {
                        next += 1;
                        continue;
                    }
                }
                None => {}
            }
            let Some((piece, from)) = &mut retry else {
                return false;
            };
            if from.next().is_none() {
                return false;
            }
            (next, left) = (*piece, from.clone());
        }
    }
}

pub fn casefold(text: &str) -> String {
    CaseMapper::new().fold_string(text).into_owned()
}

pub fn lower(text: &str) -> String {
    CaseMapper::new()
        .lowercase_to_string(text, &LanguageIdentifier::UNKNOWN)
        .into_owned()
}

pub fn upper(text: &str) -> String {
    CaseMapper::new()
        .uppercase_to_string(text, &LanguageIdentifier::UNKNOWN)
        .into_owned()
}

fn only(mut characters: impl Iterator<Item = char>) -> Option<char> {
    let first = characters.next()?;
    characters.next().is_none().then_some(first)
}

pub fn one_case(text: &str) -> String {
    let one = |c: char| {
        if c.is_ascii() {
            return c.to_ascii_lowercase();
        }
        let folded = casefold(c.encode_utf8(&mut [0; 4]));
        let folded = only(folded.chars());
        folded
            .or_else(|| only(lower(c.encode_utf8(&mut [0; 4])).chars()))
            .unwrap_or(c)
    };
    text.chars().map(one).collect()
}

pub fn prefix_end(prefix: &str) -> Option<String> {
    let prefix = prefix.trim_end_matches(char::MAX);
    let last = prefix.chars().next_back()?;
    let following = match last as u32 + 1 {
        0xd800 => '\u{e000}',
        code => char::from_u32(code)?,
    };
    let kept = &prefix[..prefix.len() - last.len_utf8()];
    Some(format!("{kept}{following}"))
}

pub fn category(c: char) -> Category {
    CodePointMapData::<Category>::new().get(c)
}

pub fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let visible = |c: &char| *c == ZERO_WIDTH_SPACE || category(*c) != Category::Format;
    let text: String = text.chars().filter(visible).collect();
    let text = casefold(&DecomposingNormalizer::new_nfd().normalize(&text));
    let compatible = ComposingNormalizer::new_nfkc();
    let text = casefold(&compatible.normalize(&text));
    compatible.normalize(&text).into_owned()
}

fn is_letter_or_number(c: char) -> bool {
    use Category::{
        DecimalNumber, LetterNumber, LowercaseLetter, ModifierLetter, OtherLetter, OtherNumber,
        TitlecaseLetter, UppercaseLetter,
    };
    matches!(
        category(c),
        UppercaseLetter
            | LowercaseLetter
            | TitlecaseLetter
            | ModifierLetter
            | OtherLetter
            | DecimalNumber
            | LetterNumber
            | OtherNumber
    )
}

fn is_mark(c: char) -> bool {
    use Category::{EnclosingMark, NonspacingMark, SpacingMark};
    matches!(category(c), NonspacingMark | SpacingMark | EnclosingMark)
}

pub fn words(text: &str) -> Vec<String> {
    let (mut found, mut word) = (Vec::new(), String::new());
    for c in fold(text).chars() {
        let kept = if c.is_ascii() {
            c.is_ascii_alphanumeric()
        } else {
            is_letter_or_number(c) || (is_mark(c) && !word.is_empty())
        };
        if kept {
            word.push(c);
        } else if !word.is_empty() {
            found.push(std::mem::take(&mut word));
        }
    }
    if !word.is_empty() {
        found.push(word);
    }
    found
}

pub fn is_word(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric() || (!c.is_ascii() && is_letter_or_number(c))
}

pub fn is_word_start(c: char) -> bool {
    is_word(c) && !is_digit(c)
}

pub fn is_digit(c: char) -> bool {
    c.is_ascii_digit() || (!c.is_ascii() && category(c) == Category::DecimalNumber)
}

struct Mask<'a> {
    prefix: &'a str,
    width: usize,
    suffix: &'a str,
}

fn mask_parts(mask: &str) -> Option<Mask<'_>> {
    let start = mask.find('#')?;
    let suffix = mask[start..].trim_start_matches('#');
    let width = mask.len() - start - suffix.len();
    let valid = width <= 19 && !suffix.contains('#');
    valid.then_some(Mask {
        prefix: &mask[..start],
        width,
        suffix,
    })
}

pub fn is_mask(mask: &str) -> bool {
    mask_parts(mask).is_some()
}

pub fn masked(mask: &str, number: i128) -> String {
    let Some(parts) = mask_parts(mask) else {
        return number.to_string();
    };
    let Mask {
        prefix,
        width,
        suffix,
    } = parts;
    format!("{prefix}{number:0width$}{suffix}")
}

pub fn unmasked(name: &str, mask: &str, text: &str) -> Result<i128> {
    let digits = mask_parts(mask).map(|parts| {
        let rest = text.strip_prefix(parts.prefix).unwrap_or(text);
        rest.strip_suffix(parts.suffix).unwrap_or(rest)
    });
    let digits = digits.filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
    let number = digits.and_then(|digits| digits.parse().ok());
    if let Some(number) = number.filter(|number| masked(mask, *number) == text) {
        return Ok(number);
    }
    let mut shown = String::new();
    torva_base::text::str_repr(text, &mut shown, usize::MAX);
    Err(Error::Value(format!(
        "{name} must look like {}: {shown}",
        masked(mask, 1)
    )))
}
