//! The functions that work on one row, such as UPPER and ROUND. (COUNT and
//! the others that work on many rows are in `group`.)

use crate::datetime::{self, Part, Unit};
use crate::decimal::Decimal;
use crate::error::{Error, Result};
use crate::json::Json;
use crate::value::{DataType, Value, common_type};

/// Longer results of LPAD and RPAD are refused.
const MAX_PADDING: i64 = 10_000_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Function {
    Length,
    Upper,
    Lower,
    Trim,
    TrimLeft,
    TrimRight,
    Substr,
    Left,
    Right,
    Replace,
    Position,
    PadLeft,
    PadRight,
    /// CONCAT leaves out NULLs.
    Concat,
    /// `a || b` is NULL if one of them is.
    Join,
    Abs,
    Round,
    Floor,
    Ceil,
    Sqrt,
    Power,
    Coalesce,
    NullIf,
    Greatest,
    Least,
    DateTrunc,
    DateAdd,
    DateDiff,
    Extract(Part),
    JsonType,
    JsonLength,
}

/// What a parameter accepts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Text,
    TextOrBlob,
    Int,
    Number,
    Time,
    Json,
    Any,
    /// Any type, but the same for all parameters of this kind.
    Same,
}

impl Kind {
    pub fn accepts(self, data_type: DataType) -> bool {
        match self {
            Kind::Text => data_type == DataType::Text,
            Kind::TextOrBlob => matches!(data_type, DataType::Text | DataType::Blob),
            Kind::Int => data_type == DataType::Int,
            Kind::Number => data_type.is_number(),
            Kind::Time => data_type.is_time(),
            Kind::Json => data_type == DataType::Json,
            Kind::Any | Kind::Same => true,
        }
    }

