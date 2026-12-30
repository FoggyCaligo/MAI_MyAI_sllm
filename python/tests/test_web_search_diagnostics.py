"""Web-search diagnostics retain the original provider failure contract."""
from __future__ import annotations

import logging
import threading

import pytest
from ddgs.exceptions import DDGSException, RatelimitException, TimeoutException

from mai.tools import web as web_module
from mai.agent.tool_errors import tool_failure_payload


@pytest.fixture(autouse=True)
def _offline_ddgs_tests(monkeypatch):
    monkeypatch.setenv("MAI_PYTHON_ENABLE_CHROMIUM_SEARCH", "0")
    monkeypatch.delenv("MAI_WEB_SEARCH_REGION", raising=False)


class FakeDDGS:
    def __init__(self, *, timeout: int):
        assert timeout == 60

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        return False

    def text(self, query: str, *, page: int, **kwargs):
        assert query == "test news"
        if page == 2:
            raise TimeoutError("provider request timed out")
        return [{"href": "https://example.com/first", "title": "First", "body": "From first page"}]


def test_web_search_fails_with_original_cause_and_page_diagnostics(monkeypatch, caplog):
    monkeypatch.setattr(web_module, "DDGS", FakeDDGS)
    caplog.set_level(logging.INFO, logger="uvicorn.error")

    with pytest.raises(web_module.WebSearchError) as caught:
        web_module.web_search("test news")

    failure = caught.value
    assert failure.query == "test news"
    assert failure.provider == "ddgs"
    assert failure.page == 2
    assert failure.completed_pages == 1
    assert failure.cause_type == "TimeoutError"
    assert failure.cause_message == "provider request timed out"
    assert isinstance(failure.__cause__, TimeoutError)
    assert "provider request timed out" in str(failure)
    assert "page=2" in str(failure)
    assert "page=1" in caplog.text
    assert "completed_pages=1" in caplog.text


def test_web_search_provider_initialization_failure_has_no_page(monkeypatch):
    class BrokenDDGS:
        def __init__(self, *, timeout: int):
            raise ConnectionError("could not initialize")

    monkeypatch.setattr(web_module, "DDGS", BrokenDDGS)
    with pytest.raises(web_module.WebSearchError) as caught:
        web_module.web_search("test news")
    failure = caught.value
    assert failure.page is None
    assert failure.completed_pages == 0
    assert failure.cause_type == "ConnectionError"
    assert isinstance(failure.__cause__, ConnectionError)


def test_web_search_success_retains_ranked_results(monkeypatch):
    class SuccessfulDDGS(FakeDDGS):
        def text(self, query: str, *, page: int, **kwargs):
            return [{"href": f"https://example.com/{page}", "title": f"Page {page}", "body": "News"}]

    monkeypatch.setattr(web_module, "DDGS", SuccessfulDDGS)
    result = web_module.web_search("test news")
    assert result["provider_pages"] == 3
    assert [item["rank"] for item in result["results"]] == [1, 2, 3]
    assert result["stopped_on_empty_page"] is None


@pytest.mark.parametrize("empty_page", [2, 3])
def test_later_empty_page_returns_existing_results_and_stops(monkeypatch, caplog, empty_page):
    calls = []

    class EmptyLaterDDGS(FakeDDGS):
        def text(self, query, *, page, **kwargs):
            calls.append(page)
            if page == empty_page:
                return []
            return [{"href": f"https://example.com/{page}", "title": f"Page {page}", "body": "Observed"}]

    monkeypatch.setattr(web_module, "DDGS", EmptyLaterDDGS)
    caplog.set_level(logging.INFO, logger="uvicorn.error")
    result = web_module.web_search("test news")
    assert calls == list(range(1, empty_page + 1))
    assert result["provider_pages"] == empty_page - 1
    assert result["stopped_on_empty_page"] == empty_page
    assert result["status"] == "results"
    assert result["suggested_next_action"] is None
    assert [item["url"] for item in result["results"]] == [
        f"https://example.com/{page}" for page in range(1, empty_page)
    ]
    assert "pagination ended" in caplog.text


def test_ambiguous_provider_exception_on_later_page_is_failure(monkeypatch):
    class AmbiguousDDGS(FakeDDGS):
        def text(self, query, *, page, **kwargs):
            if page == 2:
                raise DDGSException("No results found.")
            return [{"href": "https://example.com/1", "title": "Result"}]

    monkeypatch.setattr(web_module, "DDGS", AmbiguousDDGS)
    with pytest.raises(web_module.WebSearchError) as raised:
        web_module.web_search("test news")
    assert raised.value.page == 2
    assert raised.value.completed_pages == 1
    assert isinstance(raised.value.__cause__, DDGSException)

