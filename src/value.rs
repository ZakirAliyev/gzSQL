//! The types of columns, and the values in them.

use std::{cmp::Ordering, fmt};

use crate::datetime::{self, midnight};
use crate::decimal::{Decimal, MAX_DIGITS};
use crate::error::{Error, Result};
use crate::json::Json;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Int,
    Float,
    Text,
    Bool,
    Decimal,
    Date,
    Timestamp,
    Blob,
    Json,
}

impl DataType {
    /// The type that a word in a statement means.
    pub fn parse(word: &str) -> Option<DataType> {
        Some(match word.to_lowercase().as_str() {
            "int" | "integer" | "bigint" => DataType::Int,
            "float" => DataType::Float,
            "text" => DataType::Text,
            "bool" | "boolean" => DataType::Bool,
            "decimal" | "numeric" => DataType::Decimal,
            "date" => DataType::Date,
            "timestamp" => DataType::Timestamp,
            "blob" | "bytea" => DataType::Blob,
            "json" | "jsonb" => DataType::Json,
            _ => return None,
        })
    }

    pub fn is_number(self) -> bool {
        matches!(self, DataType::Int | DataType::Float | DataType::Decimal)
    }

    pub fn is_time(self) -> bool {
        matches!(self, DataType::Date | DataType::Timestamp)
    }

    /// There is no other way to write a value of such a type than in quotes.
    pub fn is_quoted(self) -> bool {
        matches!(
            self,
            DataType::Date | DataType::Timestamp | DataType::Blob | DataType::Json
        )
    }

    /// Whether values of the two types can be compared.
    pub fn comparable(self, other: DataType) -> bool {
        self == other
            || (self.is_number() && other.is_number())
            || (self.is_time() && other.is_time())
    }

    /// Whether every value of this type can be one of type `to`.
    pub fn widens_to(self, to: DataType) -> bool {
        use DataType::{Date, Decimal, Float, Int, Timestamp};
        self == to
            || matches!(
                (self, to),
                (Int, Decimal | Float) | (Decimal, Float) | (Date, Timestamp)
            )
    }

    /// Whether a column of type `to` accepts this type without CAST.
    pub fn fits_into(self, to: DataType) -> bool {
        self.widens_to(to)
            || (self == DataType::Float && to == DataType::Decimal)
            || (self == DataType::Timestamp && to == DataType::Date)
            || (self == DataType::Text && to.is_quoted())
    }

    /// Whether CAST can turn this type into `to`.
    pub fn casts_to(self, to: DataType) -> bool {
        use DataType::{Blob, Bool, Int, Json, Text};
        self == to
            || self == Text
            || to == Text
            || (self.is_number() && to.is_number())
            || (self.is_time() && to.is_time())
            || matches!((self, to), (Bool, Int | Json) | (Int, Bool))
            || (self == Json && to != Blob)
            || (self.is_number() && to == Json)
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DataType::Int => "INT",
            DataType::Float => "FLOAT",
            DataType::Text => "TEXT",
            DataType::Bool => "BOOL",
            DataType::Decimal => "DECIMAL",
            DataType::Date => "DATE",
            DataType::Timestamp => "TIMESTAMP",
            DataType::Blob => "BLOB",
            DataType::Json => "JSON",
        })
    }
}

/// The type that can hold both: FLOAT over DECIMAL over INT, and TIMESTAMP over
/// DATE. Otherwise the first that is known.
pub fn common_type(a: Option<DataType>, b: Option<DataType>) -> Option<DataType> {
    match (a, b) {
        (Some(x), Some(y)) if x.widens_to(y) => b,
        _ => a.or(b),
    }
}

/// DECIMAL(10, 2) has up to 10 digits, 2 of them after the point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecimalSize {
    pub precision: u8,
    pub scale: u8,
}

