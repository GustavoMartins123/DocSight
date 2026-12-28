use crate::DocsightError;

const CARDINAL_ONES: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];

const CARDINAL_TENS: [&str; 10] = [
    "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];

const ORDINAL_ONES: [&str; 20] = [
    "zeroth",
    "first",
    "second",
    "third",
    "fourth",
    "fifth",
    "sixth",
    "seventh",
    "eighth",
    "ninth",
    "tenth",
    "eleventh",
    "twelfth",
    "thirteenth",
    "fourteenth",
    "fifteenth",
    "sixteenth",
    "seventeenth",
    "eighteenth",
    "nineteenth",
];

const ORDINAL_TENS: [&str; 10] = [
    "",
    "",
    "twentieth",
    "thirtieth",
    "fortieth",
    "fiftieth",
    "sixtieth",
    "seventieth",
    "eightieth",
    "ninetieth",
];

fn ordinal_suffix(number: u32) -> &'static str {
    let mod100 = number % 100;
    if (11..=13).contains(&mod100) {
        return "th";
    }
    match number % 10 {
        1 => "st",
        2 => "nd",
        3 => "rd",
        _ => "th",
    }
}

fn cardinal_under_hundred(number: usize) -> String {
    if number < 20 {
        CARDINAL_ONES[number].to_owned()
    } else if number.is_multiple_of(10) {
        CARDINAL_TENS[number / 10].to_owned()
    } else {
        format!(
            "{}-{}",
            CARDINAL_TENS[number / 10],
            CARDINAL_ONES[number % 10]
        )
    }
}

fn ordinal_under_hundred(number: usize) -> String {
    if number < 20 {
        ORDINAL_ONES[number].to_owned()
    } else if number.is_multiple_of(10) {
        ORDINAL_TENS[number / 10].to_owned()
    } else {
        format!(
            "{}-{}",
            CARDINAL_TENS[number / 10],
            ORDINAL_ONES[number % 10]
        )
    }
}

fn cardinal_under_thousand(number: usize) -> String {
    let hundreds = number / 100;
    let rem = number % 100;
    if hundreds == 0 {
        cardinal_under_hundred(rem)
    } else if rem == 0 {
        format!("{} hundred", CARDINAL_ONES[hundreds])
    } else {
        format!(
            "{} hundred {}",
            CARDINAL_ONES[hundreds],
            cardinal_under_hundred(rem)
        )
    }
}

fn ordinal_under_thousand(number: usize) -> String {
    let hundreds = number / 100;
    let rem = number % 100;
    if hundreds == 0 {
        ordinal_under_hundred(rem)
    } else if rem == 0 {
        format!("{} hundredth", CARDINAL_ONES[hundreds])
    } else {
        format!(
            "{} hundred {}",
            CARDINAL_ONES[hundreds],
            ordinal_under_hundred(rem)
        )
    }
}

fn format_english_words(number: u32, ordinal: bool) -> String {
    if number == 0 {
        return if ordinal {
            "zeroth".to_owned()
        } else {
            "zero".to_owned()
        };
    }
    let groups = [
        ((number / 1_000_000_000) as usize, "billion"),
        (((number / 1_000_000) % 1_000) as usize, "million"),
        (((number / 1_000) % 1_000) as usize, "thousand"),
        ((number % 1_000) as usize, ""),
    ];
    let active: Vec<(usize, &str)> = groups.into_iter().filter(|(chunk, _)| *chunk > 0).collect();
    let last_index = active.len().saturating_sub(1);
    let mut parts = Vec::with_capacity(active.len());
    for (index, (chunk, scale)) in active.into_iter().enumerate() {
        let is_last = index == last_index;
        let part = if is_last && ordinal {
            if scale.is_empty() {
                ordinal_under_thousand(chunk)
            } else {
                format!("{} {scale}th", cardinal_under_thousand(chunk))
            }
        } else if scale.is_empty() {
            cardinal_under_thousand(chunk)
        } else {
            format!("{} {scale}", cardinal_under_thousand(chunk))
        };
        parts.push(part);
    }
    parts.join(" ")
}

