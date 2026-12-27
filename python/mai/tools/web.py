"""General public-web search and page-reading native MAI tools.

Provider/network/protocol failures remain explicit. ``web_fetch`` accepts only
public HTTP(S) destinations and validates every redirect target before access.
"""
from __future__ import annotations

import base64
import binascii
import ipaddress
import os
import logging
import math
import socket
from typing import Any, Literal
from urllib.parse import parse_qs, urlencode, urljoin, urlsplit

import httpx
from bs4 import BeautifulSoup
from ddgs import DDGS
from ddgs.exceptions import DDGSException, RatelimitException, TimeoutException
from pydantic import BaseModel, ConfigDict, Field

from .registry import ToolRegistry


_LOG = logging.getLogger("uvicorn.error")

WEB_SEARCH_PAGE_COUNT = 3
WEB_SEARCH_DEFAULT_REGION = "wt-wt"
WEB_SEARCH_BROWSER_PROVIDERS = ("bing", "naver")
WebSearchProvider = Literal["auto", "bing", "naver", "google", "ddgs"]
WEB_SEARCH_DEFAULT_RESULTS = 10
WEB_SEARCH_MAX_RESULTS = 15
WEB_SEARCH_SNIPPET_CHARS = 160
# Identify the application, never its operator. Wikimedia accepted this project URL
# in the 2026-11-09 Portable Python HTTPX check (HTTP 200).
WEB_FETCH_USER_AGENT = "MAI/0.1 (https://github.com/FoggyCaligo/MAI_MyAI_sllm) httpx"


class WebSearchError(RuntimeError):
    """Search failure with structured provider and request-stage diagnostics."""

    def __init__(
        self, *, query: str, page: int | None, completed_pages: int,
        original: Exception, region: str = WEB_SEARCH_DEFAULT_REGION,
        chromium_error: str | None = None, provider: str = "ddgs",
        provider_attempts: list[dict[str, object]] | None = None,
    ) -> None:
        self.query = query
        self.provider = provider
        self.page = page
        self.completed_pages = completed_pages
        self.cause_type = type(original).__name__
        self.cause_message = str(original)
        self.region = region
        self.chromium_error = chromium_error
        self.result = {
            "status": "provider_error",
            "provider": self.provider,
            "region": region,
            "page": page,
            "completed_pages": completed_pages,
            "failure_kind": _search_failure_kind(original),
            "cause_type": self.cause_type,
            "cause_message": self.cause_message,
            "chromium_error": chromium_error,
            "provider_attempts": list(provider_attempts or []),
        }
        super().__init__(
            f"web search failed: provider={self.provider} region={region} page={page} "
            f"completed_pages={completed_pages} cause_type={self.cause_type} "
            f"cause={self.cause_message!r} chromium_error={chromium_error!r} query={query!r}"
        )


class SearchProviderProtocolError(RuntimeError):
    """The response could not establish either results or a genuine empty result."""


class SearchProviderBlockedError(RuntimeError):
    """The search provider explicitly refused browser access."""


class WebFetchError(RuntimeError):
    """A public web page could not be retrieved or decoded."""


class WebSearchInput(BaseModel):
    model_config = ConfigDict(extra="forbid")
    query: str = Field(min_length=1, description="Web search query")
    provider: WebSearchProvider = Field(default="auto", description="auto: Bing, then Naver, then DDGS on provider failure; or select a single provider explicitly")
    max_results: int = Field(
        default=WEB_SEARCH_DEFAULT_RESULTS,
        ge=1,
        le=WEB_SEARCH_MAX_RESULTS,
        description="Maximum number of merged ranked results returned across up to three provider pages",
    )


class WebFetchInput(BaseModel):
    model_config = ConfigDict(extra="forbid")
    url: str = Field(min_length=1, description="Public HTTP or HTTPS URL to read")
    max_chars: int = Field(default=33333, ge=1, le=500000)


def _compact_search_text(value: object, *, max_chars: int) -> str | None:
    if value is None:
        return None
    text = str(value).strip()
    if not text:
        return None
    if len(text) <= max_chars:
        return text
    return text[: max_chars - 1] + "…"


