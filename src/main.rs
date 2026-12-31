use clap::Parser;
use miette::{IntoDiagnostic, Result};
use owo_colors::OwoColorize;
use tracing::info;
use tracing_subscriber::EnvFilter;

use repo_radar::adapters::analyzer::{AnalyzerAdapter, NoopAnalyzer, RepoforgeAnalyzer};
use repo_radar::adapters::categorizer::{CategorizerAdapter, KeywordCategorizer};
use repo_radar::adapters::compare::LlmCompareService;
use repo_radar::adapters::crossref::github_crossref::GitHubCrossRef;
use repo_radar::adapters::crossref::{CrossRefAdapter, NoopCrossRef, OwnProjectsCrossRef};
use repo_radar::adapters::filter::{
    FilterAdapter, GitHubMetadataFilter, NoopFilter, PassThroughFilter,
};
use repo_radar::adapters::github::readme_fetcher::GithubReadmeFetcher;
use repo_radar::adapters::idea_extractor::KeywordIdeaExtractor;
use repo_radar::adapters::ingest::parse_ingest_input;
use repo_radar::adapters::kb::LlmKbAnalyzer;
use repo_radar::adapters::reporter::{
    ConsoleReporter, JsonReporter, MarkdownReporter, ReporterAdapter,
};
use repo_radar::adapters::web::{self, AppState};
use repo_radar::cli::{Cli, Command, ConfigAction};
use repo_radar::collect::{
    BotFlags, apply_bot_ranking, build_source, collector_analyzer_config, drop_ignored_cached,
    filter_ignored_results, ingest_source, mark_results_seen, merged_own_repos,
    persist_results_to_kb, render_stdout_with_sources, resolve_kb_path,
};
use repo_radar::config::{config_path, load_config, write_default_config};
use repo_radar::domain::compare::CompareService;
use repo_radar::domain::feedback::FeedbackVerdict;
use repo_radar::domain::idea_extractor::IdeaExtractor;
use repo_radar::domain::kb::KbAnalyzer;
use repo_radar::domain::model::CrossRefResult;
use repo_radar::infra::cache::RepoCache;
use repo_radar::infra::repoforge::RepoforgeRunner;
use repo_radar::infra::seen::SeenStore;
use repo_radar::infra::sqlite_kb::SqliteKb;
use repo_radar::pipeline::Pipeline;

fn init_tracing(verbose: u8, stderr: bool) {
    let filter = match verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };

    let builder = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(filter)),
        )
        .without_time();

    if stderr {
        builder.with_writer(std::io::stderr).init();
    } else {
        builder.init();
    }
}

fn command_wants_stderr_logs(command: &Command) -> bool {
    match command {
        Command::Ingest { .. } => true,
        Command::Scan { stdout, format, .. } => *stdout || format.is_some(),
        _ => false,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose, command_wants_stderr_logs(&cli.command));

    match cli.command {
        Command::Config { ref action } => handle_config(action, cli.config.as_deref())?,
        Command::Scan {
            dry_run,
            stage: _,
            backfill: _,
            accumulate,
            ref kb_path,
            only_new,
            top,
            min_score,
            max_per_source,
            max_per_repo,
            ref format,
            stdout,
            no_mark_seen,
            ref period,
        } => {
            handle_scan(
                cli.config.as_deref(),
                dry_run,
                accumulate,
                kb_path.clone(),
                period.clone(),
                BotFlags {
                    only_new,
                    top,
                    min_score,
                    max_per_source,
                    max_per_repo,
                    format: format.map(|f| f.as_str().to_string()),
                    stdout,
                    no_mark_seen,
                },
            )
            .await?
        }
        Command::Ingest {
            ref source,
            ref input,
            ref kb_path,
            only_new,
            top,
            min_score,
            max_per_source,
            max_per_repo,
            ref format,
            stdout,
            no_mark_seen,
        } => {
            handle_ingest(
                cli.config.as_deref(),
                source,
                input,
                kb_path.clone(),
                BotFlags {
                    only_new,
                    top,
                    min_score,
                    max_per_source,
                    max_per_repo,
                    format: format.map(|f| f.as_str().to_string()),
                    stdout,
                    no_mark_seen,
                },
            )
            .await?
        }
        Command::MarkSeen {
            ref urls,
            ref input,
        } => {
            handle_mark_seen(cli.config.as_deref(), urls, input.as_deref())?;
        }
        Command::Feedback {
            ref url,
            useful,
            ignore,
            ref note,
            ref kb_path,
        } => handle_feedback(
            cli.config.as_deref(),
            url,
            useful,
            ignore,
            note.as_deref(),
            kb_path.clone(),
        )?,
        Command::Ideas {
            ref input,
            ref output,
            min_relevance,
            print,
        } => {
            handle_ideas(
                cli.config.as_deref(),
                input.as_deref(),
                output.as_deref(),
                min_relevance,
                print,
            )
            .await?
        }
        Command::Serve { port, ref host } => {
            handle_serve(cli.config.as_deref(), port, host).await?
        }
        Command::Report {
            ref format,
            ref output,
        } => {
            handle_report(cli.config.as_deref(), format, output.as_deref()).await?;
        }
        Command::Diff {
            ref scan_a,
            ref scan_b,
        } => {
            handle_diff(cli.config.as_deref(), scan_a.as_deref(), scan_b.as_deref()).await?;
        }
        Command::Compare {
            ref source,
            ref target,
            force,
            ref output,
        } => {
            handle_compare(
                cli.config.as_deref(),
                source,
                target,
                force,
                output.as_deref(),
            )
            .await?;
        }
    }

    Ok(())
}

