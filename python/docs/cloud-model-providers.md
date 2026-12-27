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

## OpenRouter 추론 문맥 유지

OpenRouter가 반환한 `reasoning_details` 배열은 같은 에이전트 실행의
다음 모델 요청에 원본 구조와 순서 그대로 전달한다. 서명·암호화 데이터와
공급자의 추가 필드를 변환하지 않는다. 도구 호출과 결과는 응답의 원본
호출 ID로 연결한다. 형식 오류 또는 누락·중복된 도구 호출 ID는 명시적
프로토콜 오류로 처리한다.

일반 응답이나 장기기억에 추론 데이터를 합치지 않는다. OpenRouter 이외의
직렬화 경로에는 해당 공급자 상태를 전달하지 않는다. 로컬 llama.cpp의
추론 스트리밍과 기존 도구 호출 ID 생성 방식은 변경하지 않는다.