def _is_search_timeout(exc: BaseException) -> bool:
    """Recognize timeout by structured exception type, never message text."""
    seen: set[int] = set()
    current: BaseException | None = exc
    while current is not None and id(current) not in seen:
        seen.add(id(current))
        if isinstance(current, (TimeoutException, TimeoutError, httpx.TimeoutException)):
            return True
        current = current.__cause__ or current.__context__
    return False


def _search_failure_kind(exc: Exception) -> str:
    """Use exception types, not ambiguous provider message text."""
    if _is_search_timeout(exc):
        return "timeout"
    if isinstance(exc, RatelimitException):
        return "rate_limited"
    if isinstance(exc, SearchProviderBlockedError):
        return "access_blocked"
    if isinstance(exc, SearchProviderProtocolError):
        return "invalid_response"
    if isinstance(exc, (ConnectionError, httpx.NetworkError)):
        return "connection_error"
    if isinstance(exc, DDGSException):
        # DDGS conflates genuine empty results with upstream failures.
        return "unconfirmed_provider_failure"
    return "provider_failure"


def _check_google_search_response(url: str, status: int | None) -> None:
    """Detect an explicit challenge endpoint/status, not page-language keywords."""
    target = urlsplit(url)
    if target.hostname in {"google.com", "www.google.com"} and target.path.split("/")[1:2] == ["sorry"]:
        raise SearchProviderBlockedError("Google returned its challenge endpoint")
    if status is None:
        raise SearchProviderProtocolError("Chromium search navigation returned no HTTP response")
    if status in {403, 429}:
        raise SearchProviderBlockedError(f"Google search HTTP {status}")
    if status >= 400:
        raise SearchProviderProtocolError(f"Google search HTTP {status}")


_BROWSER_SEARCH_ENDPOINTS = {
    "bing": ("https://www.bing.com/search", "q", "li.b_algo h2 a:visible"),
    "naver": (
        "https://search.naver.com/search.naver",
        "query",
        '#main_pack a[data-heatmap-target=".link"]:has(> span.sds-comps-text-ellipsis-1):visible',
    ),
    "google": ("https://www.google.com/search", "q", "a:has(h3):visible"),
}


def _observed_http_url(value: object) -> str | None:
    if not isinstance(value, str) or not value.strip():
        return None
    try:
        parsed = urlsplit(value)
        if (parsed.scheme not in {"http", "https"} or not parsed.hostname
                or parsed.username or parsed.password):
            return None
    except ValueError:
        return None
    return value


def _bing_result_url(value: object) -> str | None:
    """Decode only Bing's observed a1 redirect format; never guess a destination."""
    url = _observed_http_url(value)
    if url is None:
        return None
    parsed = urlsplit(url)
    if parsed.hostname not in {"bing.com", "www.bing.com"} or parsed.path != "/ck/a":
        return url
    targets = parse_qs(parsed.query).get("u", [])
    if len(targets) != 1 or not targets[0].startswith("a1"):
        return None
    encoded = targets[0][2:]
    try:
        raw = base64.b64decode(encoded + "=" * (-len(encoded) % 4), altchars=b"-_", validate=True)
        return _observed_http_url(raw.decode("utf-8"))
    except (binascii.Error, ValueError, UnicodeError):
        return None


def _browser_search_results(provider: str, items: list[dict[str, object]], max_results: int) -> list[dict[str, object]]:
    results: list[dict[str, object]] = []
    seen: set[str] = set()
    for item in items:
        url = _bing_result_url(item.get("url")) if provider == "bing" else _observed_http_url(item.get("url"))
        title = _compact_search_text(item.get("title"), max_chars=200)
        if not url or not title or url in seen:
            continue
        seen.add(url)
        results.append({
            "rank": len(results) + 1, "title": title, "url": url,
            "snippet": _compact_search_text(item.get("snippet"), max_chars=WEB_SEARCH_SNIPPET_CHARS),
        })
        if len(results) >= max_results:
            break
    if not results:
        raise SearchProviderProtocolError(f"{provider} returned no recognizable visible search results")
    return results


