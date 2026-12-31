# Windows·Linux 원격 Native 워커

이 문서는 복구 브랜치의 원격 PC 작업 경로를 설명한다. 별도 CodeAct 평가기나 `execute_code` 도구를 사용하는 방식이 아니다. 웹 UI를 인터넷에 공개하는 기능과 원격 PC에서 도구를 실행하는 기능은 별도다.

## 실행 계약

1. 모델의 최초 차례에는 `tool_manual`만 노출된다. 활성화한 도구의 실제 Pydantic 인수 계약이 다음 차례부터 제공된다.
2. Owner는 Native `switch_workspace(target="host"|"client")`를 한 번 호출하여 해당 작업의 실행 대상을 선택한다. 기본값은 `host`이며 매 새 작업마다 초기화된다.
3. `client`로 성공적으로 전환하면 이후 Workspace 지원 Native 도구는 별도 위치 인자 없이 연결된 워커의 `native.invoke`에서 실행된다. `is_remote_pc`와 `at_remote_pc`는 도구 입력에 없다.
4. 연결이 끊기거나 워커가 없으면 오류를 반환하며 host로 조용히 재시도하지 않는다. 웹·시장 정보·브라우저·기억·호스트 제어는 host 전용이다.
5. 도구 결과는 전송용 envelope가 아니라 원래 반환값을 모델에 제공한다.

```text
switch_workspace(target="client")
document_read(path="/home/owner/notes.txt")
```

## 구현 및 도구 지원 범위

서버 측 등록과 라우팅은 `mai/app/runtime.py`, `mai/remote/routing.py`, `mai/remote/target.py`에 있다. 워커는 `mai/remote/python_worker.py`에서 공통 Native 도구 등록을 재사용한다.

Workspace 전환 지원 범위는 파일 읽기·쓰기, 코드 구조 조회·편집, 구조화 문서 편집과 터미널다. 웹 검색·시장 정보와 브라우저는 호스트 전용으로 유지된다.

`memory_search`, `tool_result_read`, `file_download_link`는 MAI 서버의 저장소·권한·토큰 상태에 종속되어 원격화되지 않는다. Ollama 전용 원격 `image_analyze` 도구는 폐기됐다. 메인 모델 이미지 입력은 지원되는 선택 모델에 대한 직접 입력 경로에 따른다. 로컬에서는 llama.cpp의 해당 projector 필요. Lite/클라우드 사용은 원격 워커의 실행 대상과 별개다.

`terminal_run`은 `shell`을 생략하면 Bash를 사용한다. Windows는 Git Bash, Linux는 Bash다. Windows 전용 명령은 `shell=cmd` 또는 `shell=powershell`을 명시한다. Windows 원격 노트북에는 Git for Windows가 설치되어 있어야 하며 설치 경로를 못 찾으면 오류를 반환한다. 지원하지 않는 셸 조합은 문법을 암묵적으로 변경하지 않고 오류로 반환한다. 체험 계정은 기존 읽기·파일 범위 제한을 유지한다.

## 연결과 설치

Owner의 원격 연결 UI에서 인증된 세션을 생성하고 대상 운영체제의 시작 명령을 선택한다. Windows는 `mai/app/static/remote-agent.ps1`, Linux는 `mai/app/static/remote-agent-linux.sh`의 흐름을 사용한다. 대상 컴퓨터는 HTTPS로 MAI에 접속해 작업을 폴링하고 결과를 반환한다.

Linux에는 Python 3.11 이상, `curl`, `unzip`, `sha256sum`, 작동하는 `python3 -m venv` 및 필요한 Chromium 시스템 라이브러리가 있어야 한다. 두 워커는 서버가 제공하는 인증된 소스 아카이브를 받아 SHA-256을 확인한다. 원격 워커는 `pyproject.toml`의 `[dependency-groups].remote`를 읽어 필요한 패키지만 설치하며, 본체 추론·음성·메모리 의존성 전체를 설치하지 않는다.

아카이브 해시 단위 캐시와 설치 완료 마커를 사용한다. 워커 정상 종료는 세션 권한을 폐기하고 브라우저 리소스를 정리한다. 시작 명령의 인증값은 비밀정보이므로 공유하지 않는다.

## 유효기간·검증·한계

초기 연결 기한은 600초, 연결 상태 확인은 마지막 폴링 기준 180초다. 별도의 10시간 실제 작업 유휴 기한은 작업 발행 또는 인증된 작업 결과에 따라 갱신되며 **단순 heartbeat로 연장되지 않는다**.

