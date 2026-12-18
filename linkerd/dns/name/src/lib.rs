#![deny(rust_2018_idioms, clippy::disallowed_methods, clippy::disallowed_types)]
#![forbid(unsafe_code)]

mod name;
mod suffix;

pub use self::name::{strip_suffix_ignore_ascii_case, InvalidName, Name, NameRef};
pub use self::suffix::Suffix;
