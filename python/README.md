# MAI — 로컬·클라우드 개인 AI 비서

MAI는 대화, 도구 실행, 장기기억, 답변 검증 및 음성 입력을 수행하는 Python 개인 AI 에이전트다. 일반 모드는 llama.cpp(GGUF)와 선택적 OpenRouter·OpenAI·Anthropic 모델을 지원한다. **Lite 모드**는 클라우드 추론만 사용하며 로컬 GGUF나 llama.cpp 서버가 필요하지 않다. Ollama 어댑터·서버·SDK는 사용하지 않는다.

## 실행 및 설치

저장소의 `python/` 디렉터리에서 Git Bash(Windows) 또는 Bash(Ubuntu 24.04 x86-64)를 사용한다.

```bash
./mai.sh setup
./mai.sh check
./mai.sh start
```

Windows PowerShell에서는 `./mai.ps1 setup`, `./mai.ps1 check`, `./mai.ps1 start`, CMD에서는 `mai.cmd`를 사용할 수 있다. 저장소 안의 `mai/`는 Python 패키지 디렉터리이므로 `./mai` 실행 파일은 존재하지 않는다.

`setup`은 공식 배포자 SHA-256으로 고정한 Python·uv·llama.cpp 런타임을 준비하고 `pyproject.toml`의 본체·개발 의존성을 설치한다. 첫 설치 시 Owner 로그인 정보를 요청해 `.env`를 만들며 기존 파일은 덮어쓰지 않는다. 지속 DB의 기본 경로는 `./MAI_MEMORY/`이며, 폴더나 DB가 없으면 최초 실행 시 자동 생성된다. 기존 `.env`에서 DB 경로를 변경했다면 설정값을 확인한다. Linux 실행 파일과 Python 환경은 Linux 호스트 캐시에 설치된다. **일반 모드의 기본 Ornith Q4_K_M GGUF와 대응 BF16 projector는 `setup`으로 SHA-256을 확인해 설치한다.** 다른 모델과 projector는 별도로 준비해야 한다.

`check`는 필수 파일과 GGUF 카탈로그를 확인하지만 GPU 추론 성공을 보장하지 않는다. `start`는 llama.cpp의 단일 상주 모델 라우터를 실행한 뒤 MAI 웹 서버를 시작한다. 기본 웹 주소는 `http://127.0.0.1:8000`이다.

### Lite 모드 (클라우드 모델 전용)

- Linux/Git Bash: `./start.sh --lite` 또는 `./mai.sh start --lite`
- Windows PowerShell: `.\mai.ps1 start -Lite`
- 최초 설치: `./mai.sh setup --lite` 또는 `.\mai.ps1 setup -Lite`
- 종료: `./mai.sh end`, 재시작: `./mai.sh restart` (실행 중인 모드를 유지)
- 기존 일반 모드에서 전환하려면 먼저 정상 종료한 후 Lite 모드로 실행한다.

Lite 모드는 GGUF 목록/파일 검사, llama.cpp 실행 및 로컬 모델 HTTP 조회를 하지 않는다.
재시작 관리자는 Lite 모드에서 API 포트 8000만 확인한다. 모델 API 설정,
로그인, 메모리 DB, Tailscale, 음성인식 설정은 기존대로 사용한다.
저사양 PC에서는 `VOICE_STT_PROVIDER: web_speech`를 권장한다.

`.env`에 OpenRouter API 키와 허용 모델 목록을 설정하고, 여러 클라우드 모델을
허용한 경우 `settings.yaml`에 `MAI_LITE_MODEL: "openrouter:provider/model"`처럼
실제 사용 가능한 모델 ID를 지정한다. 기존 클라우드 기본 모델 또는 마지막으로
선택한 클라우드 모델을 사용할 수 있으며, 허용 모델이 하나뿐이면 해당 모델을 사용한다.
유효한 기본 모델을 결정할 수 없는 경우 오류로 시작을 중단한다.
기존 로컬 모델 선택 기록은 Lite 모드 시작만으로 변경하지 않는다.