fn handle_config(action: &ConfigAction, config_override: Option<&std::path::Path>) -> Result<()> {
    match action {
        ConfigAction::Init => {
            let path = config_override
                .map(|p| p.to_path_buf())
                .unwrap_or_else(config_path);
            if path.exists() {
                eprintln!(
                    "{} Config already exists at {}",
                    "Note:".cyan().bold(),
                    path.display()
                );
                return Ok(());
            }
            write_default_config(&path).into_diagnostic()?;
            println!(
                "{} Created default config at {}",
                "Done:".green().bold(),
                path.display()
            );
        }
        ConfigAction::Show => {
            let config = load_config(config_override).into_diagnostic()?;
            let toml_str = toml::to_string_pretty(&config).into_diagnostic()?;
            println!("{toml_str}");
        }
    }
    Ok(())
}

async fn handle_scan(
    config_path_override: Option<&std::path::Path>,
    dry_run: bool,
    accumulate: bool,
    kb_path_override: Option<std::path::PathBuf>,
    period_override: Option<String>,
    flags: BotFlags,
) -> Result<()> {
    // Check if config exists; if not, show first-run message (REQ-10)
    let resolved_path = config_path_override.map_or_else(config_path, std::path::Path::to_path_buf);

    if !resolved_path.exists() {
        let xdg_path = config_path();
        let welcome = format!(
            "\n{} No config file found.\n\n  Run {} to create one at:\n  {}\n",
            "Welcome to repo-radar!".green().bold(),
            "repo-radar config init".cyan().bold(),
            xdg_path.display()
        );
        if flags.wants_stdout() {
            eprintln!("{welcome}");
            return Err(miette::miette!(
                "no config file found at {}",
                resolved_path.display()
            ));
        }
        println!("{welcome}");
        return Ok(());
    }

    flags.validate().map_err(|e| miette::miette!("{e}"))?;

    let mut config = load_config(config_path_override).into_diagnostic()?;
    info!("config loaded");

    if let Some(ref period) = period_override {
        config.apply_trending_period(period).into_diagnostic()?;
    }

    if dry_run {
        if flags.wants_stdout() && flags.output_format("json") == "json" {
            let payload = serde_json::json!({
                "dry_run": true,
                "config": config,
            });
            let rendered = serde_json::to_string_pretty(&payload).into_diagnostic()?;
            println!("{rendered}");
            eprintln!("Dry-run mode — resolved config emitted as JSON");
        } else {
            println!(
                "{} Dry-run mode — showing resolved config:\n",
                "Dry run:".yellow().bold()
            );
            let output = toml::to_string_pretty(&config).into_diagnostic()?;
            println!("{output}");
        }
        return Ok(());
    }

    // Build pipeline — real adapters for source/filter, Noop for rest (Phase 3-4)
    let seen_path = config.general.data_dir.join("seen.json");
    let seen = SeenStore::load(&seen_path).into_diagnostic()?;

    // Build HTTP client shared across sources
    let http_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .into_diagnostic()?;

    // Build sources from config.sources + backward-compat config.feeds
    let source = build_source(&config, &http_client);

    // Filter: GitHub metadata when a token/feeds/sources exist; passthrough keeps HF items.
    let has_hf = config
        .sources
        .iter()
        .any(|s| matches!(s, repo_radar::config::SourceConfig::HuggingFace { .. }));
    let filter = if config.general.github_token.is_some()
        || !config.feeds.is_empty()
        || has_hf
        || !config.sources.is_empty()
    {
        let cache_dir = config
            .cache
            .cache_dir
            .clone()
            .unwrap_or_else(|| config.general.data_dir.join("cache"));
        let cache_path = cache_dir.join("repo_metadata.json");
        let cache_ttl = std::time::Duration::from_secs(config.cache.ttl_secs);
        let repo_cache = RepoCache::load(&cache_path, cache_ttl).into_diagnostic()?;

        let gh_filter = GitHubMetadataFilter::new(
            config.filter.clone(),
            config.general.github_token.as_deref(),
            Some(repo_cache),
            config.cache.rate_limit_threshold,
        )
        .into_diagnostic()?;
        FilterAdapter::Hybrid {
            github: Box::new(gh_filter),
            passthrough: PassThroughFilter,
        }
    } else {
        FilterAdapter::Noop(NoopFilter)
    };

    // Analyzer: RepoForge if path configured, otherwise Noop
    let noop_analyzer = config.analyzer.repoforge_path.is_none();
    let analyzer = if let Some(ref repoforge_path) = config.analyzer.repoforge_path {
        AnalyzerAdapter::Repoforge(RepoforgeAnalyzer::new(
            repoforge_path.clone(),
            config.analyzer.timeout_secs,
        ))
    } else {
        AnalyzerAdapter::Noop(NoopAnalyzer)
    };

    // CrossRef: GitHub if username configured, otherwise manual own_projects or Noop
    let crossref = if let Some(ref username) = config.crossref.github_username {
        let gh_crossref =
            GitHubCrossRef::new(username.clone(), config.general.github_token.as_deref())
                .into_diagnostic()?
                .with_extra_own(merged_own_repos(Vec::new(), &config));
        CrossRefAdapter::GitHub(Box::new(gh_crossref))
    } else if !config.own_projects.is_empty() {
        CrossRefAdapter::OwnProjects(OwnProjectsCrossRef::new(merged_own_repos(
            Vec::new(),
            &config,
        )))
    } else {
        CrossRefAdapter::Noop(NoopCrossRef)
    };
    // Reports are written after ignore/ranking so ignored URLs never land in files.
    let reporter = ReporterAdapter::Noop(repo_radar::adapters::reporter::NoopReporter);

    // Categorizer: always use keyword-based categorizer
    let categorizer = CategorizerAdapter::Keyword(KeywordCategorizer::new());

    // Fetch own repos for semantic scoring (best-effort — empty vec if unavailable)
    let discovered = match &crossref {
        CrossRefAdapter::GitHub(gh) => gh.fetch_own_repos_summary().await.unwrap_or_default(),
        CrossRefAdapter::OwnProjects(_) | CrossRefAdapter::Noop(_) => vec![],
    };
    let own_repos = merged_own_repos(discovered, &config);

    let seen_before = seen.urls();

    // Bot collector mode and NoopAnalyzer must not drop candidates via
    // deep_analysis_min_relevance / deep_analysis_top_n before --min-score/--top.
    let scan_analyzer = collector_analyzer_config(config.analyzer.clone(), &flags, noop_analyzer);

    let mut pipeline = Pipeline::new(
        source,
        filter,
        categorizer,
        analyzer,
        crossref,
        reporter,
        seen,
        None,
    )
    .with_analyzer_config(scan_analyzer)
    .with_own_repos(own_repos)
    .with_persist_seen(flags.persist_seen_in_pipeline());

    let (report, results) = if accumulate {
        use repo_radar::kb_pipeline::build_kb_pipeline;

        let kb_pipeline = build_kb_pipeline(
            &config.kb,
            kb_path_override.clone(),
            config.analyzer.repoforge_path.clone(),
            config.analyzer.timeout_secs,
        )
        .into_diagnostic()?;

        let (pipeline_report, crossref_results, kb_report) =
            match pipeline.run_with_kb(&kb_pipeline).await {
                Ok(result) => result,
                Err(e) => {
                    persist_failed_scan_results(&config, &pipeline.last_source_status());
                    return Err(e).into_diagnostic();
                }
            };

        let kb_msg = format!(
            "\n{}\n{kb_report}",
            "KB accumulation complete:".green().bold()
        );
        if flags.wants_stdout() {
            eprintln!("{kb_msg}");
        } else {
            println!("{kb_msg}");
        }

        (pipeline_report, crossref_results)
    } else {
        match pipeline.run().await {
            Ok(result) => result,
            Err(e) => {
                persist_failed_scan_results(&config, &pipeline.last_source_status());
                return Err(e).into_diagnostic();
            }
        }
    };

    let kb_path = resolve_kb_path(&config, kb_path_override.as_deref());
    let kb = match SqliteKb::open(&kb_path) {
        Ok(kb) => Some(kb),
        Err(e) => {
            eprintln!("Warning: failed to open knowledge base: {e}");
            if flags.only_new {
                return Err(miette::miette!(
                    "cannot apply --only-new without a readable knowledge base: {e}"
                ));
            }
            None
        }
    };
    if let Some(ref kb) = kb {
        persist_results_to_kb(kb, &results);
    }

    let cached = filter_ignored_results(results, kb.as_ref(), flags.only_new)
        .map_err(|e| miette::miette!("{e}"))?;

    let output = if flags.wants_stdout() || flags.ranking_requested() {
        apply_bot_ranking(cached.clone(), &flags, &seen_before, kb.as_ref())
            .map_err(|e| miette::miette!("{e}"))?
    } else {
        cached.clone()
    };

    if flags.should_mark_ranked_seen() {
        let seen_path = config.general.data_dir.join("seen.json");
        let mut seen = SeenStore::load(&seen_path).into_diagnostic()?;
        mark_results_seen(&mut seen, &output);
        seen.save().into_diagnostic()?;
    }

    // Cache the full ignore-filtered set so report/ideas/serve are not cut by --top.
    let store = repo_radar::infra::scan_store::ScanResultStore::new(
        config.general.data_dir.join("results"),
    );
    if let Err(e) = store.save_with_sources(
        &cached,
        &report.source_status.sources_ok,
        &report.source_status.sources_failed,
    ) {
        eprintln!(
            "{} Failed to cache scan results: {e}",
            "Warning:".yellow().bold()
        );
    } else {
        info!(count = cached.len(), "scan results cached");
    }

    if flags.wants_stdout() {
        let format = flags.output_format(&config.reporter.format);
        let rendered = render_stdout_with_sources(&output, format, &report.source_status)
            .map_err(|e| miette::miette!("{e}"))?;
        println!("{rendered}");
        eprintln!("Scan complete: {report}");
    } else {
        write_scan_report(&config, &output).await?;
        println!("\n{}\n{report}", "Scan complete:".green().bold());
    }

    Ok(())
}

