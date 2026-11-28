mod analyze;
mod api;
mod backup;
mod cache;
mod clean;
mod comments;
mod config;
mod crawler;
mod db;
mod discovery;
mod export;
mod feed;
mod fulltext;
mod html;
mod http;
mod logging;
mod profile;
mod readers;
mod rich;
mod seo;
mod sources;
mod stats;
mod status;
mod translate;
mod util;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use axum::Router;
use axum::middleware::{from_fn, from_fn_with_state};
use clap::{Parser, Subcommand};
use tower::ServiceBuilder;
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

use crate::api::{AppState, DirectoryInfo};
use crate::cache::ResponseCache;
use crate::config::Config;
use crate::crawler::Crawler;

#[derive(Parser)]
#[command(about = "blogScroll (博客瀑布): an RSS waterfall for blog webrings")]
struct Cli {
    #[arg(short, long, env = "FEED_CONFIG", default_value = "config.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the API and frontend, and crawl in the background (default).
    Serve {
        /// Only serve; do not crawl.
        #[arg(long)]
        no_crawl: bool,
    },
    /// Fetch the blog directories once and apply [policy].
    Sync,
    /// List the feeds readers added themselves (设置 → 来源 → 我添加的来源)
    /// and how crawling them goes; the same table as readers.md in the backup.
    Readers,
    /// How crawling goes, from the database: when feeds were last read, how
    /// many fail and why, the directories, the backup (Markdown; the crawl
    /// workflow puts it on each run's page).
    Status,
    /// Crawl on and on without serving: feeds as they fall due, profiles,
    /// the daily directory sync, and a backup every `[backup] every_hours`.
    /// For a second machine that crawls more often than the scheduled runs;
    /// what it backs up is merged by every other crawler (and the site).
    Watch {
        /// Instead of `[backup] git_dir`.
        #[arg(long)]
        git_dir: Option<PathBuf>,
        /// Instead of `[backup] remote`.
        #[arg(long)]
        remote: Option<String>,
        /// Hours between backups, instead of `[backup] every_hours`.
        #[arg(long)]
        backup_hours: Option<u32>,
    },
    /// Crawl due feeds once.
    Crawl {
        /// Maximum number of blogs to crawl (per round with --all).
        #[arg(long, default_value_t = 50)]
        limit: i64,
        /// Crawl just this blog id, due or not.
        #[arg(long)]
        blog: Option<i64>,
        /// Crawl just these blogs, due or not: addresses (`example.com/blog`)
        /// or feed addresses, separated by commas (a refresh asked for on
        /// the site, or readers' new feeds).
        #[arg(long)]
        sites: Option<String>,
        /// Sync the directories first if a day has passed (for scheduled runs).
        #[arg(long)]
        sync: bool,
        /// Keep going until nothing is due, or until --max-minutes.
        #[arg(long)]
        all: bool,
        /// Time budget for --all; the round in progress is finished, then it stops.
        #[arg(long, default_value_t = 90)]
        max_minutes: u64,
        /// Try again now the blogs waiting after errors (403, timeouts, ...),
        /// and search again for feeds where the search failed; not those that
        /// asked us to wait (429, 503).
        #[arg(long)]
        retry: bool,
    },
    /// Refresh blog profiles and comment counts that are due (normally done
    /// by `serve` in the background).
    Enrich {
        /// Blogs per round.
        #[arg(long, default_value_t = 200)]
        limit: i64,
        /// Keep going until nothing is due.
        #[arg(long)]
        all: bool,
        /// Re-read just this blog's profile now, due or not (after its author
        /// changed their site, or the way profiles are read changed).
        #[arg(long)]
        blog: Option<i64>,
        /// Re-read every blog's profile now, due or not (after the way
        /// profiles are read changed). Stopped halfway, run it again.
        #[arg(long)]
        force: bool,
    },
    /// Translate English excerpts into Chinese now (normally done by `serve`
    /// and `crawl --all`), until none are left; needs `[translate] enabled`.
    Translate {
        /// Stop after this long.
        #[arg(long, default_value_t = 30)]
        max_minutes: u64,
    },
    /// Recompute keywords, tags, categories and related-post vectors for every post
    /// (normally done by `serve` every few hours, and before `export`).
    Analyze,
    /// Write a text snapshot of everything crawled into `[backup] git_dir`,
    /// commit it if anything changed, and push (normally done by `serve`
    /// every `every_hours`).
    Backup {
        /// Instead of `[backup] git_dir` (e.g. a temporary directory in CI).
        #[arg(long)]
        git_dir: Option<PathBuf>,
        /// Instead of `[backup] remote`.
        #[arg(long)]
        remote: Option<String>,
        /// Commit even if the snapshot has far fewer blogs or posts than the last one.
        #[arg(long)]
        allow_shrink: bool,
    },
    /// Merge a backup snapshot directory into the database (an empty one is
    /// filled): blogs and posts it lacks, newer profiles, feeds found elsewhere.
    Restore {
        /// The backup repository's working copy.
        #[arg(long)]
        from: PathBuf,
    },
    /// Write the site's data as static JSON (for GitHub Pages and similar).
    Export {
        /// Output directory, e.g. ../frontend/dist/data
        #[arg(long)]
        out: PathBuf,
        /// Newest posts included in the feed.
        #[arg(long, default_value_t = 3000)]
        feed_posts: usize,
        #[arg(long, default_value_t = 500)]
        shard_size: usize,
        /// The site's public address, e.g. https://you.github.io/blogScroll:
        /// also write pages for search engines (and a sitemap) next to --out.
        #[arg(long)]
        site_url: Option<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let cfg = Arc::new(Config::load(&cli.config)?);
    let long_running = matches!(cli.command, None | Some(Command::Serve { .. } | Command::Watch { .. }));
    let _log_guard = logging::init(&cfg.log, long_running);
    if !cli.config.exists() {
        tracing::warn!(path = %cli.config.display(), "config file not found, using defaults");
    }
    let pool = db::connect(&cfg.database.path).await.context("opening database")?;
    // Before anything writes to the (empty) database.
    let merge_opts = backup::MergeOptions {
        refresh_secs: cfg.crawler.refresh_secs as i64,
        discovery_retry_secs: cfg.crawler.discovery_retry_secs as i64,
    };
    if let Some(Command::Restore { from }) = &cli.command {
        let s = backup::restore(&pool, from, &merge_opts).await?;
        println!(
            "merged {} blogs and {} posts from {}: {} blogs and {} posts were new here, {} blogs updated",
            s.blogs,
            s.posts,
            from.display(),
            s.blogs_added,
            s.posts_added,
            s.blogs_updated
        );
        pool.close().await;
        return Ok(());
    }
    db::apply_policy(&pool, &cfg).await?;

    let directories = sources::enabled(&cfg, &pool);
    let dir_info: Vec<DirectoryInfo> = directories
        .iter()
        // Readers' own feeds are not a source the site shows.
        .filter(|d| d.id() != db::READERS)
        .map(|d| DirectoryInfo {
            id: d.id(),
            name: d.name(),
            homepage: d.homepage(),
            tag_labels: d.tag_labels(),
        })
        .collect();
    let crawler = Arc::new(Crawler::new(
        pool.clone(),
        cfg.clone(),
        directories,
        Box::new(fulltext::ArticleExtractor),
    )?);

    crawler.sync_local_directories().await?;

    match cli.command.unwrap_or(Command::Serve { no_crawl: false }) {
        Command::Sync => crawler.sync_directories().await?,
        Command::Readers => print!("{}", sources::readers::report(&pool).await?),
        Command::Status => print!("{}", status::report(&pool, &dir_info).await?),
        Command::Watch {
            git_dir,
            remote,
            backup_hours,
        } => {
            let mut b = cfg.backup.clone();
            b.git_dir = git_dir.or(b.git_dir);
            b.remote = remote.or(b.remote);
            b.every_hours = backup_hours.unwrap_or(b.every_hours);
            if b.git_dir.is_some() && b.every_hours > 0 {
                tokio::spawn(backup::run_periodically(pool.clone(), b, merge_opts));
            } else {
                tracing::warn!("no [backup] git_dir: crawling without backing up");
            }
            crawler.catch_up_on_new_rules().await?;
            tokio::select! {
                _ = crawler.clone().run() => {}
                _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
            }
        }
        Command::Crawl {
            limit,
            blog,
            sites,
            sync,
            all,
            max_minutes,
            retry,
        } => {
            if sync {
                crawler.sync_directories_if_due().await?;
            }
            crawler.catch_up_on_new_rules().await?;
            if retry {
                let n = crawler.retry_failed().await?;
                println!("retrying {n} blogs that failed");
            }
            let stats = match (blog, sites) {
                (Some(id), _) => {
                    let blog = db::blog_by_id(&pool, id).await?.context("no such blog")?;
                    crawler.crawl_blogs(vec![blog]).await
                }
                (None, Some(sites)) => {
                    let mut blogs = Vec::new();
                    for site in sites.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        match db::blog_by_site_or_feed(&pool, site).await? {
                            Some(b) if !blogs.iter().any(|x: &db::BlogRow| x.id == b.id) => blogs.push(b),
                            Some(_) => {}
                            None => tracing::warn!(site, "no such blog"),
                        }
                    }
                    crawler.crawl_blogs(blogs).await
                }
                (None, None) if all => {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(max_minutes * 60);
                    crawler.crawl_until_done(limit, deadline).await?
                }
                (None, None) => crawler.crawl_due(limit).await?,
            };
            println!("{stats:#?}");
        }
        Command::Enrich { blog: Some(id), .. } => {
            let blog = db::blog_by_id(&pool, id).await?.context("no such blog")?;
            crawler.refresh_profile_now(&blog).await?;
            println!("refreshed the profile of {} ({})", blog.name, blog.homepage_url);
        }
        Command::Enrich { force: true, limit, .. } => {
            let start = crate::util::now();
            let mut total = 0;
            loop {
                let n = crawler.refresh_profiles_before(start, limit).await?;
                if n == 0 {
                    break;
                }
                total += n;
                tracing::info!(done = total, "profiles re-read");
            }
            println!("re-read {total} profiles");
        }
        Command::Enrich { limit, all, .. } => {
            let mut total = 0;
            loop {
                let n = crawler.enrich_due(limit).await?;
                total += n;
                if n == 0 || !all {
                    break;
                }
            }
            println!("refreshed {total} blogs");
        }
        Command::Translate { max_minutes } => {
            anyhow::ensure!(
                cfg.translate.enabled,
                "translation is off: set [translate] enabled = true"
            );
            let budget = std::time::Duration::from_secs(max_minutes.saturating_mul(60));
            // An absurd --max-minutes means no limit, not an overflow.
            let deadline = std::time::Instant::now()
                .checked_add(budget)
                .unwrap_or_else(|| std::time::Instant::now() + std::time::Duration::from_secs(365 * 86400));
            let p = crawler.translate_until(deadline).await?;
            println!("{p:#?}");
        }
        Command::Analyze => {
            let s = analyze::retag_all(&pool).await?;
            println!("{s:#?}");
        }
        Command::Backup {
            git_dir,
            remote,
            allow_shrink,
        } => {
            let mut b = cfg.backup.clone();
            b.git_dir = git_dir.or(b.git_dir);
            b.remote = remote.or(b.remote);
            b.allow_shrink |= allow_shrink;
            let o = backup::backup(&pool, &b, &merge_opts).await?;
            println!("{o:#?}");
        }
        Command::Restore { .. } => unreachable!("handled above"),
        Command::Export {
            out,
            feed_posts,
            shard_size,
            site_url,
        } => {
            let s = analyze::retag_all(&pool).await?;
            println!("analyzed {} posts", s.posts);
            stats::refresh_heat(&pool).await?;
            let state = AppState {
                pool: pool.clone(),
                site_name: cfg.server.site_name.clone(),
                directories: Arc::new(dir_info),
                maintainer: cfg.server.maintainer.clone(),
                columns: cfg.server.columns,
                repo: cfg.server.repo.clone(),
                repo_config: cfg.server.repo_config.clone(),
            };
            let opts = export::ExportOptions {
                feed_posts,
                shard_size,
                site_url,
                site_name: cfg.server.site_name.clone(),
            };
            let s = export::export(api::router(state), &pool, &out, &opts).await?;
            println!(
                "exported {} posts in {} shards and {} blogs to {}",
                s.feed_posts,
                s.feed_shards,
                s.blogs,
                out.display()
            );
        }
        Command::Serve { no_crawl } => {
            if no_crawl {
                let pool = pool.clone();
                tokio::spawn(async move {
                    if let Err(e) = analyze::retag_all(&pool).await {
                        tracing::warn!(error = %e, "retag failed");
                    }
                });
            } else {
                crawler.catch_up_on_new_rules().await?;
                tokio::spawn(crawler.clone().run());
            }
            if cfg.backup.git_dir.is_some() && cfg.backup.every_hours > 0 {
                tokio::spawn(backup::run_periodically(pool.clone(), cfg.backup.clone(), merge_opts));
            }
            let state = AppState {
                pool: pool.clone(),
                site_name: cfg.server.site_name.clone(),
                directories: Arc::new(dir_info),
                maintainer: cfg.server.maintainer.clone(),
                columns: cfg.server.columns,
                repo: cfg.server.repo.clone(),
                repo_config: cfg.server.repo_config.clone(),
            };
            if let Err(e) = readers::prune(&pool).await {
                tracing::warn!(error = %e, "pruning old sync copies failed");
            }
            // Heat from what readers do, hourly.
            let heat_pool = pool.clone();
            tokio::spawn(async move {
                loop {
                    if let Err(e) = stats::refresh_heat(&heat_pool).await {
                        tracing::warn!(error = %e, "heat not recomputed");
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                }
            });
            let cache = Arc::new(ResponseCache::new(cfg.server.api_cache_entries));
            let mut app: Router = api::router(state)
                .route_layer(from_fn_with_state(cache, cache::api_cache))
                // Per reader, so outside the cache.
                .merge(readers::router(
                    pool.clone(),
                    readers::FeedProxy::new(&cfg.crawler.user_agent)?,
                    (!no_crawl).then(|| crawler.clone()),
                ));
            if let Some(dir) = cfg.server.static_dir.as_ref().filter(|d| d.join("index.html").exists()) {
                let spa = ServeDir::new(dir).fallback(ServeFile::new(dir.join("index.html")));
                app = app.fallback_service(ServiceBuilder::new().layer(from_fn(cache::static_headers)).service(spa));
            } else {
                tracing::warn!("frontend not built; serving the API only");
            }
            let app = app.layer(CompressionLayer::new()).layer(TraceLayer::new_for_http());

            let listener = tokio::net::TcpListener::bind(&cfg.server.listen).await?;
            tracing::info!("listening on http://{}", listener.local_addr()?);
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
        }
    }
    // Closing cleanly checkpoints the WAL, leaving a single self-contained file
    // (matters when the database is carried between CI runs).
    pool.close().await;
    Ok(())
}