def _check_browser_search_response(provider: str, url: str, status: int | None) -> None:
    if provider == "google":
        _check_google_search_response(url, status)
        return
    if status is None:
        raise SearchProviderProtocolError(f"{provider} navigation returned no HTTP response")
    if status in {403, 429}:
        raise SearchProviderBlockedError(f"{provider} search HTTP {status}")
    if status >= 400:
        raise SearchProviderProtocolError(f"{provider} search HTTP {status}")
    expected = urlsplit(_BROWSER_SEARCH_ENDPOINTS[provider][0])
    actual = urlsplit(url)
    if (actual.hostname, actual.path) != (expected.hostname, expected.path):
        raise SearchProviderProtocolError(f"{provider} navigation did not return the search endpoint")


def _chromium_search(query: str, max_results: int, provider: str) -> dict[str, object]:
    """Isolated browser search. Hidden or unrecognized results are not evidence."""
    from playwright.sync_api import Error as PlaywrightError, TimeoutError as PlaywrightTimeoutError, sync_playwright

    endpoint, parameter, selector = _BROWSER_SEARCH_ENDPOINTS[provider]
    params = {parameter: query}
    if provider in {"bing", "google"}:
        params["hl"] = "ko"
    try:
        with sync_playwright() as playwright:
            options = {"headless": True}
            if os.getenv("MAI_PYTHON_CHROME_PATH"):
                options["executable_path"] = os.environ["MAI_PYTHON_CHROME_PATH"]
            browser = playwright.chromium.launch(**options)
            try:
                context = browser.new_context(accept_downloads=False, service_workers="block")
                def authorize(route):
                    try:
                        _validate_public_url(route.request.url)
                    except (ValueError, RuntimeError):
                        route.abort()
                    else:
                        route.continue_()
                context.route("**/*", authorize)
                page = context.new_page()
                response = page.goto(endpoint + "?" + urlencode(params),
                                     wait_until="domcontentloaded", timeout=30000)
                _check_browser_search_response(provider, page.url, response.status if response else None)
                matching = page.locator(selector)
                matching.first.wait_for(timeout=12000)
                if provider == "naver":
                    # Search-result title and description links are distinctly
                    # marked by Naver's rendered component structure.
                    rows = matching.evaluate_all("""nodes => {
                        const summaries = new Map();
                        for (const a of document.querySelectorAll('#main_pack a[data-heatmap-target=".link"]')) {
                            const body = a.querySelector(':scope > span.sds-comps-text-type-body1');
                            if (body && a.getClientRects().length && getComputedStyle(a).visibility === 'visible') {
                                summaries.set(a.href, body.innerText);
                            }
                        }
                        return nodes.map(a => ({
                            title: a.querySelector(':scope > span.sds-comps-text-ellipsis-1').innerText,
                            url: a.href, snippet: summaries.get(a.href) || ''
                        }));
                    }""")
                elif provider == "bing":
                    rows = matching.evaluate_all("""nodes => nodes.map(a => ({
                        title: a.innerText, url: a.href,
                        snippet: a.closest('li.b_algo')?.querySelector('.b_caption p')?.innerText || ''
                    }))""")
                else:
                    rows = matching.evaluate_all(
                        "nodes => nodes.map(a => ({title:a.querySelector('h3').innerText,url:a.href}))"
                    )
                results = _browser_search_results(provider, rows, max_results)
            finally:
                browser.close()
    except PlaywrightTimeoutError as exc:
        raise TimeoutError(f"{provider} visible search results timed out") from exc
    except PlaywrightError as exc:
        raise SearchProviderProtocolError(f"{provider} browser request failed: {exc}") from exc
    return {"query": query, "provider": f"playwright_{provider}", "results": results,
            "status": "results", "message": None, "search_scope": "requested_query",
            "suggested_next_action": None}


def _provider_attempt(provider: str, exc: Exception) -> dict[str, object]:
    return {"provider": provider, "status": "provider_error",
            "failure_kind": _search_failure_kind(exc), "cause_type": type(exc).__name__,
            "cause_message": str(exc)}


