//! The command line: global flags and the commands.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::VERSION;
use crate::i18n::Lang;
use crate::types::{Channel, DeployMode};

#[derive(Parser, Debug)]
#[command(name = "fpostctl", version = VERSION)]
#[command(about = "Deploy and operate a Featherpost server with Docker Compose")]
pub struct Cli {
    /// The deployment folder. Default: $FPOSTCTL_DIR, else /srv/featherpost when it exists
    /// or for root, else ~/featherpost.
    #[arg(long, global = true, value_name = "PATH")]
    pub dir: Option<PathBuf>,
    /// Run the command on another machine over SSH.
    #[arg(long, global = true, value_name = "SSH")]
    pub host: Option<String>,
    /// Show what would change and change nothing.
    #[arg(long, global = true)]
    pub dry_run: bool,
    /// Print machine-readable output.
    #[arg(long, global = true)]
    pub json: bool,
    /// Answer yes to every question.
    #[arg(long, short = 'y', global = true)]
    pub yes: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Write the deployment folder and start the server.
    Init {
        /// Replace a docker-compose.yml or Caddyfile that fpostctl did not write, and start a
        /// stopped init over without asking (`.env` values are kept).
        #[arg(long)]
        force: bool,
        /// Print the reverse proxy configuration and exit.
        #[arg(long)]
        print_proxy_config: bool,
    },
    /// Check the configuration.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Give the blog other addresses, or move it between one address and three. Without flags
    /// it asks; an address that is not given stays as it is.
    ChangeHost {
        /// split: blog, admin and HTML pages on three host names; single: all on one.
        #[arg(long, value_enum)]
        mode: Option<DeployMode>,
        /// The blog's host name, such as blog.example.com.
        #[arg(long, value_name = "HOST")]
        public_host: Option<String>,
        /// The admin's host name (split mode).
        #[arg(long, value_name = "HOST")]
        admin_host: Option<String>,
        /// The host name of the HTML pages (split mode).
        #[arg(long, value_name = "HOST")]
        pages_host: Option<String>,
        /// Do not wait until the new names point to this machine.
        #[arg(long)]
        skip_dns_check: bool,
        /// Go on when a change of mode leaves your edits in the Caddyfile unused.
        #[arg(long)]
        replace_caddyfile: bool,
        /// Stop redirecting the old addresses, and forget them. Alone, it changes nothing else.
        #[arg(long)]
        forget_redirects: bool,
    },
    /// Move the server to a newer version (`upgrade` is for fpostctl itself).
    Update {
        /// Only look for an update (exit 10 when there is one).
        #[arg(long)]
        check: bool,
        /// Move to this version.
        #[arg(long, value_name = "VERSION")]
        to: Option<String>,
        /// The release channel to follow.
        #[arg(long, value_enum)]
        channel: Option<Channel>,
        /// Use this image instead of the official one.
        #[arg(long, value_name = "IMAGE")]
        image: Option<String>,
    },
    /// Replace this fpostctl with a newer release (the server stays as it is).
    Upgrade {
        /// Only look for a newer fpostctl (exit 10 when there is one).
        #[arg(long)]
        check: bool,
        /// The release channel to follow. Default: rc for a pre-release, else stable.
        #[arg(long, value_enum)]
        channel: Option<Channel>,
    },
    /// Go back to the version before the last update.
    Rollback,
    /// List the versions that can be installed.
    Versions,
    /// Show the state of the server.
    Status,
    /// Show the server's logs.
    Logs {
        /// Keep printing new lines.
        #[arg(long, short = 'f')]
        follow: bool,
        /// Only errors.
        #[arg(long)]
        errors: bool,
        /// Only lines since this time, such as `1h`.
        #[arg(long, value_name = "TIME")]
        since: Option<String>,
        /// The proxy's logs instead of the server's.
        #[arg(long)]
        caddy: bool,
        /// Everything that is kept, not only the last 200 lines.
        #[arg(long)]
        all: bool,
    },
    /// Start the server.
    Start,
    /// Stop the server.
    Stop,
    /// Restart the server in a new container, so changes to .env apply.
    Restart,
    /// Run a server command in the container, such as `run -- create-admin`.
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Copy the data folder to a snapshot.
    Snapshot,
    /// List the snapshots.
    Snapshots {
        /// Remove the folders a restore moved the old data into (`<time>-before-restore`),
        /// after asking.
        #[arg(long)]
        remove_aside: bool,
    },
    /// Put a snapshot, an off-site backup or an export zip back.
    Restore {
        /// The snapshot to restore.
        snapshot: Option<String>,
        /// An export zip to restore.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// Fetch the backup from here: drive or s3.
        #[arg(long, value_name = "drive|s3")]
        from: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Check `.env` and the Compose file.
    Check,
    /// Show or set the addresses the app is published on besides 127.0.0.1:3000, for a
    /// reverse proxy on another server (without the bundled Caddy).
    Publish {
        /// One or more IP:PORT, such as 10.0.0.5:3000; they replace the list. Without
        /// any, show the list.
        #[arg(value_name = "IP:PORT")]
        addresses: Vec<String>,
        /// Publish on 127.0.0.1:3000 only, and drop TRUSTED_PROXIES from .env unless the app
        /// is on a shared Docker network (every container there still reaches it). With
        /// --proxy, TRUSTED_PROXIES becomes that address (the proxy container's there).
        #[arg(long, conflicts_with_all = ["addresses", "allow_public"])]
        none: bool,
        /// The reverse proxy's address or range as this server sees it (10.0.0.2); written to
        /// TRUSTED_PROXIES in .env, so only it may set the client address. Repeat or separate
        /// with commas for more.
        #[arg(long, value_name = "IP[/BITS]", value_delimiter = ',')]
        proxy: Vec<String>,
        /// Take public addresses too (the app answers in plain HTTP there: keep them firewalled).
        #[arg(long)]
        allow_public: bool,
    },
    /// Show or set the portfolio's own domain. Split mode needs it; in single mode the page is
    /// the blog's /portfolio without it.
    Portfolio {
        /// The domain, such as me.example.com. Without it, show the one that is set.
        #[arg(value_name = "DOMAIN")]
        domain: Option<String>,
        /// Take the domain away: the portfolio is the blog's /portfolio again, or in split mode
        /// nobody can open it. Nothing stored changes.
        #[arg(long, conflicts_with = "domain")]
        none: bool,
    },
    /// Show or set the language of fpostctl's messages: vi (Vietnamese) or en (English).
    Language {
        /// The new language. Without it, show the one in use.
        #[arg(value_name = "LANG", value_enum)]
        lang: Option<Lang>,
    },
}
