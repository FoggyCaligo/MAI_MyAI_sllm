# 개인 일정 관리 도구

MAI의 인증된 소유자 계정별로 일정이 저장된다. 일정 모듈은 LLM 및 메모리 그래프와 독립적이며 기존 네이티브 도구 레지스트리에서 활성화된다. 호스트 일정은 클라이언트 작업공간 전환의 영향을 받지 않는다.

## 보존 정책

- 현재 월 기준 과거 11개월 + 현재 월 + 미래 12개월, 총 24개월이다. 시작 월 기준으로 오래된 일회성 및 반복 발생 일정을 제거한다.
- 범위 이후 시작하는 일회성 일정은 미래 예약 테이블에 별도 보관한다. 해당 월이 범위에 들어오면 ID를 유지하여 자동 편입한다.
- 미래 예약과 반복 규칙은 24개월 제한과 별개다. 이미 범위에서 삭제된 일회 일정은 복원되지 않는다.
- 반복 규칙은 일/주/월/년 단위 간격 및 선택적 종료일을 지원한다. 매월 31일처럼 없는 날짜는 건너뛴다. 반복 시각은 입력한 UTC 오프셋을 유지한다(자동 DST 보정 없음). 반복 삭제는 오늘 이후 발생을 제거하고 이전 발생을 유지한다.
- 서버 시작 시, 실행 중 1시간마다, 그리고 모든 일정 도구 실행 시 범위를 갱신한다. 서버가 중단된 동안에는 다음 시작에서 반영한다.
- 실제 저장 경로: `python/.mai-local/calendar.sqlite3`. SQLite 파일은 Git에서 제외된다.

## 도구

`calendar_window`, `calendar_list_events`, `calendar_check_conflicts`, `calendar_find_free_time`, `calendar_get_event`, `calendar_create_event`, `calendar_update_event`, `calendar_delete_event`, `calendar_list_future`, `calendar_create_recurrence`, `calendar_list_recurrences`, `calendar_delete_recurrence`.

일정 시각에는 UTC 오프셋을 반드시 넣는다. 종일 일정의 종료일은 미포함이며 자정으로 지정한다. 조회 결과의 `next_offset`으로 페이지를 계속 조회한다. 반복 발생 개별 수정 및 삭제는 허용하지 않으며 규칙을 관리한다.

이번 변경은 일정 저장 및 모델 도구에 집중한다. 기존 CSV 이전, 캘린더 화면, 알림 및 Google Calendar 동기화는 별도 후속 작업이다.
