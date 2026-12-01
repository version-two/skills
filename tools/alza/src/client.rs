use std::collections::HashSet;
use std::time::Duration;

use futures::{StreamExt, TryStreamExt, stream};
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde_json::{Value, json};
use url::Url;

use crate::api::Envelope;
use crate::error::Error;
use crate::model::{
    Category, CategoryRef, Filters, Lang, Listing, Page, Product, ReviewStats, ReviewsResult, SearchResult, Site,
};
use crate::parse::{self, CategoryPage};
use crate::query::{self, PAGE_SIZE, Query, Resolved};
use crate::throttle::Throttle;

const APP_VERSION: &str = "2026.9.0;450;0;cz.alza.eshop";
const DEVICE: &str = "samsung/SM-S918B;14";
const MAX_ATTEMPTS: u32 = 3;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

pub struct Client {
    http: reqwest::Client,
    lang: Option<Lang>,
    throttle: Throttle,
}

struct Fetched {
    status: StatusCode,
    retry_after: Option<Duration>,
    body: String,
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers.get(RETRY_AFTER)?.to_str().ok()?.trim().parse().ok().map(Duration::from_secs)
}

/// How long to wait before retrying a 429 or 5xx response; `None` when it is final. A `Retry-After` beyond
/// `MAX_RETRY_WAIT` is final too: retrying sooner than the server asked only prolongs the block.
fn retry_pause(status: StatusCode, retry_after: Option<Duration>, attempt: u32) -> Option<Duration> {
    if attempt >= MAX_ATTEMPTS || !(status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()) {
        return None;
    }
    let pause = backoff(attempt).max(retry_after.unwrap_or_default());
    (pause <= MAX_RETRY_WAIT).then_some(pause)
}

fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(1000 << (attempt - 1))
}

struct Collected {
    listings: Vec<Listing>,
    seen: HashSet<u64>,
    limit: usize,
}

impl Collected {
    /// Returns whether another page is needed.
    fn absorb(&mut self, page: Page, skip: usize, page_no: u64) -> Result<bool, Error> {
        let got = page.listings.len();
        let remaining = self.limit.saturating_sub(self.listings.len());
        self.listings.extend(page.listings.into_iter().skip(skip).filter(|l| self.seen.insert(l.id)).take(remaining));
        if self.listings.len() >= self.limit || !page.has_next {
            return Ok(false);
        }
        if got == 0 {
            return Err(Error::Parse {
                url: format!("page {page_no}"),
                reason: "API reported more results but returned an empty page".into(),
            });
        }
        Ok(true)
    }
}

impl Client {
    pub fn new(timeout: Duration, min_interval: Duration, burst: u32, lang: Option<Lang>) -> Self {
        let http = reqwest::Client::builder().timeout(timeout).build().expect("reqwest client builds with static config");
        Self { http, lang, throttle: Throttle::new(min_interval, burst) }
    }

    fn lang(&self, site: Site) -> Lang {
        self.lang.unwrap_or(site.default_lang())
    }

    /// Cloudflare only lets requests through that carry the app's User-Agent layout:
    /// `okhttp/<ver>;<maker>/<model>;<android>;<locale>;<app version>;<build>;<project>;<package>`.
    fn user_agent(&self, site: Site) -> String {
        format!("okhttp/5.2.1;{DEVICE};{};{APP_VERSION}", self.lang(site).tag().replace('-', "_"))
    }

    async fn attempt(&self, site: Site, url: &Url, payload: Option<&[u8]>) -> Result<Fetched, reqwest::Error> {
        let req = match payload {
            Some(p) => self.http.post(url.clone()).header("Content-Type", "application/json").body(p.to_vec()),
            None => self.http.get(url.clone()),
        };
        let resp = req
            .header("User-Agent", self.user_agent(site))
            .header("Accept", "application/json")
            .header("Accept-Language", self.lang(site).tag())
            .send()
            .await?;
        let status = resp.status();
        let retry_after = retry_after(resp.headers());
        Ok(Fetched { status, retry_after, body: resp.text().await? })
    }

