use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{FromRow, SqlitePool};

use crate::config::Config;
use crate::feed::ParsedItem;
use crate::http::Validators;
use crate::sources::DirectoryEntry;
use crate::util::site_key;

pub async fn connect(path: &Path) -> anyhow::Result<SqlitePool> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let opts = SqliteConnectOptions::from_str("sqlite:")?
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(10));
    let pool = SqlitePoolOptions::new().max_connections(8).connect_with(opts).await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

#[cfg(test)]
pub async fn connect_memory() -> SqlitePool {
    let opts = SqliteConnectOptions::from_str("sqlite::memory:")
        .unwrap()
        .foreign_keys(true);
    // A single connection: every in-memory connection would be its own database.
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    pool
}

#[derive(Debug, Clone, FromRow)]
pub struct BlogRow {
    pub id: i64,
    pub name: String,
    pub homepage_url: String,
    pub feed_url: Option<String>,
    pub feed_url_origin: Option<String>,
    pub content_policy: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub refresh_secs: i64,
    pub discovery_at: Option<i64>,
    pub failures: i64,
    pub content_hash: Option<String>,
    pub profile_at: Option<i64>,
    pub comment_system: Option<String>,
    pub comments_next_at: i64,
    pub from_feed_meta: bool,
    /// Whether the site may be shown in a frame here; `None` = not known yet.
    pub framable: Option<bool>,
    /// From `[[policy.about]]`: the about page to read, and whether to keep all of it.
    pub about_page: Option<String>,
    pub about_full: bool,
    /// The feed's own image, shown when the blog has no better picture.
    pub icon_url: Option<String>,
}

impl BlogRow {
    pub fn full_text_allowed(&self) -> bool {
        self.content_policy == "full_text"
    }
}

macro_rules! blog_columns {
    () => {
        "id, name, homepage_url, feed_url, feed_url_origin, content_policy, \
         etag, last_modified, refresh_secs, discovery_at, failures, content_hash, \
         profile_at, comment_system, comments_next_at, from_feed_meta, framable, about_page, about_full, icon_url"
    };
}

pub async fn kv_get(pool: &SqlitePool, key: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT value FROM kv WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
}

pub async fn kv_set(pool: &SqlitePool, key: &str, value: &str) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO kv (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
        .bind(key)
        .bind(value)
        .execute(pool)
        .await?;
    Ok(())
}

/// Stores one directory's full member list. Members that disappeared from
/// the list are marked inactive, and each blog's `active` flag is recomputed
/// from all directories it belongs to. With `fill_in` (`Directory::fills_in`),
/// a blog the site already has keeps its name, address and feed, and only
/// gains what it lacks.
pub async fn save_directory(
    pool: &SqlitePool,
    directory: &str,
    fill_in: bool,
    entries: &[DirectoryEntry],
    refresh_secs: i64,
    now: i64,
) -> sqlx::Result<usize> {
    let mut tx = pool.begin().await?;
    let mut saved = 0;
    for e in entries {
        let Some(key) = site_key(e.homepage.as_str()) else {
            continue;
        };
        let feed = e.feed_url.as_ref().map(|u| u.to_string());
        let blog_id: i64 = sqlx::query_scalar(
            "INSERT INTO blogs (site_key, name, homepage_url, feed_url, feed_url_origin, refresh_secs, created_at, updated_at,
                                kind, from_feed_meta)
             VALUES (?1, ?2, ?3, ?4, CASE WHEN ?4 IS NULL THEN NULL ELSE 'directory' END, ?5, ?6, ?6, ?7, ?8)
             ON CONFLICT(site_key) DO UPDATE SET
                name = CASE WHEN ?8 OR ?9 THEN blogs.name ELSE excluded.name END,
                homepage_url = CASE WHEN ?8 OR ?9 THEN blogs.homepage_url ELSE excluded.homepage_url END,
                from_feed_meta = CASE WHEN ?9 THEN blogs.from_feed_meta ELSE ?8 END,
                kind = CASE WHEN ?9 THEN COALESCE(blogs.kind, excluded.kind) ELSE COALESCE(excluded.kind, blogs.kind) END,
                feed_url = CASE WHEN excluded.feed_url IS NOT NULL AND blogs.feed_url_origin IS NOT 'manual'
                                     AND NOT (?9 AND blogs.feed_url IS NOT NULL)
                                THEN excluded.feed_url ELSE blogs.feed_url END,
                feed_url_origin = CASE WHEN excluded.feed_url IS NOT NULL AND blogs.feed_url_origin IS NOT 'manual'
                                            AND NOT (?9 AND blogs.feed_url IS NOT NULL)
                                       THEN 'directory' ELSE blogs.feed_url_origin END,
                updated_at = excluded.updated_at
             RETURNING id",
        )
        .bind(&key)
        .bind(&e.name)
        .bind(e.homepage.as_str())
        .bind(&feed)
        .bind(refresh_secs)
        .bind(now)
        .bind(&e.kind)
        .bind(e.name_from_feed)
        .bind(fill_in)
        .fetch_one(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO directory_entries (directory, external_id, blog_id, status, tags, active, last_seen_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(directory, external_id) DO UPDATE SET
                blog_id = excluded.blog_id, status = excluded.status, tags = excluded.tags,
                active = excluded.active, last_seen_at = excluded.last_seen_at",
        )
        .bind(directory)
        .bind(&e.external_id)
        .bind(blog_id)
        .bind(&e.status)
        .bind(serde_json::to_string(&e.tags).unwrap_or_else(|_| "[]".into()))
        .bind(e.alive)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        sqlx::query("DELETE FROM blog_tags WHERE blog_id = ? AND directory = ?")
            .bind(blog_id)
            .bind(directory)
            .execute(&mut *tx)
            .await?;
        for tag in &e.tags {
            sqlx::query("INSERT OR IGNORE INTO blog_tags (blog_id, directory, tag) VALUES (?, ?, ?)")
                .bind(blog_id)
                .bind(directory)
                .bind(tag)
                .execute(&mut *tx)
                .await?;
        }
        saved += 1;
    }

    sqlx::query("UPDATE directory_entries SET active = 0 WHERE directory = ? AND last_seen_at < ?")
        .bind(directory)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    refresh_listing(&mut tx).await?;
    tx.commit().await?;
    Ok(saved)
}

