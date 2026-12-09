# Python → Rust 전환 전수 조사 — 2026-12-09

## 1. 결론

현재 Rust MAI를 **Python MAI의 모든 로직이 동등하게 이관된 완전 대체품**이라고 판정할 수 없다.

로그인·대화 작업·로컬 llama.cpp·단일 모델 상주·파일/문서·터미널·기억 검색/저장·원격 워커·재시작 관리의 핵심 경로는 Rust에 구현되어 있고 자동 테스트도 갖췄다. 그러나 아래 기능은 빠졌거나 의미가 바뀌었다.

- Python의 최종 답변 Verifier 전체가 제거되었고, 기존 UI가 보내는 `verify` 값은 Rust에서 사용하지 않는다.
- Python의 reasoning 반복 감지·중단·회복 로직은 Rust의 도구 반복/무진행 guard로 완전히 대체되지 않는다.
- OpenAI·Anthropic·OpenRouter 모델은 Rust에서 지원하지 않는다.
- Python의 영속 감사 로그와 라운드별 모델/도구/Verifier 시간 기록이 Rust에는 없다.
- Python의 Playwright 브라우저 도구 7개는 선택적 Aside MCP 도구 하나로 대체되어 입력 계약과 가용성이 다르다.
- 10개 구조화 도구는 모델 카탈로그에서 제거되고 owner의 `terminal_run` 사용으로 단순화됐다.
- GAIA·LongMemEval·Agent Comparison의 실행/채점 어댑터는 Rust로 이관되지 않았다.
- Python 내부 음성 엔진 대신 외부 whisper.cpp HTTP 서버 연결만 제공하며, 설치·Silero VAD 자산 관리는 이관되지 않았다.

따라서 현재 지원 문구는 “주요 로컬 실행 경로의 Rust 구현”이 정확하다. “Python 기능 완전 동등”이나 “전환 완료”로 표시하면 안 된다.

## 2. 조사 범위와 방법

정적 비교와 로컬 자동 검증을 다음 범위로 수행했다.

- Python 테스트 자산 전수 목록: `python/tests`의 Python 테스트 167개와 UI JavaScript 계약 테스트 4개
- Rust 테스트 자산: `#[test]`/`#[tokio::test]` 216개와 통합 테스트 파일 9개
- 양쪽의 HTTP route, 설정 로더, 모델 어댑터, Agent loop, 도구 등록, 기억/DB, 원격 워커, 음성, 호스팅, 설치, 재시작 코드
- 기존 전환 명세와 미완료 목록: `rust/docs/replacement.md`, `rust/docs/blueprint/*`
- 현재 Windows 호스트의 Rust 관리자·웹 서버·llama.cpp 라우터 재시작 및 `/health` 확인

테스트 개수는 동등성의 증거가 아니다. 이름과 수만 대조하지 않고 각 Python 테스트 영역을 Rust 구현·Rust 테스트·의도된 제거·미이관·실기 미검증 중 하나로 분류했다. 실제 외부 API, 실제 두 PC 원격 연결, 마이크, Android, 터널, 전체 사용자 DB, 장시간 부하 시험은 이번 조사에서 실행하지 않았으므로 별도로 표시한다.

## 3. 영역별 판정

