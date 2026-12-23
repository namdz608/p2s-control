//! Vietnamese name order with numbers compared by value, close to localeCompare('vi', numeric).
use std::cmp::Ordering;
use unicode_normalization::UnicodeNormalization;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Other(char),
    /// Length first, so longer numbers without leading zeros are larger.
    Number(usize, String),
    /// Base letter, then the mark that makes a separate Vietnamese letter: ă â ê ô ơ ư đ.
    Letter(char, u8),
}

/// Letters decide first; tones and then case only break ties.
fn key(text: &str) -> (Vec<Part>, Vec<char>, String) {
    let (mut parts, mut tones, mut digits) = (Vec::new(), Vec::new(), String::new());
    let flush = |digits: &mut String, parts: &mut Vec<Part>| {
        if !digits.is_empty() {
            let value = digits.trim_start_matches('0').to_string();
            parts.push(Part::Number(value.len(), value));
            digits.clear();
        }
    };
    for c in text.to_lowercase().nfd() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        flush(&mut digits, &mut parts);
        let mark = match c {
            '\u{306}' => 1,
            '\u{302}' => 2,
            '\u{31b}' => 3,
            _ => 0,
        };
        match parts.last_mut() {
            Some(Part::Letter(_, existing)) if mark > 0 => *existing = mark,
            _ if ('\u{300}'..='\u{36f}').contains(&c) => tones.push(c),
            _ if c == 'đ' => parts.push(Part::Letter('d', 4)),
            _ if c.is_alphabetic() => parts.push(Part::Letter(c, 0)),
            _ => parts.push(Part::Other(c)),
        }
    }
    flush(&mut digits, &mut parts);
    (parts, tones, text.to_string())
}

pub fn compare(a: &str, b: &str) -> Ordering {
    key(a).cmp(&key(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_numbers_by_value_and_vietnamese_letters() {
        let mut names = ["mẫu 10", "Mẫu 2", "đèn", "dây", "ăn", "âm", "az", "_x", "3"];
        names.sort_by(|a, b| compare(a, b));
        assert_eq!(names, ["_x", "3", "az", "ăn", "âm", "dây", "đèn", "Mẫu 2", "mẫu 10"]);
    }
}
