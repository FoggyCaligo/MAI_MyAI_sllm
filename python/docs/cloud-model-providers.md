# 선택적 클라우드 모델 공급자

일반 모드는 로컬 llama.cpp와 명시적으로 허용한 클라우드 모델을 함께 제공한다. Lite 모드는 로컬 GGUF 검사·llama.cpp 실행·로컬 모델 조회를 하지 않고 클라우드 모델만 제공한다. 두 모드 모두 다른 공급자로 실패를 자동 우회하지 않는다.

인증키는 Git에서 제외된 로컬 `.env`에만 저장하고 `settings.yaml`에는 저장하지 않는다.

```dotenv
OPENAI_API_KEY=YOUR_OPENAI_SECRET
MAI_OPENAI_MODELS=gpt-4.1
ANTHROPIC_API_KEY=YOUR_ANTHROPIC_SECRET
MAI_ANTHROPIC_MODELS=claude-sonnet-4-5
OPENROUTER_API_KEY=YOUR_OPENROUTER_SECRET
MAI_OPENROUTER_MODELS=*
AI_GATEWAY_API_KEY=YOUR_VERCEL_SECRET
MAI_VERCEL_MODELS=*
REQUESTY_API_KEY=YOUR_REQUESTY_SECRET
MAI_REQUESTY_MODELS=*
OPENROUTER_SERVICE_TIER=default
OPENROUTER_FLEX_FALLBACK=false
MAI_MEMORY_SERVICE_TIER=default
CLOUD_MAX_OUTPUT_TOKENS=8192
```

- `*`: OpenRouter 공식 모델 API에서 텍스트 출력 및 채팅 완료 API를 제공하는 모델의 ID를 조회한다. 목록은 5분간 메모리에 캐시하고 다음 조회에서 갱신한다.
- 기존처럼 쉼표로 구분한 모델 ID를 적어도 된다. `*,모델ID` 방식으로 카탈로그에 없는 라우팅 변형을 명시적으로 추가할 수 있다.
- 인증키만 설정하면 모델을 자동 허용하지 않는다. `*` 또는 모델 ID로 명시적으로 허용해야 한다.
- 이미지·음성 생성 전용 모델, 임베딩 등 MAI 채팅 계약과 다른 API는 포함하지 않는다. 도구 호출·JSON 응답 등은 모델별 지원 여부에 따라 실패할 수 있다.
- 모델 목록 조회 실패는 명시적인 오류로 표시한다. 다른 공급자나 모델로 자동 전환하지 않는다.
- 모델 목록에는 `openai:MODEL_ID`, `anthropic:MODEL_ID`, `openrouter:MODEL_ID` 형태로 나타난다. 설정 변경 후 MAI를 재시작한다.
- 클라우드 모델에는 프롬프트, 도구 출력 및 첨부 이미지가 전송될 수 있고 사용량에 따라 요금이 발생할 수 있다. API 요청 제한 시간은 `MODEL_REQUEST_TIMEOUT_SECONDS`를 따른다.
- 현재 운용 기준 Python 런타임의 설정이다. 예전 Rust 실험 자료와 구분한다.

## Lite 실행과 모델 선택

`python/`에서 `./mai.sh setup --lite`(최초 설치), `./mai.sh check --lite`,
`./start.sh --lite`로 실행한다. PowerShell에서는 각각 `-Lite` 스위치를 사용한다.
API 키가 없는 공급자는 목록에 포함하지 않는다. OpenRouter에 `*`를 설정했다면
Lite 시작 시 카탈로그를 조회하고 실패하면 시작을 중지한다.

`MAI_LITE_MODEL`은 선택적 기본 모델 설정이다. 명시한 값은 허용 모델 목록에 반드시 존재해야 한다.
`MAI_MEMORY_MODEL`은 사실 추출 전용 모델이며 기본값 `same_as_main`은 현재 대화 모델을 따른다.
별도 클라우드 모델 지정 시 허용 목록, API 키, 기존 공급자 개인정보 보호 정책을 동일하게 적용한다.
`MAI_MEMORY_SERVICE_TIER`를 지정하면 OpenRouter 기억 추출의 요금 등급만 별도 선택한다. 미지정 시 일반 `OPENROUTER_SERVICE_TIER`를 따른다.
OpenRouter 채팅 이미지는 선택 모델의 공식 카탈로그에서 이미지 입력 지원 여부를 확인한 후 전달한다.
미지정 시 클라우드 `MAIN_MODEL`, 마지막 선택 클라우드 모델, 유일한 허용 모델 순서로 기본값을 결정한다.
결정할 수 없는 경우 명시적 오류를 반환한다. 이전 로컬 선택 기록은 Lite 시작만으로 변경하지 않는다.
Owner의 유효한 마지막 클라우드 선택은 사용하며, 체험 계정은 기본 모델에 제한된다.
모델을 명시적으로 변경하면 기존 선택 저장 규칙을 따른다.

헤더 방패를 켜면 선택한 클라우드 모델로 최종답변 검증을 수행하며,
OpenRouter/OpenAI는 JSON schema 응답을 요구한다. Anthropic은 JSON 지시 및 서버 측 스키마 검증을 사용한다.
모델 목록에 나타난다고 도구·구조화 응답 계약을 모두 만족한다는 뜻은 아니다.
검증 호출이나 JSON 형식이 실패하면 오류와 재시도 경로를 따른다.
클라우드 LLM을 사용해도 로컬 음성인식은 별도 설정이며, 저사양 PC는 Web Speech를 권장한다. 등록 프로필을 통한 작업·TTS 중 끼어들기와 시작 실패 시 로컬 fallback은 CPU STT를 사용한다. [음성 입력](voice-stt.md)을 참고한다.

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


## Vercel AI Gateway, Requesty

- Vercel: https://ai-gateway.vercel.sh/v1/chat/completions ; model IDs are prefixed with vercel: inside MAI.
- Requesty: https://router.requesty.ai/v1/chat/completions ; model IDs are prefixed with requesty: inside MAI.
- Both support explicit lists or wildcard chat model discovery (five-minute cache, authenticated). API keys are required. Flex/batch model suffixes are excluded; no automatic cross-gateway fallback.
- The header menu groups the configured models by provider. Selecting a provider filters the custom model picker; selecting a model actually switches and persists it. The voice picker uses the existing TTS selection.
- New gateway requests do not inherit the OpenRouter-only DeepSeek hosting/ZDR allowlist. Do not send sensitive data through another gateway until its separate data handling policy and inference host have been verified.
- OpenRouter and its memory extraction now use default service tier in the example environment. Flex fallback is switched off by default.
