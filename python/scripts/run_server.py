"""프로젝트 루트의 설정과 데이터로 MAI 웹 서버를 실행한다."""
from __future__ import annotations

import argparse
import asyncio
import os
import sys
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT_ROOT))
if __name__ == "__main__":
    os.chdir(PROJECT_ROOT)
    parser = argparse.ArgumentParser()
    parser.add_argument("--lite", action="store_true", help="Run without local GGUF/llama.cpp")
    args = parser.parse_args()
    if args.lite:
        os.environ["LLM_BACKEND"] = "lite"
        os.environ["LLAMACPP_MAIN_VISION"] = "false"

import uvicorn
from portable.restart_mai import register_server, unregister_server

from mai.app.resumable_chat import install as install_resumable_chat
from mai.app.server import app


if __name__ == "__main__":
    lite = os.environ.get("LLM_BACKEND") == "lite"
    if lite:
        from mai.llm.cloud_api import refresh_configured_models
        asyncio.run(refresh_configured_models())
    install_resumable_chat()
    host = os.environ.get("MAI_HOST", "127.0.0.1")
    port = int(os.environ.get("MAI_PORT", "8000"))
    register_server(lite=lite)
    try:
        uvicorn.run(app, host=host, port=port, workers=1)
    finally:
        unregister_server()
