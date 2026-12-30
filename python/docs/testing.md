# MAI Python 회귀 테스트

저장소의 `python/`에서 개발 의존성을 설치한 뒤 실행한다.

```bash
cd python
python -m pip install -e ".[dev]"
bash scripts/test-mai.sh contracts
bash scripts/test-mai.sh all
```

스크립트는 자신의 위치를 기준으로 `python/`으로 이동한다. `contracts`는 네이티브 도구 프롬프트·카탈로그 JSON·스키마·실행 문맥·host/client 라우팅을, `all`은 전체 Python 테스트를 검사한다. 실패하면 0이 아닌 종료 코드를 반환한다.

Windows에서는 Git Bash, Linux에서는 Bash로 실행한다. 직접 실행할 때는 `python/`에서 `python -m pytest -q tests`를 사용한다. 현재 운용 기준은 Python 테스트다. 예전 Rust 실험의 검증 결과와 혼동하지 않는다.

Node.js가 있으면 `node tests/test_chat_recovery_behavior.cjs`, `node tests/test_mobile_chat_recovery.cjs`, `node tests/test_voice_continuous_listening_ui.cjs` 및 나머지 `test_voice*.cjs`를 실행한다. 동작 기반 채팅 복구 테스트는 pytest에서도 Node가 있을 때 자동 실행하며 미설치 시 건너뜀으로 표시한다. `tests/test_lite_mode.py`와 `test_restart_lifecycle.py`는 로컬 모델 서버 없는 시작·모델 조회·재시작 조건을 모의 환경에서 검증한다. 실제 OpenRouter API 및 마이크·GPU 실기기 검증과 구분한다.
