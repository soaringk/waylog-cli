use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser, Debug)]
#[command(name = "waylog")]
#[command(about = "Export AI conversation histories to local Markdown or JSON", long_about = None)]
#[command(version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,

    /// Enable verbose logging
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Suppress all output (except errors)
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// Format of this command's terminal output
    #[arg(long, default_value = "text", global = true)]
    pub output: OutputFormat,
}

/// Format of this command's terminal output.
#[derive(Debug, Clone, ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
}

/// Representation each exported session file is written in.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ExportFormatArg {
    /// Markdown for people to read.
    Markdown,
    /// Structured records for programs to consume.
    Json,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Pull chat history from providers
    Pull {
        /// Provider: antigravity, antigravity-2, antigravity-ide, claude, codex, cursor, cursor-cli, dsh, gemini, grok, opencode, pi, qoder, qoderwork, workbuddy (default: all local histories)
        #[arg(short, long)]
        provider: Option<String>,

        /// Force re-pull even if up to date
        #[arg(short, long)]
        force: bool,

        /// Pull all local history across all projects from provider data stores
        #[arg(short, long, conflicts_with_all = ["recursive", "hidden", "source"])]
        all: bool,

        /// Include descendant projects in one output
        #[arg(short, long)]
        recursive: bool,

        /// Include hidden descendants when using --recursive
        #[arg(short = 'H', long, visible_alias = "hiden", requires = "recursive")]
        hidden: bool,

        /// Pull only this provider session ID (also filters --source and --all pulls)
        #[arg(long, requires = "provider", conflicts_with = "recursive")]
        session: Option<String>,

        /// Parse a supported provider session file or directory tree
        #[arg(
            long,
            value_name = "PATH",
            requires = "provider",
            conflicts_with = "recursive"
        )]
        source: Option<std::path::PathBuf>,

        /// Write exported sessions directly to this directory (default: .waylog/history)
        #[arg(long, value_name = "DIR")]
        output_dir: Option<std::path::PathBuf>,

        /// Include tool calls and results in the exported sessions
        #[arg(long)]
        include_tool_calls: bool,

        /// Include subagent sessions (skipped by default)
        #[arg(long)]
        include_subagents: bool,

        /// Include automated approval/review sessions such as Codex Guardian (skipped by default)
        #[arg(long)]
        include_auto_reviews: bool,

        /// Representation of each exported session file
        #[arg(long, value_name = "FORMAT", default_value = "markdown")]
        format: ExportFormatArg,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_directory_is_available_for_standard_and_recursive_pulls() {
        assert!(Cli::try_parse_from(["waylog", "pull", "--output-dir", "/tmp/out"]).is_ok());
        assert!(Cli::try_parse_from(
            ["waylog", "pull", "--recursive", "--output-dir", "/tmp/out",]
        )
        .is_ok());
    }

    #[test]
    fn one_session_accepts_a_custom_output_directory() {
        assert!(Cli::try_parse_from([
            "waylog",
            "pull",
            "--provider",
            "opencode",
            "--session",
            "ses_test",
            "--output-dir",
            "/tmp/out",
        ])
        .is_ok());
    }

    #[test]
    fn source_can_select_one_conversation_by_id() {
        assert!(Cli::try_parse_from([
            "waylog",
            "pull",
            "--provider",
            "opencode",
            "--session",
            "ses_test",
            "--source",
            "/tmp/raw",
        ])
        .is_ok());
    }

    #[test]
    fn hidden_directories_require_recursive_mode() {
        assert!(Cli::try_parse_from(["waylog", "pull", "--hidden"]).is_err());
        assert!(Cli::try_parse_from(["waylog", "pull", "-H"]).is_err());
        assert!(Cli::try_parse_from(["waylog", "pull", "--recursive", "--hidden"]).is_ok());
        assert!(Cli::try_parse_from(["waylog", "pull", "-r", "-H"]).is_ok());
    }

    #[test]
    fn tool_calls_are_opt_in() {
        let cli = Cli::try_parse_from(["waylog", "pull", "--include-tool-calls"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Pull {
                include_tool_calls: true,
                include_subagents: false,
                include_auto_reviews: false,
                ..
            }
        ));
    }

    #[test]
    fn subagents_and_auto_reviews_are_independent_opt_in_flags() {
        let default_cli = Cli::try_parse_from(["waylog", "pull"]).unwrap();
        assert!(matches!(
            default_cli.command,
            Commands::Pull {
                include_subagents: false,
                include_auto_reviews: false,
                ..
            }
        ));

        let subagents_only =
            Cli::try_parse_from(["waylog", "pull", "--include-subagents"]).unwrap();
        assert!(matches!(
            subagents_only.command,
            Commands::Pull {
                include_subagents: true,
                include_auto_reviews: false,
                ..
            }
        ));

        let auto_reviews_only =
            Cli::try_parse_from(["waylog", "pull", "--include-auto-reviews"]).unwrap();
        assert!(matches!(
            auto_reviews_only.command,
            Commands::Pull {
                include_subagents: false,
                include_auto_reviews: true,
                ..
            }
        ));
    }

    #[test]
    fn all_mode_supports_short_flag_and_output_directory() {
        let long =
            Cli::try_parse_from(["waylog", "pull", "--all", "--output-dir", "/tmp/out"]).unwrap();
        assert!(matches!(long.command, Commands::Pull { all: true, .. }));

        let short = Cli::try_parse_from(["waylog", "pull", "-a"]).unwrap();
        assert!(matches!(short.command, Commands::Pull { all: true, .. }));
    }

    #[test]
    fn all_mode_conflicts_with_recursive_source_and_hidden() {
        assert!(Cli::try_parse_from(["waylog", "pull", "--all", "--recursive"]).is_err());
        assert!(Cli::try_parse_from([
            "waylog",
            "pull",
            "--all",
            "--provider",
            "codex",
            "--source",
            "/tmp/raw",
        ])
        .is_err());
        assert!(Cli::try_parse_from(["waylog", "pull", "--all", "--hidden"]).is_err());
        assert!(
            Cli::try_parse_from(["waylog", "pull", "--all", "--recursive", "--hidden"]).is_err()
        );
    }

    #[test]
    fn all_mode_is_compatible_with_provider_and_session() {
        let cli = Cli::try_parse_from([
            "waylog",
            "pull",
            "--all",
            "--provider",
            "opencode",
            "--session",
            "ses_test",
            "--output-dir",
            "/tmp/out",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Pull {
                all: true,
                provider: Some(_),
                session: Some(_),
                output_dir: Some(_),
                ..
            }
        ));
        assert!(Cli::try_parse_from(["waylog", "pull", "--all", "--session", "ses_test"]).is_err());
    }
}
