//! Who may do what. A SUPERUSER may do everything. Other users may read and
//! change the rows of the tables and views that they were given rights on.
//!
//! A view reads its tables with the rights of those who made it, who are
//! always SUPERUSERs. So it can show a part of a table to somebody who may not
//! see all of it.

use std::collections::BTreeMap;
use std::fmt;

use crate::ast::Statement;
use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::login::Verifier;

#[derive(Debug, Clone)]
pub struct User {
    pub(crate) id: u64,
    /// A random number. If a user is dropped and another one gets the same
    /// name, connections of the first must not go on as the second.
    pub(crate) stamp: u64,
    pub superuser: bool,
    pub(crate) password: Verifier,
    /// By the number of the table or view.
    pub rights: BTreeMap<u64, Rights>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Right {
    Select,
    Insert,
    Update,
    Delete,
}

impl Right {
    pub const ALL: [Right; 4] = [Right::Select, Right::Insert, Right::Update, Right::Delete];

    pub fn name(self) -> &'static str {
        match self {
            Right::Select => "SELECT",
            Right::Insert => "INSERT",
            Right::Update => "UPDATE",
            Right::Delete => "DELETE",
        }
    }
}

/// Any number of rights, as one bit each.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rights(pub(crate) u8);

impl Rights {
    pub const NONE: Rights = Rights(0);

    pub fn of(list: &[Right]) -> Rights {
        Rights(list.iter().fold(0, |bits, right| bits | 1 << *right as u8))
    }

    pub fn contains(self, right: Right) -> bool {
        self.0 & 1 << right as u8 != 0
    }

    pub fn with(self, other: Rights) -> Rights {
        Rights(self.0 | other.0)
    }

    pub fn without(self, other: Rights) -> Rights {
        Rights(self.0 & !other.0)
    }
}

impl fmt::Display for Rights {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = Right::ALL.iter().filter(|right| self.contains(**right));
        let names: Vec<&str> = names.map(|right| right.name()).collect();
        f.write_str(&names.join(", "))
    }
}

/// In whose name a statement runs.
#[derive(Debug, Clone, PartialEq)]
pub enum Role {
    /// Whoever has the file open needs no rights: they could read it anyway.
    Owner,
    /// Connected without a password, which works until there are users.
    Guest,
    User {
        name: String,
        stamp: u64,
    },
}

/// What a role may do now.
#[derive(Clone, Copy)]
pub enum Access<'a> {
    All,
    Only(&'a str, &'a User),
}

impl Access<'_> {
    /// `id` is the number of table or view `name`.
    pub fn check(self, right: Right, id: u64, name: &str) -> Result<()> {
        match self {
            Access::Only(user, rights) if !rights.may(right, id) => Err(Error::Denied(format!(
                "user \"{user}\" has no right to {} on \"{name}\"",
                right.name()
            ))),
            _ => Ok(()),
        }
    }

    /// For everything that is not about the rows of one table.
    pub fn check_superuser(self) -> Result<()> {
        match self {
            Access::All => Ok(()),
            Access::Only(user, _) => Err(Error::Denied(format!(
                "user \"{user}\" is no SUPERUSER, and only they can do this"
            ))),
        }
    }

    /// Whether a table or view may be listed.
    pub fn sees(self, id: u64) -> bool {
        match self {
            Access::All => true,
            Access::Only(_, user) => user.rights.contains_key(&id),
        }
    }
}

impl User {
    fn may(&self, right: Right, id: u64) -> bool {
        let rights = self.rights.get(&id);
        rights.is_some_and(|rights| rights.contains(right))
    }
}

impl Catalog {
    pub fn access<'a>(&'a self, role: &'a Role) -> Result<Access<'a>> {
        match role {
            Role::Owner => Ok(Access::All),
            Role::Guest if self.users.is_empty() => Ok(Access::All),
            Role::Guest => Err(Error::Denied(
                "there are users now; connect again with a name and a password".into(),
            )),
            Role::User { name, stamp } => match self.users.get(name) {
                Some(user) if user.stamp != *stamp => Err(gone(name)),
                None => Err(gone(name)),
                Some(user) if user.superuser => Ok(Access::All),
                Some(user) => Ok(Access::Only(name, user)),
            },
        }
    }
}

impl Role {
    /// Whose rights count for a statement. A transaction can always be ended,
    /// whatever happened to the user meanwhile.
    pub fn for_statement(&self, statement: &Statement) -> &Role {
        match statement {
            Statement::Commit | Statement::Rollback => &Role::Owner,
            _ => self,
        }
    }
}

fn gone(name: &str) -> Error {
    Error::Denied(format!("user \"{name}\" was dropped"))
}
