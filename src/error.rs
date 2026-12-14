use std::{fmt, io};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// The text is not valid SQL.
    Syntax(String),
    /// The SQL is valid but cannot be run, e.g. the table does not exist.
    Query(String),
    /// A row would break UNIQUE or PRIMARY KEY.
    NotUnique(String),
    /// A row would have NULL in a NOT NULL column.
    IsNull(String),
    /// A row would refer to one that does not exist.
    ForeignKey(String),
    /// The database file is damaged or is not a gzSQL file.
    Corrupt(String),
    Io(io::Error),
    /// Another connection has a transaction open.
    Busy,
    /// The user asked to stop the statement.
    Cancelled,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Syntax(m) => write!(f, "syntax error: {m}"),
            Error::Query(m) | Error::NotUnique(m) | Error::IsNull(m) | Error::ForeignKey(m) => {
                write!(f, "error: {m}")
            }
            Error::Corrupt(m) => write!(f, "corrupt database: {m}"),
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Busy => f.write_str("another connection has a transaction open; try again"),
            Error::Cancelled => f.write_str("the statement was cancelled"),
        }
    }
}

impl std::error::Error for Error {}

/// Lets `?` turn an `io::Error` into our own error type.
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