    /// Retries transport errors, 429 and 5xx; any other status is returned for the caller to judge.
    async fn send(&self, site: Site, url: &Url, body: Option<&Value>) -> Result<Fetched, Error> {
        let payload = body.map(|b| serde_json::to_vec(b).expect("request body serializes"));
        let mut attempt = 0;
        loop {
            attempt += 1;
            self.throttle.acquire().await;
            let outcome = self.attempt(site, url, payload.as_deref()).await;
            let pause = match &outcome {
                Ok(f) => retry_pause(f.status, f.retry_after, attempt),
                Err(e) => ((e.is_timeout() || e.is_connect() || e.is_request() || e.is_body()) && attempt < MAX_ATTEMPTS)
                    .then(|| backoff(attempt)),
            };
            match pause {
                Some(pause) => tokio::time::sleep(pause).await,
                None => return outcome.map_err(|source| Error::Transport { url: url.to_string(), source }),
            }
        }
    }

    async fn fetch_ok(&self, site: Site, url: &Url, body: Option<&Value>) -> Result<String, Error> {
        let f = self.send(site, url, body).await?;
        if !f.status.is_success() {
            return Err(Error::Http { status: f.status.as_u16(), url: url.to_string() });
        }
        Ok(f.body)
    }

    /// Fetches a legacy RestService endpoint, which reports failures in-band as `{"err": n, "msg": ...}` with HTTP 200.
    async fn fetch_rest(&self, site: Site, url: &Url, body: Option<&Value>) -> Result<(String, Envelope), Error> {
        let text = self.fetch_ok(site, url, body).await?;
        let env: Envelope = parse::json(&text).map_err(|reason| Error::Parse { url: url.to_string(), reason })?;
        Ok((text, env))
    }

    fn api_error(env: Envelope, url: &Url) -> Error {
        Error::Api { code: env.err, message: env.msg.unwrap_or_default(), url: url.to_string() }
    }

    fn rest_url(site: Site, path: &str, query: &[(&str, String)]) -> Url {
        let mut url = Url::parse(&format!("https://{}/services/restservice.svc/{path}", site.host())).unwrap();
        {
            let mut q = url.query_pairs_mut();
            for (k, v) in query {
                q.append_pair(k, v);
            }
            q.append_pair("country", site.country());
        }
        url
    }

    pub async fn category(&self, site: Site, category: &CategoryRef) -> Result<CategoryPage, Error> {
        let url = Self::rest_url(
            site,
            &format!("v1/category/{}", category.id),
            &[("t", category.kind.clone()), ("p", category.kind_id.to_string())],
        );
        let (text, env) = self.fetch_rest(site, &url, None).await?;
        match env.err {
            0 => parse::parse_category(&text, category).map_err(|reason| Error::Parse { url: url.to_string(), reason }),
            1 => Err(Error::InvalidQuery(format!(
                "category {}: {}",
                category.to_arg(),
                env.msg.unwrap_or_default()
            ))),
            _ => Err(Self::api_error(env, &url)),
        }
    }

    pub async fn categories(&self, site: Site, category: &CategoryRef) -> Result<Category, Error> {
        Ok(self.category(site, category).await?.category)
    }

    pub async fn filters(&self, site: Site, category: Option<&CategoryRef>, text: Option<&str>) -> Result<Filters, Error> {
        let root = CategoryRef::plain(0);
        let c = category.unwrap_or(&root);
        let url = Self::rest_url(
            site,
            &format!("v3/params/{}", c.id),
            &[
                ("type", c.kind.clone()),
                ("typeId", c.kind_id.to_string()),
                ("search", text.unwrap_or("").trim().to_string()),
            ],
        );
        let (text, env) = self.fetch_rest(site, &url, None).await?;
        if env.err != 0 {
            return Err(Self::api_error(env, &url));
        }
        parse::parse_filters(&text).map_err(|reason| Error::Parse { url: url.to_string(), reason })
    }

