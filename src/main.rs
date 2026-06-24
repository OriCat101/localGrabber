//! localGrabber — crawl a website into an on-disk HTML tree plus a CSV.
//!
//! For a configured base site it:
//!   1. seeds URLs from the XML sitemap index (and sub-sitemaps),
//!   2. crawls concurrently, also following internal links (same host),
//!   3. saves each page's raw HTML under ./output/<url-path>/index.html,
//!   4. writes ./pages.csv with columns: title, url, characters
//!      (`characters` = count of visible text, HTML stripped).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressStyle};
use scraper::{Html, Selector};
use url::Url;

const DEFAULT_BASE: &str = "";
const OUTPUT_DIR: &str = "output";
const CSV_PATH: &str = "pages.csv";
const CONCURRENCY: usize = 32;
const USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) localGrabber/0.1 (+site archival)";

/// Resolved crawl configuration.
struct Config {
    base: Url,
    host: String,
    sitemap: String,
}

/// Parse CLI args: `local-grabber [BASE_URL] [SITEMAP_URL]`.
///
/// - `BASE_URL`    starting point / scope host (default: the leu-partner site).
/// - `SITEMAP_URL` optional sitemap index; defaults to `<base>/sitemap_index.xml`.
fn parse_config() -> Result<Config> {
    let mut args = std::env::args().skip(1).peekable();

    // Support a `-h/--help` flag.
    if let Some(a) = args.peek() {
        if a == "-h" || a == "--help" {
            println!(
                "Usage: local-grabber [BASE_URL] [SITEMAP_URL]\n\n\
                 BASE_URL     site to crawl (default: {DEFAULT_BASE})\n\
                 SITEMAP_URL  sitemap index (default: <base>/sitemap_index.xml)\n\n\
                 Saves an HTML mirror under ./{OUTPUT_DIR}/ and a table at ./{CSV_PATH}."
            );
            std::process::exit(0);
        }
    }

    let base_arg = args.next().unwrap_or_else(|| DEFAULT_BASE.to_string());
    if base_arg.is_empty() {
        anyhow::bail!(
            "missing BASE_URL.\nUsage: local-grabber <BASE_URL> [SITEMAP_URL]"
        );
    }
    let base = Url::parse(&base_arg)
        .with_context(|| format!("invalid BASE_URL: {base_arg:?}"))?;
    if base.scheme() != "http" && base.scheme() != "https" {
        anyhow::bail!("BASE_URL must be http(s): {base_arg:?}");
    }
    let host = base
        .host_str()
        .with_context(|| format!("BASE_URL has no host: {base_arg:?}"))?
        .to_string();

    let sitemap = match args.next() {
        Some(s) => s,
        None => base
            .join("/sitemap_index.xml")
            .context("deriving default sitemap URL")?
            .to_string(),
    };

    Ok(Config { base, host, sitemap })
}

/// A successfully fetched & processed page.
struct Record {
    title: String,
    url: String,
    characters: usize,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = parse_config()?;
    println!("Crawling {} (host scope: {})", cfg.base, cfg.host);

    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .build()
        .context("building HTTP client")?;

    // 1. Seed the frontier from the sitemap(s) plus the homepage.
    let mut frontier: Vec<Url> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();

    if let Some(base) = normalize(&cfg.base) {
        if visited.insert(base.as_str().to_string()) {
            frontier.push(base);
        }
    }

    println!("Seeding from sitemap: {}", cfg.sitemap);
    match collect_sitemap_urls(&client, &cfg.sitemap).await {
        Ok(urls) => {
            for u in urls {
                if let Some(n) = normalize(&u) {
                    if in_scope(&n, &cfg.host) && visited.insert(n.as_str().to_string()) {
                        frontier.push(n);
                    }
                }
            }
        }
        Err(e) => eprintln!("WARN: sitemap seeding failed: {e:#}"),
    }
    println!("Seeded {} URL(s) from sitemap(s).", frontier.len());

    // 2. Round-based concurrent BFS. Each round fetches the current frontier
    //    and gathers newly discovered, in-scope links for the next round.
    //    Each URL is processed on its own spawned task so HTML parsing runs in
    //    parallel across the multi-threaded runtime; a semaphore caps in-flight
    //    work at CONCURRENCY.
    let out_root = Arc::new(PathBuf::from(OUTPUT_DIR));
    let sem = Arc::new(tokio::sync::Semaphore::new(CONCURRENCY));
    let mut records: Vec<Record> = Vec::new();
    let mut round = 0usize;

