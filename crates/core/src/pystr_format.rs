//! Python `str.format(**tokens)` for output name templates, with only string values.
//! Any template Python rejects (unknown key, positional field, bad spec, stray brace...)
//! returns `Err`, and the caller falls back to the default name as Python does.

use crate::pyfmt::py_repr;

pub(crate) struct FormatError;

type Res<T> = Result<T, FormatError>;

/// Formats `template` with the named string `tokens`.
pub(crate) fn format(template: &str, tokens: &[(&str, &str)]) -> Res<String> {
    format_depth(template, tokens, 2)
}

fn format_depth(template: &str, tokens: &[(&str, &str)], depth: u32) -> Res<String> {
    if depth == 0 {
        return Err(FormatError); // "Max string recursion exceeded"
    }
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '{' if chars.get(i + 1) == Some(&'{') => {
                out.push('{');
                i += 2;
            }
            '}' if chars.get(i + 1) == Some(&'}') => {
                out.push('}');
                i += 2;
            }
            '}' => return Err(FormatError), // "Single '}' encountered"
            '{' => {
                // find the matching '}' (nested braces belong to the format spec)
                let mut level = 1;
                let mut j = i + 1;
                while j < chars.len() {
                    match chars[j] {
                        '{' => level += 1,
                        '}' => {
                            level -= 1;
                            if level == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if j >= chars.len() {
                    return Err(FormatError); // "expected '}' before end of string"
                }
                let field: String = chars[i + 1..j].iter().collect();
                out.push_str(&replace_field(&field, tokens, depth)?);
                i = j + 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Ok(out)
}

fn replace_field(field: &str, tokens: &[(&str, &str)], depth: u32) -> Res<String> {
    // field_name runs to the first '!' or ':' outside an [index]
    let mut in_bracket = false;
    let mut end = field.len();
    for (i, c) in field.char_indices() {
        match c {
            '[' => in_bracket = true,
            ']' => in_bracket = false,
            '!' | ':' if !in_bracket => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    let (name, rest) = field.split_at(end);
    let (conversion, spec) = if let Some(r) = rest.strip_prefix('!') {
        let mut it = r.chars();
        let conv = it.next().ok_or(FormatError)?; // "unmatched '{' in format spec" etc.
        let after = it.as_str();
        let spec = if after.is_empty() {
            ""
        } else {
            after.strip_prefix(':').ok_or(FormatError)? // "expected ':' after conversion specifier"
        };
        (Some(conv), spec)
    } else {
        (None, rest.strip_prefix(':').unwrap_or(""))
    };

    let value = lookup(name, tokens)?;
    let value = match conversion {
        None | Some('s') => value,
        Some('r') => py_repr(&value),
        Some('a') => py_repr(&value).chars().map(ascii_escape).collect(),
        Some(_) => return Err(FormatError), // "Unknown conversion specifier"
    };
    let spec = if spec.contains(['{', '}']) {
        format_depth(spec, tokens, depth - 1)?
    } else {
        spec.to_string()
    };
    apply_spec(&value, &spec)
}

fn ascii_escape(c: char) -> String {
    match c as u32 {
        0..=0x7f => c.to_string(),
        n @ 0x80..=0xff => format!("\\x{n:02x}"),
        n @ 0x100..=0xffff => format!("\\u{n:04x}"),
        n => format!("\\U{n:08x}"),
    }
}

fn lookup(name: &str, tokens: &[(&str, &str)]) -> Res<String> {
    let key_end = name.find(['.', '[']).unwrap_or(name.len());
    let (key, mut accessors) = name.split_at(key_end);
    // empty or numeric names are positional arguments, and there are none
    if key.is_empty() || key.bytes().all(|b| b.is_ascii_digit()) {
        return Err(FormatError);
    }
    let mut value: String = tokens
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
        .ok_or(FormatError)?;
    while !accessors.is_empty() {
        // Only `[n]` indexing makes sense on a string; attribute access is unsupported.
        let inner = accessors.strip_prefix('[').ok_or(FormatError)?;
        let close = inner.find(']').ok_or(FormatError)?;
        let idx: usize = inner[..close].parse().map_err(|_| FormatError)?;
        if !inner[..close].bytes().all(|b| b.is_ascii_digit()) {
            return Err(FormatError);
        }
        value = value.chars().nth(idx).ok_or(FormatError)?.to_string();
        accessors = &inner[close + 1..];
    }
    Ok(value)
}

/// Python's standard format spec applied to a str:
/// `[[fill]align][sign][z][#][0][width][grouping][.precision][type]`.
fn apply_spec(value: &str, spec: &str) -> Res<String> {
    if spec.is_empty() {
        return Ok(value.to_string());
    }
    let chars: Vec<char> = spec.chars().collect();
    let mut i = 0;
    let is_align = |c: char| matches!(c, '<' | '>' | '^' | '=');
    let (mut fill, mut align) = (' ', None);
    if chars.len() >= 2 && is_align(chars[1]) {
        fill = chars[0];
        align = Some(chars[1]);
        i = 2;
    } else if is_align(chars[0]) {
        align = Some(chars[0]);
        i = 1;
    }
    if matches!(chars.get(i), Some('+' | '-' | ' ')) {
        return Err(FormatError); // "Sign not allowed in string format specifier"
    }
    if matches!(chars.get(i), Some('z' | '#')) {
        return Err(FormatError);
    }
    if chars.get(i) == Some(&'0') {
        if align.is_none() {
            fill = '0';
        }
        i += 1;
    }
    let digits = |from: usize| {
        chars[from..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count()
    };
    let n = digits(i);
    let width: usize = if n > 0 {
        chars[i..i + n]
            .iter()
            .collect::<String>()
            .parse()
            .map_err(|_| FormatError)?
    } else {
        0
    };
    i += n;
    if matches!(chars.get(i), Some(',' | '_')) {
        return Err(FormatError); // "Cannot specify ',' with 's'."
    }
    let mut precision = None;
    if chars.get(i) == Some(&'.') {
        i += 1;
        let n = digits(i);
        if n == 0 {
            return Err(FormatError); // "Format specifier missing precision"
        }
        precision = Some(
            chars[i..i + n]
                .iter()
                .collect::<String>()
                .parse::<usize>()
                .map_err(|_| FormatError)?,
        );
        i += n;
    }
    match chars.get(i) {
        None => {}
        Some('s') if i + 1 == chars.len() => {}
        _ => return Err(FormatError), // unknown format code / invalid specifier
    }
    if align == Some('=') {
        return Err(FormatError); // "'=' alignment not allowed in string format specifier"
    }

    let mut s: String = match precision {
        Some(p) => value.chars().take(p).collect(),
        None => value.to_string(),
    };
    let len = s.chars().count();
    if width > len {
        let pad = width - len;
        let (left, right) = match align.unwrap_or('<') {
            '>' => (pad, 0),
            '^' => (pad / 2, pad - pad / 2),
            _ => (0, pad),
        };
        let fill_str = |n: usize| std::iter::repeat_n(fill, n).collect::<String>();
        s = format!("{}{s}{}", fill_str(left), fill_str(right));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(t: &str) -> Option<String> {
        format(t, &[("name", "clip"), ("res", "1080p")]).ok()
    }

    #[test]
    fn matches_python_str_format() {
        // Expected values from CPython 3.12 `t.format(name='clip', res='1080p')`.
        assert_eq!(f("{name}_{res}").as_deref(), Some("clip_1080p"));
        assert_eq!(f("{name}{{literal}}").as_deref(), Some("clip{literal}"));
        assert_eq!(f("{name:>8}").as_deref(), Some("    clip"));
        assert_eq!(f("{name:.2}").as_deref(), Some("cl"));
        assert_eq!(f("{name!r}").as_deref(), Some("'clip'"));
        assert_eq!(f("{name:x<6.1}").as_deref(), Some("cxxxxx"));
        assert_eq!(f("{name[0]}").as_deref(), Some("c"));
        assert_eq!(f("{name!s:^7}").as_deref(), Some(" clip  "));
        assert_eq!(f("{name:s}").as_deref(), Some("clip"));
        assert_eq!(f("{name:5s}").as_deref(), Some("clip "));
        assert_eq!(f("{name:05}").as_deref(), Some("clip0"));
        assert_eq!(f("{name!r:}").as_deref(), Some("'clip'"));
        for bad in [
            "{",
            "}",
            "{0}",
            "{}",
            "{nope}",
            "{name:{res}}",
            "{name:+}",
            "{name:=5}",
            "{name:,}",
            "{name:z}",
            "{name:#}",
            "{name:.}",
            "{name!x}",
            "{name!}",
            "{name:{{}}",
            "{ name}",
            "{name }",
            "{name:{name}}",
            "{name[9]}",
            "{name.upper}",
        ] {
            assert_eq!(f(bad), None, "{bad}");
        }
    }
}
