"""Process-scoped Chromium for public search; every search owns a fresh context."""
from __future__ import annotations

import asyncio
import atexit
import os
import threading
from contextlib import asynccontextmanager
from typing import Coroutine, Any, TypeVar

from playwright.async_api import async_playwright

T = TypeVar("T")


class SearchBrowser:
    """Keep Playwright objects on their owning event loop, including shutdown."""

    def __init__(self) -> None:
        self._loop = asyncio.new_event_loop()
        self._lock = threading.Lock()
        self._thread = threading.Thread(target=self._serve, name="mai-search-browser", daemon=True)
        self._started = False
        self._closing = False
        self._playwright = None
        self._browser = None
        self._launch_lock = asyncio.Lock()

    def _serve(self) -> None:
        asyncio.set_event_loop(self._loop)
        try:
            self._loop.run_forever()
        finally:
            self._loop.run_until_complete(self._loop.shutdown_asyncgens())
            self._loop.run_until_complete(self._loop.shutdown_default_executor())
            self._loop.close()

    def run(self, operation: Coroutine[Any, Any, T]) -> T:
        with self._lock:
            if self._closing:
                operation.close()
                raise RuntimeError("Search browser has been shut down")
            if not self._started:
                self._thread.start()
                self._started = True
            future = asyncio.run_coroutine_threadsafe(operation, self._loop)
        return future.result()

    async def _get_browser(self):
        async with self._launch_lock:
            if self._browser is not None and self._browser.is_connected():
                return self._browser
            if self._playwright is None:
                self._playwright = await async_playwright().start()
            options = {"headless": True}
            if path := os.getenv("MAI_PYTHON_CHROME_PATH"):
                options["executable_path"] = path
            self._browser = await self._playwright.chromium.launch(**options)
            return self._browser

    @asynccontextmanager
    async def context(self):
        browser = await self._get_browser()
        context = await browser.new_context(accept_downloads=False, service_workers="block")
        try:
            yield context
        finally:
            await context.close()

    async def _shutdown(self) -> None:
        try:
            if self._browser is not None:
                await self._browser.close()
        finally:
            if self._playwright is not None:
                await self._playwright.stop()

    def close(self) -> None:
        with self._lock:
            if self._closing:
                return
            self._closing = True
            if not self._started:
                self._loop.close()
                return
            future = asyncio.run_coroutine_threadsafe(self._shutdown(), self._loop)
        try:
            future.result()
        finally:
            self._loop.call_soon_threadsafe(self._loop.stop)
            self._thread.join()


SEARCH_BROWSER = SearchBrowser()
atexit.register(SEARCH_BROWSER.close)
