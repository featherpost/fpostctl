//! Small enums shared by the commands.

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// The release channel an update follows.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Rc,
}

/// One origin for the blog and the admin, or two.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum DeployMode {
    Split,
    Single,
}

impl DeployMode {
    /// The name in `fpostctl.toml`, on the command line and in `.env`'s `DEPLOY_MODE`.
    pub fn as_str(self) -> &'static str {
        match self {
            DeployMode::Split => "split",
            DeployMode::Single => "single",
        }
    }
}

/// The reverse proxy `init` sets up.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Proxy {
    Caddy,
    None,
}

impl Proxy {
    /// The name in `fpostctl.toml` and on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            Proxy::Caddy => "caddy",
            Proxy::None => "none",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_the_serde_names() {
        assert_eq!(DeployMode::Split.as_str(), "split");
        assert_eq!(DeployMode::Single.as_str(), "single");
        assert_eq!(Proxy::Caddy.as_str(), "caddy");
        assert_eq!(Proxy::None.as_str(), "none");
    }
}
