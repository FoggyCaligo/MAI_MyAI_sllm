"""Offline tests for shared Chromium lifecycle and per-search isolation."""
import asyncio
import threading

from mai.tools import search_browser


def test_chromium_reused_across_threads_and_contexts(monkeypatch):
    launches = []
    contexts = []
    closed = []
    stopped = []
    owner_threads = set()

    class Context:
        async def close(self):
            closed.append(self)

    class Browser:
        def is_connected(self):
            return True

        async def new_context(self, **options):
            owner_threads.add(threading.get_ident())
            assert options == {"accept_downloads": False, "service_workers": "block"}
            context = Context()
            contexts.append(context)
            return context

        async def close(self):
            stopped.append("browser")

    class Chromium:
        async def launch(self, **options):
            launches.append(options)
            await asyncio.sleep(0)
            return Browser()

    class Playwright:
        chromium = Chromium()

        async def stop(self):
            stopped.append("playwright")

    class Manager:
        async def start(self):
            return Playwright()

    monkeypatch.setattr(search_browser, "async_playwright", Manager)
    service = search_browser.SearchBrowser()
    results = []

    async def search():
        async with service.context() as context:
            await asyncio.sleep(0)
            return context

    threads = [threading.Thread(target=lambda: results.append(service.run(search()))) for _ in range(2)]
    try:
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(timeout=3)
        assert len(results) == 2
        assert len(launches) == 1
        assert len(contexts) == 2 and contexts[0] is not contexts[1]
        assert set(closed) == set(contexts)
        assert len(owner_threads) == 1
        assert service.run(search()) not in contexts[:2]
        assert len(launches) == 1
    finally:
        service.close()
    assert stopped == ["browser", "playwright"]
