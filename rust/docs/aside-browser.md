# Aside 브라우저 연결

Rust 개발 서버에 Aside의 공식 `aside mcp`를 연결하는 선택 기능이다. MAI의 모델은 네이티브 도구 `aside_browser`를 통해 검색 페이지와 일반 웹페이지를 열고 읽거나 조작할 수 있다. 기존 메모리·터미널·파일 도구의 구현은 바꾸지 않는다.

## 준비

1. **MAI 서버를 실행하는 PC**에서 Aside를 설치·실행하고 사용할 계정과 브라우저 프로필을 준비한다.
2. Aside의 Developer 설정에서 공식 CLI를 설치하고 MCP 사용 설정을 확인한다. 해당 PC의 터미널에서 `aside --version`이 동작해야 한다. 실행 파일 경로가 필요하면 Developer 설정에 표시된 실제 경로를 사용한다.
3. MAI를 시작하는 Git Bash에서 다음 설정을 적용한다. 기존 `OWNER_USERS`, 모델, llama.cpp 설정은 그대로 사용한다.

```bash
export MAI_RUST_ENABLE_ASIDE=1
# PATH에서 aside를 찾지 못할 때만 실제 실행파일 경로로 지정:
# export MAI_RUST_ASIDE_COMMAND='실제 Aside CLI 실행파일의 절대경로'
cd rust
cargo run -p mai-web --locked
```

`MAI_RUST_ENABLE_ASIDE`를 지정하지 않거나 `0`/`false`/`off`로 설정하면 도구를 등록하지 않는다. `1`/`true`/`on`이면 등록하며 대소문자를 구분하지 않는다. 잘못된 값이나 빈 실행 파일 경로는 시작 오류다. 실행파일과 인자는 모델이 변경할 수 없으며, 프로세스 인자는 항상 `mcp`다. 별도의 셸이나 임의 MCP 서버 설정 파일을 사용하지 않는다.

`ASIDE_CLI_AUTH_PATH` 등 공식 CLI의 계정 설정은 MAI 프로세스 환경에서 그대로 상속한다. 이 어댑터는 로그인·계정 전환·자격증명 파일 읽기·승인 자동화를 수행하지 않는다.

## 모델의 호출 순서

`tool_manual`에서 `aside_browser`를 활성화한 다음 도구 목록을 조회한다.

```json
{"action":"tools"}
```

이때 실제 Aside MCP 서버가 제공하는 설명과 `inputSchema`를 그대로 받는다. 도구 목록은 페이지를 끝까지 읽고 호출 시에도 다시 확인한다. Aside CLI `1.26.1126.1735`에서 확인한 `browser_profiles`와 `repl`만 노출한다. Aside의 별도 `memory_search`나 `exec` 에이전트는 MAI 검색 도구에 가져오지 않는다.

사용할 브라우저 프로필을 확인한다.

```json
{"action":"call","name":"browser_profiles","arguments":{}}
```

확인한 실제 프로필과 도구 스키마에 맞춰 `repl`을 호출한다. 단순 공개 페이지 열기 예시는 다음과 같다.

```json
{"action":"call","name":"repl","arguments":{"title":"공개 페이지 열기","code":"var page = await openTab('https://example.com'); await page.title();"}}
```

여러 프로필이 있으면 `browser_profiles`에서 확인한 `profile_id`를 인자에 넣는다. 모델에는 최신 도구 설명·스키마·서버 지침을 전달하며, 실제 페이지에 관찰되지 않은 링크나 요소를 추측하지 않도록 안내한다. 검색엔진 URL이나 DOM 선택자를 코드에 고정하지 않는다. Aside 자체의 권한·로그인·승인 절차는 그대로 적용한다.

## 수명주기와 실패 처리

- 실행 위치는 기존 Python의 웹 도구와 같은 **Host**다. `switch_workspace(client)`로 파일/터미널 위치를 바꿔도 Aside는 MAI 서버 PC에서 실행된다. 원격 Client PC의 Aside로 연결하는 기능은 이번 범위에 포함하지 않는다.
- 브리지는 처음 실제로 도구를 사용할 때 시작한다. 한 MAI 요청 안에서는 동일 MCP 프로세스를 재사용하므로 REPL 변수와 탭 핸들을 이어 쓸 수 있다. 다음 요청은 새 브리지로 시작한다.
- 완료·실패·취소 시 MAI가 시작한 MCP 프로세스만 종료한다. 사용자의 Aside 앱이나 기존 탭을 닫는 코드는 보내지 않는다. 이미 완료된 브라우저 조작은 롤백하지 않는다.
- MCP 초기화·응답 ID·도구 목록 페이지·결과 형식·4 MiB 메시지 상한을 검사한다. 표준 오류는 지속해서 소비하지만 계정 진단 정보를 기록하거나 모델에 전달하지 않는다.
- 135초 제한, 취소, 연결 단절, 잘린/잘못된 응답 이후에는 같은 요청의 브리지를 닫는다. 실행 여부가 불명확할 수 있으므로 재연결하여 브라우저 동작을 자동 반복하지 않는다. Aside가 명시적으로 반환한 `isError`도 실패로 표시한다.
- 이 연결은 MCP 전체를 구현하는 범용 호스트가 아니다. 협상한 `2025-03-26` stdio 프로토콜과 Aside 브라우저 기능만 지원하며, sampling·roots·자격증명 등의 추가 권한을 부여하지 않는다.
- MCP의 텍스트·구조화 결과를 전달한다. 현재 MAI Rust 모델 어댑터는 도구 결과의 이미지를 비전 입력으로 변환하지 않으므로 스크린샷 기반 추론은 별도 구현이 필요하다.

## 연결 진단과 검증

페이지나 계정을 조작하지 않고 실제 초기화·브라우저 도구 목록·프로세스 종료만 확인한다. 위와 같은 CLI 경로 설정을 사용한다.

```bash
cd rust
cargo run -p mai-runtime --example aside_tools --locked
```

개발 환경에서 공식 Aside CLI `1.26.1126.1735`와 Rust 어댑터의 초기화·목록 조회·종료를 검증했다. 모의 stdio 서버와 Agent Engine 테스트에서는 페이지 목록 분할, 세션 재사용, 도구 활성화/호출, 명시적 실패, 취소·시간 초과·응답 단절·크기 초과 및 재실행 차단을 검증한다. 테스트 서버는 Python 표준 라이브러리만 사용하며 **실제 어댑터 실행에는 Python이 필요하지 않다**.

남은 실기 검증은 사용자 PC의 로그인된 Aside 프로필에서 검색·페이지 열람을 끝까지 수행하는 것이다. 이 개발 환경에서는 브라우저 프로필을 열거나 계정 내용을 조회하지 않았다.

공식 자료:
- https://aside.com/developers
- https://docs.aside.com/help/developers
- https://modelcontextprotocol.io/specification/2025-03-26/basic/transports
- https://modelcontextprotocol.io/specification/2025-03-26/basic/lifecycle
- https://modelcontextprotocol.io/specification/2025-03-26/server/tools
