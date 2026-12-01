//! The `singlepage` CLI: create a site, live-sync a project directory to its
//! preview, promote and roll back releases, read its traffic stats and logs, run code against its data, and
//! manage its deploy key and custom domains.

pub mod access;
pub mod commands;
pub mod docs;
pub mod domain;
pub mod eval;
pub mod files;
pub mod http;
pub mod logs;
pub mod migrations;
pub mod project;
pub mod releases;
pub mod stats;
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
        /// Make the site private from the start: only people with its link
        /// can open it (sets "access": "link" in singlepage.json).
        #[arg(long)]
        private: bool,
    },
    /// Upload the project to the site's private preview, then keep it in
    /// sync with local changes.
    ///
    /// `singlepage promote` then puts the preview live. .env always goes to
    /// the site itself: live and preview share it.
    Watch {
        /// Sync straight to the live site instead of the preview.
        #[arg(long)]
        live: bool,
    },
    /// Put the preview live as a new release.
    ///
    /// Shows the files that change and asks first. KV data and .env stay as
    /// they are.
    Promote {
        /// A note for the release history.
        #[arg(short, long)]
        message: Option<String>,
        /// Don't ask for confirmation.
        #[arg(short, long)]
        yes: bool,
    },
    /// Put an earlier release back live (as a new release).
    ///
    /// Defaults to the release before the current one. KV data and .env are
    /// not rolled back.
    Rollback {
        /// The release to restore, e.g. 7 (or v7).
        #[arg(long, value_name = "RELEASE", value_parser = parse_release)]
        to: Option<u64>,
        /// Don't ask for confirmation.
        #[arg(short, long)]
        yes: bool,
    },
    /// List the site's releases, newest first (`*` is live).
    Releases {
        #[command(subcommand)]
        show: Option<ReleasesCommand>,
    },
    /// The files that differ between two releases (or one and the current).
    Diff {
        #[arg(value_parser = parse_release)]
        from: u64,
        #[arg(value_parser = parse_release)]
        to: Option<u64>,
    },
    /// Record live as it is as a release (after `watch --live`).
    Release {
        /// A note for the release history.
        #[arg(short, long)]
        message: Option<String>,
    },
    /// The site's private preview.
    #[command(subcommand)]
    Preview(PreviewCommand),
    /// Who can open the live site, and its link when it is private.
    ///
    /// Set "access": "link" (private) or "public" in singlepage.json and
    /// promote it; this shows what live is serving.
    Access {
        #[command(subcommand)]
        cmd: Option<AccessCommand>,
    },
    /// Page loads and function calls (with errors and average time).
    ///
    /// Counted by the server per hour, kept for 90 days. Page loads are
    /// pages served, bots and crawlers included; the preview isn't counted.
    Stats {
        /// How many days back, today included (1 to 90; default 30, or 1
        /// with --hourly).
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=i64::from(stats::MAX_DAYS)))]
        days: Option<u32>,
        /// One line per hour, in the local time zone.
        #[arg(long)]
        hourly: bool,
        /// Print the server's JSON response as it is.
        #[arg(long)]
        json: bool,
    },
    /// What the site's server and cron code logged (console.*).
    ///
    /// The server keeps the last 1000 lines each for the preview and live.
    /// Shows the preview's unless --live.
    Logs {
        /// Live's logs instead of the preview's.
        #[arg(long)]
        live: bool,
        /// How many of the newest lines to show (1 to 1000).
        #[arg(short = 'n', long, value_name = "N", default_value_t = logs::DEFAULT_LINES,
              value_parser = clap::value_parser!(u32).range(1..=i64::from(logs::MAX_LINES)))]
        lines: u32,
        /// Keep printing new lines as they are logged.
        #[arg(short, long)]
        follow: bool,
        /// One JSON object per line: { id, ts, source, level, message }.
        #[arg(long)]
        json: bool,
    },
    /// Run JavaScript with the site's ctx on the server and print what it
    /// returns.
    ///
    /// The code is the body of an async function with `ctx` in scope (kv,
    /// sql, files, env, fetch, console; ctx.user is null): `return` a value to see
    /// it. It runs on the preview unless --live, with a server function's
    /// limits. Writes are real. Console lines are printed to stderr; the
    /// site's logs get one line recording the run.
    Eval {
        /// The code, e.g. 'return ctx.sql.all("SELECT * FROM notes")'. Omit
        /// it (or give -) to read stdin.
        #[arg(conflicts_with = "file")]
        code: Option<String>,
        /// Read the code from a file.
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
        /// Run against live's data instead of the preview's.
        #[arg(long)]
        live: bool,
        /// Stop the code after this many seconds (1 to 60; default 30).
        #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u32).range(1..=i64::from(eval::MAX_TIMEOUT_SECS)))]
        timeout: Option<u32>,
        /// Print the server's JSON response: { result, logs, ms } or
        /// { error, timeout, logs, ms }.
        #[arg(long)]
        json: bool,
    },
    /// The site's stored files (ctx.files): list, upload, download, delete,
    /// publish and sync them.
    ///
    /// Stored files are the site's data, not its code: they aren't part of
    /// releases and promote doesn't move them. Every command works on the
    /// preview unless --live.
    #[command(subcommand)]
    Files(FilesCommand),
    /// Where the site's SQL migrations (migrations/*.sql) stand.
    ///
    /// `watch` runs new migrations on the preview as you save them, and
    /// `promote` runs them on live. This shows which have run.
    Migrations {
        /// Live's database instead of the preview's.
        #[arg(long)]
        live: bool,
    },
    /// Run the pending migrations now (watch and promote do this by
    /// themselves).
    Migrate {
        /// Run them on live's database instead of the preview's. Prefer
        /// `promote`, which runs only migrations that worked on the preview.
        #[arg(long)]
        live: bool,
    },
    /// Issue a new deploy key for the site; the old one stops working.
    RotateKey,
    /// Re-render the agent guide and the type declarations.
    ///
    /// Rewrites SKILL.md, the AGENTS.md block, singlepage.d.ts and
    /// client/inject.d.ts from this binary; creates tsconfig.json only if
    /// the project has none.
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
pub enum ReleasesCommand {
    /// One release's files.
    Show {
        #[arg(value_parser = parse_release)]
        release: u64,
    },
}