    // Progress bar whose length is the total number of unique URLs discovered
    // so far; it grows as link-following finds more pages.
    let pb = Arc::new(ProgressBar::new(visited.len() as u64));
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} pages ({per_sec}, eta {eta}) {msg}",
        )
        .unwrap()
        .progress_chars("=>-"),
    );

    while !frontier.is_empty() {
        round += 1;
        pb.println(format!(
            "Round {round}: fetching {} page(s) (discovered so far: {})",
            frontier.len(),
            visited.len()
        ));

        let current = std::mem::take(&mut frontier);

        // Spawn one task per URL; the semaphore bounds concurrency.
        let mut handles = Vec::with_capacity(current.len());
        for u in current {
            let client = client.clone();
            let out_root = Arc::clone(&out_root);
            let pb = Arc::clone(&pb);
            let sem = Arc::clone(&sem);
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire().await.expect("semaphore closed");
                fetch_and_process(&client, &u, &out_root, &pb).await
            }));
        }

        let joined = futures::future::join_all(handles).await;
        let results: Vec<Option<PageResult>> = joined
            .into_iter()
            .map(|r| r.unwrap_or(None)) // a panicked task -> treat as skipped
            .collect();

        let mut new_links = 0usize;
        for res in results.into_iter().flatten() {
            records.push(res.record);
            for link in res.links {
                if let Some(n) = normalize(&link) {
                    if in_scope(&n, &cfg.host) && visited.insert(n.as_str().to_string()) {
                        frontier.push(n);
                        new_links += 1;
                    }
                }
            }
        }
        // Grow the bar's total to include URLs discovered this round.
        pb.set_length(visited.len() as u64);
        if new_links > 0 {
            pb.println(format!("Round {round}: discovered {new_links} new URL(s)"));
        }
    }

    pb.finish_with_message("crawl complete");

    // 3. Write the CSV (sorted by URL for deterministic output).
    records.sort_by(|a, b| a.url.cmp(&b.url));
    let mut wtr = csv::Writer::from_path(CSV_PATH)
        .with_context(|| format!("creating {CSV_PATH}"))?;
    wtr.write_record(["title", "url", "characters"])?;
    for r in &records {
        wtr.write_record([&r.title, &r.url, &r.characters.to_string()])?;
    }
    wtr.flush()?;

    println!(
        "Done. {} page(s) saved under ./{OUTPUT_DIR}/, CSV at ./{CSV_PATH}",
        records.len()
    );
    Ok(())
}

/// Outcome of processing one page: its CSV record plus discovered links.
struct PageResult {
    record: Record,
    links: Vec<Url>,
}

/// Fetch a single URL, save its HTML, extract title/text/links.
/// Returns `None` (after logging) on any error or non-HTML response so the
/// crawl keeps going.
async fn fetch_and_process(
    client: &reqwest::Client,
    url: &Url,
    out_root: &Path,
    pb: &ProgressBar,
) -> Option<PageResult> {
    // Always advance the bar for this URL, whatever the outcome.
    let _guard = StepGuard { pb };
    pb.set_message(truncate_msg(url.as_str()));

    let resp = match client.get(url.clone()).send().await {
        Ok(r) => r,
        Err(e) => {
            pb.println(format!("WARN  GET failed   {url}  ({e})"));
            return None;
        }
    };

    let status = resp.status();
    if !status.is_success() {
        pb.println(format!("WARN  HTTP {status}   {url}"));
        return None;
    }

    // Only process HTML documents.
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let is_html =
        content_type.contains("text/html") || content_type.contains("application/xhtml");
    if !is_html {
        pb.println(format!("SKIP  {content_type:<24} {url}"));
        return None;
    }

    let body = match resp.text().await {
        Ok(b) => b,
        Err(e) => {
            pb.println(format!("WARN  read body failed   {url}  ({e})"));
            return None;
        }
    };

    // Save raw HTML into the path-mirroring tree.
    let saved_path = match url_to_path(out_root, url) {
        Some(path) => {
            if let Some(parent) = path.parent() {
                if let Err(e) = tokio::fs::create_dir_all(parent).await {
                    pb.println(format!("WARN  mkdir failed   {}  ({e})", parent.display()));
                }
            }
            if let Err(e) = tokio::fs::write(&path, &body).await {
                pb.println(format!("WARN  write failed   {}  ({e})", path.display()));
            }
            Some(path)
        }
        None => {
            pb.println(format!("WARN  unmappable URL   {url}"));
            None
        }
    };

    // Parse once; extract title, visible text, and links.
    let (title, characters, links) = {
        let doc = Html::parse_document(&body);
        let title = extract_title(&doc);
        let characters = visible_text(&doc).chars().count();
        let links = extract_links(&doc, url);
        (title, characters, links)
    };

    pb.println(format!(
        "OK    {characters:>6} chars  {links:>3} links  -> {}  [{}]",
        saved_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<not saved>".into()),
        truncate_msg(&title),
        links = links.len(),
    ));

    Some(PageResult {
        record: Record {
            title,
            url: url.as_str().to_string(),
            characters,
        },
        links,
    })
}