    async fn page(&self, q: &Query, resolved: &Resolved, page: u64) -> Result<(Page, Option<String>), Error> {
        let body = q.body(resolved, page);
        let (url, body) = match &q.category {
            Some(c) => (
                Self::rest_url(q.site, "v2/products", &[("categoryId", c.id.to_string())]),
                json!({ "filterParameters": body }),
            ),
            None => (Self::rest_url(q.site, "v5/search", &[]), body),
        };
        let (text, env) = self.fetch_rest(q.site, &url, Some(&body)).await?;
        if env.err != 0 {
            return Err(Self::api_error(env, &url));
        }
        let parsed = match q.category {
            Some(_) => parse::parse_products(&text, q.site),
            None => parse::parse_search(&text, q.site),
        };
        parsed.map_err(|reason| Error::Parse { url: url.to_string(), reason })
    }

    fn check_sort(q: &Query, allowed: &[i64]) -> Result<(), Error> {
        if allowed.contains(&q.sort.code()) {
            return Ok(());
        }
        Err(Error::InvalidQuery(format!(
            "sort `{}` is not offered for this {}",
            serde_json::to_value(q.sort).unwrap().as_str().unwrap(),
            if q.category.is_some() { "category" } else { "search" }
        )))
    }

    async fn prepare(&self, q: &Query) -> Result<Resolved, Error> {
        let category = async {
            match &q.category {
                Some(c) => self.category(q.site, c).await.map(|page| Some((c, page))),
                None => Ok(None),
            }
        };
        let filters = async {
            match q.needs_filters() {
                true => self.filters(q.site, q.category.as_ref(), q.text.as_deref()).await.map(Some),
                false => Ok(None),
            }
        };
        // Joined rather than raced: a bad category must surface as its own error, not as the filters failure it causes.
        let (category, filters) = tokio::join!(category, filters);
        if let Some((c, page)) = category? {
            if page.category.section {
                return Err(Error::InvalidQuery(format!(
                    "`{}` ({}) is a section without its own product list; pick a subcategory from `alza categories {}`",
                    page.category.name,
                    c.to_arg(),
                    c.to_arg()
                )));
            }
            Self::check_sort(q, &page.sorts)?;
        }
        match filters? {
            Some(filters) => query::resolve(q, &filters),
            None => Ok(Resolved::default()),
        }
    }

    /// `offset` counts listings in Alza's order; pages hold 25 listings. The first page tells how many more are
    /// needed; those are fetched `concurrency` at a time.
    pub async fn search(&self, q: &Query, offset: u64, limit: u64, concurrency: usize) -> Result<SearchResult, Error> {
        q.validate()?;
        let resolved = self.prepare(q).await?;

        let first_no = offset / PAGE_SIZE + 1;
        let (mut page, web_url) = self.page(q, &resolved, first_no).await?;
        if q.category.is_none() {
            Self::check_sort(q, &page.sorts)?;
        }
        let total = page.total;
        let related_categories = std::mem::take(&mut page.related_categories);
        let planned_last = offset.saturating_add(limit).min(total).div_ceil(PAGE_SIZE);

        let mut collected =
            Collected { listings: Vec::new(), seen: HashSet::new(), limit: usize::try_from(limit).unwrap_or(usize::MAX) };
        let mut more = collected.absorb(page, (offset % PAGE_SIZE) as usize, first_no)?;
        let mut page_no = first_no + 1;
        if more && page_no <= planned_last {
            let mut pages = stream::iter(page_no..=planned_last)
                .map(|n| self.page(q, &resolved, n))
                .buffered(concurrency.max(1));
            while more && let Some(fetched) = pages.next().await {
                more = collected.absorb(fetched?.0, 0, page_no)?;
                page_no += 1;
            }
        }
        // Listings repeated across pages leave the planned range short of `limit`.
        while more {
            let (page, _) = self.page(q, &resolved, page_no).await?;
            more = collected.absorb(page, 0, page_no)?;
            page_no += 1;
        }
        let listings = collected.listings;
        Ok(SearchResult {
            site: q.site,
            query: q.text.as_ref().map(|t| t.trim().to_string()),
            category: q.category.clone(),
            web_url,
            total,
            offset,
            returned: listings.len(),
            listings,
            related_categories,
            details: None,
        })
    }