/// The directory of feeds readers added themselves (sources/readers.rs).
pub const READERS: &str = "readers";

/// Which blogs are listed, from their directory entries: `active` when some
/// directory lists them, `private` when only readers' own feeds do.
pub async fn refresh_listing(conn: &mut sqlx::SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE blogs SET
            active = EXISTS (SELECT 1 FROM directory_entries d WHERE d.blog_id = blogs.id AND d.active = 1),
            private = NOT EXISTS (SELECT 1 FROM directory_entries d
                WHERE d.blog_id = blogs.id AND d.active = 1 AND d.directory <> ?)",
    )
    .bind(READERS)
    .execute(conn)
    .await?;
    Ok(())
}

/// Directories no longer in the config list nothing: their blogs leave the
/// site unless another lists them (entries and posts are kept).
pub async fn retire_directories(pool: &SqlitePool, configured: &[&str]) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query(
        "UPDATE directory_entries SET active = 0
         WHERE active = 1 AND directory NOT IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(configured).unwrap_or_default())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    refresh_listing(&mut tx).await?;
    tx.commit().await?;
    Ok(n)
}

/// Applies `[policy]` from the config: opt-outs, full-text grants and feed overrides.
pub async fn apply_policy(pool: &SqlitePool, cfg: &Config) -> sqlx::Result<()> {
    let keys = |sites: Vec<&String>| -> Vec<String> {
        sites
            .into_iter()
            .filter_map(|s| {
                let k = site_key(s);
                if k.is_none() {
                    tracing::warn!(site = %s, "ignoring unparsable site in [policy]");
                }
                k
            })
            .collect()
    };
    let excluded = keys(cfg.policy.exclude.iter().collect());
    let full_text = keys(cfg.policy.full_text.iter().map(|g| &g.site).collect());
    let embed = keys(cfg.policy.embed_comments.iter().map(|g| &g.site).collect());
    for g in &cfg.policy.full_text {
        tracing::info!(site = %g.site, note = %g.note, "full text allowed");
    }
    let about_settings = cfg.policy.about_settings();
    for a in &about_settings {
        tracing::info!(site = %a.site, note = %a.note, full = a.full, own_text = a.text.is_some(), "about page settings");
    }

    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE blogs SET excluded = 0, content_policy = 'summary', embed_comments = 0")
        .execute(&mut *tx)
        .await?;
    for k in &excluded {
        sqlx::query("UPDATE blogs SET excluded = 1 WHERE site_key = ?")
            .bind(k)
            .execute(&mut *tx)
            .await?;
    }
    for k in &full_text {
        sqlx::query("UPDATE blogs SET content_policy = 'full_text' WHERE site_key = ?")
            .bind(k)
            .execute(&mut *tx)
            .await?;
    }
    for k in &embed {
        sqlx::query("UPDATE blogs SET embed_comments = 1 WHERE site_key = ?")
            .bind(k)
            .execute(&mut *tx)
            .await?;
    }

    // About-page settings. A different page, or a change between excerpt and
    // the whole page, re-reads the profile soon; an own text applies at once.
    let about: Vec<(String, &crate::config::AboutPolicy)> = about_settings
        .iter()
        .filter_map(|a| Some((site_key(&a.site)?, a)))
        .collect();
    let about_keys =
        serde_json::to_string(&about.iter().map(|(k, _)| k).collect::<Vec<_>>()).unwrap_or_else(|_| "[]".into());
    sqlx::query(
        "UPDATE blogs SET about_page = NULL, about_full = 0, about_custom = NULL, about_html = NULL, profile_at = NULL
         WHERE (about_page IS NOT NULL OR about_full = 1 OR about_custom IS NOT NULL)
           AND site_key NOT IN (SELECT value FROM json_each(?))",
    )
    .bind(&about_keys)
    .execute(&mut *tx)
    .await?;
    for (k, a) in &about {
        let text = a.text.as_deref().map(str::trim).filter(|t| !t.is_empty());
        // The right-hand sides all see the row as it was.
        sqlx::query(
            "UPDATE blogs SET
                profile_at = CASE WHEN about_page IS NOT ?1 OR about_full <> ?2 THEN NULL ELSE profile_at END,
                about_html = CASE WHEN ?2 THEN about_html END,
                about_page = ?1, about_full = ?2, about_custom = ?3
             WHERE site_key = ?4",
        )
        .bind(a.url.as_deref())
        .bind(a.full)
        .bind(text)
        .bind(k)
        .execute(&mut *tx)
        .await?;
    }
    // Profile settings: shown instead of what was found, which is kept.
    sqlx::query(
        "UPDATE blogs SET avatar_custom = NULL, description_custom = NULL, social_custom = NULL, tags_custom = NULL
         WHERE avatar_custom IS NOT NULL OR description_custom IS NOT NULL OR social_custom IS NOT NULL
            OR tags_custom IS NOT NULL",
    )
    .execute(&mut *tx)
    .await?;
    for p in &cfg.policy.profile {
        let Some(k) = site_key(&p.site) else {
            tracing::warn!(site = %p.site, "ignoring unparsable site in [[policy.profile]]");
            continue;
        };
        let text = |t: &Option<String>| {
            t.as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        };
        let avatar = text(&p.avatar).filter(|u| {
            let ok = url::Url::parse(u).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
            if !ok {
                tracing::warn!(site = %p.site, avatar = %u, "ignoring an avatar that is not an http(s) URL");
            }
            ok
        });
        let social = p.social.as_ref().map(|links| {
            let links: Vec<_> = links.iter().filter_map(|u| crate::profile::social_link(u)).collect();
            serde_json::to_string(&links).unwrap_or_else(|_| "[]".into())
        });
        let tags = p.tags.as_ref().map(|tags| {
            let tags: Vec<&str> = tags.iter().map(|t| t.trim()).filter(|t| !t.is_empty()).collect();
            serde_json::to_string(&tags).unwrap_or_else(|_| "[]".into())
        });
        tracing::info!(site = %p.site, note = %p.note, "profile settings");
        sqlx::query(
            "UPDATE blogs SET avatar_custom = ?, description_custom = ?, social_custom = ?, tags_custom = ?
             WHERE site_key = ?",
        )
        .bind(avatar)
        .bind(text(&p.description))
        .bind(social)
        .bind(tags)
        .bind(&k)
        .execute(&mut *tx)
        .await?;
    }
    // Withdrawn consent means the stored copies go too.
    sqlx::query("DELETE FROM posts WHERE blog_id IN (SELECT id FROM blogs WHERE excluded = 1)")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE posts SET content_html = NULL, content_source = NULL
         WHERE content_source IS NOT NULL
           AND blog_id IN (SELECT id FROM blogs WHERE content_policy = 'summary')",
    )
    .execute(&mut *tx)
    .await?;

    let override_keys: Vec<(String, &str)> = cfg
        .policy
        .feed_overrides
        .iter()
        .filter_map(|o| Some((site_key(&o.site)?, o.feed.as_str())))
        .collect();
    let manual: Vec<(i64, String)> = sqlx::query_as("SELECT id, site_key FROM blogs WHERE feed_url_origin = 'manual'")
        .fetch_all(&mut *tx)
        .await?;
    for (id, key) in manual {
        if !override_keys.iter().any(|(k, _)| *k == key) {
            reset_feed(&mut tx, id).await?;
        }
    }
    for (key, feed) in &override_keys {
        sqlx::query(
            "UPDATE blogs SET feed_url = ?1, feed_url_origin = 'manual', etag = NULL, last_modified = NULL,
                    next_check_at = 0
             WHERE site_key = ?2 AND feed_url IS NOT ?1",
        )
        .bind(feed)
        .bind(key)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

async fn reset_feed(tx: &mut sqlx::SqliteConnection, id: i64) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE blogs SET feed_url = NULL, feed_url_origin = NULL, etag = NULL, last_modified = NULL,
                discovery_at = NULL, next_check_at = 0
         WHERE id = ?",
    )
    .bind(id)
    .execute(tx)
    .await?;
    Ok(())
}

