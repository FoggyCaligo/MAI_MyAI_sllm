# 선택적 클라우드 모델 공급자

기본 추론 백엔드는 llama.cpp로 유지된다. 소유자는 모델 선택 메뉴에서 클라우드 모델을 명시적으로 선택할 수 있다. 유료 API로 자동 전환하지 않는다.

인증키는 Git에서 제외된 로컬 `.env`에만 저장하고 `settings.yaml`에는 저장하지 않는다.

```dotenv
OPENAI_API_KEY=YOUR_OPENAI_SECRET
MAI_OPENAI_MODELS=gpt-4.1
ANTHROPIC_API_KEY=YOUR_ANTHROPIC_SECRET
MAI_ANTHROPIC_MODELS=claude-sonnet-4-5
OPENROUTER_API_KEY=YOUR_OPENROUTER_SECRET
MAI_OPENROUTER_MODELS=*
CLOUD_MAX_OUTPUT_TOKENS=8192
```

- `*`: OpenRouter 공식 모델 API에서 텍스트 출력 및 채팅 완료 API를 제공하는 모델의 ID를 조회한다. 목록은 5분간 메모리에 캐시하고 다음 조회에서 갱신한다.
- 기존처럼 쉼표로 구분한 모델 ID를 적어도 된다. `*,모델ID` 방식으로 카탈로그에 없는 라우팅 변형을 명시적으로 추가할 수 있다.
- 인증키만 설정하면 모델을 자동 허용하지 않는다. `*` 또는 모델 ID로 명시적으로 허용해야 한다.
- 이미지·음성 생성 전용 모델, 임베딩 등 MAI 채팅 계약과 다른 API는 포함하지 않는다. 도구 호출·JSON 응답 등은 모델별 지원 여부에 따라 실패할 수 있다.
- 모델 목록 조회 실패는 명시적인 오류로 표시한다. 다른 공급자나 모델로 자동 전환하지 않는다.
- 모델 목록에는 `openai:MODEL_ID`, `anthropic:MODEL_ID`, `openrouter:MODEL_ID` 형태로 나타난다. 설정 변경 후 MAI를 재시작한다.
- 클라우드 모델에는 프롬프트, 도구 출력 및 첨부 이미지가 전송될 수 있고 사용량에 따라 요금이 발생할 수 있다. API 요청 제한 시간은 `MODEL_REQUEST_TIMEOUT_SECONDS`를 따른다.
- 이 기능은 현재 클라우드 어댑터를 제공하는 Python 백엔드의 설정이다. Rust 백엔드는 별도의 구현이 필요하다.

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
