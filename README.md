Dont use this, you dont want to use this. this is pure slop I made for a one-off task to convert an entire sitetree into docx


# localGrabber

Crawls a website into a local mirror and a CSV summary.

1. Seeds URLs from the site's XML sitemap index (and every sub-sitemap).
2. Crawls concurrently, also following internal links on the same host.
3. Saves each page's **raw HTML** under `./output/<url-path>/index.html`.
4. Writes `./pages.csv` with columns `title, url, characters`, where
   `characters` is the number of **visible-text** characters on the page
   (HTML/script/style stripped, whitespace collapsed, counted as Unicode
   scalars so umlauts/ß count as one each).

## Usage


```sh
nix run "github:OriCat101/localGrabber"#default -- [URL]
```

Outputs:

- `output/` — the mirrored HTML tree.
- `pages.csv` — the table, sorted by URL.

## Configuration

The target site and crawl parameters are constants at the top of
`src/main.rs` (`BASE`, `HOST`, `SITEMAP_INDEX`, `CONCURRENCY`, …). To crawl a
different site, change `BASE`/`HOST`/`SITEMAP_INDEX`. If the site has no
sitemap, the link-following crawl still discovers pages from the homepage.

## Notes

there is also the convert output to convert the site to docx
