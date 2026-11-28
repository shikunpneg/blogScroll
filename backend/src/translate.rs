//! Chinese translations of English excerpts, by machine, through an
//! OpenAI-compatible chat API: by default Bilibili's free Index-Translate
//! (https://github.com/bilibili/Index-Translate). Off unless `[translate]
//! enabled = true`, since each English excerpt is sent to that service.
//!
//! `posts.excerpt_zh` is NULL until looked at, '' when there is nothing to
//! show (not English, or no usable answer), else the translation of the
//! current excerpt; `db::upsert_post` clears it when the excerpt changes.
//! Requests go through `PoliteClient`, spaced like those to any one site.
//! When the service refuses or fails, the pass stops and the caller waits.

use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use url::Url;

use crate::config::TranslateConfig;
use crate::http::{FetchError, PoliteClient};

/// Excerpts read from the database at a time.
const BATCH: i64 = 500;
/// Answers this much longer than the original are not a translation of it.
const MAX_GROWTH: usize = 2;

/// Common English words, few of them words in other languages written with
/// Latin letters (so German `was`, French `a` are left out).
const COMMON: &[&str] = &[
    "the", "and", "of", "to", "is", "for", "with", "that", "this", "you", "are", "it", "on", "from", "have", "what",
    "how", "your", "my", "we", "our", "not", "be", "by", "at", "as", "or", "can",
];

/// Han, kana and hangul: text in any of them is not left to this.
fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}'
        | '\u{1100}'..='\u{11ff}' | '\u{ac00}'..='\u{d7af}' | '\u{20000}'..='\u{3134f}')
}