/// Advances the progress bar by one when dropped, so every processed URL counts
/// regardless of which early-return path it takes.
struct StepGuard<'a> {
    pb: &'a ProgressBar,
}

impl Drop for StepGuard<'_> {
    fn drop(&mut self) {
        self.pb.inc(1);
    }
}

/// Shorten a string for single-line progress display.
fn truncate_msg(s: &str) -> String {
    const MAX: usize = 60;
    if s.chars().count() <= MAX {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(MAX - 1).collect();
        format!("{truncated}…")
    }
}

/// First `<title>` text, falling back to the first `<h1>`, whitespace-collapsed.
fn extract_title(doc: &Html) -> String {
    let title_sel = Selector::parse("title").unwrap();
    if let Some(el) = doc.select(&title_sel).next() {
        let t = collapse_ws(&el.text().collect::<String>());
        if !t.is_empty() {
            return t;
        }
    }
    let h1_sel = Selector::parse("h1").unwrap();
    if let Some(el) = doc.select(&h1_sel).next() {
        return collapse_ws(&el.text().collect::<String>());
    }
    String::new()
}

/// Concatenated visible text, with `<script>/<style>/<noscript>` removed and
/// whitespace collapsed.
///
/// scraper/CSS selectors can't express "exclude descendants of script/style",
/// so we walk the tree with `traverse()` and skip the open..close span of any
/// non-rendered element using a depth counter.
fn visible_text(doc: &Html) -> String {
    use ego_tree::iter::Edge;

    // Start from <body> when present, otherwise the document root.
    let body_sel = Selector::parse("body").unwrap();
    let start = doc
        .select(&body_sel)
        .next()
        .map(|b| *b)
        .unwrap_or_else(|| doc.tree.root());

    let mut out = String::new();
    let mut skip_depth: usize = 0;

    for edge in start.traverse() {
        match edge {
            Edge::Open(node) => {
                if let Some(el) = node.value().as_element() {
                    if matches!(
                        el.name(),
                        "script" | "style" | "noscript" | "template"
                    ) {
                        skip_depth += 1;
                    }
                } else if skip_depth == 0 {
                    if let Some(text) = node.value().as_text() {
                        out.push_str(text);
                        out.push(' ');
                    }
                }
            }
            Edge::Close(node) => {
                if let Some(el) = node.value().as_element() {
                    if matches!(
                        el.name(),
                        "script" | "style" | "noscript" | "template"
                    ) {
                        skip_depth = skip_depth.saturating_sub(1);
                    }
                }
            }
        }
    }

    collapse_ws(&out)
}

/// All absolute, resolved `<a href>` targets on the page.
fn extract_links(doc: &Html, base: &Url) -> Vec<Url> {
    let sel = Selector::parse("a[href]").unwrap();
    let mut links = Vec::new();
    for el in doc.select(&sel) {
        if let Some(href) = el.value().attr("href") {
            let href = href.trim();
            if href.is_empty()
                || href.starts_with('#')
                || href.starts_with("mailto:")
                || href.starts_with("tel:")
                || href.starts_with("javascript:")
            {
                continue;
            }
            if let Ok(abs) = base.join(href) {
                links.push(abs);
            }
        }
    }
    links
}