impl DecimalSize {
    pub fn new(precision: i64, scale: i64) -> Option<DecimalSize> {
        let precision = u8::try_from(precision).ok()?;
        let scale = u8::try_from(scale).ok()?;
        let valid = (1..=MAX_DIGITS).contains(&precision) && scale <= precision;
        valid.then_some(DecimalSize { precision, scale })
    }

    fn apply(self, n: Decimal) -> Option<Decimal> {
        let n = n.rescale(self.scale)?;
        let limit = 10_u128.pow(self.precision.into());
        (n.units().unsigned_abs() < limit).then_some(n)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Bool(bool),
    Decimal(Decimal),
    /// Days since 1970-01-01.
    Date(i32),
    /// Microseconds since 1970-01-01, in UTC.
    Timestamp(i64),
    Blob(Vec<u8>),
    /// In the normal form of `json`.
    Json(String),
}

impl Value {
    /// `None` for NULL, which fits a column of any type.
    pub fn data_type(&self) -> Option<DataType> {
        Some(match self {
            Value::Null => return None,
            Value::Int(_) => DataType::Int,
            Value::Float(_) => DataType::Float,
            Value::Text(_) => DataType::Text,
            Value::Bool(_) => DataType::Bool,
            Value::Decimal(_) => DataType::Decimal,
            Value::Date(_) => DataType::Date,
            Value::Timestamp(_) => DataType::Timestamp,
            Value::Blob(_) => DataType::Blob,
            Value::Json(_) => DataType::Json,
        })
    }