    /// The type for a value that has none yet.
    pub fn usual_type(self) -> Option<DataType> {
        Some(match self {
            Kind::Text | Kind::TextOrBlob | Kind::Any => DataType::Text,
            Kind::Int => DataType::Int,
            Kind::Number => DataType::Float,
            Kind::Time => DataType::Timestamp,
            Kind::Json => DataType::Json,
            Kind::Same => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Text => "TEXT",
            Kind::TextOrBlob => "TEXT or BLOB",
            Kind::Int => "INT",
            Kind::Number => "a number",
            Kind::Time => "DATE or TIMESTAMP",
            Kind::Json => "JSON",
            Kind::Any | Kind::Same => "any type",
        }
    }
}

impl Function {
    /// Also gives functions their usual second names.
    pub fn parse(name: &str) -> Option<Function> {
        Some(match name.to_lowercase().as_str() {
            "length" => Function::Length,
            "upper" => Function::Upper,
            "lower" => Function::Lower,
            "trim" => Function::Trim,
            "ltrim" => Function::TrimLeft,
            "rtrim" => Function::TrimRight,
            "substr" | "substring" => Function::Substr,
            "left" => Function::Left,
            "right" => Function::Right,
            "replace" => Function::Replace,
            "strpos" => Function::Position,
            "lpad" => Function::PadLeft,
            "rpad" => Function::PadRight,
            "concat" => Function::Concat,
            "abs" => Function::Abs,
            "round" => Function::Round,
            "floor" => Function::Floor,
            "ceil" | "ceiling" => Function::Ceil,
            "sqrt" => Function::Sqrt,
            "power" => Function::Power,
            "coalesce" => Function::Coalesce,
            "nullif" => Function::NullIf,
            "greatest" => Function::Greatest,
            "least" => Function::Least,
            "date_trunc" => Function::DateTrunc,
            "date_add" => Function::DateAdd,
            "date_diff" => Function::DateDiff,
            "json_typeof" => Function::JsonType,
            "json_array_length" => Function::JsonLength,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Function::Length => "length",
            Function::Upper => "upper",
            Function::Lower => "lower",
            Function::Trim => "trim",
            Function::TrimLeft => "ltrim",
            Function::TrimRight => "rtrim",
            Function::Substr => "substr",
            Function::Left => "left",
            Function::Right => "right",
            Function::Replace => "replace",
            Function::Position => "strpos",
            Function::PadLeft => "lpad",
            Function::PadRight => "rpad",
            Function::Concat => "concat",
            Function::Join => "||",
            Function::Abs => "abs",
            Function::Round => "round",
            Function::Floor => "floor",
            Function::Ceil => "ceil",
            Function::Sqrt => "sqrt",
            Function::Power => "power",
            Function::Coalesce => "coalesce",
            Function::NullIf => "nullif",
            Function::Greatest => "greatest",
            Function::Least => "least",
            Function::DateTrunc => "date_trunc",
            Function::DateAdd => "date_add",
            Function::DateDiff => "date_diff",
            Function::Extract(_) => "extract",
            Function::JsonType => "json_typeof",
            Function::JsonLength => "json_array_length",
        }
    }

    /// The parameters, and how many of them must be given. The last one may
    /// repeat in functions that take any number.
    fn parameters(self) -> (&'static [Kind], usize) {
        match self {
            Function::Length => (&[Kind::TextOrBlob], 1),
            Function::Upper | Function::Lower => (&[Kind::Text], 1),
            Function::Trim | Function::TrimLeft | Function::TrimRight => {
                (&[Kind::Text, Kind::Text], 1)
            }
            Function::Substr => (&[Kind::Text, Kind::Int, Kind::Int], 2),
            Function::Left | Function::Right => (&[Kind::Text, Kind::Int], 2),
            Function::Replace => (&[Kind::Text, Kind::Text, Kind::Text], 3),
            Function::Position => (&[Kind::Text, Kind::Text], 2),
            Function::PadLeft | Function::PadRight => (&[Kind::Text, Kind::Int, Kind::Text], 2),
            Function::Concat | Function::Join => (&[Kind::Any], 1),
            Function::Abs | Function::Floor | Function::Ceil | Function::Sqrt => {
                (&[Kind::Number], 1)
            }
            Function::Round => (&[Kind::Number, Kind::Int], 1),
            Function::Power => (&[Kind::Number, Kind::Number], 2),
            Function::Coalesce | Function::Greatest | Function::Least => (&[Kind::Same], 1),
            Function::NullIf => (&[Kind::Same, Kind::Same], 2),
            Function::DateTrunc => (&[Kind::Text, Kind::Time], 2),
            Function::DateAdd => (&[Kind::Text, Kind::Int, Kind::Time], 3),
            Function::DateDiff => (&[Kind::Text, Kind::Time, Kind::Time], 3),
            Function::Extract(_) => (&[Kind::Time], 1),
            Function::JsonType | Function::JsonLength => (&[Kind::Json], 1),
        }
    }

    /// What each of `count` parameters accepts, or an error if there are too
    /// many or too few.
    pub fn kinds(self, count: usize) -> Result<Vec<Kind>> {
        let (kinds, required) = self.parameters();
        let repeats = matches!(
            self,
            Function::Concat
                | Function::Join
                | Function::Coalesce
                | Function::Greatest
                | Function::Least
        );
        if count < required || (count > kinds.len() && !repeats) {
            let wanted = match (required, kinds.len()) {
                (_, _) if repeats => "at least one value".into(),
                (1, 1) => "one value".into(),
                (a, b) if a == b => format!("{a} values"),
                (a, b) => format!("{a} to {b} values"),
            };
            return Err(Error::Query(format!("{} needs {wanted}", self.name())));
        }
        let kinds = kinds
            .iter()
            .chain(std::iter::repeat(&kinds[kinds.len() - 1]));
        Ok(kinds.take(count).copied().collect())
    }

    pub fn result_type(self, types: &[Option<DataType>]) -> Option<DataType> {
        let first = types.first().copied().flatten();
        match self {
            Function::Length
            | Function::Position
            | Function::DateDiff
            | Function::Extract(_)
            | Function::JsonLength => Some(DataType::Int),
            Function::Abs | Function::Round | Function::Floor | Function::Ceil => {
                first.or(Some(DataType::Float))
            }
            Function::Sqrt | Function::Power => Some(DataType::Float),
            Function::Coalesce | Function::Greatest | Function::Least => {
                types.iter().copied().fold(None, common_type)
            }
            Function::NullIf => first,
            Function::DateTrunc | Function::DateAdd => types
                .last()
                .copied()
                .flatten()
                .or(Some(DataType::Timestamp)),
            _ => Some(DataType::Text),
        }
    }

    /// Whether a NULL among the values does not make the result NULL.
    pub fn handles_null(self) -> bool {
        matches!(
            self,
            Function::Concat
                | Function::Coalesce
                | Function::NullIf
                | Function::Greatest
                | Function::Least
        )
    }

    /// Works out the result. The values have the types that `kinds` asks for.
    pub fn call(self, values: &[Value]) -> Result<Value> {
        if !self.handles_null() && values.contains(&Value::Null) {
            return Ok(Value::Null);
        }
        let out_of_range =
            || Error::Query(format!("the result of {} is out of range", self.name()));
        let float = |n: f64| {
            let value = n.is_finite().then_some(Value::Float(n));
            value.ok_or_else(out_of_range)
        };
        Ok(match (self, values) {
            (Function::Length, [Value::Text(s)]) => count(s.chars().count()),
            (Function::Length, [Value::Blob(bytes)]) => count(bytes.len()),
            (Function::Upper, [Value::Text(s)]) => Value::Text(s.to_uppercase()),
            (Function::Lower, [Value::Text(s)]) => Value::Text(s.to_lowercase()),
            (
                Function::Trim | Function::TrimLeft | Function::TrimRight,
                [Value::Text(s), rest @ ..],
            ) => {
                let removed = match rest {
                    [Value::Text(chars)] => chars.as_str(),
                    _ => " ",
                };
                let is_removed = |c: char| removed.contains(c);
                Value::Text(
                    match self {
                        Function::TrimLeft => s.trim_start_matches(is_removed),
                        Function::TrimRight => s.trim_end_matches(is_removed),
                        _ => s.trim_matches(is_removed),
                    }
                    .into(),
                )
            }
            (Function::Substr, [Value::Text(s), Value::Int(start), rest @ ..]) => {
                // Counted from 1; places before the text count too.
                let end = match rest {
                    [Value::Int(length)] if *length < 0 => {
                        return Err(Error::Query("the length in substr is below 0".into()));
                    }
                    [Value::Int(length)] => start.saturating_add(*length),
                    _ => i64::MAX,
                };
                part(s, start.saturating_sub(1), end.saturating_sub(1))
            }
            // Below 0, they leave out as many characters at the other end.
            (Function::Left, [Value::Text(s), Value::Int(n)]) => {
                let length = s.chars().count() as i64;
                part(
                    s,
                    0,
                    if *n < 0 {
                        length.saturating_add(*n)
                    } else {
                        *n
                    },
                )
            }
            (Function::Right, [Value::Text(s), Value::Int(n)]) => {
                let length = s.chars().count() as i64;
                let start = if *n < 0 {
                    n.saturating_neg()
                } else {
                    length.saturating_sub(*n)
                };
                part(s, start, length)
            }
            (Function::Replace, [Value::Text(s), Value::Text(old), Value::Text(new)]) => {
                // Nothing is replaced by nothing; Rust would add `new` everywhere.
                let nothing = old.is_empty();
                Value::Text(if nothing {
                    s.clone()
                } else {
                    s.replace(old, new)
                })
            }
            (Function::Position, [Value::Text(s), Value::Text(wanted)]) => {
                let found = s.find(wanted.as_str());
                count(found.map_or(0, |at| s[..at].chars().count() + 1))
            }
            (
                Function::PadLeft | Function::PadRight,
                [Value::Text(s), Value::Int(length), rest @ ..],
            ) => {
                if *length > MAX_PADDING {
                    return Err(out_of_range());
                }
                let fill = match rest {
                    [Value::Text(fill)] => fill.as_str(),
                    _ => " ",
                };
                let wanted = usize::try_from(*length).unwrap_or(0);
                let missing = wanted.saturating_sub(s.chars().count());
                let padding: String = fill.chars().cycle().take(missing).collect();
                let kept: String = s.chars().take(wanted).collect();
                Value::Text(match self {
                    Function::PadLeft => padding + &kept,
                    _ => kept + &padding,
                })
            }
            (Function::Concat | Function::Join, values) => {
                let known = values.iter().filter(|v| **v != Value::Null);
                Value::Text(known.map(Value::to_string).collect())
            }
            (Function::Abs, [Value::Int(n)]) => {
                Value::Int(n.checked_abs().ok_or_else(out_of_range)?)
            }
            (Function::Abs, [Value::Float(n)]) => Value::Float(n.abs()),
            (Function::Abs, [Value::Decimal(n)]) => Value::Decimal(n.abs()),
            (Function::Round, [number, rest @ ..]) => {
                let digits = match rest {
                    [Value::Int(digits)] => *digits,
                    _ => 0,
                };
                match number {
                    Value::Int(n) => {
                        let rounded = Decimal::from(*n).round(digits);
                        let rounded = rounded.and_then(Decimal::to_int);
                        Value::Int(rounded.ok_or_else(out_of_range)?)
                    }
                    Value::Decimal(n) => Value::Decimal(n.round(digits).ok_or_else(out_of_range)?),
                    // Through the decimal text, so that 1.005 rounds as it looks.
                    Value::Float(n) => match Decimal::from_float(*n) {
                        Some(exact) => {
                            let rounded = exact.round(digits).ok_or_else(out_of_range)?;
                            Value::Float(rounded.to_float())
                        }
                        // No digits after the point, or only very small ones.
                        None if n.abs() < 1.0 && digits < 30 => Value::Float(0.0),
                        None => Value::Float(*n),
                    },
                    _ => Value::Null,
                }
            }
            (Function::Floor | Function::Ceil, [n @ Value::Int(_)]) => n.clone(),
            (Function::Floor, [Value::Float(n)]) => Value::Float(n.floor()),
            (Function::Ceil, [Value::Float(n)]) => Value::Float(n.ceil()),
            (Function::Floor, [Value::Decimal(n)]) => {
                Value::Decimal(n.floor().ok_or_else(out_of_range)?)
            }
            (Function::Ceil, [Value::Decimal(n)]) => {
                Value::Decimal(n.ceil().ok_or_else(out_of_range)?)
            }
            (Function::Sqrt, [n]) => float(n.as_float().unwrap_or(0.0).sqrt())?,
            (Function::Power, [a, b]) => {
                let (a, b) = (a.as_float().unwrap_or(0.0), b.as_float().unwrap_or(0.0));
                float(a.powf(b))?
            }
            (Function::Coalesce, values) => {
                let known = values.iter().find(|v| **v != Value::Null);
                known.cloned().unwrap_or(Value::Null)
            }
            (Function::NullIf, [a, b]) if a.compare(b).is_some_and(|o| o.is_eq()) => Value::Null,
            (Function::NullIf, [a, _]) => a.clone(),
            (Function::Greatest | Function::Least, values) => {
                let known = values.iter().filter(|v| **v != Value::Null);
                let better = |a: &Value, b: &Value| match self {
                    Function::Greatest => b.compare(a).is_some_and(|o| o.is_gt()),
                    _ => b.compare(a).is_some_and(|o| o.is_lt()),
                };
                let best = known.reduce(|a, b| if better(a, b) { b } else { a });
                best.cloned().unwrap_or(Value::Null)
            }
            (Function::DateTrunc, [Value::Text(name), time]) => {
                let unit = unit(name)?;
                shift(time, unit, |micros| datetime::truncate(micros, unit))?
            }
            (Function::DateAdd, [Value::Text(name), Value::Int(n), time]) => {
                let unit = unit(name)?;
                shift(time, unit, |micros| datetime::add(micros, unit, *n))?
            }
            (Function::DateDiff, [Value::Text(name), from, to]) => {
                let unit = unit(name)?;
                match (from.as_timestamp(), to.as_timestamp()) {
                    (Some(from), Some(to)) => Value::Int(datetime::difference(from, to, unit)),
                    _ => Value::Null,
                }
            }
            (Function::Extract(part), [time]) => {
                let micros = time.as_timestamp();
                micros.map_or(Value::Null, |micros| Value::Int(part.of(micros)))
            }
            (Function::JsonType, [Value::Json(json)]) => {
                let kind = Json::parse(json).map(|json| json.kind().to_string());
                kind.map_or(Value::Null, Value::Text)
            }
            (Function::JsonLength, [Value::Json(json)]) => match Json::parse(json) {
                Some(Json::List(items)) => count(items.len()),
                _ => return Err(Error::Query("json_array_length needs an array".into())),
            },
            _ => return Err(Error::Query(format!("wrong values for {}", self.name()))),
        })
    }
}

fn count(n: usize) -> Value {
    Value::Int(n as i64) // nothing in memory is longer
}

/// The characters from `start` to before `end`, counted from 0.
fn part(s: &str, start: i64, end: i64) -> Value {
    let start = start.max(0) as usize;
    let length = (end.max(0) as usize).saturating_sub(start);
    Value::Text(s.chars().skip(start).take(length).collect())
}

fn unit(name: &str) -> Result<Unit> {
    Unit::parse(name).ok_or_else(|| {
        Error::Query(format!(
            "no time unit '{name}'; there are second, minute, hour, day, week, month, quarter \
             and year"
        ))
    })
}

/// A DATE stays a DATE.
fn shift(time: &Value, unit: Unit, change: impl Fn(i64) -> Option<i64>) -> Result<Value> {
    if matches!(time, Value::Date(_)) && unit.is_time() {
        return Err(Error::Query(
            "a DATE has no time; use CAST(... AS TIMESTAMP)".into(),
        ));
    }
    let result = time
        .as_timestamp()
        .and_then(change)
        .ok_or_else(|| Error::Query("the result is outside the years 1 to 9999".into()))?;
    Ok(match time {
        Value::Date(_) => Value::Date(datetime::date_of(result)),
        _ => Value::Timestamp(result),
    })
}
