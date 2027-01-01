"""
Comprehensive crawler for cua.ai/docs using Playwright.
Recursively crawls all documentation pages and saves content to JSON files.
"""

import asyncio
from html.parser import HTMLParser
import json
import re
from pathlib import Path
from urllib.parse import urljoin, urlparse

from playwright.async_api import Browser, async_playwright

import sys
sys.path.insert(0, str(Path(__file__).parent / "docs-mcp-server"))
from docs_index import capture_corpus, write_json

# Configuration
BASE_URL = "https://cua.ai"
DOCS_URL = f"{BASE_URL}/docs"
DOCS_HOSTS = {"cua.ai", "www.cua.ai"}
OUTPUT_DIR = Path(__file__).parent.parent / "crawled_data"
MAX_CONCURRENT = 5  # Limit concurrent requests to be polite
DELAY_BETWEEN_REQUESTS = 0.5  # seconds


async def load_docs_page(page, url: str) -> str:
    """Wait for the docs body, not unrelated background network activity."""
    response = await page.goto(url, wait_until="domcontentloaded", timeout=30_000)
    if response is None or not response.ok:
        status = response.status if response is not None else "no response"
        raise RuntimeError(f"HTTP {status}")
    await page.wait_for_selector("article, main", state="attached", timeout=30_000)
    return await page.content()


class HTMLToMarkdown(HTMLParser):
    """Small dependency-free HTML-to-Markdown converter for crawled docs pages.

    Extraction is scoped to the page's main content container (``<article>``,
    falling back to ``<main>``) and site chrome (``nav``/``aside``/``footer``) is
    dropped, so the crawled corpus is the documentation body rather than the
    navigation tree that repeats identically on every page.
    """

    block_tags = {
        "blockquote",
        "br",
        "div",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "li",
        "main",
        "ol",
        "p",
        "pre",
        "section",
        "table",
        "tr",
        "ul",
    }
    # Content of these tags is dropped entirely: non-text assets and the site
    # chrome (sidebar/nav tree, "on this page" aside, footer) that is identical
    # on every page and would otherwise dominate the embedded corpus.
    skip_tags = {"script", "style", "svg", "nav", "aside", "footer"}

    def __init__(self, scope_tag: str | None = None) -> None:
        super().__init__(convert_charrefs=True)
        self.parts: list[str] = []
        self.skip_depth = 0
        self.in_pre = False
        self.cells_in_row = 0
        # When set, only emit text while inside this container; None = emit all.
        self.scope_tag = scope_tag
        self.scope_depth = 0

    @property
    def _capturing(self) -> bool:
        return self.scope_tag is None or self.scope_depth > 0

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag in self.skip_tags:
            self.skip_depth += 1
            return
        if tag == self.scope_tag:
            self.scope_depth += 1
        if self.skip_depth or not self._capturing:
            return
        if tag in self.block_tags:
            self.parts.append("\n")
        if tag == "tr":
            self.cells_in_row = 0
        elif tag in ("td", "th"):
            # Without a separator, adjacent cells fuse into one word.
            if self.cells_in_row:
                self.parts.append(" | ")
            self.cells_in_row += 1
        if tag == "li":
            self.parts.append("- ")
        elif tag == "pre":
            self.in_pre = True
            self.parts.append("\n```\n")
        elif tag == "code" and not self.in_pre:
            self.parts.append("`")

    def handle_endtag(self, tag: str) -> None:
        if tag in self.skip_tags and self.skip_depth:
            self.skip_depth -= 1
            return
        if self.skip_depth:
            return
        if self._capturing:
            if tag == "pre":
                self.in_pre = False
                self.parts.append("\n```\n")
            elif tag == "code" and not self.in_pre:
                self.parts.append("`")
            if tag in self.block_tags:
                self.parts.append("\n")
        if tag == self.scope_tag and self.scope_depth:
            self.scope_depth -= 1

    def handle_data(self, data: str) -> None:
        if self.skip_depth or not self._capturing:
            return
        if self.in_pre:
            # Highlighted code separates its lines and tokens with
            # whitespace-only text nodes; dropping them joins the lines.
            self.parts.append(data)
            return
        text = re.sub(r"\s+", " ", data)
        # Whitespace alone still separates two inline elements, but a run of it
        # must not grow into an indented code block.
        if text != " " or (self.parts and not self.parts[-1][-1:].isspace()):
            self.parts.append(text)

    def markdown(self) -> str:
        # convert_charrefs already decoded the entities; decoding again would
        # turn a documented "&lt;" or "&copy=1" into "<" or a copyright sign.
        text = "".join(self.parts)
        text = re.sub(r"[ \t]+\n", "\n", text)
        text = re.sub(r"\n{3,}", "\n\n", text)
        return text.strip()