| 영역 | 판정 | 근거와 차이 |
| --- | --- | --- |
| 시작·설정 | 대체로 이관, 이번에 배치 수정 | YAML → `python/.env` → `rust/.env` → 프로세스 환경 순서. Rust 전용 `.env`와 실행 스크립트를 `rust/`로 이동하고 로더·CI·문서를 함께 변경했다. |
| 로그인·권한 | 이관 | 세션 nonce, owner/trial, 로그인 실패 제한과 영속 차단 테스트가 있다. 실제 공개 호스트에서의 장시간 세션은 별도다. |
| 대화·작업·이력 | 이관, payload 세부 위험 | 작업 상태·취소·재시작 복원·대화 DB가 구현됐다. UI가 사용하는 모든 field/status/event의 장기 differential test는 아직 없다. 실패 메시지 이력 누락은 2026-12-09 수정했다. |
| 로컬 llama.cpp | 이관, 실기 범위 제한 | router/direct, 단일 상주, RAM/VRAM 보호, 모델 전환, SSE가 구현됐다. GPU 측정 시 `--models-memory-margin` 누락은 2026-12-09 수정했다. 다양한 llama.cpp 버전과 실제 모델 장시간 시험은 미완료다. |
| 클라우드 모델 | **미이관** | Python은 `CloudAPIAdapter`로 OpenAI/Anthropic/OpenRouter allowlist를 지원한다. Rust 설정은 non-`llamacpp`를 명시적으로 거부한다. |
| Agent 도구 loop | 부분 이관 | JSON Schema, lazy tool, 실패 반복, 구조적 무진행, 결과 pagination은 구현됐다. Python과 같은 reasoning 반복 분류/중단/회복 및 Verifier 재심사는 없다. |
| 최종 답변 Verifier | **제거됨** | Python의 사실성·숫자 정규화·근거·품질·다국어 검토 및 재시도 로직이 없다. Rust `ChatInput.verify`는 호환 필드일 뿐 no-op이다. |
| 감사 로그 | **미이관** | Python `AuditLogStore`는 run/step/round timing을 SQLite에 기록한다. Rust의 `LOG_DB_PATH`는 로그인 제한 저장에 사용되고, Agent의 `audit_messages`는 실행 내부 모델 문맥용으로 영속 감사 DB가 아니다. |
| 파일/코드 도구 | 기능 축소 | Rust 내부 구현 일부는 존재하지만 모델 노출에서 `file_list`, `file_search`, `file_delete`, `file_move`, `file_copy`, `code_read`, `code_search`가 제거됐다. `terminal_run`으로 가능하더라도 입력 검증·결과 구조·권한·오류 계약은 동일하지 않다. |
| 계산/시간/CSV | 기능 축소 | `calculator`, `current_time`, `csv_aggregate`도 모델 카탈로그에서 제거됐다. 셸 대체는 정확한 structured-tool parity가 아니다. |
| 문서 편집 | 부분 이관 | DOCX/XLSX/PPTX/PDF/CSV의 지정 작업은 구현·상호운용 테스트됨. OCR, 수식 재계산, 전체 Office 확장 기능/서식 보존은 보장하지 않는다. |
| 웹 검색/읽기 | 이관, 제공자 차이 | native DuckDuckGo/Naver 경로와 SSRF 방어가 있다. 공개 제공자 challenge, 로그인 페이지, 실제 네트워크 변화는 실기 의존이다. |
| 브라우저 | **동작 방식 변경** | Python은 격리 Chromium의 open/snapshot/click/input/key/scroll/close 7개 도구다. Rust는 명시 설정이 있어야 등록되는 `aside_browser` 하나와 Aside의 `browser_profiles`/`repl`만 허용한다. 기본 설치에서 동등 기능이 아니다. |
| 기억 검색/Working Graph | 상당 부분 이관 | Boolean 검색, 소유권, Working Graph, 자동 회상, Python fixture 비교가 있다. 대형 실제 DB 성능, 전체 corpus, Python/Rust 동시 접근은 미검증이다. |
| 기억 저장/Sentence_Breaker | 상당 부분 이관 | 사실 추출·승인·분절·ATTACH transaction과 131개 분절 fixture가 있다. WAL 도중 전원 종료, 실제 사용자 DB rollback, 장기 품질 비교는 미검증이다. |
| 원격 워커 | 상당 부분 이관 | 라우팅, 서명, poll/result, 취소, journal, scratch cleanup, 중복 차단이 구현됐다. 두 실제 Windows PC/HTTPS/네트워크 분할/강제 종료 E2E는 미검증이다. |
| 음성 | 부분 이관 | 브라우저 Web Speech UI와 외부 whisper `/inference` 어댑터가 있다. Python의 in-process faster-whisper/Silero 운용과 자동 설치는 없다. 실제 마이크·Android는 미검증이다. |
| 이미지/vision | 부분 이관 | 업로드와 llama.cpp image payload는 있다. 실제 projector GGUF 조합과 인식 품질은 미검증이다. |
| 호스팅 | 이관, 실기 미검증 | Tailscale/Cloudflare 수명주기와 보호 로직이 있다. 외부 도달성·기존 서비스 공존·토큰/터널 장기 운용은 실기 대상이다. |
| 설치·업데이트·재시작 | 상당 부분 이관 | 해시 검증, fast-forward 제한, 새 instance health 확인, 프로세스 소유권이 있다. 실제 네트워크 설치와 모든 Windows/Linux 변형은 미검증이다. |
| 벤치마크 | **미이관** | GAIA, LongMemEval, Agent Comparison 실행·채점·manifest 로직은 Python에 남아 있다. Rust native runner가 없다. |

