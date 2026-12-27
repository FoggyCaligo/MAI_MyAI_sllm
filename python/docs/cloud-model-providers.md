# Optional cloud model providers

The existing llama.cpp backend remains the default. The Owner may explicitly
select a cloud model from MAI's model picker. No fallback to a paid API occurs.

Place credentials in the local, git-ignored `.env`, never in `settings.yaml`.
Each provider needs a secret and a comma-separated allowlist of model IDs:

```dotenv
OPENAI_API_KEY=YOUR_OPENAI_SECRET
MAI_OPENAI_MODELS=gpt-4.1
ANTHROPIC_API_KEY=YOUR_ANTHROPIC_SECRET
MAI_ANTHROPIC_MODELS=claude-sonnet-4-5
OPENROUTER_API_KEY=YOUR_OPENROUTER_SECRET
MAI_OPENROUTER_MODELS=openai/gpt-4.1
CLOUD_MAX_OUTPUT_TOKENS=8192
```

Replace example model IDs with IDs currently supported by the relevant provider.
Only enabled models appear in the picker, named
`openai:MODEL_ID`, `anthropic:MODEL_ID`, `openrouter:MODEL_ID`.

Restart MAI after editing `.env`. The local llama.cpp model remains the default.
Cloud runs transmit prompts, tool outputs, and optional images to the selected
provider, and usage may incur charges. Keep the GAIA problem set, prompts,
tools, verification policy, and per-task timeout constant for fair comparison.
Cloud API requests use `MODEL_REQUEST_TIMEOUT_SECONDS` unless overridden.
Use private GAIA credentials and never commit dataset answer keys.

## 추론 상태와 진단 분리

OpenRouter와 로컬 llama.cpp는 공급자별 추론 응답을 내부의 단일
`reasoning_state` 배열로 정규화한다. 각 항목은 `format`과 `data`로 구성되며,
원본 `reasoning_content` 텍스트와 `reasoning_details` 배열을 구분한다.
두 표현이 모두 제공되면 같은 컨테이너 내에 각각 한 번씩 보존한다.
원본 배열 순서, 서명, 암호화 데이터 및 추가 필드는 변경하지 않는다.

`thinking`은 실시간 진단, UI 미리보기와 감사 로그에만 사용하며 모델 메시지
이력 및 완료된 결과에 넣지 않는다. 요청 직렬화 시 출처(공급자·모델 ID)가
일치하는 경우만 `reasoning_state`를 원래 API 필드로 복원한다. 도구 호출과
결과는 원본 호출 ID를 유지하여 연결한다. 잘못된 상태 형식이나 누락·중복된
필수 호출 ID는 명시적 프로토콜 오류로 처리한다.

상태는 현재 작업의 도구 라운드 사이에만 보존한다. 완료·실패 시 반환되는
메시지, 별도 답변 검증 요청 및 새 작업의 과거 대화에서는 추론 상태와 출처를
제거한다. 작업 종료 시 실시간 thinking 미리보기를 비우되 감사 로그는 유지한다.