Windows·Linux 실기기에서 원격 워커의 종단간 정상 작동을 모두 검증했다는 기록은 없다. Linux의 Chromium 라이브러리, 네트워크·인증, 브라우저 파일 권한과 실제 도구 실행은 대상 환경에서 확인해야 한다. 원격 임시 파일은 작업별 워커 `./tmp/<run_id>/`에서 관리한다. `file_write(lifecycle="temporary")`는 상대 경로로 지정하면 워커가 해당 작업 디렉터리로 이동시키고, `terminal_run(temporary_outputs=[...])`는 상대 파일명을 지정하고 `cwd`를 생략하면 그 디렉터리에서 실행한다. 최종 답변·실패·취소 시 호스트는 `native.cleanup`을 보내 워커가 해당 작업 디렉터리만 삭제한다. 이후 정상적인 수신 확인이 없으면 오류를 반환하며, 연결이 끊기거나 프로세스가 강제 종료되면 자동 삭제를 보장할 수 없다. 다른 작업의 디렉터리와 `./tmp`에 원래 있던 파일은 건드리지 않는다.

관련 검증 코드는 `tests/test_remote_python_worker.py`, `tests/test_remote_worker_bootstrap.py`, `tests/test_remote_unified_routing.py`, `tests/test_remote_idle_timeout.py`를 참고한다. 테스트 통과만으로 실제 운영체제·네트워크 환경 검증을 대체하지 않는다.

## 원격 도구 타임아웃

현재 `mai/remote/python_worker.py`의 원격 워커 등록은 파일·코드 작업의 120초 기준을 2배인 240초로 확장한다. 웹·시장 정보 도구의 원격 등록 한도는 120초다. 브라우저 도구는 최초 등록에서 2배, 원격 재등록에서 또 2배가 적용된다. Owner 로컬 도구도 `register_routed_service_tools`에서 브라우저 기본 한도의 2배로 등록되므로 **Owner 로컬 대비 원격은 2배**다. `terminal_run`의 실제 셸 실행은 기본 1,800초, 서버의 원격 terminal 결과 대기는 정리·응답 여유 30초를 포함한 1,830초이며, 다른 일반 원격 도구 결과 대기 상한은 **600초**다. 명시적 취소 및 연결 오류는 별도로 처리한다. 세션 연결·유휴 기간과는 별개이고, 오류를 로컬 실행으로 대체하지 않는다. 도구별 시간 제한은 `register_local_pc_tools`와 워커의 `REMOTE_TOOL_TIMEOUT_MULTIPLIER`를 함께 확인해야 한다.

## 공통 인코딩 계약

원격 워커의 `register_local_pc_tools()`는 호스트와 동일한 `terminal_run`, `document_read`, `file_write` 구현을 등록한다. 현재 `terminal_run`은 OS별 자식 프로세스에서 UTF-8 출력을 우선하고, 디코딩 실패 시 CP949·EUC-KR·ISO-2022-KR을 순서대로 재시도하며 모두 실패하면 오류로 보고한다. 실제 사용한 코덱은 결과에 표시한다. Windows PowerShell 5.1 `.ps1`의 기본 UTF-8 BOM 정책과 기존 파일의 명시적 인코딩 선택도 로컬·원격에 공통이다. 다만 원격 워커가 **최신 소스 묶음으로 재연결해야** 변경 내용이 적용된다.

## 원격 워커 캐시 자동 정리

Windows `%LOCALAPPDATA%\\MAI\\RemoteWorker`, Linux `${XDG_DATA_HOME:-$HOME/.local/share}/mai/remote-worker`의 설치 완료된 SHA-256 버전 캐시를 대상으로 한다. 워커가 정상적으로 시작할 때 현재 코드 묶음의 사용 시각을 갱신하고, 지난 사용 시각으로부터 30일 이상 지난 **이전 버전**만 정리한다. 워커 실행 중에는 OS 파일 잠금으로 활성 버전을 보호하며 다른 프로세스에서 잠금 중인 캐시는 삭제하지 않는다. 과거 버전처럼 사용 시각 기록이 없는 캐시는 첫 조회 시 현재 시각을 기록하고 즉시 삭제하지 않는다. `.installed-ok`가 없는 부분 설치 디렉터리, 해시 이름이 아닌 폴더, 심볼릭 링크는 자동 삭제 대상으로 간주하지 않는다. 정리 오류는 숨기지 않고 연결 시작 실패로 보고한다. 정상 원격 세션 종료 시 활성 캐시의 마지막 사용 시각도 갱신한다. Python 브라우저 런타임의 공유 캐시나 사용자 파일에는 이 정책을 적용하지 않는다.