async fn write_scan_report(
    config: &repo_radar::config::AppConfig,
    results: &[repo_radar::domain::model::CrossRefResult],
) -> Result<()> {
    use repo_radar::domain::reporter::Reporter;
    let reporter = match config.reporter.format.as_str() {
        "json" => ReporterAdapter::Json(JsonReporter::new(config.reporter.output_dir.clone())),
        "console" => ReporterAdapter::Console(ConsoleReporter::new()),
        _ => ReporterAdapter::Markdown(MarkdownReporter::new(config.reporter.output_dir.clone())),
    };
    reporter.report(results).await.into_diagnostic()?;
    Ok(())
}

async fn handle_ideas(
    config_path_override: Option<&std::path::Path>,
    input: Option<&std::path::Path>,
    output: Option<&std::path::Path>,
    min_relevance: f64,
    print: bool,
) -> Result<()> {
    let config = load_config(config_path_override).into_diagnostic()?;
    info!("config loaded for ideas extraction");

    let crossref_results: Vec<CrossRefResult> = if let Some(input_path) = input {
        info!(path = %input_path.display(), "loading scan results from file");
        let content = tokio::fs::read_to_string(input_path)
            .await
            .into_diagnostic()?;
        serde_json::from_str(&content).into_diagnostic()?
    } else {
        let output_dir = &config.reporter.output_dir;
        let mut latest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;

        if output_dir.exists() {
            let entries = std::fs::read_dir(output_dir).into_diagnostic()?;
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "json")
                    && path
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("report-"))
                    && let Ok(meta) = path.metadata()
                    && let Ok(modified) = meta.modified()
                    && latest.as_ref().is_none_or(|(t, _)| modified > *t)
                {
                    latest = Some((modified, path));
                }
            }
        }

        if let Some((_, path)) = latest {
            info!(path = %path.display(), "loading most recent scan results");
            let content = tokio::fs::read_to_string(&path).await.into_diagnostic()?;
            serde_json::from_str(&content).into_diagnostic()?
        } else {
            eprintln!(
                "{} No scan results found. Run {} first, or provide --input <file>.",
                "Error:".red().bold(),
                "repo-radar scan".cyan().bold()
            );
            return Ok(());
        }
    };

    let crossref_results = drop_ignored_cached(crossref_results, &config);
    info!(count = crossref_results.len(), "crossref results loaded");

    let extractor = KeywordIdeaExtractor::new(min_relevance);
    let idea_report = extractor.extract(&crossref_results).into_diagnostic()?;

    let output_path = if let Some(path) = output {
        path.to_path_buf()
    } else {
        let timestamp = chrono::Utc::now().timestamp();
        config
            .reporter
            .output_dir
            .join(format!("ideas-{timestamp}.json"))
    };

    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await.into_diagnostic()?;
    }

    let json = serde_json::to_string_pretty(&idea_report).into_diagnostic()?;
    tokio::fs::write(&output_path, &json)
        .await
        .into_diagnostic()?;

    println!(
        "{} {} ideas extracted from {} repos, targeting {} of your repos",
        "Ideas:".green().bold(),
        idea_report.total_ideas.to_string().bold(),
        idea_report.repos_analyzed.to_string().bold(),
        idea_report.target_repos_involved.to_string().bold(),
    );
    println!(
        "{} Written to {}",
        "Output:".cyan().bold(),
        output_path.display()
    );

    if print {
        println!("\n{:=<80}", "".bold());
        for (i, idea) in idea_report.ideas.iter().enumerate() {
            println!(
                "\n{} {} [{}] (relevance: {:.0}%, impact: {})",
                format!("#{}", i + 1).bold().cyan(),
                idea.kind,
                idea.category,
                idea.relevance * 100.0,
                idea.impact,
            );
            println!(
                "  {} {} -> {}",
                "Source:".dimmed(),
                idea.source_repo.white(),
                idea.target_repo.yellow(),
            );
            println!("  {}", idea.description);
            if !idea.source_features.is_empty() {
                println!(
                    "  {} {}",
                    "Features:".dimmed(),
                    idea.source_features.join(", ")
                );
            }
            if !idea.relevant_tech.is_empty() {
                println!("  {} {}", "Tech:".dimmed(), idea.relevant_tech.join(", "));
            }
        }
        println!("\n{:=<80}", "".bold());
    }

    Ok(())
}