## 4. 회귀 가능성이 높은 지점

### P0 — 사용자에게 직접 잘못된 결과나 오해를 줄 수 있음

1. **`verify`가 동작하는 것처럼 보이는 no-op**
   - UI/API 필드는 남아 있으나 Rust는 값을 읽어 검증기를 실행하지 않는다.
   - Python에서 고친 숫자·근거·다국어·품질 검증 문제가 Rust에서 다시 나타날 수 있다.
   - 해결: Verifier 이관 또는 UI/API에서 기능 제거와 명확한 비지원 표시 중 하나를 결정하고 계약 테스트를 추가한다.

2. **Reasoning 반복 감지 손실**
   - Rust guard는 동일 도구 실패와 구조적 무진행을 제한한다.
   - 도구 호출 전/사이의 긴 thinking 반복을 분류하고 스트림을 중단하는 Python `ReasoningMonitor`와는 다른 문제다.
   - 해결: Python fixture를 공용 JSON corpus로 만들고 Rust stream 단계에 같은 판정/회복 계약을 이식한다.

3. **영속 감사 추적 손실**
   - 실패 원인, 모델 원문, 도구 원문, 라운드 시간, Verifier 시간을 사후 분석하던 DB가 없다.
   - 빠르게 나타났다 사라지는 오류의 재현·원인 확인이 더 어려워진다.
   - 해결: 비밀값 제외 정책을 유지한 Rust audit store와 Python 스키마 호환/마이그레이션 테스트를 구현한다.

4. **UI/API differential coverage 부족**
   - route 이름은 대부분 대응하지만 모든 payload field, status code, event 순서가 자동 비교되는 것은 아니다.
   - 해결: 같은 fixture 요청을 Python/Rust 양쪽에 보내 canonical JSON/event trace를 비교한다.

### P1 — 특정 기능 사용 시 바로 차이가 드러남

5. **클라우드 모델 미지원**: Python 설정을 그대로 가져온 사용자는 모델 목록·전환·오류 분류가 달라진다.
6. **구조화 도구 제거**: terminal로 대체하면 인자 검증, 결과 schema, trial 권한, 원격 동등성, 감사 항목이 달라진다.
7. **브라우저가 optional Aside에 종속**: Aside 미설치/비활성 환경에서는 Python의 브라우저 기능이 사라진다.
8. **로컬 음성 배포 불완전**: 외부 whisper 서버를 별도로 준비하지 않으면 Python local STT와 같은 사용자 경험이 아니다.
9. **벤치마크 부재**: 정확도·기억·회귀를 Python 기준과 수치로 비교할 공식 내부 경로가 없다.

### P2 — 데이터/운영 환경에서 늦게 나타날 수 있음

10. 실제 DB의 WAL 강제 종료와 Python/Rust 동시 접근
11. 대형 기억 그래프의 성능·메모리·검색 순위 변화
12. 실제 두 PC 사이의 원격 취소·중복 요청·worker 강제 종료·orphan process/tmp
13. Windows Job Object, Git Bash, Unicode/CP949, 자식 프로세스 트리의 장시간 운용
14. llama.cpp/router API 버전 변화와 GPU 메모리 측정 인수 변화
15. 실제 마이크·Android·vision projector·외부 터널·설치 다운로드

