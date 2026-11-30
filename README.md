# MAI — Rust 전환

기존 Web UI를 사용하는 로컬 개인 AI입니다. Rust 서버·기억·파일/문서 도구·원격 워커를 연결했으며, 기존 Python 코드는 `python/`에 보존합니다. **전체 전환 판정은 아직 완료되지 않았습니다.** 구현·검증 범위와 남은 항목은 [대체 진행 상태](rust/docs/replacement.md)에 기록합니다.

## 실행

Rust stable과 Git이 필요합니다. Git Bash 또는 PowerShell에서 실행합니다. GGUF와 native `llama-server`는 기존 설치를 사용하거나 아래 명시적 설치 명령으로 준비합니다. Python 서버를 먼저 종료하여 같은 포트와 DB를 동시에 사용하지 않도록 합니다. 기존 DB는 전환 전에 백업합니다.

기존 `python/.env`를 자동으로 읽습니다. 루트 `.env`가 있으면 같은 키를 덮어쓰므로 기존 계정 설정을 예제 값으로 교체하지 않습니다. 신규 설치는 `.env.example`을 `.env`로 복사한 뒤 계정과 모델·바이너리 경로를 지정합니다. 상대경로는 선택한 `settings.yaml`의 폴더가 기준이며, 현재 저장소 기본값은 `python/`입니다.

Windows PowerShell:

```powershell
git fetch origin
git switch dev
git pull --ff-only origin dev
.\mai.ps1 check
.\mai.ps1 start
```

Git Bash / Linux:

```bash
./mai.sh check
./mai.sh start
```

`start`는 독립 Rust 관리자·웹 서버·현재 OS의 원격 워커를 빌드하고, native llama.cpp 라우터·공유 게이트웨이·기억 DB를 준비합니다. 기존 파일을 초기화하지 않습니다. UI 포트는 기존 `MAI_PORT` 설정을 따르며, 미설정 시 기존 서버와 같은 8000입니다. 첫 빌드에는 의존성 다운로드와 컴파일 시간이 필요합니다.

기본 모델/바이너리 파일이 없으면 명확한 오류로 중단합니다. 설치는 `./mai.sh install --model ornith` 또는 `.\mai.ps1 install -Model ornith`로 별도 실행합니다. 기존 Python 설치기의 Ornith Q8/Gemma Q4 GGUF·mmproj 해시를 사용하며 기본 모델 설정을 바꾸지 않습니다. Windows/Linux x86_64 공식 Vulkan 자산의 발행자 SHA-256을 확인합니다. `MAI_RUST_LLAMA_SERVER`로 실행파일의 절대경로를 지정할 수 있습니다. 이미 관리 중인 외부 llama.cpp를 쓸 때는 `./mai.sh start --external-llama` 또는 `.\mai.ps1 start -ExternalLlama`를 사용하고 [연결 설정](rust/docs/gguf-connection.md)을 따릅니다.

`check`는 설정과 UI 파일을 읽는 검사입니다. 실제 모델 추론·GPU·마이크·외부 접속의 성공을 보장하지 않습니다. 종료는 실행한 터미널에서 Ctrl+C 또는 별도 터미널의 `./mai.sh stop` / `.\mai.ps1 stop`입니다. `restart`는 현재 소스를 다시 빌드하고, `update`는 충돌 없는 `origin/dev`의 fast-forward만 적용한 뒤 재시작합니다. 상태·설치·업데이트와 실패 복구는 [native 수명주기](rust/docs/native-lifecycle.md)를 참조합니다.

## 선택 설정

- 외부 접속: `REMOTE_HOSTING_PROVIDER=none|tailscale|cloudflare`. 기존 기본값은 `tailscale`입니다. 해당 공식 CLI와 기존 로그인/터널 설정이 필요합니다. Cloudflare 토큰은 `.env`의 `CLOUDFLARE_TUNNEL_TOKEN`에 둡니다. Tailscale의 다른 서비스 경로는 덮어쓰지 않습니다.
- 음성: 기본 `VOICE_STT_PROVIDER=web_speech`와 기존 브라우저 TTS를 사용합니다. 로컬 전사는 `VOICE_STT_PROVIDER=local`, `MAI_RUST_WHISPER_URL=http://127.0.0.1:포트/inference`와 별도 whisper.cpp/Silero VAD 서버가 필요합니다.
- Aside: 설치 후 `MAI_RUST_ENABLE_ASIDE=1`, 필요한 경우 `MAI_RUST_ASIDE_COMMAND`를 지정합니다.
- 원격 워커: 현재 OS의 `mai-worker`를 서버 옆에서 자동으로 찾습니다. 다른 OS의 워커는 해당 OS에서 빌드한 뒤 `MAI_RUST_REMOTE_WINDOWS_BINARY` 또는 `MAI_RUST_REMOTE_LINUX_BINARY`로 지정합니다. 설치 UI는 native 바이너리를 내려줍니다.
- 기억: 관리 실행은 답변 후 저장을 기본 활성화합니다. `MAI_RUST_MEMORY_WRITE=0`으로 읽기 전용을 지정할 수 있습니다. 외부 llama.cpp 수동 연결은 저장 설정을 명시합니다. 선택적 자동 회상은 `MAI_RUST_MEMORY_AUTO_RECALL=1`입니다.
- RAM/VRAM: 기존 하한 설정과 `LLAMACPP_MEMORY_GUARD_ENABLED`를 읽습니다. 추론 중 RAM을 2초마다 `MAI_MEMORY/gpu_ram_safety.jsonl`에 기록합니다. [안전장치와 제한](rust/docs/memory-safety.md), [Python 툴·원격 워커 대조](rust/docs/tool-worker-audit.md)를 참조합니다.

## 개발 검증

```bash
./mai.sh test
cargo fmt --all --manifest-path rust/Cargo.toml -- --check
cargo clippy --workspace --all-targets --locked --manifest-path rust/Cargo.toml -- -D warnings
```

라이선스: [AGPL-3.0-only](LICENSE). 원저작자 표기는 [NOTICE](NOTICE)를 따릅니다.
