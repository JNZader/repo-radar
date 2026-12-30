use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

/// Output format accepted by bot-facing `scan`/`ingest` flags.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliFormat {
    Json,
    Markdown,
    Console,
}

impl CliFormat {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Markdown => "markdown",
            Self::Console => "console",
        }
    }
}

fn parse_positive_usize(raw: &str) -> Result<usize, String> {
    let value = raw
        .parse::<usize>()
        .map_err(|_| format!("`{raw}` is not a valid positive integer"))?;
    if value == 0 {
        Err("value must be greater than 0".into())
    } else {
        Ok(value)
    }
}

/// Feed-driven GitHub repo discovery engine.
#[derive(Parser, Debug)]
#[command(name = "repo-radar", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// Path to config file (overrides XDG default).
    #[arg(long, short, global = true)]
    pub config: Option<PathBuf>,

    /// Increase log verbosity (-v = debug, -vv = trace).
    #[arg(long, short, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run the discovery pipeline.
    Scan {
        /// Preview what would happen without persisting results.
        #[arg(long)]
        dry_run: bool,

        /// Run only a specific stage (source, filter, analyze, crossref, report).
        #[arg(long)]
        stage: Option<String>,

        /// Backfill mode: process previously seen entries.
        #[arg(long)]
        backfill: bool,

        /// Also run the KB accumulator pipeline after filtering (stores all
        /// filtered candidates in the SQLite knowledge base).
        #[arg(long)]
        accumulate: bool,

        /// Path to the knowledge base SQLite file (overrides config `kb.db_path`).
        #[arg(long)]
        kb_path: Option<PathBuf>,

        /// Keep only unseen items (and drop URLs dismissed via feedback).
        #[arg(long)]
        only_new: bool,

        /// Return at most the top N scored items.
        #[arg(long)]
        top: Option<usize>,

        /// Drop items below this relevance score threshold.
        #[arg(long)]
        min_score: Option<f64>,

        /// Allow at most N ranked items from the same source.
        #[arg(long, value_parser = parse_positive_usize)]
        max_per_source: Option<usize>,

        /// Allow at most N ranked items that share the same base repository.
        #[arg(long, value_parser = parse_positive_usize)]
        max_per_repo: Option<usize>,

        /// Output format for ranked results (`json`, `markdown`, `console`).
        #[arg(long, value_enum)]
        format: Option<CliFormat>,

        /// Print filtered, ranked output to stdout (logs go to stderr).
        #[arg(long)]
        stdout: bool,

        /// Emit ranked results without recording newly emitted URLs in SeenStore.
        #[arg(long)]
        no_mark_seen: bool,

        /// Override the GitHub trending period for every `github_trending` source
        /// (`daily`, `weekly`, or `monthly`).
        #[arg(long)]
        period: Option<String>,
    },

    /// Ingest external/social URLs through the same discovery pipeline.
    Ingest {
        /// Source label recorded on ingested items (e.g. `x-social`).
        #[arg(long)]
        source: String,

        /// Path to newline-delimited URLs or a JSON array. Use `-` for stdin.
        #[arg(long, default_value = "-")]
        input: String,

        /// Path to the knowledge base SQLite file (overrides config `kb.db_path`).
        #[arg(long)]
        kb_path: Option<PathBuf>,

        /// Keep only unseen items (and drop URLs dismissed via feedback).
        #[arg(long)]
        only_new: bool,

        /// Return at most the top N scored items.
        #[arg(long)]
        top: Option<usize>,

        /// Drop items below this relevance score threshold.
        #[arg(long)]
        min_score: Option<f64>,

        /// Allow at most N ranked items from the same source.
        #[arg(long, value_parser = parse_positive_usize)]
        max_per_source: Option<usize>,

        /// Allow at most N ranked items that share the same base repository.
        #[arg(long, value_parser = parse_positive_usize)]
        max_per_repo: Option<usize>,

        /// Output format for ranked results (`json`, `markdown`, `console`).
        #[arg(long, value_enum)]
        format: Option<CliFormat>,

        /// Print filtered, ranked output to stdout (logs go to stderr).
        #[arg(long)]
        stdout: bool,

        /// Emit ranked results without recording newly emitted URLs in SeenStore.
        #[arg(long)]
        no_mark_seen: bool,
    },

    /// Record repository URLs as seen after a successful delivery.
    MarkSeen {
        /// Repository URLs to record. Combined with `--input` when both are set.
        urls: Vec<String>,

        /// Path to newline-delimited URLs. Use `-` for stdin.
        #[arg(long)]
        input: Option<String>,
    },

    /// Record whether a discovered URL was useful or should be ignored.
    Feedback {
        /// Repository URL to score.
        url: String,

        /// Mark the item as useful (boosts related topic/source weights).
        #[arg(long, conflicts_with = "ignore")]
        useful: bool,

        /// Mark the item as ignored (suppresses it from future ranked output).
        #[arg(long, conflicts_with = "useful")]
        ignore: bool,

        /// Optional free-text note stored with the verdict.
        #[arg(long)]
        note: Option<String>,

        /// Path to the knowledge base SQLite file (overrides config `kb.db_path`).
        #[arg(long)]
        kb_path: Option<PathBuf>,
    },

    /// Generate reports from cached results.
    Report {
        /// Output format (markdown, json).
        #[arg(long, default_value = "markdown")]
        format: String,

        /// Output directory (overrides config).
        #[arg(long, short)]
        output: Option<PathBuf>,
    },

    /// Manage configuration.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },

    /// Extract actionable ideas from the latest scan results.
    Ideas {
        /// Input file: path to a scan results JSON file.
        #[arg(long, short)]
        input: Option<PathBuf>,

        /// Output file for the ideas JSON.
        #[arg(long, short)]
        output: Option<PathBuf>,

        /// Minimum relevance threshold (0.0-1.0).
        #[arg(long, default_value = "0.1")]
        min_relevance: f64,

        /// Also print ideas to the console.
        #[arg(long)]
        print: bool,
    },

    /// Compare two scan snapshots and show what changed.
    Diff {
        /// ID of the earlier scan (defaults to second-latest).
        #[arg(long)]
        scan_a: Option<String>,

        /// ID of the later scan (defaults to latest).
        #[arg(long)]
        scan_b: Option<String>,
    },

    /// Compare a source repo against a target repo and generate actionable ideas.
    Compare {
        /// External repo to study for ideas (GitHub URL or owner/repo shorthand)
        #[arg(long)]
        source: String,

        /// Your own repo to improve (local path or GitHub URL)
        #[arg(long)]
        target: String,

        /// Force re-analysis even if repos are cached in the knowledge base
        #[arg(long, default_value_t = false)]
        force: bool,

        /// Save ideas to a markdown file (optional)
        #[arg(long)]
        output: Option<PathBuf>,
    },

    /// Start the web dashboard server.
    Serve {
        /// Port to listen on.
        #[arg(long, default_value = "3000")]
        port: u16,

        /// Host address to bind to.
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ConfigAction {
    /// Create a default config file at the XDG path.
    Init,
    /// Show the currently resolved configuration.
    Show,
}
