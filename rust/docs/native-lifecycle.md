# Native 실행·재시작·설치 — 2026-11-30

## 실행과 제어

`rust/mai.sh` 또는 `rust/mai.ps1`의 명령입니다. `start`를 실행한 터미널은 관리자 루프를 유지합니다. 제어 명령은 별도 터미널에서도 실행할 수 있습니다.

| 명령 | 동작 |
| --- | --- |
| `start` | 관리자/API/worker를 release 빌드하고 관리자→API→관리 대상 llama.cpp를 시작 |
| `status` | 현재 관리자의 상태와 API instance 확인 |
| `restart` | 진행 작업 정리→API 종료→현재 소스 빌드→새 관리자/API 준비 확인 |
| `update` | `dev`에서 `origin/dev`를 fetch·검사 후 위 재시작 경로로 적용 |
| `stop` | 소유한 API·하위 프로세스를 정리하고 관리자 종료 |
| `install --model ornith` | 공식 Vulkan llama.cpp 및 기존 Ornith Q8 GGUF·mmproj 설치 |
| `install-model --model gemma` | 기존 Gemma Q4 GGUF·mmproj만 설치 |
| `resolve-runtime` | 공식 릴리스 자산의 URL·SHA-256 manifest 신규 작성. 기존 manifest는 보존 |
| `update-runtime` | 공식 llama.cpp 갱신. 기존 런타임은 UUID 이름의 인접 폴더에 백업 |

PowerShell의 모델 선택은 `-Model ornith` / `-Model gemma`입니다. 외부 llama.cpp는 Bash `start --external-llama`, PowerShell `start -ExternalLlama`로 연결합니다. 제어 명령은 Cargo를 호출하지 않으므로 진행 중인 빌드가 있어도 상태/종료 요청을 보낼 수 있습니다. 재시작 자체에는 Cargo와 빌드 의존성이 필요합니다.

## 재시작 계약

owner에게만 Python과 같은 native `restart(update: bool)` Agent 도구를 제공합니다. `update=false`는 현재 checkout을 그대로 다시 실행하고, `update=true`는 로컬 변경과 브랜치를 검사한 뒤 `origin/dev`만 fast-forward하고 다시 실행합니다. 현재 요청에서 명시적으로 재시작/완료한 변경 적용을 허용했을 때 별도 UI 재확인 없이 마지막 도구로 호출하도록 안내하며, 서버는 사용자 발화의 부분 문자열로 허가를 추정하지 않습니다. 성공적으로 접수된 뒤에는 다음 모델 라운드에서 최종 답변만 허용합니다. 같은 배치나 이후 라운드의 추가 도구 호출은 실행 전에 거부합니다.

접수 `accepted`는 완료가 아닙니다. 답변·완료 상태를 저장하고 터미널·워커·Aside·실행별 임시 파일·기억 후처리를 마친 뒤 인계합니다. 취소/저장/정리/기억 후처리 실패 시 접수를 취소합니다. 관리자는 API 종료를 기다린 뒤 갱신/재빌드를 수행하며, 실패하면 예전 바이너리로 조용히 복귀하지 않습니다. 작업을 재실행하거나 과거 도구 호출을 이어가지 않습니다.

Windows에서는 실행 중인 `.exe`를 덮어쓰지 않도록 관리자 이미지를 전용 임시 폴더에 복사합니다. 빌드 후 launcher가 새 관리자 이미지를 다시 복사해 실행합니다. 새 API의 실제 child PID·instance와 `/health` 응답을 모두 확인한 뒤에만 `result_confirmed=true`를 기록합니다. 임의 PID/프로세스 이름으로 기존 서버를 죽이지 않습니다.

## Git 갱신과 기록

`update`는 `dev`에서만 가능합니다. 추적 파일의 unstaged/staged 변경, 분기된 이력, 갱신 대상과 충돌하는 ignored/untracked 파일·상위 경로가 있으면 중단합니다. 접수 시 현재 HEAD와 대상을 고정하고 적용 직전에 재검사합니다. `main`이나 다른 브랜치로 전환하거나 강제 reset하지 않습니다. 소스 적용 후 빌드 실패 시 적용한 소스와 실패 로그를 남깁니다.

기록은 저장소 루트의 `MAI_MEMORY`에 둡니다.

- `rust-manager.json` / `rust-manager.command`: 실행 중인 관리자 연결/이미지 경로. 인증정보를 외부에 공유하지 않습니다.
- `restarts/<request_id>.json`: 요청별 상태와 완료 여부.
- `restart.log`: 수명주기 이벤트.
- `restart-launcher.log`: 재빌드 진단. 실패 원인을 수정한 뒤 `start`로 다시 실행합니다.

## 자산 설치 보존 규칙

설정은 서버와 동일한 YAML→`python/.env`→`rust/.env`→프로세스 환경 순서로 읽습니다. 기존 `MAI_RUST_LLAMA_SERVER` 경로는 유지하며 portable 갱신으로 교체하지 않습니다. 기본 설치 위치는 설정 기준 폴더의 `portable/portable-runtimes/llamacpp`, 모델 위치는 `LLAMACPP_GGUF_DIRECTORY`입니다. 기존 Python 설치기의 고정 모델 URL·해시를 사용하며 계정/모델 선택 설정과 사용자 DB를 수정하지 않습니다.

모든 다운로드는 HTTPS·기대 SHA-256 확인 후 반영합니다. 기존 파일의 해시가 다르면 보존하고 실패합니다. 경로 이탈·중복 파일·특수 파일·순환 링크·중복 서버를 포함한 압축은 설치하지 않습니다. 내부 라이브러리 링크는 파일로 구체화하여 Windows symlink 권한 없이 사용합니다. 갱신 시 설치된 build 번호를 확인하여 다운그레이드를 거부하고, 기존 manifest의 Python/uv 항목도 유지합니다. manifest 반영에 실패하면 이전 런타임으로 되돌립니다.

설치/갱신은 MAI와 llama.cpp가 종료된 상태에서 수행합니다. 실행 lease와 관리 포트를 검사하지만 타 프로세스를 종료하지 않습니다. whisper.cpp/VAD 자동 설치는 아직 이관 대상이며, 실제 다운로드·GPU·음성 실험은 별도입니다.
