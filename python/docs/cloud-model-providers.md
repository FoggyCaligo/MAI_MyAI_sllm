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

- `*`: 각 게이트웨이(OpenRouter, Vercel AI Gateway, Requesty)의 모델 API에서 텍스트 출력 및 채팅 완료 API를 제공하는 모델의 ID를 조회한다. 목록은 5분간 메모리에 캐시하고 다음 조회에서 갱신한다.
- 기존처럼 쉼표로 구분한 모델 ID를 적어도 된다. `*,모델ID` 방식으로 카탈로그에 없는 라우팅 변형을 명시적으로 추가할 수 있다.
- 인증키만 설정하면 모델을 자동 허용하지 않는다. `*` 또는 모델 ID로 명시적으로 허용해야 한다.
- 이미지·음성 생성 전용 모델, 임베딩 등 MAI 채팅 계약과 다른 API는 포함하지 않는다. 도구 호출·JSON 응답 등은 모델별 지원 여부에 따라 실패할 수 있다.
- 모델 목록 조회 실패는 명시적인 오류로 표시한다. 다른 공급자나 모델로 자동 전환하지 않는다.
- 모델 목록에는 `openai:MODEL_ID`, `anthropic:MODEL_ID`, `openrouter:MODEL_ID`, `vercel:MODEL_ID`, `requesty:MODEL_ID` 형태로 나타난다. 설정 변경 후 MAI를 재시작한다.
- 클라우드 모델에는 프롬프트, 도구 출력 및 첨부 이미지가 전송될 수 있고 사용량에 따라 요금이 발생할 수 있다. API 요청 제한 시간은 `MODEL_REQUEST_TIMEOUT_SECONDS`를 따른다.
- 현재 운용 기준 Python 런타임의 설정이다. 예전 Rust 실험 자료와 구분한다.

## Lite 실행과 모델 선택

`python/`에서 `./mai.sh setup --lite`(최초 설치), `./mai.sh check --lite`,
`./start.sh --lite`로 실행한다. PowerShell에서는 각각 `-Lite` 스위치를 사용한다.
API 키가 없는 공급자는 목록에 포함하지 않는다. 지원 게이트웨이에 `*`를 설정했다면
Lite 시작 시 카탈로그를 조회하고 실패하면 시작을 중지한다.

`MAI_LITE_MODEL`은 선택적 기본 모델 설정이다. 명시한 값은 허용 모델 목록에 반드시 존재해야 한다.
`MAI_MEMORY_MODEL`은 사실 추출 전용 모델이며 기본값 `same_as_main`은 현재 대화 모델을 따른다.
별도 클라우드 모델 지정 시 허용 목록, API 키, 기존 공급자 개인정보 보호 정책을 동일하게 적용한다.
`MAI_MEMORY_SERVICE_TIER`를 지정하면 OpenRouter 기억 추출의 요금 등급만 별도 선택한다. 미지정 시 일반 `OPENROUTER_SERVICE_TIER`를 따른다.
OpenRouter·Vercel·Requesty 채팅 이미지는 선택 모델의 공식 카탈로그에서 이미지 입력 지원 여부를 확인한 후 전달한다.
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


## Vercel AI Gateway 및 Requesty 연결

두 공급자는 별도 가입 및 자체 API 키가 필요하다. Vercel에 MAI를 배포하거나 OpenAI·Anthropic 등의 직접 API 키를 발급받을 필요는 없다. MAI의 기존 OpenRouter 설정은 그대로 유지할 수 있다.

### 1. Vercel AI Gateway