    fn product_url(site: Site, id: u64) -> Url {
        Url::parse(&format!("https://{}/api/router/legacy/catalog/product/{id}?country={}", site.host(), site.country()))
            .unwrap()
    }

    async fn detail(&self, site: Site, id: u64) -> Result<parse::ParsedDetail, Error> {
        let url = Self::product_url(site, id);
        let (text, env) = self.fetch_rest(site, &url, None).await?;
        match env.err {
            0 => parse::parse_detail(&text, site).map_err(|reason| Error::Parse { url: url.to_string(), reason }),
            1 => Err(Error::ProductGone { message: env.msg.unwrap_or_default(), url: url.to_string() }),
            _ => Err(Self::api_error(env, &url)),
        }
    }

    async fn review_stats(&self, site: Site, href: &str) -> Result<(ReviewStats, Option<String>), Error> {
        let url = Url::parse(href).map_err(|e| Error::Parse { url: href.to_string(), reason: e.to_string() })?;
        let text = self.fetch_ok(site, &url, None).await?;
        parse::parse_review_stats(&text).map_err(|reason| Error::Parse { url: href.to_string(), reason })
    }

    pub async fn product(&self, site: Site, id: u64) -> Result<Product, Error> {
        let detail = self.detail(site, id).await?;
        let mut product = detail.product;
        if let Some(href) = detail.review_stats_url {
            product.reviews = Some(self.review_stats(site, &href).await?.0);
        }
        Ok(product)
    }

    pub async fn products(&self, items: Vec<(u64, Site)>, concurrency: usize) -> Result<Vec<Product>, Error> {
        stream::iter(items)
            .map(|(id, site)| async move { self.product(site, id).await })
            .buffered(concurrency.max(1))
            .try_collect()
            .await
    }

    pub async fn reviews(&self, site: Site, id: u64, offset: u64, limit: u64) -> Result<ReviewsResult, Error> {
        let detail = self.detail(site, id).await?;
        let stats_href = detail.review_stats_url.ok_or_else(|| Error::Parse {
            url: Self::product_url(site, id).to_string(),
            reason: "product detail has no review stats link".into(),
        })?;
        let href = self.review_stats(site, &stats_href).await?.1.ok_or_else(|| Error::Parse {
            url: stats_href.clone(),
            reason: "review stats have no link to the review list".into(),
        })?;
        let base = Url::parse(&href).map_err(|e| Error::Parse { url: href.clone(), reason: e.to_string() })?;
        let mut reviews = Vec::new();
        let mut total = None;
        loop {
            let at = offset + reviews.len() as u64;
            let want = limit - reviews.len() as u64;
            let mut url = base.clone();
            {
                let kept: Vec<(String, String)> = base
                    .query_pairs()
                    .filter(|(k, _)| k != "limit" && k != "offset")
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                let mut q = url.query_pairs_mut();
                q.clear();
                for (k, v) in kept {
                    q.append_pair(&k, &v);
                }
                q.append_pair("limit", &want.max(1).to_string());
                q.append_pair("offset", &at.to_string());
            }
            let text = self.fetch_ok(site, &url, None).await?;
            let page = parse::parse_reviews(&text).map_err(|reason| Error::Parse { url: url.to_string(), reason })?;
            total.get_or_insert(page.total);
            let got = page.reviews.len();
            reviews.extend(page.reviews.into_iter().take(want as usize));
            if reviews.len() as u64 >= limit || got == 0 || offset + reviews.len() as u64 >= page.total {
                break;
            }
        }
        Ok(ReviewsResult {
            product_id: id,
            site,
            total: total.expect("at least one review page fetched"),
            offset,
            returned: reviews.len(),
            reviews,
        })
    }
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    fn secs(n: u64) -> Option<Duration> {
        Some(Duration::from_secs(n))
    }

