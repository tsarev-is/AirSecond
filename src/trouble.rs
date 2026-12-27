//! What went wrong, in the few kinds that people can do something about.

use crate::airplay::{Ended, NotPaired, WrongCode};
use crate::desktop::Declined;
use anyhow::Error;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Cause {
    /// The receiver is off or in another network.
    Unreachable,
    WrongCode,
    NotPaired,
    Declined,
    /// The session was ended on the receiver.
    Ended,
    /// The receiver takes no sound that this program can send.
    Silent,
    #[default]
    Other,
}

/// The receiver takes no sound that this program can send.
#[derive(Debug)]
pub struct Silent(pub String);

impl std::fmt::Display for Silent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} takes no sound in a format that this program can send", self.0)
    }
}

impl std::error::Error for Silent {}

/// A failure, as the running program reports it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Problem {
    #[serde(default)]
    pub cause: Cause,
    pub text: String,
}

impl From<&Error> for Problem {
    fn from(error: &Error) -> Self {
        Self { cause: Cause::of(error), text: format!("{error:#}") }
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl Cause {
    fn of(error: &Error) -> Self {
        const NETWORK: [ErrorKind; 6] = [
            ErrorKind::ConnectionRefused,
            ErrorKind::HostUnreachable,
            ErrorKind::NetworkUnreachable,
            ErrorKind::NetworkDown,
            ErrorKind::TimedOut,
            ErrorKind::WouldBlock,
        ];
        let network = |error: &std::io::Error| NETWORK.contains(&error.kind());
        match error {
            _ if error.is::<WrongCode>() => Self::WrongCode,
            _ if error.is::<NotPaired>() => Self::NotPaired,
            _ if error.is::<Declined>() => Self::Declined,
            _ if error.is::<Ended>() => Self::Ended,
            _ if error.is::<Silent>() => Self::Silent,
            _ if error.chain().filter_map(|error| error.downcast_ref()).any(network) => Self::Unreachable,
            _ => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, anyhow};

    #[test]
    fn causes_are_found_under_their_context() {
        let refused = Err::<(), _>(std::io::Error::from(ErrorKind::ConnectionRefused)).context("connect");
        assert_eq!(Cause::of(&refused.unwrap_err()), Cause::Unreachable);
        assert_eq!(Cause::of(&Error::from(NotPaired).context("pair")), Cause::NotPaired);
        assert_eq!(Cause::of(&anyhow!("something else")), Cause::Other);
        let missing = Error::from(std::io::Error::from(ErrorKind::NotFound));
        assert_eq!(Cause::of(&missing), Cause::Other);
    }
}