@pytest.mark.parametrize("error,failure_page", [
    (DDGSException("No results found."), 1),
    *((error, page) for error in [
        DDGSException("No results found. Provider request failed."),
        DDGSException(TimeoutError("No results found.")),
        TimeoutException("No results found."),
        RatelimitException("No results found."),
        ValueError("No results found."),
    ] for page in [1, 2]),
])
def test_first_page_and_non_empty_result_errors_remain_failures(monkeypatch, error, failure_page):
    class BrokenDDGS(FakeDDGS):
        def text(self, query, *, page, **kwargs):
            if page == failure_page:
                raise error
            return [{"href": "https://example.com/first", "title": "First", "body": "Observed"}]

    monkeypatch.setattr(web_module, "DDGS", BrokenDDGS)
    with pytest.raises(web_module.WebSearchError) as caught:
        web_module.web_search("test news")
    assert caught.value.page == failure_page
    assert caught.value.completed_pages == failure_page - 1
    assert caught.value.__cause__ is error


def test_empty_later_page_without_usable_previous_results_is_not_success(monkeypatch):
    class NoUsableDDGS(FakeDDGS):
        def text(self, query, *, page, **kwargs):
            if page == 1:
                return [{"title": "Missing URL", "body": "Cannot form a result"}]
            raise DDGSException("No results found.")

    monkeypatch.setattr(web_module, "DDGS", NoUsableDDGS)
    with pytest.raises(web_module.WebSearchError) as caught:
        web_module.web_search("test news")
    assert caught.value.page == 1
    assert caught.value.result["failure_kind"] == "invalid_response"


def test_first_empty_provider_page_is_successful_no_results(monkeypatch):
    calls = []

    class EmptyDDGS(FakeDDGS):
        def text(self, query, *, page, **kwargs):
            calls.append(page)
            return []

    monkeypatch.setattr(web_module, "DDGS", EmptyDDGS)
    result = web_module.web_search("test news")
    assert calls == [1]
    assert result["status"] == "no_results"
    assert result["message"] == "이 검색어로 확인된 결과가 없습니다."
    assert result["results"] == []
    assert result["stopped_on_empty_page"] == 1
    assert result["search_scope"] == "requested_query"
    assert result["suggested_next_action"]["type"] == "reformulate_query"
    assert result["suggested_next_action"]["mandatory"] is False
    assert "동의어" in result["suggested_next_action"]["guidance"]


def test_filtered_out_provider_records_are_not_genuine_empty_results(monkeypatch):
    class InvalidRowsDDGS(FakeDDGS):
        def text(self, query, *, page, **kwargs):
            return [{"title": "no URL"}]

    monkeypatch.setattr(web_module, "DDGS", InvalidRowsDDGS)
    with pytest.raises(web_module.WebSearchError) as caught:
        web_module.web_search("test news")
    assert caught.value.result["status"] == "provider_error"
    assert caught.value.result["failure_kind"] == "invalid_response"



def test_timeout_falls_back_once_to_google_and_reports_backend(monkeypatch, caplog):
    requests = []

    class TimeoutThenGoogle(FakeDDGS):
        def text(self, query, *, page, backend=None, **kwargs):
            requests.append((page, backend))
            if page == 2 and backend is None:
                raise TimeoutException("provider timed out")
            return [{"href": f"https://example.org/{page}",
                     "title": f"Result {page}", "body": "Evidence"}]

    monkeypatch.setattr(web_module, "DDGS", TimeoutThenGoogle)
    caplog.set_level(logging.INFO, logger="uvicorn.error")
    result = web_module.web_search("test news")
    assert requests == [(1, None), (2, None), (2, "google"), (3, None)]
    assert result["provider_pages"] == 3
    assert result["fallback_backend"] == "google"
    assert result["fallback_pages"] == [2]
    assert [row["url"] for row in result["results"]] == [
        "https://example.org/1", "https://example.org/2", "https://example.org/3"
    ]
    assert "primary timeout" in caplog.text
    assert "fallback succeeded" in caplog.text


def test_wrapped_structural_timeout_triggers_google(monkeypatch):
    requests = []

    class WrappedTimeout(FakeDDGS):
        def text(self, query, *, page, backend=None, **kwargs):
            requests.append((page, backend))
            if backend is None:
                try:
                    raise TimeoutError("low-level socket timed out")
                except TimeoutError as cause:
                    raise DDGSException("upstream unavailable") from cause
            return [{"href": "https://example.org/google", "title": "Google result"}]

    monkeypatch.setattr(web_module, "DDGS", WrappedTimeout)
    result = web_module.web_search("test news")
    assert requests == [(1, None), (1, "google"), (2, None), (2, "google"),
                        (3, None), (3, "google")]
    assert result["fallback_pages"] == [1, 2, 3]
    assert len(result["results"]) == 1