    #[test]
    fn retries_429_and_5xx_with_backoff() {
        assert_eq!(retry_pause(StatusCode::TOO_MANY_REQUESTS, None, 1), secs(1));
        assert_eq!(retry_pause(StatusCode::BAD_GATEWAY, None, 2), secs(2));
        assert_eq!(retry_pause(StatusCode::TOO_MANY_REQUESTS, None, MAX_ATTEMPTS), None);
        assert_eq!(retry_pause(StatusCode::OK, None, 1), None);
        assert_eq!(retry_pause(StatusCode::FORBIDDEN, secs(5), 1), None);
    }

    #[test]
    fn retry_after_stretches_the_pause_or_ends_the_retries() {
        assert_eq!(retry_pause(StatusCode::TOO_MANY_REQUESTS, secs(7), 1), secs(7));
        assert_eq!(retry_pause(StatusCode::TOO_MANY_REQUESTS, secs(0), 2), secs(2));
        assert_eq!(retry_pause(StatusCode::SERVICE_UNAVAILABLE, secs(30), 1), secs(30));
        assert_eq!(retry_pause(StatusCode::TOO_MANY_REQUESTS, secs(31), 1), None);
    }

    #[test]
    fn reads_retry_after_seconds() {
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers), None);
        headers.insert(RETRY_AFTER, HeaderValue::from_static("12"));
        assert_eq!(retry_after(&headers), secs(12));
        headers.insert(RETRY_AFTER, HeaderValue::from_static("Wed, 21 Oct 2026 07:28:00 GMT"));
        assert_eq!(retry_after(&headers), None);
    }

    fn page(ids: std::ops::Range<u64>, has_next: bool) -> Page {
        let body = std::fs::read_to_string(format!("{}/tests/fixtures/search_sk.json", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let (template, _) = parse::parse_search(&body, Site::Sk).unwrap();
        let listings = ids.map(|id| Listing { id, ..template.listings[0].clone() }).collect();
        Page { total: 0, has_next, sorts: Vec::new(), listings, related_categories: Vec::new() }
    }

    fn collected(limit: usize) -> Collected {
        Collected { listings: Vec::new(), seen: HashSet::new(), limit }
    }

    fn ids(c: &Collected) -> Vec<u64> {
        c.listings.iter().map(|l| l.id).collect()
    }

    #[test]
    fn collects_across_pages_until_the_limit() {
        let mut c = collected(40);
        assert!(c.absorb(page(0..25, true), 5, 1).unwrap());
        assert!(!c.absorb(page(25..50, true), 0, 2).unwrap());
        assert_eq!(ids(&c), (5..45).collect::<Vec<_>>());
    }

    #[test]
    fn repeated_listings_do_not_count_towards_the_limit() {
        let mut c = collected(30);
        assert!(c.absorb(page(0..25, true), 0, 1).unwrap());
        assert!(!c.absorb(page(20..45, true), 0, 2).unwrap());
        assert_eq!(ids(&c), (0..30).collect::<Vec<_>>());
        let mut c = collected(50);
        assert!(c.absorb(page(0..25, true), 0, 1).unwrap());
        assert!(c.absorb(page(20..45, true), 0, 2).unwrap());
        assert_eq!(c.listings.len(), 45);
    }

    #[test]
    fn stops_at_the_last_page_and_rejects_an_empty_one_before_it() {
        let mut c = collected(100);
        assert!(!c.absorb(page(0..10, false), 0, 1).unwrap());
        assert_eq!(c.listings.len(), 10);
        let mut c = collected(100);
        assert!(matches!(c.absorb(page(0..0, true), 0, 4), Err(Error::Parse { url, .. }) if url == "page 4"));
    }
}
