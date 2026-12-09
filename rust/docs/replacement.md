# Python MAI 대체 진행 상태 — 2026-11-30

## 이번 구현

`dev`의 GGUF 직접 연결 버전에서 이어서 구현했습니다. 기존 Web UI와 Python 코드는 수정하지 않았습니다. 아래 “검증”은 합성 계정·임시 DB·통제된 HTTP 응답을 포함한 자동 검증이며, 사용자 PC 전환 완료를 의미하지 않습니다. 2026-12-09 기준 전체 차이와 회귀 위험은 [Python → Rust 전환 전수 조사](python-rust-parity-audit-2026-12-09.md)를 함께 확인합니다.

| 영역 | 구현 | 검증과 제한 |
| --- | --- | --- |
| 시작·설정 | `rust/` Bash/PowerShell 실행, YAML와 `python/.env`·`rust/.env`, 프로세스 환경 우선 적용 | Python dotenv 기준17개 입력과 대조해 JSON·따옴표·bare `$`·환경변수 치환 보존. 비밀값을 셸에서 실행하거나 오류에 출력하지 않음. `check`는 설정/UI 읽기 검사. 다른 포트라도 동일 데이터 디렉터리의 중복 서버 실행은 OS lease로 차단 |
| 모델 | native llama.cpp 프로세스, 기존 GGUF 별칭, 모델 목록, 단일 상주 보호, 8080 게이트웨이→8081 upstream 기본 구성 | 실제 값은 `LLAMACPP_HOST` 기준. 동작 중인 외부 프로세스는 인수/종료하지 않음. 이번 자동 실행 시험은 합성 HTTP 프로세스이며 실제 추론 시험이 아님. Linux 프로세스 그룹·Windows Job Object 소유권. Router가 먼저 죽어도 MAI 종료 시 모델 손자까지 정리하는 실제 native 프로세스 시험 |
| 실행 관리·설치 | 독립 Rust 관리자, owner `restart`, `dev` fast-forward, 바이너리 재빌드·교체, llama.cpp/GGUF·mmproj 설치 | 새 PID/instance의 `/health`까지 확인한 뒤 재시작 완료 기록. 임시 파일/응답 저장 실패 시 인계 차단. 다운로드 SHA-256 검증, 기존 런타임 백업. [동작·명령](native-lifecycle.md) |
| 대화·계정 | Python 채팅 SQLite, 계정 `db_id`, 제한된 이전 대화, 작업 상태·선택 모델, owner/trial, 10시간 인증 유휴 만료 | 재시작 후 대화/작업 유지, 인증 재요구, 브라우저별 10회 실패·1시간 차단 유지. 진행 중 작업은 실패로 복원하며 재실행하지 않음. 대화/완료 저장 실패 시 기억 후처리 시작 차단 |
| 기억 | 기존 Memory/Sentence_Breaker SQLite, 신규 스키마·계정 anchor 준비, 답변 후 사실 추출/저장 | 기존 파일 초기화 없음. 관리 실행 기본 쓰기, 명시한 읽기 전용 설정 우선. 실제 사용자 DB 백업·전환 리허설 필요 |
| 파일·이미지 | 계정별 업로드/미리보기, 현재 질문의 이미지 payload, 임시 다운로드 링크 | 업로드32MiB, 이미지8개/합계8MiB, trial 경로 격리. 실제 vision GGUF 인식 품질은 미검증 |
| 문서 | 일반 텍스트/CSV/PDF/DOCX/XLSX/PPTX 읽기, 기존 7개 문서 편집 작업 | 실제 파일을 생성→Rust 편집→별도 라이브러리 재개방. 병합 셀·서식·Korean XML·CP949 검증. OCR, 수식 재계산, 모든 Office 확장 기능 보존을 보장하지 않음 |
| 코드 | Tree-sitter 기반 Python/JS/TS/TSX/C/C++/Java/Go/Rust/Ruby 심볼 | AST·위치 기반 조회. 지원하지 않는 언어·문법 오류는 명시적 실패 |
| Agent | native 역할 프롬프트, JSON Schema, 반복 실패/무진행 보호, reasoning 구조 반복 중단·회복, 필수 side-effect 도구의 실제 호출 강제, 결과 페이지 재조회 | 단순 문자열로 사용자 의도/권한을 판단하지 않음. 결과 원문은 실행별64MiB 한도, Unicode offset. reasoning 원문은 진단 로그에 남기지 않으며 영속 감사 DB는 아직 미이관 |
| 검색·시세 | native DuckDuckGo HTML 검색, 공개 웹 읽기, Naver Finance 원문 값/단위/시각 | 로컬/사설/예약 주소와 redirect를 검사. 제공자 challenge·스키마 오류는 실패로 표시. 이 환경의 공개 DNS 차단으로 live 응답 검증은 실패했으며 성공으로 집계하지 않음 |
| 브라우저 | 선택적 Aside MCP | 기존 명시적 활성화 설정 유지. 네이티브 코어/기억에 MCP 도입 없음 |
| 음성 | 기존 브라우저 STT/TTS, native whisper.cpp `/inference` 전사·VAD 전송 | 원본 UI 테스트4개, 무음/잘못된 응답/미설정 계약. 실제 녹음·whisper 모델·Silero VAD·Android 마이크 검증 필요 |
| 원격 PC | 기존 UI의 세션/상태/해제 API, native worker 다운로드, Bash/PowerShell bootstrap | 별도 worker secret, 현재 OS 자동 탐색, 명시적 타 OS 바이너리. 실제 HTTPS PC 간 장시간 연결은 미검증 |
| 외부 접속 | Tailscale 상태 JSON·공개 root 경로 검증, Cloudflare 전용 child 관리 | 다른 서비스의 root를 덮어쓰지 않음. 기존 정책대로 Funnel은 종료 후 유지. Cloudflare 토큰은 argv/로그에 넣지 않음. 실제 외부 도달성은 별도 확인 |