/// Blogs whose profile or comment counts are due. Only blogs we reached
/// successfully last time; failing sites are left to the feed backoff.
pub async fn due_for_enrich(
    pool: &SqlitePool,
    now: i64,
    profile_every: i64,
    count_every: i64,
    limit: i64,
) -> sqlx::Result<Vec<BlogRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        blog_columns!(),
        " FROM blogs
         WHERE active = 1 AND excluded = 0 AND flagged IS NULL AND failures = 0 AND last_checked_at IS NOT NULL
           AND ((?2 > 0 AND (profile_at IS NULL OR profile_at <= ?1 - ?2))
             OR (?3 > 0 AND comment_system IS NOT NULL AND comments_next_at <= ?1))
         ORDER BY profile_at IS NOT NULL, profile_at, comments_next_at
         LIMIT ?4"
    ))
    .bind(now)
    .bind(profile_every)
    .bind(count_every)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Blogs whose profile was last read before `before` (or never), whether
/// due or not: for re-reading every profile at once.
pub async fn profiles_read_before(pool: &SqlitePool, before: i64, limit: i64) -> sqlx::Result<Vec<BlogRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        blog_columns!(),
        " FROM blogs
         WHERE active = 1 AND excluded = 0 AND flagged IS NULL AND failures = 0 AND last_checked_at IS NOT NULL
           AND (profile_at IS NULL OR profile_at < ?1)
         ORDER BY id
         LIMIT ?2"
    ))
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await
}