async fn handle_report(
    config_path_override: Option<&std::path::Path>,
    format: &str,
    output: Option<&std::path::Path>,
) -> Result<()> {
    use repo_radar::domain::reporter::Reporter;

    let config = load_config(config_path_override).into_diagnostic()?;
    let store = repo_radar::infra::scan_store::ScanResultStore::new(
        config.general.data_dir.join("results"),
    );

    let scans = store.list_usable().into_diagnostic()?;
    if scans.is_empty() {
        eprintln!(
            "{} No cached scan results found. Run {} first.",
            "Error:".red().bold(),
            "repo-radar scan".cyan().bold(),
        );
        return Ok(());
    }

    // Load the most recent usable scan, skipping runs where every source failed.
    let latest = &scans[0];
    let results = drop_ignored_cached(store.load(&latest.id).into_diagnostic()?, &config);
    info!(id = %latest.id, count = results.len(), "loaded cached scan results");

    let output_dir = output
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| config.reporter.output_dir.clone());

    let reporter = match format {
        "json" => ReporterAdapter::Json(JsonReporter::new(output_dir.clone())),
        "console" => ReporterAdapter::Console(ConsoleReporter::new()),
        _ => ReporterAdapter::Markdown(MarkdownReporter::new(output_dir.clone())),
    };

    reporter.report(&results).await.into_diagnostic()?;

    println!(
        "{} Report generated ({} format, {} results) in {}",
        "Done:".green().bold(),
        format.bold(),
        results.len().to_string().bold(),
        output_dir.display(),
    );

    Ok(())
}