@pytest.mark.parametrize("original", [
    DDGSException("error sending request > os error 10060"),
    DDGSException("No results found."),
    RatelimitException("search rate limited"),
])
def test_untyped_provider_errors_do_not_trigger_fallback(monkeypatch, original):
    backends = []

    class UntypedFailure(FakeDDGS):
        def text(self, query, *, backend=None, **kwargs):
            backends.append(backend)
            raise original

    monkeypatch.setattr(web_module, "DDGS", UntypedFailure)
    with pytest.raises(web_module.WebSearchError) as caught:
        web_module.web_search("test news")
    assert backends == [None]
    assert caught.value.__cause__ is original


def test_google_fallback_failure_propagates_explicitly(monkeypatch):
    requests = []
    fallback_error = DDGSException("Google unavailable")

    class BothFail(FakeDDGS):
        def text(self, query, *, backend=None, **kwargs):
            requests.append(backend)
            if backend is None:
                raise TimeoutException("primary timeout")
            raise fallback_error

    monkeypatch.setattr(web_module, "DDGS", BothFail)
    with pytest.raises(web_module.WebSearchError) as caught:
        web_module.web_search("test news")
    assert requests == [None, "google"]
    assert caught.value.__cause__ is fallback_error


@pytest.mark.parametrize(("configured", "expected"), [(None, "wt-wt"), ("kr-ko", "kr-ko")])
def test_search_region_default_and_override_reach_all_ddgs_paths(monkeypatch, configured, expected):
    calls = []
    if configured is not None:
        monkeypatch.setenv("MAI_WEB_SEARCH_REGION", configured)

    class SearchDDGS(FakeDDGS):
        def text(self, query, *, page, region, backend=None, **kwargs):
            calls.append((page, region, backend))
            if page == 1 and backend is None:
                raise TimeoutException("temporary failure")
            return [] if page == 2 else [{"href": "https://example.com", "title": "Observed"}]

    monkeypatch.setattr(web_module, "DDGS", SearchDDGS)
    response = web_module.web_search("test news")
    assert calls == [(1, expected, None), (1, expected, "google"), (2, expected, None)]
    assert response["region"] == expected


def test_chromium_block_and_ddgs_ambiguous_failure_keep_original_type(monkeypatch):
    monkeypatch.setenv("MAI_PYTHON_ENABLE_CHROMIUM_SEARCH", "1")
    original = DDGSException("No results found.")

    def blocked(*args):
        raise web_module.SearchProviderBlockedError("Google returned its challenge endpoint")

    class AmbiguousDDGS(FakeDDGS):
        def text(self, *args, **kwargs):
            raise original

    monkeypatch.setattr(web_module, "_chromium_search", blocked)
    monkeypatch.setattr(web_module, "DDGS", AmbiguousDDGS)
    with pytest.raises(web_module.WebSearchError) as caught:
        web_module.web_search("test news")
    error = caught.value
    assert error.__cause__ is original
    payload = tool_failure_payload(error)
    assert payload["ok"] is False
    assert payload["details"]["status"] == "provider_error"
    assert payload["details"]["failure_kind"] == "unconfirmed_provider_failure"
    assert payload["details"]["cause_type"] == "DDGSException"
    assert "SearchProviderBlockedError" in payload["details"]["chromium_error"]


@pytest.mark.parametrize(("url", "status"), [
    ("https://www.google.com/sorry/index", 200),
    ("https://www.google.com/search", 429),
    ("https://www.google.com/search", 403),
])
def test_google_challenge_is_an_explicit_provider_failure(url, status):
    with pytest.raises(web_module.SearchProviderBlockedError):
        web_module._check_google_search_response(url, status)


def test_normal_google_navigation_is_not_a_challenge():
    web_module._check_google_search_response("https://www.google.com/search?q=example", 200)


def test_google_http_error_is_not_empty_results():
    with pytest.raises(web_module.SearchProviderProtocolError):
        web_module._check_google_search_response("https://www.google.com/search", 503)