pub async fn due_blogs(pool: &SqlitePool, now: i64, limit: i64) -> sqlx::Result<Vec<BlogRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        blog_columns!(),
        " FROM blogs
         WHERE active = 1 AND excluded = 0 AND next_check_at <= ?
         ORDER BY next_check_at LIMIT ?"
    ))
    .bind(now)
    .bind(limit)
    .fetch_all(pool)
    .await
}

pub async fn blog_by_id(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<BlogRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        blog_columns!(),
        " FROM blogs WHERE id = ? AND excluded = 0"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// A blog by its address (`example.com/blog`) or by its feed's (`https://...`,
/// also as a reader registered it).
pub async fn blog_by_site_or_feed(pool: &SqlitePool, site: &str) -> sqlx::Result<Option<BlogRow>> {
    let id: Option<i64> = if site.contains("://") {
        sqlx::query_scalar(
            "SELECT id FROM blogs WHERE feed_url = ?1
             UNION ALL SELECT blog_id FROM directory_entries WHERE directory = ?2 AND external_id = ?1
             LIMIT 1",
        )
        .bind(site)
        .bind(READERS)
        .fetch_optional(pool)
        .await?
    } else {
        sqlx::query_scalar("SELECT id FROM blogs WHERE site_key = ?")
            .bind(site.trim_end_matches('/'))
            .fetch_optional(pool)
            .await?
    };
    match id {
        Some(id) => blog_by_id(pool, id).await,
        None => Ok(None),
    }
}

pub async fn set_discovered_feed(pool: &SqlitePool, id: i64, feed_url: &str, now: i64) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE blogs SET feed_url = ?, feed_url_origin = 'discovered', discovery_at = ?,
                etag = NULL, last_modified = NULL
         WHERE id = ?",
    )
    .bind(feed_url)
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn record_no_feed(pool: &SqlitePool, id: i64, now: i64, next_check_at: i64) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE blogs SET discovery_at = ?1, last_checked_at = ?1, next_check_at = ?2,
                last_error = 'no feed found', updated_at = ?1
         WHERE id = ?3",
    )
    .bind(now)
    .bind(next_check_at)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub struct Success<'a> {
    pub validators: Option<&'a Validators>,
    pub refresh_secs: i64,
    pub next_check_at: i64,
    pub had_new_posts: bool,
    pub icon_url: Option<&'a str>,
    /// `None` keeps the stored hash.
    pub content_hash: Option<&'a str>,
}

pub async fn record_success(pool: &SqlitePool, id: i64, now: i64, s: Success<'_>) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE blogs SET
            etag = CASE WHEN ?1 THEN ?2 ELSE etag END,
            last_modified = CASE WHEN ?1 THEN ?3 ELSE last_modified END,
            refresh_secs = ?4, next_check_at = ?5,
            last_checked_at = ?6, last_success_at = ?6,
            last_new_post_at = CASE WHEN ?7 THEN ?6 ELSE last_new_post_at END,
            icon_url = COALESCE(?8, icon_url),
            content_hash = COALESCE(?9, content_hash),
            failures = 0, last_error = NULL, updated_at = ?6
         WHERE id = ?10",
    )
    .bind(s.validators.is_some())
    .bind(s.validators.and_then(|v| v.etag.as_deref()))
    .bind(s.validators.and_then(|v| v.last_modified.as_deref()))
    .bind(s.refresh_secs)
    .bind(s.next_check_at)
    .bind(now)
    .bind(s.had_new_posts)
    .bind(s.icon_url)
    .bind(s.content_hash)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn record_failure(
    pool: &SqlitePool,
    id: i64,
    now: i64,
    error: &str,
    next_check_at: i64,
    forget_feed: bool,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE blogs SET failures = failures + 1, last_error = ?1, last_checked_at = ?2,
                next_check_at = ?3, updated_at = ?2,
                feed_url = CASE WHEN ?4 THEN NULL ELSE feed_url END,
                feed_url_origin = CASE WHEN ?4 THEN NULL ELSE feed_url_origin END,
                etag = CASE WHEN ?4 THEN NULL ELSE etag END,
                last_modified = CASE WHEN ?4 THEN NULL ELSE last_modified END
         WHERE id = ?5",
    )
    .bind(error)
    .bind(now)
    .bind(next_check_at)
    .bind(forget_feed)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub struct Upserted {
    pub id: i64,
    pub is_new: bool,
}