async fn handle_serve(
    config_path_override: Option<&std::path::Path>,
    port: u16,
    host: &str,
) -> Result<()> {
    let config = load_config(config_path_override).into_diagnostic()?;
    info!("config loaded for web server");

    let scan_store = std::sync::Arc::new(repo_radar::infra::scan_store::ScanResultStore::new(
        config.general.data_dir.join("results"),
    ));

    // Pre-load the most recent scan results so the dashboard shows data on startup
    let cached_results = match scan_store.load_latest() {
        Ok(Some(results)) => {
            info!(
                count = results.len(),
                "loaded cached scan results for dashboard"
            );
            Some(drop_ignored_cached(results, &config))
        }
        Ok(None) => {
            info!("no cached scan results found");
            None
        }
        Err(e) => {
            tracing::warn!(%e, "failed to load cached scan results");
            None
        }
    };

    let (progress_tx, _) = tokio::sync::broadcast::channel(64);
    let state = AppState {
        config,
        scan_status: std::sync::Arc::new(tokio::sync::Mutex::new(
            repo_radar::adapters::web::state::ScanStatus::default(),
        )),
        last_results: std::sync::Arc::new(tokio::sync::RwLock::new(cached_results)),
        progress_tx,
        scan_store,
    };

    let app = web::router(state);
    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .into_diagnostic()?;

    println!("{} Listening on http://{addr}", "Serve:".green().bold());

    axum::serve(listener, app).await.into_diagnostic()?;

    Ok(())
}

async fn handle_diff(
    config_path_override: Option<&std::path::Path>,
    scan_a_id: Option<&str>,
    scan_b_id: Option<&str>,
) -> Result<()> {
    use repo_radar::domain::diff::compute_diff;

    let config = load_config(config_path_override).into_diagnostic()?;
    let store = repo_radar::infra::scan_store::ScanResultStore::new(
        config.general.data_dir.join("results"),
    );

    let all_scans = store.list().into_diagnostic()?;
    let scans = store.list_usable().into_diagnostic()?;

    if scans.len() < 2 && scan_a_id.is_none() && scan_b_id.is_none() {
        eprintln!(
            "{} Need at least 2 saved scans to diff. Run {} first.",
            "Error:".red().bold(),
            "repo-radar scan".cyan().bold(),
        );
        return Ok(());
    }

    // Resolve IDs — default: second-latest vs latest usable scans (newest-first)
    let meta_b = if let Some(id) = scan_b_id {
        all_scans
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .ok_or_else(|| miette::miette!("scan not found: {id}"))?
    } else {
        scans[0].clone()
    };

    let meta_a = if let Some(id) = scan_a_id {
        all_scans
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .ok_or_else(|| miette::miette!("scan not found: {id}"))?
    } else {
        scans[1].clone()
    };

    let results_a = store.load(&meta_a.id).into_diagnostic()?;
    let results_b = store.load(&meta_b.id).into_diagnostic()?;

    let diff = compute_diff(meta_a.clone(), meta_b.clone(), &results_a, &results_b);

    // ── Header ──────────────────────────────────────────────────────────────
    println!(
        "\n{} {} → {}",
        "Scan diff:".bold().cyan(),
        meta_a.id.dimmed(),
        meta_b.id.dimmed(),
    );
    println!(
        "  {} {} new  {} removed  {} changed  {} unchanged\n",
        "Summary:".bold(),
        diff.new_repos.len().to_string().green().bold(),
        diff.removed_repos.len().to_string().red().bold(),
        diff.changed_repos.len().to_string().yellow().bold(),
        diff.unchanged_count.to_string().dimmed(),
    );

    // ── New repos ────────────────────────────────────────────────────────────
    if !diff.new_repos.is_empty() {
        println!("{}", "New Repositories:".green().bold());
        for r in &diff.new_repos {
            let c = &r.analysis.candidate;
            println!(
                "  {} {}/{} (relevance: {:.0}%)",
                "+".green().bold(),
                c.owner.white(),
                c.repo_name.white(),
                r.overall_relevance * 100.0,
            );
        }
        println!();
    }

    // ── Removed repos ────────────────────────────────────────────────────────
    if !diff.removed_repos.is_empty() {
        println!("{}", "Removed Repositories:".red().bold());
        for r in &diff.removed_repos {
            let c = &r.analysis.candidate;
            println!(
                "  {} {}/{} (was: {:.0}%)",
                "-".red().bold(),
                c.owner.dimmed(),
                c.repo_name.dimmed(),
                r.overall_relevance * 100.0,
            );
        }
        println!();
    }

    // ── Changed repos ────────────────────────────────────────────────────────
    if !diff.changed_repos.is_empty() {
        println!("{}", "Changed Repositories:".yellow().bold());
        for repo_diff in &diff.changed_repos {
            let c = &repo_diff.result.analysis.candidate;
            let delta_str = if repo_diff.score_delta >= 0.0 {
                format!("+{:.1}%", repo_diff.score_delta * 100.0)
                    .green()
                    .bold()
                    .to_string()
            } else {
                format!("{:.1}%", repo_diff.score_delta * 100.0)
                    .red()
                    .bold()
                    .to_string()
            };
            println!(
                "  ~ {}/{} score: {delta_str}",
                c.owner.white(),
                c.repo_name.white(),
            );
            if !repo_diff.new_ideas.is_empty() {
                for idea in &repo_diff.new_ideas {
                    println!("      {} {}", "idea:".cyan(), idea);
                }
            }
        }
        println!();
    }

    Ok(())
}

