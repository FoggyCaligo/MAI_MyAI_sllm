# 실제 GGUF 연결과 검증

## 연결 방식

Rust 서버는 기존 llama.cpp 라우터와 일반 단일 GGUF 서버를 명시적으로 구분한다. 연결 실패를 다른 방식으로 자동 재시도하지 않는다.

| `MAI_RUST_LLAMA_MODE` | 연결 대상 | 모델 전환과 자원 검사 |
| --- | --- | --- |
| `router` 또는 미설정 | 기존 MAI llama.cpp 라우터/게이트웨이 | 기존 단일 상주·RAM·GPU 측정/언로드/로드 계약 유지 |
| `direct` | 이미 GGUF 하나를 로드한 일반 llama.cpp 서버 | `/health` 정상 및 `/v1/models`의 단일 모델·로드 메타데이터 확인. RAM 하한 유지. 모델 로드/언로드/교체는 하지 않음 |

직접 연결은 이미 실행 중인 서버에 붙는 기능이다. GPU 메모리 측정을 만들어 내거나 기존 라우터의 보호를 끄지 않는다. 직접 연결에서는 사용자/외부 실행기가 GGUF 로딩과 GPU 할당을 관리해야 한다. 두 방식을 동시에 같은 서버로 접속시켜 모델 전환을 수행하지 않는다.

일반 서버의 `/models`에도 모델 목록이 있지만 라우터의 `status.value`가 없다. 실제 llama.cpp `b12849`에서 확인한 이 차이 때문에 직접 연결은 별도 명시 설정으로 처리한다. `/health`가 실패하거나 메타데이터가 없거나 모델이 둘 이상이면 연결을 거부한다.

## 기존 실행 중인 단일 GGUF에 연결

이미 실행한 llama.cpp에서 `GET /v1/models`의 `id`를 확인한다. `--alias`를 지정했다면 그 이름을 `MAI_RUST_MODEL`로 사용한다. 모델 이름이나 파일 경로를 추측해서 바꾸지 않는다.

Git Bash에서 기존 `OWNER_USERS` 설정에 더해 다음을 지정한다.

```bash
export MAI_RUST_LLAMA_MODE=direct
export LLAMACPP_HOST='http://127.0.0.1:18181'
export MAI_RUST_MODEL='실제 /v1/models의 모델 ID 또는 --alias 값'
# 작은 테스트 컨텍스트에서는 출력 상한을 명시할 수 있음. 기본값은 기존 32768 유지.
export MAI_RUST_MAX_OUTPUT_TOKENS=1024
cd rust
cargo run -p mai-web --locked
```

`LLAMACPP_HOST`는 `/v1`을 붙이지 않은 서버 기본 URL이다. 직접 연결은 모델 한 개를 고정하여 사용한다. 다른 모델 ID를 선택하면 실패를 표시하고 현재 GGUF를 임의로 언로드하지 않는다. 기존 모델 선택·GPU 보호 경로를 사용하려면 `router` 모드를 유지한다.

`cargo run -p mai-web`의 기본 실행 대상을 `mai-web`으로 지정하여 워커 바이너리 추가 이후의 실행 대상 모호성을 해결했다. 서버는 기존처럼 loopback에만 바인딩한다.

## 분리한 소형 CPU GGUF 검증 예시

아래는 사용자의 Ornith 9B 기본 모델을 바꾸는 명령이 아니다. 작은 테스트 GGUF와 CPU 빌드로 통신·도구·메모리 경로를 검증할 때의 예시다. 실제 모델 서버와 동시에 띄우지 않는 분리된 테스트 환경에서 사용한다. GGUF 파일과 플랫폼에 맞는 공식 llama.cpp 바이너리는 별도로 준비한다.

```bash
# 실제 설치 경로와 테스트 GGUF 파일로 바꾼다.
mai_llama_exe='/실제/설치/llama-server'
mai_test_gguf='/실제/소형-테스트.gguf'
"$mai_llama_exe" -m "$mai_test_gguf" --alias mai-gguf-smoke \
  --host 127.0.0.1 --port 18181 -c 4096 -np 1 -t 2 -ngl 0 \
  --fit off --jinja --no-reasoning-preserve --cache-ram 0
```

다른 터미널에서 앞 절의 Rust 환경을 설정하되 `MAI_RUST_MODEL=mai-gguf-smoke`로 맞춘다. 파일 경로의 공백은 따옴표로 보호하며 Windows에서도 Git Bash와 실제 `llama-server.exe` 경로를 사용한다. 모델은 자동 다운로드하거나 대체하지 않는다.

## 재현 가능한 실제 모델 통합 테스트

