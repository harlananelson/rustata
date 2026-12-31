//! `date()` as it is below version 10.
//!
//! Black-box StataNow/SE 19.5, the same in expressions and in Mata, no difference in 120,000 random
//! texts and masks:
//! - The mask is `d`, `m` and `y` in any order and in either case, with blanks only around it. A
//!   number may stand right before `y`.
//! - The text is exactly three parts, each a run of digits or of letters. Between two parts stand
//!   any of blank `'` `,` `-` `.` `/` `:`, or nothing between digits and letters. Around the three
//!   parts only blanks are allowed.
//! - Only a year of exactly two digits is completed: by the number in the mask (of one or two
//!   digits), else by the top year. Other years count as written, `0100` is the year 100.
//! - The top year loses its fraction, has to be from 1000 to 9999 and excludes a number in the mask.

use super::date::{month_from_word, stata_mdy};
use super::{MataReal, before_nul};

impl MataReal {
    /// `date(s, mask, topyear)` below version 10, in Mata and in Stata expressions (`None` =
    /// missing). A missing `topyear` is like none.
    #[must_use]
    pub fn parse_old_date(s: &[u8], mask: &[u8], topyear: Option<f64>) -> Option<i64> {
        let (fields, century) = read_mask(before_nul(mask))?;
        let topyear = match topyear {
            Some(_) if !century.is_empty() => return None,
            Some(top) => Some((1000.0..10_000.0).contains(&top).then_some(top as i64)?),
            None => None,
        };
        let (mut day, mut month, mut year) = (0, 0, 0);
        for (field, part) in fields.into_iter().zip(split_text(before_nul(s))?) {
            if part.starts_with(|c: char| c.is_ascii_alphabetic()) {
                if field != b'm' {
                    return None;
                }
                month = month_from_word(&part.to_ascii_lowercase())?;
                continue;
            }
            let number = part.parse().ok()?;
            match field {
                b'd' => day = number,
                b'm' => month = number,
                _ if part.len() != 2 => year = number,
                _ => {
                    year = match (century.len(), topyear) {
                        (0, top) => top.map(|top| top - (top - number).rem_euclid(100))?,
                        (1 | 2, _) if !century.starts_with('0') => {
                            century.parse::<i64>().ok()? * 100 + number
                        }
                        _ => return None,
                    }
                }
            }
        }
        stata_mdy(year, month, day)
    }
}

/// The three lowercase letters of the mask and the number before `y`.
fn read_mask(mask: &[u8]) -> Option<([u8; 3], &str)> {
    let mask = std::str::from_utf8(mask).ok()?.trim_matches(' ');
    let start = mask.find(|c: char| c.is_ascii_digit());
    let (before, rest) = mask.split_at(start.unwrap_or(mask.len()));
    let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    if !rest.is_empty() && !after.starts_with(['y', 'Y']) {
        return None;
    }
    let letters = format!("{before}{after}").to_ascii_lowercase();
    let fields: [u8; 3] = letters.as_bytes().try_into().ok()?;
    let is_complete = b"dmy".iter().all(|field| fields.contains(field));
    is_complete.then(|| (fields, &rest[..rest.len() - after.len()]))
}

/// The three parts of the text.
fn split_text(s: &[u8]) -> Option<[&str; 3]> {
    let mut rest = std::str::from_utf8(s).ok()?.trim_matches(' ');
    let mut parts = [""; 3];
    for (idx, part) in parts.iter_mut().enumerate() {
        if idx > 0 {
            rest = rest.trim_start_matches([' ', '\'', ',', '-', '.', '/', ':']);
        }
        let is_number = rest.starts_with(|c: char| c.is_ascii_digit());
        let end =
            rest.find(|c: char| !c.is_ascii_alphanumeric() || c.is_ascii_digit() != is_number);
        (*part, rest) = rest.split_at(end.unwrap_or(rest.len()));
        if part.is_empty() {
            return None;
        }
    }
    rest.is_empty().then_some(parts)
}