async fn handle_compare(
    config_path_override: Option<&std::path::Path>,
    source: &str,
    target: &str,
    force: bool,
    output: Option<&std::path::Path>,
) -> Result<()> {
    let config = load_config(config_path_override).into_diagnostic()?;
    info!("config loaded for compare command");

    // -- Initialize shared components ------------------------------------------
    let kb_db_path = config.kb.db_path.clone();
    let kb = SqliteKb::open(&kb_db_path).into_diagnostic()?;

    let llm_analyzer = LlmKbAnalyzer::new(
        config.kb.llm_gateway_url.clone(),
        config.kb.llm_model.clone(),
        config.kb.llm_auth_token.clone(),
    );
    let compare_service = LlmCompareService::new(
        config.kb.llm_gateway_url.clone(),
        config.kb.llm_model.clone(),
        config.kb.llm_auth_token.clone(),
    );
    let fetcher = GithubReadmeFetcher::new(config.general.github_token.clone());

    // -- A) Resolve SOURCE repo (always GitHub) --------------------------------
    let source_analysis = {
        let ctx = fetcher
            .fetch(source)
            .await
            .into_diagnostic()
            .map_err(|e| miette::miette!("fetching source repo {source}: {e}"))?;

        let needs = if force {
            true
        } else {
            kb.needs_analysis(&ctx.owner, &ctx.repo_name, ctx.pushed_at)
                .into_diagnostic()?
        };

        if needs {
            info!(repo = %format!("{}/{}", ctx.owner, ctx.repo_name), "analyzing source repo");
            let mut analysis = llm_analyzer
                .analyze(&ctx.context, &ctx.owner, &ctx.repo_name)
                .await
                .into_diagnostic()?;
            analysis.is_own = false;
            analysis.owner = ctx.owner.clone();
            analysis.repo_name = ctx.repo_name.clone();
            analysis.pushed_at = ctx.pushed_at;
            kb.upsert(&analysis).into_diagnostic()?;
            analysis
        } else {
            let id = format!("{}/{}", ctx.owner, ctx.repo_name);
            kb.get(&id).into_diagnostic()?.ok_or_else(|| {
                miette::miette!("source repo {id} not found in KB after cache check")
            })?
        }
    };

    // -- B) Resolve TARGET repo (local path or GitHub URL) --------------------
    let target_analysis = {
        // Detect GitHub URL or owner/repo shorthand vs local path
        let is_github = target.starts_with("https://")
            || target.starts_with("http://")
            || (target.contains('/')
                && !target.contains(std::path::MAIN_SEPARATOR)
                && !std::path::Path::new(target).exists());

        if is_github {
            let ctx = fetcher
                .fetch(target)
                .await
                .into_diagnostic()
                .map_err(|e| miette::miette!("fetching target repo {target}: {e}"))?;

            let needs = if force {
                true
            } else {
                kb.needs_analysis(&ctx.owner, &ctx.repo_name, ctx.pushed_at)
                    .into_diagnostic()?
            };

            if needs {
                info!(repo = %format!("{}/{}", ctx.owner, ctx.repo_name), "analyzing target repo (github)");
                let mut analysis = llm_analyzer
                    .analyze(&ctx.context, &ctx.owner, &ctx.repo_name)
                    .await
                    .into_diagnostic()?;
                analysis.is_own = true;
                analysis.owner = ctx.owner.clone();
                analysis.repo_name = ctx.repo_name.clone();
                analysis.pushed_at = ctx.pushed_at;
                kb.upsert(&analysis).into_diagnostic()?;
                analysis
            } else {
                let id = format!("{}/{}", ctx.owner, ctx.repo_name);
                kb.get(&id).into_diagnostic()?.ok_or_else(|| {
                    miette::miette!("target repo {id} not found in KB after cache check")
                })?
            }
        } else {
            // Local path
            let local_path = std::path::PathBuf::from(target);
            if !local_path.exists() {
                return Err(miette::miette!("target path does not exist: {target}"));
            }

            // Derive owner/repo_name from path
            let repo_name = local_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_owned();
            let owner = "local".to_owned();
            let id = format!("local/{repo_name}");

            // Get pushed_at from git log
            let pushed_at = tokio::process::Command::new("git")
                .args(["-C", target, "log", "-1", "--format=%cI"])
                .output()
                .await
                .ok()
                .and_then(|out| {
                    if out.status.success() {
                        String::from_utf8(out.stdout).ok()
                    } else {
                        None
                    }
                })
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
                .map(|dt| dt.with_timezone(&chrono::Utc));

            let needs = if force {
                true
            } else {
                kb.needs_analysis(&owner, &repo_name, pushed_at)
                    .into_diagnostic()?
            };

            if needs {
                // Run repoforge export to get context
                let repoforge_path = config
                    .analyzer
                    .repoforge_path
                    .clone()
                    .unwrap_or_else(|| std::path::PathBuf::from("repoforge"));
                let timeout_secs = config.analyzer.timeout_secs;
                let runner = RepoforgeRunner::new(
                    repoforge_path,
                    std::time::Duration::from_secs(timeout_secs),
                );
                info!(path = %local_path.display(), "running repoforge export on target");
                let context = runner
                    .export(&local_path)
                    .await
                    .into_diagnostic()
                    .map_err(|e| miette::miette!("repoforge export failed for {target}: {e}"))?;

                let mut analysis = llm_analyzer
                    .analyze(&context, &owner, &repo_name)
                    .await
                    .into_diagnostic()?;
                analysis.is_own = true;
                analysis.owner = owner.clone();
                analysis.repo_name = repo_name.clone();
                analysis.pushed_at = pushed_at;
                analysis.url = format!("file://{}", local_path.display());
                kb.upsert(&analysis).into_diagnostic()?;
                analysis
            } else {
                kb.get(&id).into_diagnostic()?.ok_or_else(|| {
                    miette::miette!("target repo {id} not found in KB after cache check")
                })?
            }
        }
    };

    // -- D) Compare and format output ------------------------------------------
    let result = compare_service
        .compare(&source_analysis, &target_analysis)
        .await
        .into_diagnostic()?;

    let mut markdown = format!("# Ideas: {} → {}\n\n", result.source_id, result.target_id);

    for idea in &result.ideas {
        markdown.push_str(&format!(
            "## {}\n**Effort**: {} | **Impact**: {}\n\n{}\n\n---\n\n",
            idea.title, idea.effort, idea.impact, idea.description
        ));
    }

    println!("{markdown}");

    if let Some(out_path) = output {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await.into_diagnostic()?;
        }
        tokio::fs::write(out_path, &markdown)
            .await
            .into_diagnostic()?;
        println!(
            "{} Written to {}",
            "Output:".cyan().bold(),
            out_path.display()
        );
    }

    Ok(())
}

