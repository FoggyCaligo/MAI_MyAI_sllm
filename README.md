# MAI — 개인 AI 에이전트

현재 실제 운용 및 기능 개발의 기준은 **Python 런타임(`python/`)**이다.
일반 모드는 로컬 llama.cpp(GGUF)와 선택적 클라우드 모델을 지원하고,
Lite 모드는 로컬 LLM 서버 없이 OpenRouter 등 클라우드 모델만 사용한다.
이전 Rust 전환 실험 코드는 저장소에서 제거했으며, 기록은 Git 이력에 보존한다. 앞으로 개발은 Python을 기준으로 진행한다.

## 시작하기

저장소를 복제한 후 `python/`으로 이동한다.

```bash
cd python
./mai.sh setup
./mai.sh check
./start.sh
```

저사양 PC에서 클라우드 LLM을 사용하려면 다음과 같이 설치·실행한다.

```bash
cd python
./mai.sh setup --lite
./mai.sh check --lite
./start.sh --lite
```

Windows PowerShell에서는 `.\python\mai.ps1 setup -Lite`, `.\python\mai.ps1 start -Lite`를 사용할 수 있다.
클라우드 모델은 `python/.env`에 API 키와 허용 목록을 설정한다.
웹 UI 기본 주소는 http://127.0.0.1:8000이며, Tailscale 등 외부 공개와 원격 PC 워커는 별도 구성이다.

## 현재 문서

- [Python MAI 안내](python/README.md)
- [설치·설정·실행](python/setup.md)
- [클라우드 모델 및 Lite 모드](python/docs/cloud-model-providers.md)
- [음성 입력·복수 보이스 프로필](python/docs/voice-stt.md)
- [최종 답변 검증기](python/docs/verifier.md)
- [실행 구조](python/docs/architecture.md)
- [전체 문서 현행화 점검](python/docs/documentation-status.md)

개인 대화, 기억, 음성 프로필 및 인증 정보는 공개 Git 저장소에 커밋하지 않는다.
라이선스: [AGPL-3.0-only](LICENSE). 원저작자 표기는 [NOTICE](NOTICE)를 따른다.