폐기 합의된 `file_list/file_search/file_delete/file_move/file_copy/code_read/code_search/calculator/current_time/csv_aggregate`는 모델 카탈로그에서 제외했습니다. 해당 작업은 owner의 `terminal_run`을 사용합니다. 테스트 호환용 내부 함수가 존재하는 것과 모델 노출은 구분합니다.

## 자동 검증

- Linux 로컬: Rust 214개 통과, 실제 GGUF 전용1개는 이번 변경에서 실행하지 않음. 포맷·Clippy 경고0. 종료 시험은 Linux SIGTERM, Windows 강제 종료와 Job Object 정리를 각각 확인합니다.
- 원본 음성 UI JavaScript 계약4개 통과. TTS 실패 후 STT 유지 계약 포함.
- 실제 DOCX/XLSX/PPTX/PDF/CSV 상호운용5묶음 통과. 개발용 재현: `python rust/scripts/validate_documents.py`; `python-docx/openpyxl/python-pptx/reportlab/pypdf`가 필요하며 실행 본체의 의존성은 아닙니다.
- Windows/Linux CI 결과는 해당 변경 PR의 Rust Core CI를 확인합니다.
- 이전 실제 Qwen3-0.6B Q8 CPU 시험은 [기존 기록](validation/gguf-live-20261130.json)을 참조합니다. 그 결과를 이번 신규 모델 관리자/이미지/음성의 실제 검증으로 대체하지 않습니다.

## 남은 코드 이관

1. OpenAI/Anthropic/OpenRouter cloud provider. 현재 Rust 서버는 `LLM_BACKEND=llamacpp`를 명시적으로 요구합니다.
2. 전체 벤치마크의 native 실행·채점과 성능/메모리 측정 어댑터.
3. whisper.cpp/Silero VAD 서버·자산 자동 설치. 현재 로컬 음성 HTTP 어댑터는 준비된 별도 서버에 연결합니다.

## 사용자 실기 검증

사용자 요청에 따라 아래 실험은 사용자가 진행하며, 코드 이관을 막는 조건으로 두지 않습니다.

- Windows/RX6800XT/Ornith 9B: 시작→로그인→대화→도구→모델 전환→취소→종료, 공유 게이트웨이와 메모리 사용량.
- 실제 사용자 DB 백업/계정 anchor·대화·기억 저장, Python으로 되돌리는 리허설.
- 실제 마이크/VAD/vision GGUF, Android 브라우저, 외부 터널과 Windows↔Linux 워커.
- 실제 네트워크·자산을 사용한 설치·갱신 및 같은 하드웨어에서의 성능 비교.

Python 소스와 사용자 파일은 보존합니다. 남은 코드를 지원한다고 표시하거나 실행 실패를 다른 구현으로 조용히 우회하지 않습니다.