/// How an entry is stored, beyond what the feed says.
pub struct Entry<'a> {
    /// Place in the feed (0 = first).
    pub position: i64,
    /// Where the entry sorts if it has no usable date and is old: it came
    /// with the blog's first fetch, or below entries already known (the feed
    /// now lists more of its past). None: an undated entry appeared just now.
    pub backlog_at: Option<i64>,
    pub keywords_json: &'a str,
    /// (HTML, source) for blogs that allowed full text.
    pub content: Option<(&'a str, &'a str)>,
}

/// Inserts or refreshes a post.
///
/// An entry without a usable date that arrives with a blog's first fetch, or
/// below entries already known, is backlog of unknown age: it sorts below
/// every dated post, in feed order, and is never shown as new. One that shows
/// up at the top later appeared just now.
pub async fn upsert_post(
    conn: &mut sqlx::SqliteConnection,
    blog_id: i64,
    item: &ParsedItem,
    now: i64,
    e: &Entry<'_>,
) -> sqlx::Result<Upserted> {
    let published = item.published.map(|d| d.timestamp());
    let backlog_sort = -e.position;
    let (sort_at, backlog) = match (published, e.backlog_at) {
        (Some(p), _) => (p.min(now), false),
        (None, Some(s)) => (s, true),
        (None, None) => (now - e.position, false),
    };
    let (id, first_seen): (i64, i64) = sqlx::query_as(
        "INSERT INTO posts (blog_id, guid, url, title, excerpt, cover_url, author, tags,
                            published_at, first_seen_at, sort_at, content_html, content_source,
                            comments_url, comment_count, undated, keywords, excerpt_html)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?19)
         ON CONFLICT(blog_id, guid) DO UPDATE SET
            url = excluded.url, title = excluded.title, excerpt = excluded.excerpt,
            excerpt_html = excluded.excerpt_html,
            -- A translation of the old excerpt is no translation of the new one.
            excerpt_zh = CASE WHEN posts.excerpt = excluded.excerpt THEN posts.excerpt_zh END,
            cover_url = excluded.cover_url, author = excluded.author, tags = excluded.tags,
            sort_at = CASE
                WHEN excluded.published_at IS NOT NULL THEN MIN(excluded.published_at, posts.first_seen_at)
                -- Lost a date the new parser rules reject (e.g. the build time on every entry).
                WHEN posts.published_at IS NOT NULL THEN
                    CASE WHEN posts.first_seen_at = (SELECT MIN(p2.first_seen_at) FROM posts p2 WHERE p2.blog_id = posts.blog_id)
                         THEN ?18 ELSE posts.first_seen_at END
                ELSE posts.sort_at END,
            undated = CASE
                WHEN excluded.published_at IS NOT NULL THEN 0
                WHEN posts.published_at IS NOT NULL THEN
                    posts.first_seen_at = (SELECT MIN(p2.first_seen_at) FROM posts p2 WHERE p2.blog_id = posts.blog_id)
                ELSE posts.undated END,
            published_at = excluded.published_at,
            content_html = COALESCE(excluded.content_html, posts.content_html),
            content_source = COALESCE(excluded.content_source, posts.content_source),
            comments_url = COALESCE(excluded.comments_url, posts.comments_url),
            comment_count = COALESCE(excluded.comment_count, posts.comment_count),
            keywords = excluded.keywords
         RETURNING id, first_seen_at",
    )
    .bind(blog_id)
    .bind(&item.guid)
    .bind(item.url.as_str())
    .bind(&item.title)
    .bind(&item.excerpt)
    .bind(item.cover.as_ref().map(|u| u.as_str()))
    .bind(&item.author)
    .bind(serde_json::to_string(&item.tags).unwrap_or_else(|_| "[]".into()))
    .bind(published)
    .bind(now)
    .bind(sort_at)
    .bind(e.content.map(|c| c.0))
    .bind(e.content.map(|c| c.1))
    .bind(item.comments_url.as_ref().map(|u| u.as_str()))
    .bind(item.comment_count)
    .bind(backlog)
    .bind(e.keywords_json)
    .bind(backlog_sort)
    .bind(&item.excerpt_html)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Upserted {
        id,
        is_new: first_seen == now,
    })
}