장기기억 엔진은 `mai/memory/`의 Native 구현을 사용한다. 기존 `memory_search` 한 개에 MCP_memorizer의 Boolean 및 Fact/Utterance 검색 개선을 통합했다. 문자 경로 분해 알고리즘은 [Sentence_Breaker](https://github.com/FoggyCaligo/Sentence_Breaker/blob/dev/docs/algorithm.md)를 사용한다. [Native 기억 구조와 저장 수명주기](docs/memory.md)를 참고한다.

## 기억·대화 데이터 백업

에이전트의 장기기억과 대화 기록은 기본적으로 저장소 루트의 `MAI_MEMORY/` 폴더에 **SQLite (`.sqlite3`) 파일**로 보관된다. 기억을 백업하거나 다른 컴퓨터로 옮기려면 **MAI를 완전히 종료한 뒤 `MAI_MEMORY/` 폴더 전체를 복사**하면 된다. `memory.sqlite3`는 장기기억, `chat.sqlite3`는 대화 기록, `log.sqlite3`는 실행 로그를 저장한다. `sentence_breaker.sqlite3`는 문장 분리용 데이터다.

실행 중에는 SQLite의 `-wal`·`-shm` 파일이 존재할 수 있으므로 안전한 파일 백업을 위해 종료 후 복사하는 것을 권장한다. 환경변수로 DB 경로를 변경했다면 `MAI_MEMORY/` 대신 해당 경로의 파일도 백업해야 한다. **개인 기억·대화 DB는 공개 Git 저장소에 커밋하지 않는다.**

## 핵심 구성

| 구성 | 위치·역할 |
|---|---|
| 메인·Verifier·기억 추론 | `mai/llm/llamacpp.py`, `cloud_api.py`; Main·Verifier는 선택 모델, 기억 추출은 `MAI_MEMORY_MODEL`로 독립 지정 가능 |
| 에이전트 실행·도구 호출 | `mai/agent/` |
| 사실·수치 검증 | `mai/agent/verification.py` |
| 기억과 검색 | `mai/memory/`, SQLite와 FTS5 |
| 로컬·원격 Native 도구 | `mai/tools/`, `mai/remote/`; Owner는 `switch_workspace`로 host/client 선택 |
| 공개 웹 서버 | `mai/app/`; Tailscale Funnel/Cloudflare는 선택형 별도 기능 |
| Portable 준비·검증 | `mai.sh`, `mai.ps1`, `portable/` |

일반 파일·코드·문서·웹·시장 정보·계산·터미널·브라우저 작업 및 지원 모델의 직접 이미지 입력을 사용할 수 있다. 이미지 파일 선택 및 클립보드 붙여넣기는 전송 전에 썸네일로 확인하고 클릭하여 확대할 수 있다. 브라우저가 이미지 클립보드 접근을 지원하지 않으면 파일 선택을 이용한다. 원격 도구는 인증된 Windows/Linux 워커에서 실행하며 세션이 없으면 로컬로 대체하지 않는다.

## 문서

- [Google Workspace 연동 (Drive, Sheets, Docs, Calendar, Tasks, Gmail)](docs/google-workspace.md)

- [설치·설정·테스트](setup.md)
- [음성 입력: Web Speech·로컬 Whisper STT·복수 화자 프로필](docs/voice-stt.md)
- [클라우드 모델 및 Lite 모드](docs/cloud-model-providers.md)
- [Portable 구조·백업](portable/README.md)
- [실행 구조](docs/architecture.md)
- [답변 검증](docs/verifier.md)
- [장기기억](docs/memory.md)
- [별도 MAI_MEMORY Git 저장소·이전](docs/memory-repository.md)
- [GAIA Benchmark 실행·평가](benchmark/GAIA%20Benchmark/docs/README.md)
- [타임아웃 정책](docs/host-tool-timeouts.md)
- [도구 원문·페이지네이션](docs/TOOL_RESULT_PAGINATION.md)
- [GGUF 선택과 라우터](docs/llamacpp-gguf-model-selection.md)
- [원격 PC 연결 방법 (Windows / Linux)](docs/remote-tool-connection.md)
- [원격 Native 워커 구현 계약](docs/remote-native-worker.md)
- [운영체제·문자 인코딩](docs/platform-boundary.md)
- [전체 문서 현행화 점검 기록](docs/documentation-status.md)

## 음성·검증

로컬 STT는 Owner 계정별로 최대 5개의 목소리를 등록할 수 있다. STT는 `settings.yaml`의 `VOICE_STT_PROVIDER`로 선택한다. 저장소 기본값은 Web Speech, 화자 일치 기준 0.40, 무음 5초다. `.env` 또는 프로세스 환경 변수에 같은 설정을 지정하면 해당 값이 YAML보다 우선한다. 일반 Web Speech 입력 자체는 서버 화자 검증을 사용하지 않지만, 등록 프로필이 있으면 음성 요청 전송 후 작업 및 TTS 중 로컬 화자 검증·Whisper로 끼어들기를 지원한다. 헤더의 방패 버튼은 요청별 최종답변 검증을 켜며 기본 OFF다. 현재 critical 모드는 근거 부족·수치 문제 일부를 경고로 기록하고 명백한 중대 오류·작업 결과 미확인을 차단한다. 상세 계약은 [음성 입력](docs/voice-stt.md), [검증기](docs/verifier.md)를 참고한다.

## 권한과 라이선스

파일 변경과 터미널 명령은 실제 컴퓨터에 반영된다. Owner 접근 자격 증명과 원격 세션 키, 개인 DB·모델 파일은 공개 저장소에 올리지 않는다. 과거 `data/`에 이미 Git 추적된 SQLite 파일은 별도 정리 대상이며 `.gitignore`만으로 Git 기록에서 삭제되지는 않는다.

최초 개발자: 신재용. `Copyright (C) 2026 신재용`. 저작권자가 라이선스할 권한을 가진 코드는 **AGPL-3.0-only**를 따른다. [LICENSE](LICENSE), [NOTICE](NOTICE) 참조.

## Windows EXE 배포 폴더

별도 배포 프로젝트는 [`MAI_light_instant_runner/README.md`](MAI_light_instant_runner/README.md)에 있다.
Windows + .NET 8 SDK에서 `powershell -ExecutionPolicy Bypass -File ./MAI_light_instant_runner/build.ps1`을 실행하면
`MAI_light_instant_runner/MAI/MAI.exe`와 기존 MAI 소스·실행 스크립트를 배포 구조로 조립한다.
Portable 런타임은 `-IncludeRuntime`, GGUF 파일은 `-IncludeModels` 옵션을 사용해야 포함된다.
개인 데이터(.env, MAI_MEMORY, 업로드)는 절대 기본 배포에 포함하지 않는다.
GitHub Actions의 `Windows MAI EXE Distribution` 워크플로에서도 실행기를 빌드하여 결과물을 제공한다.