def html_to_markdown(page_html: str) -> str:
    # Prefer the main content container so the navigation/sidebar chrome that
    # repeats on every page does not pollute the crawled corpus; fall back to
    # the whole document when neither container is present.
    scope_tag = None
    for tag in ("article", "main"):
        if re.search(rf"<{tag}[\s>]", page_html, re.IGNORECASE):
            scope_tag = tag
            break
    parser = HTMLToMarkdown(scope_tag)
    parser.feed(page_html)
    return parser.markdown()


class DescriptionParser(HTMLParser):
    """The content of the page's first ``<meta name="description">``.

    Parsed, not matched with a pattern: a description may hold either quote
    character, and the attributes may come in any order.
    """

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.description: str | None = None

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag != "meta" or self.description is not None:
            return
        values = dict(attrs)
        if (values.get("name") or "").lower() == "description":
            self.description = values.get("content") or ""


def extract_metadata(page_html: str, title: str) -> dict[str, str]:
    parser = DescriptionParser()
    parser.feed(page_html)
    return {"title": title, "description": parser.description or ""}


class CuaDocsCrawler:
    def __init__(self, output_dir: Path = OUTPUT_DIR):
        self.output_dir = output_dir
        self.visited_urls: set[str] = set()
        self.to_visit: set[str] = set()
        self.failed_urls: set[str] = set()
        self.redirected_urls: set[str] = set()
        self.all_data: list[dict] = []
        self.semaphore = asyncio.Semaphore(MAX_CONCURRENT)

    def normalize_url(self, url: str) -> str:
        """Normalize URL to avoid duplicates"""
        parsed = urlparse(url)
        # Remove trailing slashes and fragments
        path = parsed.path.rstrip("/")
        if parsed.scheme in ("http", "https") and parsed.netloc in DOCS_HOSTS:
            # http:// and www. links name the same pages as the canonical origin.
            return f"{BASE_URL}{path}"
        return f"{parsed.scheme}://{parsed.netloc}{path}"

    def is_valid_url(self, url: str) -> bool:
        """Check if URL should be crawled (only /docs pages)"""
        parsed = urlparse(url)

        # Only crawl cua.ai pages over HTTP, never file: or another scheme
        if parsed.scheme not in ("http", "https") or parsed.netloc not in DOCS_HOSTS:
            return False

        # Only crawl /docs paths
        if parsed.path != "/docs" and not parsed.path.startswith("/docs/"):
            return False

        # Skip non-page resources
        skip_extensions = [
            ".pdf",
            ".png",
            ".jpg",
            ".jpeg",
            ".gif",
            ".svg",
            ".css",
            ".js",
            ".ico",
            ".woff",
            ".woff2",
            ".ttf",
            ".zip",
            ".tar",
            ".gz",
        ]
        if any(parsed.path.lower().endswith(ext) for ext in skip_extensions):
            return False

        return True

    def extract_links(self, html: str, current_url: str) -> set[str]:
        """Extract all internal links from HTML content"""
        links = set()

        # Find all href attributes
        href_pattern = r'href=["\']([^"\']+)["\']'
        matches = re.findall(href_pattern, html, re.IGNORECASE)

        for href in matches:
            try:
                normalized = self.normalize_url(urljoin(current_url, href))
            except ValueError:
                # One malformed link must not fail the page, and with it the crawl.
                continue
            if self.is_valid_url(normalized):
                links.add(normalized)

        return links

    def extract_path_info(self, url: str) -> dict:
        """Extract meaningful path information from URL"""
        parsed = urlparse(url)
        path = parsed.path.removeprefix("/docs").strip("/")
        parts = path.split("/") if path else []

        return {
            "path": path,
            "category": parts[0] if parts else "root",
            "subcategory": parts[1] if len(parts) > 1 else None,
            "page": parts[-1] if parts else "index",
            "depth": len(parts),
        }

    async def crawl_page(self, browser: Browser, url: str) -> dict | None:
        """Crawl a single page"""
        async with self.semaphore:
            page = None
            try:
                print(f"Crawling: {url}")

                page = await browser.new_page()
                page_html = await load_docs_page(page, url)
                if not self.is_valid_url(page.url):
                    # The page moved off the docs; what loaded is not documentation.
                    print(f"Skipping {url}: redirected to {page.url}")
                    self.redirected_urls.add(url)
                    return None
                metadata = extract_metadata(page_html, await page.title())

                # Extract new links from the page
                new_links = self.extract_links(page_html, url)
                for link in new_links:
                    if link not in self.visited_urls and link not in self.to_visit:
                        self.to_visit.add(link)

                path_info = self.extract_path_info(url)

                page_data = {
                    "url": url,
                    "title": metadata["title"],
                    "description": metadata["description"],
                    "markdown": html_to_markdown(page_html),
                    "path_info": path_info,
                    "links_found": list(new_links),
                }

                # Save individual page
                self.save_page(url, page_data)

                await asyncio.sleep(DELAY_BETWEEN_REQUESTS)
                return page_data

            except Exception as e:
                print(f"Error crawling {url}: {e}")
                self.failed_urls.add(url)
                return None
            finally:
                if page is not None:
                    await page.close()

    def save_page(self, url: str, data: dict):
        """Save page data to a JSON file"""
        # Create filename from URL path
        parsed = urlparse(url)
        path = parsed.path.strip("/") or "index"
        filename = path.replace("/", "_") + ".json"

        filepath = self.output_dir / filename
        with open(filepath, "w", encoding="utf-8") as f:
            json.dump(data, f, indent=2, ensure_ascii=False)

    async def crawl_all(self):
        """Main crawl loop"""
        self.output_dir.mkdir(parents=True, exist_ok=True)

        # Discover the public corpus from its canonical root.
        seed_urls = [DOCS_URL]

        for url in seed_urls:
            normalized = self.normalize_url(url)
            if self.is_valid_url(normalized):
                self.to_visit.add(normalized)

        async with async_playwright() as playwright:
            browser = await playwright.chromium.launch(headless=True)
            try:
                while self.to_visit:
                    # Get batch of URLs to crawl
                    batch = []
                    while self.to_visit and len(batch) < MAX_CONCURRENT:
                        url = self.to_visit.pop()
                        if url not in self.visited_urls:
                            batch.append(url)
                            self.visited_urls.add(url)

                    if not batch:
                        break

                    # Crawl batch concurrently
                    tasks = [self.crawl_page(browser, url) for url in batch]
                    results = await asyncio.gather(*tasks)

                    # Collect successful results
                    for result in results:
                        if result:
                            self.all_data.append(result)

                    print(
                        f"Progress: {len(self.visited_urls)} crawled, "
                        f"{len(self.to_visit)} remaining"
                    )
            finally:
                await browser.close()

        corpus = capture_corpus(
            self.all_data, self.visited_urls - self.redirected_urls, self.failed_urls
        )
        temporary = self.output_dir / "_corpus.pending.json"
        write_json(temporary, corpus)
        temporary.replace(self.output_dir / "_corpus.json")

        # Save summary
        summary = {
            "total_pages": len(self.all_data),
            "failed_urls": list(self.failed_urls),
            "redirected_urls": list(self.redirected_urls),
            "all_urls": list(self.visited_urls),
            "categories": self._get_categories(),
        }

        with open(self.output_dir / "_summary.json", "w", encoding="utf-8") as f:
            json.dump(summary, f, indent=2)

        # Save all data in one file too
        with open(self.output_dir / "_all_pages.json", "w", encoding="utf-8") as f:
            json.dump(self.all_data, f, indent=2, ensure_ascii=False)

        print("\nCrawl complete!")
        print(f"Total pages crawled: {len(self.all_data)}")
        print(f"Failed URLs: {len(self.failed_urls)}")
        print(f"Output saved to: {self.output_dir.absolute()}")
        return summary

    def _get_categories(self) -> dict:
        """Get summary of categories crawled"""
        categories = {}
        for page in self.all_data:
            cat = page.get("path_info", {}).get("category", "unknown")
            categories[cat] = categories.get(cat, 0) + 1
        return categories


async def main():
    crawler = CuaDocsCrawler()
    await crawler.crawl_all()


if __name__ == "__main__":
    asyncio.run(main())