pub async fn post_guids(pool: &SqlitePool, blog_id: i64) -> sqlx::Result<std::collections::HashSet<String>> {
    let rows: Vec<String> = sqlx::query_scalar("SELECT guid FROM posts WHERE blog_id = ?")
        .bind(blog_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Where a blog's undated backlog ends (its lowest place).
pub async fn backlog_end(pool: &SqlitePool, blog_id: i64) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar("SELECT MIN(sort_at) FROM posts WHERE blog_id = ? AND undated = 1")
        .bind(blog_id)
        .fetch_one(pool)
        .await
}

/// Name and site link from the feed, for sources added by feed URL alone.
pub async fn set_feed_meta(
    pool: &SqlitePool,
    blog_id: i64,
    name: Option<&str>,
    homepage: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE blogs SET name = COALESCE(?, name), homepage_url = COALESCE(?, homepage_url)
         WHERE id = ? AND from_feed_meta = 1",
    )
    .bind(name)
    .bind(homepage)
    .bind(blog_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// What the feed says about itself: a podcast, a spam site, or nothing special.
pub async fn set_feed_signals(
    pool: &SqlitePool,
    blog_id: i64,
    detected_kind: Option<&str>,
    spam: bool,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE blogs SET detected_kind = ?,
                flagged = CASE WHEN ? THEN 'spam' WHEN flagged = 'spam' THEN NULL ELSE flagged END
         WHERE id = ?",
    )
    .bind(detected_kind)
    .bind(spam)
    .bind(blog_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub struct Profile<'a> {
    pub description: Option<&'a str>,
    pub avatar_url: Option<&'a str>,
    pub about_url: Option<&'a str>,
    pub about_text: Option<&'a str>,
    pub social_json: &'a str,
    pub generator: Option<&'a str>,
    /// `None` keeps a previously detected system (pages can change themes).
    pub comment_system_json: Option<&'a str>,
    /// Whether the homepage may be shown in a frame here; `None` keeps what is known.
    pub framable: Option<bool>,
    /// The whole about page (sanitised), for authors who asked for it.
    pub about_html: Option<&'a str>,
}

pub async fn save_profile(pool: &SqlitePool, blog_id: i64, now: i64, p: &Profile<'_>) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE blogs SET description = ?1, avatar_url = ?2, about_url = ?3, about_text = ?4,
                social_links = ?5, generator = ?6,
                comment_system = COALESCE(?7, comment_system), profile_at = ?8,
                framable = COALESCE(?10, framable), about_html = ?11
         WHERE id = ?9",
    )
    .bind(p.description)
    .bind(p.avatar_url)
    .bind(p.about_url)
    .bind(p.about_text)
    .bind(p.social_json)
    .bind(p.generator)
    .bind(p.comment_system_json)
    .bind(now)
    .bind(blog_id)
    .bind(p.framable)
    .bind(p.about_html)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_framable(pool: &SqlitePool, blog_id: i64, framable: bool) -> sqlx::Result<()> {
    sqlx::query("UPDATE blogs SET framable = ? WHERE id = ?")
        .bind(framable)
        .bind(blog_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Records a profile attempt that failed, so it is not retried before `profile_at` + interval.
pub async fn touch_profile(pool: &SqlitePool, blog_id: i64, now: i64) -> sqlx::Result<()> {
    sqlx::query("UPDATE blogs SET profile_at = ? WHERE id = ?")
        .bind(now)
        .bind(blog_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The newest posts of a blog, for a batched comment-count request.
pub async fn recent_post_urls(pool: &SqlitePool, blog_id: i64, limit: i64) -> sqlx::Result<Vec<(i64, String)>> {
    sqlx::query_as("SELECT id, url FROM posts WHERE blog_id = ? ORDER BY sort_at DESC LIMIT ?")
        .bind(blog_id)
        .bind(limit)
        .fetch_all(pool)
        .await
}

pub async fn save_comment_counts(
    pool: &SqlitePool,
    blog_id: i64,
    counts: &[(i64, i64)],
    next_at: i64,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    for (post_id, count) in counts {
        sqlx::query("UPDATE posts SET comment_count = ? WHERE id = ? AND blog_id = ?")
            .bind(count)
            .bind(post_id)
            .bind(blog_id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("UPDATE blogs SET comments_next_at = ? WHERE id = ?")
        .bind(next_at)
        .bind(blog_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

pub async fn delete_posts(pool: &SqlitePool, blog_id: i64) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM posts WHERE blog_id = ?")
        .bind(blog_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Keeps only the newest `keep` posts of a blog, so storage stays bounded
/// no matter how long a blog has been followed.
pub async fn prune_posts(pool: &SqlitePool, blog_id: i64, keep: i64) -> sqlx::Result<u64> {
    let res = sqlx::query(
        "DELETE FROM posts WHERE blog_id = ?1 AND id NOT IN (
            SELECT id FROM posts WHERE blog_id = ?1 ORDER BY sort_at DESC, id DESC LIMIT ?2)",
    )
    .bind(blog_id)
    .bind(keep)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Posts of a full-text blog that still have no stored body.
pub async fn posts_missing_content(pool: &SqlitePool, blog_id: i64, limit: i64) -> sqlx::Result<Vec<(i64, String)>> {
    sqlx::query_as(
        "SELECT id, url FROM posts WHERE blog_id = ? AND content_source IS NULL
         ORDER BY sort_at DESC LIMIT ?",
    )
    .bind(blog_id)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// `content = None` records that extraction found nothing, so it is not retried.
pub async fn set_post_content(pool: &SqlitePool, post_id: i64, content: Option<&str>) -> sqlx::Result<()> {
    sqlx::query("UPDATE posts SET content_html = ?, content_source = ? WHERE id = ?")
        .bind(content)
        .bind(if content.is_some() { "page" } else { "none" })
        .bind(post_id)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    fn entry(id: &str, tags: &[&str]) -> DirectoryEntry {
        DirectoryEntry {
            external_id: id.into(),
            name: format!("Blog {id}"),
            homepage: Url::parse(&format!("https://{id}.example/")).unwrap(),
            feed_url: None,
            tags: tags.iter().map(|t| t.to_string()).collect(),
            status: "RUN".into(),
            alive: true,
            kind: None,
            name_from_feed: false,
        }
    }

    #[tokio::test]
    async fn resync_replaces_tags_and_deactivates_missing_blogs() {
        let pool = connect_memory().await;
        save_directory(
            &pool,
            "d",
            false,
            &[entry("a", &["tech", "blog"]), entry("b", &["life"])],
            3600,
            100,
        )
        .await
        .unwrap();
        save_directory(&pool, "d", false, &[entry("a", &["life"])], 3600, 200)
            .await
            .unwrap();

        let tags: Vec<(String, String)> =
            sqlx::query_as("SELECT b.site_key, t.tag FROM blog_tags t JOIN blogs b ON b.id = t.blog_id ORDER BY 1, 2")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            tags,
            [("a.example".into(), "life".into()), ("b.example".into(), "life".into())]
        );
        let active: Vec<(String, bool)> = sqlx::query_as("SELECT site_key, active FROM blogs ORDER BY 1")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(active, [("a.example".into(), true), ("b.example".into(), false)]);
    }

    #[tokio::test]
    async fn a_directory_that_fills_in_keeps_what_the_site_has() {
        let pool = connect_memory().await;
        // a: a member of the first directory whose feed was discovered; b: its
        // feed not found yet; c: only in the second list.
        save_directory(
            &pool,
            "first",
            false,
            &[entry("a", &["tech"]), entry("b", &[])],
            3600,
            100,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE blogs SET feed_url = 'https://a.example/atom.xml', feed_url_origin = 'discovered' WHERE site_key = 'a.example'")
            .execute(&pool)
            .await
            .unwrap();
        let listed = |id: &str| DirectoryEntry {
            name: format!("Listed {id}"),
            feed_url: Some(Url::parse(&format!("https://{id}.example/old-feed")).unwrap()),
            ..entry(id, &["编程"])
        };
        save_directory(
            &pool,
            "second",
            true,
            &[listed("a"), listed("b"), listed("c")],
            3600,
            200,
        )
        .await
        .unwrap();

        let rows: Vec<(String, String, Option<String>, Option<String>)> =
            sqlx::query_as("SELECT site_key, name, feed_url, feed_url_origin FROM blogs ORDER BY 1")
                .fetch_all(&pool)
                .await
                .unwrap();
        let row = |k: &str, n: &str, f: &str, o: &str| (k.into(), n.into(), Some(f.into()), Some(o.into()));
        assert_eq!(
            rows,
            [
                row("a.example", "Blog a", "https://a.example/atom.xml", "discovered"),
                row("b.example", "Blog b", "https://b.example/old-feed", "directory"),
                row("c.example", "Listed c", "https://c.example/old-feed", "directory"),
            ]
        );
        // Both directories' tags.
        let tags: Vec<(String, String)> =
            sqlx::query_as("SELECT directory, tag FROM blog_tags t JOIN blogs b ON b.id = t.blog_id WHERE b.site_key = 'a.example' ORDER BY 1")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            tags,
            [("first".into(), "tech".into()), ("second".into(), "编程".into())]
        );
    }

    #[tokio::test]
    async fn enrichment_selects_due_reachable_blogs() {
        let pool = connect_memory().await;
        let entries: Vec<DirectoryEntry> = ["a", "b", "c", "d"].iter().map(|id| entry(id, &[])).collect();
        save_directory(&pool, "d", false, &entries, 3600, 100).await.unwrap();
        // a: never checked; b: reachable, profile due; c: reachable but failing;
        // d: profile fresh, comment counts due.
        sqlx::query(
            "UPDATE blogs SET last_checked_at = 1000, failures = CASE site_key WHEN 'c.example' THEN 2 ELSE 0 END
             WHERE site_key <> 'a.example'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"UPDATE blogs SET profile_at = 9000, comment_system = '{"kind":"halo"}', comments_next_at = 500
               WHERE site_key = 'd.example'"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let names = |rows: Vec<BlogRow>| rows.into_iter().map(|b| b.name).collect::<Vec<_>>();
        let due = due_for_enrich(&pool, 10_000, 30 * 86400, 86400, 10).await.unwrap();
        assert_eq!(names(due), ["Blog b", "Blog d"]);
        let profiles_only = due_for_enrich(&pool, 10_000, 30 * 86400, 0, 10).await.unwrap();
        assert_eq!(names(profiles_only), ["Blog b"]);
        let nothing = due_for_enrich(&pool, 10_000, 0, 0, 10).await.unwrap();
        assert!(nothing.is_empty());
    }

    #[tokio::test]
    async fn a_changed_excerpt_loses_its_translation() {
        let pool = connect_memory().await;
        save_directory(&pool, "d", false, &[entry("a", &[])], 3600, 100)
            .await
            .unwrap();
        let item = |excerpt: &str| crate::feed::ParsedItem {
            guid: "p".into(),
            url: Url::parse("https://a.example/p").unwrap(),
            title: "P".into(),
            excerpt: excerpt.into(),
            excerpt_html: None,
            cover: None,
            author: None,
            tags: vec![],
            published: chrono::DateTime::from_timestamp(1_000_000, 0),
            body_html: None,
            comments_url: None,
            comment_count: None,
        };
        let e = Entry {
            position: 0,
            backlog_at: None,
            keywords_json: "[]",
            content: None,
        };
        let mut conn = pool.acquire().await.unwrap();
        upsert_post(&mut conn, 1, &item("Hello world"), 2_000_000, &e)
            .await
            .unwrap();
        sqlx::query("UPDATE posts SET excerpt_zh = '你好世界'")
            .execute(&mut *conn)
            .await
            .unwrap();
        let zh = || sqlx::query_scalar::<_, Option<String>>("SELECT excerpt_zh FROM posts");
        upsert_post(&mut conn, 1, &item("Hello world"), 3_000_000, &e)
            .await
            .unwrap();
        assert_eq!(zh().fetch_one(&mut *conn).await.unwrap().as_deref(), Some("你好世界"));
        upsert_post(&mut conn, 1, &item("Hello there"), 4_000_000, &e)
            .await
            .unwrap();
        assert_eq!(zh().fetch_one(&mut *conn).await.unwrap(), None);
    }

    #[tokio::test]
    async fn undated_backlog_sorts_last_but_new_undated_posts_do_not() {
        let pool = connect_memory().await;
        save_directory(&pool, "d", false, &[entry("a", &[])], 3600, 100)
            .await
            .unwrap();
        let item = |guid: &str, published: Option<i64>| crate::feed::ParsedItem {
            guid: guid.into(),
            url: Url::parse(&format!("https://a.example/{guid}")).unwrap(),
            title: guid.into(),
            excerpt: String::new(),
            excerpt_html: None,
            cover: None,
            author: None,
            tags: vec![],
            published: published.and_then(|t| chrono::DateTime::from_timestamp(t, 0)),
            body_html: None,
            comments_url: None,
            comment_count: None,
        };
        let e = |position, backlog_at| Entry {
            position,
            backlog_at,
            keywords_json: "[]",
            content: None,
        };
        let mut conn = pool.acquire().await.unwrap();
        // First fetch: a dated post and an undated one of unknown age.
        upsert_post(&mut conn, 1, &item("dated", Some(1_000_000)), 2_000_000, &e(0, Some(0)))
            .await
            .unwrap();
        upsert_post(&mut conn, 1, &item("old", None), 2_000_000, &e(1, Some(-1)))
            .await
            .unwrap();
        // Later: a new undated entry appeared just now.
        let up = upsert_post(&mut conn, 1, &item("fresh", None), 3_000_000, &e(0, None))
            .await
            .unwrap();
        assert!(up.is_new);
        // Re-parsed with stricter rules, the first post loses its (bogus) date.
        let up = upsert_post(&mut conn, 1, &item("dated", None), 3_000_000, &e(2, None))
            .await
            .unwrap();
        assert!(!up.is_new);
        drop(conn);

        let rows: Vec<(String, i64, bool)> =
            sqlx::query_as("SELECT guid, sort_at, undated FROM posts ORDER BY sort_at DESC")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            rows,
            [
                ("fresh".into(), 3_000_000, false),
                ("old".into(), -1, true),
                ("dated".into(), -2, true),
            ]
        );
    }

    #[tokio::test]
    async fn prune_keeps_newest_posts() {
        let pool = connect_memory().await;
        save_directory(&pool, "d", false, &[entry("a", &[])], 3600, 100)
            .await
            .unwrap();
        for n in 0..10 {
            let item = crate::feed::ParsedItem {
                guid: n.to_string(),
                url: Url::parse(&format!("https://a.example/{n}")).unwrap(),
                title: format!("p{n}"),
                excerpt: String::new(),
                excerpt_html: None,
                cover: None,
                author: None,
                tags: vec![],
                published: chrono::DateTime::from_timestamp(1_000_000 + n * 60, 0),
                body_html: None,
                comments_url: None,
                comment_count: None,
            };
            let mut conn = pool.acquire().await.unwrap();
            let e = Entry {
                position: 0,
                backlog_at: None,
                keywords_json: "[]",
                content: None,
            };
            upsert_post(&mut conn, 1, &item, 2_000_000, &e).await.unwrap();
        }
        assert_eq!(prune_posts(&pool, 1, 4).await.unwrap(), 6);
        let left: Vec<String> = sqlx::query_scalar("SELECT guid FROM posts ORDER BY sort_at DESC")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(left, ["9", "8", "7", "6"]);
    }
}