pub fn format_ooxml_number(mut number: u32, format: Option<&str>) -> Result<String, DocsightError> {
    let format = format.unwrap_or("decimal");
    let mut text = match format {
        "none" => return Ok(String::new()),
        "decimal" => return Ok(number.to_string()),
        "decimalZero" => return Ok(format!("{number:02}")),
        "hex" => return Ok(format!("{number:X}")),
        "ordinal" => return Ok(format!("{number}{}", ordinal_suffix(number))),
        "cardinalText" => return Ok(format_english_words(number, false)),
        "ordinalText" => return Ok(format_english_words(number, true)),
        "upperRoman" | "lowerRoman" if (1..=3999).contains(&number) => {
            let mut text = String::new();
            for (value, label) in [
                (1000, "M"),
                (900, "CM"),
                (500, "D"),
                (400, "CD"),
                (100, "C"),
                (90, "XC"),
                (50, "L"),
                (40, "XL"),
                (10, "X"),
                (9, "IX"),
                (5, "V"),
                (4, "IV"),
                (1, "I"),
            ] {
                while number >= value {
                    text.push_str(label);
                    number -= value;
                }
            }
            text
        }
        "upperLetter" | "lowerLetter" if number > 0 => {
            let index = number - 1;
            let count = index / 26 + 1;
            if count > 1024 {
                return Err(DocsightError::ResourceLimit {
                    resource: "number label characters".to_owned(),
                    limit: 1024,
                });
            }
            let letter = char::from_u32(u32::from(b'A') + index % 26).ok_or_else(|| {
                DocsightError::MalformedDocument {
                    message: "numbering produced an invalid letter".to_owned(),
                }
            })?;
            std::iter::repeat_n(
                letter,
                usize::try_from(count).map_err(|_| DocsightError::ResourceLimit {
                    resource: "number label characters".to_owned(),
                    limit: 1024,
                })?,
            )
            .collect()
        }
        "chicago" if number > 0 => {
            let index = number - 1;
            let count = index / 4 + 1;
            if count > 1024 {
                return Err(DocsightError::ResourceLimit {
                    resource: "number label characters".to_owned(),
                    limit: 1024,
                });
            }
            let symbol = ['*', '\u{2020}', '\u{2021}', '\u{00A7}'][(index % 4) as usize];
            return Ok(std::iter::repeat_n(
                symbol,
                usize::try_from(count).map_err(|_| DocsightError::ResourceLimit {
                    resource: "number label characters".to_owned(),
                    limit: 1024,
                })?,
            )
            .collect());
        }
        "decimalEnclosedCircle" if number <= 50 => {
            let code = match number {
                0 => 0x24EA,
                1..=20 => 0x2460 + (number - 1),
                21..=35 => 0x3251 + (number - 21),
                _ => 0x32B1 + (number - 36),
            };
            let ch = char::from_u32(code).ok_or_else(|| DocsightError::MalformedDocument {
                message: "numbering produced an invalid circled digit".to_owned(),
            })?;
            return Ok(ch.to_string());
        }
        "decimalEnclosedParen" if (1..=20).contains(&number) => {
            let ch = char::from_u32(0x2474 + (number - 1)).ok_or_else(|| {
                DocsightError::MalformedDocument {
                    message: "numbering produced an invalid parenthesized digit".to_owned(),
                }
            })?;
            return Ok(ch.to_string());
        }
        "decimalEnclosedFullstop" if (1..=20).contains(&number) => {
            let ch = char::from_u32(0x2488 + (number - 1)).ok_or_else(|| {
                DocsightError::MalformedDocument {
                    message: "numbering produced an invalid dotted digit".to_owned(),
                }
            })?;
            return Ok(ch.to_string());
        }
        _ => {
            return Err(DocsightError::UnsupportedFeature {
                feature: format!("OOXML numbering format {format} for value {number}"),
            });
        }
    };
    if format.starts_with("lower") {
        text.make_ascii_lowercase();
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_and_list_formats_share_exact_labels() -> Result<(), DocsightError> {
        assert_eq!(format_ooxml_number(29, Some("upperLetter"))?, "CC");
        assert_eq!(format_ooxml_number(1649, Some("lowerRoman"))?, "mdcxlix");
        assert_eq!(format_ooxml_number(0, Some("decimalZero"))?, "00");
        assert_eq!(format_ooxml_number(1, Some("none"))?, "");
        assert_eq!(format_ooxml_number(1, Some("ordinal"))?, "1st");
        assert_eq!(format_ooxml_number(2, Some("ordinal"))?, "2nd");
        assert_eq!(format_ooxml_number(3, Some("ordinal"))?, "3rd");
        assert_eq!(format_ooxml_number(11, Some("ordinal"))?, "11th");
        assert_eq!(format_ooxml_number(12, Some("ordinal"))?, "12th");
        assert_eq!(format_ooxml_number(13, Some("ordinal"))?, "13th");
        assert_eq!(format_ooxml_number(21, Some("ordinal"))?, "21st");
        assert_eq!(format_ooxml_number(0, Some("cardinalText"))?, "zero");
        assert_eq!(format_ooxml_number(21, Some("cardinalText"))?, "twenty-one");
        assert_eq!(
            format_ooxml_number(1234, Some("cardinalText"))?,
            "one thousand two hundred thirty-four"
        );
        assert_eq!(format_ooxml_number(0, Some("ordinalText"))?, "zeroth");
        assert_eq!(format_ooxml_number(1, Some("ordinalText"))?, "first");
        assert_eq!(format_ooxml_number(12, Some("ordinalText"))?, "twelfth");
        assert_eq!(format_ooxml_number(20, Some("ordinalText"))?, "twentieth");
        assert_eq!(
            format_ooxml_number(21, Some("ordinalText"))?,
            "twenty-first"
        );
        assert_eq!(
            format_ooxml_number(100, Some("ordinalText"))?,
            "one hundredth"
        );
        assert_eq!(
            format_ooxml_number(101, Some("ordinalText"))?,
            "one hundred first"
        );
        assert_eq!(
            format_ooxml_number(1000, Some("ordinalText"))?,
            "one thousandth"
        );
        assert_eq!(format_ooxml_number(255, Some("hex"))?, "FF");
        assert_eq!(format_ooxml_number(1, Some("chicago"))?, "*");
        assert_eq!(format_ooxml_number(2, Some("chicago"))?, "\u{2020}");
        assert_eq!(format_ooxml_number(5, Some("chicago"))?, "**");
        assert_eq!(
            format_ooxml_number(0, Some("decimalEnclosedCircle"))?,
            "\u{24EA}"
        );
        assert_eq!(
            format_ooxml_number(1, Some("decimalEnclosedCircle"))?,
            "\u{2460}"
        );
        assert_eq!(
            format_ooxml_number(21, Some("decimalEnclosedCircle"))?,
            "\u{3251}"
        );
        assert_eq!(
            format_ooxml_number(50, Some("decimalEnclosedCircle"))?,
            "\u{32BF}"
        );
        assert_eq!(
            format_ooxml_number(1, Some("decimalEnclosedParen"))?,
            "\u{2474}"
        );
        assert_eq!(
            format_ooxml_number(20, Some("decimalEnclosedParen"))?,
            "\u{2487}"
        );
        assert_eq!(
            format_ooxml_number(1, Some("decimalEnclosedFullstop"))?,
            "\u{2488}"
        );
        assert_eq!(
            format_ooxml_number(20, Some("decimalEnclosedFullstop"))?,
            "\u{249B}"
        );
        assert!(format_ooxml_number(0, Some("upperRoman")).is_err());
        assert!(format_ooxml_number(0, Some("chicago")).is_err());
        assert!(format_ooxml_number(51, Some("decimalEnclosedCircle")).is_err());
        assert!(format_ooxml_number(0, Some("decimalEnclosedParen")).is_err());
        assert!(format_ooxml_number(21, Some("decimalEnclosedParen")).is_err());
        assert!(format_ooxml_number(0, Some("decimalEnclosedFullstop")).is_err());
        assert!(format_ooxml_number(21, Some("decimalEnclosedFullstop")).is_err());
        assert!(format_ooxml_number(1, Some("unsupported")).is_err());
        assert!(format_ooxml_number(u32::MAX, Some("upperLetter")).is_err());
        assert!(format_ooxml_number(u32::MAX, Some("chicago")).is_err());
        Ok(())
    }
}