async fn handle_ingest(
    config_path_override: Option<&std::path::Path>,
    source_label: &str,
    input: &str,
    kb_path_override: Option<std::path::PathBuf>,
    flags: BotFlags,
) -> Result<()> {
    flags.validate().map_err(|e| miette::miette!("{e}"))?;
    let config = load_config(config_path_override).into_diagnostic()?;
    info!(source = source_label, "ingest started");

    const MAX_INGEST_BYTES: usize = 10 * 1024 * 1024;
    let raw = if input == "-" {
        use std::io::Read;
        let mut buf = Vec::new();
        std::io::stdin()
            .take((MAX_INGEST_BYTES as u64) + 1)
            .read_to_end(&mut buf)
            .into_diagnostic()?;
        if buf.len() > MAX_INGEST_BYTES {
            return Err(miette::miette!(
                "ingest input exceeds {MAX_INGEST_BYTES} bytes"
            ));
        }
        String::from_utf8(buf).map_err(|e| miette::miette!("ingest input is not UTF-8: {e}"))?
    } else {
        let meta = tokio::fs::metadata(input).await.into_diagnostic()?;
        if meta.len() > MAX_INGEST_BYTES as u64 {
            return Err(miette::miette!(
                "ingest input exceeds {MAX_INGEST_BYTES} bytes"
            ));
        }
        tokio::fs::read_to_string(input).await.into_diagnostic()?
    };

    let entries = parse_ingest_input(&raw, source_label).into_diagnostic()?;
    info!(count = entries.len(), "ingest entries parsed");

    let seen_path = config.general.data_dir.join("seen.json");
    let seen = SeenStore::load(&seen_path).into_diagnostic()?;
    let seen_before = seen.urls();

    let filter = if config.general.github_token.is_some() {
        let cache_dir = config
            .cache
            .cache_dir
            .clone()
            .unwrap_or_else(|| config.general.data_dir.join("cache"));
        let cache_path = cache_dir.join("repo_metadata.json");
        let cache_ttl = std::time::Duration::from_secs(config.cache.ttl_secs);
        let repo_cache = RepoCache::load(&cache_path, cache_ttl).into_diagnostic()?;
        let gh_filter = GitHubMetadataFilter::new(
            config.filter.clone(),
            config.general.github_token.as_deref(),
            Some(repo_cache),
            config.cache.rate_limit_threshold,
        )
        .into_diagnostic()?;
        FilterAdapter::Hybrid {
            github: Box::new(gh_filter),
            passthrough: PassThroughFilter,
        }
    } else {
        FilterAdapter::PassThrough(PassThroughFilter)
    };

    let analyzer = AnalyzerAdapter::Noop(NoopAnalyzer);
    let crossref = if let Some(ref username) = config.crossref.github_username {
        let gh_crossref =
            GitHubCrossRef::new(username.clone(), config.general.github_token.as_deref())
                .into_diagnostic()?
                .with_extra_own(merged_own_repos(Vec::new(), &config));
        CrossRefAdapter::GitHub(Box::new(gh_crossref))
    } else if !config.own_projects.is_empty() {
        CrossRefAdapter::OwnProjects(OwnProjectsCrossRef::new(merged_own_repos(
            Vec::new(),
            &config,
        )))
    } else {
        CrossRefAdapter::Noop(NoopCrossRef)
    };

    let discovered = match &crossref {
        CrossRefAdapter::GitHub(gh) => gh.fetch_own_repos_summary().await.unwrap_or_default(),
        CrossRefAdapter::OwnProjects(_) | CrossRefAdapter::Noop(_) => vec![],
    };
    let own_repos = merged_own_repos(discovered, &config);

    let reporter = ReporterAdapter::Noop(repo_radar::adapters::reporter::NoopReporter);
    let categorizer = CategorizerAdapter::Keyword(KeywordCategorizer::new());
    let source = ingest_source(entries, source_label);

    // Ingest is a collector path: keep every enriched candidate instead of
    // applying the scan-time deep-analysis top-N cutoff.
    let mut ingest_analyzer = config.analyzer.clone();
    ingest_analyzer.deep_analysis_top_n = 0;

    let mut pipeline = Pipeline::new(
        source,
        filter,
        categorizer,
        analyzer,
        crossref,
        reporter,
        seen,
        None,
    )
    .with_analyzer_config(ingest_analyzer)
    .with_own_repos(own_repos)
    .with_persist_seen(flags.persist_seen_in_pipeline());

    let (report, results) = pipeline.run().await.into_diagnostic()?;

    let kb_path = resolve_kb_path(&config, kb_path_override.as_deref());
    let kb = SqliteKb::open(&kb_path).into_diagnostic()?;
    persist_results_to_kb(&kb, &results);

    let cached = filter_ignored_results(results, Some(&kb), flags.only_new)
        .map_err(|e| miette::miette!("{e}"))?;
    let ranked = apply_bot_ranking(cached, &flags, &seen_before, Some(&kb))
        .map_err(|e| miette::miette!("{e}"))?;

    if flags.should_mark_ranked_seen() {
        let seen_path = config.general.data_dir.join("seen.json");
        let mut seen = SeenStore::load(&seen_path).into_diagnostic()?;
        mark_results_seen(&mut seen, &ranked);
        seen.save().into_diagnostic()?;
    }

    if flags.wants_stdout() || flags.format.is_none() {
        let format = flags.output_format("json");
        let rendered = render_stdout_with_sources(&ranked, format, &report.source_status)
            .map_err(|e| miette::miette!("{e}"))?;
        println!("{rendered}");
        eprintln!("Ingest complete: {report}");
    }

    Ok(())
}