def web_search(query: str, max_results: int = WEB_SEARCH_DEFAULT_RESULTS, provider: WebSearchProvider = "auto") -> dict[str, object]:
    clean_query = query.strip()
    if not clean_query:
        raise ValueError("query must be non-empty")
    if not 1 <= max_results <= WEB_SEARCH_MAX_RESULTS:
        raise ValueError(f"max_results must be between 1 and {WEB_SEARCH_MAX_RESULTS}")

    region = os.getenv("MAI_WEB_SEARCH_REGION", WEB_SEARCH_DEFAULT_REGION).strip()
    if not region:
        raise ValueError("MAI_WEB_SEARCH_REGION must be non-empty")
    if provider not in ("auto", "ddgs", *_BROWSER_SEARCH_ENDPOINTS):
        raise ValueError("Unsupported web search provider")
    browser_error = None
    attempts: list[dict[str, object]] = []
    browser_enabled = os.getenv("MAI_PYTHON_ENABLE_CHROMIUM_SEARCH", "1") != "0"
    if provider in _BROWSER_SEARCH_ENDPOINTS and not browser_enabled:
        raise ValueError("Browser search is disabled by configuration")
    browser_providers = WEB_SEARCH_BROWSER_PROVIDERS if provider == "auto" else (
        (provider,) if provider in _BROWSER_SEARCH_ENDPOINTS else ()
    )
    if browser_enabled:
        for browser_provider in browser_providers:
            try:
                result = _chromium_search(clean_query, max_results, browser_provider)
                result["provider_attempts"] = [*attempts, {"provider": browser_provider, "status": "results"}]
                return result
            except (SearchProviderBlockedError, SearchProviderProtocolError, TimeoutError) as exc:
                attempts.append(_provider_attempt(browser_provider, exc))
                browser_error = "; ".join(
                    f"{a['provider']}: {a['cause_type']}: {a['cause_message']}" for a in attempts
                )
                _LOG.warning("Chromium search failed provider=%s: %s", browser_provider, exc)
                if provider != "auto":
                    raise WebSearchError(
                        query=clean_query, page=None, completed_pages=0, original=exc,
                        region=region, provider=browser_provider, chromium_error=browser_error,
                        provider_attempts=attempts,
                    ) from exc

    results_per_page = max(1, math.ceil(max_results / WEB_SEARCH_PAGE_COUNT))
    merged: list[dict[str, Any]] = []
    seen_urls: set[str] = set()

    page: int | None = None
    completed_pages = 0
    stopped_on_empty_page: int | None = None
    fallback_pages: list[int] = []
    try:
        with DDGS(timeout=60) as ddgs:
            for page in range(1, WEB_SEARCH_PAGE_COUNT + 1):
                try:
                    raw_results = list(ddgs.text(
                        clean_query,
                        max_results=results_per_page,
                        page=page,
                        region=region,
                        safesearch="moderate",
                    ))
                except Exception as initial_exc:
                    if not _is_search_timeout(initial_exc):
                        raise
                    _LOG.warning(
                        "MAI web_search primary timeout provider=ddgs page=%d "
                        "cause_type=%s; retrying backend=google once",
                        page, type(initial_exc).__name__,
                    )
                    # A timeout must remain visible even if Google succeeds.
                    # Any Google failure is reported by the outer error boundary.
                    raw_results = list(ddgs.text(
                        clean_query,
                        max_results=results_per_page,
                        page=page,
                        region=region,
                        safesearch="moderate",
                        backend="google",
                    ))
                    fallback_pages.append(page)
                    _LOG.info(
                        "MAI web_search fallback succeeded provider=ddgs "
                        "backend=google page=%d unique_results_before_page=%d",
                        page, len(merged),
                    )
                if not raw_results:
                    stopped_on_empty_page = page
                    _LOG.info(
                        "MAI web_search pagination ended provider=ddgs empty_page=%d completed_pages=%d unique_results=%d",
                        page, completed_pages, len(merged),
                    )
                    break
                usable_records = 0
                for raw in raw_results:
                    url_value = raw.get("href") or raw.get("url")
                    if not isinstance(url_value, str) or not url_value.strip():
                        continue
                    url = url_value.strip()
                    usable_records += 1
                    if url in seen_urls:
                        continue
                    seen_urls.add(url)
                    merged.append({
                        "title": _compact_search_text(raw.get("title"), max_chars=200),
                        "url": url,
                        "snippet": _compact_search_text(
                            raw.get("body"),
                            max_chars=WEB_SEARCH_SNIPPET_CHARS,
                        ),
                    })
                if not usable_records:
                    raise SearchProviderProtocolError("Provider returned non-empty records without usable URLs")
                completed_pages = page
                _LOG.info(
                    "MAI web_search page completed provider=ddgs page=%d total_pages=%d unique_results=%d",
                    page, WEB_SEARCH_PAGE_COUNT, len(merged),
                )
    except Exception as exc:
        _LOG.exception(
            "MAI web_search failed provider=ddgs page=%s completed_pages=%d query=%r",
            page, completed_pages, clean_query,
        )
        raise WebSearchError(
            query=clean_query, page=page, completed_pages=completed_pages,
            original=exc, region=region, chromium_error=browser_error,
            provider_attempts=[*attempts, _provider_attempt("ddgs", exc)],
        ) from exc

    results = [
        {"rank": rank, **item}
        for rank, item in enumerate(merged[:max_results], start=1)
    ]
    return {
        "query": clean_query,
        "provider": "ddgs",
        "region": region,
        "chromium_error": browser_error,
        "provider_attempts": [*attempts, {"provider": "ddgs", "status": "results" if results else "no_results"}],
        "provider_pages": completed_pages,
        "fallback_backend": "google" if fallback_pages else None,
        "fallback_pages": fallback_pages,
        "stopped_on_empty_page": stopped_on_empty_page,
        "results": results,
        "status": "results" if results else "no_results",
        "message": None if results else "이 검색어로 확인된 결과가 없습니다.",
        "search_scope": "requested_query",
        "suggested_next_action": (
            None if results else {
                "type": "reformulate_query",
                "guidance": (
                    "다른 키워드, 동의어, 언어 또는 더 넓은 검색 범위로 재검색을 고려하세요. "
                    "이번 검색의 0건 결과는 정보가 존재하지 않는다는 증거가 아닙니다."
                ),
                "mandatory": False,
            }
        ),
    }


