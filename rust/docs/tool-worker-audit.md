# Python 툴·Rust 툴·원격 워커 대조

기준은 `dev`의 `7230a0b`에 보존된 `python/` 서버와 이번 Rust 변경입니다. 함수 파일의 존재가 아니라 `python/mai/app/runtime.py::_registry_for`, `rust/crates/mai-web/src/main.rs`의 실제 등록·실행 경로를 대조했습니다. 현재 결과는 **완전한 일대일 동등 구현이 아닙니다.**

## 활성 툴 전체 대조

| Python 툴 | Rust 서버 | 차이·제한 |
| --- | --- | --- |
| `tool_manual` | 구현 | 이름으로 활성화한 뒤 다음 라운드에 스키마를 노출하는 공통 방식 |
| `tool_result_read` | 구현 | 실행별 원문·Unicode offset 조회. Rust는 원문 총 64MiB 제한도 적용 |
| `memory_search` | 구현 | Boolean 검색·노드 확장·최근 목록·계정 격리. Rust는 검색 결과도 최대 50개로 제한하며, Python은 50개 상한을 최근 목록에만 적용 |
| `web_search` | 구현·동작 차이 | Python DDGS 최대 3페이지·결과 상한 15개, Rust DuckDuckGo HTML 조회·결과 상한 50개. 같은 검색 결과·공급자 동작을 보장하지 않음 |
| `web_fetch` | 구현·제한 차이 | 공개 HTTP(S)·redirect 검사. `max_chars` 상한은 Python 500000, Rust 1000000 |
| `market_data` | 구현·위치 차이 | Naver 원문 값·단위·시각을 보존. Python은 client 선택 시 워커로 라우팅하지만 Rust 서버는 host에서 실행하며 워커에는 미등록 |
| `browser_open`, `browser_snapshot`, `browser_click`, `browser_input_text`, `browser_press_key`, `browser_scroll`, `browser_close` | 기존 7개 인터페이스 없음 | 선택적 owner 전용 `aside_browser`가 대체. 설치·활성화가 필요하고 스키마·세션 방식이 다름. Python trial에 있던 브라우저 기능도 Rust trial에는 없음 |
| `document_read` | 구현 | 일반 텍스트·PDF·DOCX·XLSX·CSV·PPTX. 구조화 읽기와 잘림 처리 존재. 전체 Office 기능·OCR의 동등성을 주장하지 않음 |
| `file_write` | 구현 | 인코딩·부모 생성·임시/영구 수명 지원. Rust 임시 파일은 실행별 scratch 상대경로를 요구하고 기존 임시 경로 덮어쓰기를 거부 |
| `code_symbols` | 구현·인자 차이 | 같은 10개 언어 파서. Python의 `encoding` 인자는 Rust 스키마에 없으며 UTF-8 소스를 읽음 |
| `code_edit` | 구현·인자 차이 | 한 번만 일치하는 부분을 국소 수정. Python의 `encoding` 인자는 Rust 스키마에 없음 |
| `document_edit` | 구현 | DOCX 문단/표 셀, XLSX 셀, PPTX 도형 텍스트, PDF 회전/페이지 삭제, CSV 셀의 7개 명시적 작업 |
| `terminal_run` | 구현·실행 계약 차이 | Rust Bash는 실행별 지속 세션·host/client 각각 2개. Windows cmd/PowerShell은 단발 실행도 구현. Bash는 호출별 `cwd` 대신 `cd`, 임시 산출물은 `file_write lifecycle=temporary` 사용. Rust 명령 제한은 180초이며 Python 명령은 실행 기한 없음. 출력 인코딩·설정 가능한 출력 한도도 동일하지 않음 |
| `restart` | 조건부 구현 | owner·독립 Rust 관리자 연결 때 등록. 마지막 단계에서 재시작을 인계하며, 관리자 없는 수동 실행에서는 미등록 |
| `switch_workspace` | 구현 | host/client 전환·계정에 속한 연결 검증·연결 실패 시 host 자동 대체 금지 |
| `file_download_link` | 구현 | host 파일의 1시간 링크. client 파일을 자동 전송하는 기능은 양쪽 모두 별도 제공하지 않음 |

`file_list/file_search/file_delete/file_move/file_copy/code_read/code_search/calculator/current_time/csv_aggregate`는 현재 Python 서버에서도 퇴역한 툴입니다. Rust에 일부 내부 구현이 남아 있지만 서버·워커의 모델 카탈로그에서는 제거됩니다. `memory_save`도 현재 Python의 별도 모델 툴이 아니며 답변 후 후처리로 저장합니다.

## 원격 워커 검증

Rust 워커가 처리하는 PC 툴은 `document_read/file_write/code_symbols/code_edit/document_edit/terminal_run`입니다. 검색·브라우저·기억·다운로드·재시작은 host 기능입니다. Python 워커와 달리 `market_data`가 빠져 있습니다.

신규 `real_http_relay_runs_worker_file_code_document_terminal_and_cleanup`은 실제 `RemoteHub`, Rust 워커 실행 함수와 로컬 HTTP 연결을 사용합니다. 명령 결과를 미리 만들어 반환하지 않습니다.

- 파일 생성·코드 국소수정·실제 파서의 심볼 조회
- CSV 셀 수정과 문서 재읽기
- Bash 환경변수의 호출 간 유지
- 실행 중 명령에 대한 원격 취소, 종료 후 정리
- 임시파일 삭제·영구파일 보존·인증키 오류·다른 owner 접근 거부·세션 해제
- 미등록 `market_data`가 성공처럼 반환되지 않고 오류로 전달되는지 확인

기존 테스트도 중복 request ID의 재실행 방지·워커 재시작 후 재전송 거부·scratch 복구·연결 해제 시 취소·정리 실패의 명시적 전달을 검증합니다. 전체 Rust 테스트는 이번 변경에서 221개 통과, 실제 GGUF 전용 1개 미실행입니다.

이 검증은 테스트 프로세스 내 Linux 워커와 loopback HTTP 기준입니다. 배포 바이너리의 실제 HTTPS 인증서·터널·Windows↔Linux 연결·다운로드 후 bootstrap 실행·사용자 PC의 설치 경로까지 검증한 결과는 아닙니다. Windows 코드는 CI에서 별도로 검사하며 실제 PC 간 연결 완료와 구분합니다.

`web_fetch`·`web_search`·`market_data`의 실제 외부 요청도 각각 시도했으나, 이 실행 환경에서는 모두 DNS 조회 실패로 종료됐습니다. 이 결과를 제공자 정상 작동의 증거로 집계하지 않았습니다. Aside CLI도 설치되지 않아 실제 브라우저 접속은 미검증이며, 자동 테스트는 통제된 프로토콜 응답을 사용합니다.

## 후속 동등화 항목

1. 브라우저의 기존 7개 툴과 Aside 대체 방식을 어떤 계약으로 유지할지 결정.
2. `market_data`의 client 라우팅과 워커 등록 복원 여부.
3. 코드 인코딩 인자, 기억 검색 limit, 검색 공급자·상한, 터미널 기한·출력 처리 계약의 동등화 여부.
4. 실제 두 PC에서 HTTPS 연결·bootstrap·긴 작업·단절·재연결·종료 검증.