#[derive(Debug, Subcommand)]
pub enum AccessCommand {
    /// Print the private site's link. Anyone with it can open the site.
    Link {
        /// Issue a new link; earlier links and cookies stop working.
        #[arg(long)]
        rotate: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum PreviewCommand {
    /// Print the preview's private link. Anyone with it can open the preview.
    Url {
        /// Issue a new link; earlier links and cookies stop working.
        #[arg(long)]
        rotate: bool,
    },
    /// Empty the preview (files, KV and SQL), or with --from-live make it a
    /// copy of live.
    Reset {
        /// Copy live's code, KV data and SQL database into the preview.
        #[arg(long)]
        from_live: bool,
    },
    /// Remove the preview. Live is untouched.
    Delete,
}

/// A release id: `7` or `v7`.
fn parse_release(s: &str) -> Result<u64, String> {
    s.strip_prefix('v')
        .unwrap_or(s)
        .parse::<u64>()
        .ok()
        .filter(|&n| n >= 1)
        .ok_or_else(|| format!("{s:?} is not a release (like 7 or v7)"))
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

#[derive(Debug, Subcommand)]
pub enum FilesCommand {
    /// List stored files: one level under PREFIX (sub-prefixes shown as
    /// dir/), or everything with -r.
    Ls {
        /// Only keys starting with this, e.g. photos/.
        prefix: Option<String>,
        /// Everything under PREFIX, not one level.
        #[arg(short, long)]
        recursive: bool,
        /// Live's files instead of the preview's.
        #[arg(long)]
        live: bool,
        /// { objects: [{ key, size, sha256, contentType, public, modified }], prefixes }.
        #[arg(long)]
        json: bool,
    },
    /// Upload one file, streamed from disk.
    Put {
        /// The file to upload.
        local: String,
        /// Its key; one ending in / gets the file's name appended.
        key: String,
        /// Serve it from /__files/<key> (stored files are private unless
        /// marked public).
        #[arg(long)]
        public: bool,
        /// The type to store (default: guessed from the key).
        #[arg(long, value_name = "TYPE")]
        content_type: Option<String>,
        /// Upload to live instead of the preview.
        #[arg(long)]
        live: bool,
    },
    /// Download one stored file.
    Get {
        key: String,
        /// Where to write it (default: the key's last segment here; - for
        /// stdout).
        local: Option<String>,
        /// Live's file instead of the preview's.
        #[arg(long)]
        live: bool,
    },
    /// Delete stored files.
    Rm {
        /// The keys to delete.
        #[arg(required_unless_present = "prefix")]
        keys: Vec<String>,
        /// Delete everything under PREFIX, after showing the count and
        /// asking.
        #[arg(short = 'r', long = "recursive", value_name = "PREFIX")]
        prefix: Option<String>,
        /// Don't ask.
        #[arg(short, long)]
        yes: bool,
        /// Delete from live instead of the preview.
        #[arg(long)]
        live: bool,
    },
    /// Make a stored file public (served from /__files/<key>), or private
    /// again with --off.
    Public {
        key: String,
        /// Make it private.
        #[arg(long)]
        off: bool,
        /// Live's file instead of the preview's.
        #[arg(long)]
        live: bool,
    },
    /// Upload a directory's new and changed files (one-way, local to
    /// remote).
    ///
    /// Size plus SHA-256 decides what changed. Symlinks and dotfiles are
    /// skipped. Remote files with no local file stay unless --delete.
    Sync {
        /// The local directory.
        dir: String,
        /// The key prefix to sync under (default: the top).
        prefix: Option<String>,
        /// Make the synced files public (served from /__files/<key>):
        /// uploads, and unchanged files that are private. Without it,
        /// existing flags are kept and new files are private.
        #[arg(long)]
        public: bool,
        /// Also delete remote files that aren't in DIR (asks first; on live
        /// it always asks).
        #[arg(long)]
        delete: bool,
        /// Show what would change and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Don't ask before deleting from the preview.
        #[arg(short, long)]
        yes: bool,
        /// Sync to live instead of the preview.
        #[arg(long)]
        live: bool,
    },
    /// Bytes and objects used against the quota, and the per-object cap.
    Usage {
        /// Live's usage instead of the preview's.
        #[arg(long)]
        live: bool,
        /// Print the server's JSON response as it is.
        #[arg(long)]
        json: bool,
    },
}

/// Run one command in the current directory.
pub async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Command::Init { endpoint, private } => commands::init(endpoint, private).await,
        Command::Watch { live } => watch::watch(live).await,
        Command::Promote { message, yes } => releases::promote(message, yes).await,
        Command::Rollback { to, yes } => releases::rollback(to, yes).await,
        Command::Releases { show } => {
            releases::releases(show.map(|ReleasesCommand::Show { release }| release)).await
        }
        Command::Diff { from, to } => releases::diff_releases(from, to).await,
        Command::Release { message } => releases::release(message).await,
        Command::Preview(cmd) => releases::preview(cmd).await,
        Command::Access { cmd } => access::access(cmd).await,
        Command::Stats { days, hourly, json } => stats::stats(days, hourly, json).await,
        Command::Logs {
            live,
            lines,
            follow,
            json,
        } => logs::logs(live, lines, follow, json).await,
        Command::Eval {
            code,
            file,
            live,
            timeout,
            json,
        } => eval::eval(code, file, live, timeout, json).await,
        Command::Files(cmd) => files::run(cmd).await,
        Command::Migrations { live } => migrations::status(live).await,
        Command::Migrate { live } => migrations::migrate(live).await,
        Command::RotateKey => commands::rotate_key().await,
        Command::RegenDocs => commands::regen_docs(),
        Command::Delete => commands::delete().await,
        Command::Domain(cmd) => domain::run(cmd).await,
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