def _validate_public_url(url: str) -> str:
    parsed = urlsplit(url)
    if parsed.scheme not in {"http", "https"}:
        raise ValueError("web_fetch supports only http and https URLs")
    if parsed.username is not None or parsed.password is not None:
        raise ValueError("web_fetch URLs must not contain credentials")
    if not parsed.hostname:
        raise ValueError("web_fetch URL is missing a hostname")
    try:
        addresses = socket.getaddrinfo(parsed.hostname, parsed.port or (443 if parsed.scheme == "https" else 80), type=socket.SOCK_STREAM)
    except socket.gaierror as exc:
        raise WebFetchError(f"failed to resolve host: {parsed.hostname}") from exc
    resolved = {item[4][0] for item in addresses}
    if not resolved:
        raise WebFetchError(f"host resolved to no addresses: {parsed.hostname}")
    for address in resolved:
        ip = ipaddress.ip_address(address)
        if not ip.is_global:
            raise WebFetchError(f"web_fetch refuses non-public destination address: {address}")
    return url


def web_fetch(url: str, max_chars: int = 33333) -> dict[str, object]:
    current = _validate_public_url(url.strip())
    max_redirects = 5
    try:
        with httpx.Client(timeout=20, follow_redirects=False, headers={"User-Agent": WEB_FETCH_USER_AGENT}) as client:
            for redirect_count in range(max_redirects + 1):
                response = client.get(current)
                if response.status_code in {301, 302, 303, 307, 308}:
                    location = response.headers.get("location")
                    if not location:
                        raise WebFetchError("redirect response is missing Location header")
                    if redirect_count >= max_redirects:
                        raise WebFetchError("web_fetch exceeded redirect limit")
                    current = _validate_public_url(urljoin(current, location))
                    continue
                response.raise_for_status()
                break
            else:
                raise WebFetchError("web_fetch failed to resolve redirect chain")
    except WebFetchError:
        raise
    except Exception as exc:
        _LOG.exception("MAI web_fetch failed url=%r cause_type=%s", current, type(exc).__name__)
        raise WebFetchError(
            f"web fetch failed for URL {current!r}: "
            f"cause_type={type(exc).__name__} cause={str(exc)!r}"
        ) from exc

    content_type = response.headers.get("content-type", "").split(";", 1)[0].strip().lower()
    if content_type not in {"text/html", "application/xhtml+xml", "text/plain"}:
        raise WebFetchError(f"unsupported web content type: {content_type or '<missing>'}")

    text = response.text
    title: str | None = None
    links: list[dict[str, object]] = []
    pagination: dict[str, object] = {"next": [], "prev": [], "navigation": []}
    if content_type in {"text/html", "application/xhtml+xml"}:
        soup = BeautifulSoup(text, "html.parser")
        if soup.title and soup.title.string:
            title = soup.title.string.strip()
        # Keep native link targets: get_text() alone loses all navigation URLs.
        # No URL guessing: only return destinations actually present in the HTML.
        def link_record(node: Any) -> dict[str, object] | None:
            href = node.get("href")
            if not isinstance(href, str) or not href.strip():
                return None
            target = urljoin(current, href.strip())
            if urlsplit(target).scheme not in {"http", "https"}:
                return None
            rel = node.get("rel") or []
            return {
                "text": node.get_text(" ", strip=True),
                "url": target,
                "rel": list(rel),
                "aria_current": node.get("aria-current"),
            }

        for node in soup.select("a[href]"):
            record = link_record(node)
            if record is not None:
                links.append(record)
                for relation in ("next", "prev"):
                    if relation in record["rel"]:
                        pagination[relation].append(record["url"])
        for node in soup.select("link[href][rel]"):
            record = link_record(node)
            if record is not None:
                for relation in ("next", "prev"):
                    if relation in record["rel"]:
                        pagination[relation].append(record["url"])

        # A navigation region containing an explicitly marked current page
        # supplies structured pagination candidates without text heuristics.
        for nav in soup.select("nav, [role='navigation']"):
            if not nav.select("[aria-current='page']"):
                continue
            records = [record for anchor in nav.select("a[href]")
                       if (record := link_record(anchor)) is not None]
            pagination["navigation"].extend(records)
        for node in soup(["script", "style", "noscript", "template"]):
            node.decompose()
        text = soup.get_text("\n", strip=True)

    truncated = len(text) > max_chars
    if truncated:
        text = text[:max_chars]
    return {
        "url": url,
        "final_url": current,
        "status_code": response.status_code,
        "content_type": content_type,
        "title": title,
        "text": text,
        "truncated": truncated,
        "links": links,
        "pagination": pagination,
    }


