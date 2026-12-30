"""OpenRouter 전체 카탈로그 허용, 캐시 및 오류 계약의 오프라인 회귀 테스트."""
import asyncio
import os
import unittest
from unittest.mock import patch

import httpx

from mai.llm import cloud_api
from mai.llm.errors import ModelProtocolError, ModelRequestError


class OpenRouterCatalogTests(unittest.TestCase):
    def setUp(self):
        env = patch.dict(os.environ, {
            "OPENROUTER_API_KEY": "test-key", "MAI_OPENROUTER_MODELS": "*",
            "OPENAI_API_KEY": "", "ANTHROPIC_API_KEY": "",
        })
        env.start()
        self.addCleanup(env.stop)
        for name, value in (
            ("_openrouter_catalog_key", None), ("_openrouter_catalog_ids", ()),
            ("_openrouter_catalog_expires", 0.0), ("_openrouter_catalog_lock", asyncio.Lock()),
        ):
            mock = patch.object(cloud_api, name, value)
            mock.start()
            self.addCleanup(mock.stop)

    def client(self, handler):
        original = httpx.AsyncClient
        return patch.object(
            cloud_api.httpx, "AsyncClient",
            side_effect=lambda **kwargs: original(transport=httpx.MockTransport(handler), **kwargs),
        )

    def test_wildcard_expands_exact_catalog_with_cache_and_explicit_ids(self):
        calls = []

        def handler(request):
            calls.append(request)
            self.assertEqual(request.url.path, "/api/v1/models")
            self.assertEqual(request.url.params["output_modalities"], "text")
            self.assertEqual(request.url.params["endpoints"], "/api/v1/chat/completions")
            self.assertEqual(request.headers["Authorization"], "Bearer test-key")
            return httpx.Response(200, json={"data": [
                {"id": "vendor/model"}, {"id": "vendor/model:free"}, {"id": "vendor/model"},
            ]})

        os.environ["MAI_OPENROUTER_MODELS"] = "*,vendor/model:nitro"
        with self.client(handler):
            expected = ("openrouter:vendor/model", "openrouter:vendor/model:free",
                        "openrouter:vendor/model:nitro")
            self.assertEqual(asyncio.run(cloud_api.refresh_configured_models()), expected)
            self.assertEqual(asyncio.run(cloud_api.refresh_configured_models()), expected)
            self.assertEqual(cloud_api.configured_models(), expected)
        self.assertEqual(len(calls), 1)

    def test_explicit_list_or_missing_key_never_queries_catalog(self):
        with self.client(lambda _: self.fail("Unexpected catalog request")):
            os.environ["MAI_OPENROUTER_MODELS"] = "vendor/model"
            self.assertEqual(asyncio.run(cloud_api.refresh_configured_models()), ("openrouter:vendor/model",))
            os.environ["MAI_OPENROUTER_MODELS"] = "*"
            os.environ.pop("OPENROUTER_API_KEY")
            self.assertEqual(asyncio.run(cloud_api.refresh_configured_models()), ())

    def test_http_error_and_malformed_response_are_explicit(self):
        with self.client(lambda _: httpx.Response(503)):
            with self.assertRaises(ModelRequestError):
                asyncio.run(cloud_api.refresh_configured_models())
        with self.client(lambda _: httpx.Response(200, json={"data": [{}]})):
            with self.assertRaises(ModelProtocolError):
                asyncio.run(cloud_api.refresh_configured_models())
        self.assertEqual(cloud_api.configured_models(), ())

    def test_expiry_refresh_and_key_change_never_reuses_old_catalog(self):
        responses = iter(["vendor/old", "vendor/new", "vendor/other"])
        with self.client(lambda _: httpx.Response(200, json={"data": [{"id": next(responses)}]})):
            self.assertEqual(asyncio.run(cloud_api.refresh_configured_models()), ("openrouter:vendor/old",))
            cloud_api._openrouter_catalog_expires = 0
            self.assertEqual(asyncio.run(cloud_api.refresh_configured_models()), ("openrouter:vendor/new",))
            os.environ["OPENROUTER_API_KEY"] = "different-key"
            self.assertEqual(cloud_api.configured_models(), ())
            self.assertEqual(asyncio.run(cloud_api.refresh_configured_models()), ("openrouter:vendor/other",))