## 5. 이번에 확인·수정한 재발 사례

| 사례 | 원인 | 조치 |
| --- | --- | --- |
| `GPU measurement timed out`가 잠깐 표시된 뒤 사라짐 | Rust 라우터 실행 인수에 Python에서 사용하던 `--models-memory-margin`이 누락되어 GPU 측정용 임시 모델을 올릴 여유가 부족했음 | 인수와 회귀 테스트를 추가. 현재 라우터 실행 명령에서 `--models-memory-margin 1024` 확인 |
| 실패 메시지가 polling 중 사라짐 | 실패 상태만 작업 snapshot에 남고 대화 이력에 실패 assistant 메시지가 영속되지 않았음 | 실패 메시지를 채팅 DB에도 저장하도록 수정하고 회귀 테스트 추가 |
| Rust 설정/실행 파일이 루트에 혼재 | Rust 로더와 launcher가 저장소 루트 파일을 직접 전제로 했음 | `.env`, `.env.example`, `mai.ps1`, `mai.sh`를 `rust/`로 이동하고 loader·CI·테스트·문서 경로 수정 |

첫 두 항목은 “Python에서 이미 다뤄진 운영 계약을 Rust 이관 중 빠뜨릴 수 있다”는 우려가 실제로 맞았음을 보여준다. 현재의 독립 Rust 테스트만으로는 Python의 과거 회귀 수정 전체를 자동 상속하지 못한다.

## 6. 완전 대체 판정 전에 필요한 작업

### 필수 구현

1. Verifier를 이관하거나 제품에서 완전히 제거하고 UI/API도 일치시킨다.
2. reasoning 반복 감지·중단·회복 corpus를 이관한다.
3. Rust 영속 audit DB와 라운드 timing을 구현한다.
4. cloud provider 지원 여부를 제품 결정한 뒤 이관 또는 명시적 영구 비지원으로 문서/UI를 정리한다.
5. 제거된 10개 도구를 복원할지, terminal 대체를 의도된 비호환으로 유지할지 기능별로 승인한다.
6. Python 브라우저와 Rust Aside 간 최소 사용자 기능 계약을 정하고 기본 설치 가용성을 맞춘다.
7. benchmark runner 또는 Rust 서버를 대상으로 하는 공용 benchmark adapter를 공식 회귀 게이트에 연결한다.

### 필수 자동 검증

1. 171개 Python 테스트 자산을 기능 계약 ID에 매핑한 manifest를 두고 Rust test ID와 1:1 또는 명시적 `removed/unsupported` 상태를 강제한다.
2. 인증·모델·채팅 job·세션·업로드·원격 API의 Python/Rust differential test를 추가한다.
3. Python에서 발견된 버그마다 언어 중립 fixture를 만들고 양쪽 구현이 같은 결과를 내도록 한다.
4. `.env` 우선순위, 실행 경로, 저장 DB 위치를 Windows/Linux CI에서 실제 launcher로 검사한다.
5. 실제 GGUF smoke를 선택 CI/릴리스 게이트로 실행하고 llama.cpp 버전과 실행 인수를 기록한다.

### 필수 실기 검증

1. Windows/RX 6800 XT/Ornith: 로그인→대화→다중 도구→모델 전환→취소→재시작→종료
2. 실제 사용자 DB 백업본: 읽기·검색·저장·rollback·Python 복귀
3. Windows↔Windows 또는 Windows↔Linux 원격 worker의 HTTPS, 단절, 취소, 강제 종료
4. 마이크/VAD/Android/vision GGUF/외부 호스팅
5. Python과 Rust의 같은 모델·하드웨어 benchmark 및 장시간 메모리/프로세스 누수 비교

## 7. 소스 근거