def register_web_tools(registry: ToolRegistry, *, timeout_seconds: float | None = 30) -> None:
    registry.add(
        name="web_search",
        description=(
            "Search the current public web. Use this for information that may have changed, recent news, "
            "external facts not present in memory or local files, or when the user explicitly asks to search "
            "the web. Auto searches Bing, then Naver, then DDGS only after provider failures; "
            "use provider=naver or provider=bing to choose a specific source and search again for independent coverage. "
            "DDGS queries up to three provider result pages; returns one compact list "
            "of ranked titles, URLs, and short snippets. If a later page has no results, earlier results remain "
            "valid; provider_pages reports completed pages and stopped_on_empty_page identifies that stop. "
            "A completed search with zero matches returns status=no_results and an optional "
                        "reformulate_query suggestion. Zero matches for a query do not prove absence. "
                        "Provider exceptions (including ambiguous no-results exceptions), rate limits "
                        "and connection failures remain explicit failures. "
            "Use web_fetch for page contents."
        ),
        input_model=WebSearchInput,
        handler=web_search,
        timeout_seconds=timeout_seconds,
        category="web",
    )
    registry.add(
        name="web_fetch",
        description=(
            "Read a specific public HTTP(S) document without executing JavaScript. For JS-rendered pages use browser_open. Supports HTML and "
            "plain text. Returns text plus actual HTML link labels/absolute URLs and structural pagination hints (rel next/prev, navigation with aria-current=page). Follow returned page URLs with subsequent web_fetch calls; do not invent page numbers. Validates public redirect destinations and refuses private-network addresses."
        ),
        input_model=WebFetchInput,
        handler=web_fetch,
        timeout_seconds=timeout_seconds,
        category="web",
    )
