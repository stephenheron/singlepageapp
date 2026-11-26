//! The `singlepage` CLI: create a site, deploy and live-sync a project
//! directory to it, and manage its deploy key and custom domains.

pub mod commands;
pub mod docs;
pub mod domain;
pub mod dotenv;
pub mod http;
pub mod project;
pub mod sync;
pub mod ui;
pub mod watch;

use clap::{Parser, Subcommand};

/// Create, deploy and manage a Single Page site.
///
/// Run the commands from the project directory. Admin commands use the admin
/// token from .singlepage.credentials.json or SINGLEPAGE_APP_TOKEN; `watch`
/// uses the site's deploy key.
#[derive(Debug, Parser)]
#[command(name = "singlepage", version, arg_required_else_help = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a site for this directory and scaffold the project.
    ///
    /// Needs the admin token. Writes singlepage.json, the credentials file,
    /// a gitignored .env, the public/ server/ cron/ directories and the agent
    /// guide.
    Init {
        /// The server's API endpoint, e.g. https://example.com (prompted for
        /// when omitted).
        #[arg(long, value_name = "URL")]
        endpoint: Option<String>,
    },
    /// Upload the project, then keep the site in sync with local changes.
    Watch,
    /// Issue a new deploy key for the site; the old one stops working.
    RotateKey,
    /// Re-render the agent guide (SKILL.md and the AGENTS.md block).
    RegenDocs,
    /// Permanently delete this project's site on the server.
    ///
    /// Removes deployed files, KV data, logs, cron schedules and custom
    /// domains. Asks for the site name as confirmation. Local files stay.
    Delete,
    /// Manage the site's custom domains.
    #[command(subcommand)]
    Domain(DomainCommand),
}

#[derive(Debug, Subcommand)]
pub enum DomainCommand {
    /// List the site's custom domains and their status.
    List,
    /// Attach a domain, print the DNS records to create, and wait about a
    /// minute for them to resolve.
    Add {
        /// The domain, e.g. shop.example.com.
        domain: String,
        /// Make it the primary domain (the default for the first one).
        #[arg(long, conflicts_with = "no_primary")]
        primary: bool,
        /// Don't make it the primary domain.
        #[arg(long)]
        no_primary: bool,
    },
    /// Re-check a pending domain's DNS now.
    Verify {
        /// The domain, e.g. shop.example.com.
        domain: String,
    },
    /// Make a domain the canonical host that the site's other hosts redirect to.
    Primary {
        /// The domain, e.g. shop.example.com.
        #[arg(required_unless_present = "none", conflicts_with = "none")]
        domain: Option<String>,
        /// Clear the primary domain instead (stops the redirects).
        #[arg(long)]
        none: bool,
    },
    /// Detach a domain from the site.
    Remove {
        /// The domain, e.g. shop.example.com.
        domain: String,
    },
}

/// Run one command in the current directory.
pub async fn run(cli: Cli) -> anyhow::Result<()> {
    let env = dotenv::DotEnv::load(&std::env::current_dir().unwrap_or_default());
    match cli.command {
        Command::Init { endpoint } => commands::init(endpoint, &env).await,
        Command::Watch => watch::watch(&env).await,
        Command::RotateKey => commands::rotate_key(&env).await,
        Command::RegenDocs => commands::regen_docs(),
        Command::Delete => commands::delete(&env).await,
        Command::Domain(cmd) => domain::run(cmd, &env).await,
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    #[test]
    fn cli_definition_is_valid() {
        super::Cli::command().debug_assert();
    }
}
