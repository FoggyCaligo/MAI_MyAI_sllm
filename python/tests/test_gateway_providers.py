import asyncio
import json
import httpx
import pytest
from mai.llm import cloud_api as api
from mai.llm.models import ModelConfig, ChatRequest

@pytest.fixture(autouse=True)
def env(monkeypatch):
    for k in ("OPENROUTER_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "AI_GATEWAY_API_KEY", "REQUESTY_API_KEY"):
        monkeypatch.delenv(k, raising=False)
    monkeypatch.setattr(api, "_gateway_catalog", {})
    monkeypatch.setattr(api, "_gateway_locks", {p: asyncio.Lock() for p in api._GATEWAY_CATALOGS})

@pytest.mark.parametrize("provider,key,host,path",[
    ("vercel","AI_GATEWAY_API_KEY","ai-gateway.vercel.sh","/v1/models"),
    ("requesty","REQUESTY_API_KEY","router.requesty.ai","/v1/models/chat"),
])
def test_gateway_catalog_and_chat(monkeypatch,provider,key,host,path):
    monkeypatch.setenv(key,"test-key")
    monkeypatch.setenv(f"MAI_{provider.upper()}_MODELS","*,vendor/flex:flex")
    monkeypatch.setenv("OPENROUTER_SERVICE_TIER","flex")
    original=httpx.AsyncClient
    calls=[]
    def handler(req):
        calls.append(req)
        assert req.url.host==host and req.headers["Authorization"]=="Bearer test-key"
        if req.method=="GET":
            assert req.url.path==path
            row={"id":"vendor/model","type":"language","tags":["vision"],"supports_vision_inline":True}
            return httpx.Response(200,json={"data":[row,{**row,"id":"vendor/model:flex"}]})
        assert req.url.path=="/v1/chat/completions"
        body=json.loads(req.content)
        assert body["model"]=="vendor/model" and "service_tier" not in body
        return httpx.Response(200,json={"choices":[{"message":{"content":None,"tool_calls":[{"id":"call1","type":"function","function":{"name":"test","arguments":"{}"}}]}}]})
    monkeypatch.setattr(api.httpx,"AsyncClient",lambda **kw:original(transport=httpx.MockTransport(handler),**kw))
    model=provider+":vendor/model"
    assert asyncio.run(api.refresh_configured_models())==(model,)
    assert asyncio.run(api.gateway_supports_vision(model))
    adapter=api.CloudAPIAdapter(provider,ModelConfig(model="vendor/model"))
    turn=asyncio.run(adapter.chat(ChatRequest(messages=({"role":"user","content":"test"},))))
    assert turn.assistant_message["tool_calls"][0]["id"]=="call1"
    assert len(calls)==2
    with pytest.raises(ValueError):
        api.CloudAPIAdapter(provider,ModelConfig(model="vendor/model:flex"))
    monkeypatch.delenv(key)
    assert api.configured_models()==()

def test_vercel_non_language_models_excluded(monkeypatch):
    monkeypatch.setenv("AI_GATEWAY_API_KEY","test")
    monkeypatch.setenv("MAI_VERCEL_MODELS","*")
    original=httpx.AsyncClient
    monkeypatch.setattr(api.httpx,"AsyncClient",lambda **kw:original(transport=httpx.MockTransport(lambda _:httpx.Response(200,json={"data":[{"id":"vendor/image","type":"image"},{"id":"vendor/chat","type":"language"}]})),**kw))
    assert asyncio.run(api.refresh_configured_models())==("vercel:vendor/chat",)