def test_auto_search_returns_first_results_without_waiting_for_other_providers(monkeypatch):
    monkeypatch.setenv("MAI_PYTHON_ENABLE_CHROMIUM_SEARCH", "1")
    started = threading.Barrier(3)
    release = threading.Event()
    other_finished = threading.Event()
    ddgs_finished = threading.Event()

    def search(query, maximum, provider):
        started.wait(timeout=3)
        if provider == "bing":
            return {"provider": "playwright_bing", "status": "results",
                    "results": [{"rank": 1, "title": "Found", "url": "https://example.org"}]}
        try:
            assert release.wait(timeout=3)
            raise TimeoutError("slow provider")
        finally:
            other_finished.set()

    def ddgs(*args):
        started.wait(timeout=3)
        try:
            assert release.wait(timeout=3)
            raise web_module._SearchSuperseded()
        finally:
            ddgs_finished.set()

    monkeypatch.setattr(web_module, "_chromium_search", search)
    monkeypatch.setattr(web_module, "_ddgs_search", ddgs)
    try:
        result = web_module.web_search("test news")
        assert result["provider"] == "playwright_bing"
        assert result["provider_attempts"] == [
            {"provider": "bing", "status": "results"},
            {"provider": "naver", "status": "not_waited"},
            {"provider": "ddgs", "status": "not_waited"},
        ]
        assert not other_finished.is_set()
        assert not ddgs_finished.is_set()
    finally:
        release.set()
        assert other_finished.wait(timeout=3)
        assert ddgs_finished.wait(timeout=3)


def test_explicit_provider_does_not_silently_switch(monkeypatch):
    monkeypatch.setenv("MAI_PYTHON_ENABLE_CHROMIUM_SEARCH", "1")
    calls = []
    cause = web_module.SearchProviderBlockedError("blocked")

    def search(query, maximum, provider):
        calls.append(provider)
        raise cause

    monkeypatch.setattr(web_module, "_chromium_search", search)
    with pytest.raises(web_module.WebSearchError) as caught:
        web_module.web_search("test news", provider="naver")
    assert calls == ["naver"]
    assert caught.value.provider == "naver"
    assert caught.value.__cause__ is cause
    assert caught.value.result["provider_attempts"][0]["failure_kind"] == "access_blocked"


def test_auto_browser_failures_fall_back_to_ddgs_once(monkeypatch):
    monkeypatch.setenv("MAI_PYTHON_ENABLE_CHROMIUM_SEARCH", "1")
    calls = []
    def search(query, maximum, provider):
        calls.append(provider)
        raise web_module.SearchProviderProtocolError("invalid response")
    class EmptyDDGS(FakeDDGS):
        def text(self, *args, **kwargs):
            calls.append("ddgs")
            return []
    monkeypatch.setattr(web_module, "_chromium_search", search)
    monkeypatch.setattr(web_module, "DDGS", EmptyDDGS)
    result = web_module.web_search("test news")
    assert sorted(calls) == ["bing", "ddgs", "naver"]
    assert result["status"] == "no_results"
    assert [x["status"] for x in result["provider_attempts"]] == ["provider_error", "provider_error", "no_results"]


def test_unexpected_programming_error_not_hidden_by_another_provider(monkeypatch):
    monkeypatch.setenv("MAI_PYTHON_ENABLE_CHROMIUM_SEARCH", "1")
    calls = []
    def search(query, maximum, provider):
        calls.append(provider)
        raise TypeError("implementation bug")
    monkeypatch.setattr(web_module, "_chromium_search", search)
    monkeypatch.setattr(web_module, "_ddgs_search", lambda *args: {"status": "no_results", "results": []})
    with pytest.raises(TypeError, match="implementation bug"):
        web_module.web_search("test news")
    assert "bing" in calls or "naver" in calls


def test_bing_decodes_observed_redirect_and_deduplicates():
    import base64
    from urllib.parse import urlencode

    target = "https://example.org/article?q=1"
    encoded = base64.urlsafe_b64encode(target.encode()).decode().rstrip("=")
    redirect = "https://www.bing.com/ck/a?" + urlencode({"u": "a1" + encoded})
    rows = [
        {"url": redirect, "title": "Observed title", "snippet": "Observed summary"},
        {"url": target, "title": "Duplicate"},
        {"url": "https://www.bing.com/ck/a?u=invalid", "title": "Unknown redirect"},
        {"url": "javascript:alert(1)", "title": "Unsafe scheme"},
    ]
    result = web_module._browser_search_results("bing", rows, 4)
    assert result == [{"rank": 1, "url": target, "title": "Observed title", "snippet": "Observed summary"}]


def test_naver_results_preserve_displayed_title_and_url():
    rows = [{"url": "https://example.org/post", "title": "제목", "snippet": "검색 요약"}]
    assert web_module._browser_search_results("naver", rows, 5) == [
        {"rank": 1, **rows[0]},
    ]


def test_browser_provider_cannot_return_empty_unrecognized_results():
    with pytest.raises(web_module.SearchProviderProtocolError):
        web_module._browser_search_results("naver", [{"url": "https://example.org", "title": ""}], 5)


def test_naver_wrong_endpoint_is_not_a_successful_empty_search():
    with pytest.raises(web_module.SearchProviderProtocolError):
        web_module._check_browser_search_response("naver", "https://search.naver.com/other", 200)