1. [Vercel 대시보드](https://vercel.com/dashboard)에 가입 또는 로그인한다.
2. 사용할 팀 또는 개인 워크스페이스의 **AI Gateway → API Keys**로 이동한다.
3. **Create key**를 눌러 이름을 `MAI`로 지정하고 발급된 키를 즉시 복사한다.
4. AI Gateway의 크레딧 잔액과 결제 방법을 확인한다. 무료 크레딧은 제공 조건과 사용 가능한 모델이 제한될 수 있다. 유료 모델 사용에는 크레딧 구매가 필요할 수 있다. 필요하면 키별 지출 한도를 설정한다.
5. MAI의 `python/.env`에 다음 두 줄을 추가하거나 기존 설정을 수정한다.

```dotenv
AI_GATEWAY_API_KEY=발급받은_Vercel_AI_Gateway_키
MAI_VERCEL_MODELS=*
```

일반 Vercel 관리용 액세스 토큰이 아니라 AI Gateway 추론용 API 키를 사용한다. MAI는 `https://ai-gateway.vercel.sh/v1/chat/completions`로 접속하며, 카탈로그에는 `vercel:모델ID` 형태로 표시한다.

공식 안내: [API 키 발급](https://vercel.com/docs/ai-gateway/authentication-and-byok/api-keys), [시작하기](https://vercel.com/docs/ai-gateway/getting-started), [요금과 크레딧](https://vercel.com/docs/ai-gateway/pricing).

### 2. Requesty

1. [Requesty 콘솔](https://app.requesty.ai/)에 가입 또는 로그인한다.
2. **API Keys → Create key**를 선택하고 이름을 `MAI`로 지정한다.
3. **Admin Permissions**는 끈 상태로 일반 추론 키를 발급하고, 즉시 복사한다. 관리용 API 키는 필요하지 않다.
4. 무료 모델은 공식 한도 안에서 잔액 없이도 이용할 수 있다. 유료 모델을 사용하려면 **Billing → Add Credits**에서 잔액을 충전하고 결제 수수료와 사용량을 확인한다. 필요하면 사용 한도를 설정한다.
5. MAI의 `python/.env`에 다음 두 줄을 추가하거나 기존 설정을 수정한다.

```dotenv
REQUESTY_API_KEY=발급받은_Requesty_키
MAI_REQUESTY_MODELS=*
```

MAI는 `https://router.requesty.ai/v1/chat/completions`로 접속하며, 카탈로그에는 `requesty:모델ID` 형태로 표시한다.

공식 안내: [시작하기 및 API 키 발급](https://docs.requesty.ai/quickstart), [결제 및 충전](https://docs.requesty.ai/features/billing).

### 3. MAI 설정과 연결 확인

- 두 공급자를 같이 등록해도 된다. 기존 `OPENROUTER_API_KEY`, `MAI_OPENROUTER_MODELS`는 삭제할 필요가 없다.
- 위의 `*`는 각 공급자의 채팅 모델 목록을 조회한다(캐시 유효시간 5분). 일부 모델만 허용하려면 공급자의 실제 모델 ID를 쉼표로 구분한다. `.env`의 허용 목록에는 MAI 전용 `vercel:` 또는 `requesty:` 접두사를 붙이지 않는다.
- MAI의 모델 선택 화면에는 공급자 접두사가 붙는다. Lite 기본 모델을 바꾸려는 경우에만 `settings.yaml`의 `MAI_LITE_MODEL`에 접두사가 포함된 모델 ID를 적는다. 기존 기본 모델과 기억 모델은 키를 등록하는 것만으로 바뀌지 않는다.
- 이미 실행 중이면 `python/`에서 Windows PowerShell은 `.\mai.ps1 restart`, Bash는 `./mai.sh restart`를 실행한다. 현재 실행 모드를 유지한다. 실행 중이 아니라면 기존 모드에 맞춰 시작한다.
- MAI에 소유자 계정으로 로그인하고 페이지를 새로고침한다. 오른쪽 위 햄버거 메뉴 → **제공자 선택** → **Vercel AI Gateway** 또는 **Requesty** → **모델선택**에서 사용할 모델을 고른다. 모델 선택이 성공하면 기존 선택 저장 규칙에 따라 마지막 모델을 유지한다.
- 처음에는 민감한 정보가 없는 짧은 질문으로 응답을 확인하고, 해당 공급자의 사용량 화면에서 실제 추론 요청과 비용을 확인한다. 목록이 표시된 것만으로 추론 인증·결제 성공을 보장하지 않는다.

### 4. 연결 오류 확인

| 증상 | 확인 사항 |
|---|---|
| 공급자가 보이지 않음 | 키와 모델 허용 목록이 모두 설정되어 있는지, MAI를 재시작했는지 확인한다. Lite에서는 로컬 모델이 표시되지 않는다. |
| 모델 목록 조회 오류 | 공급자의 서비스 상태, 네트워크, 키 권한 및 모델 허용 정책을 확인한다. |
| HTTP 401 / 403 | 올바른 추론용 키인지, 키 권한과 모델 접근 허용 여부를 확인한다. Vercel의 무료 모델 범위도 확인한다. |
| HTTP 402 | Requesty 등에서 잔액 또는 결제 상태를 확인한다. |
| HTTP 429 | 공급자의 요청 제한이나 사용량 한도를 확인한다. |
| 텍스트 답변은 가능하지만 도구·이미지 호출에 실패 | 해당 모델의 도구 호출, 이미지 입력 및 구조화 응답 지원 여부를 확인한다. |

실제 키는 Git 추적에서 제외된 `python/.env`에만 저장한다. 다른 문서·로그·채팅에 복사하지 않는다. 두 신규 게이트웨이에서는 Flex 및 batch 모델 접미사가 제외되며, MAI는 다른 게이트웨이로 자동 우회하지 않는다. OpenRouter에 적용한 DeepSeek의 DeepInfra/ZDR 제한은 Vercel이나 Requesty에 자동 적용되지 않는다. 각 공급자의 데이터 처리·추론 위치·보존 정책을 확인하기 전에는 민감한 데이터를 전송하지 않는다.