일반 CI는 모델을 내려받거나 실행하지 않는다. 아래 별도 테스트는 제공한 GGUF의 헤더와 RAM 여유를 검사하고 **자신이 소유한 CPU 서버 한 개**를 임시 포트에 시작한다. 테스트 종료/실패 시 시작한 자식 프로세스를 종료하고 임시 DB를 삭제한다. 임의의 기존 서버나 사용자 DB를 종료·변경하지 않는다.

```bash
export MAI_TEST_LLAMA_SERVER='/실제/설치/llama-server'
export MAI_TEST_GGUF='/실제/소형-테스트.gguf'
# 선택: 합성 테스트의 결과 JSON을 남길 위치
export MAI_TEST_GGUF_REPORT='/저장할/검증결과.json'
cd rust
cargo test -p mai-runtime --test gguf_live --locked -- --ignored --nocapture
```

테스트는 원래의 RAM 최소 6 GiB를 낮추지 않는다. 시작 전 파일 크기·테스트 버퍼 여유를 추가 확인하고, 로드 후 ModelSupervisor가 실제 가용 RAM을 다시 검사한다. 이 사전 계산은 일반 모델/장치의 정확한 메모리 측정기가 아니며 대형 모델 성능 시험을 위한 도구도 아니다.

검증 항목:

1. 실제 토큰 스트리밍과 완성된 일반 답변.
2. `tool_manual → read_probe → 최종답변` 3라운드: 모델이 미리 알 수 없는 Rust 프로세스의 임의 값을 실제 도구 호출로 읽고 답변에 반영.
3. 실제 모델의 엄격 JSON 사실 추출 → 임시 SQLite Evidence/Fact/Concept 저장·분절 학습 → 동일 소유자 기억 재조회.
4. 생성 중 토큰을 확인한 뒤 취소 → 부분 응답을 최종답변으로 채택하지 않음.

프로토콜 테스트의 도구 순서는 명시적인 `tool_choice`로 제한한다. 모든 호출 내용과 최종답변은 실제 GGUF에서 생성하며 응답을 가짜 모델로 바꾸지 않는다. 일반 MAI 채팅에는 이 강제가 적용되지 않으며 기존의 자동 선택을 유지한다. 명시적으로 선택한 도구도 해당 라운드에 노출된 도구여야 하고 서버가 선택을 위반하면 실패한다.

## 2026-11-30 실제 검증 결과

공식 Qwen3-0.6B Q8_0(639,446,688 bytes)와 llama.cpp `b12849 / 84250b88e`의 CPU 빌드로 실행했다. GGUF와 실행 아카이브의 SHA-256은 각각 공식 Hugging Face LFS 및 GitHub release digest와 일치했다. CPU 2스레드, 컨텍스트 4096, 슬롯 1개로 시험했다.

| 경로 | 실제 관찰 |
| --- | --- |
| Rust Web API 로그인·모델 목록·일반 채팅 | thinking 진행 표시와 정상 최종답변, 약 4.1초 |
| Web API 기본 자동 선택의 계산기 호출 | 실제 `37*19 → 703`, 3라운드, 약 37.7초 |
| 명시 선택 네이티브 임의 값 검증 | 실제 도구 값이 최종답변에 반영됨, 3라운드, 약 42.0초 |
| 사실 추출·저장·재조회 | 추출 오류 없이 Evidence와 Fact 저장, 실제 기억 재조회, 약 8.0초 |
| 생성 중 취소 | `Cancelled`, 미완료 응답 유지, 최종답변 미채택 |

소형 모델은 단순 문구 지시를 정확히 따르지 않았고, 별도의 자동 선택 시도에서는 계산기를 생략하거나 임의 값 도구 실행을 끝내지 못했다. 이를 도구 실행 성공으로 기록하지 않았다. 명시 선택 검증은 **통신·실행 계약**을 모델의 자율 판단 품질과 분리하기 위한 것이다. 이 결과는 Ornith 9B의 품질이나 사용자 RX6800XT의 성능을 입증하지 않는다.

실모델 연결 과정에서 발견한 빈 도구 enum 스키마 오류도 수정했다. 도구가 없는 Engine은 실행할 수 없는 `tool_manual`을 모델에 노출하지 않는다. 합성 사용자에 대한 결과만 [검증 기록](validation/gguf-live-20261130.json)에 남겼으며 실제 사용자 메모리 DB·자격증명은 포함하지 않는다.

공식 근거:
- https://github.com/ggml-org/llama.cpp/blob/b12849/tools/server/README.md
- https://github.com/ggml-org/llama.cpp/releases/tag/b12849
- https://huggingface.co/Qwen/Qwen3-0.6B-GGUF

남은 검증은 사용자 Windows PC의 Ornith-1.5-9B Q8·GPU·실제 학습 DB 통합이다. 직접 연결은 GGUF 자동 탐색·다운로드·프로세스 기동·다중 모델 전환·공유 게이트웨이 이식을 대신하지 않는다.