fn persist_failed_scan_results(
    config: &repo_radar::config::AppConfig,
    status: &repo_radar::domain::source::SourceFetchStatus,
) {
    let store = repo_radar::infra::scan_store::ScanResultStore::new(
        config.general.data_dir.join("results"),
    );
    if let Err(e) = store.save_with_sources(&[], &status.sources_ok, &status.sources_failed) {
        eprintln!(
            "{} Failed to cache scan failure history: {e}",
            "Warning:".yellow().bold()
        );
    } else {
        info!(
            failed = status.sources_failed.len(),
            "scan failure history cached"
        );
    }
}

fn handle_mark_seen(
    config_path_override: Option<&std::path::Path>,
    urls: &[String],
    input: Option<&str>,
) -> Result<()> {
    let config = load_config(config_path_override).into_diagnostic()?;
    let mut collected: Vec<String> = urls.to_vec();

    if let Some(input) = input {
        const MAX_MARK_SEEN_BYTES: usize = 10 * 1024 * 1024;
        let raw = if input == "-" {
            use std::io::Read;
            let mut buf = Vec::new();
            std::io::stdin()
                .take((MAX_MARK_SEEN_BYTES as u64) + 1)
                .read_to_end(&mut buf)
                .into_diagnostic()?;
            if buf.len() > MAX_MARK_SEEN_BYTES {
                return Err(miette::miette!(
                    "mark-seen input exceeds {MAX_MARK_SEEN_BYTES} bytes"
                ));
            }
            String::from_utf8(buf)
                .map_err(|e| miette::miette!("mark-seen input is not UTF-8: {e}"))?
        } else {
            std::fs::read_to_string(input).into_diagnostic()?
        };
        for line in raw.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                collected.push(trimmed.to_string());
            }
        }
    }

    if collected.is_empty() {
        return Err(miette::miette!(
            "mark-seen requires at least one URL argument or --input"
        ));
    }

    let mut invalid = Vec::new();
    let mut valid = Vec::new();
    for url in collected {
        if repo_radar::infra::url_norm::normalize_repo_url(&url).is_some() {
            valid.push(url);
        } else {
            invalid.push(url);
        }
    }
    if !invalid.is_empty() {
        return Err(miette::miette!(
            "mark-seen URL is not a valid URL: {}",
            invalid.join(", ")
        ));
    }

    let seen_path = config.general.data_dir.join("seen.json");
    let store = SeenStore::merge_urls(&seen_path, &valid).into_diagnostic()?;
    println!(
        "Marked {} URL(s) as seen ({} total)",
        valid.len(),
        store.len()
    );
    Ok(())
}

fn handle_feedback(
    config_path_override: Option<&std::path::Path>,
    url: &str,
    useful: bool,
    ignore: bool,
    note: Option<&str>,
    kb_path_override: Option<std::path::PathBuf>,
) -> Result<()> {
    if useful == ignore {
        return Err(miette::miette!(
            "feedback requires exactly one of --useful or --ignore"
        ));
    }
    if repo_radar::infra::url_norm::normalize_repo_url(url).is_none() {
        return Err(miette::miette!("feedback URL is not a valid URL: {url}"));
    }

    let config = load_config(config_path_override).into_diagnostic()?;
    let kb_path = resolve_kb_path(&config, kb_path_override.as_deref());
    let kb = SqliteKb::open(&kb_path).into_diagnostic()?;

    let verdict = if useful {
        FeedbackVerdict::Useful
    } else {
        FeedbackVerdict::Ignore
    };

    let (topics, source_name) = kb.lookup_candidate_signals(url).into_diagnostic()?;

    let record = kb
        .record_feedback(url, verdict, note, &topics, source_name.as_deref())
        .into_diagnostic()?;

    println!(
        "Recorded {} feedback for {}",
        record.verdict.as_str(),
        record.url
    );
    Ok(())
}