- Verifier 및 재심사: `python/mai/agent/verification.py`, `python/mai/agent/loop.py`
- Rust `verify` no-op: `rust/crates/mai-web/src/main.rs`의 `ChatInput`
- reasoning 반복 감지: `python/mai/llm/reasoning_monitor.py`, `python/mai/llm/stream_diagnostics.py`
- Rust 도구/무진행 guard: `rust/crates/mai-runtime/src/lib.rs`
- cloud provider: `python/mai/llm/cloud_api.py`, `python/mai/app/runtime.py`; Rust 거부는 `rust/crates/mai-web/src/settings.rs`
- Python 감사 DB: `python/mai/app/audit_log.py`, `python/mai/app/resumable_chat.py`
- Rust 도구 제거 목록: `rust/crates/mai-web/src/main.rs`
- Python 브라우저: `python/mai/tools/browser.py`; Rust Aside: `rust/crates/mai-runtime/src/aside_browser.rs`
- Python benchmark: `python/benchmark/`; 미이관 기록: `rust/docs/replacement.md`
- 음성: `python/mai/app/voice.py`; Rust 외부 adapter: `rust/crates/mai-web/src/assets.rs`
- 기존 조사 명세: `rust/docs/blueprint/behavior-test-spec.md`, `rust/docs/blueprint/turn-by-turn-plan.md`

## 8. 판정 기준

앞으로 “완전 대체”는 다음 조건을 모두 만족할 때만 사용한다.

- Python 기능마다 Rust 동등 구현, 승인된 비호환, 또는 명시적 제거 중 하나가 기록되어 있음
- 과거 Python 회귀 테스트가 공용 fixture 또는 Rust 대응 테스트로 연결되어 있음
- 사용자 UI가 실제 지원하지 않는 기능을 지원하는 것처럼 표시하지 않음
- 실제 GGUF·DB·원격 PC·음성/vision·호스팅의 지정 실기 시나리오가 통과함
- 실패 시 상태와 감사 자료가 사라지지 않고 원인을 재구성할 수 있음

현재 판정은 **부분 대체 / 완전 동등 아님**이다.

## 9. 2026-12-10 후속 조치

외부 후속 감사에서 Python Verifier와 별개인 두 실행 안전 계약이 추가로 지적되어 Rust에 반영했다.

- **Reasoning 반복 감지·회복**: Unicode 정규화 문자 shingle의 인접 반복과 장주기 반복만 구조적으로 감지한다. 의미·정답·사용자 의도·도구 필요 여부는 판정하지 않는다. 답변 본문 또는 완성된 도구 호출이 진행되면 감지를 초기화하고, 미완성 도구 JSON 조립 중에는 중단하지 않는다. 답변/도구 없이 확인된 반복만 현재 HTTP 모델 요청을 닫고, 미완성 reasoning을 폐기한 뒤 같은 Agent run의 다음 모델 라운드로 진행한다.
- **필수 도구 실제 호출**: `activation_requires_invocation`에 해당하는 Rust registry 계약을 추가했다. 현재 native lifecycle `restart`처럼 terminal effect로 표시된 도구는 `tool_manual` 활성화만으로 성공 처리할 수 없다. 한 번의 구조적 교정 라운드 후에도 실제 도구 호출이 없으면 명시적인 Guard 실패가 된다. 일반 검색·읽기·터미널 도구는 사용자 의도를 문자열로 추측하여 강제하지 않는다.
- **진단 보강**: job 상태와 서버 로그에 라운드 시작, 모델 호출 소요 시간과 종료 종류, 도구 완료, 회복 사유, 최종 완료/실패/취소를 기록한다. 모델 reasoning 원문과 비밀값은 새 로그에 넣지 않는다.
- **설정**: Python과 같은 `AGENT_REASONING_MONITOR_ENABLED`를 읽으며 기본 활성화다. `0/false/off`로만 명시적으로 끌 수 있고 애매한 값은 시작 시 실패한다.

자동 검증은 비공백 언어 반복, Unicode 결합문자, 다양한 비반복 reasoning, 장주기 반복, 답변/도구 진행, 실제 SSE 중단·다음 요청 회복, 필수 도구 거짓 완료 거부를 포함한다. 이 조치로 기존 문서의 P0 A01/A02는 코드 수준에서 해소했지만, 실제 Ornith 장시간 재현과 영속 audit DB는 계속 미완료다.
