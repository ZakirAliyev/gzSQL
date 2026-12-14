//! Turns SQL text into tokens: `id >= 5` becomes Word("id"), GtEq, Number("5").

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// A keyword or a plain name. The parser decides which from its position.
    Word(String),
    /// A name in double quotes; never a keyword, and keeps its case.
    QuotedName(String),
    Number(String),
    String(String),
    /// `$1`
    Parameter(usize),
    LParen,
    RParen,
    Comma,
    Dot,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    /// `||`
    Join,
    /// `::`
    Cast,
    /// `->`
    Arrow,
    /// `->>`
    TextArrow,
    Semicolon,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

/// Also tells at which character each token begins.
pub fn tokenize(sql: &str) -> Result<(Vec<Token>, Vec<usize>)> {
    let chars: Vec<char> = sql.chars().collect();
    let mut tokens = Vec::new();
    let mut starts = Vec::new();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();

        // (token, how many characters it takes)
        let (token, len) = match (c, next) {
            (c, _) if c.is_whitespace() => {
                i += 1;
                continue;
            }
            ('-', Some('-')) => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            ('-', Some('>')) if chars.get(i + 2) == Some(&'>') => (Token::TextArrow, 3),
            ('-', Some('>')) => (Token::Arrow, 2),
            ('|', Some('|')) => (Token::Join, 2),
            (':', Some(':')) => (Token::Cast, 2),
            ('%', _) => (Token::Percent, 1),
            ('<', Some('=')) => (Token::LtEq, 2),
            ('<', Some('>')) | ('!', Some('=')) => (Token::NotEq, 2),
            ('>', Some('=')) => (Token::GtEq, 2),
            ('<', _) => (Token::Lt, 1),
            ('>', _) => (Token::Gt, 1),
            ('=', _) => (Token::Eq, 1),
            ('(', _) => (Token::LParen, 1),
            (')', _) => (Token::RParen, 1),
            (',', _) => (Token::Comma, 1),
            ('.', _) => (Token::Dot, 1),
            ('*', _) => (Token::Star, 1),
            ('+', _) => (Token::Plus, 1),
            ('-', _) => (Token::Minus, 1),
            ('/', _) => (Token::Slash, 1),
            (';', _) => (Token::Semicolon, 1),
            ('\'', _) => {
                let (text, len) = read_quoted(&chars[i..])?;
                (Token::String(text), len)
            }
            ('"', _) => {
                let (text, len) = read_quoted(&chars[i..])?;
                if text.is_empty() {
                    return Err(Error::Syntax("a quoted name cannot be empty".into()));
                }
                (Token::QuotedName(text), len)
            }
            (c, _) if c.is_ascii_digit() => {
                let len = number_len(&chars[i..]);
                // Reject `12abc` instead of reading it as two tokens.
                if chars.get(i + len).is_some_and(|c| is_word_char(*c)) {
                    return Err(Error::Syntax("a name cannot start with a digit".into()));
                }
                (Token::Number(chars[i..i + len].iter().collect()), len)
            }
            ('$', Some(d)) if d.is_ascii_digit() => {
                let digits = chars[i + 1..].iter().take_while(|c| c.is_ascii_digit());
                let digits: String = digits.collect();
                // The network protocol counts parameters in 16 bits.
                match digits.parse::<u16>() {
                    Ok(n) if n > 0 => (Token::Parameter(n.into()), 1 + digits.len()),
                    _ => return Err(Error::Syntax(format!("bad parameter ${digits}"))),
                }
            }
            (c, _) if c.is_alphabetic() || c == '_' => {
                let len = chars[i..].iter().take_while(|c| is_word_char(**c)).count();
                (Token::Word(chars[i..i + len].iter().collect()), len)
            }
            (c, _) => return Err(Error::Syntax(format!("unexpected character '{c}'"))),
        };
        tokens.push(token);
        starts.push(i);
        i += len;
    }
    Ok((tokens, starts))
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Reads quoted text whose first character is the quote. A doubled quote
/// inside stands for one quote: 'it''s' is it's.
fn read_quoted(chars: &[char]) -> Result<(String, usize)> {
    let quote = chars[0];
    let mut text = String::new();
    let mut i = 1;
    while i < chars.len() {
        if chars[i] != quote {
            text.push(chars[i]);
            i += 1;
        } else if chars.get(i + 1) == Some(&quote) {
            text.push(quote);
            i += 2;
        } else {
            return Ok((text, i + 1));
        }
    }
    Err(Error::Syntax(format!("missing closing {quote}")))
}

/// Length of a number such as 12, 1.5 or 2e-3.
fn number_len(chars: &[char]) -> usize {
    let digits = |from: usize| {
        let rest = chars.get(from..).unwrap_or(&[]);
        rest.iter().take_while(|c| c.is_ascii_digit()).count()
    };
    let mut len = digits(0);
    if chars.get(len) == Some(&'.') && digits(len + 1) > 0 {
        len += 1 + digits(len + 1);
    }
    if matches!(chars.get(len), Some('e' | 'E')) {
        let sign = usize::from(matches!(chars.get(len + 1), Some('+' | '-')));
        let exponent = digits(len + 1 + sign);
        if exponent > 0 {
            len += 1 + sign + exponent;
        }
    }
    len
}

/// Splits input into finished statements and the unfinished rest. Semicolons
/// inside quotes and comments do not end a statement.
pub fn split_statements(input: &str) -> (Vec<&str>, &str) {
    let mut statements = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut in_comment = false;
    let mut chars = input.char_indices().peekable();

    while let Some((i, c)) = chars.next() {
        if in_comment {
            in_comment = c != '\n';
        } else if let Some(q) = quote {
            // A doubled quote closes and reopens at once, which is harmless.
            if c == q {
                quote = None;
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c == '-' && chars.peek().is_some_and(|(_, n)| *n == '-') {
            in_comment = true;
        } else if c == ';' {
            statements.push(&input[start..=i]);
            start = i + 1;
        }
    }
    (statements, &input[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_numbers_strings_and_operators() {
        let (tokens, starts) = tokenize("a>=1.5e-2 <> 'it''s' -- note\n, \"Ad\"").unwrap();
        assert_eq!(starts, vec![0, 1, 3, 10, 13, 29, 31]);
        assert_eq!(
            tokens,
            vec![
                Token::Word("a".into()),
                Token::GtEq,
                Token::Number("1.5e-2".into()),
                Token::NotEq,
                Token::String("it's".into()),
                Token::Comma,
                Token::QuotedName("Ad".into()),
            ]
        );
    }

    #[test]
    fn rejects_bad_text() {
        for sql in ["'open", "12abc", "a # b", "\"\"", "$0", "$99999", "$a"] {
            assert!(tokenize(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn splits_only_on_real_semicolons() {
        let (done, rest) = split_statements("a 'x;''y'; -- c;\nb; c");
        assert_eq!(done, vec!["a 'x;''y';", " -- c;\nb;"]);
        assert_eq!(rest, " c");
    }
}
