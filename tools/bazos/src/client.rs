use std::time::Duration;

use futures::{StreamExt, TryStreamExt, stream};
use reqwest::StatusCode;
use tokio::sync::Mutex;
use tokio::time::Instant;
use url::Url;

use crate::error::Error;
use crate::model::{Ad, Category, SearchPage, SearchResult, Site};
use crate::pager::{Pager, page_offset};
use crate::parse;
use crate::query::Query;

const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Safari/537.36";
const MAX_ATTEMPTS: u32 = 3;

pub struct Client {
    http: reqwest::Client,
    min_interval: Duration,
    last_request: Mutex<Option<Instant>>,
}

pub struct Fetched {
    pub status: StatusCode,
    pub url: Url,
    pub body: String,
}

impl Client {
    pub fn new(timeout: Duration, min_interval: Duration) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(timeout)
            .build()
            .expect("reqwest client builds with static config");
        Self { http, min_interval, last_request: Mutex::new(None) }
    }

    async fn throttle(&self) {
        let mut last = self.last_request.lock().await;
        if let Some(t) = *last {
            let next = t + self.min_interval;
            if next > Instant::now() {
                tokio::time::sleep_until(next).await;
            }
        }
        *last = Some(Instant::now());
    }

    /// Retries transport errors, 429 and 5xx; any other status is returned to the caller to judge.
    async fn get(&self, url: &Url) -> Result<Fetched, Error> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            self.throttle().await;
            let result = self.http.get(url.clone()).send().await;
            let retryable = match &result {
                Ok(r) => r.status() == StatusCode::TOO_MANY_REQUESTS || r.status().is_server_error(),
                Err(e) => e.is_timeout() || e.is_connect() || e.is_request(),
            };
            if retryable && attempt < MAX_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(1000 * 2u64.pow(attempt - 1))).await;
                continue;
            }
            let resp = result.map_err(|source| Error::Transport { url: url.to_string(), source })?;
            let status = resp.status();
            let final_url = resp.url().clone();
            let body = resp.text().await.map_err(|source| Error::Transport { url: url.to_string(), source })?;
            return Ok(Fetched { status, url: final_url, body });
        }
    }

    async fn get_ok(&self, url: &Url) -> Result<Fetched, Error> {
        let f = self.get(url).await?;
        if !f.status.is_success() {
            return Err(Error::Http { status: f.status.as_u16(), url: url.to_string() });
        }
        Ok(f)
    }

    async fn search_page(&self, query: &Query, url: &Url, check_subcategory: bool) -> Result<SearchPage, Error> {
        let f = self.get(url).await?;
        let http_error = || Error::Http { status: f.status.as_u16(), url: url.to_string() };
        // Category paths answer 404 around a regular, empty result page for offsets past the last listing.
        let is_result_page = f.status.is_success() || f.status == StatusCode::NOT_FOUND;
        if !is_result_page {
            return Err(http_error());
        }
        let parse_error = |reason| {
            if f.status.is_success() { Error::Parse { url: url.to_string(), reason } } else { http_error() }
        };
        let doc = parse::document(&f.body);
        if check_subcategory {
            let menu = parse::parse_subcategories(&doc, &f.url).map_err(parse_error)?;
            query.check_subcategory(&menu)?;
        }
        parse::parse_search(&doc, &f.url).map_err(parse_error)
    }

    /// `offset` counts raw site positions (TOP listings included).
    pub async fn search(&self, query: &Query, offset: u64, limit: u64, exclude_top: bool) -> Result<SearchResult, Error> {
        query.validate()?;
        let mut pager = Pager::new(offset, limit, exclude_top);
        let mut check_subcategory = query.subcategory.is_some();
        loop {
            let url = query.page_url(pager.next_offset());
            let page = self.search_page(query, &url, check_subcategory).await?;
            check_subcategory = false;
            let more = pager.accept(page).map_err(|reason| Error::Parse { url: url.to_string(), reason })?;
            if !more {
                break;
            }
        }

        Ok(SearchResult {
            site: query.site,
            first_page_url: query.page_url(page_offset(offset)).to_string(),
            total: pager.total,
            offset,
            returned: pager.listings.len(),
            listings: pager.listings,
            details: None,
        })
    }

    pub async fn ad(&self, raw_url: &str) -> Result<Ad, Error> {
        let url = Url::parse(raw_url).map_err(|_| Error::InvalidAdUrl(raw_url.to_string()))?;
        let site = url
            .host_str()
            .and_then(Site::from_host)
            .filter(|_| url.path().starts_with("/inzerat/"))
            .ok_or_else(|| Error::InvalidAdUrl(raw_url.to_string()))?;
        let f = self.get(&url).await?;
        match f.status {
            StatusCode::NOT_FOUND | StatusCode::GONE => {
                return Err(Error::AdGone { status: f.status.as_u16(), url: url.to_string() });
            }
            s if !s.is_success() => return Err(Error::Http { status: s.as_u16(), url: url.to_string() }),
            _ => {}
        }
        parse::parse_ad(&f.body, &url, site).map_err(|reason| Error::Parse { url: url.to_string(), reason })
    }

    pub async fn ads(&self, urls: Vec<String>, concurrency: usize) -> Result<Vec<Ad>, Error> {
        stream::iter(urls).map(|u| async move { self.ad(&u).await }).buffered(concurrency.max(1)).try_collect().await
    }

    pub async fn categories(&self, site: Site) -> Result<Vec<Category>, Error> {
        let url = Url::parse(&format!("https://www.bazos.{}/", site.tld())).unwrap();
        let f = self.get_ok(&url).await?;
        parse::parse_categories(&f.body, site).map_err(|reason| Error::Parse { url: url.to_string(), reason })
    }

    pub async fn subcategories(&self, site: Site, category: &str) -> Result<Vec<Category>, Error> {
        if category.is_empty() || !category.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(Error::InvalidQuery(format!("category must be a slug like `mobil`, got `{category}`")));
        }
        let url = Url::parse(&format!("https://{category}.bazos.{}/", site.tld())).unwrap();
        let f = self.get_ok(&url).await?;
        parse::parse_subcategories(&parse::document(&f.body), &f.url)
            .map_err(|reason| Error::Parse { url: url.to_string(), reason })
    }
}
