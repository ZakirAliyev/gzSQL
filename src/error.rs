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
    /// The user has no right to do this.
    Denied(String),
    /// Wrong name or password.
    Login(String),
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
            Error::Query(m)
            | Error::NotUnique(m)
            | Error::IsNull(m)
            | Error::ForeignKey(m)
            | Error::Denied(m)
            | Error::Login(m) => write!(f, "error: {m}"),
            Error::Corrupt(m) => write!(f, "corrupt database: {m}"),
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Busy => f.write_str("another connection has a transaction open; try again"),
            Error::Cancelled => f.write_str("the statement was cancelled"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The code by which clients know this kind of error. They are those of
    /// PostgreSQL.
    pub fn code(&self) -> &'static str {
        match self {
            Error::Syntax(_) => "42601",
            Error::Query(_) => "42000",
            Error::NotUnique(_) => "23505",
            Error::IsNull(_) => "23502",
            Error::ForeignKey(_) => "23503",
            Error::Denied(_) => "42501",
            Error::Login(_) => "28P01",
            Error::Corrupt(_) => "XX001",
            Error::Io(_) => "58030",
            Error::Busy => "55P03",
            Error::Cancelled => "57014",
        }
    }

    /// The text without what `Display` puts before it.
    pub fn message(&self) -> String {
        match self {
            Error::Syntax(m)
            | Error::Query(m)
            | Error::NotUnique(m)
            | Error::IsNull(m)
            | Error::ForeignKey(m)
            | Error::Denied(m)
            | Error::Login(m)
            | Error::Corrupt(m) => m.clone(),
            Error::Io(e) => e.to_string(),
            Error::Busy | Error::Cancelled => self.to_string(),
        }
    }

    /// Puts together again what `code` and `message` gave.
    pub fn from_code(code: &str, message: String) -> Error {
        match code {
            "42601" => Error::Syntax(message),
            "23505" => Error::NotUnique(message),
            "23502" => Error::IsNull(message),
            "23503" => Error::ForeignKey(message),
            "42501" => Error::Denied(message),
            "28P01" => Error::Login(message),
            "XX001" => Error::Corrupt(message),
            "58030" => Error::Io(io::Error::other(message)),
            "55P03" => Error::Busy,
            "57014" => Error::Cancelled,
            _ => Error::Query(message),
        }
    }
}

/// Lets `?` turn an `io::Error` into our own error type.
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