/// Normalize a URL for dedup/scope: only http(s), drop fragment & query,
/// lower-case host. Returns `None` for non-web schemes.
fn normalize(u: &Url) -> Option<Url> {
    if u.scheme() != "http" && u.scheme() != "https" {
        return None;
    }
    let mut n = u.clone();
    n.set_fragment(None);
    n.set_query(None);
    Some(n)
}

/// True if the URL is in crawl scope: same host, http(s), not an asset file.
fn in_scope(u: &Url, host: &str) -> bool {
    if u.host_str() != Some(host) {
        return false;
    }
    let path = u.path().to_ascii_lowercase();
    const ASSET_EXTS: &[&str] = &[
        ".jpg", ".jpeg", ".png", ".gif", ".webp", ".svg", ".ico", ".css",
        ".js", ".pdf", ".zip", ".mp4", ".mp3", ".woff", ".woff2", ".ttf",
        ".eot", ".xml", ".json", ".webmanifest",
    ];
    !ASSET_EXTS.iter().any(|ext| path.ends_with(ext))
}

/// Map a URL to a filesystem path under `root`, mirroring the URL path.
/// Trailing-slash / extensionless paths become a directory + `index.html`.
fn url_to_path(root: &Path, u: &Url) -> Option<PathBuf> {
    let mut path = root.to_path_buf();

    let raw = u.path(); // already percent-decoded? No: keep decoding ourselves.
    let segments: Vec<String> = raw
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| percent_decode(s))
        .collect();

    // Reject traversal / unsafe segments.
    for seg in &segments {
        if seg == ".." || seg == "." || seg.contains('/') || seg.contains('\0') {
            return None;
        }
    }

    // Decide whether the final segment is a file (has an extension) or a
    // directory. Trailing slash, empty path, or no extension => directory.
    let ends_with_slash = raw.ends_with('/') || raw.is_empty();
    let last_has_ext = segments
        .last()
        .map(|s| Path::new(s).extension().is_some())
        .unwrap_or(false);

    if ends_with_slash || !last_has_ext {
        for seg in &segments {
            path.push(sanitize(seg));
        }
        path.push("index.html");
    } else {
        // last segment is a file like "foo.html"
        for seg in &segments[..segments.len() - 1] {
            path.push(sanitize(seg));
        }
        path.push(sanitize(segments.last().unwrap()));
    }

    Some(path)
}

/// Minimal percent-decoding for path segments.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Replace filesystem-hostile characters in a single path segment.
fn sanitize(seg: &str) -> String {
    seg.chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect()
}

/// Collapse all runs of whitespace to single spaces and trim.
fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Fetch the sitemap index and all referenced sub-sitemaps, returning every
/// `<loc>` URL that points at a page (not at another sitemap).
async fn collect_sitemap_urls(client: &reqwest::Client, index_url: &str) -> Result<Vec<Url>> {
    let mut page_urls: Vec<Url> = Vec::new();
    let mut to_fetch = vec![index_url.to_string()];
    let mut fetched: HashSet<String> = HashSet::new();

    while let Some(sm) = to_fetch.pop() {
        if !fetched.insert(sm.clone()) {
            continue;
        }
        let xml = client
            .get(&sm)
            .send()
            .await
            .with_context(|| format!("GET {sm}"))?
            .text()
            .await
            .with_context(|| format!("reading {sm}"))?;

        let (locs, is_index) = parse_sitemap(&xml);
        for loc in locs {
            if let Ok(u) = Url::parse(&loc) {
                if is_index {
                    to_fetch.push(loc);
                } else {
                    page_urls.push(u);
                }
            }
        }
    }

    Ok(page_urls)
}

/// Parse a sitemap or sitemap-index XML. Returns the `<loc>` values and whether
/// the document was a `<sitemapindex>` (vs a `<urlset>`).
fn parse_sitemap(xml: &str) -> (Vec<String>, bool) {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut locs = Vec::new();
    let mut is_index = false;
    let mut in_loc = false;
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name();
                match name.as_ref() {
                    b"sitemapindex" => is_index = true,
                    b"loc" => in_loc = true,
                    _ => {}
                }
            }
            Ok(Event::Text(t)) if in_loc => {
                if let Ok(s) = t.unescape() {
                    locs.push(s.into_owned());
                }
            }
            Ok(Event::End(e)) => {
                if e.local_name().as_ref() == b"loc" {
                    in_loc = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    (locs, is_index)
}