/// Mostly English: enough Latin letters, next to no CJK or other letters,
/// and some common English words (not just names, code or a link).
pub fn looks_english(text: &str) -> bool {
    let (mut latin, mut cjk, mut other) = (0usize, 0usize, 0usize);
    for c in text.chars().filter(|c| c.is_alphabetic()) {
        if c.is_ascii_alphabetic() {
            latin += 1;
        } else if is_cjk(c) {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    if latin < 40 || cjk * 100 > latin * 3 || other * 100 > latin * 5 {
        return false;
    }
    let mut seen: Vec<&str> = Vec::new();
    let mut hits = 0;
    for word in text.split(|c: char| !c.is_ascii_alphabetic() && c != '\'') {
        let lower = word.to_ascii_lowercase();
        if let Some(w) = COMMON.iter().find(|w| **w == lower) {
            hits += 1;
            if !seen.contains(w) {
                seen.push(w);
            }
        }
    }
    hits >= 3 && seen.len() >= 2
}

/// The answer as shown, or None when it is not a usable translation of
/// `source` (empty, no Chinese in it, far too long).
fn clean_answer(source: &str, answer: &str) -> Option<String> {
    // Reasoning, should the service ever send it.
    let answer = match answer.find("</think>") {
        Some(end) => answer.get(end + "</think>".len()..).unwrap_or_default(),
        None => answer,
    };
    let mut out = answer.trim().to_string();
    let len = out.chars().count();
    if len == 0 || !out.chars().any(is_cjk) || len > source.chars().count() * MAX_GROWTH + 20 {
        return None;
    }
    // A cut-off excerpt stays visibly cut off.
    if source.ends_with('…') && !out.ends_with('…') && !out.ends_with("...") {
        out.push('…');
    }
    Some(out)
}

#[derive(Debug, thiserror::Error)]
pub enum Failure {
    #[error(transparent)]
    Fetch(#[from] FetchError),
    #[error("the answer is not a chat completion")]
    Answer,
}

impl Failure {
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Failure::Fetch(e) => e.retry_after(),
            Failure::Answer => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Pass {
    pub translated: usize,
    /// Looked at and left as they are (not English, or no usable answer).
    pub skipped: usize,
    /// Nothing is left to look at.
    pub done: bool,
    /// The service refused or failed; the pass stopped there.
    pub failed: Option<Failure>,
}

pub struct Translator {
    endpoint: Url,
    model: String,
}

impl Translator {
    /// None when translation is off.
    pub fn new(cfg: &TranslateConfig) -> anyhow::Result<Option<Self>> {
        if !cfg.enabled {
            return Ok(None);
        }
        let endpoint = Url::parse(&format!("{}/chat/completions", cfg.api_base.trim_end_matches('/')))?;
        Ok(Some(Self {
            endpoint,
            model: cfg.model.clone(),
        }))
    }

    /// Looks at the excerpts not looked at yet, newest first, translating the
    /// English ones, until none are left, `deadline` passes or the service
    /// fails (then `failed` says how).
    pub async fn translate_due(
        &self,
        pool: &SqlitePool,
        http: &PoliteClient,
        deadline: Instant,
    ) -> anyhow::Result<Pass> {
        let mut pass = Pass::default();
        while Instant::now() < deadline {
            let rows: Vec<(i64, String)> =
                sqlx::query_as("SELECT id, excerpt FROM posts WHERE excerpt_zh IS NULL ORDER BY sort_at DESC LIMIT ?")
                    .bind(BATCH)
                    .fetch_all(pool)
                    .await?;
            if rows.is_empty() {
                pass.done = true;
                break;
            }
            let (english, other): (Vec<_>, Vec<_>) = rows.into_iter().partition(|(_, e)| looks_english(e));
            let mut tx = pool.begin().await?;
            for (id, excerpt) in &other {
                save(&mut *tx, *id, excerpt, "").await?;
            }
            tx.commit().await?;
            pass.skipped += other.len();
            for (id, excerpt) in english {
                if Instant::now() >= deadline {
                    return Ok(pass);
                }
                match self.translate(http, &excerpt).await {
                    Ok(Some(zh)) => {
                        save(pool, id, &excerpt, &zh).await?;
                        pass.translated += 1;
                    }
                    Ok(None) => {
                        save(pool, id, &excerpt, "").await?;
                        pass.skipped += 1;
                    }
                    Err(e) => {
                        pass.failed = Some(e);
                        return Ok(pass);
                    }
                }
            }
        }
        Ok(pass)
    }

    /// One excerpt; None when the answer is no usable translation. An answer
    /// that is not a chat completion at all is the service failing.
    async fn translate(&self, http: &PoliteClient, text: &str) -> Result<Option<String>, Failure> {
        let body = serde_json::json!({
            "model": self.model,
            "messages": [{
                "role": "user",
                "content": format!("请将以下英语文本翻译为简体中文，直接输出翻译结果，不要进行任何解释。\n\n{text}"),
            }],
            "temperature": 0,
            "max_tokens": 1024,
            "stream": false,
            "chat_template_kwargs": { "enable_thinking": false },
        });
        let answer = http.post_json(&self.endpoint, &body).await?;
        match answer.pointer("/choices/0/message/content").and_then(|v| v.as_str()) {
            Some(content) => Ok(clean_answer(text, content)),
            None => Err(Failure::Answer),
        }
    }
}

/// Only if the excerpt is still the one translated (a crawl may have just
/// changed it, and cleared the column).
async fn save<'e>(db: impl sqlx::SqliteExecutor<'e>, id: i64, excerpt: &str, zh: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE posts SET excerpt_zh = ? WHERE id = ? AND excerpt = ?")
        .bind(zh)
        .bind(id)
        .bind(excerpt)
        .execute(db)
        .await?;
    Ok(())
}

/// How long to leave the service alone after `failures` failed passes in a
/// row: its Retry-After, else from a minute doubling up to six hours.
pub fn backoff(failures: u32, retry_after: Option<Duration>) -> Duration {
    let exp = Duration::from_secs(60 << failures.saturating_sub(1).min(9)).min(Duration::from_secs(6 * 3600));
    exp.max(retry_after.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_is_told_apart() {
        assert!(looks_english(
            "Moving files between a phone and a computer shouldn't need a cloud account or a cable. LocalSend sends them directly over your Wi-Fi."
        ));
        assert!(!looks_english(
            "今天读了 The Pragmatic Programmer，这本书讲的是 how to be a better developer。"
        ));
        assert!(!looks_english("Rust 1.91 发布"));
        assert!(!looks_english(
            "npm install --save-dev vite vue-tsc typescript eslint prettier"
        ));
        assert!(!looks_english(
            "Gestern war ich in der Stadt und habe ein neues Buch gekauft, das ich schon lange lesen wollte."
        ));
        assert!(!looks_english(""));
    }

    #[test]
    fn answers_are_checked() {
        let src = "I built a small tool to read RSS feeds from independent blogs, and it shows them as cards…";
        assert_eq!(
            clean_answer(src, "  我做了个小工具，读取独立博客的 RSS，并以卡片形式展示\n").as_deref(),
            Some("我做了个小工具，读取独立博客的 RSS，并以卡片形式展示…")
        );
        assert_eq!(
            clean_answer(src, "<think>\n</think>\n\n译文……").as_deref(),
            Some("译文……")
        );
        assert_eq!(clean_answer(src, "I built a small tool"), None);
        assert_eq!(clean_answer(src, ""), None);
        assert_eq!(clean_answer("Hi there.", &"很长".repeat(40)), None);
    }

    #[test]
    fn backoff_doubles_and_respects_retry_after() {
        assert_eq!(backoff(1, None), Duration::from_secs(60));
        assert_eq!(backoff(3, None), Duration::from_secs(240));
        assert_eq!(backoff(30, None), Duration::from_secs(6 * 3600));
        assert_eq!(backoff(1, Some(Duration::from_secs(600))), Duration::from_secs(600));
    }

    #[tokio::test]
    async fn translations_follow_the_excerpt() {
        let pool = crate::db::connect_memory().await;
        sqlx::query(
            "INSERT INTO blogs (id, homepage_url, site_key, name, refresh_secs, created_at, updated_at)
             VALUES (1, 'https://b.example/', 'b.example', 'B', 3600, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO posts (id, blog_id, guid, url, title, excerpt, first_seen_at, sort_at)
             VALUES (1, 1, 'g', 'https://b.example/p', 'T', 'old', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        save(&pool, 1, "new", "新").await.unwrap();
        let zh: Option<String> = sqlx::query_scalar("SELECT excerpt_zh FROM posts WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(zh, None, "not the excerpt that was translated");
        save(&pool, 1, "old", "旧").await.unwrap();
        let zh: Option<String> = sqlx::query_scalar("SELECT excerpt_zh FROM posts WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(zh.as_deref(), Some("旧"));
    }
}