    /// `None` when either side is NULL: in SQL that comparison is unknown.
    pub fn compare(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Text(a), Value::Text(b)) => Some(a.cmp(b)),
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::Date(a), Value::Date(b)) => Some(a.cmp(b)),
            (Value::Timestamp(a), Value::Timestamp(b)) => Some(a.cmp(b)),
            (Value::Date(a), Value::Timestamp(b)) => Some(midnight(*a).cmp(b)),
            (Value::Timestamp(a), Value::Date(b)) => Some(a.cmp(&midnight(*b))),
            (Value::Blob(a), Value::Blob(b)) => Some(a.cmp(b)),
            (Value::Json(a), Value::Json(b)) => Some(a.cmp(b)),
            (Value::Float(_), _) | (_, Value::Float(_)) => {
                self.as_float()?.partial_cmp(&other.as_float()?)
            }
            _ => Some(self.as_decimal()?.compare(other.as_decimal()?)),
        }
    }

    pub fn as_float(&self) -> Option<f64> {
        match self {
            Value::Int(n) => Some(*n as f64),
            Value::Float(n) => Some(*n),
            Value::Decimal(n) => Some(n.to_float()),
            _ => None,
        }
    }

    /// For the types that a DECIMAL can hold exactly.
    pub fn as_decimal(&self) -> Option<Decimal> {
        match self {
            Value::Int(n) => Some(Decimal::from(*n)),
            Value::Decimal(n) => Some(*n),
            _ => None,
        }
    }

    /// A DATE counts as its midnight.
    pub fn as_timestamp(&self) -> Option<i64> {
        match self {
            Value::Date(days) => Some(midnight(*days)),
            Value::Timestamp(micros) => Some(*micros),
            _ => None,
        }
    }

    /// Checks a value that a client has made: what the database keeps must be
    /// possible, and JSON in its normal form.
    pub fn checked(self) -> Option<Value> {
        Some(match self {
            Value::Float(n) => n.is_finite().then_some(Value::Float(n))?,
            Value::Date(days) => Value::Date(datetime::valid_date(days.into())?),
            Value::Timestamp(micros) => Value::Timestamp(datetime::valid_timestamp(micros)?),
            Value::Json(text) => Value::Json(Json::parse(&text)?.to_text()),
            other => other,
        })
    }

    /// Reads text that a person or a client wrote.
    pub fn parse(text: &str, data_type: DataType) -> Option<Value> {
        let trimmed = text.trim();
        Some(match data_type {
            DataType::Text => Value::Text(text.into()),
            DataType::Int => Value::Int(trimmed.parse().ok()?),
            DataType::Float => {
                // The database has no infinity and no NaN.
                let n: f64 = trimmed.parse().ok()?;
                n.is_finite().then_some(Value::Float(n))?
            }
            DataType::Bool => match trimmed.to_lowercase().as_str() {
                "t" | "true" | "1" | "on" | "yes" => Value::Bool(true),
                "f" | "false" | "0" | "off" | "no" => Value::Bool(false),
                _ => return None,
            },
            DataType::Decimal => Value::Decimal(Decimal::parse(trimmed)?),
            DataType::Date => Value::Date(datetime::parse_date(trimmed)?),
            DataType::Timestamp => Value::Timestamp(datetime::parse_timestamp(trimmed)?),
            DataType::Blob => Value::Blob(parse_hex(trimmed.strip_prefix("\\x")?)?),
            DataType::Json => Value::Json(Json::parse(text)?.to_text()),
        })
    }

    /// Turns the value into another type, as CAST does. Numbers are rounded
    /// half away from zero.
    pub fn cast(self, to: DataType, size: Option<DecimalSize>) -> Result<Value> {
        let from = match self.data_type() {
            None => return Ok(Value::Null),
            Some(from) => from,
        };
        if !from.casts_to(to) {
            return Err(Error::Query(format!("{from} cannot become {to}")));
        }
        let out_of_range = |value: &Value| Error::Query(format!("{value} does not fit into {to}"));
        let fit = |value: Value| match (value, size) {
            (Value::Decimal(n), Some(size)) => {
                let fitted = size.apply(n).map(Value::Decimal);
                fitted.ok_or_else(|| {
                    let DecimalSize { precision, scale } = size;
                    Error::Query(format!(
                        "{n} does not fit into DECIMAL({precision}, {scale})"
                    ))
                })
            }
            (value, _) => Ok(value),
        };
        if from == to {
            return fit(self);
        }
        let result = match (&self, to) {
            (Value::Text(text), _) => {
                let value = Value::parse(text, to);
                return fit(value.ok_or_else(|| {
                    let mut shown: String = text.chars().take(50).collect();
                    if shown.len() < text.len() {
                        shown.push_str("...");
                    }
                    Error::Query(format!("'{shown}' is not a valid {to}"))
                })?);
            }
            (_, DataType::Text) => return Ok(Value::Text(self.to_string())),
            (Value::Json(json), _) => {
                // A number may still be rounded, unlike a text with a number.
                let content = match Json::parse(json) {
                    Some(Json::Number(n)) => Value::parse(&n, DataType::Decimal)
                        .or_else(|| Value::parse(&n, DataType::Float))
                        .filter(|_| to.is_number()),
                    other => other.and_then(Json::into_text).map(Value::Text),
                };
                let is_null = json == "null";
                return match content {
                    Some(value) => value.cast(to, size),
                    None if is_null => Ok(Value::Null),
                    None => Err(out_of_range(&self)),
                };
            }
            (Value::Bool(b), DataType::Int) => Some(Value::Int((*b).into())),
            (Value::Int(n), DataType::Bool) => Some(Value::Bool(*n != 0)),
            (_, DataType::Json) => Value::parse(&self.to_string(), to),
            (Value::Date(days), DataType::Timestamp) => Some(Value::Timestamp(midnight(*days))),
            (Value::Timestamp(micros), DataType::Date) => {
                Some(Value::Date(datetime::date_of(*micros)))
            }
            (_, DataType::Float) => self.as_float().map(Value::Float),
            (Value::Decimal(n), DataType::Int) => n.to_int().map(Value::Int),
            (Value::Float(n), DataType::Int) => {
                let n = n.round();
                // The upper limit is 2^63, which is one too many.
                let fits = n >= i64::MIN as f64 && n < i64::MAX as f64;
                fits.then_some(Value::Int(n as i64))
            }
            (Value::Float(n), DataType::Decimal) => Decimal::from_float(*n).map(Value::Decimal),
            (_, DataType::Decimal) => self.as_decimal().map(Value::Decimal),
            _ => None,
        };
        fit(result.ok_or_else(|| out_of_range(&self))?)
    }
}

fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let digit = |b: u8| char::from(b).to_digit(16).map(|d| d as u8);
    let pairs = text.as_bytes().chunks(2);
    pairs
        .map(|pair| match pair {
            [a, b] => Some(digit(*a)? << 4 | digit(*b)?),
            _ => None,
        })
        .collect()
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Int(n) => write!(f, "{n}"),
            // `{:?}` keeps the ".0", so 5.0 does not look like an INT.
            Value::Float(n) => write!(f, "{n:?}"),
            Value::Text(s) | Value::Json(s) => f.write_str(s),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Decimal(n) => write!(f, "{n}"),
            Value::Date(days) => f.write_str(&datetime::show_date(*days)),
            Value::Timestamp(micros) => f.write_str(&datetime::show_timestamp(*micros)),
            Value::Blob(bytes) => {
                f.write_str("\\x")?;
                bytes.iter().try_for_each(|b| write!(f, "{b:02x}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn casts_between_types() {
        use DataType::*;
        let text = |s: &str| Value::Text(s.into());
        for (value, to, wanted) in [
            (text(" 12 "), Int, "12"),
            (text("1e3"), Decimal, "1000"),
            (text("yes"), Bool, "true"),
            (text("2026-12-14 10:00"), Date, "2026-12-14"),
            (text("\\xFF00"), Blob, "\\xff00"),
            (text("[1, 2]"), Json, "[1,2]"),
            (Value::Float(2.5), Int, "3"),
            (Value::Float(-2.5), Int, "-3"),
            (Value::Float(0.1), Decimal, "0.1"),
            (Value::Date(0), Timestamp, "1970-01-01 00:00:00"),
            (Value::Timestamp(-1), Date, "1969-12-31"),
            (Value::Bool(true), Int, "1"),
            (Value::Int(7), Json, "7"),
            (Value::Json("\"2026-12-14\"".into()), Date, "2026-12-14"),
            (Value::Json("2.50".into()), Float, "2.5"),
            (Value::Json("null".into()), Int, "NULL"),
            (Value::Json("25.5".into()), Int, "26"),
            (Value::Json("1e50".into()), Float, "1e50"),
            (Value::Json("\"a\"".into()), Text, "\"a\""),
            (Value::Blob(vec![1, 171]), Text, "\\x01ab"),
        ] {
            let shown = format!("{value:?} to {to}");
            assert_eq!(value.cast(to, None).unwrap().to_string(), wanted, "{shown}");
        }
        for (value, to) in [
            (text("x"), Int),
            (text("nan"), Float),
            (text("2026-02-30"), Date),
            (text("ff"), Blob),
            (text("\\xf"), Blob),
            (text("\\xə"), Blob),
            (Value::Float(9.3e18), Int),
            (Value::Float(1e300), Decimal),
            (Value::Bool(true), Date),
            (Value::Date(0), Int),
            (Value::Json("{}".into()), Int),
            (Value::Json("5".into()), Date),
            (Value::Json("1e50".into()), Int),
        ] {
            let shown = format!("{value:?} to {to}");
            assert!(value.cast(to, None).is_err(), "{shown}");
        }
        let size = DecimalSize::new(4, 2);
        let fit = |n: &str| text(n).cast(Decimal, size).map(|v| v.to_string());
        assert_eq!(fit("12.345").unwrap(), "12.35");
        assert_eq!(fit("-99.99").unwrap(), "-99.99");
        assert!(fit("99.995").is_err());
        assert!(DecimalSize::new(2, 3).is_none() && DecimalSize::new(39, 0).is_none());
    }
}
